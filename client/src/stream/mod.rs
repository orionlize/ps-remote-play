// SPDX-License-Identifier: AGPL-3.0-only
//! A Remote Play stream, straight from the console (chiaki's session, at home
//! or through a tunnel such as a Tailscale subnet router) or through the
//! home gateway (`gateway`: gwproto's link); FFmpeg decoding on a thread of
//! its own, so receiving never waits on it; the jitter buffer; the
//! picture on our own Vulkan plane over GPUI's window with the frame rate
//! and latency in its corner (the latency is our own ping to the console);
//! frame synthesis (T1: pictures in between, predictions for missing ones);
//! sound and the gamepad through SDL3; and the keyboard from the app as a
//! stand-in gamepad.
//!
//! Breaks, the input watchdog and keeping the session belong to the gateway
//! (direct streams have none). Not here yet: the egui overlay.

mod gateway;
pub mod hud;
mod jitter;
pub mod keys;
mod native;
mod ping;
pub mod profile;
pub mod stalls;
mod synth;
mod usage;
pub mod video;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use chiaki::Log;
use chiaki::controller::{Button, ControllerState};
use chiaki::session::{
    AudioHeader, Event, Handler, Session, SessionConfig, VideoProfile, VideoSample,
};

pub use gateway::{Device, InUse, Via, refused};
pub use hud::Hud;
use native::{DecodeError, Decoded, Decoder, Opus, Sdl};
pub use profile::{Path, Quality};
pub use synth::{AutoSample, AutoSynth, SynthMode, Synthesis};
use video::Plane;
pub use video::Surface;

/// What the app asks for.
pub struct StreamRequest {
    pub mac: String,
    pub addr: String,
    pub quality: Quality,
    /// The most the jitter buffer may hold the picture back.
    pub jitter_cap: Duration,
    /// FEC parity policy on the gateway link.
    pub protection: gwproto::api::Protection,
    /// Frame synthesis mode as asked for in Settings.
    pub synthesis: SynthMode,
    pub display_hz: u32,
    /// Where to show the picture; None decodes without showing (X11, tests).
    pub surface: Option<Surface>,
    /// Through the home gateway; None: straight from the console.
    pub via: Option<Via>,
}

/// How the backend found the way to the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reach {
    pub path: Path,
    /// The tunnel's MTU, to spare chiaki its search; None lets it search.
    pub mtu: Option<u32>,
}

/// What a stream runs at, for the connecting page and the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamInfo {
    pub path: Path,
    pub profile: VideoProfile,
    pub mtu: Option<u32>,
    /// What synthesis the stream runs right now.
    pub synthesis: Synthesis,
    /// True when `synthesis` is dynamically managed by `SynthMode::Auto`.
    pub auto_synthesis: bool,
    /// Through the gateway: `path` is the way to it, and `profile` what it
    /// asked the console for (it may change: a step down, a rejoined
    /// session's own).
    pub gateway: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// Logged in; the console is sending.
    Connected,
    /// The first picture is on screen (or decoded, without a surface).
    FirstFrame,
    /// The gamepad in use, by name, or none.
    Gamepad(Option<String>),
    /// The console's user has a login passcode: the console waits at login
    /// until `Stream::set_login_pin` sends it. `incorrect`: the last one
    /// sent was wrong.
    PinNeeded { incorrect: bool },
    /// The session is over; with the reason if it was not ours to end.
    Ended(Option<String>),
    /// Nothing from the gateway for a second; it keeps trying (and keeps
    /// the console session).
    Interrupted,
    /// The gateway is back after `Interrupted`.
    Resumed,
    /// Another device took the console (through the gateway).
    TakenOver { by: String },
    /// The way to the gateway can't carry the stream; `Stream::step_down`
    /// restarts it at `to` ("720p · 60 帧 · 6 Mbps · HEVC").
    SuggestDowngrade { to: String, measured_kbps: u32 },
    /// The console session restarts at a new profile.
    Rebuilding { to: String },
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct StreamStats {
    pub width: u32,
    pub height: u32,
    /// Pictures shown per second.
    pub fps: f32,
    pub mbps: f32,
    /// Mean time to decode one picture.
    pub decode_ms: f32,
    /// Frames the network lost, since the start.
    pub lost: u64,
    /// Pictures that came but were never shown, since the start: dropped by
    /// the jitter buffer to catch up, or by a decoder falling behind.
    pub skipped: u64,
    /// How long the jitter buffer holds pictures back now.
    pub buffer_ms: f32,
    /// The network round trip to the console, if it answered lately.
    pub rtt_ms: Option<f32>,
    /// Of the pictures shown, the share frame synthesis made; None with
    /// synthesis off.
    pub made_share: Option<f32>,
    /// How much later the console's pictures go on screen for frame
    /// synthesis (doubling holds each back half a period, plus making the
    /// one before it); None with synthesis off.
    pub synth_delay_ms: Option<f32>,
    /// Time to make one picture, on average; None until one is made.
    pub synth_make_ms: Option<f32>,
    /// The machine's CPU, percent busy, and this app's share of it.
    pub cpu: Option<f32>,
    pub app_cpu: Option<f32>,
    /// Memory in use and installed, and this app's, in MB.
    pub mem_used_mb: Option<f32>,
    pub mem_total_mb: Option<f32>,
    pub app_mem_mb: Option<f32>,
}

