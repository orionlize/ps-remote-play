// SPDX-License-Identifier: AGPL-3.0-only
//! Frame synthesis on the picture's way to the screen (docs/requirements.md
//! 6.6): which pictures to make and when. T1 (crates/interp) makes them on
//! the video plane's shared Vulkan device (zero readback, sampling its NV12
//! images directly) or, as a fallback, on a Vulkan device of its own through
//! host memory.
//!
//! Positions count the console's pictures: picture n sits at n, the one
//! halfway to n + 1 at n + 0.5. The jitter buffer says when each is due.
//!
//! - Conceal (丢帧补偿, +0 ms): the console's pictures go out when due. When
//!   n + 1 isn't there a moment after its time, it is predicted from n − 1
//!   and n, up to two pictures past the newest one; then the picture stops
//!   until the next one comes (FR-FI-02). If n + 1 comes after all, it
//!   replaces its prediction.
//! - Double (倍帧): when n arrives in the jitter buffer before its due time,
//!   n − 0.5 is pre-synthesized while waiting so it goes out right when n
//!   comes due; otherwise n − 0.5 is made when n comes due. n goes out half a
//!   period later (plus any leftover synthesis time not hidden by the jitter
//!   buffer), so the two go out evenly. When n is late, n − 0.5 and then n
//!   are predicted from the two before (FR-FI-03), as in Conceal.
//! - Lowlat (低延迟倍帧, +0 ms): the console's pictures go out when due, as
//!   in Conceal. Half-frames (n + 0.5) have no grace delay and begin
//!   synthesizing one work-time ahead of their beat so they land right on
//!   n + 0.5: if n + 1 already waits in the jitter buffer they interpolate
//!   between n and n + 1, otherwise they predict from n − 1 and n (t = 1.5).
//!
//! At a scene change T1 hands back the nearer of the two pictures instead
//! of mixing them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use ash::vk;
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

    pub fn to_u8(self) -> u8 {
        match self {
            Synthesis::Off => 0,
            Synthesis::Conceal => 1,
            Synthesis::Double => 2,
            Synthesis::Lowlat => 3,
        }
    }

    pub fn from_u8(v: u8) -> Synthesis {
        match v {
            1 => Synthesis::Conceal,
            2 => Synthesis::Double,
            3 => Synthesis::Lowlat,
            _ => Synthesis::Off,
        }
    }
}

/// What the user asked for in Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SynthMode {
    /// Switches between `Double` and `Lowlat` dynamically by network health
    /// and GPU synthesis cost (or falls back to `Conceal` when the screen
    /// cannot fit doubled frames).
    Auto,
    Double,
    Lowlat,
    Conceal,
    Off,
}

impl SynthMode {
    /// Concrete mode at stream start, before runtime metrics arrive.
    pub fn initial(self, display_hz: u32, fps: u32, weak_start: bool) -> Synthesis {
        match self {
            SynthMode::Auto if display_hz < 2 * fps => Synthesis::Conceal,
            SynthMode::Auto if weak_start => Synthesis::Lowlat,
            SynthMode::Auto => Synthesis::Double,
            SynthMode::Double => Synthesis::Double.on_screen(display_hz, fps),
            SynthMode::Lowlat => Synthesis::Lowlat.on_screen(display_hz, fps),
            SynthMode::Conceal => Synthesis::Conceal,
            SynthMode::Off => Synthesis::Off,
        }
    }
}

const AUTO_BAD_RTT_MS: f32 = 80.0;
const AUTO_GOOD_RTT_MS: f32 = 65.0;
const AUTO_MIN_PROFILE_KBPS: u32 = 8_000;
const AUTO_LOW_MBPS: f32 = 8.0;
const AUTO_GOOD_MBPS: f32 = 8.5;
/// Maximum extra synthesis time (ms, beyond half a source period) allowed for
/// `Double` in `Auto` mode.
const AUTO_MAX_MAKE_MS: f32 = 5.0;
const AUTO_GOOD_MAKE_MS: f32 = 4.5;
const AUTO_TO_LOWLAT_TICKS: u8 = 2;
const AUTO_TO_DOUBLE_TICKS: u8 = 4;

/// Inputs for one [`AutoSynth::observe`] step (~every 500 ms or on profile change).
#[derive(Debug, Clone, Copy)]
pub struct AutoSample {
    pub display_hz: u32,
    pub fps: u32,
    pub profile_kbps: u32,
    pub rtt_ms: Option<f32>,
    pub mbps: f32,
    pub frames_flowing: bool,
    pub overuse: bool,
    pub synth_make_ms: Option<f32>,
}

/// Dynamic selector for [`SynthMode::Auto`]: uses `Lowlat` when network state
/// is poor (high RTT or low bitrate) or GPU synthesis exceeds 5 ms, and uses
/// `Double` when the network is healthy and synthesis stays within 5 ms.
#[derive(Debug, Clone, Copy)]
pub struct AutoSynth {
    current: Synthesis,
    bad_ticks: u8,
    good_ticks: u8,
}

impl AutoSynth {
    pub fn new(initial: Synthesis) -> Self {
        AutoSynth {
            current: initial,
            bad_ticks: 0,
            good_ticks: 0,
        }
    }

    pub fn current(&self) -> Synthesis {
        self.current
    }

