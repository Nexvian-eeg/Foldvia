//! Native UDP media: bounded frames, congestion, pacing, FEC and recovery.
#![forbid(unsafe_code)]
use bytes::{Bytes, BytesMut};
use foldvia_protocol::{
    MAX_FRAME_BYTES, MAX_MEDIA_PACKET_BYTES, MEDIA_HEADER_BYTES, MediaHeader, MediaKind,
    ProtocolError,
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use thiserror::Error;
pub mod audio;
pub mod fec;
pub mod flow;
pub mod loss;
pub mod qos;
mod retired;
pub mod session;

const STRIDE: usize = MAX_MEDIA_PACKET_BYTES - MEDIA_HEADER_BYTES;
pub const MAX_ASSEMBLY_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_INCOMPLETE_FRAMES: usize = 8;

#[derive(Debug, Error)]
pub enum MediaError {
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error("media resource limit reached")]
    Capacity,
    #[error("inconsistent frame metadata")]
    Metadata,
}

#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub header: MediaHeader,
    pub data: Bytes,
    pub deadline: Instant,
}

pub fn fragment(
    mut header: MediaHeader,
    data: Bytes,
) -> Result<impl Iterator<Item = Result<Bytes, ProtocolError>>, MediaError> {
    if data.is_empty() || data.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::Length.into());
    }
    header.frame_bytes = data.len() as u32;
    header.parts = data.len().div_ceil(STRIDE) as u16;
    Ok((0..header.parts).map(move |part| {
        let start = part as usize * STRIDE;
        header.part = part;
        header.write(data.slice(start..(start + STRIDE).min(data.len())))
    }))
}

