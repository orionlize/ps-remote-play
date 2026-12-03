// SPDX-License-Identifier: AGPL-3.0-only
//! The adaptive jitter buffer (FR-NET-01): holds each decoded picture until
//! its turn, so pictures that came in bunches still go out one frame period
//! apart.
//!
//! The console numbers its frames and sends them a frame period apart, so
//! frame `seq` would arrive at `base + seq × period` over a path that never
//! queues. `base` is the earliest such arrival over the last two seconds (the
//! window also follows the drift between its clock and ours). How late
//! frames come past that is the jitter; the buffer holds pictures back by its
//! 97th percentile, up to a cap. That rises at once when frames start coming
//! late and shrinks slowly once they stop, 5 ms per second, so the picture
//! rarely jumps. On a quiet LAN it stays at a millisecond or two. The period
//! is the asked-for frame rate's, or a multiple of it when the console sends
//! fewer frames than asked for.
//!
//! Tuned on arrivals recorded over Tailscale DERP (docs/m0.md): without it
//! 28–42 % of pictures were more than 4 ms off their beat, with it about 1 %,
//! for about 20 ms of extra delay on average.
//!
//! A picture past its time goes out as soon as asked; when several are,
//! only the newest does and the older ones are dropped, so the picture
//! catches up rather than falling behind.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How much history the jitter is measured over.
const WINDOW: Duration = Duration::from_secs(2);
const QUANTILE: f64 = 0.97;
/// Added to the measured jitter, for the presenter's own wake-up delay.
const MARGIN: f64 = 0.001;
/// How fast the hold-back shrinks once the jitter goes down.
const SHRINK_PER_SEC: f64 = 0.005;
/// A frame this much earlier than the window's earliest: the path got
/// faster (or the console's counter jumped); start measuring afresh.
const EARLIER_RESET: f64 = 0.02;
/// A frame number this far behind the last one shown: the console started
/// counting again, not a late straggler.
const RESTART_BACK: u64 = 300;

pub struct JitterBuffer<T> {
    /// One frame at the asked-for rate.
    nominal: f64,
    /// One frame at the rate the console sends.
    period: f64,
    cap: f64,
    window_frames: u64,
    epoch: Instant,
    /// (seq, arrival in seconds since `epoch`).
    hist: VecDeque<(u64, f64)>,
    base: f64,
    /// The current hold-back, in seconds.
    depth: f64,
    last_push: Option<Instant>,
    /// Waiting pictures by frame number, with when each is due.
    queue: VecDeque<(u64, Instant, T)>,
    shown: Option<u64>,
}

/// What [`JitterBuffer::pop`] hands out.
pub struct Popped<T> {
    pub frame: Option<T>,
    /// Pictures that were due before `frame` and won't be shown.
    pub dropped: Vec<T>,
}

impl<T> JitterBuffer<T> {
    pub fn new(fps: u32, cap: Duration, now: Instant) -> Self {
        let fps = fps.max(1);
        JitterBuffer {
            nominal: 1.0 / fps as f64,
            period: 1.0 / fps as f64,
            cap: cap.as_secs_f64(),
            window_frames: (WINDOW.as_secs_f64() * fps as f64).ceil() as u64,
            epoch: now,
            hist: VecDeque::new(),
            base: 0.0,
            depth: 0.0,
            last_push: None,
            queue: VecDeque::new(),
            shown: None,
        }
    }

    /// How long pictures are being held back now.
    pub fn depth(&self) -> Duration {
        Duration::from_secs_f64(self.depth)
    }

