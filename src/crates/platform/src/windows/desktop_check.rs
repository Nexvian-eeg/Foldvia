//! Explicit interactive-desktop validation. No desktop pixels are read back,
//! persisted, logged or transmitted outside this process.
use super::*;
use crate::win32::{
    capture::{CaptureEvent, CaptureOptions, CaptureTarget, WgcCapture},
    graphics::displays,
    render::VideoDecoder,
};
use std::time::{Duration, Instant};

#[test]
#[ignore = "requires an unlocked real Windows desktop and hardware video codecs"]
fn actual_desktop_capture_h264_gpu_roundtrip() {
    let _timer = crate::RealtimeScheduling::acquire().unwrap();
    let display = displays().unwrap().into_iter().next().unwrap();
    let mut capture = WgcCapture::open(
        CaptureTarget::Display(display.id),
        CaptureOptions::default(),
    )
    .unwrap();
    let scale = (1280.0 / display.width as f64)
        .min(800.0 / display.height as f64)
        .min(1.0);
    let config = VideoConfig {
        width: ((display.width as f64 * scale) as u32 / 2) * 2,
        height: ((display.height as f64 * scale) as u32 / 2) * 2,
        fps: 60,
        bitrate: 6_000_000,
        codec: Codec::H264,
    };
    let mut encoder =
        HardwareEncoder::open(capture.graphics(), display.width, display.height, config).unwrap();
    let mut decoder = VideoDecoder::new(
        capture.graphics(),
        config,
        &encoder.sequence_header().unwrap(),
        config.width,
        config.height,
    )
    .unwrap();
    let started = Instant::now();
    let frame = loop {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "no initial desktop frame"
        );
        if let Some(event) = capture.next(Duration::from_millis(100)).unwrap() {
            match event {
                CaptureEvent::Frame(frame) => break frame,
                _ => panic!("capture format or target changed during initial validation"),
            }
        }
    };
    assert_eq!(
        (frame.info().width, frame.info().height),
        (display.width, display.height)
    );
    let captured_us = started.elapsed().as_micros() as u64;
    loop {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "encoder could not accept the initial desktop frame"
        );
        match encoder.submit(&frame, 0) {
            Ok(()) => break,
            Err(VideoError::Backpressure) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => panic!("desktop encoder: {e}"),
        }
    }
    drop(frame);
    let packet = loop {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "a static desktop did not produce its first encoded frame"
        );
        if let Some(packet) = encoder.receive().unwrap() {
            break packet;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    assert!(packet.key_frame);
    decoder.submit(&packet).unwrap();
    loop {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "first desktop frame did not complete GPU decode/render conversion"
        );
        if let Some(frame) = decoder.receive().unwrap() {
            assert_eq!(frame.size(), (config.width, config.height));
            assert_eq!(frame.timestamp_100ns, 0);
            while !frame.is_ready().unwrap() {
                assert!(
                    started.elapsed() < Duration::from_secs(3),
                    "desktop GPU work did not complete"
                );
                std::thread::sleep(Duration::from_micros(100));
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let report = serde_json::json!({
        "scope":"actual WGC desktop -> hardware H.264 -> GPU decode/BGRA; one initial frame, no CPU readback, network or swapchain",
        "source_size":[display.width,display.height],"encoded_size":[config.width,config.height],
        "capture_us":captured_us,"first_frame_complete_us":started.elapsed().as_micros() as u64,
        "capture_timing":"mailbox pickup after codec initialization; excludes OS capture age",
        "backend":"Windows.Graphics.Capture","capabilities":capture.capabilities(),
        "encoded_bytes":packet.data.len(),"keyframe":packet.key_frame,"gpu_input_copies":encoder.gpu_copy_count(),
        "encoder":encoder.name(),"decoder":decoder.name(),
    });
    let root =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../verification/hardware");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("wgc-desktop-roundtrip.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
    println!("{report}");
}