struct Assembly {
    first_seen: Instant,
    last_progress: Instant,
    highest_part: u16,
    header: MediaHeader,
    deadline: Instant,
    parts: Vec<Option<Bytes>>,
    count: usize,
    last_nack: Option<Instant>,
}
/// One reassembler per negotiated stream; the generation is set by reliable control.
pub struct Reassembler {
    stream: u16,
    generation: u32,
    frames: BTreeMap<u64, Assembly>,
    reserved: usize,
    retired: retired::RetiredSequences,
    lifetime: Duration,
}
impl Reassembler {
    pub fn new(stream: u16, generation: u32, lifetime: Duration) -> Result<Self, MediaError> {
        if generation == 0 || lifetime.is_zero() || lifetime > Duration::from_secs(2) {
            return Err(MediaError::Metadata);
        }
        Ok(Self {
            stream,
            generation,
            frames: BTreeMap::new(),
            reserved: 0,
            retired: retired::RetiredSequences::new(),
            lifetime,
        })
    }
    pub fn reserved_bytes(&self) -> usize {
        self.reserved
    }
    pub(crate) fn contains(&self, sequence: u64) -> bool {
        self.frames.contains_key(&sequence)
    }
    pub fn expire(&mut self, now: Instant) {
        let expired: Vec<_> = self
            .frames
            .iter()
            .filter_map(|(s, f)| (now >= f.deadline).then_some(*s))
            .collect();
        for sequence in expired {
            self.remove(sequence);
        }
    }
    pub(crate) fn is_retired(&self, sequence: u64) -> bool {
        self.retired.contains(sequence)
    }
    fn remove(&mut self, sequence: u64) {
        if let Some(frame) = self.frames.remove(&sequence) {
            self.reserved -= frame.header.frame_bytes as usize;
        }
        self.retired.insert(sequence);
    }
    pub(crate) fn discard_before(&mut self, sequence: u64) {
        let obsolete: Vec<_> = self.frames.range(..sequence).map(|(s, _)| *s).collect();
        for sequence in obsolete {
            self.remove(sequence);
        }
    }
    pub(crate) fn discard_all(&mut self) {
        let obsolete: Vec<_> = self.frames.keys().copied().collect();
        for sequence in obsolete {
            self.remove(sequence);
        }
    }
    pub fn push(
        &mut self,
        packet: Bytes,
        now: Instant,
    ) -> Result<Option<EncodedFrame>, MediaError> {
        let (h, data) = MediaHeader::parse(packet)?;
        self.expire(now);
        if h.stream != self.stream || h.generation != self.generation {
            return Err(MediaError::Metadata);
        }
        if self.retired.contains(h.sequence) {
            return Ok(None);
        }
        if !self.frames.contains_key(&h.sequence) {
            let bytes = h.frame_bytes as usize;
            if self.frames.len() >= MAX_INCOMPLETE_FRAMES
                || bytes > MAX_ASSEMBLY_BYTES - self.reserved
            {
                return Err(MediaError::Capacity);
            }
            self.reserved += bytes;
            self.frames.insert(
                h.sequence,
                Assembly {
                    first_seen: now,
                    last_progress: now,
                    highest_part: h.part,
                    header: h,
                    deadline: now + self.lifetime,
                    parts: vec![None; h.parts as usize],
                    count: 0,
                    last_nack: None,
                },
            );
        }
        let f = self.frames.get_mut(&h.sequence).expect("inserted frame");
        let mut canonical = h;
        canonical.part = f.header.part;
        if canonical != f.header {
            return Err(MediaError::Metadata);
        }
        let slot = &mut f.parts[h.part as usize];
        if slot.is_some() {
            return Ok(None);
        }
        *slot = Some(data);
        f.last_progress = now;
        f.highest_part = f.highest_part.max(h.part);
        f.count += 1;
        if f.count != f.parts.len() {
            return Ok(None);
        }
        let f = self.frames.remove(&h.sequence).expect("complete frame");
        self.reserved -= f.header.frame_bytes as usize;
        // One coalescing copy at the decoder boundary, no intermediate frame copies.
        let data = if f.parts.len() == 1 {
            f.parts.into_iter().next().unwrap().unwrap()
        } else {
            let mut output = BytesMut::with_capacity(f.header.frame_bytes as usize);
            for part in f.parts {
                output.extend_from_slice(&part.unwrap());
            }
            output.freeze()
        };
        self.retired.insert(h.sequence);
        Ok(Some(EncodedFrame {
            header: f.header,
            data,
            deadline: f.deadline,
        }))
    }
    /// At most one bounded NACK per frame per RTT; never repair beyond its deadline.
    pub fn missing(&mut self, now: Instant, rtt: Duration) -> Vec<(u64, Vec<u16>)> {
        self.expire(now);
        let retry = rtt.max(Duration::from_millis(10));
        let highest = self
            .frames
            .last_key_value()
            .map(|(n, _)| *n)
            .unwrap_or(0)
            .max(self.retired.highest());
        self.frames
            .iter_mut()
            .filter_map(|(sequence, frame)| {
                if now
                    .checked_add(retry)
                    .is_none_or(|arrival| arrival >= frame.deadline)
                    || now.saturating_duration_since(frame.first_seen) < retry
                    || frame
                        .last_nack
                        .is_some_and(|last| now.saturating_duration_since(last) < retry)
                {
                    return None;
                }
                // A paced frame's unobserved tail is not yet evidence of loss.
                // Request it after a newer frame proves send progress, or a
                // bounded no-progress interval, while allowing normal reordering.
                let end = if highest > *sequence
                    || now.saturating_duration_since(frame.last_progress)
                        >= rtt.mul_f64(2.0).max(Duration::from_millis(30))
                {
                    frame.parts.len()
                } else {
                    frame.highest_part as usize + 1
                };
                let missing: Vec<_> = frame
                    .parts
                    .iter()
                    .take(end)
                    .enumerate()
                    .filter_map(|(i, p)| p.is_none().then_some(i as u16))
                    .take(64)
                    .collect();
                if missing.is_empty() {
                    return None;
                }
                frame.last_nack = Some(now);
                Some((*sequence, missing))
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeDecision {
    Decode,
    RequestKeyframe,
    Drop,
}
/// Per-stream decoder dependency gate; request one keyframe per recovery episode.
pub struct DecodeGate {
    generation: u32,
    last: u64,
    synchronized: bool,
    requested: bool,
}
impl DecodeGate {
    pub(crate) fn last_sequence(&self) -> u64 {
        self.last
    }
    pub(crate) fn awaiting_keyframe(&self) -> bool {
        !self.synchronized && self.requested
    }
    pub(crate) fn expired_frame(&mut self) -> DecodeDecision {
        self.synchronized = false;
        if self.requested {
            DecodeDecision::Drop
        } else {
            self.requested = true;
            DecodeDecision::RequestKeyframe
        }
    }
    pub fn new(generation: u32) -> Self {
        Self {
            generation,
            last: 0,
            synchronized: false,
            requested: false,
        }
    }
    pub fn frame(&mut self, h: MediaHeader) -> DecodeDecision {
        if h.generation != self.generation || h.sequence <= self.last {
            return DecodeDecision::Drop;
        }
        if h.kind == MediaKind::Opus {
            self.last = h.sequence;
            return DecodeDecision::Decode;
        }
        if h.keyframe {
            self.synchronized = true;
            self.requested = false;
            self.last = h.sequence;
            return DecodeDecision::Decode;
        }
        if self.synchronized && h.sequence == self.last + 1 {
            self.last = h.sequence;
            return DecodeDecision::Decode;
        }
        self.synchronized = false;
        if self.requested {
            DecodeDecision::Drop
        } else {
            self.requested = true;
            DecodeDecision::RequestKeyframe
        }
    }
    pub fn decoder_failed(&mut self) {
        self.synchronized = false;
        self.requested = false;
    }
}

/// A bounded latest-frame mailbox. Producers cannot build latency behind a decoder.
pub struct LatestFrame {
    pending: Option<(Instant, EncodedFrame)>,
    max_age: Duration,
}
impl LatestFrame {
    pub fn new(max_age: Duration) -> Self {
        Self {
            pending: None,
            max_age,
        }
    }
    pub fn replace(&mut self, frame: EncodedFrame, now: Instant) -> bool {
        self.pending.replace((now, frame)).is_some()
    }
    pub fn take(&mut self, now: Instant) -> Option<EncodedFrame> {
        self.pending.take().and_then(|(at, f)| {
            if now < f.deadline && now.saturating_duration_since(at) <= self.max_age {
                Some(f)
            } else {
                None
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn header(sequence: u64) -> MediaHeader {
        MediaHeader {
            kind: MediaKind::H264,
            keyframe: true,
            stream: 1,
            generation: 1,
            sequence,
            frame_bytes: 0,
            part: 0,
            parts: 0,
            captured_us: 0,
        }
    }
    #[test]
    fn nack_waits_for_observed_holes_or_a_stalled_tail() {
        let now = Instant::now();
        let packets = fragment(header(1), Bytes::from(vec![7; 5000]))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        let mut receiver = Reassembler::new(1, 1, Duration::from_millis(250)).unwrap();
        receiver.push(packets[0].clone(), now).unwrap();
        assert!(
            receiver
                .missing(now + Duration::from_millis(12), Duration::from_millis(5))
                .is_empty()
        );
        receiver
            .push(packets[2].clone(), now + Duration::from_millis(15))
            .unwrap();
        assert_eq!(
            receiver.missing(now + Duration::from_millis(20), Duration::from_millis(5))[0].1,
            vec![1]
        );
        let tail = receiver.missing(now + Duration::from_millis(50), Duration::from_millis(5));
        assert_eq!(tail[0].1, vec![1, 3, 4]);
    }
    #[test]
    fn reorder_duplicate_expiry_and_replay() {
        let now = Instant::now();
        let data = Bytes::from(vec![42; 5000]);
        let packets: Vec<_> = fragment(header(1), data.clone())
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut r = Reassembler::new(1, 1, Duration::from_millis(80)).unwrap();
        for packet in packets.iter().rev().skip(1) {
            assert!(r.push(packet.clone(), now).unwrap().is_none());
        }
        assert!(r.push(packets[1].clone(), now).unwrap().is_none());
        assert_eq!(
            r.push(packets.last().unwrap().clone(), now)
                .unwrap()
                .unwrap()
                .data,
            data
        );
        assert_eq!(r.reserved_bytes(), 0);
        assert!(r.push(packets[0].clone(), now).unwrap().is_none());
        let incomplete = fragment(header(2), Bytes::from(vec![7; 5000]))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        r.push(incomplete, now).unwrap();
        assert_eq!(r.reserved_bytes(), 5000);
        r.expire(now + Duration::from_millis(81));
        assert_eq!(r.reserved_bytes(), 0);
    }
    #[test]
    fn hostile_packets_cannot_exceed_memory_budget() {
        let now = Instant::now();
        let mut r = Reassembler::new(1, 1, Duration::from_millis(80)).unwrap();
        for seq in 1..=2 {
            r.push(
                fragment(header(seq), Bytes::from(vec![0; MAX_FRAME_BYTES]))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap(),
                now,
            )
            .unwrap();
        }
        assert!(matches!(
            r.push(
                fragment(header(3), Bytes::from(vec![0; 5000]))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap(),
                now
            ),
            Err(MediaError::Capacity)
        ));
        assert_eq!(r.reserved_bytes(), MAX_ASSEMBLY_BYTES);
    }
    #[test]
    fn missing_reference_requires_keyframe() {
        let mut gate = DecodeGate::new(1);
        let mut h = header(1);
        assert_eq!(gate.frame(h), DecodeDecision::Decode);
        h.keyframe = false;
        h.sequence = 3;
        assert_eq!(gate.frame(h), DecodeDecision::RequestKeyframe);
        h.sequence = 4;
        assert_eq!(gate.frame(h), DecodeDecision::Drop);
        h.sequence = 5;
        h.keyframe = true;
        assert_eq!(gate.frame(h), DecodeDecision::Decode);
    }
}
