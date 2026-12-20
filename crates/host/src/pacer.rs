//! Decides, moment to moment, what the encoder thread should do: encode the
//! newest capture, encode the previous picture again, or wait.
//!
//! It is a pure state machine (no clocks, no threads, no encoder), so every
//! policy here is unit tested with simulated time:
//!
//! * **Freshest frame, never a queue.** There is at most one waiting capture;
//!   it is encoded as soon as allowed.
//! * **Congestion.** While more than a small time budget of video is still
//!   queued for sending, nothing new is encoded.
//! * **Pacing.** Only when the controller has lowered the frame rate, and then
//!   in a way that prefers a capture that has just arrived over one that has
//!   been sitting since before the deadline.
//! * **Nothing is silently lost.** If the newest picture did not actually make
//!   it out (rate control dropped it, the send was refused), it is submitted
//!   again — otherwise a screen that then goes static would stay stale forever.
//! * **Keyframes on demand** are produced even when the screen is static, but
//!   no more often than every [`KEYFRAME_MIN_INTERVAL_US`].

use std::time::Duration;

/// Minimum spacing between forced keyframes. Requests arriving faster than
/// this are coalesced; each keyframe is a burst the link has to absorb.
pub const KEYFRAME_MIN_INTERVAL_US: u64 = 100_000;
/// How long to wait for a submitted picture to come out before submitting it again.
pub const REFRESH_RETRY_US: u64 = 60_000;
/// How soon to look again while holding back for congestion.
const CONGESTION_RETRY: Duration = Duration::from_millis(1);
/// Wait when there is nothing to do; a new capture or a poke wakes us sooner.
const IDLE_WAIT: Duration = Duration::from_millis(50);
/// Slack allowed for a fresh capture to arrive after it is due.
const FRESH_CAPTURE_SLACK_US: u64 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picture {
    /// The newest captured frame, not yet encoded.
    Pending,
    /// The picture most recently submitted to the encoder.
    Last,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Encode { picture: Picture, keyframe: bool },
    /// Wait this long for a new capture (or a poke), then ask again.
    Wait(Duration),
}

/// Everything the decision depends on, sampled by the encoder thread.
#[derive(Debug, Clone, Copy, Default)]
pub struct Inputs {
    pub now_us: u64,
    /// Capture time of the waiting frame, if there is one.
    pub pending_captured_us: Option<u64>,
    /// Whether a previously encoded picture is available to submit again.
    pub has_last: bool,
    /// A keyframe is needed (client asked, an output was lost, or first frame).
    pub want_keyframe: bool,
    /// Bytes queued for sending, and how many are tolerated before holding back.
    pub backlog_bytes: usize,
    pub backlog_budget: usize,
    /// Frame rate currently allowed by the rate controller.
    pub target_fps: u32,
    /// Tag of the newest submission known to have been sent successfully.
    pub delivered_tag: u64,
}

pub struct Pacer {
    source_fps: u32,
    /// Earliest time the next frame may be encoded when pacing (0 = no limit).
    next_allowed_us: u64,
    last_forced_us: Option<u64>,
    last_submit_us: u64,
    last_submitted_tag: u64,
    /// True while a frame is being held back for congestion (for counting).
    holding: bool,
    held: u64,
}

impl Pacer {
    pub fn new(source_fps: u32) -> Self {
        Self {
            source_fps: source_fps.max(1),
            next_allowed_us: 0,
            last_forced_us: None,
            last_submit_us: 0,
            last_submitted_tag: 0,
            holding: false,
            held: 0,
        }
    }

    /// Number of distinct times a frame was held back because of congestion.
    pub fn held_for_congestion(&self) -> u64 {
        self.held
    }

    fn keyframe_due(&self, i: &Inputs) -> bool {
        i.want_keyframe && self.last_forced_us.is_none_or(|t| i.now_us.saturating_sub(t) >= KEYFRAME_MIN_INTERVAL_US)
    }

