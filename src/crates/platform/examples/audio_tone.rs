//! Owned audio stimulus for hardware acceptance. No capture or persisted audio.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use foldvia_platform::win32::audio::{CHANNELS, Output, SAMPLE_RATE};
    use std::time::{Duration, Instant};
    let seconds: u64 = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "15".into())
        .parse()?;
    // Allow a two-hour media soak plus setup/cleanup, still bounded explicitly.
    if seconds == 0 || seconds > 3 * 60 * 60 {
        return Err("duration must be 1..10800 seconds".into());
    }
    let mut output = Output::open()?;
    let mut frame = 0u64;
    let start = Instant::now();
    let mut samples = vec![0f32; 960 * CHANNELS];
    println!(
        "owned_tone_pid={} frequency_hz=997 amplitude=0.01 duration_seconds={seconds}",
        std::process::id()
    );
    while start.elapsed() < Duration::from_secs(seconds) {
        for (i, stereo) in samples.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
            stereo.fill(
                (std::f64::consts::TAU * 997.0 * (frame + i as u64) as f64 / SAMPLE_RATE as f64)
                    .sin() as f32
                    * 0.01,
            );
        }
        frame += (output.write(&samples)? / CHANNELS) as u64;
        output.wait()?;
    }
    Ok(())
}
#[cfg(not(windows))]
fn main() {
    eprintln!("The owned WASAPI tone fixture requires Windows.");
    std::process::exit(1);
}
