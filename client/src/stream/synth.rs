// SPDX-License-Identifier: AGPL-3.0-only
//! Frame synthesis on the picture's way to the screen (docs/requirements.md
//! 6.6): which pictures to make and when. T1 (crates/interp) makes them, on
//! a Vulkan device of its own, from and into host memory, where the
//! software decoder's pictures are anyway.
//!
//! Positions count the console's pictures: picture n sits at n, the one
//! halfway to n + 1 at n + 0.5. The jitter buffer says when each is due.
//!
//! - Conceal (丢帧补偿, +0 ms): the console's pictures go out when due. When
//!   n + 1 isn't there a moment after its time, it is predicted from n − 1
//!   and n, up to two pictures past the newest one; then the picture stops
//!   until the next one comes (FR-FI-02). If n + 1 comes after all, it
//!   replaces its prediction.
//! - Double (倍帧): when n comes due, n − 0.5 is made from n − 1 and n and
//!   shown, and n goes out half a period later, plus what making took, so
//!   the two go out evenly. That holds the picture back half a period. When
//!   n is late, n − 0.5 and then n are predicted from the two before
//!   (FR-FI-03), as in Conceal.
//! - Lowlat (低延迟倍帧, +0 ms): the console's pictures go out when due, as
//!   in Conceal. When n + 0.5 is due and n + 1 already waits in the jitter
//!   buffer, n + 0.5 is made between n and n + 1, as Double does; otherwise
//!   it is predicted from n − 1 and n (t = 1.5). Nothing waits for a later
//!   picture; predicting is worse than making in between (docs/m0.md,
//!   "低延迟倍帧").
//!
//! At a scene change T1 hands back the nearer of the two pictures instead
//! of mixing them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use interp::{Gpu, Params, T1};

use super::native::Matrix;
use super::video::Frame;

/// What the stream does about missing pictures and in between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synthesis {
    /// The last picture stays up when one is missing.
    Off,
    /// Missing pictures are predicted.
    Conceal,
    /// A picture is made between every two, and missing ones are predicted.
    Double,
    /// A picture is predicted after every one, half a period on, and
    /// missing ones are predicted.
    Lowlat,
}

impl Synthesis {
    /// What a stream of `fps` gets on a `display_hz` screen: doubling needs
    /// room for twice the frames, or is taken down to concealing.
    pub fn on_screen(self, display_hz: u32, fps: u32) -> Synthesis {
        match self {
            Synthesis::Double | Synthesis::Lowlat if display_hz < 2 * fps => Synthesis::Conceal,
            s => s,
        }
    }
}

/// How far prediction goes past the newest picture, in pictures (FR-FI-02).
const MAX_AHEAD: f64 = 2.0;
/// Two pictures further apart than this make no pair to work from.
const MAX_GAP: u64 = 3;
/// How long past its time a picture may still come before it's predicted.
const GRACE: Duration = Duration::from_millis(2);
/// What making a picture is taken to cost until it has been measured.
const FIRST_GUESS: Duration = Duration::from_millis(5);
/// GPU time per made picture (moving average, ms) over which T1 drops to
/// its cheaper search for good: 30% of a frame on the client's 60 Hz screen
/// (FR-FI-06, `DISPLAY_HZ`).
const T1_BUDGET_MS: f64 = 5.0;
/// Pictures made before that average counts.
const T1_SETTLE: u32 = 30;

/// When the console's pictures are due: the jitter buffer.
pub trait Clock {
    /// When picture `pos` is due; fractions are the times between two.
    fn due(&self, pos: f64) -> Option<Instant>;
    /// Between two of the console's pictures.
    fn period(&self) -> Duration;
    /// The next picture waiting in the jitter buffer.
    fn waiting(&self) -> Option<u64>;
    /// Hands `f` picture `seq` if it is the next one waiting.
    fn peek(&self, seq: u64, f: &mut dyn FnMut(&Frame));
}