/// A gamepad's state: buttons as bits in `Button::ALL` order.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Pad {
    pub buttons: u32,
    pub l2: u8,
    pub r2: u8,
    pub left: (i16, i16),
    pub right: (i16, i16),
}

impl Pad {
    fn merge(self, other: Pad) -> Pad {
        let stick = |a: (i16, i16), b: (i16, i16)| if b != (0, 0) { b } else { a };
        Pad {
            buttons: self.buttons | other.buttons,
            l2: self.l2.max(other.l2),
            r2: self.r2.max(other.r2),
            left: stick(self.left, other.left),
            right: stick(self.right, other.right),
        }
    }

    fn controller(self) -> ControllerState {
        let mut state = ControllerState::idle();
        for (i, &b) in Button::ALL.iter().enumerate() {
            if self.buttons & (1 << i) != 0 {
                state.set_button(b, true);
            }
        }
        state.set_triggers(self.l2, self.r2);
        state.set_sticks(self.left, self.right);
        state
    }
}

/// A running stream. Dropping it ends the session: the picture goes at once,
/// chiaki's goodbye to the console finishes on a thread of its own.
pub trait Stream: Send + Sync {
    /// The way and the profile it streams at.
    fn info(&self) -> StreamInfo;
    /// What happened since the last call.
    fn events(&self) -> Vec<StreamEvent>;
    /// The window's logical size and scale, for the picture.
    fn set_size(&self, width: u32, height: u32, scale: f32);
    /// The picture over the window (playing), or under it (GPUI's menu and
    /// panels show).
    fn set_on_top(&self, on_top: bool);
    /// The keyboard's part of the gamepad state.
    fn set_keys(&self, keys: Pad);
    /// Since the last call.
    fn stats(&self) -> StreamStats;
    /// The numbers over the picture's top-left corner, or none.
    fn set_hud(&self, hud: Option<Hud>);
    /// Answers `StreamEvent::PinNeeded`: 4 digits.
    fn set_login_pin(&self, pin: &str);
    /// Through a gateway: carry on from a fresh socket now, as after a
    /// network change (the link also keeps trying by itself).
    fn retry(&self) {}
    /// Takes up `StreamEvent::SuggestDowngrade`.
    fn step_down(&self) {}
    /// Through a gateway: when this stream is dropped, end the console
    /// session too instead of leaving the gateway to keep it.
    fn end_session(&self) {}
    /// The stalls worked out since the last call; with `all`, the ones
    /// still waiting for late marks too.
    fn stalls(&self, _all: bool) -> Vec<stalls::Gap> {
        Vec::new()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Input {
    pad: Pad,
    keys: Pad,
    sent: Option<Pad>,
}

/// Where the stream comes from, and where input and keyframe requests go.
#[derive(Clone)]
enum Upstream {
    Console(Arc<Session>),
    Gateway(Arc<gateway::Gw>),
}

impl Upstream {
    fn set_input(&self, pad: Pad) -> Result<()> {
        match self {
            Upstream::Console(s) => Ok(s.set_controller_state(&pad.controller())?),
            Upstream::Gateway(g) => {
                g.set_input(pad);
                Ok(())
            }
        }
    }

    fn request_keyframe(&self) {
        match self {
            Upstream::Console(s) => {
                if let Err(e) = s.request_idr() {
                    log::warn!("asking for a keyframe: {e}");
                }
            }
            Upstream::Gateway(g) => g.request_keyframe(),
        }
    }
}

struct Shared {
    info: Mutex<StreamInfo>,
    synth_mode: SynthMode,
    auto_synth: Mutex<Option<AutoSynth>>,
    events: Mutex<Vec<StreamEvent>>,
    plane: Arc<Plane>,
    showing: bool,
    upstream: Mutex<Option<Upstream>>,
    input: Mutex<Input>,
    audio_spec: Mutex<Option<AudioHeader>>,
    audio: Mutex<Option<native::AudioOut>>,
    rumble: Mutex<Option<(u8, u8)>>,
    stop: AtomicBool,
    first_frame: AtomicBool,
    video_failed: AtomicBool,
    bytes: AtomicU64,
    decoded: AtomicU64,
    decode_ns: AtomicU64,
    lost: AtomicU64,
    /// Samples the decoder had no room for.
    overrun: AtomicU64,
    /// Sample buffers back from the decoder, for the receive thread to reuse.
    pool: Mutex<Vec<Vec<u8>>>,
    width: AtomicU32,
    height: AtomicU32,
    /// The last round trip the ping thread measured, and when.
    rtt: Mutex<Option<(Duration, Instant)>>,
    /// The counters at the last stats call.
    last: Mutex<Counters>,
    /// CPU and memory, for the HUD.
    usage: Mutex<usage::Usage>,
}

/// What the stats are worked out from.
#[derive(Clone, Copy)]
struct Counters {
    at: Instant,
    /// Shown, or decoded without a surface.
    shown: u64,
    made: u64,
    bytes: u64,
    decoded: u64,
    decode_ns: u64,
}

impl Shared {
    fn push(&self, e: StreamEvent) {
        lock(&self.events).push(e);
    }

    /// Updates the active profile (e.g. from the gateway) and immediately
    /// refreshes `plane.synthesis` for the new frame rate / bitrate.
    fn update_profile(&self, profile: VideoProfile) {
        lock(&self.info).profile = profile;
        if !self.showing || self.synth_mode == SynthMode::Off {
            return;
        }
        let hz = self.plane.display_hz();
        let next = match lock(&self.auto_synth).as_mut() {
            Some(auto) => auto.observe(AutoSample {
                display_hz: hz,
                fps: profile.max_fps,
                profile_kbps: profile.bitrate_kbps,
                rtt_ms: None,
                mbps: 0.0,
                frames_flowing: false,
                overuse: false,
                synth_make_ms: None,
            }),
            None => self.synth_mode.initial(hz, profile.max_fps, false),
        };
        self.plane.set_synthesis(next);
        lock(&self.info).synthesis = next;
    }

    /// Sends the merged keyboard and gamepad state if it changed.
    fn send_input(&self, change: impl FnOnce(&mut Input)) {
        let mut input = lock(&self.input);
        change(&mut input);
        let merged = input.pad.merge(input.keys);
        if input.sent == Some(merged) {
            return;
        }
        let upstream = lock(&self.upstream).clone();
        if let Some(u) = upstream {
            match u.set_input(merged) {
                Ok(()) => input.sent = Some(merged),
                Err(e) => log::warn!("sending input: {e}"),
            }
        }
    }

    /// `n` frames lost on the way.
    fn frames_lost(&self, n: u64) {
        self.lost.fetch_add(n, Ordering::Relaxed);
        self.plane
            .note(stalls::Mark::Lost(n.min(u32::MAX as u64) as u32));
    }

    /// Hands a sample to the decoder; false if it has no room (the caller
    /// reports the frame lost).
    fn queue(&self, decode: &SyncSender<Sample>, bytes: &[&[u8]], frame_index: u16) -> bool {
        let mut data = lock(&self.pool).pop().unwrap_or_default();
        data.clear();
        for b in bytes {
            data.extend_from_slice(b);
        }
        match decode.try_send(Sample { data, frame_index }) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => true,
            Err(TrySendError::Full(_)) => {
                self.plane.note(stalls::Mark::Overrun);
                if self.overrun.fetch_add(1, Ordering::Relaxed) == 0 {
                    log::warn!("the decoder falls behind; dropping frames");
                }
                false
            }
        }
    }

    /// Plays one Opus frame.
    fn play(&self, opus: &mut Option<Opus>, packet: &[u8]) {
        let Some(pcm) = opus.as_mut().and_then(|o| o.decode(packet)) else {
            return;
        };
        if let Some(out) = lock(&self.audio).as_ref() {
            out.put(pcm);
        }
    }

    /// The console said what sound it sends.
    fn audio_header(&self, header: AudioHeader) -> Option<Opus> {
        let opus = Opus::new(header.rate, header.channels);
        if opus.is_none() {
            log::warn!("no Opus decoder for {header:?}");
        }
        *lock(&self.audio_spec) = Some(header);
        opus
    }

    fn shown(&self) -> u64 {
        if self.showing {
            self.plane.presented.load(Ordering::Acquire)
        } else {
            self.decoded.load(Ordering::Acquire)
        }
    }
}

/// One video sample on its way to the decoder.
struct Sample {
    data: Vec<u8>,
    frame_index: u16,
}

/// Samples the decoder may fall behind by (about 130 ms at 60 fps) before
/// the receive thread drops them, which chiaki reports like a lost frame.
const DECODE_QUEUE: usize = 8;
/// chiaki's 100 KiB holds a few frames at most; over a tunnel they come in
/// bunches. Linux doubles the request and caps it at net.core.rmem_max.
const RECV_BUFFER: u32 = 2 << 20;
/// A picture that takes longer than this to decode holds up the next one.
const SLOW_DECODE: Duration = Duration::from_millis(20);
/// At most one keyframe request this often after decode errors.
const IDR_EVERY: Duration = Duration::from_millis(500);

/// chiaki's callbacks: on its session and receive threads. They only copy
/// video samples on to the decoder, so receiving never waits on decoding.
struct Sink {
    shared: Arc<Shared>,
    decode: SyncSender<Sample>,
    opus: Option<Opus>,
}

impl Handler for Sink {
    fn event(&mut self, event: Event) {
        let s = &self.shared;
        match event {
            Event::Connected => {
                s.push(StreamEvent::Connected);
                // Whatever is held now goes out with the first packets.
                s.send_input(|i| i.sent = None);
            }
            // Answered from the app's thread: chiaki holds its state lock
            // while it calls us, and setting the passcode takes it too.
            Event::LoginPinRequest { pin_incorrect } => s.push(StreamEvent::PinNeeded {
                incorrect: pin_incorrect,
            }),
            Event::Rumble { left, right } => *lock(&s.rumble) = Some((left, right)),
            Event::Quit { reason, message } => {
                let why = reason.is_error().then(|| match message {
                    Some(m) if !m.is_empty() => format!("{reason}（{m}）"),
                    _ => reason.to_string(),
                });
                s.push(StreamEvent::Ended(why));
            }
            Event::NicknameReceived(_) | Event::VideoFecFailure { .. } | Event::Other(_) => {}
        }
    }

