// SPDX-License-Identifier: AGPL-3.0-only
//! Bandwidth estimation (FR-NET-06), on the receiving side: a delay-gradient
//! detector in the manner of WebRTC's trendline estimator, which notices a
//! queue building up on the way before packets start to drop, plus
//! the receive rate. The client runs it on the gateway's datagrams and
//! reports the state and an estimate back; the gateway combines that with
//! the loss rate it works out from the feedback (`LossTracker`).
//!
//! The console's encoder sets the rate, not us (in pass-through mode), so the
//! estimate tells the gateway when the path can't carry the stream: it then
//! paces and protects accordingly and suggests a lower profile (FR-NET-04).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::wire::seq_after;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DelayState {
    #[default]
    Normal,
    /// Delay is growing: a queue is building somewhere on the path.
    Overuse,
    /// Delay is shrinking: a queue is draining.
    Underuse,
}

impl DelayState {
    pub fn to_u8(self) -> u8 {
        match self {
            DelayState::Normal => 0,
            DelayState::Overuse => 1,
            DelayState::Underuse => 2,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => DelayState::Overuse,
            2 => DelayState::Underuse,
            _ => DelayState::Normal,
        }
    }
}

/// Datagrams sent within this long of a group's first are one burst.
const GROUP: u32 = 5_000;
const WINDOW: usize = 20;
const SMOOTHING: f64 = 0.9;
const GAIN: f64 = 4.0;
const OVERUSE_TIME_MS: f64 = 10.0;
/// What the receive rate is measured over.
const RATE_WINDOW: Duration = Duration::from_millis(500);

#[derive(Clone, Copy)]
struct Group {
    first_send: u32,
    last_send: u32,
    last_arrival: Instant,
}

pub struct DelayEstimator {
    group: Option<Group>,
    prev: Option<Group>,
    first_arrival: Option<Instant>,
    acc_ms: f64,
    smoothed_ms: f64,
    history: VecDeque<(f64, f64)>,
    deltas: u32,
    threshold: f64,
    last_threshold: Option<Instant>,
    overuse_ms: f64,
    overuse_count: u32,
    prev_trend: f64,
    state: DelayState,
    arrivals: VecDeque<(Instant, usize)>,
    rate_bytes: usize,
    /// The estimate, bit/s; None until there's enough to go on.
    estimate: Option<f64>,
    last_change: Option<Instant>,
    last_decrease: Option<Instant>,
    started: Option<Instant>,
}

impl Default for DelayEstimator {
    fn default() -> Self {
        DelayEstimator {
            group: None,
            prev: None,
            first_arrival: None,
            acc_ms: 0.0,
            smoothed_ms: 0.0,
            history: VecDeque::new(),
            deltas: 0,
            threshold: 12.5,
            last_threshold: None,
            overuse_ms: -1.0,
            overuse_count: 0,
            prev_trend: 0.0,
            state: DelayState::Normal,
            arrivals: VecDeque::new(),
            rate_bytes: 0,
            estimate: None,
            last_change: None,
            last_decrease: None,
            started: None,
        }
    }
}

impl DelayEstimator {
    /// One datagram: when the sender sent it (its clock, µs), when it
    /// arrived, and its size.
    pub fn packet(&mut self, send_us: u32, arrival: Instant, bytes: usize) {
        self.started.get_or_insert(arrival);
        self.arrivals.push_back((arrival, bytes));
        self.rate_bytes += bytes;

        match &mut self.group {
            None => {
                self.group = Some(Group {
                    first_send: send_us,
                    last_send: send_us,
                    last_arrival: arrival,
                })
            }
            Some(g) => {
                if send_us.wrapping_sub(g.first_send) <= GROUP || !seq_after(send_us, g.first_send)
                {
                    // Same burst (or reordered into it).
                    if seq_after(send_us, g.last_send) {
                        g.last_send = send_us;
                    }
                    if arrival > g.last_arrival {
                        g.last_arrival = arrival;
                    }
                } else {
                    let done = *g;
                    self.group = Some(Group {
                        first_send: send_us,
                        last_send: send_us,
                        last_arrival: arrival,
                    });
                    if let Some(prev) = self.prev {
                        self.delta(prev, done);
                    }
                    self.prev = Some(done);
                }
            }
        }
        self.update_rate(arrival);
    }

