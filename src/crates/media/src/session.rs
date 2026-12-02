//! The media session owns all real-time decisions. Transport only executes them.
use crate::{
    DecodeDecision, DecodeGate, EncodedFrame, MediaError, Reassembler,
    fec::{RepairBlock, Shard, encode},
    flow::{BandwidthBudget, CongestionController, Feedback, Pacer},
    fragment,
    retired::RetiredSequences,
};
use bytes::Bytes;
use foldvia_protocol::{MEDIA_WIRE_OVERHEAD, MediaHeader, MediaKind};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAX_GROUPS: usize = 64;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketKind {
    Media,
    Fec,
}
pub struct ScheduledPacket {
    pub kind: PacketKind,
    pub data: Bytes,
    pub ready: Instant,
    pub deadline: Instant,
}
struct CachedFrame {
    packets: Vec<Bytes>,
    bytes: usize,
    deadline: Instant,
}
struct StreamState {
    generation: u32,
    kind: MediaKind,
    reassembler: Reassembler,
    decoder: DecodeGate,
    pending: BTreeMap<u64, EncodedFrame>,
    pending_bytes: usize,
}
impl StreamState {
    fn new(stream: u16, generation: u32, kind: MediaKind) -> Result<Self, MediaError> {
        Ok(Self {
            generation,
            kind,
            reassembler: Reassembler::new(stream, generation, Duration::from_millis(250))?,
            decoder: DecodeGate::new(generation),
            pending: BTreeMap::new(),
            pending_bytes: 0,
        })
    }
    fn drain(&mut self, now: Instant, output: &mut Vec<(DecodeDecision, EncodedFrame)>) {
        while let Some((&first, frame)) = self.pending.first_key_value() {
            let expected = self.decoder.last_sequence().saturating_add(1);
            let sequence = if first == expected
                || frame.header.keyframe
                || frame.header.kind == foldvia_protocol::MediaKind::Opus
                || self.decoder.awaiting_keyframe()
                || now >= frame.deadline
                || self.reassembler.is_retired(expected)
            {
                first
            } else if let Some((&sequence, _)) =
                self.pending.iter().find(|(_, f)| f.header.keyframe)
            {
                sequence
            } else {
                break;
            };
            let frame = self
                .pending
                .remove(&sequence)
                .expect("selected pending frame");
            self.pending_bytes -= frame.data.len();
            if frame.header.keyframe {
                self.pending.retain(|seq, f| {
                    if *seq < sequence {
                        self.pending_bytes -= f.data.len();
                        false
                    } else {
                        true
                    }
                });
                self.reassembler.discard_before(sequence);
            }
            let decision = if now >= frame.deadline {
                if self.kind == MediaKind::Opus {
                    DecodeDecision::Drop
                } else {
                    self.decoder.expired_frame()
                }
            } else {
                self.decoder.frame(frame.header)
            };
            if decision != DecodeDecision::Drop {
                output.push((decision, frame));
            }
        }
    }
}
#[derive(Clone, Debug)]
pub struct Nack {
    pub stream: u16,
    pub generation: u32,
    pub sequence: u64,
    pub missing: Vec<u16>,
}
pub struct MediaSession {
    audio_reserve: u64,
    ceiling: Option<u64>,
    wire_overhead: usize,
    started_sending: bool,
    controller: CongestionController,
    pacer: Pacer,
    streams: BTreeMap<u16, StreamState>,
    cache: BTreeMap<(u16, u32, u64), CachedFrame>,
    cache_bytes: usize,
    repairs: BTreeMap<u64, (Instant, RepairBlock)>,
    completed_groups: RetiredSequences,
    next_group: u64,
    demand: u64,
    parity: usize,
    repair_window: Instant,
    repair_spent: u64,
}
impl MediaSession {
    pub fn new(
        stream: u16,
        generation: u32,
        kind: MediaKind,
        now: Instant,
    ) -> Result<Self, MediaError> {
        Ok(Self {
            audio_reserve: 0,
            ceiling: None,
            wire_overhead: MEDIA_WIRE_OVERHEAD,
            started_sending: false,
            controller: CongestionController::new(125000, 1000000, 12500000, now).unwrap(),
            pacer: Pacer::new(125000, now).unwrap(),
            streams: BTreeMap::from([(stream, StreamState::new(stream, generation, kind)?)]),
            cache: BTreeMap::new(),
            cache_bytes: 0,
            repairs: BTreeMap::new(),
            completed_groups: RetiredSequences::new(),
            next_group: 0,
            demand: 1_000_000,
            parity: 1,
            repair_window: now,
            repair_spent: 0,
        })
    }
    /// Retain codec/stream generations and caches, but retire estimates from the old path.
    pub fn path_changed(&mut self, now: Instant) {
        self.controller.path_changed(now);
        self.pacer = Pacer::new(125000, now).unwrap();
        self.started_sending = false;
    }
    /// The selected transport supplies its actual envelope cost once, before
    /// any pacing or repair reservation is made.
    pub fn with_wire_overhead(mut self, overhead: usize) -> Result<Self, MediaError> {
        if overhead < MEDIA_WIRE_OVERHEAD
            || foldvia_protocol::MAX_MEDIA_PACKET_BYTES + 13 + overhead > 1280 - 40 - 8
        {
            return Err(MediaError::Metadata);
        }
        self.wire_overhead = overhead;
        Ok(self)
    }
    /// Native media shares one path controller; audio is reserved before video pacing.
    pub fn register_stream(
        &mut self,
        stream: u16,
        generation: u32,
        kind: MediaKind,
    ) -> Result<(), MediaError> {
        if self
            .streams
            .get(&stream)
            .is_some_and(|s| s.generation >= generation)
            || !self.streams.contains_key(&stream) && self.streams.len() >= 8
        {
            return Err(MediaError::Metadata);
        }
        let state = StreamState::new(stream, generation, kind)?;
        self.streams.insert(stream, state);
        self.cache.retain(|(id, _, _), cached| {
            if *id == stream {
                self.cache_bytes -= cached.bytes;
                false
            } else {
                true
            }
        });
        Ok(())
    }
    pub fn budget(&self, now: Instant) -> BandwidthBudget {
        let mut budget = self.path_budget(now);
        if let Some(ceiling) = self.ceiling {
            let media = budget.media_bytes_per_second.min(ceiling);
            budget.bulk_bytes_per_second += budget.media_bytes_per_second - media;
            budget.media_bytes_per_second = media;
            budget.repair_bytes_per_second = budget.repair_bytes_per_second.min(media / 5);
        }
        budget
    }
    pub fn path_budget(&self, now: Instant) -> BandwidthBudget {
        self.controller
            .budget(now, self.demand.saturating_add(self.audio_reserve))
    }
    pub fn reserve_audio(&mut self, bytes_per_second: u64, now: Instant) {
        self.audio_reserve = bytes_per_second;
        self.pacer.set_rate(self.video_rate(now));
    }
    fn video_rate(&self, now: Instant) -> u64 {
        self.budget(now)
            .media_bytes_per_second
            .saturating_sub(self.audio_reserve)
            .max(1)
    }
    pub fn set_ceiling(&mut self, ceiling: Option<u64>, now: Instant) {
        self.ceiling = ceiling;
        self.pacer.set_rate(self.video_rate(now));
    }
    pub fn encoder_bytes_per_second(&self, now: Instant) -> u64 {
        let wire = self
            .controller
            .budget(now, u64::MAX)
            .media_bytes_per_second
            .min(self.ceiling.unwrap_or(u64::MAX))
            .saturating_sub(self.audio_reserve);
        wire * (foldvia_protocol::MAX_MEDIA_PACKET_BYTES - foldvia_protocol::MEDIA_HEADER_BYTES)
            as u64
            * 8
            / ((foldvia_protocol::MAX_MEDIA_PACKET_BYTES + 13 + self.wire_overhead) as u64
                * (8 + self.parity as u64))
    }
    pub fn decoder_backpressure(
        &mut self,
        stream: u16,
        generation: u32,
    ) -> Result<bool, MediaError> {
        let state = self.streams.get_mut(&stream).ok_or(MediaError::Metadata)?;
        if state.generation != generation {
            return Err(MediaError::Metadata);
        }
        state.pending.clear();
        state.pending_bytes = 0;
        state.reassembler.discard_all();
        Ok(state.decoder.expired_frame() == DecodeDecision::RequestKeyframe)
    }
    pub fn feedback(&mut self, report: Feedback, now: Instant) -> bool {
        if !self.controller.report(report, now) {
            return false;
        }
        self.parity = if report.lost_packets as u64 * 100 > report.received_packets as u64 * 5 {
            2
        } else {
            1
        };
        self.pacer.set_rate(self.video_rate(now));
        true
    }
    pub fn set_demand(&mut self, bytes_per_second: u64, now: Instant) {
        self.demand = bytes_per_second.min(12_500_000);
        self.pacer.set_rate(self.video_rate(now));
    }
    /// The actor has discarded every outstanding scheduled packet. Release
    /// their pacing debt before scheduling an independent IDR. Sent fragments
    /// remain repairable until their original deadline; abandoning the local
    /// send queue does not mean the receiver has abandoned its reference chain.
    pub fn discard_outbound(&mut self, now: Instant) {
        self.expire(now);
        self.pacer = Pacer::new(self.video_rate(now), now).unwrap();
    }
    pub fn prepare(
        &mut self,
        header: MediaHeader,
        data: Bytes,
        now: Instant,
        deadline: Instant,
        fec: bool,
    ) -> Result<Vec<ScheduledPacket>, MediaError> {
        self.expire(now);
        if self
            .streams
            .get(&header.stream)
            .is_none_or(|s| s.generation != header.generation || s.kind != header.kind)
        {
            return Err(MediaError::Metadata);
        }
        if !self.started_sending {
            self.controller.begin_media(now);
            self.pacer.set_rate(self.video_rate(now));
        }
        let packets: Vec<_> = fragment(header, data)?.collect::<Result<_, _>>()?;
        let bytes = packets.iter().map(Bytes::len).sum::<usize>();
        if bytes > CACHE_BYTES {
            return Err(MediaError::Capacity);
        }
        let mut wire = Vec::new();
        if fec {
            for group in packets.chunks(8) {
                self.next_group = self.next_group.checked_add(1).ok_or(MediaError::Capacity)?;
                for shard in encode(self.next_group, group, self.parity)? {
                    wire.push((PacketKind::Fec, shard.wire()?));
                }
            }
        } else {
            wire.extend(
                packets
                    .iter()
                    .cloned()
                    .map(|data| (PacketKind::Media, data)),
            );
        }
        let mut tentative = self.pacer.clone();
        let mut scheduled = Vec::with_capacity(wire.len());
        for (kind, data) in wire {
            // Include the send-clock echo and AEAD envelope. Repair shares pacing.
            let ready = tentative
                .reserve(data.len() + self.wire_overhead, now, deadline)
                .ok_or(MediaError::Capacity)?;
            scheduled.push(ScheduledPacket {
                kind,
                data,
                ready,
                deadline,
            });
        }
        while self.cache_bytes + bytes > CACHE_BYTES || self.cache.len() >= 8 {
            let Some((_, old)) = self.cache.pop_first() else {
                break;
            };
            self.cache_bytes -= old.bytes;
        }
        if let Some(old) = self.cache.insert(
            (header.stream, header.generation, header.sequence),
            CachedFrame {
                packets,
                bytes,
                deadline,
            },
        ) {
            self.cache_bytes -= old.bytes;
        }
        self.cache_bytes += bytes;
        self.pacer = tentative;
        self.started_sending = true;
        Ok(scheduled)
    }
    pub fn repair(
        &mut self,
        nack: &Nack,
        now: Instant,
    ) -> Result<Vec<ScheduledPacket>, MediaError> {
        self.expire(now);
        if nack.missing.len() > 64 {
            return Err(MediaError::Capacity);
        }
        if now.saturating_duration_since(self.repair_window) >= Duration::from_secs(1) {
            self.repair_window = now;
            self.repair_spent = 0;
        }
        let limit = self.budget(now).repair_bytes_per_second;
        let Some(frame) = self
            .cache
            .get(&(nack.stream, nack.generation, nack.sequence))
        else {
            return Ok(vec![]);
        };
        let mut unique = nack.missing.clone();
        unique.sort_unstable();
        unique.dedup();
        let mut tentative = self.pacer.clone();
        let mut scheduled = Vec::new();
        let mut spent = self.repair_spent;
        for part in unique {
            let data = frame
                .packets
                .get(part as usize)
                .ok_or(MediaError::Metadata)?
                .clone();
            let cost = data.len() as u64 + self.wire_overhead as u64;
            // A tight repair budget must not reject the whole NACK: repairing
            // the shards that fit is strictly better for the receiver than
            // waiting for the next keyframe, and the rest can be asked again.
            if spent + cost > limit {
                break;
            }
            let Some(ready) =
                tentative.reserve(data.len() + self.wire_overhead, now, frame.deadline)
            else {
                break;
            };
            spent += cost;
            scheduled.push(ScheduledPacket {
                kind: PacketKind::Media,
                data,
                ready,
                deadline: frame.deadline,
            });
        }
        self.pacer = tentative;
        self.repair_spent = spent;
        Ok(scheduled)
    }
    pub fn receive(
        &mut self,
        kind: PacketKind,
        packet: Bytes,
        now: Instant,
    ) -> Result<Vec<(DecodeDecision, EncodedFrame)>, MediaError> {
        self.expire(now);
        let mut output = Vec::new();
        let packets = if kind == PacketKind::Fec {
            let shard = Shard::parse(packet)?;
            let id = shard.group;
            // Late parity and retransmitted shards must not reopen a completed
            // group and occupy another repair slot. This bounded window also
            // rejects stale groups without retaining per-group allocations.
            if self.completed_groups.contains(id) {
                return Ok(output);
            }
            if !self.repairs.contains_key(&id) {
                if self.repairs.len() >= MAX_GROUPS {
                    return Err(MediaError::Capacity);
                }
                self.repairs.insert(
                    id,
                    (
                        now + Duration::from_millis(100),
                        RepairBlock::new(shard.clone())?,
                    ),
                );
            }
            let repaired = self.repairs.get_mut(&id).unwrap().1.push(shard)?;
            if repaired.complete {
                self.repairs.remove(&id);
                self.completed_groups.insert(id);
            }
            repaired.packets
        } else {
            vec![packet]
        };
        for packet in packets {
            let (header, _) = MediaHeader::parse(packet.clone())?;
            let total: usize = self
                .streams
                .values()
                .map(|s| s.reassembler.reserved_bytes() + s.pending_bytes)
                .sum();
            let stream = self
                .streams
                .get_mut(&header.stream)
                .ok_or(MediaError::Metadata)?;
            if header.generation < stream.generation {
                continue;
            }
            if header.generation != stream.generation || header.kind != stream.kind {
                return Err(MediaError::Metadata);
            }
            if header.sequence <= stream.decoder.last_sequence()
                || stream.pending.contains_key(&header.sequence)
            {
                continue;
            }
            if stream.pending.len() >= crate::MAX_INCOMPLETE_FRAMES
                && !stream.reassembler.contains(header.sequence)
                && header.sequence != stream.decoder.last_sequence().saturating_add(1)
                && !header.keyframe
            {
                return Err(MediaError::Capacity);
            }
            if !stream.reassembler.contains(header.sequence)
                && total + header.frame_bytes as usize > crate::MAX_ASSEMBLY_BYTES
            {
                return Err(MediaError::Capacity);
            }
            if let Some(frame) = stream.reassembler.push(packet, now)? {
                stream.pending_bytes += frame.data.len();
                stream.pending.insert(frame.header.sequence, frame);
            }
        }
        for stream in self.streams.values_mut() {
            stream.drain(now, &mut output);
        }
        Ok(output)
    }
    /// Drive deadline recovery even when no further media packet arrives.
    pub fn poll(&mut self, now: Instant) -> Vec<(DecodeDecision, EncodedFrame)> {
        self.expire(now);
        let mut output = Vec::new();
        for stream in self.streams.values_mut() {
            stream.drain(now, &mut output);
        }
        output
    }
    pub fn missing(&mut self, now: Instant, rtt: Duration) -> Vec<Nack> {
        self.streams
            .iter_mut()
            .flat_map(|(id, s)| {
                s.reassembler
                    .missing(now, rtt)
                    .into_iter()
                    .map(|(sequence, missing)| Nack {
                        stream: *id,
                        generation: s.generation,
                        sequence,
                        missing,
                    })
            })
            .collect()
    }
    fn expire(&mut self, now: Instant) {
        self.pacer.set_rate(self.video_rate(now));
        self.cache.retain(|_, frame| {
            if now >= frame.deadline {
                self.cache_bytes -= frame.bytes;
                false
            } else {
                true
            }
        });
        self.repairs.retain(|_, (expiry, _)| *expiry > now);
        for stream in self.streams.values_mut() {
            stream.reassembler.expire(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foldvia_protocol::MediaKind;
    fn video_packets(sequence: u64, keyframe: bool, size: usize) -> Vec<Bytes> {
        fragment(
            MediaHeader {
                kind: MediaKind::H264,
                keyframe,
                stream: 1,
                generation: 1,
                sequence,
                frame_bytes: 0,
                part: 0,
                parts: 0,
                captured_us: 0,
            },
            Bytes::from(vec![sequence as u8; size]),
        )
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }
    #[test]
    fn startup_can_schedule_a_realistic_keyframe_before_first_feedback() {
        let now = Instant::now();
        let mut sender = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        let (header, _) = MediaHeader::parse(video_packets(1, true, 100).remove(0)).unwrap();
        let scheduled = sender
            .prepare(
                header,
                Bytes::from(vec![1; 96 * 1024]),
                now,
                now + Duration::from_millis(250),
                true,
            )
            .unwrap();
        assert!(!scheduled.is_empty());
        assert_eq!(sender.budget(now).bulk_bytes_per_second, 0);
    }
    #[test]
    fn independent_keyframe_releases_pacing_but_retains_unexpired_repairs() {
        let now = Instant::now();
        let mut sender = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        let (mut header, _) = MediaHeader::parse(video_packets(1, true, 100).remove(0)).unwrap();
        let data = Bytes::from(vec![1; 96 * 1024]);
        let first = sender
            .prepare(
                header,
                data.clone(),
                now,
                now + Duration::from_millis(250),
                true,
            )
            .unwrap();
        assert!(first.last().unwrap().ready > now + Duration::from_millis(100));
        let cached_bytes = sender.cache_bytes;
        sender.discard_outbound(now);
        let nack = Nack {
            stream: 1,
            generation: 1,
            sequence: 1,
            missing: vec![0],
        };
        assert_eq!(sender.cache_bytes, cached_bytes);
        header.sequence = 2;
        let second = sender
            .prepare(header, data, now, now + Duration::from_millis(250), true)
            .unwrap();
        assert_eq!(second.first().unwrap().ready, now);
        assert_eq!(sender.repair(&nack, now).unwrap().len(), 1);
        assert!(
            sender
                .repair(&nack, now + Duration::from_millis(251))
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn slow_codec_initialization_does_not_consume_the_first_frame_budget() {
        let created = Instant::now();
        let now = created + Duration::from_secs(4);
        let mut sender = MediaSession::new(1, 1, MediaKind::H264, created).unwrap();
        let (header, _) = MediaHeader::parse(video_packets(1, true, 100).remove(0)).unwrap();
        let packets = sender
            .prepare(
                header,
                Bytes::from(vec![3; 96 * 1024]),
                now,
                now + Duration::from_millis(250),
                true,
            )
            .unwrap();
        assert!(!packets.is_empty());
        assert_eq!(sender.budget(now).bulk_bytes_per_second, 0);
        assert_eq!(
            sender
                .budget(now + Duration::from_secs(3))
                .media_bytes_per_second,
            112500
        );
    }
    #[test]
    fn expired_reference_requests_one_keyframe_and_cannot_be_resurrected() {
        let now = Instant::now();
        let mut receiver = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        receiver
            .receive(
                PacketKind::Media,
                video_packets(1, true, 100).remove(0),
                now,
            )
            .unwrap();
        let reference = video_packets(2, false, 4000);
        receiver
            .receive(PacketKind::Media, reference[0].clone(), now)
            .unwrap();
        receiver
            .receive(
                PacketKind::Media,
                video_packets(3, false, 100).remove(0),
                now + Duration::from_millis(5),
            )
            .unwrap();
        let output = receiver.poll(now + Duration::from_millis(251));
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].0, DecodeDecision::RequestKeyframe);
        for packet in reference {
            assert!(
                receiver
                    .receive(PacketKind::Media, packet, now + Duration::from_millis(252))
                    .unwrap()
                    .is_empty()
            );
        }
        assert_eq!(receiver.streams[&1].reassembler.reserved_bytes(), 0);
        assert_eq!(receiver.streams[&1].pending_bytes, 0);
        assert!(
            receiver
                .receive(
                    PacketKind::Media,
                    video_packets(4, false, 100).remove(0),
                    now + Duration::from_millis(253)
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(receiver.streams[&1].pending_bytes, 0);
        let output = receiver
            .receive(
                PacketKind::Media,
                video_packets(5, true, 100).remove(0),
                now + Duration::from_millis(254),
            )
            .unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].0, DecodeDecision::Decode);
    }
    #[test]
    fn a_new_keyframe_bypasses_missing_dependencies_and_releases_old_work() {
        let now = Instant::now();
        let mut receiver = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        receiver
            .receive(
                PacketKind::Media,
                video_packets(1, true, 100).remove(0),
                now,
            )
            .unwrap();
        receiver
            .receive(
                PacketKind::Media,
                video_packets(2, false, 4000).remove(0),
                now,
            )
            .unwrap();
        receiver
            .receive(
                PacketKind::Media,
                video_packets(3, false, 100).remove(0),
                now,
            )
            .unwrap();
        let output = receiver
            .receive(
                PacketKind::Media,
                video_packets(4, true, 100).remove(0),
                now,
            )
            .unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].1.header.sequence, 4);
        assert_eq!(output[0].0, DecodeDecision::Decode);
        assert_eq!(receiver.streams[&1].pending_bytes, 0);
        assert_eq!(receiver.streams[&1].reassembler.reserved_bytes(), 0);
    }
    #[test]
    fn bounded_receiver_backpressure_retires_old_work_and_accepts_a_new_keyframe() {
        let now = Instant::now();
        let mut receiver = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        receiver
            .receive(
                PacketKind::Media,
                video_packets(1, true, 100).remove(0),
                now,
            )
            .unwrap();
        // Missing reference 2 holds eight completed dependent frames. Receiving
        // its first fragment also reserves incomplete assembly memory.
        for sequence in 3..=10 {
            assert!(
                receiver
                    .receive(
                        PacketKind::Media,
                        video_packets(sequence, false, 100).remove(0),
                        now
                    )
                    .unwrap()
                    .is_empty()
            );
        }
        let reference = video_packets(2, false, 4000);
        assert!(
            receiver
                .receive(PacketKind::Media, reference[0].clone(), now)
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            receiver.receive(
                PacketKind::Media,
                video_packets(11, false, 100).remove(0),
                now
            ),
            Err(MediaError::Capacity)
        ));
        assert!(receiver.decoder_backpressure(1, 1).unwrap());
        assert_eq!(receiver.streams[&1].pending_bytes, 0);
        assert_eq!(receiver.streams[&1].reassembler.reserved_bytes(), 0);
        assert!(
            !receiver.decoder_backpressure(1, 1).unwrap(),
            "one reset per recovery episode"
        );
        for packet in reference {
            assert!(
                receiver
                    .receive(PacketKind::Media, packet, now)
                    .unwrap()
                    .is_empty()
            );
        }
        assert_eq!(
            receiver.streams[&1].reassembler.reserved_bytes(),
            0,
            "late fragments must not resurrect retired work"
        );
        assert!(
            receiver
                .receive(
                    PacketKind::Media,
                    video_packets(11, false, 100).remove(0),
                    now
                )
                .unwrap()
                .is_empty()
        );
        let recovered = receiver
            .receive(
                PacketKind::Media,
                video_packets(12, true, 100).remove(0),
                now,
            )
            .unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].0, DecodeDecision::Decode);
        assert_eq!(recovered[0].1.header.sequence, 12);
    }
    #[test]
    fn complete_waiting_frames_share_the_assembly_memory_budget() {
        let now = Instant::now();
        let mut receiver = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        for sequence in [2, 3] {
            for packet in video_packets(sequence, false, foldvia_protocol::MAX_FRAME_BYTES) {
                assert!(
                    receiver
                        .receive(PacketKind::Media, packet, now)
                        .unwrap()
                        .is_empty()
                );
            }
        }
        assert!(matches!(
            receiver.receive(
                PacketKind::Media,
                video_packets(4, false, 100).remove(0),
                now
            ),
            Err(MediaError::Capacity)
        ));
        assert_eq!(
            receiver.streams[&1].pending_bytes,
            crate::MAX_ASSEMBLY_BYTES
        );
        assert_eq!(receiver.poll(now + Duration::from_millis(251)).len(), 1);
        assert_eq!(receiver.streams[&1].pending_bytes, 0);
    }
    #[test]
    fn future_delta_waits_for_nack_repair_of_its_reference() {
        let now = Instant::now();
        let mut receiver = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        let packets = |sequence, keyframe, length| {
            fragment(
                MediaHeader {
                    kind: MediaKind::H264,
                    keyframe,
                    stream: 1,
                    generation: 1,
                    sequence,
                    frame_bytes: 0,
                    part: 0,
                    parts: 0,
                    captured_us: 0,
                },
                Bytes::from(vec![sequence as u8; length]),
            )
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
        };
        for packet in packets(1, true, 100) {
            assert_eq!(
                receiver
                    .receive(PacketKind::Media, packet, now)
                    .unwrap()
                    .len(),
                1
            );
        }
        let reference = packets(2, false, 4000);
        for (part, packet) in reference.iter().enumerate() {
            if part != 1 {
                assert!(
                    receiver
                        .receive(PacketKind::Media, packet.clone(), now)
                        .unwrap()
                        .is_empty()
                );
            }
        }
        for packet in packets(3, false, 100) {
            assert!(
                receiver
                    .receive(PacketKind::Media, packet, now + Duration::from_millis(5))
                    .unwrap()
                    .is_empty()
            );
        }
        let nacks = receiver.missing(now + Duration::from_millis(20), Duration::from_millis(10));
        assert!(nacks.iter().any(|n| n.sequence == 2 && n.missing == [1]));
        let ready = receiver
            .receive(
                PacketKind::Media,
                reference[1].clone(),
                now + Duration::from_millis(25),
            )
            .unwrap();
        assert_eq!(
            ready
                .iter()
                .map(|(decision, frame)| {
                    assert_eq!(*decision, DecodeDecision::Decode);
                    frame.header.sequence
                })
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
    }
    #[test]
    fn late_parity_and_repeated_shards_cannot_reopen_completed_groups() {
        let now = Instant::now();
        let mut session = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        let header = MediaHeader {
            kind: MediaKind::H264,
            keyframe: true,
            stream: 1,
            generation: 1,
            sequence: 1,
            frame_bytes: 0,
            part: 0,
            parts: 0,
            captured_us: 0,
        };
        let packets: Vec<_> = fragment(header, Bytes::from(vec![23; 4000]))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let shards = encode(1, &packets, 2).unwrap();
        let mut decoded = 0;
        for shard in &shards {
            decoded += session
                .receive(PacketKind::Fec, shard.wire().unwrap(), now)
                .unwrap()
                .len();
        }
        assert_eq!(decoded, 1);
        assert!(session.repairs.is_empty());
        for shard in shards.iter().rev() {
            assert!(
                session
                    .receive(PacketKind::Fec, shard.wire().unwrap(), now)
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(session.repairs.is_empty());
    }
    #[test]
    fn streams_share_budget_but_not_sequence_or_decoder_state() {
        let now = Instant::now();
        let mut session = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        session.register_stream(2, 1, MediaKind::H264).unwrap();
        let header = MediaHeader {
            kind: MediaKind::H264,
            keyframe: true,
            stream: 1,
            generation: 1,
            sequence: 1,
            frame_bytes: 0,
            part: 0,
            parts: 0,
            captured_us: 0,
        };
        for stream in [1, 2] {
            session
                .prepare(
                    MediaHeader { stream, ..header },
                    Bytes::from(vec![stream as u8; 100]),
                    now,
                    now + Duration::from_millis(200),
                    false,
                )
                .unwrap();
        }
        for stream in [1, 2] {
            let repair = session
                .repair(
                    &Nack {
                        stream,
                        generation: 1,
                        sequence: 1,
                        missing: vec![0],
                    },
                    now,
                )
                .unwrap();
            assert_eq!(
                MediaHeader::parse(repair[0].data.clone()).unwrap().0.stream,
                stream
            );
        }
        session.register_stream(1, 2, MediaKind::H264).unwrap();
        assert!(
            session
                .repair(
                    &Nack {
                        stream: 1,
                        generation: 1,
                        sequence: 1,
                        missing: vec![0]
                    },
                    now
                )
                .unwrap()
                .is_empty()
        );
        assert!(session.register_stream(1, 1, MediaKind::H264).is_err());
    }
    #[test]
    fn unified_session_repairs_fec_and_bounds_nack_work() {
        let now = Instant::now();
        let mut sender = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        let mut receiver = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        let header = MediaHeader {
            kind: MediaKind::H264,
            keyframe: true,
            stream: 1,
            generation: 1,
            sequence: 1,
            frame_bytes: 0,
            part: 0,
            parts: 0,
            captured_us: 0,
        };
        let frame = Bytes::from(vec![3; 5000]);
        let scheduled = sender
            .prepare(
                header,
                frame.clone(),
                now,
                now + Duration::from_millis(200),
                true,
            )
            .unwrap();
        let mut decoded = Vec::new();
        for (i, p) in scheduled.into_iter().enumerate() {
            if i != 1 {
                decoded.extend(receiver.receive(p.kind, p.data, now).unwrap());
            }
        }
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].0, DecodeDecision::Decode);
        assert_eq!(decoded[0].1.data, frame);
        let mut nack = Nack {
            stream: 1,
            generation: 1,
            sequence: 1,
            missing: vec![65535],
        };
        assert!(sender.repair(&nack, now).is_err());
        nack.missing = vec![0; 65];
        assert!(sender.repair(&nack, now).is_err());
        nack.missing = vec![0];
        assert!(
            sender
                .repair(&nack, now + Duration::from_secs(1))
                .unwrap()
                .is_empty()
        );
    }
}