/// Makes pictures: T1, or a stand-in in tests.
pub trait Maker {
    /// Keeps picture `seq` to make pictures from, in place of the older of
    /// the two kept.
    fn keep(&mut self, seq: u64, frame: &Frame) -> Result<()>;
    /// Makes the picture at `t` from kept pictures `a` (at 0) and `b` (at
    /// 1): between them below 1, a prediction above.
    fn make(&mut self, a: u64, b: u64, t: f32, out: &mut Frame) -> Result<()>;
}

/// What to show now.
pub enum Out {
    Nothing,
    /// The console's picture.
    Real(Frame),
    /// A made one, in [`Synth::made`].
    Made,
}

/// Pictures made, since the start.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub between: u64,
    pub predicted: u64,
}

pub struct Synth<M> {
    mode: Synthesis,
    maker: Option<M>,
    /// The pictures kept to make from, older first; at most two.
    kept: Vec<u64>,
    /// Their size.
    kept_size: (u32, u32),
    /// Where the last picture shown sits.
    shown: Option<f64>,
    /// Double: the console's picture that goes out after the one made
    /// before it, and when.
    held: Option<(Frame, Instant)>,
    made: Frame,
    /// Pictures to hand back to the plane.
    spare: Vec<Frame>,
    /// How long making a picture takes, on average.
    work: Duration,
    pub counts: Counts,
}

impl<M: Maker> Synth<M> {
    /// Without a maker, nothing is made, whatever the mode.
    pub fn new(mode: Synthesis, maker: Option<M>) -> Self {
        Synth {
            mode: if maker.is_some() { mode } else { Synthesis::Off },
            maker,
            kept: Vec::new(),
            kept_size: (0, 0),
            shown: None,
            held: None,
            made: Frame::empty(),
            spare: Vec::new(),
            work: FIRST_GUESS,
            counts: Counts::default(),
        }
    }

    /// The picture [`Out::Made`] stands for.
    pub fn made(&self) -> &Frame {
        &self.made
    }

