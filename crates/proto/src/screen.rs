//! Screen sharing between two contacts.
//!
//! The device sharing its screen connects with [`ALPN`], opens one bidirectional stream and
//! sends [`ToViewer::Invite`]. The viewer answers with [`ToSharer::Accept`] or
//! [`ToSharer::Decline`]. The picture then travels on one-way streams as [`FrameHeader`] +
//! H.264 data; each stream starts with a key frame. The viewer acknowledges every frame, which
//! is how the sharer knows how fast it may go.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// ALPN for screen sharing. Bump the suffix on breaking changes.
pub const ALPN: &[u8] = b"swarmshare/screen/0";

/// Upper bound on a control message.
pub const MAX_MESSAGE: usize = 16 * 1024;
/// Upper bound on one encoded frame.
pub const MAX_FRAME_BYTES: u32 = 8 * 1024 * 1024;
/// Upper bound on the picture's width and height.
pub const MAX_SIDE: usize = 4096;
/// Longest text in one [`Input::Text`].
pub const MAX_TEXT: usize = 256;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToViewer {
    Invite,
    /// The answer to [`ToSharer::RequestControl`], or control being taken back.
    Control(bool),
    /// There is no direct connection right now, so no picture is sent.
    Paused(bool),
    End(EndReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndReason {
    Stopped,
    NoDirectConnection,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToSharer {
    Accept,
    /// `busy`: already in another session, or unable to show a screen.
    Decline {
        busy: bool,
    },
    /// The frame with this number has arrived.
    Ack(u64),
    RequestControl,
    ReleaseControl,
    /// Ignored unless control was granted.
    Input(Input),
}

/// Keyboard and mouse input. Keys are whole presses, so a lost connection can't leave one
/// held down. Positions are fractions of the picture's width and height.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Input {
    Move {
        x: f32,
        y: f32,
    },
    Button {
        button: MouseButton,
        pressed: bool,
        x: f32,
        y: f32,
    },
    /// Lines; positive is right and down.
    Scroll {
        dx: i16,
        dy: i16,
    },
    Text(String),
    Key {
        key: Key,
        modifiers: Modifiers,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Delete,
    Escape,
    Space,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    /// F1 to F12.
    Function(u8),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modifiers {
    /// The main shortcut key: ⌘ on a Mac, Ctrl elsewhere.
    pub command: bool,
    /// The Control key of someone watching from a Mac.
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Input {
    /// Checks input from a peer before it is acted on.
    pub fn validate(&self) -> Result<()> {
        let inside = |v: f32| (0.0..=1.0).contains(&v); // false for NaN
        match self {
            Input::Move { x, y } | Input::Button { x, y, .. } => {
                ensure!(inside(*x) && inside(*y), "position outside the screen");
            }
            Input::Scroll { dx, dy } => {
                ensure!(
                    dx.unsigned_abs() <= 100 && dy.unsigned_abs() <= 100,
                    "scroll too large"
                );
            }
            Input::Text(t) => {
                ensure!(t.len() <= MAX_TEXT, "text too long");
                ensure!(
                    !t.chars().any(char::is_control),
                    "control characters in text"
                );
            }
            Input::Key { key, .. } => match key {
                Key::Char(c) => ensure!(!c.is_control(), "control character as a key"),
                Key::Function(n) => ensure!((1..=12).contains(n), "no such function key"),
                _ => {}
            },
        }
        Ok(())
    }
}

/// Precedes each frame's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub number: u64,
    pub len: u32,
}

impl FrameHeader {
    pub const SIZE: usize = 12;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut b = [0; Self::SIZE];
        b[..8].copy_from_slice(&self.number.to_be_bytes());
        b[8..].copy_from_slice(&self.len.to_be_bytes());
        b
    }

    pub fn decode(b: &[u8; Self::SIZE]) -> Result<Self> {
        let header = Self {
            number: u64::from_be_bytes(b[..8].try_into().expect("8 bytes")),
            len: u32::from_be_bytes(b[8..].try_into().expect("4 bytes")),
        };
        ensure!(
            header.len > 0 && header.len <= MAX_FRAME_BYTES,
            "bad frame size ({} bytes)",
            header.len
        );
        Ok(header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_header_roundtrip_and_limits() {
        let h = FrameHeader {
            number: 7,
            len: 1234,
        };
        assert_eq!(FrameHeader::decode(&h.encode()).unwrap(), h);
        for len in [0, MAX_FRAME_BYTES + 1, u32::MAX] {
            assert!(FrameHeader::decode(&FrameHeader { number: 1, len }.encode()).is_err());
        }
    }

    #[test]
    fn rejects_bad_input() {
        for (x, y) in [
            (-0.1, 0.5),
            (0.5, 1.1),
            (f32::NAN, 0.5),
            (f32::INFINITY, 0.),
        ] {
            assert!(Input::Move { x, y }.validate().is_err());
        }
        assert!(Input::Move { x: 0., y: 1. }.validate().is_ok());
        assert!(Input::Text("hello é".into()).validate().is_ok());
        assert!(Input::Text("a\u{1b}[2J".into()).validate().is_err());
        assert!(Input::Text("x".repeat(MAX_TEXT + 1)).validate().is_err());
        let scroll = |dy| Input::Scroll { dx: 0, dy };
        assert!(scroll(i16::MIN).validate().is_err());
        assert!(scroll(-5).validate().is_ok());
        let key = |key| Input::Key {
            key,
            modifiers: Modifiers::default(),
        };
        assert!(key(Key::Function(13)).validate().is_err());
        assert!(key(Key::Char('\n')).validate().is_err());
    }
}