    pub fn observe(&mut self, s: AutoSample) -> Synthesis {
        if s.display_hz < 2 * s.fps {
            self.current = Synthesis::Conceal;
            self.bad_ticks = 0;
            self.good_ticks = 0;
            return self.current;
        }
        let bad_profile = s.profile_kbps < AUTO_MIN_PROFILE_KBPS || s.overuse;
        if self.current == Synthesis::Conceal || self.current == Synthesis::Off {
            self.current = if bad_profile || s.rtt_ms.is_some_and(|r| r >= AUTO_BAD_RTT_MS) {
                Synthesis::Lowlat
            } else {
                Synthesis::Double
            };
            self.bad_ticks = 0;
            self.good_ticks = 0;
        }
        let bad_net = bad_profile
            || s.rtt_ms.is_some_and(|r| r >= AUTO_BAD_RTT_MS)
            || (s.frames_flowing && s.mbps < AUTO_LOW_MBPS);
        let too_slow = s.synth_make_ms.is_some_and(|m| m > AUTO_MAX_MAKE_MS);
        let good_net = !bad_profile
            && s.rtt_ms.is_none_or(|r| r < AUTO_GOOD_RTT_MS)
            && (!s.frames_flowing || s.mbps >= AUTO_GOOD_MBPS);
        let fast_enough = s.synth_make_ms.is_none_or(|m| m <= AUTO_GOOD_MAKE_MS);

        match self.current {
            Synthesis::Double => {
                if bad_profile {
                    self.current = Synthesis::Lowlat;
                    self.bad_ticks = 0;
                    self.good_ticks = 0;
                } else if bad_net || too_slow {
                    self.bad_ticks = self.bad_ticks.saturating_add(1);
                    self.good_ticks = 0;
                    if self.bad_ticks >= AUTO_TO_LOWLAT_TICKS {
                        self.current = Synthesis::Lowlat;
                        self.bad_ticks = 0;
                    }
                } else {
                    self.bad_ticks = 0;
                }
            }
            Synthesis::Lowlat => {
                if good_net && fast_enough {
                    self.good_ticks = self.good_ticks.saturating_add(1);
                    self.bad_ticks = 0;
                    if self.good_ticks >= AUTO_TO_DOUBLE_TICKS {
                        self.current = Synthesis::Double;
                        self.good_ticks = 0;
                    }
                } else {
                    self.good_ticks = 0;
                }
            }
            Synthesis::Conceal | Synthesis::Off => {}
        }
        self.current
    }
}

/// How far prediction goes past the newest picture, in pictures (FR-FI-02).
const MAX_AHEAD: f64 = 2.0;
/// Two pictures further apart than this make no pair to work from.
const MAX_GAP: u64 = 3;
/// How long past its time a missing real picture may still come before it's predicted.
const GRACE: Duration = Duration::from_millis(2);
/// What making a picture is taken to cost until it has been measured.
const FIRST_GUESS: Duration = Duration::from_millis(4);
/// GPU time per made picture (moving average, ms) over which T1 drops to
/// its cheaper search for good: 30% of a frame on the client's 60 Hz screen
/// (FR-FI-06, `DISPLAY_HZ`).
const T1_BUDGET_MS: f64 = 5.0;
/// Pictures made before that average counts.
const T1_SETTLE: u32 = 30;

/// An NV12 picture already sitting in GPU memory on the video plane's shared
/// Vulkan device (`R8_UNORM` luma + `R8G8_UNORM` chroma, `GENERAL` layout).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuPicture {
    pub y_view: vk::ImageView,
    pub uv_view: vk::ImageView,
    pub width: u32,
    pub height: u32,
    pub full_range: bool,
    pub matrix: Matrix,
}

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
    /// Keeps `seq` and immediately synthesizes `(a, b, t)` in one step (T1 on
    /// a shared GPU submits both in a single command buffer).
    fn keep_and_make(
        &mut self,
        seq: u64,
        frame: &Frame,
        a: u64,
        b: u64,
        t: f32,
        out: &mut Frame,
    ) -> Result<()> {
        self.keep(seq, frame)?;
        self.make(a, b, t, out)
    }
    /// GPU views of the last synthesized picture, when sharing the presenter's
    /// Vulkan device (zero readback).
    fn made_gpu(&self) -> Option<GpuPicture> {
        None
    }
    /// GPU views of a kept real picture already uploaded to T1, when sharing
    /// the presenter's Vulkan device (zero re-upload).
    fn kept_gpu(&self, _seq: u64) -> Option<GpuPicture> {
        None
    }
    /// True GPU synthesis duration (for async makers whose `make` returns
    /// before the GPU finishes).
    fn last_make_time(&self) -> Option<Duration> {
        None
    }
    /// Waits for any in-flight GPU work before shutdown.
    fn finish_gpu(&mut self) -> Result<()> {
        Ok(())
    }
}

/// What to show now.
pub enum Out {
    Nothing,
    /// The console's picture.
    Real(Frame),
    /// A made one, in [`Synth::made`] (or [`Synth::made_gpu`] for zero-readback).
    Made,
}

/// Pictures made, since the start.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub between: u64,
    pub predicted: u64,
}

