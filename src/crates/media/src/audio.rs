//! Fixed 48-kHz stereo / 20-ms Opus frames and bounded real-time playout.
//! Transport authentication, keys and route ownership remain outside the codec.
use bytes::Bytes;
pub use foldvia_protocol::audio::{BITRATE, CHANNELS, FRAMES, MAX_OPUS, PERIOD, RATE, SAMPLES};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
const DELAY: Duration = Duration::from_millis(40);
const STALE: Duration = Duration::from_millis(160);
const CAPACITY: usize = 8;
#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("invalid Opus audio frame")]
    Packet,
    #[error(transparent)]
    Codec(#[from] opus::Error),
}
#[derive(Clone, Debug)]
pub struct Packet {
    pub sequence: u64,
    pub data: Bytes,
}
impl Packet {
    pub fn wire(&self) -> Bytes {
        let mut out = Vec::with_capacity(8 + self.data.len());
        out.extend_from_slice(&self.sequence.to_be_bytes());
        out.extend_from_slice(&self.data);
        out.into()
    }
    pub fn parse(wire: Bytes) -> Result<Self, AudioError> {
        if wire.len() <= 8 || wire.len() > 8 + MAX_OPUS {
            return Err(AudioError::Packet);
        }
        let sequence = u64::from_be_bytes(wire[..8].try_into().unwrap());
        if sequence == 0 || sequence == u64::MAX {
            return Err(AudioError::Packet);
        }
        let data = wire.slice(8..);
        if opus::packet::get_nb_samples(&data, RATE)? != FRAMES {
            return Err(AudioError::Packet);
        }
        Ok(Self { sequence, data })
    }
}
pub struct Encoder {
    codec: opus::Encoder,
    sequence: u64,
}
impl Encoder {
    pub fn new() -> Result<Self, AudioError> {
        let mut codec = opus::Encoder::new(RATE, opus::Channels::Stereo, opus::Application::Audio)?;
        codec.set_bitrate(opus::Bitrate::Bits(BITRATE))?;
        codec.set_vbr(false)?;
        codec.set_inband_fec(true)?;
        codec.set_packet_loss_perc(5)?;
        Ok(Self { codec, sequence: 0 })
    }
    pub fn encode(&mut self, samples: &[f32]) -> Result<Packet, AudioError> {
        if samples.len() != SAMPLES || samples.iter().any(|s| !s.is_finite()) {
            return Err(AudioError::Packet);
        }
        self.sequence = self
            .sequence
            .checked_add(1)
            .filter(|&n| n < u64::MAX)
            .ok_or(AudioError::Packet)?;
        let mut out = vec![0; MAX_OPUS];
        let size = self.codec.encode_float(samples, &mut out)?;
        out.truncate(size);
        Ok(Packet {
            sequence: self.sequence,
            data: out.into(),
        })
    }
}
pub enum Playout {
    Packet(Packet),
    Fec(Packet),
    Loss,
}
pub struct Decoder(opus::Decoder);
impl Decoder {
    pub fn new() -> Result<Self, AudioError> {
        Ok(Self(opus::Decoder::new(RATE, opus::Channels::Stereo)?))
    }
    pub fn decode(&mut self, frame: Playout, out: &mut [f32; SAMPLES]) -> Result<(), AudioError> {
        let (data, fec) = match &frame {
            Playout::Packet(p) => (p.data.as_ref(), false),
            Playout::Fec(p) => (p.data.as_ref(), true),
            Playout::Loss => (&[][..], false),
        };
        if self.0.decode_float(data, out, fec)? != FRAMES {
            return Err(AudioError::Packet);
        }
        Ok(())
    }
}
/// The render device consumes frames; arrival jitter never grows an unbounded
/// PCM queue. Large gaps and stalled consumers re-prime instead of catching up.
#[derive(Default)]
pub struct Jitter {
    packets: BTreeMap<u64, Packet>,
    next: Option<(u64, Instant)>,
    last: Option<Instant>,
    floor: u64,
    started: bool,
    pub late: u64,
    pub concealed: u64,
    pub resets: u64,
}
impl Jitter {
    fn reset(&mut self) {
        if let Some((&sequence, _)) = self.packets.last_key_value() {
            self.floor = self.floor.max(sequence);
        }
        self.packets.clear();
        self.next = None;
        self.last = None;
        self.started = false;
        self.resets += 1;
    }
    pub fn push(&mut self, packet: Packet, now: Instant) {
        if packet.sequence <= self.floor {
            self.late += 1;
            return;
        }
        let discontinuity = self
            .last
            .is_some_and(|at| now.saturating_duration_since(at) > STALE)
            || self.next.is_some_and(|(seq, at)| {
                packet.sequence.saturating_sub(seq) >= CAPACITY as u64
                    || now.saturating_duration_since(at) > STALE
            });
        if discontinuity {
            self.reset();
            if packet.sequence <= self.floor {
                self.late += 1;
                return;
            }
        }
        let (next, ready) = *self.next.get_or_insert((packet.sequence, now + DELAY));
        if packet.sequence < next {
            if !self.started && now < ready && next - packet.sequence < CAPACITY as u64 {
                self.next = Some((packet.sequence, ready));
            } else {
                self.late += 1;
                return;
            }
        }
        self.last = Some(now);
        if self.packets.len() < CAPACITY || self.packets.contains_key(&packet.sequence) {
            self.packets.entry(packet.sequence).or_insert(packet);
        }
    }
    pub fn pop(&mut self, now: Instant) -> Option<Playout> {
        let (sequence, ready) = self.next?;
        if now < ready {
            return None;
        }
        if self
            .last
            .is_none_or(|at| now.saturating_duration_since(at) > STALE)
            || now.saturating_duration_since(ready) > STALE
        {
            self.reset();
            return None;
        }
        self.next = Some((sequence.checked_add(1)?, ready + PERIOD));
        self.started = true;
        self.floor = sequence;
        if let Some(p) = self.packets.remove(&sequence) {
            return Some(Playout::Packet(p));
        }
        self.concealed += 1;
        Some(match self.packets.get(&(sequence + 1)) {
            Some(p) => Playout::Fec(p.clone()), // Opus supplies PLC if FEC is absent.
            None => Playout::Loss,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn packet(seq: u64) -> Packet {
        Packet {
            sequence: seq,
            data: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
        }
    }
    #[test]
    fn initial_reordering_is_allowed_but_expired_sound_cannot_restart_playout() {
        let now = Instant::now();
        let mut q = Jitter::default();
        q.push(packet(3), now);
        q.push(packet(2), now + Duration::from_millis(5));
        assert!(matches!(q.pop(now+DELAY),Some(Playout::Packet(p)) if p.sequence==2));
        let later = now + Duration::from_secs(1);
        assert!(q.pop(later).is_none());
        q.push(packet(3), later);
        assert!(q.pop(later + DELAY).is_none());
        q.push(packet(4), later + DELAY);
        assert!(matches!(q.pop(later+DELAY*2),Some(Playout::Packet(p)) if p.sequence==4));
    }
    #[test]
    fn opus_roundtrip_has_bounded_size_real_signal_and_loss_concealment() {
        let mut encoder = Encoder::new().unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut pcm = [0f32; SAMPLES];
        let mut decoded = [0f32; SAMPLES];
        let mut energy = 0.0;
        for frame in 0..8 {
            for (i, stereo) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                stereo.fill(
                    (std::f32::consts::TAU * 440.0 * (frame * FRAMES + i) as f32 / RATE as f32)
                        .sin()
                        * 0.1,
                );
            }
            let packet = encoder.encode(&pcm).unwrap();
            assert_eq!(packet.sequence, frame as u64 + 1);
            assert_eq!(packet.data.len(), MAX_OPUS);
            let parsed = Packet::parse(packet.wire()).unwrap();
            decoder
                .decode(Playout::Packet(parsed), &mut decoded)
                .unwrap();
            energy += decoded.iter().map(|s| s * s).sum::<f32>();
        }
        assert!(energy > 1.0);
        decoder.decode(Playout::Loss, &mut decoded).unwrap();
        assert!(decoded.iter().all(|s| s.is_finite()));
        assert!(Packet::parse(Bytes::from(vec![0; 8])).is_err());
        assert!(Packet::parse(Bytes::from(vec![0; 8 + MAX_OPUS + 1])).is_err());
        assert!(encoder.encode(&[f32::NAN; SAMPLES]).is_err());
    }
    #[test]
    fn jitter_reorders_conceals_and_discards_stale_audio_without_catchup() {
        let now = Instant::now();
        let mut q = Jitter::default();
        q.push(packet(10), now);
        q.push(packet(12), now + PERIOD);
        q.push(packet(13), now + PERIOD);
        assert!(q.pop(now).is_none());
        assert!(matches!(q.pop(now+DELAY),Some(Playout::Packet(p)) if p.sequence==10));
        assert!(matches!(q.pop(now+DELAY+PERIOD),Some(Playout::Fec(p)) if p.sequence==12));
        q.push(packet(11), now + DELAY + PERIOD);
        assert_eq!(q.late, 1);
        assert!(matches!(q.pop(now+DELAY+PERIOD*2),Some(Playout::Packet(p)) if p.sequence==12));
        let later = now + Duration::from_secs(2);
        assert!(q.pop(later).is_none());
        q.push(packet(200), later);
        assert!(q.pop(later).is_none());
        assert!(matches!(q.pop(later+DELAY),Some(Playout::Packet(p)) if p.sequence==200));
        for seq in 201..1000 {
            q.push(packet(seq), later + DELAY);
            assert!(q.packets.len() <= CAPACITY);
        }
        assert!(q.resets > 0);
        assert_eq!(q.concealed, 1);
    }
}
