//! A single-item, latest-wins handoff between the capture callback and the
//! encoder thread.
//!
//! Raw frames are independent of each other, so if the encoder is busy when a
//! new frame arrives the right thing to do is replace the waiting frame, never
//! queue behind it. Capture therefore never blocks and the encoder always works
//! on the freshest picture available.

use parking_lot::{Condvar, Mutex};
use std::time::Duration;

struct State<T> {
    item: Option<T>,
    closed: bool,
    poked: bool,
    replaced: u64,
}

pub struct LatestSlot<T> {
    state: Mutex<State<T>>,
    ready: Condvar,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Take<T> {
    Item(T),
    TimedOut,
    Closed,
}

impl<T> Default for LatestSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestSlot<T> {
    pub fn new() -> Self {
        Self { state: Mutex::new(State { item: None, closed: false, poked: false, replaced: 0 }), ready: Condvar::new() }
    }

    /// Stores `item`, discarding any item not yet taken. Never blocks.
    pub fn put(&self, item: T) {
        let mut s = self.state.lock();
        if s.closed {
            return;
        }
        if s.item.replace(item).is_some() {
            s.replaced += 1;
        }
        drop(s);
        self.ready.notify_one();
    }

    /// Wakes the taker without an item (its `take` returns `TimedOut` at once),
    /// so it can react to something other than a new frame.
    pub fn poke(&self) {
        let mut s = self.state.lock();
        s.poked = true;
        drop(s);
        self.ready.notify_one();
    }

    /// Waits up to `timeout` for an item.
    pub fn take(&self, timeout: Duration) -> Take<T> {
        let mut s = self.state.lock();
        if s.item.is_none() && !s.closed && !s.poked {
            self.ready.wait_for(&mut s, timeout);
        }
        s.poked = false;
        match s.item.take() {
            Some(item) => Take::Item(item),
            None if s.closed => Take::Closed,
            None => Take::TimedOut,
        }
    }

    /// Wakes the taker and makes every later `take` return `Closed`.
    pub fn close(&self) {
        let mut s = self.state.lock();
        s.closed = true;
        s.item = None;
        drop(s);
        self.ready.notify_all();
    }

    /// How many items were overwritten before being taken.
    pub fn replaced(&self) -> u64 {
        self.state.lock().replaced
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn latest_wins() {
        let slot = LatestSlot::new();
        slot.put(1);
        slot.put(2);
        slot.put(3);
        assert_eq!(slot.take(Duration::ZERO), Take::Item(3));
        assert_eq!(slot.take(Duration::ZERO), Take::TimedOut);
        assert_eq!(slot.replaced(), 2);
    }

    #[test]
    fn take_wakes_on_put_and_close() {
        let slot = Arc::new(LatestSlot::new());
        let s = slot.clone();
        let t = std::thread::spawn(move || s.take(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(20));
        slot.put(7u32);
        assert_eq!(t.join().unwrap(), Take::Item(7));

        let s = slot.clone();
        let t = std::thread::spawn(move || s.take(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(20));
        slot.close();
        assert_eq!(t.join().unwrap(), Take::Closed);
        slot.put(9);
        assert_eq!(slot.take(Duration::ZERO), Take::Closed, "puts after close are ignored");
    }

    #[test]
    fn poke_wakes_the_taker_once() {
        let slot = Arc::new(LatestSlot::<u32>::new());
        let s = slot.clone();
        let started = std::time::Instant::now();
        let t = std::thread::spawn(move || s.take(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(20));
        slot.poke();
        assert_eq!(t.join().unwrap(), Take::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1), "woken by the poke, not the timeout");
        // A poke with nobody waiting is consumed by the next take...
        slot.poke();
        assert_eq!(slot.take(Duration::from_secs(5)), Take::TimedOut);
        // ...and an item always wins over a poke.
        slot.poke();
        slot.put(4);
        assert_eq!(slot.take(Duration::ZERO), Take::Item(4));
    }
}
