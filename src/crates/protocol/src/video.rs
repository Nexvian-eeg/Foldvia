//! Reliable video negotiation and native-UDP feedback. A generation is changed
//! only by the session owner, before any packets for the new format are sent.
use crate::{ProtocolError, RateFeedback};
use serde::{Deserialize, Serialize};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Av1,
}
impl VideoCodec {
    pub const PREFERENCE: [Self; 2] = [Self::H264, Self::Av1];
    pub fn negotiate(decoders: &[Self]) -> Result<Vec<Self>, ProtocolError> {
        if decoders.is_empty()
            || decoders.len() > Self::PREFERENCE.len()
            || decoders
                .iter()
                .enumerate()
                .any(|(i, c)| decoders[..i].contains(c))
        {
            return Err(ProtocolError::Malformed);
        }
        Ok(Self::PREFERENCE
            .into_iter()
            .filter(|c| decoders.contains(c))
            .collect())
    }
    pub fn media_kind(self) -> crate::MediaKind {
        match self {
            Self::H264 => crate::MediaKind::H264,
            Self::Av1 => crate::MediaKind::Av1,
        }
    }
    pub fn coded_block(self) -> u32 {
        match self {
            Self::H264 => 16,
            Self::Av1 => 128,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoRequest {
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate: u32,
}
impl Default for VideoRequest {
    fn default() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            fps: 60,
            bitrate: 8_000_000,
        }
    }
}
impl VideoRequest {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.max_width < 16
            || self.max_height < 16
            || self.max_width > 3840
            || self.max_height > 2160
            || self.fps == 0
            || self.fps > 144
            || !(500_000..=80_000_000).contains(&self.bitrate)
        {
            return Err(ProtocolError::Malformed);
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoFormat {
    pub codec: VideoCodec,
    pub generation: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub header: Vec<u8>,
}
impl VideoFormat {
    pub fn validate(&self, request: VideoRequest) -> Result<(), ProtocolError> {
        request.validate()?;
        if self.generation == 0
            || self.width < 16
            || self.height < 16
            || self.width > request.max_width
            || self.height > request.max_height
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
            || self.fps != request.fps
            || self.bitrate > request.bitrate
            || self.bitrate == 0
            || self.header.len() > 16384
        {
            return Err(ProtocolError::Malformed);
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum VideoControl {
    Capabilities {
        decoders: Vec<VideoCodec>,
        cursors: Vec<CursorShape>,
    },
    RejectFormat {
        generation: u32,
        codec: VideoCodec,
    },
    AudioRetry {
        generation: u32,
    },
    /// Viewer asks the host to authorize system audio for this session only.
    AudioRequest,
    /// Host accepted an in-session audio request; the viewer may now decode.
    AudioGrant,
    /// Host declined an in-session audio request.
    AudioDenied,
    AudioFailure {
        generation: u32,
        detail: String,
    },
    AudioStart {
        generation: u32,
    },
    AudioReady {
        generation: u32,
    },
    /// Withdraw audio permission. Desktop pause is handled at both endpoints.
    AudioStop {
        generation: u32,
    },
    Input(crate::input::InputBatch),
    InputStatus {
        generation: u32,
        blocked: Option<crate::input::InputBlockReason>,
    },
    Start(VideoRequest),
    /// Revisions bind each format to the viewer constraints it answers. Source
    /// changes and resizing can race a newer request on the other endpoint.
    Configure {
        revision: u64,
        request: VideoRequest,
    },
    Format {
        revision: u64,
        format: VideoFormat,
    },
    Cursor {
        generation: u32,
        state: CursorState,
    },
    CursorFallback,
    Ready {
        generation: u32,
    },
    Pause,
    Resume,
    Keyframe {
        generation: u32,
    },
    Stop,
    Bitrate {
        generation: u32,
        bitrate: u32,
    },
}

/// Standard semantic shapes use the viewer's native, theme-aware cursor. Custom
/// cursors retain WGC composition instead of losing pixels or animation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorShape {
    #[default]
    Embedded,
    Hidden,
    Arrow,
    Text,
    Crosshair,
    Hand,
    Wait,
    Progress,
    Help,
    NotAllowed,
    Move,
    ResizeHorizontal,
    ResizeVertical,
    ResizeNortheast,
    ResizeNorthwest,
    UpArrow,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CursorState {
    pub shape: CursorShape,
    pub position: Option<crate::input::Point>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepairRequest {
    pub stream: u16,
    pub generation: u32,
    pub sequence: u64,
    pub missing: Vec<u16>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum VideoFeedback {
    AudioAck {
        generation: u32,
        sequence: u64,
    },
    Rate {
        generation: u32,
        report: RateFeedback,
        /// Latest authenticated media/FEC sender timestamp seen by the viewer.
        /// Feedback acknowledgements cannot establish video delivery.
        media_received_us: Option<u64>,
    },
    Nack(RepairRequest),
    Keyframe {
        generation: u32,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedbackEnvelope {
    pub sent_us: u64,
    pub feedback: VideoFeedback,
}

#[cfg(test)]
mod codec_tests {
    use super::*;
    #[test]
    fn negotiation_is_explicit_bounded_and_deterministic() {
        assert_eq!(
            VideoCodec::negotiate(&[VideoCodec::H264, VideoCodec::Av1]).unwrap(),
            VideoCodec::PREFERENCE
        );
        assert_eq!(
            VideoCodec::negotiate(&[VideoCodec::H264]).unwrap(),
            vec![VideoCodec::H264]
        );
        assert!(VideoCodec::negotiate(&[]).is_err());
        assert!(VideoCodec::negotiate(&[VideoCodec::Av1, VideoCodec::Av1]).is_err());
    }
}
