//! Remote input events (client → host), sent on a dedicated reliable stream.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    /// Absolute pointer position, normalised to `0.0..=1.0` across the streamed
    /// display (origin top-left). Resolution independent by construction.
    MouseMove { x: f32, y: f32 },
    MouseButton { button: MouseButton, pressed: bool, x: f32, y: f32 },
    /// Scroll deltas. `precise` deltas are in pixels (trackpads), otherwise lines.
    /// Positive `dy` scrolls content down (wheel away from the user), matching
    /// what the client's windowing system reports.
    Scroll { dx: f32, dy: f32, precise: bool },
    /// A physical key, identified by USB HID usage (keyboard page 0x07). Layout
    /// is applied by the host, so the host's keyboard layout wins.
    Key { usage: u16, pressed: bool },
    /// Release every key and button the host believes is held. Sent when the
    /// client window loses focus so nothing gets stuck down.
    ReleaseAll,
}
