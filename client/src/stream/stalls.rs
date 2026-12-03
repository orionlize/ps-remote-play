// SPDX-License-Identifier: AGPL-3.0-only
//! Stalls for the session report (FR-OBS-04/05): the picture stood still
//! for more than twice the stream's frame interval (requirements 7.2; a
//! made picture counts as an update), and what went on meanwhile.
//!
//! The presenter tells [`Watch`] whenever a picture goes up; the receive
//! and decode threads mark what may hold the picture up. A stall is put
//! down to what was marked during it, once late marks (the link's overuse,
//! read every half second) had time to come in.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Why the picture stood still, as far as the client can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Frames lost on the way: the picture waits for a usable reference.
    Loss { frames: u32 },
    /// A picture took this long to decode.
    SlowDecode { ms: u32 },
    /// The decoder had no room and frames were dropped.
    Overrun,
    /// The link carried more than it could: queues grew.
    Bandwidth,
    /// The console session restarted at another profile.
    Rebuild,
    /// Nothing lost and nothing slow here: the frames came late.
    Late,
}

/// One stall: when the picture stopped, for how long, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub at: Instant,
    pub len: Duration,
    pub why: Why,
}

/// Something that may hold the picture up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Lost(u32),
    SlowDecode(Duration),
    Overrun,
    Overuse,
    Rebuild,
}

/// Leeway over twice the frame interval for when the presenter wakes.
const SLACK: Duration = Duration::from_millis(4);
/// Overuse is read every half second: look this far around a stall for it.
const LATE_MARKS: Duration = Duration::from_millis(1000);
/// Marks older than this are no use to anything still open.
const KEEP_MARKS: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct Watch {
    last: Option<Instant>,
    marks: VecDeque<(Instant, Mark)>,
    /// Stalls not yet put down to anything: start, end, the interval.
    open: Vec<(Instant, Instant, Duration)>,
}

impl Watch {
    /// A picture went up at `at`; the stream runs a frame every `period`.
    pub fn shown(&mut self, at: Instant, period: Duration) {
        if let Some(last) = self.last.replace(at)
            && at > last
            && at - last > period * 2 + SLACK
        {
            self.open.push((last, at, period));
        }
    }

    pub fn mark(&mut self, at: Instant, mark: Mark) {
        self.marks.push_back((at, mark));
        while self
            .marks
            .front()
            .is_some_and(|&(t, _)| at.saturating_duration_since(t) > KEEP_MARKS)
        {
            self.marks.pop_front();
        }
    }

    /// The stalls that ended long enough before `now` to be put down to
    /// something; with `all`, every one (the stream is over).
    pub fn take(&mut self, now: Instant, all: bool) -> Vec<Gap> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.open.len() {
            let (start, end, period) = self.open[i];
            if all || now.saturating_duration_since(end) >= LATE_MARKS {
                self.open.remove(i);
                out.push(Gap {
                    at: start,
                    len: end - start,
                    why: self.why(start, end, period),
                });
            } else {
                i += 1;
            }
        }
        out
    }

    fn why(&self, start: Instant, end: Instant, period: Duration) -> Why {
        // Loss and decoding hold up the next picture: from a frame before.
        let near = |t: Instant| t + period >= start && t <= end;
        let around = |t: Instant| t + LATE_MARKS >= start && t <= end + LATE_MARKS;
        let marks = || self.marks.iter().copied();
        if marks().any(|(t, m)| m == Mark::Rebuild && around(t)) {
            return Why::Rebuild;
        }
        if marks().any(|(t, m)| m == Mark::Overuse && around(t)) {
            return Why::Bandwidth;
        }
        let frames: u32 = marks()
            .filter(|&(t, _)| near(t))
            .map(|(_, m)| if let Mark::Lost(n) = m { n } else { 0 })
            .sum();
        if frames > 0 {
            return Why::Loss { frames };
        }
        if marks().any(|(t, m)| m == Mark::Overrun && near(t)) {
            return Why::Overrun;
        }
        let slowest = marks()
            .filter(|&(t, _)| near(t))
            .filter_map(|(_, m)| {
                if let Mark::SlowDecode(d) = m {
                    Some(d)
                } else {
                    None
                }
            })
            .max();
        match slowest {
            Some(d) => Why::SlowDecode {
                ms: d.as_millis() as u32,
            },
            None => Why::Late,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: Duration = Duration::from_micros(16_667);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Pictures every frame from `from` for `n` frames; the time after.
    fn steady(w: &mut Watch, from: Instant, n: u32) -> Instant {
        for i in 0..n {
            w.shown(from + P * i, P);
        }
        from + P * n
    }

    #[test]
    fn steady_pictures_and_a_frame_late_are_no_stall() {
        let t0 = Instant::now();
        let mut w = Watch::default();
        let t = steady(&mut w, t0, 60);
        // One frame missing: twice the interval, not more.
        w.shown(t + P, P);
        assert!(w.take(t + ms(5000), true).is_empty());
    }

    #[test]
    fn a_long_gap_waits_for_late_marks_then_says_why() {
        let t0 = Instant::now();
        let mut w = Watch::default();
        let t = steady(&mut w, t0, 10);
        w.mark(t, Mark::Lost(2));
        w.shown(t + ms(300), P);
        assert!(w.take(t + ms(400), false).is_empty());
        let gaps = w.take(t + ms(1400), false);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].at, t - P);
        assert_eq!(gaps[0].len, ms(300) + P);
        assert_eq!(gaps[0].why, Why::Loss { frames: 2 });
        assert!(w.take(t + ms(5000), true).is_empty());
    }

    #[test]
    fn the_strongest_reason_wins() {
        let t0 = Instant::now();
        let mut w = Watch::default();
        let t = steady(&mut w, t0, 10);
        w.mark(t, Mark::SlowDecode(ms(31)));
        w.mark(t + ms(10), Mark::Lost(1));
        // Overuse read after the picture came back still counts.
        w.mark(t + ms(600), Mark::Overuse);
        w.shown(t + ms(200), P);
        assert_eq!(w.take(t, true)[0].why, Why::Bandwidth);

        let mut w = Watch::default();
        let t = steady(&mut w, t0, 10);
        w.mark(t, Mark::SlowDecode(ms(31)));
        w.mark(t + ms(5), Mark::SlowDecode(ms(45)));
        w.shown(t + ms(100), P);
        assert_eq!(w.take(t, true)[0].why, Why::SlowDecode { ms: 45 });

        let mut w = Watch::default();
        let t = steady(&mut w, t0, 10);
        w.shown(t + ms(100), P);
        assert_eq!(w.take(t, true)[0].why, Why::Late);
    }

    #[test]
    fn a_loss_long_before_the_gap_is_not_its_reason() {
        let t0 = Instant::now();
        let mut w = Watch::default();
        w.mark(t0, Mark::Lost(1));
        let t = steady(&mut w, t0, 30);
        w.shown(t + ms(100), P);
        assert_eq!(w.take(t, true)[0].why, Why::Late);
    }
}
