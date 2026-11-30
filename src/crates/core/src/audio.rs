//! One loopback producer/encoder per application; separate authorized playout
//! workers consume the remote device clock. No recordings or microphone access.
use foldvia_media::audio::{self, Decoder, Encoder, Jitter, Packet, SAMPLES};
use foldvia_platform::win32::audio::{Loopback, Output};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, mpsc};

#[derive(Clone)]
pub struct Captured {
    pub packet: Packet,
    pub at: Instant,
}
struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Worker {
    fn start(
        name: &str,
        work: impl FnOnce(Arc<AtomicBool>) + Send + 'static,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let running = stop.clone();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || work(running))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
    fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
struct Capture {
    sender: broadcast::Sender<Result<Captured, String>>,
    worker: Worker,
}
#[derive(Clone, Default)]
pub struct AudioHub(Arc<Mutex<Weak<Capture>>>);
pub struct Subscription {
    _capture: Arc<Capture>,
    receiver: broadcast::Receiver<Result<Captured, String>>,
}
impl AudioHub {
    pub fn subscribe(&self) -> Result<Subscription, String> {
        let mut active = self.0.lock().map_err(|_| "音频捕获资源不可用。")?;
        let (capture, receiver) =
            if let Some(capture) = active.upgrade().filter(|c| !c.worker.finished()) {
                let receiver = capture.sender.subscribe();
                (capture, receiver)
            } else {
                let (sender, receiver) = broadcast::channel(4);
                let outgoing = sender.clone();
                let worker = Worker::start("foldvia-audio-capture", move |stop| {
                    if let Err(error) = capture_loop(stop, &outgoing) {
                        let _ = outgoing.send(Err(format!("系统声音捕获失败：{error}")));
                    }
                })?;
                let capture = Arc::new(Capture { sender, worker });
                *active = Arc::downgrade(&capture);
                (capture, receiver)
            };
        Ok(Subscription {
            _capture: capture,
            receiver,
        })
    }
}
impl Subscription {
    pub async fn receive(&mut self) -> Result<Captured, String> {
        loop {
            match self.receiver.recv().await {
                Ok(Ok(frame)) if frame.at.elapsed() <= Duration::from_millis(60) => {
                    return Ok(frame);
                }
                Ok(Ok(_)) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Ok(Err(error)) => return Err(error),
                Err(broadcast::error::RecvError::Closed) => return Err("音频捕获已停止。".into()),
            }
            if self._capture.worker.finished() && self.receiver.is_empty() {
                return Err("音频捕获已停止。".into());
            }
        }
    }
}
fn capture_loop(
    stop: Arc<AtomicBool>,
    sender: &broadcast::Sender<Result<Captured, String>>,
) -> Result<(), String> {
    let mut source = Loopback::excluding_current_process().map_err(|e| e.to_string())?;
    let mut encoder = Encoder::new().map_err(|e| e.to_string())?;
    let mut read = Vec::new();
    let mut queue = VecDeque::with_capacity(SAMPLES * 2);
    let mut pcm = [0f32; SAMPLES];
    while !stop.load(Ordering::Acquire) {
        if source.read(&mut read).map_err(|e| e.to_string())? {
            queue.clear();
        }
        queue.extend(read.iter().copied());
        // A stalled source is not allowed to create a catch-up audio burst.
        if queue.len() > SAMPLES * 2 {
            let excess = (queue.len() - SAMPLES * 2).div_ceil(audio::CHANNELS) * audio::CHANNELS;
            queue.drain(..excess);
        }
        while queue.len() >= SAMPLES {
            for sample in &mut pcm {
                *sample = queue.pop_front().unwrap();
            }
            let at = Instant::now()
                - Duration::from_secs_f64(
                    queue.len() as f64 / (audio::RATE as usize * audio::CHANNELS) as f64,
                );
            let packet = encoder.encode(&pcm).map_err(|e| e.to_string())?;
            let _ = sender.send(Ok(Captured { packet, at }));
        }
    }
    Ok(())
}
pub struct Playback {
    sender: std::sync::mpsc::SyncSender<(Packet, Instant)>,
    pub events: mpsc::Receiver<Result<(), String>>,
    _worker: Worker,
}
impl Playback {
    pub fn start() -> Result<Self, String> {
        let (sender, incoming) = std::sync::mpsc::sync_channel(8);
        let (status, events) = mpsc::channel(2);
        let worker = Worker::start("foldvia-audio-render", move |stop| {
            if let Err(error) = playback_loop(stop, incoming, &status) {
                let _ = status.blocking_send(Err(format!("远端声音播放失败：{error}")));
            }
        })?;
        Ok(Self {
            sender,
            events,
            _worker: worker,
        })
    }
    pub fn push(&self, packet: Packet, at: Instant) -> Result<bool, String> {
        match self.sender.try_send((packet, at)) {
            Ok(()) => Ok(true),
            Err(std::sync::mpsc::TrySendError::Full(_)) => Ok(false),
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Err("音频播放已停止。".into()),
        }
    }
}
fn playback_loop(
    stop: Arc<AtomicBool>,
    incoming: std::sync::mpsc::Receiver<(Packet, Instant)>,
    status: &mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let mut output = Output::open().map_err(|e| e.to_string())?;
    let mut decoder = Decoder::new().map_err(|e| e.to_string())?;
    let mut jitter = Jitter::default();
    let mut pcm = [0f32; SAMPLES];
    let mut offset = SAMPLES;
    let mut resets = 0;
    status
        .blocking_send(Ok(()))
        .map_err(|_| "音频会话已取消。")?;
    while !stop.load(Ordering::Acquire) {
        for (packet, at) in incoming.try_iter() {
            if at.elapsed() <= Duration::from_millis(100) {
                jitter.push(packet, at);
            }
        }
        if resets != jitter.resets {
            decoder = Decoder::new().map_err(|e| e.to_string())?;
            offset = SAMPLES;
            resets = jitter.resets;
        }
        if offset == SAMPLES
            && let Some(frame) =
                jitter.pop(Instant::now() + output.pending_duration().map_err(|e| e.to_string())?)
        {
            decoder.decode(frame, &mut pcm).map_err(|e| e.to_string())?;
            offset = 0;
        }
        if offset < SAMPLES {
            offset += output.write(&pcm[offset..]).map_err(|e| e.to_string())?;
        }
        output.wait().map_err(|e| e.to_string())?;
    }
    Ok(())
}