    fn video(&mut self, sample: VideoSample<'_>) -> bool {
        let s = &self.shared;
        s.bytes
            .fetch_add(sample.data.len() as u64, Ordering::Relaxed);
        if sample.frames_lost > 0 {
            s.frames_lost(sample.frames_lost as u64);
        }
        // Without room it's reported as corrupt: the console repairs the
        // references.
        s.queue(&self.decode, &[sample.data], sample.frame_index)
    }

    fn audio_header(&mut self, header: AudioHeader) {
        self.opus = self.shared.audio_header(header);
    }

    fn audio_frame(&mut self, packet: &[u8]) {
        self.shared.play(&mut self.opus, packet);
    }
}

/// Unwraps chiaki's 16-bit frame counter into one that keeps counting.
#[derive(Default)]
struct FrameCounter(Option<u64>);

impl FrameCounter {
    fn next(&mut self, index: u16) -> u64 {
        let seq = match self.0 {
            // Room below, for a counter that steps back.
            None => (1 << 20) + u64::from(index),
            Some(last) => {
                let step = index.wrapping_sub(last as u16) as i16;
                last.saturating_add_signed(i64::from(step))
            }
        };
        self.0 = Some(seq);
        seq
    }
}

/// The decoder's thread: decodes in order, hands pictures to the jitter
/// buffer, and asks for a keyframe when a picture won't decode. Ends when
/// the session goes (its sink holds the other end).
fn decode_thread(shared: Arc<Shared>, samples: Receiver<Sample>, mut decoder: Decoder) {
    let mut frames = FrameCounter::default();
    let mut format_warned = false;
    let mut last_idr: Option<Instant> = None;
    while let Ok(sample) = samples.recv() {
        let s = &shared;
        let t = Instant::now();
        match decoder.decode(&sample.data) {
            Ok(Decoded::Picture(pic)) => {
                // Low delay, no B-frames: the picture is this sample's.
                let seq = frames.next(sample.frame_index);
                s.width.store(pic.width, Ordering::Relaxed);
                s.height.store(pic.height, Ordering::Relaxed);
                if s.showing {
                    s.plane.publish(&pic, seq);
                }
                let took = t.elapsed();
                if took > SLOW_DECODE {
                    s.plane.note(stalls::Mark::SlowDecode(took));
                }
                if !s.showing {
                    s.plane.note_shown();
                }
                s.decode_ns
                    .fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
                s.decoded.fetch_add(1, Ordering::Release);
            }
            Ok(Decoded::Nothing) => {}
            Err(DecodeError::Format) => {
                if !format_warned {
                    format_warned = true;
                    log::error!("the console sends a pixel format we can't show");
                }
            }
            Err(e) => {
                log::warn!("decoding: {e}");
                if last_idr.is_none_or(|at| at.elapsed() >= IDR_EVERY) {
                    last_idr = Some(Instant::now());
                    let upstream = lock(&s.upstream).clone();
                    if let Some(u) = upstream {
                        u.request_keyframe();
                    }
                }
            }
        }
        let mut pool = lock(&s.pool);
        if pool.len() < DECODE_QUEUE {
            pool.push(sample.data);
        }
    }
}

/// SDL's thread: the gamepad (read about every 4 ms, sooner when it moves),
/// rumble, and opening the speakers once the console says what it sends.
fn sdl_thread(shared: Arc<Shared>) {
    let sdl = Sdl::init();
    let mut name: Option<String> = None;
    let mut audio_opened = false;
    while !shared.stop.load(Ordering::Acquire) {
        let read = sdl.poll(4);
        let now = read.as_ref().map(|(_, n)| n.clone());
        if now != name {
            name = now;
            shared.push(StreamEvent::Gamepad(name.clone()));
        }
        let raw = read.map(|(p, _)| p).unwrap_or_default();
        let pad = Pad {
            buttons: raw.buttons,
            l2: raw.l2,
            r2: raw.r2,
            left: (raw.lx, raw.ly),
            right: (raw.rx, raw.ry),
        };
        shared.send_input(|i| i.pad = pad);
        if let Some((l, r)) = lock(&shared.rumble).take() {
            sdl.rumble(l, r);
        }
        if !audio_opened && let Some(h) = *lock(&shared.audio_spec) {
            audio_opened = true;
            *lock(&shared.audio) = sdl.open_audio(h.rate, h.channels);
        }
    }
    // Closed before SDL quits; the sink checks under the same lock.
    lock(&shared.audio).take();
    drop(sdl);
}

/// A ping this often; a round trip older than `RTT_STALE` is not shown.
const PING_EVERY: Duration = Duration::from_millis(500);
const RTT_STALE: Duration = Duration::from_secs(2);

/// The ping thread: the round trip to the console, for the HUD.
fn ping_thread(shared: Arc<Shared>, addr: String) {
    let mut pinger = match ping::Pinger::new(&addr) {
        Ok(p) => p,
        Err(e) => {
            log::warn!("no latency on the HUD: can't ping {addr}: {e}");
            return;
        }
    };
    let mut next = Instant::now();
    while !shared.stop.load(Ordering::Acquire) {
        if Instant::now() >= next {
            if let Err(e) = pinger.send() {
                log::debug!("ping: {e}");
            }
            next = Instant::now() + PING_EVERY;
        }
        // Short waits, to notice the stream ending.
        let wait = next
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(100));
        match pinger.receive(wait) {
            Ok(Some(rtt)) => *lock(&shared.rtt) = Some((rtt, Instant::now())),
            Ok(None) => {}
            Err(e) => {
                // Unreachable and the like; the HUD shows none after a while.
                log::debug!("ping: {e}");
                std::thread::sleep(wait);
            }
        }
    }
}