    /// The newest submitted picture has not been sent and it is time to try again.
    fn refresh_due(&self, i: &Inputs) -> bool {
        i.has_last && self.unconfirmed(i) && i.now_us.saturating_sub(self.last_submit_us) >= REFRESH_RETRY_US
    }

    fn unconfirmed(&self, i: &Inputs) -> bool {
        self.last_submitted_tag != 0 && i.delivered_tag < self.last_submitted_tag
    }

    pub fn decide(&mut self, i: &Inputs) -> Action {
        let keyframe_due = self.keyframe_due(i) && (i.pending_captured_us.is_some() || i.has_last);
        let refresh_due = self.refresh_due(i);

        if i.pending_captured_us.is_none() && !keyframe_due && !refresh_due {
            self.holding = false;
            // Nothing to encode right now. Sleep until the next thing that can
            // become due on its own; a new capture wakes us regardless.
            let mut wait = IDLE_WAIT;
            if i.want_keyframe && i.has_last {
                if let Some(t) = self.last_forced_us {
                    wait = wait.min(Duration::from_micros((t + KEYFRAME_MIN_INTERVAL_US).saturating_sub(i.now_us)));
                }
            }
            if i.has_last && self.unconfirmed(i) {
                wait = wait.min(Duration::from_micros((self.last_submit_us + REFRESH_RETRY_US).saturating_sub(i.now_us)));
            }
            return Action::Wait(wait.max(Duration::from_micros(200)));
        }

        // Congestion: earlier frames are still queued, so do not add to them.
        // A waiting capture stays put and is superseded by any newer one, so
        // when the queue drains the freshest picture is encoded, not a backlog.
        if i.backlog_bytes > i.backlog_budget {
            if !self.holding {
                self.holding = true;
                self.held += 1;
            }
            return Action::Wait(CONGESTION_RETRY);
        }
        self.holding = false;

        // Pacing applies only when the controller has lowered the frame rate;
        // at full rate the source's own cadence is the pacing and we add nothing.
        let pacing = i.target_fps.max(1) < self.source_fps;
        if pacing && !keyframe_due {
            if i.now_us < self.next_allowed_us {
                return Action::Wait(Duration::from_micros(self.next_allowed_us - i.now_us).min(IDLE_WAIT));
            }
            // The slot is open. If the waiting capture has been sitting for a
            // while, a fresher one is about to arrive on the source's cadence:
            // give it a moment rather than encode a picture that is already old.
            // (If the screen has gone idle nothing arrives, and the stale one is
            // flushed when this short wait expires.)
            if let Some(captured) = i.pending_captured_us {
                let source_interval = 1_000_000 / self.source_fps as u64;
                let age = i.now_us.saturating_sub(captured);
                let fresh_by = captured + source_interval + FRESH_CAPTURE_SLACK_US;
                if age >= source_interval / 4 && i.now_us < fresh_by {
                    return Action::Wait(Duration::from_micros(fresh_by - i.now_us));
                }
            }
        }

        let picture = if i.pending_captured_us.is_some() { Picture::Pending } else { Picture::Last };
        Action::Encode { picture, keyframe: keyframe_due }
    }

