//! Shared application API; compile the actor and executor only where a native
//! desktop backend exists. Servers can use core without dormant GPU commands.
#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod codec;
#[cfg(windows)]
mod runtime;
#[cfg(windows)]
pub use runtime::run;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoEnd {
    Stopped,
    ConnectionClosed,
}
#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Fatal(String),
    #[error(transparent)]
    Transport(#[from] foldvia_transport::TransportError),
}
impl From<String> for VideoError {
    fn from(message: String) -> Self {
        Self::Fatal(message)
    }
}
impl From<&str> for VideoError {
    fn from(message: &str) -> Self {
        Self::Fatal(message.into())
    }
}
impl VideoError {
    pub(crate) fn recoverable(&self, connection_ended: bool) -> bool {
        use foldvia_transport::TransportError;
        match self {
            Self::Unavailable(_) => true,
            Self::Transport(TransportError::Quic(error)) => {
                foldvia_transport::network_interruption(error)
            }
            Self::Transport(TransportError::Io(error)) => {
                foldvia_transport::network_unavailable_io(error)
            }
            Self::Transport(TransportError::Connection(_) | TransportError::State) => {
                connection_ended
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod error_tests {
    use super::VideoError;
    use foldvia_transport::TransportError;
    #[test]
    fn network_availability_never_inferred_from_error_text() {
        for error in [
            TransportError::Authentication,
            TransportError::Connection("network timed out".into()),
            TransportError::Io(std::io::ErrorKind::PermissionDenied.into()),
        ] {
            assert!(!VideoError::from(error).recoverable(false));
        }
        assert!(
            VideoError::from(TransportError::Io(
                std::io::ErrorKind::NetworkUnreachable.into()
            ))
            .recoverable(false)
        );
        for error in [
            TransportError::Authentication,
            TransportError::Io(std::io::ErrorKind::PermissionDenied.into()),
        ] {
            assert!(!VideoError::from(error).recoverable(true));
        }
        assert!(!VideoError::from(TransportError::State).recoverable(false));
        assert!(VideoError::from(TransportError::State).recoverable(true));
        assert!(VideoError::from(TransportError::Connection("closed".into())).recoverable(true));
        assert!(
            VideoError::from(TransportError::Quic(quinn::ConnectionError::TimedOut))
                .recoverable(false)
        );
        assert!(
            !VideoError::from(TransportError::Quic(quinn::ConnectionError::LocallyClosed))
                .recoverable(true)
        );
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    PrimaryDisplay,
    DisplayName(String),
    WindowRequired,
    #[cfg(windows)]
    Window(foldvia_platform::win32::capture::WindowId),
}
impl From<&crate::Settings> for Source {
    fn from(settings: &crate::Settings) -> Self {
        if let Some(window) = &settings.capture_window {
            #[cfg(windows)]
            if let Some(id) = window.id {
                return Self::Window(id);
            }
            let _ = window;
            return Self::WindowRequired;
        }
        settings
            .capture_display
            .clone()
            .map_or(Self::PrimaryDisplay, Self::DisplayName)
    }
}
#[cfg(windows)]
impl Source {
    pub(crate) fn target(
        &self,
    ) -> Result<foldvia_platform::win32::capture::CaptureTarget, Box<dyn std::error::Error>> {
        use foldvia_platform::win32::{capture::CaptureTarget, graphics::displays};
        let name = match self {
            Self::WindowRequired => {
                return Err("请重新选择要共享的窗口；不会自动改为共享桌面。".into());
            }
            Self::Window(id) => return Ok(CaptureTarget::Window(*id)),
            Self::PrimaryDisplay => {
                foldvia_platform::monitors()?
                    .into_iter()
                    .find(|d| d.primary)
                    .ok_or("系统没有可用的主显示器。")?
                    .name
            }
            Self::DisplayName(name) => name.clone(),
        };
        Ok(CaptureTarget::Display(
            displays()?
                .into_iter()
                .find(|d| d.name == name)
                .ok_or("选择的共享显示器已断开或不可用。")?
                .id,
        ))
    }
}

/// Initial configuration and latest local intent. The media owner serializes
/// changes with negotiation; native workers never read mutable UI settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub source: Source,
    pub request: foldvia_protocol::video::VideoRequest,
}
impl From<&crate::Settings> for Options {
    fn from(settings: &crate::Settings) -> Self {
        Self {
            source: Source::from(settings),
            request: settings.video,
        }
    }
}
/// Application-owned native services shared across authorized sessions.
#[derive(Clone, Default)]
pub struct Services {
    pub inputs: foldvia_platform::input::InputService,
    #[cfg(windows)]
    pub audio: crate::audio::AudioHub,
}
/// Session-level audio events that need the application's authorization UI.
/// Audio data itself never crosses this boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    AudioRevoked,
    DroppedFile(Result<std::path::PathBuf, String>),
}
pub enum Command {
    RetryAudio,
    RevokeAudio,
    SetAudioMuted(bool),
}
#[derive(Default)]
pub struct Runtime {
    pub services: Services,
    pub commands: Option<tokio::sync::mpsc::Receiver<Command>>,
    pub notices: Option<tokio::sync::mpsc::Sender<Notice>>,
    pub updates: Option<tokio::sync::watch::Receiver<Options>>,
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires an unlocked desktop and actual hardware display; saves no pixels"]
    fn selected_display_is_exact_and_missing_display_never_falls_back() {
        use foldvia_platform::win32::capture::{
            CaptureEvent, CaptureOptions, CaptureTarget, WgcCapture,
        };
        use std::time::{Duration, Instant};
        let primary = foldvia_platform::monitors()
            .unwrap()
            .into_iter()
            .find(|d| d.primary)
            .unwrap();
        let target = Source::DisplayName(primary.name.clone()).target().unwrap();
        let CaptureTarget::Display(named) = target else {
            panic!("not a display");
        };
        let CaptureTarget::Display(automatic) = Source::PrimaryDisplay.target().unwrap() else {
            panic!("not a display");
        };
        assert_eq!(named, automatic);
        assert!(
            Source::DisplayName("missing-foldvia-display".into())
                .target()
                .is_err()
        );
        let mut capture = WgcCapture::open(target, CaptureOptions::default()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(
                Instant::now() < deadline,
                "selected display did not deliver a frame"
            );
            match capture.next(Duration::from_millis(10)).unwrap() {
                Some(CaptureEvent::Frame(frame)) => {
                    let info = frame.info();
                    assert_eq!((info.width, info.height), (primary.width, primary.height));
                    break;
                }
                Some(CaptureEvent::SizeChanged { .. }) => {
                    capture.complete_reconfigure().unwrap();
                }
                _ => {}
            }
        }
        println!(
            "named display and primary resolve to the same GPU output; actual frame delivered; missing name rejected; no CPU readback"
        );
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct VideoStatus {
    pub cursor: Option<foldvia_protocol::video::CursorState>,
    pub codec: Option<foldvia_protocol::video::VideoCodec>,
    pub audio: bool,
    pub audio_generation: u32,
    pub audio_status: Option<String>,
    pub generation: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub presented: u64,
    pub decoded_frames: u64,
    /// Runtime start to first successful DXGI submission.
    pub first_present_us: Option<u64>,
    pub present_interval_count: usize,
    pub present_interval_p95_us: Option<u32>,
    pub present_interval_p99_us: Option<u32>,
    /// Received, delivered, replaced, cumulative in the active WGC capture.
    pub capture_counts: Option<[u64; 3]>,
    pub encoded_video_bytes: u64,
    pub sent_video_and_fec_wire_bytes: u64,
    pub scheduled_frames: u64,
    pub deadline_drops: u64,
    pub encoded_frames: u64,
    pub keyframes: u64,
    pub keyframe_requests: u64,
    pub decoder_resets: u64,
    pub capture_encode_p95_us: u32,
    pub decode_present_p95_us: u32,
    pub media_budget_bytes_per_second: u64,
    pub bulk_budget_bytes_per_second: u64,
    pub udp_overruns: u64,
    pub path_send_failures: u64,
    pub receive_capacity_drops: u64,
    pub input_blocked: Option<foldvia_protocol::input::InputBlockReason>,
}

#[cfg(not(windows))]
pub async fn run(
    _peer: std::sync::Arc<crate::peer::ConnectedPeer>,
    _stream: foldvia_transport::records::SecureStream,
    _incoming: foldvia_transport::hub::MediaInbox,
    _options: Options,
    _gate: std::sync::Arc<crate::bulk::BulkGate>,
    _status: tokio::sync::mpsc::Sender<VideoStatus>,
    _runtime: Runtime,
) -> Result<VideoEnd, VideoError> {
    Err("此平台的原生桌面流水线尚未实现。".into())
}
