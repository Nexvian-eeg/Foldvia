//! WASAPI resources are created, used and released on one native worker thread.
//! Process loopback avoids feeding Foldvia's own rendered audio back out.
use crate::PlatformError;
pub use foldvia_protocol::audio::CHANNELS;
use std::{marker::PhantomData, rc::Rc};
use wasapi::{AudioClient, Direction, SampleType, StreamMode, WaveFormat};
pub const SAMPLE_RATE: usize = foldvia_protocol::audio::RATE as usize;
const MAX_FRAMES: usize = SAMPLE_RATE / 10;
fn native(error: impl std::fmt::Display) -> PlatformError {
    PlatformError::Native(format!("WASAPI: {error}"))
}
struct Apartment(PhantomData<Rc<()>>);
impl Apartment {
    fn new() -> Result<Self, PlatformError> {
        wasapi::initialize_mta().ok().map_err(native)?;
        Ok(Self(PhantomData))
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { wasapi::deinitialize() }
    }
}
fn format() -> WaveFormat {
    WaveFormat::new(32, 32, SampleType::Float, SAMPLE_RATE, CHANNELS, None)
}
pub struct Loopback {
    capture: wasapi::AudioCaptureClient,
    client: AudioClient,
    event: wasapi::Handle,
    bytes: Vec<u8>,
    _apartment: Apartment,
}
impl Loopback {
    /// Windows build 20348+. No microphone and no device-loopback fallback.
    pub fn excluding_current_process() -> Result<Self, PlatformError> {
        Self::process_tree(std::process::id(), false)
    }
    pub fn process_tree(process: u32, include: bool) -> Result<Self, PlatformError> {
        if process == 0 {
            return Err(native("process id is zero"));
        }
        let apartment = Apartment::new()?;
        let mut client =
            AudioClient::new_application_loopback_client(process, include).map_err(native)?;
        client
            .initialize_client(
                &format(),
                Direction::Capture,
                StreamMode::EventsShared {
                    autoconvert: true,
                    buffer_duration_hns: 0,
                },
                None,
            )
            .map_err(native)?;
        let event = client.set_get_eventhandle().map_err(native)?;
        let capture = client.get_audiocaptureclient().map_err(native)?;
        client.start_stream().map_err(native)?;
        Ok(Self {
            capture,
            client,
            event,
            bytes: vec![0; MAX_FRAMES * CHANNELS * 4],
            _apartment: apartment,
        })
    }
    /// At most 100 ms of native samples per read. Device stalls are surfaced;
    /// callers may discard partial PCM on the native discontinuity flag.
    pub fn read(&mut self, output: &mut Vec<f32>) -> Result<bool, PlatformError> {
        output.clear();
        let frames = self
            .capture
            .get_next_packet_size()
            .map_err(native)?
            .unwrap_or(0) as usize;
        if frames == 0 {
            match self.event.wait_for_event(10) {
                Ok(()) | Err(wasapi::WasapiError::EventTimeout) => return Ok(false),
                Err(error) => return Err(native(error)),
            }
        }
        if frames > MAX_FRAMES {
            return Err(native("capture packet exceeds 100 ms"));
        }
        let (frames, info) = self
            .capture
            .read_from_device(&mut self.bytes)
            .map_err(native)?;
        output.extend(
            self.bytes[..frames as usize * CHANNELS * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|s| f32::from_le_bytes(*s)),
        );
        Ok(info.flags.data_discontinuity)
    }
}
impl Drop for Loopback {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
    }
}
pub struct Output {
    render: wasapi::AudioRenderClient,
    client: AudioClient,
    event: wasapi::Handle,
    bytes: Vec<u8>,
    _apartment: Apartment,
}
impl Output {
    pub fn open() -> Result<Self, PlatformError> {
        let apartment = Apartment::new()?;
        // Let Windows route this shared stream to the default render endpoint.
        let mut client =
            AudioClient::new_default_device_client(Direction::Render).map_err(native)?;
        let (period, _) = client.get_device_period().map_err(native)?;
        client
            .initialize_client(
                &format(),
                Direction::Render,
                StreamMode::EventsShared {
                    autoconvert: true,
                    buffer_duration_hns: period * 2,
                },
                None,
            )
            .map_err(native)?;
        if client.get_buffer_size().map_err(native)? as usize > MAX_FRAMES {
            return Err(native("render device buffer exceeds 100 ms"));
        }
        let render = client.get_audiorenderclient().map_err(native)?;
        let event = client.set_get_eventhandle().map_err(native)?;
        client.start_stream().map_err(native)?;
        Ok(Self {
            render,
            client,
            event,
            bytes: Vec::with_capacity(MAX_FRAMES * CHANNELS * 4),
            _apartment: apartment,
        })
    }
    pub fn wait(&self) -> Result<(), PlatformError> {
        match self.event.wait_for_event(20) {
            Ok(()) | Err(wasapi::WasapiError::EventTimeout) => Ok(()),
            Err(error) => Err(native(error)),
        }
    }
    pub fn pending_duration(&self) -> Result<std::time::Duration, PlatformError> {
        let frames = self.client.get_current_padding().map_err(native)?;
        Ok(std::time::Duration::from_secs_f64(
            frames as f64 / SAMPLE_RATE as f64,
        ))
    }
    pub fn write(&mut self, samples: &[f32]) -> Result<usize, PlatformError> {
        if !samples.len().is_multiple_of(CHANNELS) || samples.iter().any(|s| !s.is_finite()) {
            return Err(native("invalid interleaved float samples"));
        }
        let available = self
            .client
            .get_available_space_in_frames()
            .map_err(native)? as usize;
        let count = samples.len().min(available.min(MAX_FRAMES) * CHANNELS);
        if count == 0 {
            return Ok(0);
        }
        self.bytes.clear();
        for sample in &samples[..count] {
            self.bytes.extend_from_slice(&sample.to_le_bytes());
        }
        self.render
            .write_to_device(&self.bytes, None)
            .map_err(native)?;
        Ok(count)
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "plays a quiet owned tone and captures only this test process; requires actual WASAPI render device"]
    fn process_loopback_reads_actual_owned_render_without_recording() {
        use std::time::{Duration, Instant};
        let _timer = crate::RealtimeScheduling::acquire().unwrap();
        let mut capture = Loopback::process_tree(std::process::id(), true).unwrap();
        let mut output = Output::open().unwrap();
        let start = Instant::now();
        let mut phase = 0usize;
        let mut rendered = 0usize;
        let mut captured = 0usize;
        let mut samples = vec![0f32; 960 * CHANNELS];
        let mut read = Vec::new();
        let mut energy = 0f64;
        let mut first = None;
        while start.elapsed() < Duration::from_millis(1200) {
            for (frame, stereo) in samples.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
                stereo.fill(
                    (std::f32::consts::TAU * 440.0 * (phase + frame) as f32 / SAMPLE_RATE as f32)
                        .sin()
                        * 0.02,
                );
            }
            let count = output.write(&samples).unwrap();
            phase += count / CHANNELS;
            rendered += count / CHANNELS;
            capture.read(&mut read).unwrap();
            for &sample in &read {
                energy += (sample as f64).powi(2);
            }
            if first.is_none() && read.iter().any(|s| s.abs() > 0.001) {
                first = Some(start.elapsed());
            }
            captured += read.len() / CHANNELS;
        }
        assert!(
            rendered > SAMPLE_RATE / 2,
            "rendered only {rendered} frames"
        );
        assert!(
            captured > SAMPLE_RATE / 2,
            "captured only {captured} frames"
        );
        let rms = (energy / (captured * CHANNELS) as f64).sqrt();
        assert!(rms > 0.001, "captured RMS {rms}");
        println!(
            "owned process-only loopback: rendered_frames={rendered}, captured_frames={captured}, rms={rms}, first_signal_ms={}, saved_samples=false, microphone=false",
            first.unwrap().as_secs_f64() * 1000.0
        );
    }
}