    /// Takes in picture `seq` that is ready at `now`. Hands it back if it
    /// comes after a newer one went out already.
    pub fn push(&mut self, now: Instant, seq: u64, item: T) -> Option<T> {
        if let Some(shown) = self.shown
            && seq <= shown
        {
            if shown - seq <= RESTART_BACK {
                return Some(item);
            }
            self.restart();
        }
        let t = now.saturating_duration_since(self.epoch).as_secs_f64();
        // Out of order by a frame or two is jitter like any other; far
        // behind is a counter that started over.
        let newest = self.hist.iter().map(|&(s, _)| s).max();
        let fresh = match newest {
            None => true,
            Some(newest) => {
                seq + RESTART_BACK < newest
                    || t - seq as f64 * self.period < self.base - EARLIER_RESET
            }
        };
        if fresh {
            self.hist.clear();
        }
        self.hist.push_back((seq, t));
        let newest = newest.unwrap_or(seq).max(seq);
        self.hist.retain(|&(s, _)| s + self.window_frames >= newest);
        self.period = self.measured_period();
        let offsets: Vec<f64> = self
            .hist
            .iter()
            .map(|&(s, t)| t - s as f64 * self.period)
            .collect();
        self.base = offsets.iter().copied().fold(f64::INFINITY, f64::min);

        let mut late: Vec<f64> = offsets.iter().map(|o| o - self.base).collect();
        late.sort_by(f64::total_cmp);
        let at = ((late.len() - 1) as f64 * QUANTILE).round() as usize;
        let target = (late[at] + MARGIN).clamp(0.0, self.cap);
        let dt = self
            .last_push
            .map_or(0.0, |p| now.saturating_duration_since(p).as_secs_f64());
        self.last_push = Some(now);
        self.depth = if target >= self.depth {
            target
        } else {
            (self.depth - SHRINK_PER_SEC * dt).max(target)
        };

        let due_secs = (self.base + seq as f64 * self.period + self.depth).max(0.0);
        let due = self.epoch + Duration::from_secs_f64(due_secs);
        let at = self.queue.partition_point(|(s, _, _)| *s < seq);
        if self.queue.get(at).is_some_and(|(s, _, _)| *s == seq) {
            return Some(item);
        }
        self.queue.insert(at, (seq, due, item));
        None
    }

    /// The picture to show at `now`, if one is due.
    pub fn pop(&mut self, now: Instant) -> Popped<T> {
        let mut out = Popped {
            frame: None,
            dropped: Vec::new(),
        };
        while let Some((_, due, _)) = self.queue.front()
            && *due <= now
        {
            let (seq, _, item) = self.queue.pop_front().unwrap();
            if let Some(older) = out.frame.replace(item) {
                out.dropped.push(older);
            }
            self.shown = Some(seq);
        }
        out
    }

    /// When the next picture is due, if one waits.
    pub fn next_due(&self) -> Option<Instant> {
        self.queue.front().map(|(_, due, _)| *due)
    }

    /// The frame number of the next picture, if one waits.
    pub fn next_waiting(&self) -> Option<u64> {
        self.queue.front().map(|(seq, _, _)| *seq)
    }

    /// The next picture, if one waits, before it is due.
    pub fn front(&self) -> Option<(u64, &T)> {
        self.queue.front().map(|(seq, _, t)| (*seq, t))
    }

    /// When picture `seq` is due, or would be if it came now; fractions are
    /// the times between two. None before the first picture.
    pub fn due_at(&self, seq: f64) -> Option<Instant> {
        if self.hist.is_empty() {
            return None;
        }
        let secs = (self.base + seq * self.period + self.depth).max(0.0);
        Some(self.epoch + Duration::from_secs_f64(secs))
    }

    /// The time between two pictures the console sends.
    pub fn period(&self) -> Duration {
        Duration::from_secs_f64(self.period)
    }

    /// The asked-for period, or a multiple of it when over the window the
    /// frames come that many times further apart (the jitter at both ends,
    /// spread over the window, is far less than a period).
    fn measured_period(&self) -> f64 {
        let first = self.hist.iter().min_by_key(|&&(s, _)| s);
        let last = self.hist.iter().max_by_key(|&&(s, _)| s);
        let (Some(&(s0, t0)), Some(&(s1, t1))) = (first, last) else {
            return self.nominal;
        };
        if s1 - s0 < 30 {
            return self.period;
        }
        let each = (t1 - t0) / (s1 - s0) as f64;
        self.nominal * (each / self.nominal).round().clamp(1.0, 4.0)
    }