    fn delta(&mut self, prev: Group, cur: Group) {
        let send_ms = cur.last_send.wrapping_sub(prev.last_send) as f64 / 1000.0;
        let arrival_ms = cur
            .last_arrival
            .saturating_duration_since(prev.last_arrival)
            .as_secs_f64()
            * 1000.0;
        let d = arrival_ms - send_ms;
        self.deltas = (self.deltas + 1).min(1000);
        self.acc_ms += d;
        self.smoothed_ms = SMOOTHING * self.smoothed_ms + (1.0 - SMOOTHING) * self.acc_ms;
        let first = *self.first_arrival.get_or_insert(cur.last_arrival);
        let x = cur
            .last_arrival
            .saturating_duration_since(first)
            .as_secs_f64()
            * 1000.0;
        self.history.push_back((x, self.smoothed_ms));
        if self.history.len() > WINDOW {
            self.history.pop_front();
        }
        if self.history.len() == WINDOW
            && let Some(trend) = slope(&self.history)
        {
            self.detect(trend, send_ms, cur.last_arrival);
        }
    }

    fn detect(&mut self, trend: f64, ts_delta_ms: f64, now: Instant) {
        let modified = f64::from(self.deltas.min(60)) * trend * GAIN;
        if modified > self.threshold {
            if self.overuse_ms < 0.0 {
                self.overuse_ms = ts_delta_ms / 2.0;
            } else {
                self.overuse_ms += ts_delta_ms;
            }
            self.overuse_count += 1;
            if self.overuse_ms > OVERUSE_TIME_MS
                && self.overuse_count > 1
                && trend >= self.prev_trend
            {
                self.overuse_ms = 0.0;
                self.overuse_count = 0;
                self.state = DelayState::Overuse;
            }
        } else if modified < -self.threshold {
            self.overuse_ms = -1.0;
            self.overuse_count = 0;
            self.state = DelayState::Underuse;
        } else {
            self.overuse_ms = -1.0;
            self.overuse_count = 0;
            self.state = DelayState::Normal;
        }
        self.prev_trend = trend;
        // The threshold follows the signal, so a jittery path doesn't read
        // as congestion all the time, yet a real queue still stands out.
        let abs = modified.abs();
        if abs <= self.threshold + 15.0 {
            let k = if abs < self.threshold { 0.039 } else { 0.0087 };
            let dt = self.last_threshold.map_or(0.0, |at| {
                (now.saturating_duration_since(at).as_secs_f64() * 1000.0).min(100.0)
            });
            self.threshold = (self.threshold + k * (abs - self.threshold) * dt).clamp(6.0, 600.0);
        }
        self.last_threshold = Some(now);
    }

    /// What arrived over the last half second, bit/s.
    pub fn receive_rate(&self) -> f64 {
        self.rate_bytes as f64 * 8.0 / RATE_WINDOW.as_secs_f64()
    }

    /// Forgets arrivals older than the rate window, as of `now`.
    fn prune(&mut self, now: Instant) {
        while let Some(&(at, b)) = self.arrivals.front() {
            if now.saturating_duration_since(at) <= RATE_WINDOW {
                break;
            }
            self.rate_bytes -= b;
            self.arrivals.pop_front();
        }
    }

    fn update_rate(&mut self, now: Instant) {
        self.prune(now);
        let incoming = self.receive_rate();
        let Some(started) = self.started else { return };
        if now.saturating_duration_since(started) < RATE_WINDOW {
            return;
        }
        let est = *self.estimate.get_or_insert(incoming);
        let dt = self
            .last_change
            .map_or(0.0, |at| now.saturating_duration_since(at).as_secs_f64())
            .min(1.0);
        self.last_change = Some(now);
        let next = match self.state {
            DelayState::Overuse => {
                if self.last_decrease.is_none_or(|at| {
                    now.saturating_duration_since(at) >= Duration::from_millis(200)
                }) {
                    self.last_decrease = Some(now);
                    (0.85 * incoming).min(est)
                } else {
                    est
                }
            }
            DelayState::Underuse => est,
            // What's arriving without a queue growing, the way carries:
            // never below that (an estimate cut during a lull, when little
            // arrived, comes straight back).
            DelayState::Normal => (est * 1.08f64.powf(dt)).max(incoming),
        };
        // An app-limited stream (the console sends what it sends) says
        // nothing about rates far above it.
        self.estimate = Some(next.min(1.5 * incoming + 100_000.0).max(100_000.0));
    }