pub struct LiveStream {
    shared: Arc<Shared>,
    video: Option<JoinHandle<()>>,
    sdl: Option<JoinHandle<()>>,
    ping: Option<JoinHandle<()>>,
    decode: Option<JoinHandle<()>>,
}

/// What both kinds of stream start from: the decoder on its thread, the
/// plane, and what the threads share. The upstream comes after.
struct Pipeline {
    shared: Arc<Shared>,
    to_decoder: SyncSender<Sample>,
    decode: JoinHandle<()>,
}

impl Pipeline {
    fn new(req: &StreamRequest, info: StreamInfo, expect: Option<(u32, u32)>) -> Result<Pipeline> {
        let hevc = info.profile.codec.is_hevc();
        let decoder = Decoder::new(hevc).with_context(|| {
            let codec = if hevc { "HEVC" } else { "H.264" };
            format!("FFmpeg has no {codec} decoder; install an FFmpeg build with it")
        })?;
        let (to_decoder, samples) = std::sync::mpsc::sync_channel(DECODE_QUEUE);
        let plane = Arc::new(Plane::new(
            info.profile.max_fps,
            req.jitter_cap,
            info.synthesis,
            expect,
        ));
        plane.set_display_hz(req.display_hz);
        let auto_synth = (req.surface.is_some() && req.synthesis == SynthMode::Auto)
            .then(|| AutoSynth::new(info.synthesis));
        let shared = Arc::new(Shared {
            info: Mutex::new(info),
            synth_mode: req.synthesis,
            auto_synth: Mutex::new(auto_synth),
            events: Mutex::default(),
            plane,
            showing: req.surface.is_some(),
            upstream: Mutex::default(),
            input: Mutex::default(),
            audio_spec: Mutex::default(),
            audio: Mutex::default(),
            rumble: Mutex::default(),
            stop: AtomicBool::new(false),
            first_frame: AtomicBool::new(false),
            video_failed: AtomicBool::new(false),
            bytes: AtomicU64::new(0),
            decoded: AtomicU64::new(0),
            decode_ns: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            overrun: AtomicU64::new(0),
            pool: Mutex::default(),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            rtt: Mutex::default(),
            last: Mutex::new(Counters {
                at: Instant::now(),
                shown: 0,
                made: 0,
                bytes: 0,
                decoded: 0,
                decode_ns: 0,
            }),
            usage: Mutex::default(),
        });
        let for_decoder = shared.clone();
        let decode = std::thread::Builder::new()
            .name("decode".into())
            .spawn(move || decode_thread(for_decoder, samples, decoder))
            .context("starting the decoder thread")?;
        Ok(Pipeline {
            shared,
            to_decoder,
            decode,
        })
    }