    fn restart(&mut self) {
        self.hist.clear();
        self.shown = None;
        self.last_push = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: Duration = Duration::from_nanos(16_666_667);

    fn ms(n: f64) -> Duration {
        Duration::from_secs_f64(n / 1000.0)
    }

    struct Run {
        /// Shown pictures whose spacing from the previous one is off by more
        /// than 4 ms from what their frame numbers say (after the first
        /// second, while the buffer learns).
        stutters: usize,
        dropped: usize,
        depth: Duration,
        /// The longest a picture waited after it arrived.
        max_wait: Duration,
    }

    /// Feeds frames arriving `delay(seq)` after their ideal time and shows
    /// each the moment it is due, as a presenter that never oversleeps would.
    fn run(frames: u64, cap: Duration, delay: impl Fn(u64) -> Duration) -> Run {
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60, cap, t0);
        let mut arrivals: Vec<(Instant, u64)> = (0..frames)
            .map(|s| (t0 + PERIOD * s as u32 + delay(s), s))
            .collect();
        arrivals.sort();
        let arrived: std::collections::HashMap<u64, Instant> =
            arrivals.iter().map(|&(t, s)| (s, t)).collect();
        let mut shown: Vec<(u64, Instant)> = Vec::new();
        let mut dropped = 0;
        let mut i = 0;
        loop {
            let now = match (arrivals.get(i).map(|a| a.0), jb.next_due()) {
                (None, None) => break,
                (Some(a), Some(d)) => a.min(d),
                (Some(a), None) => a,
                (None, Some(d)) => d,
            };
            while i < arrivals.len() && arrivals[i].0 <= now {
                // Back if a newer one went out first (overtaken on the way).
                if jb
                    .push(arrivals[i].0, arrivals[i].1, arrivals[i].1)
                    .is_some()
                {
                    dropped += 1;
                }
                i += 1;
            }
            let p = jb.pop(now);
            dropped += p.dropped.len();
            if let Some(seq) = p.frame {
                shown.push((seq, now));
            }
        }
        let stutters = shown
            .windows(2)
            .filter(|w| w[0].0 >= 60)
            .filter(|w| {
                let want = PERIOD.as_secs_f64() * (w[1].0 - w[0].0) as f64;
                let got = (w[1].1 - w[0].1).as_secs_f64();
                (got - want).abs() > 0.004
            })
            .count();
        let max_wait = shown
            .iter()
            .map(|(s, at)| *at - arrived[s])
            .max()
            .unwrap_or_default();
        Run {
            stutters,
            dropped,
            depth: jb.depth(),
            max_wait,
        }
    }

    /// A deterministic stand-in for random jitter: 0..1 per seq (splitmix64).
    fn noise(seq: u64) -> f64 {
        let mut x = seq.wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        (x >> 11) as f64 / (1u64 << 53) as f64
    }

    #[test]
    fn a_quiet_path_holds_back_almost_nothing() {
        let r = run(600, ms(50.0), |s| ms(0.3 * noise(s)));
        assert_eq!((r.stutters, r.dropped), (0, 0));
        assert!(r.depth < ms(2.0), "{:?}", r.depth);
        assert!(r.max_wait < ms(2.0), "{:?}", r.max_wait);
    }

    #[test]
    fn jitter_is_smoothed_up_to_the_cap() {
        // Up to 25 ms late, spread evenly.
        let r = run(1200, ms(50.0), |s| ms(25.0 * noise(s)));
        assert_eq!(r.dropped, 0);
        // The 3 % past the 97th percentile, each off beat with its neighbour.
        assert!(r.stutters <= 90, "{} stutters", r.stutters);
        assert!(r.depth > ms(20.0) && r.depth < ms(28.0), "{:?}", r.depth);
        // Without holding back, nearly every picture would be off its beat.
        let r = run(1200, ms(0.0), |s| ms(25.0 * noise(s)));
        assert!(r.stutters > 700, "{} stutters", r.stutters);
        // A cap below the jitter: frames past it go out late.
        let r = run(1200, ms(10.0), |s| ms(25.0 * noise(s)));
        assert!(r.stutters > 300, "{} stutters", r.stutters);
        assert!(r.depth <= ms(10.0), "{:?}", r.depth);
    }

