//! Explicit real hardware checks; only this process's own test window is read back.
use super::*;
use crate::win32::{
    graphics::{adapters, displays},
    render::VideoDecoder,
    video::{Codec, HardwareEncoder, VideoConfig, VideoError},
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

// The source application renders independently, as an actual captured desktop
// app does. Serializing its Present behind viewer decode falsely limited source
// production to (one compositor interval + codec completion) per frame.
struct LiveWindow {
    id: WindowId,
    presented: std::sync::Arc<std::sync::atomic::AtomicU64>,
    displayed: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl LiveWindow {
    fn start(sync_interval: u32) -> Self {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopping = stop.clone();
        let presented = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let count = presented.clone();
        let displayed = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let screen_count = displayed.clone();
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let mut scheduling = crate::RealtimeScheduling::acquire().unwrap();
            let window = TestWindow::new();
            send.send(window.id()).unwrap();
            let started = Instant::now();
            let mut sequence = 0u64;
            while !stopping.load(std::sync::atomic::Ordering::Relaxed) {
                window.draw_with_sync(
                    [
                        if sequence.is_multiple_of(2) {
                            0.25
                        } else {
                            0.75
                        },
                        0.5,
                        0.75,
                        1.0,
                    ],
                    sync_interval,
                );
                let mut stats = DXGI_FRAME_STATISTICS::default();
                if unsafe { window.chain.GetFrameStatistics(&mut stats) }.is_ok() {
                    screen_count.store(
                        stats.PresentCount as u64 + 1,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                sequence += 1;
                count.store(sequence, std::sync::atomic::Ordering::Relaxed);
                let due = started + Duration::from_secs_f64(sequence as f64 / 60.0);
                if Instant::now() < due {
                    scheduling
                        .wait(due.saturating_duration_since(Instant::now()))
                        .unwrap();
                }
            }
        });
        let id = receive.recv_timeout(Duration::from_secs(3)).unwrap();
        Self {
            id,
            presented,
            displayed,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for LiveWindow {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }
}

fn qpc_100ns() -> i64 {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut value = 0;
        unsafe {
            QueryPerformanceFrequency(&mut value).unwrap();
        }
        assert!(value > 0);
        value
    });
    let mut value = 0;
    unsafe {
        QueryPerformanceCounter(&mut value).unwrap();
    }
    (value as u128 * 10_000_000 / frequency as u128) as i64
}
fn save(name: &str, report: &serde_json::Value) {
    let root =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../verification/hardware");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(name), serde_json::to_vec_pretty(report).unwrap()).unwrap();
    println!("{report}");
}

#[test]
#[ignore = "actual WGC window -> hardware H.264 -> GPU decode; 120 live frames"]
fn actual_wgc_live_gpu_pipeline() {
    let _timer = crate::RealtimeScheduling::acquire().unwrap();
    let sync_interval = std::env::var("FOLDVIA_WGC_SOURCE_SYNC_INTERVAL")
        .ok()
        .map(|s| s.parse::<u32>().unwrap())
        .unwrap_or(0);
    assert!(sync_interval <= 1);
    let window = LiveWindow::start(sync_interval);
    let mut capture =
        WgcCapture::open(CaptureTarget::Window(window.id), CaptureOptions::default()).unwrap();
    let first = frame_with_pump(&mut capture, || {});
    let source = first.info();
    let config = VideoConfig {
        width: source.width & !1,
        height: source.height & !1,
        fps: 60,
        bitrate: 6_000_000,
        codec: Codec::H264,
    };
    drop(first);
    let mut encoder =
        HardwareEncoder::open(capture.graphics(), source.width, source.height, config).unwrap();
    let mut decoder = VideoDecoder::new(
        capture.graphics(),
        config,
        &encoder.sequence_header().unwrap(),
        config.width,
        config.height,
    )
    .unwrap();
    let started = Instant::now();
    let source_presented = window.presented.load(std::sync::atomic::Ordering::Relaxed);
    let displayed_before = window.displayed.load(std::sync::atomic::Ordering::Relaxed);
    let mut source_age = Vec::new();
    let mut mailbox_age = Vec::new();
    let mut pipeline_age = Vec::new();
    let mut complete_age = Vec::new();
    let mut capture_wait = Vec::new();
    let mut duplicate_frames = 0;
    let mut last_stamp = -1;
    let mut total_bytes = 0;
    const FRAMES: usize = 120;
    for index in 0..FRAMES {
        let due = started + Duration::from_secs_f64(index as f64 / 60.0);
        if Instant::now() < due {
            std::thread::sleep(due - Instant::now());
        }
        let waiting = Instant::now();
        let pending = loop {
            let pending = frame_with_pump(&mut capture, || {});
            if pending.info().timestamp_100ns > last_stamp {
                break pending;
            }
            duplicate_frames += 1;
        };
        capture_wait.push(waiting.elapsed().as_micros() as i64);
        let info = pending.info();
        last_stamp = info.timestamp_100ns;
        let acquired_qpc = qpc_100ns();
        // A compositor timestamp may refer to its upcoming presentation. Keep
        // signed clock differences rather than wrapping/clamping negative age.
        let age = (acquired_qpc - info.timestamp_100ns) / 10;
        assert!(
            age > -100_000,
            "inconsistent QPC units: now {acquired_qpc}, frame {}",
            info.timestamp_100ns
        );
        source_age.push(age);
        mailbox_age.push(info.acquired_at.elapsed().as_micros() as i64);
        let expected = (index == 0).then(|| center_pixel(&pending, capture.graphics()));
        let submitted = Instant::now();
        let stamp = index as i64 * 10_000_000 / 60;
        loop {
            assert!(
                submitted.elapsed() < Duration::from_secs(2),
                "encoder stalled"
            );
            match encoder.submit(&pending, stamp) {
                Ok(()) => break,
                Err(VideoError::Backpressure) => {
                    capture.poll_gpu().unwrap();
                    std::thread::sleep(Duration::from_micros(250));
                }
                Err(e) => panic!("live WGC input: {e}"),
            }
        }
        drop(pending);
        let packet = loop {
            assert!(
                submitted.elapsed() < Duration::from_secs(2),
                "encoded frame stalled"
            );
            capture.poll_gpu().unwrap();
            if let Some(packet) = encoder.receive().unwrap() {
                break packet;
            }
            std::thread::sleep(Duration::from_micros(250));
        };
        total_bytes += packet.data.len();
        decoder.submit(&packet).unwrap();
        loop {
            assert!(
                submitted.elapsed() < Duration::from_secs(2),
                "GPU decode stalled"
            );
            if let Some(decoded) = decoder.receive().unwrap() {
                assert_eq!(decoded.timestamp_100ns, stamp);
                while !decoded.is_ready().unwrap() {
                    assert!(submitted.elapsed() < Duration::from_secs(2));
                    std::thread::sleep(Duration::from_micros(100));
                }
                pipeline_age.push(submitted.elapsed().as_micros() as i64);
                complete_age.push((qpc_100ns() - info.timestamp_100ns) / 10);
                if let Some(expected) = expected {
                    let pixel = texture_pixel(
                        unsafe { decoded.native_texture() },
                        config.width,
                        config.height,
                        capture.graphics(),
                    );
                    for (actual, expected) in pixel.into_iter().zip(expected) {
                        assert!(
                            (actual as i32 - expected as i32).abs() <= 8,
                            "WGC/codec BGRA {pixel:?}"
                        );
                    }
                }
                break;
            }
            std::thread::sleep(Duration::from_micros(250));
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let source_presents =
        window.presented.load(std::sync::atomic::Ordering::Relaxed) - source_presented;
    let displayed_after = window.displayed.load(std::sync::atomic::Ordering::Relaxed);
    let source_displayed = (displayed_before > 0)
        .then(|| displayed_after.checked_sub(displayed_before))
        .flatten();
    let future_stamp_frames = source_age.iter().filter(|&&age| age < 0).count();
    let source_age_min_us = *source_age.iter().min().unwrap();
    let percentile = |values: &mut Vec<i64>| {
        values.sort_unstable();
        values[(values.len() - 1) * 95 / 100]
    };
    let report = serde_json::json!({"scope":"independently rendered 60 fps own GPU window -> WGC -> hardware H.264 -> GPU decode/BGRA; signed compositor QPC delta to GPU completion; no network or display swapchain; first own fixture pixels checked",
        "frames":FRAMES,"seconds":elapsed,"fps":FRAMES as f64/elapsed,"source_present_calls":source_presents,"source_present_fps":source_presents as f64/elapsed,"source_displayed":source_displayed,"source_sync_interval":sync_interval,"source_size":[source.width,source.height],"encoded_size":[config.width,config.height],
        "source_age_p95_us":percentile(&mut source_age),"mailbox_age_p95_us":percentile(&mut mailbox_age),"codec_gpu_p95_us":percentile(&mut pipeline_age),
        "source_age_min_us":source_age_min_us,"future_stamp_frames":future_stamp_frames,
        "duplicate_timestamp_frames":duplicate_frames,"capture_wait_p95_us":percentile(&mut capture_wait),"rate_gate_passed":elapsed<2.4,
        "compositor_to_gpu_p95_us":percentile(&mut complete_age),"encoded_bytes":total_bytes,"gpu_input_copies":encoder.gpu_copy_count(),"fixture_codec_bgra_verified":true,
        "stats":capture.stats().unwrap(),"capabilities":capture.capabilities(),"encoder":encoder.name(),"decoder":decoder.name()});
    save("wgc-live-gpu.json", &report);
    assert_eq!(encoder.gpu_copy_count(), 0);
    assert!(
        elapsed < 2.4,
        "120 live frames fell below 50 fps: {elapsed}"
    );
    drop(decoder);
    drop(encoder);
    let held = frame_with_pump(&mut capture, || {});
    capture.stop().unwrap();
    assert!(matches!(held.gpu_read(), Err(CaptureError::Closed)));
    drop(capture);
    drop(held);
}

#[test]
#[ignore = "real WGC repeated open/resize/close and monitor/GPU enumeration"]
fn actual_wgc_repeated_lifecycle_and_displays() {
    let _timer = crate::RealtimeScheduling::acquire().unwrap();
    let mut window = TestWindow::new();
    let cycles = std::env::var("FOLDVIA_WGC_CYCLES")
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(12)
        .clamp(12, 256);
    let mut handle_samples = Vec::new();
    for cycle in 0..cycles {
        let mut capture = WgcCapture::open(
            CaptureTarget::Window(window.id()),
            CaptureOptions::default(),
        )
        .unwrap();
        drop(frame(&mut capture, &window));
        window.resize(660 + cycle * 8, 420 + cycle * 4);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut changed = false;
        while Instant::now() < deadline {
            window.messages();
            match capture.next(Duration::from_millis(20)).unwrap() {
                Some(CaptureEvent::SizeChanged { .. }) => {
                    changed = true;
                    assert!(capture.complete_reconfigure().unwrap());
                }
                Some(CaptureEvent::Frame(frame)) if changed => {
                    drop(frame);
                    break;
                }
                _ => {}
            }
        }
        assert!(changed && Instant::now() < deadline);
        let held = frame(&mut capture, &window);
        capture.stop().unwrap();
        assert!(matches!(held.gpu_read(), Err(CaptureError::Closed)));
        drop(capture);
        drop(held);
        if cycle == 1 || cycle == cycles - 1 || cycle % 16 == 15 {
            use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
            let mut count = 0;
            unsafe {
                GetProcessHandleCount(GetCurrentProcess(), &mut count).unwrap();
            }
            handle_samples.push(count);
        }
    }
    assert!(
        *handle_samples.last().unwrap() <= handle_samples[0] + 16,
        "capture handles grew across {cycles} cycles: {handle_samples:?}"
    );
    save(
        "wgc-lifecycle.json",
        &serde_json::json!({"cycles":cycles,"process_handle_samples_after_warmup":handle_samples,"shutdown_with_held_frame_verified":true}),
    );
    actual_wgc_attached_displays();
}

#[test]
#[ignore = "independent WGC frames on every attached display; no CPU pixel readback"]
fn actual_wgc_attached_displays() {
    let _timer = crate::RealtimeScheduling::acquire().unwrap();
    let window = TestWindow::new();
    let mut outputs = Vec::new();
    for display in displays().unwrap() {
        let mut capture = WgcCapture::open(
            CaptureTarget::Display(display.id),
            CaptureOptions {
                adapter: Some(display.id.adapter_luid),
                ..CaptureOptions::default()
            },
        )
        .unwrap();
        let captured = frame(&mut capture, &window);
        assert_eq!(
            (captured.info().width, captured.info().height),
            (display.width, display.height)
        );
        outputs.push(serde_json::json!({"adapter":display.adapter,"vendor":display.vendor,"size":[display.width,display.height],"origin":[display.left,display.top],"rotation":display.rotation}));
        drop(captured);
        capture.stop().unwrap();
    }
    assert!(!outputs.is_empty());
    let hardware=adapters().unwrap().into_iter().map(|a|serde_json::json!({"name":a.name,"vendor":a.vendor,"device":a.device,"dedicated_bytes":a.dedicated_bytes})).collect::<Vec<_>>();
    save(
        "wgc-displays.json",
        &serde_json::json!({"scope":"WGC frame dimensions on every attached display; no desktop pixels read back", "displays":outputs,"hardware_adapters":hardware}),
    );
}

#[test]
#[ignore = "real WGC on each enumerated hardware GPU; own fixture pixels only"]
fn actual_wgc_hardware_adapter_selection() {
    let _timer = crate::RealtimeScheduling::acquire().unwrap();
    let window = TestWindow::new();
    let mut reports = Vec::new();
    for adapter in adapters().unwrap() {
        let mut capture = WgcCapture::open(
            CaptureTarget::Window(window.id()),
            CaptureOptions {
                adapter: Some(adapter.luid),
                ..CaptureOptions::default()
            },
        )
        .unwrap();
        assert_eq!(capture.graphics().adapter_luid(), adapter.luid);
        let captured = frame(&mut capture, &window);
        let pixel = center_pixel(&captured, capture.graphics());
        for (actual, expected) in pixel.into_iter().zip([191, 128, 64, 255]) {
            assert!(
                (actual as i32 - expected).abs() <= 3,
                "selected GPU fixture color {pixel:?}"
            );
        }
        drop(captured);
        capture.stop().unwrap();
        reports.push(serde_json::json!({"adapter":adapter.name,"luid":adapter.luid,"vendor":adapter.vendor,"fixture_bgra":pixel}));
    }
    assert!(!reports.is_empty());
    save(
        "wgc-adapters.json",
        &serde_json::json!({"scope":"real owned GPU window captured on each explicitly selected hardware adapter; OS cross-GPU copies are not observable or claimed absent", "adapters":reports}),
    );
}
