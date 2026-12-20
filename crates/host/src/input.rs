//! Injects remote input as CoreGraphics HID events.
//!
//! Events are posted the moment they arrive: no queueing, coalescing or pacing.
//! Requires the Accessibility permission (System Settings → Privacy & Security
//! → Accessibility); without it macOS silently discards posted events.

use opensky_mac::cg::*;
use opensky_mac::cf::CFRelease;
use opensky_protocol::input::{InputEvent, MouseButton};
use opensky_protocol::keymap::{hid_to_mac_vk, modifier_of, Modifier};
use std::collections::BTreeSet;

/// `kCGKeyboardEventAutorepeat`
const KEYBOARD_EVENT_AUTOREPEAT: u32 = 8;
/// `kCGMouseEventButtonNumber`
const MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
/// Two presses of the same button closer than this (and near each other) are a double-click.
const MULTI_CLICK_US: u64 = 500_000;
const MULTI_CLICK_RADIUS: f64 = 4.0;

struct Click {
    button: MouseButton,
    at_us: u64,
    pos: CGPoint,
    count: i64,
}

pub struct Injector {
    source: CGEventSourceRef,
    /// Global bounds (in points) of the display being streamed.
    bounds: CGRect,
    pos: CGPoint,
    buttons_down: BTreeSet<u8>,
    keys_down: BTreeSet<u16>,
    last_click: Option<Click>,
    /// Sub-pixel scroll remainders carried between events.
    scroll_rem: (f32, f32),
    pub events_posted: u64,
    pub events_ignored: u64,
}

// The event source is only ever used from the single task that owns the injector.
unsafe impl Send for Injector {}

fn button_index(b: MouseButton) -> u8 {
    match b {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
    }
}

