//! Measures only this test process's actual WASAPI render. No samples are saved.
use foldvia_platform::win32::audio::{CHANNELS, Loopback, SAMPLE_RATE};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};
#[derive(Default, serde::Serialize)]
pub struct Measurement {
    pub captured_frames: u64,
    pub signal_packets: u64,
    pub peak_997_amplitude: f64,
    pub rms: f64,
    pub first_output_signal_ms: Option<f64>,
}
pub struct Probe {
    stop: Arc<AtomicBool>,
    signals: Arc<AtomicU64>,
    worker: Option<std::thread::JoinHandle<Result<Measurement, String>>>,
}
impl Probe {
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let running = stop.clone();
        let signals = Arc::new(AtomicU64::new(0));
        let observed = signals.clone();
        let (ready, wait) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let mut capture = match Loopback::process_tree(std::process::id(), true) {
                Ok(capture) => {
                    ready.send(Ok(())).unwrap();
                    capture
                }
                Err(error) => {
                    ready.send(Err(error.to_string())).unwrap();
                    return Err(error.to_string());
                }
            };
            let start = Instant::now();
            let mut read = Vec::new();
            let mut measurement = Measurement::default();
            let mut energy = 0f64;
            while !running.load(Ordering::Acquire) {
                capture.read(&mut read).map_err(|e| e.to_string())?;
                if read.is_empty() {
                    continue;
                }
                let mut sine = 0f64;
                let mut cosine = 0f64;
                for (i, stereo) in read.as_chunks::<CHANNELS>().0.iter().enumerate() {
                    let value = stereo[0] as f64;
                    let phase = std::f64::consts::TAU * 997.0 * i as f64 / SAMPLE_RATE as f64;
                    sine += value * phase.sin();
                    cosine += value * phase.cos();
                    energy += value * value;
                }
                let frames = read.len() / CHANNELS;
                let amplitude = 2.0 * (sine * sine + cosine * cosine).sqrt() / frames as f64;
                measurement.peak_997_amplitude = measurement.peak_997_amplitude.max(amplitude);
                if amplitude > 0.001 {
                    measurement.signal_packets += 1;
                    observed.fetch_add(1, Ordering::Relaxed);
                    measurement
                        .first_output_signal_ms
                        .get_or_insert(start.elapsed().as_secs_f64() * 1000.0);
                }
                measurement.captured_frames += frames as u64;
            }
            measurement.rms = (energy / measurement.captured_frames.max(1) as f64).sqrt();
            Ok(measurement)
        });
        wait.recv_timeout(std::time::Duration::from_secs(5))
            .expect("native render probe initialization stalled")
            .unwrap();
        Self {
            stop,
            signals,
            worker: Some(worker),
        }
    }
    pub fn signal_packets(&self) -> u64 {
        self.signals.load(Ordering::Relaxed)
    }
    pub fn finish(mut self) -> Measurement {
        self.stop.store(true, Ordering::Release);
        self.worker.take().unwrap().join().unwrap().unwrap()
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