    #[test]
    fn a_bunch_after_a_stall_is_dropped_down_to_its_newest() {
        // One 100 ms hiccup: the six frames in it all come at its end. The
        // first few can't be waited for after the fact: the newest of them
        // goes out. The rest already wait as the hold-back rises, and once
        // the hiccup is out of the window it shrinks back.
        let r = run(900, ms(50.0), |s| {
            if (300..306).contains(&s) {
                PERIOD * (306 - s) as u32
            } else {
                Duration::ZERO
            }
        });
        assert!((2..=5).contains(&r.dropped), "{} dropped", r.dropped);
        assert!(r.depth < ms(5.0), "{:?}", r.depth);
    }

    #[test]
    fn the_hold_back_shrinks_slowly_after_jitter_stops() {
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60, ms(100.0), t0);
        for s in 0..120u64 {
            let at = t0 + PERIOD * s as u32 + ms(30.0 * noise(s));
            jb.push(at, s, ());
            jb.pop(at + ms(100.0));
        }
        let high = jb.depth();
        assert!(high > ms(25.0), "{high:?}");
        // Then four clean seconds: the jitter leaves the window over the
        // first two, then the hold-back comes down by about 5 ms a second.
        for s in 120..360u64 {
            let at = t0 + PERIOD * s as u32;
            jb.push(at, s, ());
            jb.pop(at + ms(100.0));
        }
        let later = jb.depth();
        assert!(
            later < high - ms(5.0) && later > high - ms(16.0),
            "{high:?} -> {later:?}"
        );
    }

    #[test]
    fn a_console_sending_half_the_frames_asked_for_is_still_paced() {
        // Asked for 60, getting 30 with up to 10 ms of jitter.
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60, ms(50.0), t0);
        let mut shown = Vec::new();
        for s in 0..300u64 {
            let at = t0 + PERIOD * (2 * s) as u32 + ms(10.0 * noise(s));
            jb.push(at, s, s);
            // Look every millisecond until the next arrival.
            let next = t0 + PERIOD * (2 * s + 2) as u32;
            let mut now = at;
            while now < next {
                if let Some(seq) = jb.pop(now).frame {
                    shown.push((seq, now));
                }
                now += ms(1.0);
            }
        }
        assert!(jb.depth() < ms(14.0), "{:?}", jb.depth());
        let steady = shown
            .windows(2)
            .skip(60)
            .filter(|w| {
                ((w[1].1 - w[0].1).as_secs_f64() - 2.0 * PERIOD.as_secs_f64()).abs() < 0.002
            })
            .count();
        assert!(steady > 200, "{steady} of {} steady", shown.len());
    }

    #[test]
    fn stragglers_and_duplicates_are_handed_back() {
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60, ms(50.0), t0);
        assert!(jb.push(t0, 1000, "a").is_none());
        assert_eq!(jb.pop(t0 + ms(5.0)).frame, Some("a"));
        assert_eq!(jb.push(t0 + ms(6.0), 999, "late"), Some("late"));
        assert!(jb.push(t0 + PERIOD, 1001, "b").is_none());
        assert_eq!(jb.push(t0 + PERIOD, 1001, "dup"), Some("dup"));
        // A counter that starts over is not a straggler.
        assert!(jb.push(t0 + PERIOD * 2, 0, "restart").is_none());
    }

    #[test]
    fn a_faster_path_is_not_taken_for_jitter() {
        let t0 = Instant::now();
        let mut jb = JitterBuffer::new(60, ms(100.0), t0);
        for s in 0..60u64 {
            let at = t0 + PERIOD * s as u32 + ms(40.0);
            jb.push(at, s, ());
            jb.pop(at + ms(2.0));
        }
        // From here on 40 ms quicker: shown at once, not held back 40 ms.
        let at = t0 + PERIOD * 60;
        jb.push(at, 60, ());
        assert!(jb.pop(at + ms(3.0)).frame.is_some());
        assert!(jb.depth() < ms(3.0), "{:?}", jb.depth());
    }
}
