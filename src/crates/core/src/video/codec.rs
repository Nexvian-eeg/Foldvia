//! Thread-bound GPU resources execute commands from the session actor. This
//! worker makes no routing, congestion, permission or recovery decisions.
use super::Source;
use bytes::Bytes;
use foldvia_media::EncodedFrame;
use foldvia_platform::input::{InputLease, InputService};
use foldvia_protocol::input::InputBatch;
use foldvia_protocol::video::{CursorShape, CursorState, VideoCodec, VideoFormat, VideoRequest};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::mpsc as channel;

fn next_frame_deadline(previous: Instant, submitted: Instant, period: Duration) -> Instant {
    // Drop missed slots while retaining phase. Resetting the origin to every
    // delayed submission compounds scheduler jitter into a lower frame rate.
    if submitted < previous {
        return previous;
    }
    let lateness = submitted.duration_since(previous).as_nanos();
    submitted + period - Duration::from_nanos((lateness % period.as_nanos()) as u64)
}
pub enum Command {
    ProbeDecoders,
    OpenSource {
        generation: u32,
        codecs: Vec<VideoCodec>,
        request: VideoRequest,
        source: Source,
        cursors: Vec<CursorShape>,
    },
    ReconfigureSource {
        generation: u32,
        codecs: Vec<VideoCodec>,
        request: VideoRequest,
    },
    SourceReady(u32),
    PauseSource,
    Bitrate(u32),
    Keyframe,
    ViewerFormat {
        format: VideoFormat,
        files: bool,
    },
    Frame {
        frame: EncodedFrame,
        epoch: u64,
    },
}
pub enum Event {
    DroppedFile(Result<std::path::PathBuf, String>),
    Cursor {
        generation: u32,
        state: CursorState,
    },
    CursorApplied {
        generation: u32,
        state: CursorState,
    },
    CursorUnsupported,
    Decoders(Vec<VideoCodec>, Vec<CursorShape>),
    ViewerRejected {
        generation: u32,
        codec: VideoCodec,
    },
    Input(InputBatch),
    InputStatus {
        generation: u32,
        blocked: Option<foldvia_protocol::input::InputBlockReason>,
    },
    Format(VideoFormat),
    CaptureCounters {
        generation: u32,
        received: u64,
        delivered: u64,
        replaced: u64,
    },
    Encoded {
        generation: u32,
        sequence: u64,
        data: Bytes,
        keyframe: bool,
        captured: Instant,
        submitted: Instant,
    },
    ViewerReady(u32),
    ViewerPaused(bool),
    Presented {
        generation: u32,
        sequence: u64,
        decode_us: u32,
        at: Instant,
        decoded: u64,
    },
    SourceChanged {
        reopen: bool,
    },
    Consumed {
        generation: u32,
        epoch: u64,
        bytes: usize,
    },
    DecoderBackpressure(u32),
    BitrateApplied {
        generation: u32,
        bitrate: u32,
    },
    Error(String),
    Closed,
}
struct CursorUpdates {
    latest: tokio::sync::watch::Receiver<Option<(u32, CursorState)>>,
    enabled: Arc<AtomicBool>,
}
pub struct Worker {
    cursor: tokio::sync::watch::Sender<Option<(u32, CursorState)>>,
    cursor_enabled: Arc<AtomicBool>,
    input: mpsc::SyncSender<InputBatch>,
    lease: Arc<InputLease>,
    commands: mpsc::SyncSender<Command>,
    pub events: channel::Receiver<Event>,
    reset: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    finished: Option<tokio::sync::oneshot::Receiver<Result<(), String>>>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Worker {
    pub fn start(service: InputService) -> Result<Self, String> {
        {
            let lease = service.lease().map_err(|e| e.to_string())?;
            let native_lease = lease.clone();
            let (input_tx, input_rx) = mpsc::sync_channel(8);
            let (commands, input) = mpsc::sync_channel(4);
            let (output, events) = channel::channel(2);
            let (done, finished) = tokio::sync::oneshot::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let stopping = stop.clone();
            let reset = Arc::new(AtomicU64::new(0));
            let reset_epoch = reset.clone();
            let (cursor, cursor_rx) = tokio::sync::watch::channel(None);
            let cursor_enabled = Arc::new(AtomicBool::new(true));
            let mut cursor_updates = CursorUpdates {
                latest: cursor_rx,
                enabled: cursor_enabled.clone(),
            };
            let thread = thread::Builder::new()
                .name("Foldvia GPU".into())
                .spawn(move || {
                    let result = native::run(
                        input,
                        input_rx,
                        native_lease,
                        &output,
                        &stopping,
                        &reset_epoch,
                        &mut cursor_updates,
                    )
                    .map_err(|e| e.to_string());
                    if let Err(error) = &result {
                        let _ = output.blocking_send(Event::Error(error.clone()));
                    }
                    // Shutdown closes the event receiver before native cleanup.
                    // The completion channel must retain cleanup errors too.
                    let _ = done.send(result);
                })
                .map_err(|e| e.to_string())?;
            Ok(Self {
                cursor,
                cursor_enabled,
                input: input_tx,
                lease,
                commands,
                events,
                reset,
                stop,
                finished: Some(finished),
                thread: Some(thread),
            })
        }
    }
    pub fn set_cursor(&self, generation: u32, state: CursorState) {
        self.cursor.send_replace(Some((generation, state)));
    }
    pub fn cursor_fallback(&self) {
        self.cursor_enabled.store(false, Ordering::Release);
    }
    pub fn send(&self, command: Command) -> Result<(), String> {
        self.commands
            .try_send(command)
            .map_err(|_| "GPU 命令队列繁忙或已结束。".into())
    }
    pub fn input(&self, batch: InputBatch) -> Result<(), String> {
        self.input
            .try_send(batch)
            .map_err(|_| "可靠输入队列未及时处理；已结束控制以释放按键。".into())
    }
    pub fn reset_decoder(&self) -> u64 {
        self.reset.fetch_add(1, Ordering::AcqRel) + 1
    }
    pub fn try_decode(&self, frame: EncodedFrame, epoch: u64) -> Result<bool, String> {
        match self.commands.try_send(Command::Frame { frame, epoch }) {
            Ok(()) => Ok(true),
            Err(std::sync::mpsc::TrySendError::Full(_)) => Ok(false),
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                Err("GPU 解码线程已结束。".into())
            }
        }
    }
    pub async fn shutdown(&mut self) -> Result<(), String> {
        let released = self.lease.revoke().map_err(|e| e.to_string());
        self.stop.store(true, Ordering::Release);
        self.events.close();
        let result = if let Some(done) = self.finished.take() {
            tokio::time::timeout(Duration::from_secs(3), done)
                .await
                .map_err(|_| "GPU 工作线程未在期限内释放资源。".to_string())?
                .map_err(|_| "GPU 工作线程异常结束。".to_string())?
        } else {
            Ok(())
        };
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| "GPU 工作线程异常退出。".to_string())?;
        }
        result.and(released)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Err(e) = self.lease.revoke() {
            eprintln!("Foldvia input revoke failed: {e}");
        }
        self.stop.store(true, Ordering::Release);
        self.events.close();
    }
}
mod native {
    use super::*;
    use foldvia_platform::{
        RealtimeScheduling,
        win32::{
            capture::{CaptureEvent, CaptureFrame, CaptureOptions, CaptureTarget, WgcCapture},
            present::{VideoPresenter, ViewState},
            video::{Codec, EncodedVideo, HardwareEncoder, VideoConfig, VideoError},
        },
    };
    use std::collections::{BTreeMap, VecDeque};
    struct Capture {
        cursors: Vec<CursorShape>,
        cursor_sampler: foldvia_platform::win32::cursor::Sampler,
        cursor_state: Option<CursorState>,
        cursor_at: Instant,
        composed: bool,
        target: CaptureTarget,
        input_available: bool,
        encoder: Option<HardwareEncoder>,
        capture: WgcCapture,
        request: VideoRequest,
        generation: u32,
        sequence: u64,
        last: Option<CaptureFrame>,
        inflight: BTreeMap<i64, (u64, Instant, Instant)>,
        active: bool,
        force: bool,
        next_encode: Instant,
        last_counters: Instant,
        _timer: RealtimeScheduling,
    }
    fn config(width: u32, height: u32, request: VideoRequest) -> VideoConfig {
        let scale = (request.max_width as f64 / width as f64)
            .min(request.max_height as f64 / height as f64)
            .min(1.0);
        VideoConfig {
            width: ((width as f64 * scale) as u32 / 2) * 2,
            height: ((height as f64 * scale) as u32 / 2) * 2,
            fps: request.fps,
            bitrate: request.bitrate,
            codec: Codec::H264,
        }
    }
    fn view_config(format: &VideoFormat) -> VideoConfig {
        VideoConfig {
            width: format.width,
            height: format.height,
            fps: format.fps,
            bitrate: format.bitrate,
            codec: format.codec,
        }
    }
    impl Capture {
        fn close_encoder(&mut self) -> Result<(), VideoError> {
            if let Some(mut encoder) = self.encoder.take() {
                encoder.close()?;
            }
            Ok(())
        }
        fn open(
            generation: u32,
            request: VideoRequest,
            codecs: Vec<VideoCodec>,
            source: Source,
            cursors: Vec<CursorShape>,
            output: &channel::Sender<Event>,
        ) -> Result<Self, Box<dyn std::error::Error>> {
            request.validate()?;
            let target = source.target()?;
            let mut capture = WgcCapture::open(
                target,
                CaptureOptions {
                    frame_rate: Some(request.fps),
                    ..CaptureOptions::default()
                },
            )?;
            let deadline = Instant::now() + Duration::from_secs(3);
            let first = loop {
                if Instant::now() >= deadline {
                    return Err("首个捕获帧超时。".into());
                }
                match capture.next(Duration::from_millis(10))? {
                    Some(CaptureEvent::Frame(frame)) => break frame,
                    Some(CaptureEvent::SizeChanged { .. }) => {
                        capture.complete_reconfigure()?;
                    }
                    Some(CaptureEvent::Suspended(_)) | None => {}
                    Some(CaptureEvent::AdapterChanged { .. }) => {
                        return Err("捕获初始化时显卡发生变化。".into());
                    }
                }
            };
            let mut capture = Self {
                cursors: if capture.capabilities().cursor_control {
                    cursors
                } else {
                    Vec::new()
                },
                cursor_sampler: foldvia_platform::win32::cursor::Sampler::new(target),
                cursor_state: None,
                cursor_at: Instant::now(),
                composed: true,
                target,
                input_available: true,
                capture,
                encoder: None,
                request,
                generation,
                sequence: 0,
                last: None,
                inflight: BTreeMap::new(),
                active: false,
                force: false,
                next_encode: Instant::now(),
                last_counters: Instant::now(),
                _timer: RealtimeScheduling::acquire()?,
            };
            capture.configure(generation, request, codecs, output)?;
            capture.last = Some(first);
            Ok(capture)
        }
        fn configure(
            &mut self,
            generation: u32,
            request: VideoRequest,
            codecs: Vec<VideoCodec>,
            output: &channel::Sender<Event>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            self.active = false;
            self.last = None;
            self.close_encoder()?;
            self.inflight.clear();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !self.capture.complete_reconfigure()? {
                if Instant::now() >= deadline {
                    return Err(VideoError::Contract.into());
                }
                thread::sleep(Duration::from_millis(1));
            }
            let size = self.capture.size();
            let mut selected = None;
            let mut failures = Vec::new();
            for codec in codecs {
                let mut config = config(size.0, size.1, request);
                config.codec = codec;
                match HardwareEncoder::open(self.capture.graphics(), size.0, size.1, config) {
                    Ok(encoder) => {
                        selected = Some((config, encoder));
                        break;
                    }
                    Err(VideoError::Unsupported(detail)) => {
                        failures.push(format!("{codec:?}: {detail}"));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            let (config, encoder) = selected.ok_or_else(|| {
                format!("双方没有可配置的硬件编解码格式：{}", failures.join("；"))
            })?;
            tracing::debug!(codec = ?config.codec, encoder = encoder.name(), width = config.width, height = config.height, "hardware encoder configured");
            let format = VideoFormat {
                codec: config.codec,
                generation,
                width: config.width,
                height: config.height,
                fps: config.fps,
                bitrate: config.bitrate,
                header: encoder.sequence_header()?,
            };
            format.validate(request)?;
            output.blocking_send(Event::Format(format))?;
            self.encoder = Some(encoder);
            self.generation = generation;
            self.sequence = 0;
            self.next_encode = Instant::now();
            self.request = request;
            self.capture.set_frame_rate(Some(request.fps))?;
            self.cursor_state = None;
            Ok(())
        }
        fn pump(
            &mut self,
            output: &channel::Sender<Event>,
            lease: &InputLease,
        ) -> Result<(), Box<dyn std::error::Error>> {
            self.capture.poll_gpu()?;
            if self.active && self.cursor_at.elapsed() >= Duration::from_millis(16) {
                let state = if !self.cursors.is_empty() {
                    self.cursor_sampler.sample()
                } else {
                    Some(CursorState::default())
                };
                if let Some(mut state) = state {
                    if !self.cursors.contains(&state.shape) {
                        state = CursorState::default();
                    }
                    let composed = state.shape == CursorShape::Embedded;
                    if composed != self.composed {
                        self.capture.set_cursor(composed)?;
                        self.composed = composed;
                        self.last = None;
                        self.force = true;
                        if let Some(encoder) = &self.encoder {
                            encoder.request_keyframe()?;
                        }
                    }
                    if composed {
                        state.position = None;
                    }
                    if self.cursor_state != Some(state)
                        && output
                            .try_send(Event::Cursor {
                                generation: self.generation,
                                state,
                            })
                            .is_ok()
                    {
                        self.cursor_state = Some(state);
                    }
                }
                self.cursor_at = Instant::now();
            }
            if self.last_counters.elapsed() >= Duration::from_secs(1) {
                let stats = self.capture.stats()?;
                let _ = output.try_send(Event::CaptureCounters {
                    generation: self.generation,
                    received: stats.received,
                    delivered: stats.delivered,
                    replaced: stats.replaced,
                });
                self.last_counters = Instant::now();
            }
            let Some(encoder) = self.encoder.as_mut() else {
                return Ok(());
            };
            while let Some(packet) = encoder.receive()? {
                let (sequence, captured, submitted) = self
                    .inflight
                    .remove(&packet.timestamp_100ns)
                    .ok_or(VideoError::Contract)?;
                output.blocking_send(Event::Encoded {
                    generation: self.generation,
                    sequence,
                    data: packet.data,
                    keyframe: packet.key_frame,
                    captured,
                    submitted,
                })?;
            }
            if !self.active || self.inflight.len() >= 3 || Instant::now() < self.next_encode {
                return Ok(());
            }
            if let Some(event) = self.capture.next(Duration::ZERO)? {
                match event {
                    CaptureEvent::Frame(frame) => {
                        self.input_available = true;
                        self.last = Some(frame);
                    }
                    event @ (CaptureEvent::SizeChanged { .. }
                    | CaptureEvent::AdapterChanged { .. }) => {
                        self.input_available = false;
                        lease.release()?;
                        self.active = false;
                        self.last = None;
                        self.close_encoder()?;
                        self.inflight.clear();
                        output.blocking_send(Event::SourceChanged {
                            reopen: matches!(event, CaptureEvent::AdapterChanged { .. }),
                        })?;
                        return Ok(());
                    }
                    CaptureEvent::Suspended(_) => {
                        self.input_available = false;
                        lease.release()?;
                        return Ok(());
                    }
                }
            } else if !self.force {
                return Ok(());
            }
            let Some(frame) = self.last.as_ref() else {
                return Ok(());
            };
            if matches!(
                frame.info().damage,
                foldvia_platform::win32::capture::Damage::Unchanged
            ) && !self.force
            {
                return Ok(());
            }
            let timestamp = i64::try_from(
                self.sequence
                    .checked_mul(10_000_000)
                    .ok_or(VideoError::Contract)?
                    / self.request.fps as u64,
            )?;
            let submitted = Instant::now();
            match encoder.submit(frame, timestamp) {
                Ok(()) => {
                    self.sequence += 1;
                    let period = Duration::from_secs_f64(1.0 / self.request.fps as f64);
                    self.next_encode = next_frame_deadline(self.next_encode, submitted, period);
                    self.inflight.insert(
                        timestamp,
                        (self.sequence, frame.info().acquired_at, submitted),
                    );
                    self.force = false;
                }
                Err(VideoError::Backpressure) => {}
                Err(e) => return Err(e.into()),
            }
            Ok(())
        }
    }
    pub(super) fn run(
        input: mpsc::Receiver<Command>,
        controls: mpsc::Receiver<InputBatch>,
        lease: Arc<InputLease>,
        output: &channel::Sender<Event>,
        stop: &AtomicBool,
        reset: &AtomicU64,
        cursor: &mut CursorUpdates,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut source: Option<Capture> = None;
        let mut viewer: Option<VideoPresenter> = None;
        let mut viewer_format: Option<VideoFormat> = None;
        let mut viewer_timer: Option<RealtimeScheduling> = None;
        let mut queue = VecDeque::new();
        let mut reset_applied = 0;
        let mut decoding = 0usize;
        let mut presenting = BTreeMap::new();
        let mut backpressure = false;
        let mut paused = false;
        let mut viewer_active = false;
        let mut input_status = None;
        let mut cursor_failed = false;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            while !stop.load(Ordering::Acquire) {
                let epoch = reset.load(Ordering::Acquire);
                if epoch != reset_applied {
                    queue.clear();
                    if let (Some(viewer), Some(format)) = (&mut viewer, &viewer_format) {
                        viewer.reconfigure(view_config(format), &format.header)?;
                    }
                    reset_applied = epoch;
                    decoding = 0;
                    presenting.clear();
                    backpressure = false;
                }
                while queue.len() < 2 {
                    match input.try_recv() {
                        Ok(Command::ProbeDecoders) => {
                            output.blocking_send(Event::Decoders(
                                foldvia_platform::win32::video::decoder_capabilities()?,
                                foldvia_platform::win32::cursor::capabilities(),
                            ))?;
                        }
                        Ok(Command::OpenSource {
                            generation,
                            codecs,
                            request,
                            source: target,
                            mut cursors,
                        }) => {
                            lease.release()?;
                            if let Some(mut previous) = source.take() {
                                previous.close_encoder()?;
                            }
                            if !cursor.enabled.load(Ordering::Acquire) {
                                cursors.clear();
                            }
                            source = Some(Capture::open(
                                generation, request, codecs, target, cursors, output,
                            )?);
                        }
                        Ok(Command::ReconfigureSource {
                            generation,
                            codecs,
                            request,
                        }) => {
                            lease.release()?;
                            source
                                .as_mut()
                                .ok_or(VideoError::Contract)?
                                .configure(generation, request, codecs, output)?;
                        }
                        Ok(Command::SourceReady(generation)) => {
                            let source = source.as_mut().ok_or(VideoError::Contract)?;
                            if generation != source.generation {
                                return Err(VideoError::Contract.into());
                            }
                            source.active = true;
                            source.force = true;
                        }
                        Ok(Command::PauseSource) => {
                            lease.release()?;
                            if let Some(mut previous) = source.take() {
                                previous.close_encoder()?;
                            }
                        }
                        Ok(Command::Bitrate(bitrate)) => {
                            if let Some(source) = &mut source
                                && let Some(encoder) = &mut source.encoder
                            {
                                encoder.set_bitrate(bitrate)?;
                                output.blocking_send(Event::BitrateApplied {
                                    generation: source.generation,
                                    bitrate,
                                })?;
                            }
                        }
                        Ok(Command::Keyframe) => {
                            if let Some(source) = &mut source
                                && let Some(encoder) = &source.encoder
                            {
                                encoder.request_keyframe()?;
                                source.force = true;
                            }
                        }
                        Ok(Command::ViewerFormat { format, files }) => {
                            queue.clear();
                            decoding = 0;
                            presenting.clear();
                            backpressure = false;
                            viewer_active = false;
                            let configured = if let Some(viewer) = &mut viewer {
                                viewer.reconfigure(view_config(&format), &format.header)
                            } else {
                                VideoPresenter::open(
                                    "Foldvia 折距 — 远程桌面",
                                    view_config(&format),
                                    &format.header,
                                )
                                .map(|v| {
                                    viewer = Some(v);
                                })
                            };
                            if let Err(error) = configured {
                                if matches!(error, VideoError::Unsupported(_)) {
                                    viewer = None;
                                    viewer_format = None;
                                    output.blocking_send(Event::ViewerRejected {
                                        generation: format.generation,
                                        codec: format.codec,
                                    })?;
                                    continue;
                                }
                                return Err(error.into());
                            }
                            if !paused {
                                viewer_timer = Some(RealtimeScheduling::acquire()?);
                            }
                            viewer
                                .as_ref()
                                .ok_or(VideoError::Contract)?
                                .accept_files(files);
                            viewer
                                .as_mut()
                                .ok_or(VideoError::Contract)?
                                .cursor(CursorState::default())?;
                            output.blocking_send(Event::ViewerReady(format.generation))?;
                            viewer_format = Some(format);
                            viewer_active = true;
                        }
                        Ok(Command::Frame { frame, epoch }) => {
                            if epoch == reset_applied && viewer_active {
                                queue.push_back((frame, Instant::now()));
                            }
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    }
                }
                if let Some(source) = &mut source {
                    if !cursor.enabled.load(Ordering::Acquire) {
                        source.cursors.clear();
                    }
                    for batch in controls.try_iter().take(8) {
                        if source.active
                            && source.input_available
                            && source.generation == batch.generation
                        {
                            let blocked =
                                match lease.apply(source.target, source.capture.size(), &batch) {
                                    Ok(()) => None,
                                    Err(foldvia_platform::PlatformError::InputBlocked(reason)) => {
                                        Some(reason)
                                    }
                                    Err(e) => return Err(e.into()),
                                };
                            // Release-only messages do not prove that typing or
                            // pointer delivery is available again.
                            if batch.events.iter().any(|e| {
                                !matches!(e, foldvia_protocol::input::InputEvent::ReleaseAll)
                            }) {
                                let next = (source.generation, blocked);
                                if input_status != Some(next) {
                                    output.blocking_send(Event::InputStatus {
                                        generation: source.generation,
                                        blocked,
                                    })?;
                                    input_status = Some(next);
                                }
                            }
                        }
                    }
                    source.pump(output, &lease)?;
                    if source.encoder.is_none() || !source.input_available {
                        lease.release()?;
                    }
                } else {
                    for _ in controls.try_iter().take(8) {}
                }
                if let Some(viewer) = &mut viewer {
                    if cursor.latest.has_changed()? {
                        let latest = *cursor.latest.borrow_and_update();
                        if let Some((generation, state)) = latest
                            && viewer_format
                                .as_ref()
                                .is_some_and(|f| f.generation == generation)
                        {
                            match viewer.cursor(state) {
                                Ok(true) => output
                                    .blocking_send(Event::CursorApplied { generation, state })?,
                                Ok(false) | Err(_) if !cursor_failed => {
                                    viewer.cursor(CursorState::default())?;
                                    output.blocking_send(Event::CursorUnsupported)?;
                                    cursor_failed = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    let state = viewer.events()?;
                    if let Some(file) = viewer.dropped_file() {
                        output.blocking_send(Event::DroppedFile(file))?;
                    }
                    if !viewer.cursor_available() && !cursor_failed {
                        output.blocking_send(Event::CursorUnsupported)?;
                        cursor_failed = true;
                    }
                    let events = viewer.input()?;
                    if !events.is_empty()
                        && let Some(format) = &viewer_format
                    {
                        output.blocking_send(Event::Input(InputBatch {
                            generation: format.generation,
                            events,
                        }))?;
                    }
                    match state {
                        ViewState::Closed => {
                            output.blocking_send(Event::Closed)?;
                            return Ok(());
                        }
                        ViewState::Minimized => {
                            if !paused {
                                paused = true;
                                viewer_active = false;
                                queue.clear();
                                presenting.clear();
                                decoding = 0;
                                viewer_timer = None;
                                output.blocking_send(Event::ViewerPaused(true))?;
                            }
                        }
                        ViewState::Visible => {
                            if paused {
                                paused = false;
                                viewer_timer = Some(RealtimeScheduling::acquire()?);
                                output.blocking_send(Event::ViewerPaused(false))?;
                            }
                            if !viewer_active {
                                viewer_timer
                                    .as_mut()
                                    .ok_or(VideoError::Contract)?
                                    .wait(Duration::from_millis(5))?;
                                continue;
                            }
                            if let Some((frame, queued)) = queue.front()
                                && decoding < 2
                            {
                                if Instant::now() >= frame.deadline {
                                    queue.clear();
                                    if !backpressure {
                                        backpressure = true;
                                        output.blocking_send(Event::DecoderBackpressure(
                                            viewer_format
                                                .as_ref()
                                                .ok_or(VideoError::Contract)?
                                                .generation,
                                        ))?;
                                    }
                                    continue;
                                }
                                let format = viewer_format.as_ref().ok_or(VideoError::Contract)?;
                                let timestamp = i64::try_from(
                                    frame
                                        .header
                                        .sequence
                                        .checked_mul(10_000_000)
                                        .ok_or(VideoError::Contract)?
                                        / format.fps as u64,
                                )?;
                                let packet = EncodedVideo {
                                    data: frame.data.clone(),
                                    timestamp_100ns: timestamp,
                                    key_frame: frame.header.keyframe,
                                };
                                match viewer.submit(&packet) {
                                    Ok(()) => {
                                        presenting.insert(timestamp, *queued);
                                        let (frame, _) = queue.pop_front().unwrap();
                                        decoding += 1;
                                        output.blocking_send(Event::Consumed {
                                            generation: frame.header.generation,
                                            epoch: reset_applied,
                                            bytes: frame.data.len(),
                                        })?;
                                    }
                                    Err(VideoError::Backpressure) => {}
                                    Err(e) => return Err(e.into()),
                                }
                            }
                            if let Some(stamp) = viewer.pump()? {
                                let at = Instant::now();
                                decoding = decoding.saturating_sub(1);
                                let fps =
                                    viewer_format.as_ref().ok_or(VideoError::Contract)?.fps as u64;
                                let queued =
                                    presenting.remove(&stamp).ok_or(VideoError::Contract)?;
                                output.blocking_send(Event::Presented {
                                    generation: viewer_format
                                        .as_ref()
                                        .ok_or(VideoError::Contract)?
                                        .generation,
                                    sequence: (stamp as u64 * fps).div_ceil(10_000_000),
                                    decode_us: queued.elapsed().as_micros().min(u32::MAX as u128)
                                        as u32,
                                    at,
                                    decoded: viewer.decoded_frames(),
                                })?;
                            }
                        }
                    }
                }
                let delay = if paused {
                    Duration::from_millis(20)
                } else {
                    Duration::from_millis(1)
                };
                if let Some(source) = source.as_mut() {
                    source._timer.wait(delay)?;
                } else if let Some(timer) = viewer_timer.as_mut() {
                    timer.wait(delay)?;
                } else {
                    thread::sleep(delay);
                }
            }
            Ok(())
        })();
        // Closing the event receiver is expected only after explicit stop.
        // Always close the encoder, even if an event send or loop operation
        // failed; retain that failure independently of the event receiver.
        let result = match result {
            Err(error)
                if stop.load(Ordering::Acquire)
                    && error.is::<channel::error::SendError<Event>>() =>
            {
                Ok(())
            }
            other => other,
        };
        let cleanup = match &mut source {
            Some(source) => source.close_encoder().map_err(Into::into),
            None => Ok(()),
        };
        result.and(cleanup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn shutdown_retains_cleanup_error_after_closing_events() {
        let (commands, _commands) = mpsc::sync_channel(1);
        let (input, _input) = mpsc::sync_channel(1);
        let (output, events) = channel::channel(1);
        assert!(output.try_send(Event::Closed).is_ok());
        let (done, finished) = tokio::sync::oneshot::channel();
        let mut worker = Worker {
            cursor: tokio::sync::watch::channel(None).0,
            cursor_enabled: Arc::new(AtomicBool::new(true)),
            input,
            lease: InputService::default().lease().unwrap(),
            commands,
            events,
            reset: Arc::new(AtomicU64::new(0)),
            stop: Arc::new(AtomicBool::new(false)),
            finished: Some(finished),
            thread: Some(thread::spawn(move || {
                // Model a worker blocked on an event when shutdown starts.
                assert!(output.blocking_send(Event::Closed).is_err());
                done.send(Err("native cleanup failed".into())).unwrap();
            })),
        };
        assert_eq!(
            worker.shutdown().await.unwrap_err(),
            "native cleanup failed"
        );
        assert!(worker.stop.load(Ordering::Acquire));
        assert!(worker.thread.is_none());
    }
    #[test]
    fn delayed_frames_keep_phase_and_never_schedule_a_catchup_burst() {
        let start = Instant::now();
        let period = Duration::from_millis(10);
        let mut next = start;
        for delay_ms in [1, 9, 31, 45, 101] {
            let submitted = start + Duration::from_millis(delay_ms);
            next = next_frame_deadline(next, submitted, period);
            assert!(next > submitted && next <= submitted + period);
            assert_eq!(next.duration_since(start).as_millis() % 10, 0);
        }
    }
}