impl Injector {
    /// `display_id` is the display the stream shows; pointer positions are
    /// mapped onto its bounds.
    pub fn new(display_id: u32) -> Option<Self> {
        let source = unsafe { CGEventSourceCreate(kCGEventSourceStateHIDSystemState) };
        if source.is_null() {
            return None;
        }
        // By default macOS suppresses real keyboard/mouse input for 250 ms
        // after a synthetic event. Nobody should be locked out of their own
        // Mac by a remote session.
        unsafe { CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0) };
        let bounds = unsafe { CGDisplayBounds(display_id) };
        let pos = CGPoint { x: bounds.origin.x + bounds.size.width / 2.0, y: bounds.origin.y + bounds.size.height / 2.0 };
        Some(Self {
            source,
            bounds,
            pos,
            buttons_down: BTreeSet::new(),
            keys_down: BTreeSet::new(),
            last_click: None,
            scroll_rem: (0.0, 0.0),
            events_posted: 0,
            events_ignored: 0,
        })
    }

    /// Maps a normalised position onto the display, staying inside its bounds.
    fn map(&self, x: f32, y: f32) -> CGPoint {
        map_point(self.bounds, x, y)
    }

    /// Modifier flags implied by the keys currently held.
    fn flags(&self) -> u64 {
        modifier_flags(self.keys_down.iter().copied())
    }

    /// Posts and releases `event`. Returns false if the event could not be
    /// created (null), in which case nothing happened.
    fn post(&mut self, event: CGEventRef) -> bool {
        if event.is_null() {
            self.events_ignored += 1;
            return false;
        }
        unsafe {
            CGEventPost(kCGHIDEventTap, event);
            CFRelease(event);
        }
        self.events_posted += 1;
        true
    }

    fn mouse_event(&mut self, kind: u32, button: MouseButton, click_count: i64) -> bool {
        let cg_button = match button {
            MouseButton::Left => kCGMouseButtonLeft,
            MouseButton::Right => kCGMouseButtonRight,
            _ => kCGMouseButtonCenter,
        };
        let event = unsafe { CGEventCreateMouseEvent(self.source, kind, self.pos, cg_button) };
        if !event.is_null() {
            unsafe {
                CGEventSetFlags(event, self.flags());
                if click_count > 0 {
                    CGEventSetIntegerValueField(event, kCGMouseEventClickState, click_count);
                }
                if matches!(button, MouseButton::Back | MouseButton::Forward) {
                    CGEventSetIntegerValueField(event, MOUSE_EVENT_BUTTON_NUMBER, button_index(button) as i64);
                }
            }
        }
        self.post(event)
    }

    pub fn handle(&mut self, event: &InputEvent, now_us: u64) {
        match *event {
            InputEvent::MouseMove { x, y } => {
                if !(x.is_finite() && y.is_finite()) {
                    self.events_ignored += 1;
                    return;
                }
                self.pos = self.map(x, y);
                // While a button is held macOS expects "dragged" events, or
                // drags, selections and window moves do not track.
                let (kind, button) = match self.buttons_down.iter().next().copied() {
                    Some(0) => (kCGEventLeftMouseDragged, MouseButton::Left),
                    Some(1) => (kCGEventRightMouseDragged, MouseButton::Right),
                    Some(2) => (kCGEventOtherMouseDragged, MouseButton::Middle),
                    Some(3) => (kCGEventOtherMouseDragged, MouseButton::Back),
                    Some(_) => (kCGEventOtherMouseDragged, MouseButton::Forward),
                    None => (kCGEventMouseMoved, MouseButton::Left),
                };
                self.mouse_event(kind, button, 0);
            }
            InputEvent::MouseButton { button, pressed, x, y } => {
                if !(x.is_finite() && y.is_finite()) {
                    self.events_ignored += 1;
                    return;
                }
                self.pos = self.map(x, y);
                let idx = button_index(button);
                // Ignore a release we never saw the press for, and a repeated press.
                if pressed == self.buttons_down.contains(&idx) {
                    self.events_ignored += 1;
                    return;
                }
                let count = if pressed {
                    let count = match &self.last_click {
                        Some(c)
                            if c.button == button
                                && now_us.saturating_sub(c.at_us) <= MULTI_CLICK_US
                                && (c.pos.x - self.pos.x).abs() <= MULTI_CLICK_RADIUS
                                && (c.pos.y - self.pos.y).abs() <= MULTI_CLICK_RADIUS =>
                        {
                            c.count + 1
                        }
                        _ => 1,
                    };
                    self.last_click = Some(Click { button, at_us: now_us, pos: self.pos, count });
                    count
                } else {
                    self.last_click.as_ref().filter(|c| c.button == button).map_or(1, |c| c.count)
                };
                let kind = match (button, pressed) {
                    (MouseButton::Left, true) => kCGEventLeftMouseDown,
                    (MouseButton::Left, false) => kCGEventLeftMouseUp,
                    (MouseButton::Right, true) => kCGEventRightMouseDown,
                    (MouseButton::Right, false) => kCGEventRightMouseUp,
                    (_, true) => kCGEventOtherMouseDown,
                    (_, false) => kCGEventOtherMouseUp,
                };
                // The held-set mirrors what the system was actually told: it is
                // updated only if the event really was posted, so a failed
                // release is still known (and retried by `release_all`), and a
                // failed press is not later "released".
                if self.mouse_event(kind, button, count) {
                    if pressed {
                        self.buttons_down.insert(idx);
                    } else {
                        self.buttons_down.remove(&idx);
                    }
                }
            }
            InputEvent::Scroll { dx, dy, precise } => {
                if !(dx.is_finite() && dy.is_finite()) {
                    self.events_ignored += 1;
                    return;
                }
                let (units, wx, wy) = if precise {
                    // Carry fractional pixels so slow trackpad scrolls are not lost.
                    let (fx, fy) = (dx + self.scroll_rem.0, dy + self.scroll_rem.1);
                    let (ix, iy) = (fx.trunc(), fy.trunc());
                    self.scroll_rem = (fx - ix, fy - iy);
                    (kCGScrollEventUnitPixel, ix, iy)
                } else {
                    (kCGScrollEventUnitLine, dx.round(), dy.round())
                };
                let (wx, wy) = (wx.clamp(-10_000.0, 10_000.0) as i32, wy.clamp(-10_000.0, 10_000.0) as i32);
                if wx == 0 && wy == 0 {
                    return;
                }
                let event = unsafe { CGEventCreateScrollWheelEvent2(self.source, units, 2, wy, wx, 0) };
                if !event.is_null() {
                    unsafe { CGEventSetFlags(event, self.flags()) };
                }
                self.post(event);
            }
            InputEvent::Key { usage, pressed } => {
                let Some(vk) = hid_to_mac_vk(usage) else {
                    self.events_ignored += 1;
                    return;
                };
                let repeat = pressed && self.keys_down.contains(&usage);
                if !pressed && !self.keys_down.contains(&usage) {
                    // A release for a key we do not think is down: harmless, but
                    // posting it could cancel a key the local user is holding.
                    self.events_ignored += 1;
                    return;
                }
                // Modifier flags on the event must reflect the state *after*
                // this key: include a pressed modifier, exclude a released one.
                if pressed {
                    self.keys_down.insert(usage);
                } else {
                    self.keys_down.remove(&usage);
                }
                let posted = self.key_event(vk, pressed, repeat);
                // Keep the held-set truthful if the event could not be created.
                if !posted {
                    if pressed && !repeat {
                        self.keys_down.remove(&usage);
                    } else if !pressed {
                        self.keys_down.insert(usage);
                    }
                }
            }
            InputEvent::ReleaseAll => self.release_all(),
        }
    }

    fn key_event(&mut self, vk: u16, pressed: bool, repeat: bool) -> bool {
        let event = unsafe { CGEventCreateKeyboardEvent(self.source, vk, pressed) };
        if !event.is_null() {
            unsafe {
                // Set flags explicitly: relying on the system to combine a
                // posted modifier with a later key is not dependable.
                CGEventSetFlags(event, self.flags());
                if repeat {
                    CGEventSetIntegerValueField(event, KEYBOARD_EVENT_AUTOREPEAT, 1);
                }
            }
        }
        self.post(event)
    }

    /// Releases every key and button we are holding, so nothing stays stuck
    /// down when the client loses focus or disconnects. A release that cannot
    /// be posted stays recorded as held and is retried a few times.
    pub fn release_all(&mut self) {
        for _attempt in 0..3 {
            if !self.anything_held() {
                break;
            }
            let keys: Vec<u16> = self.keys_down.iter().copied().collect();
            // Release ordinary keys before modifiers so no key-up fires with a
            // different modifier state than its key-down.
            let ordered = keys.iter().copied().filter(|u| modifier_of(*u).is_none()).chain(keys.iter().copied().filter(|u| modifier_of(*u).is_some()));
            for usage in ordered {
                let Some(vk) = hid_to_mac_vk(usage) else {
                    self.keys_down.remove(&usage);
                    continue;
                };
                self.keys_down.remove(&usage); // so the event's flags exclude it
                if !self.key_event(vk, false, false) {
                    self.keys_down.insert(usage);
                }
            }
            let buttons: Vec<u8> = self.buttons_down.iter().copied().collect();
            for idx in buttons {
                let (kind, button) = match idx {
                    0 => (kCGEventLeftMouseUp, MouseButton::Left),
                    1 => (kCGEventRightMouseUp, MouseButton::Right),
                    2 => (kCGEventOtherMouseUp, MouseButton::Middle),
                    3 => (kCGEventOtherMouseUp, MouseButton::Back),
                    _ => (kCGEventOtherMouseUp, MouseButton::Forward),
                };
                if self.mouse_event(kind, button, 1) {
                    self.buttons_down.remove(&idx);
                }
            }
        }
    }

    /// True if any key or button is currently held on behalf of the client.
    pub fn anything_held(&self) -> bool {
        !self.keys_down.is_empty() || !self.buttons_down.is_empty()
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
        unsafe { CFRelease(self.source) };
    }
}