    pub fn state(&self) -> DelayState {
        self.state
    }

    pub fn estimate_bps(&self) -> Option<f64> {
        self.estimate
    }
}

/// Least-squares slope of y over x.
fn slope(points: &VecDeque<(f64, f64)>) -> Option<f64> {
    let n = points.len() as f64;
    let (sx, sy) = points
        .iter()
        .fold((0.0, 0.0), |(sx, sy), &(x, y)| (sx + x, sy + y));
    let (mx, my) = (sx / n, sy / n);
    let (mut num, mut den) = (0.0, 0.0);
    for &(x, y) in points {
        num += (x - mx) * (y - my);
        den += (x - mx) * (x - mx);
    }
    (den > 0.0).then(|| num / den)
}

/// The gateway's view of loss from the client's feedback: cumulative
/// counters, so a lost feedback costs nothing.
#[derive(Default)]
pub struct LossTracker {
    last: Option<(u32, u32)>,
    /// Smoothed loss fraction.
    pub loss: f64,
    /// Loss over the last feedback interval.
    pub recent: f64,
}

impl LossTracker {
    /// The client's highest sequence number and datagrams received; `sent`
    /// is how many the gateway had sent up to `highest`.
    pub fn feedback(&mut self, highest: u32, received: u32) {
        if let Some((h0, r0)) = self.last {
            if !seq_after(highest, h0) {
                return;
            }
            let expected = highest.wrapping_sub(h0) as f64;
            let got = received.wrapping_sub(r0) as f64;
            // Late and duplicate datagrams can make got > expected.
            self.recent = (1.0 - got / expected).clamp(0.0, 1.0);
            // Up fast, down slowly: protect promptly, relax with care.
            let a = if self.recent > self.loss { 0.3 } else { 0.05 };
            self.loss += a * (self.recent - self.loss);
        }
        self.last = Some((highest, received));
    }
}

/// Measures a probe train (FR-AV-05): how fast filler datagrams sent
/// back to back at a known rate arrived.
#[derive(Default)]
pub struct ProbeMeter {
    id: Option<u16>,
    count: u16,
    received: u32,
    bytes: usize,
    first: Option<Instant>,
    last: Option<Instant>,
    first_bytes: usize,
}

impl ProbeMeter {
    pub fn packet(&mut self, id: u16, count: u16, bytes: usize, now: Instant) {
        if self.id != Some(id) {
            *self = ProbeMeter {
                id: Some(id),
                count,
                ..ProbeMeter::default()
            };
        }
        self.received += 1;
        self.bytes += bytes;
        if self.first.is_none() {
            self.first = Some(now);
            self.first_bytes = bytes;
        }
        self.last = Some(now);
    }

    pub fn id(&self) -> Option<u16> {
        self.id
    }