    /// Pictures done with, for their buffers.
    pub fn spare(&mut self) -> std::vec::Drain<'_, Frame> {
        self.spare.drain(..)
    }

    /// When to call [`Synth::tick`] if no picture comes due before.
    pub fn deadline(&self, clock: &impl Clock) -> Option<Instant> {
        if let Some((_, at)) = &self.held {
            return Some(*at);
        }
        let next = self.next_predicted(clock)?;
        Some(clock.due(next)? + self.half(clock) + GRACE)
    }

    /// Picture `f` of the console came due.
    pub fn arrived(&mut self, f: Frame, now: Instant, clock: &impl Clock) -> Out {
        let n = f.seq;
        let pos = n as f64;
        // The jitter buffer hands pictures out in order, unless the
        // console's counter started over. (Lowlat may have kept this one
        // already, from the jitter buffer, to make the one before it.)
        let early = self.shown.is_some_and(|s| s < pos);
        if self.kept.last().is_some_and(|&k| k > n || (k == n && !early))
            || self.shown.is_some_and(|s| s > pos + MAX_AHEAD)
        {
            self.reset();
        }
        if let Some((old, _)) = self.held.take() {
            // Its turn never came: the loop was held up.
            self.spare.push(old);
        }
        let shown = self.shown.unwrap_or(f64::NEG_INFINITY);
        match self.mode {
            Synthesis::Off => {
                self.shown = Some(pos);
                Out::Real(f)
            }
            Synthesis::Conceal | Synthesis::Lowlat => {
                if shown > pos {
                    // Predicted past it already: keep it to predict from,
                    // but don't step back.
                    self.keep(&f);
                    self.spare.push(f);
                    return Out::Nothing;
                }
                // Kept once it's on screen (Synth::after_real), so keeping
                // doesn't hold it up.
                self.shown = Some(pos);
                Out::Real(f)
            }
            Synthesis::Double => {
                if !self.keep(&f) || shown == pos {
                    // Synthesis just stopped, or it replaces its prediction.
                    self.shown = Some(pos);
                    return Out::Real(f);
                }
                if shown > pos {
                    self.spare.push(f);
                    return Out::Nothing;
                }
                let at = clock
                    .due(pos)
                    .map_or(now, |d| d + self.half(clock) + self.work);
                if at <= now {
                    // Too late for one before it.
                    self.shown = Some(pos);
                    return Out::Real(f);
                }
                let mid = pos - 0.5;
                if shown < mid
                    && let &[a, b] = self.kept.as_slice()
                    && b == n
                {
                    let t = (mid - a as f64) / (n - a) as f64;
                    if !self.make(a, b, t) {
                        self.shown = Some(pos);
                        return Out::Real(f);
                    }
                    self.counts.between += 1;
                    self.shown = Some(mid);
                    self.held = Some((f, at));
                    return Out::Made;
                }
                // Nothing to make before it (the first picture, or after a
                // gap): it still goes out at its time, to keep the beat.
                self.held = Some((f, at));
                Out::Nothing
            }
        }
    }

    /// After the console's picture `f` went on screen.
    pub fn after_real(&mut self, f: &Frame) {
        if self.mode != Synthesis::Off {
            self.keep(f);
        }
    }

    /// No picture came due: shows a held one whose time came, or predicts
    /// one that is late.
    pub fn tick(&mut self, now: Instant, clock: &impl Clock) -> Out {
        if let Some((_, at)) = &self.held {
            if *at > now {
                return Out::Nothing;
            }
            let (f, _) = self.held.take().unwrap();
            self.shown = Some(f.seq as f64);
            return Out::Real(f);
        }
        let Some(mut next) = self.next_predicted(clock) else {
            return Out::Nothing;
        };
        let &[a, b] = self.kept.as_slice() else {
            return Out::Nothing;
        };
        let half = self.half(clock);
        let start = |p: f64| clock.due(p).map(|d| d + half + GRACE);
        if start(next).is_none_or(|at| at > now) {
            return Out::Nothing;
        }
        // Held up for longer than a step: go straight to the latest one due.
        let step = self.step();
        while next + step <= b as f64 + MAX_AHEAD && start(next + step).is_some_and(|at| at <= now) {
            next += step;
        }
        if self.mode == Synthesis::Lowlat
            && next == b as f64 + 0.5
            && let Some(made) = self.make_from_waiting(b, clock)
        {
            if !made {
                return Out::Nothing;
            }
            self.counts.between += 1;
            self.shown = Some(next);
            return Out::Made;
        }
        let t = (next - a as f64) / (b - a) as f64;
        if !self.make(a, b, t) {
            return Out::Nothing;
        }
        self.counts.predicted += 1;
        self.shown = Some(next);
        Out::Made
    }

    /// What synthesis costs the console's pictures on their way to the
    /// screen: how much later they go out (doubling: half a period, plus
    /// making the picture before each), and the time to make one, once one
    /// was made.
    pub fn cost(&self, clock: &impl Clock) -> (Duration, Option<Duration>) {
        let delay = if self.mode == Synthesis::Double {
            self.half(clock) + self.work
        } else {
            Duration::ZERO
        };
        let made = self.counts.between + self.counts.predicted > 0;
        (delay, made.then_some(self.work))
    }

    fn step(&self) -> f64 {
        if matches!(self.mode, Synthesis::Double | Synthesis::Lowlat) { 0.5 } else { 1.0 }
    }

    /// How much later than due each position goes out.
    fn half(&self, clock: &impl Clock) -> Duration {
        if self.mode == Synthesis::Double {
            clock.period() / 2
        } else {
            Duration::ZERO
        }
    }

    /// The next position to predict, if one may be.
    fn next_predicted(&self, clock: &impl Clock) -> Option<f64> {
        if self.mode == Synthesis::Off {
            return None;
        }
        let &[_, b] = self.kept.as_slice() else {
            return None;
        };
        let next = self.shown? + self.step();
        if next > b as f64 + MAX_AHEAD {
            // Far enough: the picture stops until the next one comes.
            return None;
        }
        // The real one is waiting; it comes due by itself. Lowlat doesn't
        // wait for the one after it to make the one in between.
        let real = if self.mode == Synthesis::Lowlat { next } else { next.ceil() };
        if clock.waiting().is_some_and(|w| w as f64 <= real) {
            return None;
        }
        Some(next)
    }

    /// Lowlat: makes b + 0.5 between b and b + 1 if b + 1 already waits in
    /// the jitter buffer (kept early, so it isn't uploaded again when it
    /// comes due). None if it doesn't wait; false if synthesis stopped.
    fn make_from_waiting(&mut self, b: u64, clock: &impl Clock) -> Option<bool> {
        if clock.waiting() != Some(b + 1) {
            return None;
        }
        let mut kept = None;
        clock.peek(b + 1, &mut |f| kept = Some(self.keep(f)));
        match kept? {
            false => Some(false),
            true => Some(self.make(b, b + 1, 0.5)),
        }
    }

    /// Keeps `f` to make pictures from; false if synthesis stopped.
    fn keep(&mut self, f: &Frame) -> bool {
        if self.kept.contains(&f.seq) {
            return true;
        }
        let Some(maker) = self.maker.as_mut() else {
            return false;
        };
        let size = (f.width, f.height);
        if self.kept_size != size || self.kept.last().is_some_and(|&k| f.seq - k > MAX_GAP) {
            self.kept.clear();
            self.kept_size = size;
        }
        match maker.keep(f.seq, f) {
            Ok(()) => {
                self.kept.push(f.seq);
                if self.kept.len() > 2 {
                    self.kept.remove(0);
                }
                true
            }
            Err(e) => {
                self.stop(e);
                false
            }
        }
    }

    /// Makes the picture at `t` from kept `a` and `b`; false if synthesis
    /// stopped.
    fn make(&mut self, a: u64, b: u64, t: f64) -> bool {
        let Some(maker) = self.maker.as_mut() else {
            return false;
        };
        let started = Instant::now();
        match maker.make(a, b, t as f32, &mut self.made) {
            Ok(()) => {
                self.work = self.work.mul_f64(0.875) + started.elapsed().mul_f64(0.125);
                true
            }
            Err(e) => {
                self.stop(e);
                false
            }
        }
    }

    /// Something failed: the stream goes on without synthesis.
    fn stop(&mut self, e: anyhow::Error) {
        log::warn!("frame synthesis stopped: {e:#}");
        self.mode = Synthesis::Off;
        self.maker = None;
        self.kept.clear();
    }

    fn reset(&mut self) {
        self.kept.clear();
        self.shown = None;
        if let Some((f, _)) = self.held.take() {
            self.spare.push(f);
        }
    }
}