    /// Records that a picture was just submitted to the encoder.
    pub fn submitted(&mut self, now_us: u64, tag: u64, keyframe: bool, target_fps: u32) {
        self.last_submit_us = now_us;
        self.last_submitted_tag = tag;
        if keyframe {
            self.last_forced_us = Some(now_us);
        }
        let target_fps = target_fps.max(1);
        if target_fps >= self.source_fps {
            self.next_allowed_us = 0;
        } else {
            // Accumulate deadlines so the long-run rate is exactly the target,
            // but do not bank time across an idle stretch.
            let interval = 1_000_000 / target_fps as u64;
            let on_schedule = self.next_allowed_us + interval;
            self.next_allowed_us = if self.next_allowed_us == 0 || on_schedule + interval < now_us { now_us + interval } else { on_schedule };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUDGET: usize = 20_000;

    fn inputs(now_us: u64) -> Inputs {
        Inputs { now_us, backlog_budget: BUDGET, target_fps: 60, ..Default::default() }
    }

    fn encode(picture: Picture, keyframe: bool) -> Action {
        Action::Encode { picture, keyframe }
    }

    /// Simulates the encoder thread: submits whatever is decided, with every
    /// submission delivered unless `deliver` says otherwise.
    struct Sim {
        pacer: Pacer,
        tag: u64,
        delivered: u64,
        has_last: bool,
    }

    impl Sim {
        fn new(source_fps: u32) -> Self {
            Self { pacer: Pacer::new(source_fps), tag: 0, delivered: 0, has_last: false }
        }

        fn step(&mut self, mut i: Inputs, deliver: bool) -> Action {
            i.has_last = self.has_last;
            i.delivered_tag = self.delivered;
            let action = self.pacer.decide(&i);
            if let Action::Encode { keyframe, .. } = action {
                self.tag += 1;
                self.pacer.submitted(i.now_us, self.tag, keyframe, i.target_fps);
                self.has_last = true;
                if deliver {
                    self.delivered = self.tag;
                }
            }
            action
        }
    }

    #[test]
    fn at_full_rate_a_capture_is_encoded_immediately() {
        let mut sim = Sim::new(60);
        let mut t = 1_000_000;
        for _ in 0..10 {
            let i = Inputs { pending_captured_us: Some(t), ..inputs(t) };
            assert_eq!(sim.step(i, true), encode(Picture::Pending, false));
            // With nothing waiting it idles for a long time (no polling).
            assert_eq!(sim.step(inputs(t + 100), true), Action::Wait(IDLE_WAIT));
            t += 16_667;
        }
    }

    #[test]
    fn the_first_frame_is_a_keyframe_and_requests_are_rate_limited() {
        let mut sim = Sim::new(60);
        let t = 1_000_000;
        let i = Inputs { pending_captured_us: Some(t), want_keyframe: true, ..inputs(t) };
        assert_eq!(sim.step(i, true), encode(Picture::Pending, true));
        // The request is still set 16 ms later (not yet cleared, or asked again):
        // the next capture goes out as an ordinary frame.
        let i = Inputs { pending_captured_us: Some(t + 16_667), want_keyframe: true, ..inputs(t + 16_667) };
        assert_eq!(sim.step(i, true), encode(Picture::Pending, false));
        // Once the minimum interval has passed, a keyframe is forced again.
        let i = Inputs { pending_captured_us: Some(t + 100_000), want_keyframe: true, ..inputs(t + 100_000) };
        assert_eq!(sim.step(i, true), encode(Picture::Pending, true));
    }

    #[test]
    fn a_keyframe_is_produced_from_a_static_screen() {
        let mut sim = Sim::new(60);
        let t = 1_000_000;
        assert_eq!(sim.step(Inputs { pending_captured_us: Some(t), want_keyframe: true, ..inputs(t) }, true), encode(Picture::Pending, true));
        // The screen is static. Half a second later the client asks for a keyframe.
        let later = t + 500_000;
        assert_eq!(sim.step(inputs(later), true), Action::Wait(IDLE_WAIT), "idle until asked");
        let i = Inputs { want_keyframe: true, ..inputs(later) };
        assert_eq!(sim.step(i, true), encode(Picture::Last, true), "the previous picture is encoded again as a keyframe");
        // Still wanted 30 ms later (say the first one was lost): wait out the
        // interval rather than spin, then force another.
        let i = Inputs { want_keyframe: true, ..inputs(later + 30_000) };
        assert_eq!(sim.step(i, true), Action::Wait(IDLE_WAIT), "70 ms to go, capped at the idle wait");
        let i = Inputs { want_keyframe: true, ..inputs(later + 60_000) };
        assert_eq!(sim.step(i, true), Action::Wait(Duration::from_micros(40_000)));
        let i = Inputs { want_keyframe: true, ..inputs(later + 100_000) };
        assert_eq!(sim.step(i, true), encode(Picture::Last, true));
    }

    #[test]
    fn a_keyframe_request_before_any_picture_exists_waits_for_a_capture() {
        let mut sim = Sim::new(60);
        let i = Inputs { want_keyframe: true, ..inputs(1_000_000) };
        assert_eq!(sim.step(i, true), Action::Wait(IDLE_WAIT), "nothing to encode yet, and no polling");
    }

    /// The reviewer's scenario: the last change on screen is dropped by the
    /// encoder's rate control, and then the screen goes static.
    #[test]
    fn a_dropped_final_frame_is_submitted_again() {
        let mut sim = Sim::new(60);
        let mut t = 1_000_000;
        for _ in 0..5 {
            assert!(matches!(sim.step(Inputs { pending_captured_us: Some(t), ..inputs(t) }, true), Action::Encode { .. }));
            t += 16_667;
        }
        // The final frame is submitted but never comes out.
        assert_eq!(sim.step(Inputs { pending_captured_us: Some(t), ..inputs(t) }, false), encode(Picture::Pending, false));
        // No new capture arrives. Before the retry interval it just waits...
        assert_eq!(sim.step(inputs(t + 10_000), false), Action::Wait(Duration::from_micros(50_000)));
        // ...then the same picture is submitted again, without anyone asking.
        assert_eq!(sim.step(inputs(t + REFRESH_RETRY_US), false), encode(Picture::Last, false));
        // And again if that one is dropped too...
        assert_eq!(sim.step(inputs(t + 2 * REFRESH_RETRY_US), true), encode(Picture::Last, false));
        // ...until one is delivered, after which it is quiet.
        assert_eq!(sim.step(inputs(t + 3 * REFRESH_RETRY_US), true), Action::Wait(IDLE_WAIT));
        assert_eq!(sim.step(inputs(t + 10 * REFRESH_RETRY_US), true), Action::Wait(IDLE_WAIT));
    }

    #[test]
    fn delivered_frames_are_never_resubmitted() {
        let mut sim = Sim::new(60);
        let t = 1_000_000;
        sim.step(Inputs { pending_captured_us: Some(t), ..inputs(t) }, true);
        for dt in [1_000, REFRESH_RETRY_US, 10 * REFRESH_RETRY_US, 5_000_000] {
            assert_eq!(sim.step(inputs(t + dt), true), Action::Wait(IDLE_WAIT));
        }
    }

    #[test]
    fn congestion_holds_frames_and_resumes_with_the_newest() {
        let mut sim = Sim::new(60);
        let t = 1_000_000;
        sim.step(Inputs { pending_captured_us: Some(t), ..inputs(t) }, true);
        // The send queue is over budget: the new capture is not encoded.
        let congested = |now: u64, captured: u64| Inputs { pending_captured_us: Some(captured), backlog_bytes: BUDGET + 1, ..inputs(now) };
        for k in 0..20u64 {
            assert_eq!(sim.step(congested(t + 16_667 + k * 1_000, t + 16_667), true), Action::Wait(CONGESTION_RETRY));
        }
        assert_eq!(sim.pacer.held_for_congestion(), 1, "one hold, however long it lasts");
        // Exactly at the budget is acceptable; the frame goes out the moment the queue allows.
        let i = Inputs { pending_captured_us: Some(t + 33_333), backlog_bytes: BUDGET, ..inputs(t + 40_000) };
        assert_eq!(sim.step(i, true), encode(Picture::Pending, false));
        // A keyframe is not exempt: it is the biggest burst of all.
        let i = Inputs { want_keyframe: true, backlog_bytes: BUDGET * 3, ..inputs(t + 400_000) };
        assert_eq!(sim.step(i, true), Action::Wait(CONGESTION_RETRY));
        assert_eq!(sim.pacer.held_for_congestion(), 2);
    }

    /// 60 fps source, controller says 30: half the frames are encoded, and the
    /// ones chosen are those that have just arrived.
    #[test]
    fn reduced_rate_prefers_fresh_captures() {
        let mut sim = Sim::new(60);
        let start = 1_000_000u64;
        let mut encoded_ages = Vec::new();
        let mut pending: Option<u64> = None;
        let mut next_capture = start;
        let mut now = start;
        let end = start + 1_000_000;
        while now < end {
            // Deliver captures on the source's cadence.
            while next_capture <= now {
                pending = Some(next_capture);
                next_capture += 16_667;
            }
            let i = Inputs { pending_captured_us: pending, target_fps: 30, ..inputs(now) };
            match sim.step(i, true) {
                Action::Encode { picture, keyframe } => {
                    assert_eq!((picture, keyframe), (Picture::Pending, false));
                    encoded_ages.push(now - pending.take().unwrap());
                }
                // Advance to whichever comes first: the wait expiring or a new capture.
                Action::Wait(d) => now = (now + d.as_micros() as u64).min(next_capture.max(now + 1)),
            }
        }
        let n = encoded_ages.len();
        assert!((29..=31).contains(&n), "30 fps over one second, got {n}");
        let max_age = *encoded_ages.iter().max().unwrap();
        assert!(max_age < 16_667 / 4, "encoded pictures are fresh (oldest was {max_age} us old)");
    }

    #[test]
    fn reduced_rate_flushes_the_last_capture_when_the_screen_goes_idle() {
        let mut sim = Sim::new(60);
        let t = 1_000_000u64;
        assert!(matches!(sim.step(Inputs { pending_captured_us: Some(t), target_fps: 30, ..inputs(t) }, true), Action::Encode { .. }));
        // One more capture arrives before the pacing slot opens, then nothing.
        let captured = t + 16_667;
        let i = |now: u64| Inputs { pending_captured_us: Some(captured), target_fps: 30, ..inputs(now) };
        assert_eq!(sim.step(i(captured), true), Action::Wait(Duration::from_micros(16_666)), "slot opens at t + 33.3 ms");
        // The slot opens; the capture is now 16.7 ms old, so a fresh one is
        // awaited briefly...
        assert_eq!(sim.step(i(t + 33_333), true), Action::Wait(Duration::from_micros(2_000)));
        // ...none comes, and the waiting picture is encoded rather than lost.
        assert_eq!(sim.step(i(t + 33_333 + 2_000), true), encode(Picture::Pending, false));
    }

    #[test]
    fn pacing_does_not_bank_time_across_idle_periods() {
        let mut sim = Sim::new(60);
        let t = 1_000_000u64;
        let paced = |now: u64| Inputs { pending_captured_us: Some(now), target_fps: 30, ..inputs(now) };
        assert!(matches!(sim.step(paced(t), true), Action::Encode { .. }));
        // Ten seconds of static screen, then activity resumes.
        let resume = t + 10_000_000;
        assert!(matches!(sim.step(paced(resume), true), Action::Encode { .. }));
        // The very next capture must still be paced: no burst to "catch up".
        assert!(matches!(sim.step(paced(resume + 16_667), true), Action::Wait(_)));
    }

    #[test]
    fn full_rate_is_restored_without_delay() {
        let mut sim = Sim::new(60);
        let t = 1_000_000u64;
        assert!(matches!(sim.step(Inputs { pending_captured_us: Some(t), target_fps: 15, ..inputs(t) }, true), Action::Encode { .. }));
        // The controller returns to 60 fps: the next capture is not held to the old 15 fps slot.
        let i = Inputs { pending_captured_us: Some(t + 16_667), target_fps: 60, ..inputs(t + 16_667) };
        assert_eq!(sim.step(i, true), encode(Picture::Pending, false));
    }

    #[test]
    fn waits_are_never_a_busy_loop() {
        let mut sim = Sim::new(60);
        let t = 1_000_000u64;
        sim.step(Inputs { pending_captured_us: Some(t), ..inputs(t) }, false);
        // Sweep a range of awkward moments; no wait may be shorter than 200 us.
        for dt in (0..200_000).step_by(137) {
            for want_keyframe in [false, true] {
                let i = Inputs { want_keyframe, has_last: true, ..inputs(t + dt) };
                if let Action::Wait(d) = sim.pacer.decide(&i) {
                    assert!(d >= Duration::from_micros(200), "{d:?} at +{dt} us");
                }
            }
        }
    }
}