/// A picture already synthesized ahead of its display beat.
#[derive(Debug, Clone, Copy)]
enum Prepared {
    /// Double: pre-synthesized `seq - 0.5` while `seq` waited in the jitter
    /// buffer; ready on GPU by `ready_at`.
    Double { seq: u64, ready_at: Instant },
    /// Lowlat: pre-synthesized half-frame `pos` ahead of its beat `show_at`.
    Lowlat {
        pos: f64,
        show_at: Instant,
        between: bool,
    },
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
    /// Pre-synthesized frame waiting for its beat.
    prepared: Option<Prepared>,
    made: Frame,
    /// Pictures to hand back to the plane.
    spare: Vec<Frame>,
    /// How long making a picture takes, on average.
    work: Duration,
    /// Fast-attack, slow-decay tail estimate of synthesis time, so Lowlat
    /// half-frame lead covers worst-case frames without missing their beat.
    work_hi: Duration,
    /// Double: smoothed extra delay beyond `period / 2` (0 when pre-synthesis
    /// fits inside the jitter buffer wait).
    double_overhead: Duration,
    double_measured: bool,
    pub counts: Counts,
}

impl<M: Maker> Synth<M> {
    /// Without a maker, nothing is made, whatever the mode.
    pub fn new(mode: Synthesis, maker: Option<M>) -> Self {
        Synth {
            mode: if maker.is_some() {
                mode
            } else {
                Synthesis::Off
            },
            maker,
            kept: Vec::new(),
            kept_size: (0, 0),
            shown: None,
            held: None,
            prepared: None,
            made: Frame::empty(),
            spare: Vec::new(),
            work: FIRST_GUESS,
            work_hi: FIRST_GUESS,
            double_overhead: FIRST_GUESS,
            double_measured: false,
            counts: Counts::default(),
        }
    }

    /// Switches the active synthesis strategy dynamically (e.g. `Auto` moving
    /// between `Double` and `Lowlat`), keeping uploaded reference frames.
    pub fn set_mode(&mut self, mode: Synthesis) {
        let next = if self.maker.is_some() {
            mode
        } else {
            Synthesis::Off
        };
        if self.mode == next {
            return;
        }
        log::info!("frame synthesis mode: {:?} -> {:?}", self.mode, next);
        self.mode = next;
        self.prepared = None;
    }

    /// The picture [`Out::Made`] stands for (CPU fallback path).
    pub fn made(&self) -> &Frame {
        &self.made
    }

    /// The GPU picture [`Out::Made`] stands for, when sharing the presenter's
    /// Vulkan device (zero readback).
    pub fn made_gpu(&self) -> Option<GpuPicture> {
        self.maker.as_ref()?.made_gpu()
    }

    /// GPU picture of a real frame already uploaded to T1, when sharing the
    /// presenter's Vulkan device (avoids re-uploading held/peeked frames).
    pub fn kept_gpu(&self, seq: u64) -> Option<GpuPicture> {
        self.maker.as_ref()?.kept_gpu(seq)
    }

    /// Waits for any in-flight async GPU work before shutdown.
    pub fn finish_gpu(&mut self) {
        if let Some(maker) = self.maker.as_mut() {
            let _ = maker.finish_gpu();
        }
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
        match self.prepared {
            Some(Prepared::Lowlat { show_at, .. }) => return Some(show_at),
            // Double: wait for the real frame to come due in Plane::take.
            Some(Prepared::Double { .. }) => return None,
            None => {}
        }
        let next = self.next_predicted(clock)?;
        let show_at = clock.due(next)? + self.half(clock) + self.grace_for(next);
        // Lowlat half-frames start synthesizing one work-time before their beat
        // so the picture lands right on time.
        if self.is_lowlat_half(next) {
            let lead = self.lead(clock);
            return Some(show_at.checked_sub(lead).unwrap_or(show_at));
        }
        Some(show_at)
    }