/// T1 with two slots: the two pictures kept.
pub struct T1Maker {
    gpu: Arc<Gpu>,
    t1: Option<(T1, (u32, u32))>,
    /// Which picture each slot holds.
    slots: [Option<u64>; 2],
    /// The slot the next picture goes in.
    next: usize,
    /// The newest picture's colour range and matrix.
    look: (bool, Matrix),
    /// T1 runs its cheaper search ([`Params::light`]): making took longer
    /// than `budget_ms`.
    light: bool,
    budget_ms: f64,
    /// GPU time per made picture, moving average (ms), and pictures made.
    gpu_ms: f64,
    made: u32,
}

impl T1Maker {
    /// Opens the GPU and, given the pictures' size, sets T1 up for it ahead
    /// of the first.
    pub fn new(size: Option<(u32, u32)>) -> Result<T1Maker> {
        let mut m = T1Maker {
            gpu: Gpu::new()?,
            t1: None,
            slots: [None; 2],
            next: 0,
            look: (false, Matrix::Bt709),
            light: false,
            budget_ms: T1_BUDGET_MS,
            gpu_ms: 0.0,
            made: 0,
        };
        if let Some((w, h)) = size {
            m.ready(w, h)?;
        }
        Ok(m)
    }

    /// The GPU's name.
    pub fn device(&self) -> &str {
        &self.gpu.name
    }

    fn ready(&mut self, width: u32, height: u32) -> Result<&mut T1> {
        if self.t1.as_ref().is_none_or(|(_, size)| *size != (width, height)) {
            self.t1 = None;
            self.slots = [None; 2];
            let params = if self.light {
                Params::light()
            } else {
                Params::default()
            };
            let params = params.fit(width, height);
            let t1 = T1::new(self.gpu.clone(), width, height, 2, params)?;
            self.t1 = Some((t1, (width, height)));
        }
        Ok(&mut self.t1.as_mut().unwrap().0)
    }
}

