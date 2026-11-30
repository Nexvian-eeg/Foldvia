//! Fixed system-audio wire profile; native conversion and Opus use one contract.
pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const FRAMES: usize = 960;
pub const SAMPLES: usize = FRAMES * CHANNELS;
pub const PERIOD: std::time::Duration =
    std::time::Duration::from_micros(FRAMES as u64 * 1_000_000 / RATE as u64);
pub const BITRATE: i32 = 96_000;
pub const MAX_OPUS: usize = BITRATE as usize / 8 * FRAMES / RATE as usize;
