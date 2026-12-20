//! The queue between the UI thread and the input stream.
//!
//! Input is sent on a reliable, ordered stream, so if the network stalls,
//! events back up here. Left alone that turns a short stall into long-lived
//! control lag: when the link recovers the host would replay every stale
//! pointer position before reaching the click or key that matters. So:
//!
//! * **Pointer moves are coalesced.** Only the newest position between two
//!   discrete events survives; the order of everything else is preserved.
//! * **Scroll deltas are summed** the same way.
//! * **The queue is bounded.** If even coalesced it overflows (hundreds of
//!   discrete events with no progress), it is replaced by a single
//!   `ReleaseAll`: every key and button the host holds for us is let go and
//!   input resumes from a clean state. Nothing is ever dropped in a way that
//!   could leave a key or button stuck down.

use opensky_protocol::input::InputEvent;
use parking_lot::Mutex;
use std::collections::VecDeque;
use tokio::sync::Notify;

/// Discrete events that may wait before the queue gives up and resynchronises.
pub const MAX_QUEUED: usize = 256;

#[derive(Default)]
struct Inner {
    events: VecDeque<InputEvent>,
    closed: bool,
    resyncs: u64,
    coalesced: u64,
}

#[derive(Default)]
pub struct InputQueue {
    inner: Mutex<Inner>,
    ready: Notify,
}

