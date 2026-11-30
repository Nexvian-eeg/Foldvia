//! Actual MFT configuration on capture adapters, without capturing pixels.
//! Configuration acceptance is not an encode/decode or performance result.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use foldvia_platform::win32::{
        graphics::{GraphicsDevice, displays},
        video::{Codec, HardwareEncoder, VideoConfig},
    };
    for display in displays()? {
        let graphics = GraphicsDevice::open(display.id.adapter_luid)?;
        println!(
            "capture_adapter={:?} display={:?}",
            display.adapter, display.name
        );
        for codec in [Codec::H264, Codec::Av1] {
            let config = VideoConfig {
                width: 256,
                height: 256,
                fps: 30,
                bitrate: 2_000_000,
                codec,
            };
            match HardwareEncoder::open(&graphics, 256, 256, config) {
                Ok(encoder) => println!(
                    "{codec:?}: configuration accepted by {:?}; frames_encoded=0",
                    encoder.name()
                ),
                Err(error) => println!("{codec:?}: configuration unavailable: {error}"),
            }
        }
    }
    Ok(())
}
#[cfg(not(windows))]
fn main() {
    eprintln!("This native Media Foundation configuration probe requires Windows.");
    std::process::exit(1);
}
