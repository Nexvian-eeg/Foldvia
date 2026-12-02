//! Quantitative SDR fixture check; no pixels from other apps or desktops are read.
use super::*;
use crate::win32::{
    render::VideoDecoder,
    video::{Codec, HardwareEncoder, VideoConfig, VideoError},
};
#[test]
#[ignore = "actual owned WGC color bars -> hardware H.264 -> GPU decode; PSNR/MAE"]
fn actual_wgc_color_bar_quality() {
    let _timer = crate::RealtimeScheduling::acquire().unwrap();
    let window = TestWindow::new();
    window.draw_bars();
    let mut capture = WgcCapture::open(
        CaptureTarget::Window(window.id()),
        CaptureOptions::default(),
    )
    .unwrap();
    // Exercise WGC's native contract that pool buffers can be larger than the
    // current content (as happens during shrink). No fake texture or frame is
    // inserted; WGC produces and fills the actual oversized native surface.
    drop(frame(&mut capture, &window));
    fn oversized(capture: &mut WgcCapture) {
        capture.state.pause(false).unwrap();
        capture
            .pool
            .Recreate(
                &capture.projected,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                BUFFER_COUNT,
                SizeInt32 {
                    Width: capture.size.Width + 32,
                    Height: capture.size.Height + 32,
                },
            )
            .unwrap();
        capture.state.resume().unwrap();
    }
    oversized(&mut capture);
    let started = Instant::now();
    let (input, reference) = loop {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "new fixture pattern did not reach WGC"
        );
        window.messages();
        let input = match capture.next(Duration::from_millis(20)).unwrap() {
            Some(CaptureEvent::Frame(frame)) => frame,
            Some(CaptureEvent::SizeChanged { .. }) => {
                if capture.complete_reconfigure().unwrap() {
                    oversized(&mut capture);
                }
                continue;
            }
            None => continue,
            _ => panic!("unexpected quality capture state"),
        };
        let mut native = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            input.texture.GetDesc(&mut native);
        }
        let content = input.info();
        // Recreate and compositor geometry settle asynchronously. This check
        // specifically needs a real frame from the requested oversized pool,
        // not a buffered pre-Recreate frame. Keep the strict padding gate.
        if native.Width <= content.width || native.Height <= content.height {
            continue;
        }
        let size = input.info();
        let pixels = {
            let _read = input.gpu_read().unwrap();
            texture_region(
                &input.texture,
                D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: size.width,
                    bottom: size.height,
                    back: 1,
                },
                capture.graphics(),
            )
        };
        let a = pixels[(size.height / 2 * size.width + size.width / 8) as usize];
        let b = pixels[(size.height / 2 * size.width + size.width * 7 / 8) as usize];
        if a.into_iter()
            .zip(b)
            .take(3)
            .map(|(a, b)| (a as i32 - b as i32).abs())
            .sum::<i32>()
            > 50
        {
            break (input, pixels);
        }
    };
    let source = input.info();
    let mut surface = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        input.texture.GetDesc(&mut surface);
    }
    assert!(surface.Width > source.width && surface.Height > source.height);
    let config = VideoConfig {
        width: source.width & !1,
        height: source.height & !1,
        fps: 60,
        bitrate: 6_000_000,
        codec: Codec::H264,
    };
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
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < deadline);
        match encoder.submit(&input, 0) {
            Ok(()) => break,
            Err(VideoError::Backpressure) => {
                capture.poll_gpu().unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("fixture encode: {e}"),
        }
    }
    drop(input);
    let packet = loop {
        assert!(Instant::now() < deadline);
        capture.poll_gpu().unwrap();
        if let Some(packet) = encoder.receive().unwrap() {
            break packet;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    decoder.submit(&packet).unwrap();
    let decoded = loop {
        assert!(Instant::now() < deadline);
        if let Some(decoded) = decoder.receive().unwrap() {
            while !decoded.is_ready().unwrap() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_micros(100));
            }
            break texture_region(
                unsafe { decoded.native_texture() },
                D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: config.width,
                    bottom: config.height,
                    back: 1,
                },
                capture.graphics(),
            );
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let mut squared = 0f64;
    let mut absolute = 0u64;
    let mut count = 0u64;
    let mut ssim_total = 0.0;
    let mut windows = 0;
    let scaled_reference = |x: u32, y: u32| {
        let sx = x as u64 * source.width as u64 / config.width as u64;
        let sy = y as u64 * source.height as u64 / config.height as u64;
        reference[(sy * source.width as u64 + sx) as usize]
    };
    // Exclude non-client chrome and compare scaled SDR content. Vertical bars
    // avoid confusing chroma loss with an odd-height resize offset.
    for y in 64..config.height - 64 {
        for x in 64..config.width - 64 {
            let expected = scaled_reference(x, y);
            let actual = decoded[(y * config.width + x) as usize];
            for c in 0..3 {
                let error = actual[c] as i32 - expected[c] as i32;
                squared += (error * error) as f64;
                absolute += error.unsigned_abs() as u64;
                count += 1;
            }
        }
    }
    // Local luma SSIM with non-overlapping box windows over the same SDR ROI.
    let luma = |bgra: [u8; 4]| {
        0.0722 * f64::from(bgra[0]) + 0.7152 * f64::from(bgra[1]) + 0.2126 * f64::from(bgra[2])
    };
    let c1 = (255.0_f64 * 0.01).powi(2);
    let c2 = (255.0_f64 * 0.03).powi(2);
    for top in (64..=config.height - 72).step_by(8) {
        for left in (64..=config.width - 72).step_by(8) {
            let mut moments = [0.0; 5];
            for y in top..top + 8 {
                for x in left..left + 8 {
                    let expected = luma(scaled_reference(x, y));
                    let actual = luma(decoded[(y * config.width + x) as usize]);
                    for (sum, value) in moments.iter_mut().zip([
                        expected,
                        actual,
                        expected * expected,
                        actual * actual,
                        expected * actual,
                    ]) {
                        *sum += value;
                    }
                }
            }
            let [a, b, aa, bb, ab] = moments.map(|sum| sum / 64.0);
            ssim_total += (2.0 * a * b + c1) * (2.0 * (ab - a * b) + c2)
                / ((a * a + b * b + c1) * (aa - a * a + bb - b * b + c2));
            windows += 1;
        }
    }
    let mae = absolute as f64 / count as f64;
    let psnr = 10.0 * (255.0 * 255.0 / (squared / count as f64)).log10();
    let report = serde_json::json!({"scope":"own native GPU window SDR color bars captured by WGC and compared with hardware H.264 GPU decode; fixture-only readback; no desktop pixels, network or display",
        "source_size":[source.width,source.height],"encoded_size":[config.width,config.height],"sampled_rgb_components":count,"rgb_psnr_db":psnr,"rgb_mean_absolute_error":mae,
        "ssim_luma_8x8_box":ssim_total / f64::from(windows),"ssim_windows":windows,
        "native_surface_size":[surface.Width,surface.Height],"padded_content_rect_verified":true,
        "encoded_bytes":packet.data.len(),"target_bitrate":config.bitrate,"gpu_input_copies":encoder.gpu_copy_count(),"psnr_gate_db":32,"mae_gate":6});
    let root =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../verification/hardware");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("wgc-quality.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
    println!("{report}");
    assert!(
        psnr >= 32.0 && mae <= 6.0,
        "SDR range/chroma/codec regression: {report}"
    );
}