    /// Picture `f` of the console came due.
    pub fn arrived(&mut self, f: Frame, now: Instant, clock: &impl Clock) -> Out {
        let n = f.seq;
        let pos = n as f64;
        // The jitter buffer hands pictures out in order, unless the
        // console's counter started over. (Lowlat or Double pre-synthesis may
        // have kept this one already, from the jitter buffer.)
        let early = self.shown.is_some_and(|s| s < pos);
        if self
            .kept
            .last()
            .is_some_and(|&k| k > n || (k == n && !early))
            || self.shown.is_some_and(|s| s > pos + MAX_AHEAD)
        {
            self.reset();
        }
        if let Some((old, _)) = self.held.take() {
            // Its turn never came: the loop was held up.
            self.spare.push(old);
        }
        let prepared = self.prepared.take();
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
                // Fast path: `n - 0.5` was already pre-synthesized while `n`
                // waited in the jitter buffer.
                if let Some(Prepared::Double { seq, ready_at }) = prepared
                    && seq == n
                    && shown < pos - 0.5
                {
                    let due = clock.due(pos).unwrap_or(now);
                    let leftover = ready_at.saturating_duration_since(due);
                    self.record_double_overhead(leftover);
                    let at = due + self.half(clock) + leftover;
                    if at <= now {
                        self.shown = Some(pos);
                        return Out::Real(f);
                    }
                    self.counts.between += 1;
                    self.shown = Some(pos - 0.5);
                    self.held = Some((f, at));
                    return Out::Made;
                }

                if shown == pos {
                    if !self.keep(&f) {
                        self.shown = Some(pos);
                        return Out::Real(f);
                    }
                    self.shown = Some(pos);
                    return Out::Real(f);
                }
                if shown > pos {
                    self.keep(&f);
                    self.spare.push(f);
                    return Out::Nothing;
                }
                let due = clock.due(pos);
                let mid = pos - 0.5;
                let can_pair = shown < mid
                    && self.kept.last().is_some_and(|&a| {
                        n > a && n - a <= MAX_GAP && self.kept_size == (f.width, f.height)
                    });
                if can_pair {
                    let a = *self.kept.last().unwrap();
                    let at_est = due.map_or(now, |d| d + self.half(clock) + self.work);
                    if at_est <= now {
                        self.keep(&f);
                        self.shown = Some(pos);
                        return Out::Real(f);
                    }
                    let t = (mid - a as f64) / (n - a) as f64;
                    if !self.keep_and_make(&f, a, n, t) {
                        self.shown = Some(pos);
                        return Out::Real(f);
                    }
                    self.record_double_overhead(self.work);
                    let at = due.map_or(now, |d| d + self.half(clock) + self.work);
                    self.counts.between += 1;
                    self.shown = Some(mid);
                    self.held = Some((f, at));
                    return Out::Made;
                }
                if !self.keep(&f) {
                    self.shown = Some(pos);
                    return Out::Real(f);
                }
                let at = due.map_or(now, |d| d + self.half(clock) + self.double_overhead);
                if at <= now {
                    // Too late for one before it.
                    self.shown = Some(pos);
                    return Out::Real(f);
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

    /// No picture came due: shows a held one whose time came, pre-synthesizes
    /// ahead of the beat, or predicts one that is late.
    pub fn tick(&mut self, now: Instant, clock: &impl Clock) -> Out {
        if let Some((_, at)) = &self.held {
            if *at > now {
                return Out::Nothing;
            }
            let (f, _) = self.held.take().unwrap();
            self.shown = Some(f.seq as f64);
            return Out::Real(f);
        }
        // Release a pre-synthesized Lowlat half-frame right on its beat.
        if let Some(Prepared::Lowlat {
            pos,
            show_at,
            between,
        }) = self.prepared
        {
            if show_at > now {
                return Out::Nothing;
            }
            self.prepared = None;
            if between {
                self.counts.between += 1;
            } else {
                self.counts.predicted += 1;
            }
            self.shown = Some(pos);
            return Out::Made;
        }
        // Double: pre-synthesize `next - 0.5` while `next` sits in the jitter
        // buffer waiting for its due time, hiding synthesis latency.
        if self.mode == Synthesis::Double && self.prepared.is_none() {
            if self.try_prepare_double(now, clock) {
                return Out::Nothing;
            }
        }
        let Some(mut next) = self.next_predicted(clock) else {
            return Out::Nothing;
        };
        let &[a, b] = self.kept.as_slice() else {
            return Out::Nothing;
        };
        let half = self.half(clock);
        let show_at = |p: f64| clock.due(p).map(|d| d + half + self.grace_for(p));

        // Lowlat half-frame (`b + 0.5`): start synthesizing `lead` ahead of
        // `show_at` (or immediately if `b + 1` is already waiting in the
        // jitter buffer!), then present right at `show_at`.
        if self.is_lowlat_half(next) && next == b as f64 + 0.5 {
            let Some(at) = show_at(next) else {
                return Out::Nothing;
            };
            let b_plus_1_waiting = clock.waiting() == Some(b + 1);
            let lead = self.lead(clock);
            let start_at = at.checked_sub(lead).unwrap_or(at);
            if !b_plus_1_waiting && start_at > now {
                return Out::Nothing;
            }
            let between = if b_plus_1_waiting {
                match self.make_from_waiting(b, clock) {
                    Some(true) => true,
                    Some(false) => return Out::Nothing,
                    None => false,
                }
            } else {
                false
            };
            if !between {
                let t = (next - a as f64) / (b - a) as f64;
                if !self.make(a, b, t) {
                    return Out::Nothing;
                }
            }
            // If we are already at/past the beat (e.g. synchronous synthesis
            // finished right on time), present immediately; otherwise hold
            // until the exact beat `at`.
            if Instant::now() >= at || now >= at {
                if between {
                    self.counts.between += 1;
                } else {
                    self.counts.predicted += 1;
                }
                self.shown = Some(next);
                return Out::Made;
            }
            self.prepared = Some(Prepared::Lowlat {
                pos: next,
                show_at: at,
                between,
            });
            return Out::Nothing;
        }

        if show_at(next).is_none_or(|at| at > now) {
            return Out::Nothing;
        }
        // Held up for longer than a step: go straight to the latest one due.
        let step = self.step();
        while next + step <= b as f64 + MAX_AHEAD
            && show_at(next + step).is_some_and(|at| at <= now)
        {
            next += step;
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
    /// screen: how much later they go out (doubling: half a period, plus any
    /// synthesis time not hidden by the jitter buffer), and the time to make
    /// one, once one was made.
    pub fn cost(&self, clock: &impl Clock) -> (Duration, Option<Duration>) {
        let delay = if self.mode == Synthesis::Double {
            self.half(clock) + self.double_overhead
        } else {
            Duration::ZERO
        };
        let made = self.counts.between + self.counts.predicted > 0;
        (delay, made.then_some(self.work))
    }

    fn step(&self) -> f64 {
        if matches!(self.mode, Synthesis::Double | Synthesis::Lowlat) {
            0.5
        } else {
            1.0
        }
    }

    /// How much later than due each position goes out.
    fn half(&self, clock: &impl Clock) -> Duration {
        if self.mode == Synthesis::Double {
            clock.period() / 2
        } else {
            Duration::ZERO
        }
    }

    fn is_lowlat_half(&self, pos: f64) -> bool {
        self.mode == Synthesis::Lowlat && (pos - pos.floor()).abs() > 0.1
    }

    /// Grace wait before predicting a missing real frame. Half-frames in
    /// Lowlat have no real frame due at that beat, so they need no grace.
    fn grace_for(&self, pos: f64) -> Duration {
        if self.is_lowlat_half(pos) {
            Duration::ZERO
        } else {
            GRACE
        }
    }

    /// How far before a Lowlat half-frame's beat to start synthesizing it.
    fn lead(&self, clock: &impl Clock) -> Duration {
        self.work_hi.min(clock.period().mul_f64(0.4))
    }

    fn record_work(&mut self, measured: Duration) {
        self.work = self.work.mul_f64(0.875) + measured.mul_f64(0.125);
        self.work_hi = if measured > self.work_hi {
            self.work_hi.mul_f64(0.5) + measured.mul_f64(0.5)
        } else {
            self.work_hi.mul_f64(0.95) + measured.mul_f64(0.05)
        };
    }

    fn record_double_overhead(&mut self, overhead: Duration) {
        if !self.double_measured {
            self.double_overhead = overhead;
            self.double_measured = true;
        } else {
            self.double_overhead = self.double_overhead.mul_f64(0.875) + overhead.mul_f64(0.125);
        }
    }

    /// Double: if the next console frame is already waiting in the jitter
    /// buffer, upload it and pre-synthesize `seq - 0.5` now so it is ready
    /// with zero stall when `seq` comes due.
    fn try_prepare_double(&mut self, now: Instant, clock: &impl Clock) -> bool {
        let Some(seq) = clock.waiting() else {
            return false;
        };
        let Some(&a) = self.kept.last() else {
            return false;
        };
        if seq <= a || seq - a > MAX_GAP {
            return false;
        }
        let mid = seq as f64 - 0.5;
        if self.shown.is_some_and(|s| s >= mid) {
            return false;
        }
        let t = (mid - a as f64) / (seq - a) as f64;
        let mut prepared = None;
        clock.peek(seq, &mut |f| {
            if self.kept_size == (f.width, f.height) {
                let started = Instant::now();
                let ok = self.keep_and_make(f, a, seq, t);
                let ready_at = if self
                    .maker
                    .as_ref()
                    .and_then(Maker::last_make_time)
                    .is_some()
                {
                    // Async GPU submit returned immediately: estimate completion.
                    now + self.work
                } else {
                    // Sync maker already finished by now.
                    now + started.elapsed()
                };
                prepared = Some((ok, ready_at));
            }
        });
        if let Some((true, ready_at)) = prepared {
            self.prepared = Some(Prepared::Double { seq, ready_at });
            return true;
        }
        false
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
        let real = if self.mode == Synthesis::Lowlat {
            next
        } else {
            next.ceil()
        };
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
        let mut res = None;
        clock.peek(b + 1, &mut |f| {
            if self.kept_size == (f.width, f.height) && !self.kept.contains(&f.seq) {
                res = Some(self.keep_and_make(f, b, b + 1, 0.5));
            } else if self.keep(f) {
                res = Some(self.make(b, b + 1, 0.5));
            } else {
                res = Some(false);
            }
        });
        res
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

    /// Keeps `f` and immediately synthesizes `(a, b, t)` in one step.
    fn keep_and_make(&mut self, f: &Frame, a: u64, b: u64, t: f64) -> bool {
        if self.kept.contains(&f.seq) {
            return self.make(a, b, t);
        }
        let Some(maker) = self.maker.as_mut() else {
            return false;
        };
        let started = Instant::now();
        match maker.keep_and_make(f.seq, f, a, b, t as f32, &mut self.made) {
            Ok(()) => {
                self.kept.push(f.seq);
                if self.kept.len() > 2 {
                    self.kept.remove(0);
                }
                let measured = maker.last_make_time().unwrap_or_else(|| started.elapsed());
                self.record_work(measured);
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
                let measured = maker.last_make_time().unwrap_or_else(|| started.elapsed());
                self.record_work(measured);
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
        self.prepared = None;
    }

    fn reset(&mut self) {
        self.kept.clear();
        self.shown = None;
        self.prepared = None;
        if let Some((f, _)) = self.held.take() {
            self.spare.push(f);
        }
    }
}

/// T1 with two slots: the two pictures kept.
pub struct T1Maker {
    gpu: Arc<Gpu>,
    /// True when `gpu` is shared with the video presenter (zero-readback NV12
    /// path, async submissions without CPU stalls).
    shared: bool,
    t1: Option<(T1, (u32, u32))>,
    /// Which picture each slot holds, and its colour range / matrix.
    slots: [Option<(u64, bool, Matrix)>; 2],
    /// The slot the next picture goes in.
    next: usize,
    /// The newest picture's colour range and matrix.
    look: (bool, Matrix),
    /// T1 runs its cheaper search ([`Params::light`]): making took longer
    /// than `budget_ms`.
    light: bool,
    budget_ms: f64,
    /// GPU time per made picture: moving average, tail high-watermark, and last
    /// single-frame measurement (ms), plus total pictures made.
    gpu_ms: f64,
    gpu_hi_ms: f64,
    last_ms: f64,
    made: u32,
}

impl T1Maker {
    /// Opens a standalone Vulkan device and, given the pictures' size, sets T1
    /// up for it ahead of the first (CPU readback fallback path).
    pub fn new(size: Option<(u32, u32)>) -> Result<T1Maker> {
        Self::build(Gpu::new()?, false, size)
    }

    /// Sets up T1 on the video presenter's shared Vulkan device for
    /// zero-readback GPU presentation.
    pub fn with_shared(gpu: Arc<Gpu>, size: Option<(u32, u32)>) -> Result<T1Maker> {
        Self::build(gpu, true, size)
    }

    fn build(gpu: Arc<Gpu>, shared: bool, size: Option<(u32, u32)>) -> Result<T1Maker> {
        let mut m = T1Maker {
            gpu,
            shared,
            t1: None,
            slots: [None; 2],
            next: 0,
            look: (false, Matrix::Bt709),
            light: false,
            budget_ms: T1_BUDGET_MS,
            gpu_ms: 0.0,
            gpu_hi_ms: 0.0,
            last_ms: 0.0,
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

    /// Whether this maker renders directly on the presenter's GPU (no readback).
    pub fn is_shared(&self) -> bool {
        self.shared
    }

    fn ready(&mut self, width: u32, height: u32) -> Result<&mut T1> {
        if self
            .t1
            .as_ref()
            .is_none_or(|(_, size)| *size != (width, height))
        {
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

    fn find_slot(&self, seq: u64) -> Result<usize> {
        self.slots
            .iter()
            .position(|s| s.is_some_and(|(n, _, _)| n == seq))
            .ok_or_else(|| anyhow!("picture {seq} isn't kept"))
    }

    fn record_gpu_ms(&mut self, ms: f64) -> Result<()> {
        self.last_ms = ms;
        if self.made == 0 {
            self.gpu_ms = ms;
            self.gpu_hi_ms = ms;
        } else {
            self.gpu_ms = 0.9 * self.gpu_ms + 0.1 * ms;
            self.gpu_hi_ms = if ms > self.gpu_hi_ms {
                0.75 * self.gpu_hi_ms + 0.25 * ms
            } else {
                0.97 * self.gpu_hi_ms + 0.03 * ms
            };
        }
        self.made = self.made.saturating_add(1);
        if !self.light
            && self.made >= T1_SETTLE
            && (self.gpu_ms > self.budget_ms || self.gpu_hi_ms > self.budget_ms)
            && let Some((t1, (width, height))) = self.t1.as_mut()
        {
            t1.set_params(Params::light().fit(*width, *height))?;
            self.light = true;
            log::info!(
                "T1 took {:.1} ms avg / {:.1} ms tail, over the {} ms budget: cheaper search from now on",
                self.gpu_ms,
                self.gpu_hi_ms,
                self.budget_ms
            );
        }
        Ok(())
    }
}

impl Maker for T1Maker {
    fn keep(&mut self, seq: u64, f: &Frame) -> Result<()> {
        let slot = self.next;
        let shared = self.shared;
        let prev_ms = {
            let t1 = self.ready(f.width, f.height)?;
            if shared {
                t1.upload_planes_async(slot, [&f.y, &f.u, &f.v])?
            } else {
                t1.upload_planes(slot, [&f.y, &f.u, &f.v])?;
                None
            }
        };
        self.slots[slot] = Some((seq, f.full_range, f.matrix));
        self.next ^= 1;
        self.look = (f.full_range, f.matrix);
        if let Some(ms) = prev_ms {
            self.record_gpu_ms(ms)?;
        }
        Ok(())
    }

    fn make(&mut self, a: u64, b: u64, t: f32, out: &mut Frame) -> Result<()> {
        let (sa, sb) = (self.find_slot(a)?, self.find_slot(b)?);
        let shared = self.shared;
        if shared {
            let prev_ms = {
                let Some((t1, _)) = self.t1.as_mut() else {
                    return Err(anyhow!("nothing kept yet"));
                };
                t1.synthesize_gpu_async(sa, sb, t)?
            };
            if let Some(ms) = prev_ms {
                self.record_gpu_ms(ms)?;
            }
            return Ok(());
        }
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
        let stats = t1.synthesize_planes(sa, sb, t, Some([&mut out.y, &mut out.u, &mut out.v]))?;
        let ms = if stats.gpu_ms() > 0.0 {
            stats.gpu_ms()
        } else {
            stats.wall_ms
        };
        self.record_gpu_ms(ms)?;
        Ok(())
    }

    fn keep_and_make(
        &mut self,
        seq: u64,
        f: &Frame,
        a: u64,
        b: u64,
        t: f32,
        out: &mut Frame,
    ) -> Result<()> {
        if !self.shared {
            self.keep(seq, f)?;
            return self.make(a, b, t, out);
        }
        // Combined single-submit upload + pyramid + synthesize on the shared GPU!
        let slot = self.next;
        let sa = if a == seq { slot } else { self.find_slot(a)? };
        let sb = if b == seq { slot } else { self.find_slot(b)? };
        let prev_ms = self
            .ready(f.width, f.height)?
            .upload_and_synthesize_gpu_async(slot, [&f.y, &f.u, &f.v], sa, sb, t)?;
        self.slots[slot] = Some((seq, f.full_range, f.matrix));
        self.next ^= 1;
        self.look = (f.full_range, f.matrix);
        if let Some(ms) = prev_ms {
            self.record_gpu_ms(ms)?;
        }
        Ok(())
    }

    fn made_gpu(&self) -> Option<GpuPicture> {
        if !self.shared {
            return None;
        }
        let (t1, (width, height)) = self.t1.as_ref()?;
        let (y_view, uv_view) = t1.output_views();
        Some(GpuPicture {
            y_view,
            uv_view,
            width: *width,
            height: *height,
            full_range: self.look.0,
            matrix: self.look.1,
        })
    }

    fn kept_gpu(&self, seq: u64) -> Option<GpuPicture> {
        if !self.shared {
            return None;
        }
        let (t1, (width, height)) = self.t1.as_ref()?;
        let slot = self
            .slots
            .iter()
            .position(|s| s.is_some_and(|(n, _, _)| n == seq))?;
        let (_, full_range, matrix) = self.slots[slot]?;
        let (y_view, uv_view) = t1.slot_views(slot)?;
        Some(GpuPicture {
            y_view,
            uv_view,
            width: *width,
            height: *height,
            full_range,
            matrix,
        })
    }

    fn last_make_time(&self) -> Option<Duration> {
        if !self.shared {
            return None;
        }
        if self.made == 0 {
            Some(FIRST_GUESS)
        } else {
            Some(Duration::from_secs_f64((self.last_ms / 1000.0).max(0.0)))
        }
    }

    fn finish_gpu(&mut self) -> Result<()> {
        if let Some((t1, _)) = self.t1.as_mut() {
            let _ = t1.wait_idle()?;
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
        assert_eq!(
            s.counts,
            Counts {
                between: 0,
                predicted: 2
            }
        );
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
        assert_eq!(
            s.counts,
            Counts {
                between: 1,
                predicted: 1
            }
        );
    }

    #[test]
    fn double_pre_synthesizes_waiting_frame_to_eliminate_work_delay() {
        let b = beat();
        let mut s = Synth::new(Synthesis::Double, Some(Fake::default()));
        let half = P / 2;
        assert_eq!(arrive(&mut s, &b, 0, at(&b, 0.0)), "-");
        let shows0 = s.deadline(&b).unwrap();
        assert_eq!(tick(&mut s, &b, shows0), "real 0");
        // Picture 1 arrives early in the jitter buffer (3 ms before due(1)):
        // tick pre-synthesizes 0.5 immediately during the wait.
        *b.waiting.borrow_mut() = Some(1);
        assert_eq!(
            tick(&mut s, &b, at(&b, 1.0) - Duration::from_millis(3)),
            "-"
        );
        assert_eq!(s.maker.as_ref().unwrap().made, [(0, 1, 0.5)]);
        // When 1 comes due, 0.5 goes out immediately and 1 is held only `half`
        // (zero extra `work` delay!).
        *b.waiting.borrow_mut() = None;
        assert_eq!(arrive(&mut s, &b, 1, at(&b, 1.0)), "made 0.5");
        assert_eq!(s.maker.as_ref().unwrap().made.len(), 1);
        let shows1 = s.deadline(&b).unwrap();
        assert_eq!(shows1, at(&b, 1.0) + half);
        assert_eq!(s.cost(&b).0, half);
    }

    #[test]
    fn lowlat_shows_real_pictures_when_due_and_fills_each_half() {
        let b = beat();
        let mut s = Synth::new(Synthesis::Lowlat, Some(Fake::default()));
        assert_eq!(arrive(&mut s, &b, 0, at(&b, 0.0)), "real 0");
        assert_eq!(arrive(&mut s, &b, 1, at(&b, 1.0)), "real 1");
        // Nothing waits: 1.5 starts synthesizing `lead` ahead of its beat
        // (no GRACE on half-frames) and lands right on due(1.5).
        let prep = s.deadline(&b).unwrap();
        assert!(prep < at(&b, 1.5), "expected lead before due(1.5)");
        assert_eq!(tick(&mut s, &b, prep - Duration::from_millis(1)), "-");
        // Prepares at `prep` and holds until exact beat `due(1.5)`.
        assert_eq!(tick(&mut s, &b, prep), "-");
        assert_eq!(s.maker.as_ref().unwrap().made, [(0, 1, 1.5)]);
        assert_eq!(s.deadline(&b), Some(at(&b, 1.5)));
        assert_eq!(tick(&mut s, &b, at(&b, 1.5)), "made 1.5");
        assert_eq!(arrive(&mut s, &b, 2, at(&b, 2.0)), "real 2");
        // 3 already waits: 2.5 is pre-made between 2 and 3 from the jitter
        // buffer, shown right at due(2.5), and 3 isn't kept twice when due.
        *b.waiting.borrow_mut() = Some(3);
        assert_eq!(tick(&mut s, &b, at(&b, 2.1)), "-");
        assert_eq!(s.maker.as_ref().unwrap().made[1], (2, 3, 0.5));
        assert_eq!(s.deadline(&b), Some(at(&b, 2.5)));
        assert_eq!(tick(&mut s, &b, at(&b, 2.5)), "made 0.5");
        *b.waiting.borrow_mut() = None;
        assert_eq!(arrive(&mut s, &b, 3, at(&b, 3.0)), "real 3");
        assert_eq!(s.kept, [2, 3]);
        assert_eq!(s.maker.as_ref().unwrap().kept, [0, 1, 2, 3]);
        assert_eq!(s.cost(&b).0, Duration::ZERO);
        // 4 is late: 3.5, 4, 4.5 and 5 from 2 and 3 (t = 1.5 to 3), up to
        // two past the newest.
        // 3.5 prepares then shows at due(3.5):
        let d = s.deadline(&b).unwrap();
        assert_eq!(tick(&mut s, &b, d), "-");
        assert_eq!(tick(&mut s, &b, at(&b, 3.5)), "made 1.5");
        // 4, 4.5, 5:
        for (pos, p) in [(4.0, "2"), (4.5, "2.5"), (5.0, "3")] {
            let d = s.deadline(&b).unwrap();
            let got = tick(&mut s, &b, d);
            let out = if got == "-" {
                tick(&mut s, &b, at(&b, pos))
            } else {
                got
            };
            assert_eq!(out, format!("made {p}"));
        }
        assert_eq!(s.deadline(&b), None);
        assert_eq!(
            s.counts,
            Counts {
                between: 1,
                predicted: 5
            }
        );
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
    fn auto_synth_switches_between_double_and_lowlat_by_network_and_budget() {
        let good = AutoSample {
            display_hz: 120,
            fps: 60,
            profile_kbps: 15_000,
            rtt_ms: Some(18.0),
            mbps: 12.0,
            frames_flowing: true,
            overuse: false,
            synth_make_ms: Some(3.0),
        };
        let mut auto = AutoSynth::new(SynthMode::Auto.initial(120, 60, false));
        assert_eq!(auto.current(), Synthesis::Double);
        assert_eq!(auto.observe(good), Synthesis::Double);

        // High RTT (>= 80 ms) switches to Lowlat after debounce.
        let high_rtt = AutoSample {
            rtt_ms: Some(95.0),
            ..good
        };
        assert_eq!(auto.observe(high_rtt), Synthesis::Double);
        assert_eq!(auto.observe(high_rtt), Synthesis::Lowlat);

        // Borderline RTT (70 ms) stays in Lowlat due to hysteresis (< 65 ms needed).
        let borderline = AutoSample {
            rtt_ms: Some(70.0),
            ..good
        };
        for _ in 0..6 {
            assert_eq!(auto.observe(borderline), Synthesis::Lowlat);
        }

        // Healthy network + <= 4.5 ms synthesis returns to Double after steady ticks.
        for _ in 0..3 {
            assert_eq!(auto.observe(good), Synthesis::Lowlat);
        }
        assert_eq!(auto.observe(good), Synthesis::Double);

        // Low bitrate (< 8 Mbps) switches to Lowlat.
        let low_bw = AutoSample { mbps: 5.5, ..good };
        assert_eq!(auto.observe(low_bw), Synthesis::Double);
        assert_eq!(auto.observe(low_bw), Synthesis::Lowlat);
        for _ in 0..4 {
            auto.observe(good);
        }
        assert_eq!(auto.current(), Synthesis::Double);

        // Synthesis cost > 5 ms switches to Lowlat even when network is healthy.
        let slow_gpu = AutoSample {
            synth_make_ms: Some(6.2),
            ..good
        };
        assert_eq!(auto.observe(slow_gpu), Synthesis::Double);
        assert_eq!(auto.observe(slow_gpu), Synthesis::Lowlat);

        // Screen refresh < 2x stream fps falls back to Conceal.
        let screen_60 = AutoSample {
            display_hz: 60,
            fps: 60,
            ..good
        };
        assert_eq!(auto.observe(screen_60), Synthesis::Conceal);
    }

    #[test]
    fn live_mode_switch_preserves_kept_frames_without_duplicate_halves() {
        let b = beat();
        let mut s = Synth::new(Synthesis::Lowlat, Some(Fake::default()));
        assert_eq!(arrive(&mut s, &b, 0, at(&b, 0.0)), "real 0");
        assert_eq!(arrive(&mut s, &b, 1, at(&b, 1.0)), "real 1");
        let prep = s.deadline(&b).unwrap();
        assert_eq!(tick(&mut s, &b, prep), "-");
        assert_eq!(tick(&mut s, &b, at(&b, 1.5)), "made 1.5");

        // Switch Lowlat -> Double right after 1.5 was shown: frame 2 doesn't
        // re-synthesize 1.5, holds for its beat, and frame 3 interpolates 2.5.
        s.set_mode(Synthesis::Double);
        assert_eq!(arrive(&mut s, &b, 2, at(&b, 2.0)), "-");
        let shows2 = s.deadline(&b).unwrap();
        assert_eq!(tick(&mut s, &b, shows2), "real 2");
        assert_eq!(arrive(&mut s, &b, 3, at(&b, 3.0)), "made 0.5");
        let shows3 = s.deadline(&b).unwrap();

        // Switch Double -> Lowlat while 3 is held: 3 still shows on its beat,
        // and 4 shows immediately when due with +0 ms delay.
        s.set_mode(Synthesis::Lowlat);
        assert_eq!(tick(&mut s, &b, shows3), "real 3");
        assert_eq!(arrive(&mut s, &b, 4, at(&b, 4.0)), "real 4");
        assert_eq!(s.cost(&b).0, Duration::ZERO);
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
        assert_eq!(
            (out.width, out.height, out.y.len(), out.u.len()),
            (320, 256, w * h, w * h / 4)
        );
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