    /// (kbit/s, loss) once enough arrived to say.
    pub fn result(&self) -> Option<(u32, f32)> {
        let (first, last) = (self.first?, self.last?);
        let span = last.saturating_duration_since(first).as_secs_f64();
        if self.received < 2 || span <= 0.0 {
            return None;
        }
        // The first datagram's bytes arrived before the span started.
        let kbps = (self.bytes - self.first_bytes) as f64 * 8.0 / span / 1000.0;
        let loss = 1.0 - self.received as f32 / f32::from(self.count.max(1));
        Some((kbps as u32, loss.max(0.0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 60 fps stream paced at twice its rate into a FIFO bottleneck,
    /// then 20 ms of propagation.
    struct Sim {
        epoch: Instant,
        now: Instant,
        queue_free: Instant,
    }

    impl Sim {
        fn new() -> Sim {
            let t = Instant::now();
            Sim {
                epoch: t,
                now: t,
                queue_free: t,
            }
        }

        fn run(&mut self, est: &mut DelayEstimator, kbps: f64, capacity_kbps: f64, secs: f64) {
            let frame_bytes = (kbps * 1000.0 / 8.0 / 60.0) as usize;
            for _ in 0..(secs * 60.0) as usize {
                let mut left = frame_bytes;
                let mut send = self.now;
                while left > 0 {
                    let b = left.min(1200);
                    left -= b;
                    let tx = Duration::from_secs_f64(b as f64 * 8.0 / (capacity_kbps * 1000.0));
                    self.queue_free = self.queue_free.max(send) + tx;
                    let arrival = self.queue_free + Duration::from_millis(20);
                    let send_us = send.saturating_duration_since(self.epoch).as_micros() as u32;
                    est.packet(send_us, arrival, b);
                    send += Duration::from_secs_f64(b as f64 * 8.0 / (2.0 * kbps * 1000.0));
                }
                self.now += Duration::from_micros(16_667);
            }
        }
    }

    #[test]
    fn a_path_with_room_reads_normal() {
        let mut e = DelayEstimator::default();
        Sim::new().run(&mut e, 10_000.0, 50_000.0, 3.0);
        assert_eq!(e.state(), DelayState::Normal);
        let est = e.estimate_bps().unwrap();
        assert!(est > 9.0e6, "{est}");
    }

    #[test]
    fn a_bottleneck_reads_overuse_and_cuts_the_estimate() {
        let mut e = DelayEstimator::default();
        let mut sim = Sim::new();
        sim.run(&mut e, 10_000.0, 50_000.0, 2.0);
        let before = e.estimate_bps().unwrap();
        // The path drops to 6 Mbit/s; the stream stays at 10.
        let mut saw_overuse = false;
        for _ in 0..10 {
            sim.run(&mut e, 10_000.0, 6_000.0, 0.1);
            saw_overuse |= e.state() == DelayState::Overuse;
        }
        assert!(saw_overuse);
        let after = e.estimate_bps().unwrap();
        assert!(after < 0.8 * before, "{before} -> {after}");
        assert!(after < 8.0e6, "{after}");
    }

    #[test]
    fn an_estimate_cut_in_a_lull_comes_back() {
        let mut e = DelayEstimator::default();
        let mut sim = Sim::new();
        sim.run(&mut e, 10_000.0, 50_000.0, 1.0);
        // Overuse while hardly anything arrives (a pause before the stream).
        e.state = DelayState::Overuse;
        e.last_decrease = None;
        let quiet = sim.now + Duration::from_secs(2);
        e.update_rate(quiet);
        assert!(e.estimate_bps().unwrap() < 1.0e6);
        // The stream resumes with room to spare: back within a second.
        sim.now = quiet;
        sim.queue_free = quiet;
        sim.run(&mut e, 10_000.0, 50_000.0, 1.0);
        let est = e.estimate_bps().unwrap();
        assert!(est > 9.0e6, "{est}");
    }

    #[test]
    fn loss_from_cumulative_counters() {
        let mut l = LossTracker::default();
        l.feedback(100, 100);
        l.feedback(200, 190);
        assert!((l.recent - 0.1).abs() < 1e-9);
        assert!(l.loss > 0.0);
        // A stale feedback changes nothing.
        l.feedback(150, 150);
        assert!((l.recent - 0.1).abs() < 1e-9);
        // Counters wrap.
        let mut l = LossTracker::default();
        l.feedback(u32::MAX - 9, 5);
        l.feedback(10, 25);
        assert!(l.recent.abs() < 1e-9);
    }

    #[test]
    fn a_probe_train_measures_the_bottleneck() {
        let t = Instant::now();
        let mut m = ProbeMeter::default();
        // 100 datagrams of 1200 bytes through 8 Mbit/s: 1.2 ms apart.
        for i in 0..100u32 {
            m.packet(3, 100, 1200, t + Duration::from_micros(1200 * u64::from(i)));
        }
        let (kbps, loss) = m.result().unwrap();
        assert!((7_900..=8_100).contains(&kbps), "{kbps}");
        assert_eq!(loss, 0.0);
        // A new train starts over.
        m.packet(4, 10, 1200, t);
        assert_eq!(m.result(), None);
    }
}