    /// The upstream is in: the picture, the gamepad and (straight from the
    /// console) the ping.
    fn run(self, surface: Option<Surface>, ping: Option<String>) -> Result<LiveStream> {
        let shared = self.shared;
        let mut stream = LiveStream {
            shared: shared.clone(),
            video: None,
            sdl: None,
            ping: None,
            decode: Some(self.decode),
        };
        stream.video = surface.map(|s| video::spawn(s, shared.plane.clone()));
        let for_sdl = shared.clone();
        stream.sdl = Some(
            std::thread::Builder::new()
                .name("sdl".into())
                .spawn(move || sdl_thread(for_sdl))
                .context("starting the gamepad thread")?,
        );
        if let Some(addr) = ping {
            let for_ping = shared.clone();
            stream.ping = Some(
                std::thread::Builder::new()
                    .name("ping".into())
                    .spawn(move || ping_thread(for_ping, addr))
                    .context("starting the ping thread")?,
            );
        }
        Ok(stream)
    }
}

impl LiveStream {
    /// Logs in to the console and starts streaming at the profile the
    /// request and the way to the console call for. Blocks briefly (resolves
    /// the address, starts chiaki's threads); progress comes as events.
    pub fn start(req: StreamRequest, reach: Reach, log: Arc<Log>) -> Result<LiveStream> {
        let saved = consoles::store::load(&req.mac)?;
        let profile = profile::pick(reach.path, req.quality);
        let weak_start = reach.path == Path::TsDerp || profile.bitrate_kbps < 8_000;
        let synthesis = req
            .synthesis
            .initial(req.display_hz, profile.max_fps, weak_start);
        let mut config = SessionConfig::new(req.addr.clone(), saved.host.clone(), profile);
        config.mtu = reach.mtu;
        config.recv_buffer = Some(RECV_BUFFER);
        let info = StreamInfo {
            path: reach.path,
            profile,
            mtu: reach.mtu,
            synthesis: if req.surface.is_some() {
                synthesis
            } else {
                Synthesis::Off
            },
            auto_synthesis: req.surface.is_some() && req.synthesis == SynthMode::Auto,
            gateway: false,
        };
        let pipeline = Pipeline::new(&req, info, Some((profile.width, profile.height)))?;
        let sink = Sink {
            shared: pipeline.shared.clone(),
            decode: pipeline.to_decoder.clone(),
            opus: None,
        };
        let mut session =
            Session::new(&config, log, Box::new(sink)).context("setting up the session")?;
        session.start().context("starting the session")?;
        *lock(&pipeline.shared.upstream) = Some(Upstream::Console(Arc::new(session)));
        let stream = pipeline.run(req.surface, Some(req.addr.clone()))?;
        log::info!(
            "streaming from {} ({}, MTU {}) at {}x{}@{} {:?} {} kbit/s, jitter buffer up to {:?}, synthesis {:?} ({} Hz screen)",
            req.addr,
            reach.path.label(),
            reach.mtu.map_or("searched".into(), |m| m.to_string()),
            profile.width,
            profile.height,
            profile.max_fps,
            profile.codec,
            profile.bitrate_kbps,
            req.jitter_cap,
            synthesis,
            req.display_hz
        );
        Ok(stream)
    }
}

