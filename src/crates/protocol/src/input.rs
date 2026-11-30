//! Reliable input belongs to the authorized desktop generation, never UDP.
use crate::ProtocolError;
use serde::{Deserialize, Serialize};

/// Recoverable local window constraints, reported over the authorized channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum InputBlockReason {
    #[error("被捕获窗口受到遮挡，输入已暂停。")]
    WindowOccluded,
    #[error("请先聚焦被捕获窗口，再输入文字或按键。")]
    WindowNotFocused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    pub x: u16,
    pub y: u16,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// PC/AT set-1 make code plus E0 prefix, not a platform's arbitrary key index.
pub struct ScanCode {
    pub code: u8,
    pub extended: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum InputEvent {
    Move(Point),
    Button {
        point: Point,
        button: Button,
        down: bool,
    },
    Wheel {
        point: Point,
        horizontal: bool,
        delta: i16,
    },
    Key {
        scan: ScanCode,
        down: bool,
    },
    Text(String),
    /// Pause uses an E1 sequence, which cannot be represented as an E0 scan.
    Pause,
    ReleaseAll,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputBatch {
    pub generation: u32,
    pub events: Vec<InputEvent>,
}
impl InputBatch {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.generation == 0 || self.events.is_empty() || self.events.len() > 32 {
            return Err(ProtocolError::Malformed);
        }
        let mut text_bytes = 0;
        for event in &self.events {
            match event {
                InputEvent::Key { scan, .. } if scan.code == 0 || scan.code > 0x7f => {
                    return Err(ProtocolError::Malformed);
                }
                InputEvent::Text(text) => {
                    text_bytes += text.len();
                    if text.is_empty() || text.contains('\0') || text_bytes > 4096 {
                        return Err(ProtocolError::Length);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}
/// Pixel rectangle shared by GPU aspect-fit presentation and pointer mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}
impl Viewport {
    pub fn fit(source: (u32, u32), target: (u32, u32)) -> Option<Self> {
        if source.0 == 0 || source.1 == 0 || target.0 == 0 || target.1 == 0 {
            return None;
        }
        let scale = (target.0 as f64 / source.0 as f64).min(target.1 as f64 / source.1 as f64);
        let width = (source.0 as f64 * scale).round().max(1.0) as u32;
        let height = (source.1 as f64 * scale).round().max(1.0) as u32;
        Some(Self {
            left: (target.0 - width) as i32 / 2,
            top: (target.1 - height) as i32 / 2,
            width,
            height,
        })
    }
    pub fn point(self, x: i32, y: i32, dragging: bool) -> Option<Point> {
        let x = x as i64 - self.left as i64;
        let y = y as i64 - self.top as i64;
        if !dragging && (x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64) {
            return None;
        }
        let axis = |p: i64, size: u32| {
            ((p.clamp(0, size.saturating_sub(1) as i64) as u64 * 65535)
                / size.saturating_sub(1).max(1) as u64) as u16
        };
        Some(Point {
            x: axis(x, self.width),
            y: axis(y, self.height),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn letterbox_edges_and_drag_clamping_match_rendered_pixels() {
        let view = Viewport::fit((1920, 1080), (1000, 1000)).unwrap();
        assert_eq!(
            view,
            Viewport {
                left: 0,
                top: 218,
                width: 1000,
                height: 563
            }
        );
        assert_eq!(view.point(0, 218, false), Some(Point { x: 0, y: 0 }));
        assert_eq!(
            view.point(999, 780, false),
            Some(Point { x: 65535, y: 65535 })
        );
        assert_eq!(view.point(500, 217, false), None);
        assert_eq!(
            view.point(1100, 1200, true),
            Some(Point { x: 65535, y: 65535 })
        );
        assert!(Viewport::fit((0, 1), (1, 1)).is_none());
    }
    #[test]
    fn untrusted_input_bounds() {
        let mut batch = InputBatch {
            generation: 1,
            events: vec![InputEvent::ReleaseAll],
        };
        assert!(batch.validate().is_ok());
        batch.events = vec![InputEvent::Text("汉".repeat(1400))];
        assert!(batch.validate().is_err());
        batch.events = vec![InputEvent::Key {
            scan: ScanCode {
                code: 0,
                extended: false,
            },
            down: true,
        }];
        assert!(batch.validate().is_err());
        batch.events = vec![InputEvent::ReleaseAll; 33];
        assert!(batch.validate().is_err());
    }
}