impl Maker for T1Maker {
    fn keep(&mut self, seq: u64, f: &Frame) -> Result<()> {
        let slot = self.next;
        self.ready(f.width, f.height)?
            .upload_planes(slot, [&f.y, &f.u, &f.v])?;
        self.slots[slot] = Some(seq);
        self.next ^= 1;
        self.look = (f.full_range, f.matrix);
        Ok(())
    }

    fn make(&mut self, a: u64, b: u64, t: f32, out: &mut Frame) -> Result<()> {
        let slot = |seq: u64| {
            self.slots
                .iter()
                .position(|&s| s == Some(seq))
                .ok_or_else(|| anyhow!("picture {seq} isn't kept"))
        };
        let (a, b) = (slot(a)?, slot(b)?);
        let Some((t1, (width, height))) = self.t1.as_mut() else {
            return Err(anyhow!("nothing kept yet"));
        };
        let n = (*width * *height) as usize;
        out.width = *width;
        out.height = *height;
        (out.full_range, out.matrix) = self.look;
        out.y.resize(n, 0);
        out.u.resize(n / 4, 0);
        out.v.resize(n / 4, 0);
        let stats = t1.synthesize_planes(a, b, t, Some([&mut out.y, &mut out.u, &mut out.v]))?;
        let ms = if stats.gpu_ms() > 0.0 {
            stats.gpu_ms()
        } else {
            stats.wall_ms
        };
        self.gpu_ms = if self.made == 0 {
            ms
        } else {
            0.9 * self.gpu_ms + 0.1 * ms
        };
        self.made = self.made.saturating_add(1);
        if !self.light && self.made >= T1_SETTLE && self.gpu_ms > self.budget_ms {
            t1.set_params(Params::light().fit(*width, *height))?;
            self.light = true;
            log::info!(
                "T1 took {:.1} ms a picture, over the {} ms budget: cheaper search from now on",
                self.gpu_ms,
                self.budget_ms
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const P: Duration = Duration::from_millis(16);

    /// Picture n is due at start + n periods; `waiting` is what the jitter
    /// buffer holds.
    struct Beat {
        start: Instant,
        waiting: RefCell<Option<u64>>,
    }

    impl Clock for Beat {
        fn due(&self, pos: f64) -> Option<Instant> {
            Some(self.start + P.mul_f64(pos))
        }
        fn period(&self) -> Duration {
            P
        }
        fn waiting(&self) -> Option<u64> {
            *self.waiting.borrow()
        }
        fn peek(&self, seq: u64, f: &mut dyn FnMut(&Frame)) {
            if *self.waiting.borrow() == Some(seq) {
                f(&pic(seq));
            }
        }
    }

    /// Records what it was asked; a made picture's `seq` is t × 1000.
    #[derive(Default)]
    struct Fake {
        kept: Vec<u64>,
        made: Vec<(u64, u64, f32)>,
        fail: bool,
    }

    impl Maker for Fake {
        fn keep(&mut self, seq: u64, _: &Frame) -> Result<()> {
            if self.fail {
                return Err(anyhow!("no GPU"));
            }
            self.kept.push(seq);
            Ok(())
        }
        fn make(&mut self, a: u64, b: u64, t: f32, out: &mut Frame) -> Result<()> {
            self.made.push((a, b, t));
            out.seq = (t * 1000.0) as u64;
            Ok(())
        }
    }

    fn pic(seq: u64) -> Frame {
        let mut f = Frame::empty();
        f.seq = seq;
        f.width = 64;
        f.height = 64;
        f
    }

    fn at(b: &Beat, pos: f64) -> Instant {
        b.due(pos).unwrap()
    }

    fn beat() -> Beat {
        Beat {
            start: Instant::now(),
            waiting: RefCell::new(None),
        }
    }

    fn arrive(s: &mut Synth<Fake>, b: &Beat, n: u64, now: Instant) -> String {
        let out = s.arrived(pic(n), now, b);
        what(s, out)
    }

    fn tick(s: &mut Synth<Fake>, b: &Beat, now: Instant) -> String {
        let out = s.tick(now, b);
        what(s, out)
    }

    /// What `out` is: "real n", "made t" or "-".
    fn what<M: Maker>(s: &mut Synth<M>, out: Out) -> String {
        match out {
            Out::Nothing => "-".into(),
            Out::Real(f) => {
                s.after_real(&f);
                format!("real {}", f.seq)
            }
            Out::Made => format!("made {}", s.made().seq as f32 / 1000.0),
        }
    }

    #[test]
    fn conceal_shows_pictures_when_due_and_predicts_a_late_one() {
        let b = beat();
        let mut s = Synth::new(Synthesis::Conceal, Some(Fake::default()));
        for n in 0..3 {
            assert_eq!(arrive(&mut s, &b, n, at(&b, n as f64)), format!("real {n}"));
        }
        // Picture 3 is late: predicted just after its time, t = 2 from 1, 2.
        let deadline = s.deadline(&b).unwrap();
        assert_eq!(deadline, at(&b, 3.0) + GRACE);
        assert_eq!(tick(&mut s, &b, deadline - Duration::from_millis(1)), "-");
        assert_eq!(tick(&mut s, &b, deadline), "made 2");
        assert_eq!(s.maker.as_ref().unwrap().made, [(1, 2, 2.0)]);
        // Then 4, t = 3; then it stops: two past the newest at most.
        let next = s.deadline(&b).unwrap();
        assert_eq!(tick(&mut s, &b, next), "made 3");
        assert_eq!(s.deadline(&b), None);
        // 3 comes after all: behind what's shown, so only kept.
        assert_eq!(arrive(&mut s, &b, 3, at(&b, 4.5)), "-");
        // 5 is shown, and predictions go on from 3 and 5.
        assert_eq!(arrive(&mut s, &b, 5, at(&b, 5.0)), "real 5");
        assert_eq!(s.kept, [3, 5]);
        assert_eq!(s.counts, Counts { between: 0, predicted: 2 });
    }

    #[test]
    fn conceal_replaces_a_prediction_with_the_late_picture() {
        let b = beat();
        let mut s = Synth::new(Synthesis::Conceal, Some(Fake::default()));
        for n in 0..2 {
            arrive(&mut s, &b, n, at(&b, n as f64));
        }
        assert_eq!(tick(&mut s, &b, at(&b, 2.0) + GRACE), "made 2");
        assert_eq!(arrive(&mut s, &b, 2, at(&b, 2.3)), "real 2");
    }

    #[test]
    fn nothing_is_predicted_while_the_next_picture_waits() {
        let b = beat();
        let mut s = Synth::new(Synthesis::Conceal, Some(Fake::default()));
        for n in 0..2 {
            arrive(&mut s, &b, n, at(&b, n as f64));
        }
        *b.waiting.borrow_mut() = Some(2);
        assert_eq!(s.deadline(&b), None);
        assert_eq!(tick(&mut s, &b, at(&b, 2.5)), "-");
        // A later one waiting, with 2 lost: 2 is predicted.
        *b.waiting.borrow_mut() = Some(3);
        assert_eq!(tick(&mut s, &b, at(&b, 2.5)), "made 2");
    }

    #[test]
    fn double_puts_a_made_picture_between_every_two() {
        let b = beat();
        let mut s = Synth::new(Synthesis::Double, Some(Fake::default()));
        let half = P / 2;
        // The first has nothing before it: held half a period (and what
        // making takes), then shown.
        assert_eq!(arrive(&mut s, &b, 0, at(&b, 0.0)), "-");
        let shows = s.deadline(&b).unwrap();
        assert_eq!(shows, at(&b, 0.0) + half + FIRST_GUESS);
        assert_eq!(tick(&mut s, &b, shows), "real 0");
        // 1 comes due: 0.5 is made and shown, 1 is held.
        assert_eq!(arrive(&mut s, &b, 1, at(&b, 1.0)), "made 0.5");
        assert_eq!(s.maker.as_ref().unwrap().made, [(0, 1, 0.5)]);
        let shows = s.deadline(&b).unwrap();
        assert!(shows > at(&b, 1.0) + half, "{:?}", shows - at(&b, 1.0));
        assert_eq!(tick(&mut s, &b, shows - Duration::from_millis(1)), "-");
        assert_eq!(tick(&mut s, &b, shows), "real 1");
        // 2 is late: 1.5 is predicted from 0 and 1 when 2 was due...
        assert_eq!(s.deadline(&b), Some(at(&b, 2.0) + GRACE));
        assert_eq!(tick(&mut s, &b, at(&b, 2.0) + GRACE), "made 1.5");
        // ...then comes: held until its time, after 1.5.
        assert_eq!(arrive(&mut s, &b, 2, at(&b, 2.0) + 2 * GRACE), "-");
        assert!(s.held.is_some());
        assert_eq!(s.counts, Counts { between: 1, predicted: 1 });
    }

    #[test]
    fn lowlat_shows_real_pictures_when_due_and_fills_each_half() {
        let b = beat();
        let mut s = Synth::new(Synthesis::Lowlat, Some(Fake::default()));
        assert_eq!(arrive(&mut s, &b, 0, at(&b, 0.0)), "real 0");
        assert_eq!(arrive(&mut s, &b, 1, at(&b, 1.0)), "real 1");
        // Nothing waits: 1.5 is predicted from 0 and 1 at its time, t = 1.5.
        let deadline = s.deadline(&b).unwrap();
        assert_eq!(deadline, at(&b, 1.5) + GRACE);
        assert_eq!(tick(&mut s, &b, deadline - Duration::from_millis(1)), "-");
        assert_eq!(tick(&mut s, &b, deadline), "made 1.5");
        assert_eq!(s.maker.as_ref().unwrap().made, [(0, 1, 1.5)]);
        assert_eq!(arrive(&mut s, &b, 2, at(&b, 2.0)), "real 2");
        // 3 already waits: 2.5 is made between 2 and 3, from the jitter
        // buffer, and 3 isn't kept twice when it comes due.
        *b.waiting.borrow_mut() = Some(3);
        let d = s.deadline(&b).unwrap();
        assert_eq!(tick(&mut s, &b, d), "made 0.5");
        assert_eq!(s.maker.as_ref().unwrap().made[1], (2, 3, 0.5));
        *b.waiting.borrow_mut() = None;
        assert_eq!(arrive(&mut s, &b, 3, at(&b, 3.0)), "real 3");
        assert_eq!(s.kept, [2, 3]);
        assert_eq!(s.maker.as_ref().unwrap().kept, [0, 1, 2, 3]);
        assert_eq!(s.cost(&b).0, Duration::ZERO);
        // 4 is late: 3.5, 4, 4.5 and 5 from 2 and 3 (t = 1.5 to 3), up to
        // two past the newest.
        for p in ["1.5", "2", "2.5", "3"] {
            let d = s.deadline(&b).unwrap();
            assert_eq!(tick(&mut s, &b, d), format!("made {p}"));
        }
        assert_eq!(s.deadline(&b), None);
        assert_eq!(s.counts, Counts { between: 1, predicted: 5 });
    }

    #[test]
    fn double_shows_a_very_late_picture_at_once() {
        let b = beat();
        let mut s = Synth::new(Synthesis::Double, Some(Fake::default()));
        assert_eq!(arrive(&mut s, &b, 0, at(&b, 0.0)), "-");
        assert_eq!(tick(&mut s, &b, at(&b, 1.0)), "real 0");
        assert_eq!(arrive(&mut s, &b, 1, at(&b, 3.0)), "real 1");
    }

    #[test]
    fn a_failing_gpu_leaves_the_pictures_as_they_come() {
        let b = beat();
        let fake = Fake {
            fail: true,
            ..Fake::default()
        };
        let mut s = Synth::new(Synthesis::Double, Some(fake));
        assert_eq!(arrive(&mut s, &b, 0, at(&b, 0.0)), "real 0");
        assert_eq!(s.mode, Synthesis::Off);
        assert_eq!(arrive(&mut s, &b, 1, at(&b, 1.0)), "real 1");
        assert_eq!(s.deadline(&b), None);
    }

    #[test]
    fn doubling_needs_a_screen_twice_as_fast() {
        assert_eq!(Synthesis::Double.on_screen(60, 30), Synthesis::Double);
        assert_eq!(Synthesis::Double.on_screen(60, 60), Synthesis::Conceal);
        assert_eq!(Synthesis::Double.on_screen(120, 60), Synthesis::Double);
        assert_eq!(Synthesis::Off.on_screen(120, 60), Synthesis::Off);
        assert_eq!(Synthesis::Lowlat.on_screen(60, 30), Synthesis::Lowlat);
        assert_eq!(Synthesis::Lowlat.on_screen(60, 60), Synthesis::Conceal);
    }

    #[test]
    fn a_counter_that_starts_over_starts_afresh() {
        let b = beat();
        let mut s = Synth::new(Synthesis::Conceal, Some(Fake::default()));
        for n in 100..102 {
            arrive(&mut s, &b, n, at(&b, n as f64));
        }
        assert_eq!(arrive(&mut s, &b, 3, at(&b, 103.0)), "real 3");
        assert_eq!(s.kept, [3]);
    }

    /// T1 on this computer's GPU, if it has one.
    #[test]
    fn t1_makes_the_picture_in_between() {
        if let Err(e) = Gpu::new() {
            eprintln!("no GPU for T1: {e:#}");
            return;
        }
        let (w, h) = (SQUARE_W, SQUARE_H);
        let mut m = T1Maker::new(Some((w as u32, h as u32))).unwrap();
        m.keep(1, &square(1, 96)).unwrap();
        m.keep(2, &square(2, 104)).unwrap();
        let mut out = Frame::empty();
        m.make(1, 2, 0.5, &mut out).unwrap();
        assert_eq!((out.width, out.height, out.y.len(), out.u.len()), (320, 256, w * h, w * h / 4));
        // The square's left edge is halfway, at 100.
        let row = &out.y[128 * w..129 * w];
        assert!(row[98] < 60 && row[102] > 200, "{:?}", &row[94..108]);
        // A third picture takes the older one's slot.
        m.keep(3, &square(3, 112)).unwrap();
        assert!(m.make(1, 2, 0.5, &mut out).is_err());
        // Predicted: the edge at 120.
        m.make(2, 3, 2.0, &mut out).unwrap();
        let row = &out.y[128 * w..129 * w];
        assert!(row[118] < 60 && row[122] > 200, "{:?}", &row[114..128]);
    }

    #[test]
    fn slow_t1_drops_to_the_cheaper_search() {
        if let Err(e) = Gpu::new() {
            eprintln!("no GPU for T1: {e:#}");
            return;
        }
        let w = SQUARE_W;
        let mut m = T1Maker::new(Some((w as u32, SQUARE_H as u32))).unwrap();
        // Any time is too long.
        m.budget_ms = 0.0;
        m.keep(1, &square(1, 96)).unwrap();
        m.keep(2, &square(2, 104)).unwrap();
        let mut out = Frame::empty();
        for _ in 0..T1_SETTLE {
            assert!(!m.light);
            m.make(1, 2, 0.5, &mut out).unwrap();
        }
        assert!(m.light);
        // The kept pictures are still there, and still make the right one.
        m.make(1, 2, 0.5, &mut out).unwrap();
        let row = &out.y[128 * w..129 * w];
        assert!(row[98] < 60 && row[102] > 200, "{:?}", &row[94..108]);
    }

    /// Small: T1 fits its pyramid to the size.
    const SQUARE_W: usize = 320;
    const SQUARE_H: usize = 256;

    /// A bright square on dark ground, its left edge at `x0`: 8 pixels further
    /// right each picture makes it move.
    fn square(seq: u64, x0: usize) -> Frame {
        let (w, h) = (SQUARE_W, SQUARE_H);
        let mut f = Frame::empty();
        (f.seq, f.width, f.height) = (seq, w as u32, h as u32);
        f.y = vec![16; w * h];
        f.u = vec![128; w * h / 4];
        f.v = vec![128; w * h / 4];
        for y in 96..160 {
            for x in x0..x0 + 64 {
                f.y[y * w + x] = 235;
            }
        }
        f
    }
}