impl Stream for LiveStream {
    fn info(&self) -> StreamInfo {
        *lock(&self.shared.info)
    }

    fn events(&self) -> Vec<StreamEvent> {
        let s = &self.shared;
        let mut events = std::mem::take(&mut *lock(&s.events));
        if s.shown() > 0 && !s.first_frame.swap(true, Ordering::AcqRel) {
            // After Connected, which came first.
            events.push(StreamEvent::FirstFrame);
        }
        if let Some(e) = lock(&s.plane.error).as_ref()
            && !s.video_failed.swap(true, Ordering::AcqRel)
        {
            events.push(StreamEvent::Ended(Some(format!("画面显示不出来：{e}"))));
        }
        events
    }

    fn set_size(&self, width: u32, height: u32, scale: f32) {
        let mut size = lock(&self.shared.plane.size);
        if *size != Some((width, height, scale)) {
            *size = Some((width, height, scale));
        }
    }

    fn set_on_top(&self, on_top: bool) {
        self.shared.plane.set_above(on_top);
    }

    fn set_keys(&self, keys: Pad) {
        self.shared.send_input(|i| i.keys = keys);
    }

    fn stats(&self) -> StreamStats {
        let s = &self.shared;
        let now = Counters {
            at: Instant::now(),
            shown: s.shown(),
            made: s.plane.made.load(Ordering::Relaxed),
            bytes: s.bytes.load(Ordering::Relaxed),
            decoded: s.decoded.load(Ordering::Relaxed),
            decode_ns: s.decode_ns.load(Ordering::Relaxed),
        };
        // Through a gateway, the link measures the round trip and overuse.
        let mut overuse = false;
        if let Some(Upstream::Gateway(g)) = lock(&s.upstream).as_ref() {
            let (rtt, over) = g.link_health();
            overuse = over;
            if over {
                s.plane.note(stalls::Mark::Overuse);
            }
            if let Some(rtt) = rtt {
                *lock(&s.rtt) = Some((rtt, now.at));
            }
        }
        let info_now = *lock(&s.info);
        let synthesis = info_now.synthesis;
        let mut last = lock(&s.last);
        let secs = now.at.duration_since(last.at).as_secs_f32().max(1e-3);
        let pictures = now.decoded.saturating_sub(last.decoded);
        let shown = now.shown.saturating_sub(last.shown);
        let mut stats = StreamStats {
            width: s.width.load(Ordering::Relaxed),
            height: s.height.load(Ordering::Relaxed),
            fps: shown as f32 / secs,
            mbps: now.bytes.saturating_sub(last.bytes) as f32 * 8.0 / secs / 1e6,
            decode_ms: if pictures > 0 {
                now.decode_ns.saturating_sub(last.decode_ns) as f32 / pictures as f32 / 1e6
            } else {
                0.0
            },
            lost: s.lost.load(Ordering::Relaxed),
            skipped: s.plane.skipped.load(Ordering::Relaxed) + s.overrun.load(Ordering::Relaxed),
            buffer_ms: if s.showing {
                s.plane.hold_back().as_secs_f32() * 1000.0
            } else {
                0.0
            },
            rtt_ms: lock(&s.rtt)
                .filter(|&(_, at)| now.at.saturating_duration_since(at) < RTT_STALE)
                .map(|(rtt, _)| rtt.as_secs_f32() * 1000.0),
            made_share: (synthesis != Synthesis::Off)
                .then(|| now.made.saturating_sub(last.made) as f32 / shown.max(1) as f32),
            ..StreamStats::default()
        };
        if synthesis != Synthesis::Off {
            let (delay, make) = s.plane.synth_cost();
            stats.synth_delay_ms = Some(delay.as_secs_f32() * 1000.0);
            stats.synth_make_ms = make.map(|m| m.as_secs_f32() * 1000.0);
        }
        if s.showing && s.synth_mode != SynthMode::Off {
            let hz = s.plane.display_hz();
            let next = match lock(&s.auto_synth).as_mut() {
                Some(auto) => auto.observe(AutoSample {
                    display_hz: hz,
                    fps: info_now.profile.max_fps,
                    profile_kbps: info_now.profile.bitrate_kbps,
                    rtt_ms: stats.rtt_ms,
                    mbps: stats.mbps,
                    frames_flowing: stats.width > 0,
                    overuse,
                    synth_make_ms: stats.synth_make_ms,
                }),
                None => s.synth_mode.initial(hz, info_now.profile.max_fps, false),
            };
            if next != synthesis {
                s.plane.set_synthesis(next);
                lock(&s.info).synthesis = next;
            }
        }
        let u = lock(&s.usage).sample();
        stats.cpu = u.cpu;
        stats.app_cpu = u.app_cpu;
        stats.mem_used_mb = u.mem_used_mb;
        stats.mem_total_mb = u.mem_total_mb;
        stats.app_mem_mb = u.app_mem_mb;
        *last = now;
        stats
    }