impl InputQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues an event. Never blocks beyond a momentary lock, so it is safe to
    /// call from the UI thread.
    pub fn push(&self, event: InputEvent) {
        {
            let mut q = self.inner.lock();
            if q.closed {
                return;
            }
            match (q.events.back_mut(), event) {
                // A newer absolute position makes the unsent older one pointless.
                (Some(InputEvent::MouseMove { x, y }), InputEvent::MouseMove { x: nx, y: ny }) => {
                    (*x, *y) = (nx, ny);
                    q.coalesced += 1;
                }
                // Unsent scrolling of the same kind adds up.
                (Some(InputEvent::Scroll { dx, dy, precise }), InputEvent::Scroll { dx: ndx, dy: ndy, precise: np }) if *precise == np => {
                    *dx += ndx;
                    *dy += ndy;
                    q.coalesced += 1;
                }
                // Releasing everything supersedes whatever was waiting.
                (_, InputEvent::ReleaseAll) => {
                    q.events.clear();
                    q.events.push_back(InputEvent::ReleaseAll);
                }
                _ => {
                    if q.events.len() >= MAX_QUEUED {
                        // Hopelessly behind. Start again from "nothing held".
                        q.events.clear();
                        q.events.push_back(InputEvent::ReleaseAll);
                        q.resyncs += 1;
                    }
                    q.events.push_back(event);
                }
            }
        }
        self.ready.notify_one();
    }

    /// Waits for the next event to send. `None` once the queue is closed and empty.
    pub async fn pop(&self) -> Option<InputEvent> {
        loop {
            // Register interest before checking, so a push between the check
            // and the await cannot be missed.
            let notified = self.ready.notified();
            {
                let mut q = self.inner.lock();
                if let Some(event) = q.events.pop_front() {
                    return Some(event);
                }
                if q.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    /// No more events will be accepted; `pop` returns `None` once drained.
    pub fn close(&self) {
        self.inner.lock().closed = true;
        self.ready.notify_one();
    }

    pub fn len(&self) -> usize {
        self.inner.lock().events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many times the queue overflowed and was reset to a `ReleaseAll`.
    pub fn resyncs(&self) -> u64 {
        self.inner.lock().resyncs
    }

    /// How many events were merged into one already waiting.
    pub fn coalesced(&self) -> u64 {
        self.inner.lock().coalesced
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opensky_protocol::input::MouseButton;

    fn drain(q: &InputQueue) -> Vec<InputEvent> {
        let mut out = Vec::new();
        while let Some(e) = q.inner.lock().events.pop_front() {
            out.push(e);
        }
        out
    }

    fn mv(x: f32) -> InputEvent {
        InputEvent::MouseMove { x, y: 1.0 - x }
    }

    fn key(usage: u16, pressed: bool) -> InputEvent {
        InputEvent::Key { usage, pressed }
    }

    fn click(pressed: bool) -> InputEvent {
        InputEvent::MouseButton { button: MouseButton::Left, pressed, x: 0.5, y: 0.5 }
    }

    /// The stalled-link scenario: thousands of moves pile up around a click and
    /// a key press. What comes out is short, current, and in order.
    #[test]
    fn stale_pointer_positions_are_dropped_but_discrete_events_keep_their_order() {
        let q = InputQueue::new();
        for i in 0..1_000 {
            q.push(mv(i as f32 / 1_000.0));
        }
        q.push(click(true));
        for i in 0..1_000 {
            q.push(mv(0.2 + i as f32 / 10_000.0));
        }
        q.push(click(false));
        q.push(key(4, true));
        q.push(key(4, false));
        for i in 0..500 {
            q.push(mv(0.9 + i as f32 / 10_000.0));
        }
        assert_eq!(q.len(), 7, "2,504 events collapse to seven");
        assert_eq!(q.coalesced(), 2_497);
        assert_eq!(
            drain(&q),
            vec![
                mv(0.999),             // where the pointer was when the button went down
                click(true),
                mv(0.2 + 0.0999),      // where it was when it came up
                click(false),
                key(4, true),
                key(4, false),
                mv(0.9 + 0.0499),      // where it is now
            ]
        );
        assert_eq!(q.resyncs(), 0);
    }

    #[test]
    fn scrolling_accumulates_per_kind() {
        let q = InputQueue::new();
        for _ in 0..10 {
            q.push(InputEvent::Scroll { dx: 1.0, dy: -2.0, precise: true });
        }
        q.push(InputEvent::Scroll { dx: 0.0, dy: 1.0, precise: false }); // a wheel notch: different units
        q.push(InputEvent::Scroll { dx: 0.0, dy: 1.0, precise: false });
        assert_eq!(
            drain(&q),
            vec![InputEvent::Scroll { dx: 10.0, dy: -20.0, precise: true }, InputEvent::Scroll { dx: 0.0, dy: 2.0, precise: false }]
        );
    }

    #[test]
    fn key_events_are_never_merged() {
        let q = InputQueue::new();
        for _ in 0..3 {
            q.push(key(4, true)); // auto-repeat
        }
        q.push(key(4, false));
        assert_eq!(q.len(), 4);
    }

    /// Hundreds of discrete events with no progress: rather than grow without
    /// bound (or drop a release and leave a key stuck), reset to a known state.
    #[test]
    fn overflow_resynchronises_with_release_all() {
        let q = InputQueue::new();
        q.push(key(0xE1, true)); // shift goes down and stays down
        for i in 0..MAX_QUEUED as u16 * 2 {
            q.push(key(4 + (i % 20), i % 2 == 0));
        }
        assert!(q.len() <= MAX_QUEUED + 1, "bounded: {}", q.len());
        assert!(q.resyncs() >= 1);
        let events = drain(&q);
        assert_eq!(events[0], InputEvent::ReleaseAll, "the host is told to let go of everything first");
        assert!(!events.contains(&key(0xE1, true)), "the stale press is gone, and so cannot stick");
    }

    #[test]
    fn release_all_supersedes_everything_waiting() {
        let q = InputQueue::new();
        q.push(key(4, true));
        q.push(mv(0.5));
        q.push(click(true));
        q.push(InputEvent::ReleaseAll);
        assert_eq!(drain(&q), vec![InputEvent::ReleaseAll]);
    }

    #[tokio::test]
    async fn pop_waits_for_events_and_ends_on_close() {
        let q = std::sync::Arc::new(InputQueue::new());
        let reader = {
            let q = q.clone();
            tokio::spawn(async move {
                let mut seen = Vec::new();
                while let Some(e) = q.pop().await {
                    seen.push(e);
                }
                seen
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        q.push(key(4, true));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        q.push(key(4, false));
        q.close();
        q.push(key(5, true)); // ignored after close
        assert_eq!(reader.await.unwrap(), vec![key(4, true), key(4, false)]);
    }

    /// A reader that is stalled for a while (blocked on the network) and then
    /// resumes sees the newest pointer position immediately.
    #[tokio::test]
    async fn a_stalled_reader_resumes_at_the_current_position() {
        let q = InputQueue::new();
        q.push(mv(0.1));
        assert_eq!(q.pop().await, Some(mv(0.1)));
        // The reader is now "writing" and makes no progress while the user
        // keeps moving and then clicks.
        for i in 0..5_000 {
            q.push(mv(i as f32 / 5_000.0));
        }
        q.push(click(true));
        // On resuming it gets the position at the click, then the click: two
        // events, not five thousand.
        assert_eq!(q.pop().await, Some(mv(4_999.0 / 5_000.0)));
        assert_eq!(q.pop().await, Some(click(true)));
        assert!(q.is_empty());
    }
}