/// Maps a normalised `(0..=1, 0..=1)` position onto `bounds`, clamped so the
/// pointer can never be thrown onto another display.
pub fn map_point(bounds: CGRect, x: f32, y: f32) -> CGPoint {
    let nx = (x as f64).clamp(0.0, 1.0);
    let ny = (y as f64).clamp(0.0, 1.0);
    // The last addressable point is one less than the size.
    let max_x = (bounds.size.width - 1.0).max(0.0);
    let max_y = (bounds.size.height - 1.0).max(0.0);
    CGPoint { x: bounds.origin.x + nx * max_x, y: bounds.origin.y + ny * max_y }
}

/// CoreGraphics modifier flags for a set of held keys (HID usages).
pub fn modifier_flags(keys: impl Iterator<Item = u16>) -> u64 {
    let mut flags = 0u64;
    for u in keys {
        flags |= match modifier_of(u) {
            Some(Modifier::Shift) => kCGEventFlagMaskShift,
            Some(Modifier::Control) => kCGEventFlagMaskControl,
            Some(Modifier::Alt) => kCGEventFlagMaskAlternate,
            Some(Modifier::Meta) => kCGEventFlagMaskCommand,
            Some(Modifier::Fn) => kCGEventFlagMaskSecondaryFn,
            None => 0,
        };
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;
    use opensky_protocol::keymap::usage;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
        CGRect { origin: CGPoint { x, y }, size: CGSize { width: w, height: h } }
    }

    #[test]
    fn positions_map_onto_the_display_and_clamp() {
        let b = rect(0.0, 0.0, 1728.0, 1117.0);
        assert_eq!(map_point(b, 0.0, 0.0), CGPoint { x: 0.0, y: 0.0 });
        assert_eq!(map_point(b, 1.0, 1.0), CGPoint { x: 1727.0, y: 1116.0 });
        assert_eq!(map_point(b, 0.5, 0.5), CGPoint { x: 863.5, y: 558.0 });
        // Out-of-range input cannot escape the display.
        assert_eq!(map_point(b, -3.0, 9.0), CGPoint { x: 0.0, y: 1116.0 });
        // A secondary display to the left of the main one has a negative origin.
        let left = rect(-1920.0, 0.0, 1920.0, 1080.0);
        assert_eq!(map_point(left, 0.0, 1.0), CGPoint { x: -1920.0, y: 1079.0 });
        assert_eq!(map_point(left, 1.0, 0.0), CGPoint { x: -1.0, y: 0.0 });
    }

    #[test]
    fn modifier_flags_follow_held_keys() {
        assert_eq!(modifier_flags([usage::A].into_iter()), 0);
        assert_eq!(modifier_flags([usage::SHIFT_LEFT, usage::A].into_iter()), kCGEventFlagMaskShift);
        assert_eq!(
            modifier_flags([usage::META_RIGHT, usage::ALT_LEFT, usage::CONTROL_LEFT].into_iter()),
            kCGEventFlagMaskCommand | kCGEventFlagMaskAlternate | kCGEventFlagMaskControl
        );
        assert_eq!(modifier_flags([usage::SHIFT_LEFT, usage::SHIFT_RIGHT].into_iter()), kCGEventFlagMaskShift);
    }
}