    fn set_hud(&self, hud: Option<Hud>) {
        self.shared.plane.set_hud(hud);
    }

    fn stalls(&self, all: bool) -> Vec<stalls::Gap> {
        lock(&self.shared.plane.stalls).take(Instant::now(), all)
    }

    fn set_login_pin(&self, pin: &str) {
        let upstream = lock(&self.shared.upstream).clone();
        match upstream {
            Some(Upstream::Console(s)) => match s.set_login_pin(pin) {
                Ok(()) => log::info!("sent the login passcode"),
                Err(e) => log::warn!("sending the login passcode: {e}"),
            },
            Some(Upstream::Gateway(g)) => g.set_login_pin(pin),
            None => log::warn!("no session to send the login passcode to"),
        }
    }

    fn retry(&self) {
        if let Some(Upstream::Gateway(g)) = lock(&self.shared.upstream).as_ref() {
            g.retry();
        }
    }

    fn step_down(&self) {
        if let Some(Upstream::Gateway(g)) = lock(&self.shared.upstream).as_ref() {
            g.step_down();
        }
    }

    fn end_session(&self) {
        if let Some(Upstream::Gateway(g)) = lock(&self.shared.upstream).as_ref() {
            g.end_on_close();
        }
    }
}

impl Drop for LiveStream {
    fn drop(&mut self) {
        let s = &self.shared;
        s.stop.store(true, Ordering::Release);
        s.plane.stop();
        // The picture must go now: its surface hangs off the app's window.
        if let Some(v) = self.video.take() {
            let _ = v.join();
        }
        // Taking the upstream out of `shared` also breaks the cycle through
        // the sink, which holds `shared`.
        let upstream = lock(&s.upstream).take();
        if let Some(Upstream::Console(session)) = &upstream {
            // Release everything before saying goodbye.
            let _ = session.set_controller_state(&ControllerState::idle());
            session.stop();
        }
        let threads = [self.sdl.take(), self.ping.take()];
        let decode = self.decode.take();
        // chiaki says goodbye to the console and joins its threads, the
        // gateway link says goodbye and joins its own; that can take a
        // second, so not on the app's thread.
        std::thread::spawn(move || {
            for t in threads.into_iter().flatten() {
                let _ = t.join();
            }
            let started = Instant::now();
            match upstream {
                Some(Upstream::Gateway(g)) => g.close(),
                other => drop(other),
            }
            log::debug!("session closed in {:?}", started.elapsed());
            // The sink held the decoder's queue; it ends now.
            if let Some(d) = decode {
                let _ = d.join();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against the real console paired on this computer:
    /// `cargo test -- --ignored live_stream`. Plays its sound for a moment.
    #[test]
    #[ignore = "needs a paired console that is on"]
    fn live_stream_logs_in_and_decodes() {
        let _ = env_logger::builder().is_test(true).try_init();
        let saved = consoles::store::list().unwrap();
        let saved = saved.first().expect("pair a console first");
        let addr = saved.addr.clone().expect("paired at an address");
        let route = consoles::route::to(&addr).unwrap();
        let reach = Reach {
            path: if route.via == consoles::route::Via::Lan {
                Path::Lan
            } else {
                Path::Tailscale
            },
            mtu: route.chiaki_mtu(),
        };
        let req = StreamRequest {
            mac: saved.host.mac_hex(),
            addr,
            quality: Quality::default(),
            jitter_cap: Duration::from_millis(50),
            protection: gwproto::api::Protection::Adaptive,
            synthesis: SynthMode::Conceal,
            display_hz: 60,
            surface: None,
            via: None,
        };
        let stream = LiveStream::start(req, reach, Arc::new(Log::new())).unwrap();
        let start = Instant::now();
        let mut seen = Vec::new();
        while start.elapsed() < std::time::Duration::from_secs(8) {
            std::thread::sleep(std::time::Duration::from_millis(100));
            seen.extend(stream.events());
            if seen.iter().any(|e| matches!(e, StreamEvent::Ended(_))) {
                break;
            }
        }
        let stats = stream.stats();
        let audio = lock(&stream.shared.audio_spec).is_some();
        let speakers = lock(&stream.shared.audio).is_some();
        drop(stream);
        eprintln!(
            "events {seen:?}\nstats {stats:?}\naudio header {audio}, speakers open {speakers}"
        );
        assert!(seen.contains(&StreamEvent::Connected), "{seen:?}");
        assert!(seen.contains(&StreamEvent::FirstFrame), "{seen:?}");
        assert!(
            !seen.iter().any(|e| matches!(e, StreamEvent::Ended(_))),
            "{seen:?}"
        );
        assert!(stats.width > 0 && stats.height > 0, "{stats:?}");
        assert!(audio);
    }

    #[test]
    fn the_frame_counter_keeps_counting_across_the_wrap() {
        let mut c = FrameCounter::default();
        let first = c.next(65_534);
        assert_eq!(c.next(65_535), first + 1);
        assert_eq!(c.next(0), first + 2);
        // Lost frames take their numbers.
        assert_eq!(c.next(3), first + 5);
        // A frame from just before, out of order.
        assert_eq!(c.next(2), first + 4);
    }
}
