//! One owner coordinates reliable negotiation, UDP pacing/feedback, codec work,
//! recovery and both directions' file budgets. Native workers execute decisions.
use super::{Options, Runtime, Source, VideoEnd, VideoError, VideoStatus, audio, codec};
use crate::{
    bulk::{BulkGate, BulkRate},
    peer::ConnectedPeer,
};
use foldvia_media::{
    DecodeDecision, EncodedFrame, MediaError,
    flow::Feedback,
    loss::LossTracker,
    session::{MediaSession, Nack, PacketKind, ScheduledPacket},
};
use foldvia_protocol::{MediaHeader, MediaKind, RateFeedback, video::*};
use foldvia_transport::{
    TransportError,
    hub::{MediaInbox, MediaLink},
    records::SecureStream,
    udp::{Purpose, ReceivedDatagram},
};
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};
const MEDIA_TIMEOUT: Duration = Duration::from_secs(5);
/// A control message may wait for a briefly stalled reliable stream, but a
/// permanently stuck one has to end the session instead of hiding the fault.
const CONTROL_SEND_TIMEOUT: Duration = Duration::from_secs(2);
/// Minimum spacing between host-initiated IDR requests.
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(500);

/// Outstanding media has its own delivery deadline. Healthy feedback can keep
/// estimating bandwidth, but cannot acknowledge video that never arrived.
pub(super) struct MediaDelivery {
    sent_us: u64,
    acknowledged_us: u64,
    pending_since: Option<Instant>,
}
impl MediaDelivery {
    pub(super) fn new(floor_us: u64) -> Self {
        Self {
            sent_us: floor_us,
            acknowledged_us: floor_us,
            pending_since: None,
        }
    }
    pub(super) fn sent(&mut self, sent_us: u64, now: Instant) {
        if sent_us > self.sent_us {
            self.sent_us = sent_us;
            self.pending_since.get_or_insert(now);
        }
    }
    pub(super) fn acknowledge(
        &mut self,
        received_us: Option<u64>,
        now: Instant,
    ) -> Result<(), VideoError> {
        let Some(received_us) = received_us else {
            return Ok(());
        };
        if received_us > self.sent_us {
            return Err("媒体回执超出已发送范围。".into());
        }
        if received_us > self.acknowledged_us {
            self.acknowledged_us = received_us;
            self.pending_since = (received_us < self.sent_us).then_some(now);
        }
        Ok(())
    }
    pub(super) fn check(&self, now: Instant) -> Result<(), VideoError> {
        if self
            .pending_since
            .is_some_and(|since| now.duration_since(since) > MEDIA_TIMEOUT)
        {
            return Err(VideoError::Unavailable("实时媒体送达超时。".into()));
        }
        Ok(())
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Starting,
    WaitingReady,
    Streaming,
    Paused,
}
impl Phase {
    fn check_deadlines(
        self,
        host: bool,
        phase_at: Instant,
        last_feedback: Instant,
        now: Instant,
    ) -> Result<(), VideoError> {
        if self != Self::Streaming
            && self != Self::Paused
            && now.duration_since(phase_at) > Duration::from_secs(10)
        {
            return Err("桌面配置确认超时。".into());
        }
        if host && self == Self::Streaming && now.duration_since(last_feedback) > MEDIA_TIMEOUT {
            return Err(VideoError::Unavailable("实时反馈通道超时。".into()));
        }
        Ok(())
    }
}
struct ReceiverStats {
    since: Instant,
    bytes: u64,
    packets: u32,
    reliable: u64,
    sequence: u64,
    loss: [Option<LossTracker>; 5],
    echo: Option<u64>,
    received: Instant,
    media_echo: Option<u64>,
}
impl ReceiverStats {
    fn new(now: Instant, reliable: u64) -> Self {
        Self {
            since: now,
            bytes: 0,
            packets: 0,
            reliable,
            sequence: 0,
            loss: std::array::from_fn(|_| None),
            echo: None,
            received: now,
            media_echo: None,
        }
    }
    fn record(&mut self, packet: &ReceivedDatagram, echo: Option<u64>, now: Instant) {
        self.bytes += packet.wire_bytes as u64;
        self.packets += 1;
        self.loss[packet.purpose as usize - 1]
            .get_or_insert_with(|| {
                LossTracker::after(packet.sequence.saturating_sub(1), Duration::from_millis(50))
            })
            .observe(packet.sequence, now);
        if let Some(echo) = echo {
            self.echo = Some(echo);
            self.received = now;
        }
    }
    fn report(&mut self, now: Instant, reliable: u64) -> Option<RateFeedback> {
        let interval = now.saturating_duration_since(self.since);
        let echo = self.echo?;
        if self.packets == 0 || interval < Duration::from_millis(50) {
            return None;
        }
        self.sequence += 1;
        let report = RateFeedback {
            sequence: self.sequence,
            received_bytes: self.bytes,
            reliable_received_bytes: reliable.saturating_sub(self.reliable),
            interval_us: interval.as_micros().min(u32::MAX as u128) as u32,
            lost_packets: self
                .loss
                .iter_mut()
                .filter_map(Option::as_mut)
                .fold(0u32, |total, loss| {
                    total.saturating_add(loss.take_lost(now))
                }),
            received_packets: self.packets,
            echo_sent_us: echo,
            ack_delay_us: now
                .saturating_duration_since(self.received)
                .as_micros()
                .min(u32::MAX as u128) as u32,
        };
        self.since = now;
        self.bytes = 0;
        self.packets = 0;
        self.reliable = reliable;
        Some(report)
    }
}
struct Session {
    commands: Option<mpsc::Receiver<super::Command>>,
    notices: Option<mpsc::Sender<super::Notice>>,
    updates: Option<watch::Receiver<Options>>,
    desired_request: VideoRequest,
    pending_request: Option<(u64, VideoRequest, Instant)>,
    request_revision: u64,
    pending_reconfigure: Option<bool>,
    cursor_shapes: Vec<CursorShape>,
    cursor_state: Option<CursorState>,
    audio: audio::Audio,
    link: Arc<MediaLink>,
    peer: Arc<ConnectedPeer>,
    host: bool,
    source: Source,
    request: VideoRequest,
    codecs: Vec<VideoCodec>,
    path_generation: u64,
    phase: Phase,
    generation: u32,
    format: Option<VideoFormat>,
    media: Option<MediaSession>,
    worker: codec::Worker,
    control: mpsc::Sender<VideoControl>,
    status: mpsc::Sender<VideoStatus>,
    gate: Arc<BulkGate>,
    started: Instant,
    phase_at: Instant,
    source_initializing: bool,
    last_feedback: Instant,
    delivery: MediaDelivery,
    last_rate: Instant,
    last_status: Instant,
    outbound: VecDeque<ScheduledPacket>,
    stats: ReceiverStats,
    decoder_epoch: u64,
    codec_bytes: usize,
    await_keyframe: bool,
    keyframe_requested_at: Option<Instant>,
    desired_bitrate: u32,
    demand: f64,
    demand_at: Instant,
    demand_bytes: u64,
    scheduled: u64,
    presented: u64,
    decoded: u64,
    first_present_us: Option<u64>,
    last_present: Option<Instant>,
    present_intervals: Vec<u32>,
    capture_counts: Option<[u64; 3]>,
    encoded_bytes: u64,
    video_wire_bytes: u64,
    dropped: u64,
    encoded: u64,
    keyframes: u64,
    keyframe_requests: u64,
    decoder_resets: u64,
    receive_capacity_drops: u64,
    encode_times: Vec<u32>,
    decode_times: Vec<u32>,
    input_blocked: Option<foldvia_protocol::input::InputBlockReason>,
}
enum Input {
    Command(Option<super::Command>),
    Configure(Option<Options>),
    Audio(audio::Event),
    Control(Result<VideoControl, TransportError>),
    Packet(Result<ReceivedDatagram, foldvia_transport::TransportError>),
    Codec(Option<codec::Event>),
    Tick,
    Send,
    Closed,
}

pub async fn run(
    peer: Arc<ConnectedPeer>,
    mut stream: SecureStream,
    mut incoming: MediaInbox,
    options: Options,
    gate: Arc<BulkGate>,
    status: mpsc::Sender<VideoStatus>,
    runtime: Runtime,
) -> Result<VideoEnd, VideoError> {
    if !peer.permissions().control {
        return Err("会话未获桌面访问授权。".into());
    }
    let options = runtime
        .updates
        .as_ref()
        .map(|updates| updates.borrow().clone())
        .unwrap_or(options);
    options.request.validate().map_err(|e| e.to_string())?;
    let host = peer.role() == foldvia_protocol::signaling::SessionRole::Host;
    let (tx, mut outgoing) = mpsc::channel::<VideoControl>(8);
    let (input, mut received) = mpsc::channel(8);
    let mut jobs = JoinSet::new();
    jobs.spawn(async move {
        loop {
            let message = stream.receiver.receive_json::<VideoControl>().await;
            let terminal = message.is_err() || matches!(&message, Ok(VideoControl::Stop));
            if input.send(message).await.is_err() {
                return Ok::<(), TransportError>(());
            }
            if terminal {
                // The actor must consume the terminal message before this
                // task can appear completed in the select loop.
                std::future::pending::<()>().await;
            }
        }
    });
    jobs.spawn(async move {
        while let Some(message) = outgoing.recv().await {
            let stop = matches!(message, VideoControl::Stop);
            stream.sender.send_json(&message).await?;
            if stop {
                break;
            }
        }
        Ok::<(), TransportError>(())
    });
    let now = Instant::now();
    let mut session = Session {
        commands: runtime.commands,
        notices: runtime.notices,
        updates: runtime.updates,
        desired_request: options.request,
        pending_request: None,
        request_revision: 0,
        pending_reconfigure: None,
        cursor_shapes: Vec::new(),
        cursor_state: None,
        audio: audio::Audio::new(runtime.services.audio, peer.permissions().audio, host),
        link: peer.media().map_err(|e| e.to_string())?.clone(),
        stats: ReceiverStats::new(now, peer.connection.stats().udp_rx.bytes),
        peer,
        host,
        source: options.source,
        request: options.request,
        phase: Phase::Idle,
        codecs: Vec::new(),
        path_generation: 0,
        generation: 0,
        format: None,
        media: None,
        worker: codec::Worker::start(runtime.services.inputs)?,
        control: tx,
        status,
        gate,
        started: now,
        phase_at: now,
        source_initializing: false,
        last_feedback: now,
        delivery: MediaDelivery::new(0),
        last_rate: now,
        last_status: now,
        outbound: VecDeque::new(),
        decoder_epoch: 0,
        codec_bytes: 0,
        await_keyframe: false,
        keyframe_requested_at: None,
        desired_bitrate: 0,
        demand: 64_000.0,
        demand_at: now,
        demand_bytes: 0,
        scheduled: 0,
        presented: 0,
        decoded: 0,
        first_present_us: None,
        last_present: None,
        present_intervals: Vec::new(),
        capture_counts: None,
        encoded_bytes: 0,
        video_wire_bytes: 0,
        dropped: 0,
        encoded: 0,
        keyframes: 0,
        keyframe_requests: 0,
        decoder_resets: 0,
        receive_capacity_drops: 0,
        encode_times: Vec::new(),
        decode_times: Vec::new(),
        input_blocked: None,
    };
    session
        .gate
        .update(BulkRate::Paused)
        .map_err(|e| e.to_string())?;
    if !host {
        session.worker.send(codec::Command::ProbeDecoders)?;
        session.phase = Phase::Starting;
    }
    let result = session.drive(&mut incoming, &mut received, &mut jobs).await;
    // Reliable closure can race any media send, not only the receive/control
    // branches. Classify at the point drive ends, before native cleanup can
    // change connection state; an unexplained State on a live carrier stays an
    // error instead of being hidden as a normal stop.
    let result = match result {
        Err(VideoError::Transport(error)) => session.control_failure(error),
        other => other,
    };
    if matches!(result, Ok(VideoEnd::Stopped)) && session.peer.connection.close_reason().is_none() {
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            session
                .control
                .send(VideoControl::Stop)
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))?;
            jobs.join_next()
                .await
                .ok_or_else(|| TransportError::Connection("控制任务已结束。".into()))?
                .map_err(|e| TransportError::Connection(e.to_string()))?
        })
        .await;
    }
    // Keep reliable control streams alive until native cleanup has established
    // the final error. Otherwise EOF can beat the network-unavailable close and
    // make the other endpoint treat a recoverable outage as a terminal error.
    let shutdown = session.worker.shutdown().await;
    session
        .gate
        .update(BulkRate::QuicOnly)
        .map_err(|e| e.to_string())?;
    let result = match shutdown {
        Ok(()) => result,
        Err(error) => Err(VideoError::Fatal(format!("桌面流水线清理失败：{error}"))),
    };
    if let Err(error) = &result
        && error.recoverable(session.peer.connection.close_reason().is_some())
    {
        session.peer.close_media_unavailable();
    }
    jobs.abort_all();
    result
}
impl Session {
    fn reconfigure(&mut self, reopen: bool) -> Result<(), VideoError> {
        if self.phase == Phase::Idle {
            return Ok(());
        }
        if self.source_initializing {
            self.pending_reconfigure = Some(self.pending_reconfigure.unwrap_or(false) || reopen);
            return Ok(());
        }
        if self.phase != Phase::Paused {
            self.generation = self.generation.checked_add(1).ok_or("视频代次溢出。")?;
            self.open_source(!reopen)?;
        }
        Ok(())
    }
    async fn configure_viewer(&mut self) -> Result<(), VideoError> {
        if self.pending_request.is_none()
            && self.desired_request != self.request
            && matches!(self.phase, Phase::Streaming | Phase::Paused)
        {
            let revision = self
                .request_revision
                .checked_add(1)
                .ok_or("画质修订号溢出。")?;
            self.send_control(VideoControl::Configure {
                revision,
                request: self.desired_request,
            })
            .await?;
            self.pending_request = Some((revision, self.desired_request, Instant::now()));
            if self.phase != Phase::Paused {
                self.phase = Phase::Starting;
                self.phase_at = Instant::now();
            }
        }
        Ok(())
    }
    async fn media_notice(&self, notice: super::Notice) {
        if let Some(sender) = &self.notices {
            let _ = sender.send(notice).await;
        }
    }
    /// Control only capabilities admitted by this carrier. Adding authority
    /// belongs to the actor's fresh signed-session workflow.
    async fn command(&mut self, command: super::Command) -> Result<(), VideoError> {
        match command {
            super::Command::RetryAudio
                if self.phase == Phase::Streaming && self.audio.enabled() =>
            {
                self.audio.retry(&self.control)?;
            }
            super::Command::RevokeAudio => {
                if self.host {
                    self.audio.revoke(&self.control)?;
                }
            }
            super::Command::SetAudioMuted(muted) => self.audio.set_muted(muted),
            super::Command::RetryAudio => {}
        }
        Ok(())
    }
    /// Reliable control is a bounded queue in front of a QUIC stream. A short
    /// stall must apply backpressure instead of ending the desktop session, but
    /// a permanently stuck stream still has to surface as a failure.
    async fn send_control(&self, message: VideoControl) -> Result<(), VideoError> {
        match tokio::time::timeout(CONTROL_SEND_TIMEOUT, self.control.send(message)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err("可靠控制通道已关闭。".into()),
            Err(_) => Err("可靠控制通道长时间阻塞。".into()),
        }
    }
    async fn feedback(&self, feedback: VideoFeedback) -> Result<(), VideoError> {
        let envelope = FeedbackEnvelope {
            sent_us: self.started.elapsed().as_micros() as u64,
            feedback,
        };
        let bytes = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
        self.link.send(Purpose::Feedback, &bytes).await?;
        Ok(())
    }
    async fn drive(
        &mut self,
        incoming: &mut MediaInbox,
        control: &mut mpsc::Receiver<Result<VideoControl, TransportError>>,
        jobs: &mut JoinSet<Result<(), TransportError>>,
    ) -> Result<VideoEnd, VideoError> {
        let mut ticker = tokio::time::interval(Duration::from_millis(10));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let ready = self
                .outbound
                .front()
                .map(|p| p.ready)
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
            let input = tokio::select! {
                message=control.recv()=>Input::Control(message.ok_or_else(||"可靠控制通道已关闭。".to_string())?),
                packet=incoming.receive()=>Input::Packet(packet),
                event=self.worker.events.recv()=>Input::Codec(event),
                audio=self.audio.event()=>Input::Audio(audio),
                command=async {match &mut self.commands {Some(commands)=>commands.recv().await,None=>std::future::pending().await}}=>Input::Command(command),
                configuration=async {match &mut self.updates {Some(updates)=>{
                    if updates.changed().await.is_ok() {Some(updates.borrow_and_update().clone())} else {None}
                },None=>std::future::pending().await}}=>Input::Configure(configuration),
                _=ticker.tick()=>Input::Tick,
                _=tokio::time::sleep_until(ready.into()),if !self.outbound.is_empty()=>Input::Send,
                _=self.peer.connection.closed()=>Input::Closed,
                task=jobs.join_next()=>{
                    let result=task.ok_or("控制任务已结束。")?.map_err(|e|e.to_string())?;
                    return match result {Err(error)=>self.control_failure(error),Ok(())=>Err("控制任务已结束。".into())};
                }
            };
            match input {
                Input::Configure(Some(options)) => {
                    options.request.validate().map_err(|e| e.to_string())?;
                    if self.host {
                        if options.source != self.source {
                            self.source = options.source;
                            self.reconfigure(true)?;
                        }
                    } else {
                        self.desired_request = options.request;
                        self.configure_viewer().await?;
                    }
                }
                Input::Configure(None) => self.updates = None,
                Input::Command(Some(command)) => {
                    self.command(command).await?;
                }
                Input::Command(None) => self.commands = None,
                Input::Audio(event) => {
                    self.audio
                        .handle(event, &self.gate, &self.link, &self.control)
                        .await?
                }
                Input::Closed => return Ok(VideoEnd::ConnectionClosed),
                Input::Control(message) => {
                    let message = match message {
                        Ok(message) => message,
                        Err(error) => return self.control_failure(error),
                    };
                    if !self.control(message).await? {
                        return Ok(VideoEnd::Stopped);
                    }
                }
                Input::Packet(Ok(packet)) => self.packet(packet).await?,
                Input::Packet(Err(error)) => return self.control_failure(error),
                Input::Codec(Some(event)) => {
                    if !self.codec(event).await? {
                        return Ok(VideoEnd::Stopped);
                    }
                }
                Input::Codec(None) => return Err("GPU 流水线已关闭。".into()),
                Input::Send => {
                    let packet = self.outbound.front_mut().unwrap();
                    if Instant::now() < packet.deadline {
                        match self
                            .gate
                            .media_ready(
                                packet.data.len() + self.link.wire_overhead(),
                                Instant::now(),
                                packet.deadline,
                            )
                            .map_err(|e| e.to_string())?
                        {
                            foldvia_media::qos::Admission::Ready => {}
                            foldvia_media::qos::Admission::Wait(at) => {
                                packet.ready = at;
                                continue;
                            }
                            foldvia_media::qos::Admission::Expired => {
                                packet.deadline = Instant::now();
                            }
                        }
                    }
                    let packet = self.outbound.pop_front().unwrap();
                    if Instant::now() >= packet.deadline {
                        self.outbound.clear();
                        self.media
                            .as_mut()
                            .unwrap()
                            .discard_outbound(Instant::now());
                        self.dropped += 1;
                        self.request_source_keyframe()?;
                        continue;
                    }
                    let purpose = match packet.kind {
                        PacketKind::Media => Purpose::Media,
                        PacketKind::Fec => Purpose::Fec,
                    };
                    let sent_us = self.started.elapsed().as_micros() as u64;
                    let bytes = self.link.send_timed(purpose, sent_us, &packet.data).await?;
                    self.video_wire_bytes += bytes as u64;
                    self.delivery.sent(sent_us, Instant::now());
                }
                Input::Tick => self.tick().await?,
            }
        }
    }
    fn control_failure(&self, error: TransportError) -> Result<VideoEnd, VideoError> {
        if matches!(
            error,
            TransportError::Connection(_)
                | TransportError::Quic(_)
                | TransportError::Io(_)
                | TransportError::State
        ) && self.peer.connection.close_reason().is_some()
        {
            return Ok(VideoEnd::ConnectionClosed);
        }
        Err(error.into())
    }
    async fn control(&mut self, message: VideoControl) -> Result<bool, VideoError> {
        let now = Instant::now();
        match message {
            // Legacy in-band requests cannot change the permissions already
            // admitted by the carrier. The app obtains a fresh signed session.
            VideoControl::AudioRequest if self.host => {
                self.send_control(VideoControl::AudioDenied).await?;
            }
            // Legacy messages cannot extend the carrier's signed authority.
            VideoControl::AudioGrant | VideoControl::AudioDenied if !self.host => {}
            VideoControl::AudioRetry { generation }
                if self.host
                    && generation == self.audio.generation()
                    && self.audio.enabled()
                    && self.phase == Phase::Streaming =>
            {
                self.audio.retry(&self.control)?
            }
            VideoControl::AudioRetry { generation }
                if self.host && generation <= self.audio.generation() => {}
            audio @ (VideoControl::AudioStart { .. }
            | VideoControl::AudioReady { .. }
            | VideoControl::AudioStop { .. }
            | VideoControl::AudioFailure { .. }) => {
                let enabled = self.audio.enabled();
                self.audio.control(audio, &self.control)?;
                if enabled && !self.audio.enabled() {
                    self.media_notice(super::Notice::AudioRevoked).await;
                }
            }
            VideoControl::InputStatus {
                generation,
                blocked,
            } if !self.host => {
                if generation == 0 || generation > self.generation {
                    return Err("输入状态属于尚未协商的视频配置。".into());
                }
                if generation == self.generation {
                    self.input_blocked = blocked;
                }
            }
            VideoControl::Input(batch) if self.host => {
                batch.validate().map_err(|e| e.to_string())?;
                if batch.generation > self.generation {
                    return Err("输入属于尚未协商的视频配置。".into());
                }
                if batch.generation == self.generation && self.phase == Phase::Streaming {
                    self.worker.input(batch)?;
                }
            }
            VideoControl::Stop => return Ok(false),
            VideoControl::Capabilities { decoders, cursors }
                if self.host && self.phase == Phase::Idle =>
            {
                self.codecs = VideoCodec::negotiate(&decoders).map_err(|e| e.to_string())?;
                if cursors.len() > 16 {
                    return Err("光标能力列表无效。".into());
                }
                self.cursor_shapes = cursors;
            }
            VideoControl::RejectFormat { generation, codec }
                if self.host
                    && generation == self.generation
                    && self.phase == Phase::WaitingReady =>
            {
                if self.format.as_ref().is_none_or(|f| f.codec != codec) {
                    return Err("无效格式拒绝。".into());
                }
                self.codecs.retain(|c| *c != codec);
                if self.codecs.is_empty() {
                    return Err("双方没有可配置的硬件编解码格式。".into());
                }
                self.generation = self.generation.checked_add(1).ok_or("视频代次溢出。")?;
                self.open_source(true)?;
            }
            VideoControl::RejectFormat { generation, .. }
                if self.host && generation > 0 && generation < self.generation => {}
            VideoControl::Start(request)
                if self.host && self.phase == Phase::Idle && !self.codecs.is_empty() =>
            {
                request.validate().map_err(|e| e.to_string())?;
                self.request = request;
                self.gate
                    .media_limit(request.bitrate as u64 / 8 * 14 / 10)
                    .map_err(|e| e.to_string())?;
                self.generation = 1;
                self.media = Some(
                    MediaSession::new(1, 1, MediaKind::H264, now)
                        .and_then(|media| media.with_wire_overhead(self.link.wire_overhead()))
                        .map_err(|e| e.to_string())?,
                );
                self.open_source(false)?;
            }
            VideoControl::Configure { revision, request }
                if self.host && self.phase != Phase::Idle =>
            {
                request.validate().map_err(|e| e.to_string())?;
                if self.request_revision.checked_add(1) != Some(revision) {
                    return Err("画质修订号无效。".into());
                }
                self.request_revision = revision;
                self.request = request;
                self.gate
                    .media_limit(request.bitrate as u64 / 8 * 14 / 10)
                    .map_err(|e| e.to_string())?;
                self.reconfigure(false)?;
            }
            VideoControl::Cursor { generation, state } if !self.host => {
                if generation == 0 || generation > self.generation {
                    return Err("光标属于尚未协商的视频配置。".into());
                }
                if generation == self.generation {
                    self.worker.set_cursor(generation, state);
                }
            }
            VideoControl::CursorFallback if self.host => {
                self.worker.cursor_fallback();
            }
            VideoControl::Ready { generation } if self.host && generation < self.generation => {}
            VideoControl::Ready { generation }
                if self.host && generation == self.generation && self.phase == Phase::Paused => {}
            VideoControl::Ready { generation }
                if self.host
                    && generation == self.generation
                    && self.phase == Phase::WaitingReady =>
            {
                self.worker.send(codec::Command::SourceReady(generation))?;
                self.phase = Phase::Streaming;
                self.phase_at = now;
                self.last_feedback = now;
                self.delivery = MediaDelivery::new(self.started.elapsed().as_micros() as u64);
                self.audio.start(&self.control)?;
            }
            VideoControl::Format { revision, format } if !self.host => {
                let request = if revision == self.request_revision {
                    self.request
                } else if let Some((pending, request, _)) = self.pending_request
                    && pending == revision
                {
                    request
                } else {
                    return Err("视频配置对应的画质修订号无效。".into());
                };
                format.validate(request).map_err(|e| e.to_string())?;
                if !self.codecs.contains(&format.codec) {
                    return Err("对方选择了未声明的解码格式。".into());
                }
                // An initialization cancelled by pause may consume a generation
                // without publishing a format. Freshness requires monotonicity.
                if format.generation <= self.generation {
                    return Err("视频配置代次过期。".into());
                }
                if revision != self.request_revision {
                    self.request = request;
                    self.request_revision = revision;
                    self.pending_request = None;
                }
                if let Some(media) = &mut self.media {
                    media
                        .register_stream(1, format.generation, format.codec.media_kind())
                        .map_err(|e| e.to_string())?;
                } else {
                    self.media = Some(
                        MediaSession::new(1, format.generation, format.codec.media_kind(), now)
                            .and_then(|media| media.with_wire_overhead(self.link.wire_overhead()))
                            .map_err(|e| e.to_string())?,
                    );
                }
                self.media.as_mut().unwrap().set_demand(0, now);
                self.generation = format.generation;
                self.cursor_state = None;
                self.stats.media_echo = None;
                self.input_blocked = None;
                self.codec_bytes = 0;
                // FIFO format replacement already drains the old decoder.
                // Atomic recovery here would recreate the old MFT immediately
                // before replacing it, doubling GPU setup on every resize.
                self.worker.send(codec::Command::ViewerFormat {
                    format: format.clone(),
                    files: self.peer.permissions().files && self.notices.is_some(),
                })?;
                self.format = Some(format);
                if self.phase != Phase::Paused {
                    self.phase = Phase::Starting;
                }
                self.phase_at = now;
            }
            VideoControl::Pause if self.host => {
                self.audio.suspend();
                if !self.source_initializing {
                    self.worker.send(codec::Command::PauseSource)?;
                }
                self.phase = Phase::Paused;
                self.outbound.clear();
                self.gate
                    .update(BulkRate::QuicOnly)
                    .map_err(|e| e.to_string())?;
            }
            VideoControl::Resume if self.host && self.phase == Phase::Paused => {
                if self.source_initializing {
                    // Coalesce visibility changes while a synchronous native
                    // codec initialization is in flight. Never queue more opens.
                    self.phase = Phase::Starting;
                } else {
                    self.generation = self.generation.checked_add(1).ok_or("视频代次溢出。")?;
                    self.open_source(false)?;
                }
            }
            VideoControl::Keyframe { generation } if self.host => {
                if generation == self.generation && self.phase == Phase::Streaming {
                    self.request_source_keyframe()?;
                }
            }
            VideoControl::Bitrate {
                generation,
                bitrate,
            } if !self.host => {
                if generation == self.generation {
                    if !(500_000..=self.request.bitrate).contains(&bitrate) {
                        return Err("无效视频码率。".into());
                    }
                    self.format.as_mut().ok_or("尚无视频配置。")?.bitrate = bitrate;
                }
            }
            _ => return Err("对端视频控制状态无效。".into()),
        }
        Ok(true)
    }
    fn open_source(&mut self, reconfigure: bool) -> Result<(), VideoError> {
        let now = Instant::now();
        let mut request = self.request;
        request.bitrate = request.bitrate.min(
            (self
                .media
                .as_ref()
                .ok_or("媒体状态缺失。")?
                .encoder_bytes_per_second(now)
                * 8)
            .clamp(500_000, u32::MAX as u64) as u32,
        );
        let command = if reconfigure {
            codec::Command::ReconfigureSource {
                generation: self.generation,
                request,
                codecs: self.codecs.clone(),
            }
        } else {
            codec::Command::OpenSource {
                generation: self.generation,
                request,
                source: self.source.clone(),
                codecs: self.codecs.clone(),
                cursors: self.cursor_shapes.clone(),
            }
        };
        self.worker.send(command)?;
        self.cursor_state = None;
        self.source_initializing = true;
        self.desired_bitrate = request.bitrate;
        self.phase = Phase::Starting;
        self.phase_at = now;
        self.outbound.clear();
        self.await_keyframe = true;
        Ok(())
    }
    fn request_source_keyframe(&mut self) -> Result<(), VideoError> {
        // A rejected frame must not turn into an IDR storm: requesting again is
        // only useful after the path had a chance to drain the previous one.
        let now = Instant::now();
        if self.host
            && !self.await_keyframe
            && self
                .keyframe_requested_at
                .is_none_or(|at| now.saturating_duration_since(at) >= KEYFRAME_REQUEST_INTERVAL)
        {
            self.worker.send(codec::Command::Keyframe)?;
            self.keyframe_requests += 1;
            self.await_keyframe = true;
            self.keyframe_requested_at = Some(now);
        }
        Ok(())
    }
    async fn recover_decoder(&mut self) -> Result<(), VideoError> {
        if let Some(media) = &mut self.media
            && media
                .decoder_backpressure(1, self.generation)
                .map_err(|e| e.to_string())?
        {
            self.decoder_epoch = self.worker.reset_decoder();
            self.decoder_resets += 1;
            self.codec_bytes = 0;
            self.feedback(VideoFeedback::Keyframe {
                generation: self.generation,
            })
            .await?;
        }
        Ok(())
    }
    async fn deliver(
        &mut self,
        frames: Vec<(DecodeDecision, EncodedFrame)>,
    ) -> Result<(), VideoError> {
        for (decision, frame) in frames {
            if decision == DecodeDecision::RequestKeyframe {
                self.decoder_epoch = self.worker.reset_decoder();
                self.decoder_resets += 1;
                self.codec_bytes = 0;
                self.feedback(VideoFeedback::Keyframe {
                    generation: self.generation,
                })
                .await?;
                continue;
            }
            let bytes = frame.data.len();
            if self.codec_bytes + bytes > foldvia_media::MAX_ASSEMBLY_BYTES {
                // The decoder really is behind: reset it and ask for a keyframe.
                self.recover_decoder().await?;
                break;
            } else if !self.worker.try_decode(frame, self.decoder_epoch)? {
                self.dropped += 1;
                // The wire does not identify disposable frames. Discard the
                // remainder of this drained batch, whose dependency checks
                // assumed this frame reached the decoder.
                self.recover_decoder().await?;
                break;
            } else {
                self.codec_bytes += bytes;
            }
        }
        Ok(())
    }
    async fn packet(&mut self, packet: ReceivedDatagram) -> Result<(), VideoError> {
        let now = Instant::now();
        match packet.purpose {
            Purpose::Audio => {
                self.stats.record(&packet, None, now);
                self.audio.receive(packet.data, now)?;
            }
            Purpose::Probe => self.stats.record(&packet, None, now),
            Purpose::Feedback => {
                let envelope: FeedbackEnvelope =
                    serde_json::from_slice(&packet.data).map_err(|e| e.to_string())?;
                self.stats.record(&packet, Some(envelope.sent_us), now);
                match envelope.feedback {
                    VideoFeedback::AudioAck {
                        generation,
                        sequence,
                    } => self.audio.acknowledge(generation, sequence)?,
                    VideoFeedback::Rate {
                        generation,
                        report,
                        media_received_us,
                    } => {
                        if generation == self.generation
                            && let Some(media) = &mut self.media
                            && let Some(report) = Feedback::acknowledged(
                                report,
                                now.saturating_duration_since(self.started),
                            )
                            && media.feedback(report, now)
                        {
                            self.last_feedback = now;
                            if self.host {
                                self.delivery.acknowledge(media_received_us, now)?;
                            } else if media_received_us.is_some() {
                                return Err("宿主不得发送观看端媒体回执。".into());
                            }
                        }
                    }
                    VideoFeedback::Nack(request) if self.host => {
                        if request.generation == self.generation && self.phase == Phase::Streaming {
                            let nack = Nack {
                                stream: request.stream,
                                generation: request.generation,
                                sequence: request.sequence,
                                missing: request.missing,
                            };
                            match self
                                .media
                                .as_mut()
                                .ok_or("媒体状态缺失。")?
                                .repair(&nack, now)
                            {
                                Ok(packets) => {
                                    self.outbound.extend(packets);
                                    self.outbound.make_contiguous().sort_by_key(|p| p.ready);
                                }
                                Err(MediaError::Capacity) => {}
                                Err(e) => return Err(e.to_string().into()),
                            }
                        }
                    }
                    VideoFeedback::Keyframe { generation } if self.host => {
                        if generation == self.generation && self.phase == Phase::Streaming {
                            self.request_source_keyframe()?;
                        }
                    }
                    _ => return Err("媒体反馈角色无效。".into()),
                }
            }
            Purpose::Media | Purpose::Fec if !self.host => {
                if packet.data.len() <= 8 {
                    return Err("媒体时间戳缺失。".into());
                }
                let sent = u64::from_be_bytes(packet.data[..8].try_into().unwrap());
                self.stats.record(&packet, Some(sent), now);
                if self.phase != Phase::Streaming {
                    return Ok(());
                }
                let kind = if packet.purpose == Purpose::Fec {
                    PacketKind::Fec
                } else {
                    PacketKind::Media
                };
                self.stats.media_echo =
                    Some(self.stats.media_echo.map_or(sent, |old| old.max(sent)));
                let received = self.media.as_mut().ok_or("媒体状态缺失。")?.receive(
                    kind,
                    packet.data.slice(8..),
                    now,
                );
                let frames = match received {
                    Ok(frames) => frames,
                    Err(MediaError::Capacity) => {
                        self.receive_capacity_drops += 1;
                        self.recover_decoder().await?;
                        return Ok(());
                    }
                    Err(error) => return Err(error.to_string().into()),
                };
                self.deliver(frames).await?;
            }
            _ => return Err("对端发送了未授权的媒体数据。".into()),
        }
        Ok(())
    }
    async fn codec(&mut self, event: codec::Event) -> Result<bool, VideoError> {
        // All frame-scoped native receipts share the same generation barrier.
        // A new Format may overtake an old queued receipt on the actor inputs;
        // neither delivery feedback nor decoder byte accounting may use it.
        let generation = match &event {
            codec::Event::Presented { generation, .. }
            | codec::Event::Consumed { generation, .. }
            | codec::Event::DecoderBackpressure(generation) => Some(*generation),
            _ => None,
        };
        if let Some(generation) = generation {
            if generation > 0 && generation < self.generation {
                return Ok(true);
            }
            if self.host || generation == 0 || generation != self.generation {
                return Err("无效 GPU 回执代次。".into());
            }
        }
        let now = Instant::now();
        match event {
            codec::Event::Decoders(decoders, cursors) if !self.host => {
                if decoders.is_empty() {
                    return Err("本机没有可用的硬件解码器。".into());
                }
                self.codecs = decoders.clone();
                self.send_control(VideoControl::Capabilities { decoders, cursors })
                    .await?;
                self.send_control(VideoControl::Start(self.request)).await?;
            }
            codec::Event::ViewerRejected { generation, codec } if !self.host => {
                if generation < self.generation {
                    return Ok(true);
                }
                if generation != self.generation {
                    return Err("无效解码失败代次。".into());
                }
                self.send_control(VideoControl::RejectFormat { generation, codec })
                    .await?;
                self.phase = Phase::Starting;
                self.phase_at = now;
            }
            codec::Event::InputStatus {
                generation,
                blocked,
            } if self.host => {
                if generation == self.generation {
                    self.input_blocked = blocked;
                    self.send_control(VideoControl::InputStatus {
                        generation,
                        blocked,
                    })
                    .await?;
                }
            }
            codec::Event::Input(batch) if !self.host => {
                batch.validate().map_err(|e| e.to_string())?;
                if batch.generation == self.generation && self.phase == Phase::Streaming {
                    self.send_control(VideoControl::Input(batch)).await?;
                }
            }
            codec::Event::Error(error) => return Err(error.into()),
            codec::Event::Closed => {
                return Ok(false);
            }
            codec::Event::Format(format) if self.host => {
                if format.generation < self.generation {
                    return Ok(true);
                }
                self.source_initializing = false;
                self.capture_counts = None;
                if self.phase == Phase::Paused {
                    self.pending_reconfigure = None;
                    self.worker.send(codec::Command::PauseSource)?;
                    return Ok(true);
                }
                if let Some(reopen) = self.pending_reconfigure.take() {
                    self.generation = self.generation.checked_add(1).ok_or("视频代次溢出。")?;
                    self.open_source(!reopen)?;
                    return Ok(true);
                }
                format.validate(self.request).map_err(|e| e.to_string())?;
                if !self.codecs.contains(&format.codec) {
                    return Err("对方选择了未声明的解码格式。".into());
                }
                if format.generation != self.generation || self.phase != Phase::Starting {
                    return Err("GPU 返回无效配置。".into());
                }
                if self.generation == 1 {
                    self.media = Some(
                        MediaSession::new(1, 1, format.codec.media_kind(), now)
                            .and_then(|m| m.with_wire_overhead(self.link.wire_overhead()))
                            .map_err(|e| e.to_string())?,
                    );
                } else {
                    self.media
                        .as_mut()
                        .unwrap()
                        .register_stream(1, self.generation, format.codec.media_kind())
                        .map_err(|e| e.to_string())?;
                }
                self.send_control(VideoControl::Format {
                    revision: self.request_revision,
                    format: format.clone(),
                })
                .await?;
                self.input_blocked = None;
                self.desired_bitrate = format.bitrate;
                self.format = Some(format);
                self.phase = Phase::WaitingReady;
                self.phase_at = now;
            }
            codec::Event::ViewerReady(generation) if !self.host => {
                if generation == self.generation {
                    self.send_control(VideoControl::Ready { generation })
                        .await?;
                    if self.phase != Phase::Paused {
                        self.phase = Phase::Streaming;
                    }
                    self.phase_at = now;
                    self.configure_viewer().await?;
                }
            }
            codec::Event::ViewerPaused(paused) if !self.host => {
                if paused {
                    self.audio.suspend();
                }
                self.send_control(if paused {
                    VideoControl::Pause
                } else {
                    VideoControl::Resume
                })
                .await?;
                self.phase = if paused {
                    Phase::Paused
                } else {
                    Phase::Starting
                };
                self.phase_at = now;
                if let Some((_, _, since)) = &mut self.pending_request {
                    *since = now;
                }
                self.configure_viewer().await?;
            }
            codec::Event::Cursor { generation, state } if self.host => {
                if generation == self.generation && self.phase == Phase::Streaming {
                    self.send_control(VideoControl::Cursor { generation, state })
                        .await?;
                    self.cursor_state = Some(state);
                }
            }
            codec::Event::CursorApplied { generation, state }
                if !self.host && generation == self.generation =>
            {
                self.cursor_state = Some(state);
            }
            codec::Event::DroppedFile(file) if !self.host && self.peer.permissions().files => {
                self.media_notice(super::Notice::DroppedFile(file)).await;
            }
            codec::Event::CursorUnsupported if !self.host => {
                self.send_control(VideoControl::CursorFallback).await?;
            }
            codec::Event::Presented {
                sequence,
                decode_us,
                at,
                decoded,
                ..
            } => {
                if sequence == 0 {
                    return Err("无效显示帧序号。".into());
                }
                self.presented += 1;
                self.decoded = decoded;
                self.first_present_us.get_or_insert_with(|| {
                    at.saturating_duration_since(self.started).as_micros() as u64
                });
                if let Some(previous) = self.last_present.replace(at)
                    && self.present_intervals.len() < 256
                {
                    self.present_intervals.push(
                        at.saturating_duration_since(previous)
                            .as_micros()
                            .min(u32::MAX as u128) as u32,
                    );
                }
                if self.decode_times.len() < 256 {
                    self.decode_times.push(decode_us);
                }
            }
            codec::Event::CaptureCounters {
                generation,
                received,
                delivered,
                replaced,
            } if self.host && generation == self.generation => {
                self.capture_counts = Some([received, delivered, replaced]);
            }
            codec::Event::Consumed { epoch, bytes, .. } => {
                if epoch == self.decoder_epoch {
                    self.codec_bytes = self.codec_bytes.saturating_sub(bytes);
                }
            }
            codec::Event::DecoderBackpressure(_) => {
                if self.phase == Phase::Streaming {
                    self.recover_decoder().await?;
                }
            }
            codec::Event::BitrateApplied {
                generation,
                bitrate,
            } if self.host => {
                if generation == self.generation {
                    if let Some(format) = &mut self.format {
                        format.bitrate = bitrate;
                    }
                    self.send_control(VideoControl::Bitrate {
                        generation,
                        bitrate,
                    })
                    .await?;
                }
            }
            codec::Event::SourceChanged { reopen } if self.host => {
                if self.phase != Phase::Streaming {
                    return Ok(true);
                }
                self.generation = self.generation.checked_add(1).ok_or("视频代次溢出。")?;
                self.open_source(!reopen)?;
            }
            codec::Event::Encoded {
                generation,
                sequence,
                data,
                keyframe,
                captured,
                submitted,
            } if self.host => {
                if generation != self.generation || self.phase != Phase::Streaming {
                    return Ok(true);
                }
                self.encoded += 1;
                self.encoded_bytes += data.len() as u64;
                self.keyframes += u64::from(keyframe);
                if self.encode_times.len() < 256 {
                    self.encode_times.push(
                        now.saturating_duration_since(captured)
                            .as_micros()
                            .min(u32::MAX as u128) as u32,
                    );
                }
                if self.await_keyframe && !keyframe {
                    return Ok(true);
                }
                if keyframe {
                    self.await_keyframe = false;
                    self.outbound.clear();
                    self.media.as_mut().unwrap().discard_outbound(now);
                }
                let request = self.request;
                let estimated = data.len() as f64 * 1.4;
                // An IDR is a burst, not a 250 ms stream. Pace it against the
                // path ceiling too; stretching it across its whole deadline
                // leaves no room for following interdependent delta frames.
                let needed = estimated * request.fps as f64;
                let demand = self
                    .demand
                    .max(needed)
                    .min(request.bitrate as f64 / 8.0 * 1.4)
                    .max(64_000.0) as u64;
                let media = self.media.as_mut().unwrap();
                media.set_demand(demand, now);
                media.set_ceiling(
                    self.gate
                        .media_limit(media.path_budget(now).media_bytes_per_second)
                        .map_err(|e| e.to_string())?,
                    now,
                );
                let header = MediaHeader {
                    kind: self
                        .format
                        .as_ref()
                        .ok_or("视频配置缺失。")?
                        .codec
                        .media_kind(),
                    keyframe,
                    stream: 1,
                    generation,
                    sequence,
                    frame_bytes: 0,
                    part: 0,
                    parts: 0,
                    captured_us: captured.saturating_duration_since(self.started).as_micros()
                        as u64,
                };
                // A frame needs as much time as the admitted path takes to carry
                // it. Fixed windows made an IDR unschedulable on a slow path:
                // the pacer rejected it, the encoder produced another IDR, and
                // the viewer stayed black until the session timed out.
                let rate = media.budget(now).media_bytes_per_second.max(1);
                let window = Duration::from_secs_f64(estimated / rate as f64);
                let (floor, ceiling) = if keyframe {
                    (Duration::from_millis(250), Duration::from_millis(1200))
                } else {
                    (Duration::from_millis(150), Duration::from_millis(300))
                };
                let deadline = submitted + window.clamp(floor, ceiling);
                match media.prepare(header, data, now, deadline, true) {
                    Ok(packets) => {
                        self.demand_bytes += packets
                            .iter()
                            .map(|p| (p.data.len() + self.link.wire_overhead()) as u64)
                            .sum::<u64>();
                        self.outbound.extend(packets);
                        self.scheduled += 1;
                    }
                    Err(MediaError::Capacity) => {
                        self.dropped += 1;
                        self.request_source_keyframe()?;
                    }
                    Err(e) => return Err(e.to_string().into()),
                }
            }
            _ => return Err("GPU 事件角色无效。".into()),
        }
        Ok(true)
    }
    async fn tick(&mut self) -> Result<(), VideoError> {
        if let Some(report) = self.audio.report(Instant::now(), &self.control)? {
            self.feedback(report).await?;
        }
        if let Some(media) = &mut self.media {
            media.reserve_audio(
                self.audio.wire_rate(self.link.wire_overhead()),
                Instant::now(),
            );
        }
        let now = Instant::now();
        if self.phase != Phase::Paused
            && self
                .pending_request
                .is_some_and(|(_, _, since)| now.duration_since(since) > Duration::from_secs(10))
        {
            return Err("画质切换确认超时。".into());
        }
        let path_generation = self.peer.path_generation();
        if self.path_generation != path_generation {
            self.path_generation = path_generation;
            self.outbound.clear();
            if let Some(media) = &mut self.media {
                media.path_changed(now);
            }
            self.delivery = MediaDelivery::new(self.started.elapsed().as_micros() as u64);
            self.last_feedback = now;
            self.await_keyframe = false;
            if self.host {
                self.request_source_keyframe()?;
            } else if self.phase == Phase::Streaming {
                self.recover_decoder().await?;
            }
        }
        let deadline = self
            .phase
            .check_deadlines(self.host, self.phase_at, self.last_feedback, now)
            .and_then(|()| {
                if self.host && self.phase == Phase::Streaming {
                    self.delivery.check(now)
                } else {
                    Ok(())
                }
            });
        if let Err(error) = deadline {
            if matches!(error, VideoError::Unavailable(_)) && self.peer.recover_path() {
                self.last_feedback = now;
                self.delivery = MediaDelivery::new(self.started.elapsed().as_micros() as u64);
            } else {
                return Err(error);
            }
        }
        if let Some(report) = self
            .stats
            .report(now, self.peer.connection.stats().udp_rx.bytes)
        {
            self.feedback(VideoFeedback::Rate {
                generation: self.generation,
                report,
                media_received_us: self.stats.media_echo,
            })
            .await?;
        }
        if let Some(media) = &mut self.media {
            if !self.host && self.phase == Phase::Streaming {
                let frames = media.poll(now);
                let rtt = self.peer.connection.stats().path.rtt;
                let nacks = media.missing(now, rtt);
                self.deliver(frames).await?;
                for nack in nacks {
                    self.feedback(VideoFeedback::Nack(RepairRequest {
                        stream: nack.stream,
                        generation: nack.generation,
                        sequence: nack.sequence,
                        missing: nack.missing,
                    }))
                    .await?;
                }
            }
            if now.duration_since(self.demand_at) >= Duration::from_millis(300) {
                let measured = self.demand_bytes as f64
                    / now.duration_since(self.demand_at).as_secs_f64()
                    * 1.25;
                self.demand = (self.demand * 0.5 + measured * 0.5).max(64_000.0);
                self.demand_at = now;
                self.demand_bytes = 0;
            }
            let media = self.media.as_mut().unwrap();
            if self.host {
                media.set_demand(self.demand as u64, now);
            } else {
                media.set_demand(0, now);
            }
            if self.phase == Phase::Paused {
                self.gate.media_limit(0).map_err(|e| e.to_string())?;
                self.gate
                    .update(BulkRate::QuicOnly)
                    .map_err(|e| e.to_string())?;
            } else {
                let ceiling = self
                    .gate
                    .media_limit(if self.host {
                        media.path_budget(now).media_bytes_per_second
                    } else {
                        0
                    })
                    .map_err(|e| e.to_string())?;
                media.set_ceiling(ceiling, now);
                self.gate
                    .update(BulkRate::Limited(media.budget(now).bulk_bytes_per_second))
                    .map_err(|e| e.to_string())?;
            }
            if self.host
                && self.phase == Phase::Streaming
                && now.duration_since(self.last_rate) >= Duration::from_millis(300)
            {
                let bitrate = (media.encoder_bytes_per_second(now) * 8)
                    .clamp(500_000, self.request.bitrate as u64)
                    as u32;
                if bitrate.abs_diff(self.desired_bitrate) >= self.desired_bitrate / 20 {
                    self.worker.send(codec::Command::Bitrate(bitrate))?;
                    self.desired_bitrate = bitrate;
                }
                self.last_rate = now;
            }
        }
        if now.duration_since(self.last_status) >= Duration::from_secs(1) {
            if let Some(format) = &self.format {
                tracing::trace!(target: "foldvia::video", session = ?self.peer.session,
                    host = self.host, generation = self.generation, presented = self.presented,
                    encoded = self.encoded, scheduled = self.scheduled,
                    decoder_resets = self.decoder_resets, udp_overruns = self.link.queue_overruns(),
                    receive_capacity_drops = self.receive_capacity_drops,
                    "media status");
                self.present_intervals.sort_unstable();
                let interval_count = self.present_intervals.len();
                let interval_percentile = |percent: usize| {
                    (interval_count > 0).then(|| {
                        self.present_intervals[(interval_count * percent).div_ceil(100) - 1]
                    })
                };
                let budget = self.media.as_ref().map(|m| m.budget(now));
                let _ = self.status.try_send(VideoStatus {
                    cursor: self.cursor_state,
                    codec: self.format.as_ref().map(|f| f.codec),
                    path_send_failures: self.link.path_send_failures(),
                    audio: self.audio.active(),
                    audio_generation: self.audio.generation(),
                    audio_status: self.audio.status(),
                    generation: self.generation,
                    width: format.width,
                    height: format.height,
                    fps: format.fps,
                    bitrate: format.bitrate,
                    presented: self.presented,
                    decoded_frames: self.decoded,
                    first_present_us: self.first_present_us,
                    present_interval_count: interval_count,
                    present_interval_p95_us: interval_percentile(95),
                    present_interval_p99_us: interval_percentile(99),
                    capture_counts: self.capture_counts,
                    encoded_video_bytes: self.encoded_bytes,
                    sent_video_and_fec_wire_bytes: self.video_wire_bytes,
                    scheduled_frames: self.scheduled,
                    deadline_drops: self.dropped,
                    encoded_frames: self.encoded,
                    keyframes: self.keyframes,
                    keyframe_requests: self.keyframe_requests,
                    decoder_resets: self.decoder_resets,
                    capture_encode_p95_us: percentile(&mut self.encode_times),
                    decode_present_p95_us: percentile(&mut self.decode_times),
                    media_budget_bytes_per_second: budget.map_or(0, |b| b.media_bytes_per_second),
                    bulk_budget_bytes_per_second: budget.map_or(0, |b| b.bulk_bytes_per_second),
                    udp_overruns: self.link.queue_overruns(),
                    receive_capacity_drops: self.receive_capacity_drops,
                    input_blocked: self.input_blocked,
                });
                self.present_intervals.clear();
            }
            self.last_status = now;
        }
        Ok(())
    }
}
fn percentile(samples: &mut Vec<u32>) -> u32 {
    let value = if samples.is_empty() {
        0
    } else {
        let index = (samples.len() * 95).div_ceil(100) - 1;
        *samples.select_nth_unstable(index).1
    };
    samples.clear();
    value
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn loss_tracks_each_native_purpose_without_counting_other_domains_as_gaps() {
        let now = Instant::now();
        let mut stats = ReceiverStats::new(now, 0);
        for (purpose, sequence) in [
            (Purpose::Media, 1),
            (Purpose::Feedback, 1),
            (Purpose::Fec, 1),
            (Purpose::Media, 3),
        ] {
            stats.record(
                &ReceivedDatagram {
                    source: None,
                    purpose,
                    sequence,
                    wire_bytes: 100,
                    data: bytes::Bytes::new(),
                },
                Some(1),
                now,
            );
        }
        let report = stats.report(now + Duration::from_millis(100), 0).unwrap();
        assert_eq!(report.lost_packets, 1);
        assert_eq!(report.received_packets, 4);
    }
    #[test]
    fn feedback_only_reports_do_not_acknowledge_lost_video() {
        let start = Instant::now();
        let mut delivery = MediaDelivery::new(0);
        let mut stats = ReceiverStats::new(start, 0);
        delivery.sent(1, start);
        for index in 1..=101 {
            let now = start + Duration::from_millis(index * 50);
            let packet = ReceivedDatagram {
                source: None,
                purpose: Purpose::Feedback,
                sequence: index,
                wire_bytes: 300,
                data: bytes::Bytes::new(),
            };
            stats.record(&packet, Some(index), now);
            assert!(stats.report(now, 0).is_some());
            delivery.acknowledge(stats.media_echo, now).unwrap();
        }
        assert!(matches!(
            delivery.check(start + Duration::from_millis(5050)),
            Err(VideoError::Unavailable(_))
        ));
    }
    #[test]
    fn media_delivery_progress_is_monotonic_and_cannot_ack_unsent_data() {
        let start = Instant::now();
        let mut delivery = MediaDelivery::new(100);
        delivery.sent(200, start);
        delivery
            .acknowledge(Some(150), start + Duration::from_secs(3))
            .unwrap();
        // Reordered receipts and feedback from an older capture generation
        // cannot buy another delivery window. Future receipts are fatal.
        for receipt in [None, Some(150), Some(120), Some(99)] {
            delivery
                .acknowledge(receipt, start + Duration::from_secs(7))
                .unwrap();
        }
        assert!(matches!(
            delivery.acknowledge(Some(201), start + Duration::from_secs(7)),
            Err(VideoError::Fatal(_))
        ));
        assert!(delivery.check(start + Duration::from_secs(8)).is_ok());
        assert!(matches!(
            delivery.check(start + Duration::from_millis(8001)),
            Err(VideoError::Unavailable(_))
        ));
        let mut next_generation = MediaDelivery::new(300);
        next_generation.sent(400, start);
        next_generation
            .acknowledge(Some(200), start + Duration::from_secs(4))
            .unwrap();
        assert!(matches!(
            next_generation.check(start + Duration::from_secs(6)),
            Err(VideoError::Unavailable(_))
        ));
    }
    #[test]
    fn fully_delivered_static_video_does_not_accumulate_idle_timeout() {
        let start = Instant::now();
        let mut delivery = MediaDelivery::new(0);
        delivery.sent(100, start);
        delivery
            .acknowledge(Some(100), start + Duration::from_millis(50))
            .unwrap();
        let later = start + Duration::from_secs(60);
        delivery.check(later).unwrap();
        delivery.sent(200, later);
        delivery.check(later + MEDIA_TIMEOUT).unwrap();
        assert!(matches!(
            delivery.check(later + MEDIA_TIMEOUT + Duration::from_millis(1)),
            Err(VideoError::Unavailable(_))
        ));
    }
    #[test]
    fn only_streaming_host_feedback_expiry_is_recoverable() {
        let start = Instant::now();
        let boundary = start + Duration::from_secs(5);
        assert!(
            Phase::Streaming
                .check_deadlines(true, start, start, boundary)
                .is_ok()
        );
        let expired = boundary + Duration::from_millis(1);
        assert!(matches!(
            Phase::Streaming.check_deadlines(true, start, start, expired),
            Err(VideoError::Unavailable(_))
        ));
        for host in [true, false] {
            assert!(
                Phase::Paused
                    .check_deadlines(host, start, start, expired)
                    .is_ok()
            );
        }
        assert!(
            Phase::Streaming
                .check_deadlines(false, start, start, expired)
                .is_ok()
        );
        for phase in [Phase::Idle, Phase::Starting, Phase::WaitingReady] {
            assert!(matches!(
                phase.check_deadlines(true, start, start, start + Duration::from_secs(11)),
                Err(VideoError::Fatal(_))
            ));
        }
        assert!(
            Phase::Streaming
                .check_deadlines(true, start, expired, expired)
                .is_ok()
        );
    }
    #[test]
    fn late_authenticated_probes_do_not_create_false_media_loss_or_rtt() {
        let now = Instant::now();
        let mut stats = ReceiverStats::new(now, 0);
        let mut packet = ReceivedDatagram {
            source: None,
            purpose: Purpose::Probe,
            sequence: 3,
            wire_bytes: 80,
            data: bytes::Bytes::new(),
        };
        stats.record(&packet, None, now);
        assert!(stats.report(now + Duration::from_millis(100), 0).is_none());
        packet.purpose = Purpose::Feedback;
        packet.sequence = 4;
        stats.record(&packet, Some(1000), now + Duration::from_millis(100));
        let report = stats.report(now + Duration::from_millis(200), 500).unwrap();
        assert_eq!(report.lost_packets, 0);
        assert_eq!(report.received_packets, 2);
        assert_eq!(report.echo_sent_us, 1000);
        assert_eq!(report.ack_delay_us, 100000);
        assert_eq!(report.reliable_received_bytes, 500);
    }
}
