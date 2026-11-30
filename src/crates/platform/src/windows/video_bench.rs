//! Explicit hardware benchmark; test pictures never enter the product pipeline.
use super::*;
use crate::win32::{graphics::displays, render::VideoDecoder};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use windows::Win32::Graphics::Dxgi::Common::*;

#[test]
#[ignore = "requires a real Windows H.264 encoder and GPU decoder; runs three 1080p60 workloads"]
fn actual_h264_1080p60_gpu_pipeline() {
    let mut scheduling = crate::RealtimeScheduling::acquire().unwrap();
    let mut ordinary_wait = Vec::new();
    let mut native_wait = Vec::new();
    for _ in 0..64 {
        let started = Instant::now();
        std::thread::sleep(Duration::from_millis(1));
        ordinary_wait.push(started.elapsed().as_micros());
        let started = Instant::now();
        scheduling.wait(Duration::from_millis(1)).unwrap();
        native_wait.push(started.elapsed().as_micros());
    }
    ordinary_wait.sort_unstable();
    native_wait.sort_unstable();
    println!(
        "media worker 1 ms wait: Sleep p50/p95={}/{}, native timer p50/p95={}/{} us",
        ordinary_wait[32], ordinary_wait[60], native_wait[32], native_wait[60]
    );
    const WIDTH: u32 = 1920;
    const HEIGHT: u32 = 1080;
    const FPS: u32 = 60;
    const FRAMES: usize = 180;
    let display = displays().unwrap().into_iter().next().unwrap();
    let graphics = GraphicsDevice::open(display.id.adapter_luid).unwrap();
    // Preload eight distinct, moving desktop-like patterns. Only compressed
    // packets and tiny timing metadata use the CPU during the measured run.
    let mut textures = Vec::new();
    for phase in 0..8u32 {
        let mut pixels = Vec::with_capacity((WIDTH * HEIGHT) as usize);
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let checker = ((x / 24 + y / 16) % 2) * 40;
                let moving =
                    (300 + phase * 24..900 + phase * 24).contains(&x) && (200..800).contains(&y);
                let (b, g, r) = if moving {
                    (
                        (x * 255 / WIDTH + checker) & 255,
                        (y * 255 / HEIGHT) & 255,
                        160,
                    )
                } else {
                    (24 + checker, 30 + checker, 36 + checker)
                };
                pixels.push(0xff000000 | r << 16 | g << 8 | b);
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: WIDTH,
            Height: HEIGHT,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: WIDTH * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        unsafe {
            graphics
                .device
                .CreateTexture2D(&desc, Some(&data), Some(&mut texture))
                .unwrap();
        }
        textures.push(texture.unwrap());
    }
    let mut reports = Vec::new();
    for bitrate in [6_000_000, 12_000_000, 20_000_000] {
        let config = VideoConfig {
            width: WIDTH,
            height: HEIGHT,
            fps: FPS,
            bitrate,
            codec: Codec::H264,
        };
        let mut encoder = HardwareEncoder::open(&graphics, WIDTH, HEIGHT, config).unwrap();
        let header = encoder.sequence_header().unwrap();
        let mut decoder = VideoDecoder::new(&graphics, config, &header, WIDTH, HEIGHT).unwrap();
        let mut encoded = VecDeque::new();
        let (mut submitted, mut compressed, mut rendered) = (0usize, 0usize, 0usize);
        let mut submitted_at = vec![None; FRAMES];
        let mut latency_us = Vec::with_capacity(FRAMES);
        let mut bytes = 0;
        let mut max_pending_packets = 0;
        let started = Instant::now();
        while rendered < FRAMES && started.elapsed() < Duration::from_secs(15) {
            let due = Duration::from_secs_f64(submitted as f64 / FPS as f64);
            if submitted < FRAMES && submitted - rendered < 4 && started.elapsed() >= due {
                match encoder.submit_texture(
                    &textures[submitted % textures.len()],
                    submitted as i64 * 10_000_000 / FPS as i64,
                ) {
                    Ok(()) => {
                        submitted_at[submitted] = Some(Instant::now());
                        submitted += 1;
                    }
                    Err(VideoError::Backpressure) => {}
                    Err(e) => panic!("1080p encode input: {e}"),
                }
            }
            while let Some(packet) = encoder.receive().unwrap() {
                bytes += packet.data.len();
                compressed += 1;
                encoded.push_back(packet);
                max_pending_packets = max_pending_packets.max(encoded.len());
                assert!(encoded.len() <= 4);
            }
            if let Some(packet) = encoded.front() {
                match decoder.submit(packet) {
                    Ok(()) => {
                        encoded.pop_front();
                    }
                    Err(VideoError::Backpressure) => {}
                    Err(e) => panic!("1080p decode input: {e}"),
                }
            }
            if let Some(frame) = decoder.receive().unwrap() {
                assert_eq!(
                    frame.timestamp_100ns,
                    rendered as i64 * 10_000_000 / FPS as i64
                );
                assert_eq!(frame.size(), (WIDTH, HEIGHT));
                let wait = Instant::now();
                while !frame.is_ready().unwrap() {
                    assert!(
                        wait.elapsed() < Duration::from_secs(2),
                        "GPU conversion did not complete"
                    );
                    scheduling.wait(Duration::from_micros(100)).unwrap();
                }
                latency_us.push(submitted_at[rendered].unwrap().elapsed().as_micros() as u64);
                rendered += 1;
            }
            scheduling.wait(Duration::from_micros(250)).unwrap();
        }
        let elapsed = started.elapsed().as_secs_f64();
        assert_eq!((submitted, compressed, rendered), (FRAMES, FRAMES, FRAMES));
        assert_eq!(encoder.gpu_copy_count(), 0);
        latency_us.sort_unstable();
        let report = serde_json::json!({
            "target_bitrate":bitrate,"frames":rendered,"elapsed_seconds":elapsed,
            "completed_fps":rendered as f64 / elapsed,"encoded_mbps":bytes as f64 * 8.0 / elapsed / 1_000_000.0,
            "encode_decode_gpu_conversion_p50_us":latency_us[(FRAMES-1)*50/100],
            "encode_decode_gpu_conversion_p95_us":latency_us[(FRAMES-1)*95/100],
            "max_pending_packets":max_pending_packets,"gpu_input_copies":encoder.gpu_copy_count(),
            "encoder":encoder.name(),"decoder":decoder.name(),
        });
        println!("{report}");
        reports.push(report);
    }
    let report = serde_json::json!({
        "scope":"paced 1080p60 preloaded moving synthetic textures -> hardware H.264 -> GPU decode -> GPU BGRA, completion query; no desktop, network, swapchain or UI",
        "width":WIDTH,"height":HEIGHT,"target_fps":FPS,"results":reports,
        "scheduling":"production high-resolution native wait plus active media timer lease","sleep_1ms_p95_us":ordinary_wait[60],"native_wait_1ms_p95_us":native_wait[60],
    });
    let root =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../verification/hardware");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("h264-1080p60.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
}
