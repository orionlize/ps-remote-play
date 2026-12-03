// SPDX-License-Identifier: AGPL-3.0-only
//! `probe m0`: the M0 experiments that need a real console (docs/m0.md,
//! items 2–6). Each one opens a session, does something to it (presses
//! buttons, cuts the uplink, fakes loss in the congestion reports, reports a
//! frame corrupt), records every video frame, and prints what the console
//! did. Whether the picture moved is read from the recorded stream with
//! ffmpeg's scene-change score, so no decoder is linked in here.
//!
//! Everything happens on the console's home screen: the d-pad moves the
//! selection along the row of games, which changes the picture a lot.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chiaki::Log;
use chiaki::bitstream::{Bitstream, SliceType};
use chiaki::controller::{Button, ControllerState};
use chiaki::session::{
    Codec, Event, Handler, QuitReason, Session, SessionConfig, VideoProfile, VideoSample,
};
use chiaki::testhooks;
use gwproto::annexb;

use crate::console::{self, ConsoleArgs};
use crate::sigint;

#[derive(clap::Subcommand)]
pub enum M0 {
    /// Item 2: from a d-pad press to the first frame that shows it.
    Latency(LatencyArgs),
    /// Item 3: does the console keep a held button through an uplink cut?
    Hold(Common),
    /// Item 4: uplink cuts of growing length, until the console ends the
    /// session.
    Cut(CutArgs),
    /// Item 4: a session left without input, to see what ends it.
    Idle(IdleArgs),
    /// Item 5: fake loss in the congestion reports; what the console does to
    /// its bitrate and resolution.
    Congestion(CongestionArgs),
    /// Item 6: report frames corrupt, ask for keyframes; how the console
    /// recovers and how long it takes.
    Corrupt(CorruptArgs),
}

#[derive(clap::Args)]
pub struct Common {
    #[command(flatten)]
    console: ConsoleArgs,
    /// Where the recorded stream and the per-frame CSV go.
    #[arg(long, default_value = ".")]
    out_dir: PathBuf,
    /// Vertical resolution: 360, 540, 720 or 1080.
    #[arg(long, default_value_t = 1080)]
    resolution: u32,
    #[arg(long, default_value_t = 60)]
    fps: u32,
}

#[derive(clap::Args)]
pub struct LatencyArgs {
    #[command(flatten)]
    common: Common,
    #[arg(long, default_value_t = 12)]
    presses: u32,
}

#[derive(clap::Args)]
pub struct CutArgs {
    #[command(flatten)]
    common: Common,
    /// Cut lengths in seconds, tried in turn until one ends the session.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "2,5,10,15,20,25,30,40,60"
    )]
    seconds: Vec<f64>,
}

#[derive(clap::Args)]
pub struct IdleArgs {
    #[command(flatten)]
    common: Common,
    #[arg(long, default_value_t = 70.0)]
    minutes: f64,
    /// What the LaunchSpec asks for as afkTimeout (chiaki-ng sends 100).
    #[arg(long, default_value_t = 100)]
    afk: u32,
    /// What the LaunchSpec asks for as afkTimeoutDisconnect (chiaki-ng
    /// sends 100).
    #[arg(long, default_value_t = 100)]
    afk_disconnect: u32,
}

#[derive(clap::Args)]
pub struct CongestionArgs {
    #[command(flatten)]
    common: Common,
    /// Reported loss per phase, as a share; each phase lasts --phase seconds
    /// (the last one, back at the real figures, a bit longer).
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "0,0.02,0.05,0.1,0.2,0.4,0"
    )]
    loss: Vec<f64>,
    #[arg(long, default_value_t = 15.0)]
    phase: f64,
}

#[derive(clap::Args)]
pub struct CorruptArgs {
    #[command(flatten)]
    common: Common,
    #[arg(long, default_value_t = 10)]
    reports: u32,
    #[arg(long, default_value_t = 5)]
    keyframes: u32,
}

pub fn run(m0: M0) -> Result<()> {
    sigint::install();
    capture::enable();
    match m0 {
        M0::Latency(a) => latency(a),
        M0::Hold(c) => hold(c),
        M0::Cut(a) => cut(a),
        M0::Idle(a) => idle(a),
        M0::Congestion(a) => congestion(a),
        M0::Corrupt(a) => corrupt(a),
    }
}

// --- Capturing chiaki's log -----------------------------------------------

/// chiaki logs some of what the console says and nothing else reports:
/// connection quality (VERBOSE), the stream info, profile switches,
/// disconnects. The logger keeps those lines, with when they came.
pub mod capture {
    use super::*;

    static LINES: Mutex<Vec<(Instant, String)>> = Mutex::new(Vec::new());
    static ON: OnceLock<()> = OnceLock::new();

    const KEEP: [&str; 6] = [
        "connection quality",
        "stream info",
        "Switched to profile",
        "isconnect",
        "corrupt frame",
        "IDR",
    ];

    pub struct Logger(pub env_logger::Logger);

    impl log::Log for Logger {
        fn enabled(&self, m: &log::Metadata) -> bool {
            (ON.get().is_some() && m.target() == "chiaki") || self.0.enabled(m)
        }

        fn log(&self, r: &log::Record) {
            if ON.get().is_some() && r.target() == "chiaki" {
                let text = r.args().to_string();
                if KEEP.iter().any(|k| text.contains(k)) {
                    LINES
                        .lock()
                        .unwrap()
                        .push((Instant::now(), text.trim_end().to_owned()));
                }
            }
            if self.0.matches(r) {
                self.0.log(r);
            }
        }

        fn flush(&self) {
            self.0.flush();
        }
    }

    /// From now on chiaki formats its VERBOSE lines too (`Log::new` reads
    /// the level), and they are kept; printing still follows RUST_LOG.
    pub fn enable() {
        let _ = ON.set(());
        if log::max_level() < log::LevelFilter::Debug {
            log::set_max_level(log::LevelFilter::Debug);
        }
    }

    pub fn take() -> Vec<(Instant, String)> {
        std::mem::take(&mut *LINES.lock().unwrap())
    }
}

// --- One session under test -------------------------------------------------

enum Msg {
    Event(Event),
    Video {
        at: Instant,
        data: Vec<u8>,
        index: u16,
    },
}

struct Forward(Sender<Msg>);

impl Handler for Forward {
    fn event(&mut self, event: Event) {
        let _ = self.0.send(Msg::Event(event));
    }

    fn video(&mut self, sample: VideoSample<'_>) -> bool {
        let at = Instant::now();
        let _ = self.0.send(Msg::Video {
            at,
            data: sample.data.to_vec(),
            index: sample.frame_index,
        });
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Key,
    Inter,
}

#[derive(Clone, Copy, Debug)]
struct Frame {
    at: Instant,
    index: u16,
    bytes: usize,
    kind: Kind,
    /// The frame a P-frame predicts from, when its slice header says.
    reference: Option<u16>,
}

/// `a` comes before `b`, on the console's wrapping 16-bit counter.
fn before(a: u16, b: u16) -> bool {
    (b.wrapping_sub(a) as i16) > 0
}

struct Lab {
    session: Session,
    rx: Receiver<Msg>,
    /// When the console said it was connected.
    t0: Instant,
    addr: String,
    frames: Vec<Frame>,
    /// Parameter sets: one at the start, one per profile switch.
    headers: Vec<Instant>,
    quit: Option<(Instant, QuitReason, Option<String>)>,
    pad: ControllerState,
    dump: BufWriter<File>,
    dump_path: PathBuf,
    codec: annexb::Codec,
    bits: Bitstream,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(40);

impl Lab {
    fn open(c: &Common, name: &str) -> Result<Lab> {
        let log = Arc::new(Log::new());
        let target = console::resolve(&c.console, &log)?;
        let woke = console::wake(&target, &log, Duration::from_secs(40))?;
        if !woke.is_zero() {
            println!("console woke up after {} ms", woke.as_millis());
            // The home screen takes a moment after "ready".
            std::thread::sleep(Duration::from_secs(5));
        }
        let video = VideoProfile::preset(c.resolution, c.fps, Codec::H265)
            .context("--resolution must be 360, 540, 720 or 1080 and --fps 30 or 60")?;
        let mut config = SessionConfig::new(target.addr.clone(), target.saved.host.clone(), video);
        config.mtu = consoles::route::to(&target.addr)
            .ok()
            .and_then(|r| r.chiaki_mtu());
        std::fs::create_dir_all(&c.out_dir)?;
        let dump_path = c.out_dir.join(format!("{name}.h265"));
        let dump = BufWriter::new(
            File::create(&dump_path)
                .with_context(|| format!("creating {}", dump_path.display()))?,
        );
        let (tx, rx) = mpsc::channel();
        let mut session = Session::new(&config, log.clone(), Box::new(Forward(tx)))
            .context("setting up the session")?;
        println!(
            "connecting to {} ({}): {}x{}@{} HEVC {} kbit/s",
            target.addr,
            target.saved.host.server_nickname,
            video.width,
            video.height,
            video.max_fps,
            video.bitrate_kbps
        );
        let started = Instant::now();
        session.start().context("starting the session")?;
        let mut lab = Lab {
            session,
            rx,
            t0: started,
            addr: target.addr.clone(),
            frames: Vec::new(),
            headers: Vec::new(),
            quit: None,
            pad: ControllerState::idle(),
            dump,
            dump_path,
            codec: annexb::Codec::Hevc,
            bits: Bitstream::new(Codec::H265, log),
        };
        let pin = target.saved.login_pin.clone();
        let mut connected = None;
        while connected.is_none() || lab.frames.is_empty() {
            if started.elapsed() > CONNECT_TIMEOUT {
                bail!("no picture within {CONNECT_TIMEOUT:?}");
            }
            if sigint::interrupted() {
                bail!("interrupted");
            }
            let msg = match lab.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => bail!("the session went away"),
            };
            match msg {
                Msg::Event(Event::Connected) => connected = Some(Instant::now()),
                Msg::Event(Event::LoginPinRequest { pin_incorrect }) => match (&pin, pin_incorrect)
                {
                    (Some(p), false) => lab.session.set_login_pin(p)?,
                    (Some(_), true) => {
                        bail!("the console turned down the remembered login passcode")
                    }
                    (None, _) => bail!(
                        "the console asks for its user's login passcode; connect once with the \
                         client and let it remember the passcode"
                    ),
                },
                Msg::Event(Event::Quit { reason, message }) => {
                    bail!(
                        "the session ended before the picture came: {reason} {}",
                        message.unwrap_or_default()
                    )
                }
                other => lab.take(other),
            }
        }
        lab.t0 = connected.expect("connected");
        println!("connected after {} ms", (lab.t0 - started).as_millis());
        // To the home screen first: the experiments only move the selection
        // with the d-pad, and a game left in front would take those presses.
        // Holding PS goes home and leaves the game running in the background;
        // ○ or ✕ would reach a game in front, so neither is pressed anywhere.
        lab.press(Button::Ps, true);
        lab.wait(Duration::from_millis(1500));
        lab.press(Button::Ps, false);
        lab.wait(Duration::from_millis(2500));
        Ok(lab)
    }

    fn take(&mut self, msg: Msg) {
        match msg {
            Msg::Video { at, data, index } => {
                let _ = self.dump.write_all(&data);
                let nal = annexb::summarize(&data, self.codec);
                if !nal.vcl {
                    self.bits.header(&data);
                    self.headers.push(at);
                    return;
                }
                let (kind, reference) = if nal.keyframe {
                    (Kind::Key, None)
                } else {
                    let reference = self
                        .bits
                        .slice(&data)
                        .filter(|s| s.kind == SliceType::P && s.reference_frame != 0xff)
                        .map(|s| index.wrapping_sub(s.reference_frame as u16).wrapping_sub(1));
                    (Kind::Inter, reference)
                };
                self.frames.push(Frame {
                    at,
                    index,
                    bytes: data.len(),
                    kind,
                    reference,
                });
            }
            Msg::Event(Event::Quit { reason, message }) => {
                self.quit.get_or_insert((Instant::now(), reason, message));
            }
            Msg::Event(_) => {}
        }
    }

    /// Takes in what comes until `until`; false once the session is over.
    fn pump(&mut self, until: Instant) -> bool {
        while self.quit.is_none() {
            let now = Instant::now();
            if now >= until || sigint::interrupted() {
                break;
            }
            match self.rx.recv_timeout(until - now) {
                Ok(msg) => self.take(msg),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.quit.is_none() && !sigint::interrupted()
    }

    fn wait(&mut self, d: Duration) -> bool {
        self.pump(Instant::now() + d)
    }

    fn press(&mut self, b: Button, on: bool) -> Instant {
        self.pad.set_button(b, on);
        let at = Instant::now();
        if let Err(e) = self.session.set_controller_state(&self.pad) {
            log::warn!("sending input: {e}");
        }
        at
    }

    /// Ends the session and the recording.
    fn close(mut self) -> Result<Closed> {
        testhooks::set_uplink_cut(false);
        testhooks::set_fake_loss(0.0);
        self.pad = ControllerState::idle();
        // Only a quit the console chose is of interest; ours is not.
        let console_quit = self.quit.take();
        if console_quit.is_none() {
            let _ = self.session.set_controller_state(&self.pad);
            self.session.stop();
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.quit.is_none() && Instant::now() < deadline {
                match self.rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(m) => self.take(m),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        }
        while let Ok(m) = self.rx.try_recv() {
            self.take(m);
        }
        self.dump.flush()?;
        let Lab {
            session,
            t0,
            addr,
            frames,
            headers,
            dump_path,
            ..
        } = self;
        drop(session);
        Ok(Closed {
            t0,
            addr,
            frames,
            headers,
            quit: console_quit,
            dump_path,
            log: capture::take(),
        })
    }
}

struct Closed {
    t0: Instant,
    addr: String,
    frames: Vec<Frame>,
    headers: Vec<Instant>,
    /// The console (not we) ended it.
    quit: Option<(Instant, QuitReason, Option<String>)>,
    dump_path: PathBuf,
    log: Vec<(Instant, String)>,
}

impl Closed {
    fn ms(&self, at: Instant) -> f64 {
        at.saturating_duration_since(self.t0).as_secs_f64() * 1e3
    }

    /// ffmpeg's scene-change score (0–100) for each recorded frame.
    fn scores(&self) -> Result<Vec<f64>> {
        let scores = scene_scores(&self.dump_path)?;
        if scores.len() != self.frames.len() {
            log::warn!(
                "ffmpeg decoded {} frames of {}; scores may be off by a few",
                scores.len(),
                self.frames.len()
            );
        }
        Ok(scores)
    }

    /// One CSV row per frame, next to the recording.
    fn write_csv(&self, scores: &[f64]) -> Result<PathBuf> {
        let path = self.dump_path.with_extension("csv");
        let mut f = BufWriter::new(File::create(&path)?);
        writeln!(f, "t_ms,index,bytes,kind,reference,score")?;
        for (i, fr) in self.frames.iter().enumerate() {
            writeln!(
                f,
                "{:.1},{},{},{},{},{}",
                self.ms(fr.at),
                fr.index,
                fr.bytes,
                if fr.kind == Kind::Key { "key" } else { "p" },
                fr.reference.map_or(String::new(), |r| r.to_string()),
                scores.get(i).map_or(String::new(), |s| format!("{s:.3}"))
            )?;
        }
        f.flush()?;
        Ok(path)
    }

    fn print_log(&self, filter: &str) {
        for (at, line) in self.log.iter().filter(|(_, l)| l.contains(filter)) {
            println!("  [{:>8.0} ms] {line}", self.ms(*at));
        }
    }

    fn print_quit(&self) {
        match &self.quit {
            Some((at, reason, message)) => println!(
                "the console ended the session at {:.1} s: {reason}{}",
                self.ms(*at) / 1e3,
                message
                    .as_ref()
                    .map(|m| format!(" ({m})"))
                    .unwrap_or_default()
            ),
            None => println!("the session lasted until we ended it"),
        }
    }
}

fn scene_scores(dump: &Path) -> Result<Vec<f64>> {
    let meta = dump.with_extension("scores.txt");
    let filter = format!(
        "scdet=threshold=100,metadata=mode=print:file={}",
        meta.display()
    );
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "hevc",
            "-i",
        ])
        .arg(dump)
        .args(["-vf", &filter, "-f", "null", "-"])
        .status()
        .context("running ffmpeg (needed to tell whether the picture moved)")?;
    if !status.success() {
        bail!("ffmpeg failed on {}", dump.display());
    }
    let text = std::fs::read_to_string(&meta)?;
    let mut scores = Vec::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("lavfi.scd.score=") {
            scores.push(v.trim().parse().unwrap_or(0.0));
        }
    }
    Ok(scores)
}

/// Frames in `[from, to)` by arrival, with their scores.
fn window<'a>(
    frames: &'a [Frame],
    scores: &'a [f64],
    from: Instant,
    to: Instant,
) -> impl Iterator<Item = (&'a Frame, f64)> + 'a {
    frames
        .iter()
        .zip(scores.iter().copied().chain(std::iter::repeat(0.0)))
        .filter(move |(f, _)| f.at >= from && f.at < to)
}

/// A score above the still picture's: the highest score in quiet windows,
/// times three, and at least 0.5.
fn threshold(quiet: impl Iterator<Item = f64>) -> f64 {
    let mut v: Vec<f64> = quiet.collect();
    v.sort_by(|a, b| a.total_cmp(b));
    // The 95th percentile, not the top: the home screen animates now and
    // then on its own, and one such frame must not hide every press.
    let top = v
        .get(v.len() * 95 / 100)
        .or(v.last())
        .copied()
        .unwrap_or(0.0);
    // Half a percent of the picture at least: an encoder settling after a
    // change leaves a few tenths behind.
    (top * 2.0).max(0.5)
}

/// How the picture moved in a window: the frames over the threshold, how
/// many separate bursts of change, and when the last change came.
#[derive(Debug, Default)]
struct Motion {
    frames: usize,
    changed: usize,
    bursts: usize,
    last_change: Option<Duration>,
    /// When each burst began, from the start of the window.
    onsets: Vec<Duration>,
}

fn motion(frames: &[Frame], scores: &[f64], from: Instant, to: Instant, thr: f64) -> Motion {
    let mut m = Motion::default();
    let mut in_burst = false;
    for (f, s) in window(frames, scores, from, to) {
        m.frames += 1;
        if s >= thr {
            m.changed += 1;
            m.last_change = Some(f.at - from);
            if !in_burst {
                m.bursts += 1;
                m.onsets.push(f.at - from);
            }
            in_burst = true;
        } else {
            in_burst = false;
        }
    }
    m
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn median(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

/// The round trip to the console, from the system's ping.
fn ping(addr: &str) -> Option<String> {
    let out = Command::new("ping")
        .args(["-c", "20", "-i", "0.2", "-W", "1", addr])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find(|l| l.contains("min/avg/max"))
        .map(|l| l.trim().to_owned())
}

// --- Item 2: input to picture ------------------------------------------------

fn latency(a: LatencyArgs) -> Result<()> {
    let mut lab = Lab::open(&a.common, "latency")?;
    lab.wait(Duration::from_secs(3));
    let mut presses = Vec::new();
    for i in 0..a.presses {
        let b = if i % 2 == 0 {
            Button::DpadRight
        } else {
            Button::DpadLeft
        };
        let at = lab.press(b, true);
        lab.wait(Duration::from_millis(80));
        lab.press(b, false);
        presses.push(at);
        if !lab.wait(Duration::from_millis(2420)) {
            break;
        }
    }
    let closed = lab.close()?;
    let scores = closed.scores()?;
    let csv = closed.write_csv(&scores)?;
    // Quiet: the second before each press.
    let thr = threshold(presses.iter().flat_map(|&p| {
        window(&closed.frames, &scores, p - Duration::from_millis(900), p).map(|(_, s)| s)
    }));
    println!("\nthreshold {thr:.2} (scene score; the still picture stays below)");
    let mut lat = Vec::new();
    for (i, &p) in presses.iter().enumerate() {
        let first = window(&closed.frames, &scores, p, p + Duration::from_millis(1500))
            .find(|&(_, s)| s >= thr);
        match first {
            Some((f, s)) => {
                let d = ms(f.at - p);
                lat.push(d);
                println!(
                    "press {:>2}: first changed frame {:>6.1} ms after (score {s:.1})",
                    i + 1,
                    d
                );
            }
            None => println!("press {:>2}: no change seen", i + 1),
        }
    }
    let n = lat.len();
    if n == 0 {
        println!("\n0 of {} presses seen", presses.len());
    } else {
        let (min, max) = lat
            .iter()
            .fold((f64::MAX, f64::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        println!(
            "\n{n} of {} presses seen; press to first changed frame: median {:.1} ms, min {min:.1}, max {max:.1}",
            presses.len(),
            median(&mut lat)
        );
    }
    if let Some(p) = ping(&closed.addr) {
        println!("ping to the console: {p}");
    }
    closed.print_quit();
    println!("frames: {}", csv.display());
    Ok(())
}

// --- Item 3: a held button through an uplink cut ----------------------------

fn hold(c: Common) -> Result<()> {
    let mut lab = Lab::open(&c, "hold")?;
    lab.wait(Duration::from_secs(2));
    // Back to the start of the row, so moving right has room.
    let reset = |lab: &mut Lab| {
        lab.press(Button::DpadLeft, true);
        lab.wait(Duration::from_secs(3));
        lab.press(Button::DpadLeft, false);
        lab.wait(Duration::from_millis(1500))
    };
    let watch = Duration::from_millis(2000);
    let mut trials: Vec<(&str, Instant)> = Vec::new();

    // Held for the whole window: how far it goes.
    reset(&mut lab);
    let at = lab.press(Button::DpadRight, true);
    lab.wait(watch);
    lab.press(Button::DpadRight, false);
    trials.push(("held 2 s", at));
    lab.wait(Duration::from_secs(1));

    // A tap: one step.
    reset(&mut lab);
    let at = lab.press(Button::DpadRight, true);
    lab.wait(Duration::from_millis(100));
    lab.press(Button::DpadRight, false);
    trials.push(("tapped 0.1 s", at));
    lab.wait(watch);

    // Pressed, then the uplink goes for the rest of the window; let go
    // after it is back.
    let mut cut_at = Vec::new();
    for name in ["pressed, uplink cut", "pressed, uplink cut (again)"] {
        if !reset(&mut lab) {
            break;
        }
        let at = lab.press(Button::DpadRight, true);
        lab.wait(Duration::from_millis(100));
        testhooks::set_uplink_cut(true);
        let cut = Instant::now();
        lab.pump(at + watch);
        testhooks::set_uplink_cut(false);
        lab.press(Button::DpadRight, false);
        cut_at.push((cut, Instant::now()));
        trials.push((name, at));
        lab.wait(Duration::from_secs(2));
    }
    let closed = lab.close()?;
    let scores = closed.scores()?;
    let csv = closed.write_csv(&scores)?;
    let thr = threshold(trials.iter().flat_map(|&(_, p)| {
        window(&closed.frames, &scores, p - Duration::from_millis(900), p).map(|(_, s)| s)
    }));
    println!(
        "\nthreshold {thr:.2}; each window is {} s from the press",
        watch.as_secs_f64()
    );
    println!(
        "{:<30} {:>7} {:>8} {:>7} {:>12}",
        "trial", "frames", "changed", "bursts", "last change"
    );
    for &(name, at) in &trials {
        let m = motion(&closed.frames, &scores, at, at + watch, thr);
        println!(
            "{name:<30} {:>7} {:>8} {:>7} {:>12}",
            m.frames,
            m.changed,
            m.bursts,
            m.last_change
                .map_or("-".into(), |d| format!("{:.0} ms", ms(d)))
        );
        let onsets: Vec<String> = m.onsets.iter().map(|&d| format!("{:.0}", ms(d))).collect();
        println!(
            "    bursts began at (ms from the press): {}",
            onsets.join(" ")
        );
    }
    let presses: Vec<Instant> = trials.iter().map(|&(_, p)| p).collect();
    for (cut, back) in cut_at {
        let during = window(&closed.frames, &scores, cut, back).count();
        let press = presses
            .iter()
            .rev()
            .find(|&&p| p <= cut)
            .copied()
            .unwrap_or(cut);
        println!(
            "uplink cut from {:.0} to {:.0} ms after the press: {during} frames came in meanwhile",
            ms(cut - press),
            ms(back - press)
        );
    }
    closed.print_quit();
    println!("frames: {}", csv.display());
    Ok(())
}

// --- Item 4: how long the console waits for us ------------------------------

fn cut(a: CutArgs) -> Result<()> {
    let mut lab = Lab::open(&a.common, "cut")?;
    lab.wait(Duration::from_secs(3));
    struct Cut {
        len: Duration,
        start: Instant,
        end: Instant,
    }
    let mut cuts = Vec::new();
    for &secs in &a.seconds {
        let len = Duration::from_secs_f64(secs);
        println!("cutting the uplink for {secs} s");
        testhooks::set_uplink_cut(true);
        let start = Instant::now();
        let alive = lab.pump(start + len);
        testhooks::set_uplink_cut(false);
        cuts.push(Cut {
            len,
            start,
            end: Instant::now(),
        });
        if !alive || !lab.wait(Duration::from_secs(6)) {
            break;
        }
    }
    let closed = lab.close()?;
    println!();
    for c in &cuts {
        let during: Vec<&Frame> = closed
            .frames
            .iter()
            .filter(|f| f.at >= c.start && f.at < c.end)
            .collect();
        let last = during.last().map(|f| f.at - c.start);
        let after = closed.frames.iter().find(|f| f.at >= c.end);
        let ended_here = closed
            .quit
            .as_ref()
            .filter(|(at, _, _)| *at >= c.start && *at < c.end + Duration::from_secs(6));
        println!(
            "cut {:>5.1} s: {:>5} frames during it{}; {}{}",
            c.len.as_secs_f64(),
            during.len(),
            last.map_or(String::new(), |d| format!(
                " (last {:.1} s in)",
                d.as_secs_f64()
            )),
            match after {
                Some(f) => format!("picture back {:.0} ms after", ms(f.at - c.end)),
                None => "no picture after".into(),
            },
            match ended_here {
                Some((at, reason, msg)) => format!(
                    "; the console ended the session {:.1} s after the cut began: {reason}{}",
                    (*at - c.start).as_secs_f64(),
                    msg.as_ref().map(|m| format!(" ({m})")).unwrap_or_default()
                ),
                None => String::new(),
            }
        );
    }
    println!("\nwhat the console said:");
    closed.print_log("stream info");
    closed.print_log("isconnect");
    closed.print_quit();
    Ok(())
}

fn idle(a: IdleArgs) -> Result<()> {
    testhooks::set_afk_timeouts(a.afk, a.afk_disconnect);
    println!(
        "asking for afkTimeout {} and afkTimeoutDisconnect {}",
        a.afk, a.afk_disconnect
    );
    let mut lab = Lab::open(&a.common, "idle")?;
    let total = Duration::from_secs_f64(a.minutes * 60.0);
    let start = Instant::now();
    let mut minute = 0;
    while start.elapsed() < total {
        let next = start + Duration::from_secs(60 * (minute + 1));
        let before = lab.frames.len();
        let alive = lab.pump(next);
        minute += 1;
        println!(
            "[{minute:>3} min] {} frames in the last minute{}",
            lab.frames.len() - before,
            if alive { "" } else { "; session over" }
        );
        if !alive {
            break;
        }
    }
    let closed = lab.close()?;
    println!("\nwhat the console said:");
    closed.print_log("stream info");
    closed.print_log("isconnect");
    closed.print_quit();
    let log = Arc::new(Log::new());
    let target = console::resolve(&a.common.console, &log)?;
    if let Ok(Some(h)) = consoles::discover_one(
        consoles::ipv4_of(&target.addr)?,
        Duration::from_secs(3),
        &log,
    ) {
        println!("console now: {}", console::state_name(h.state));
    }
    Ok(())
}

// --- Item 5: fake congestion --------------------------------------------------

fn congestion(a: CongestionArgs) -> Result<()> {
    let mut lab = Lab::open(&a.common, "congestion")?;
    lab.wait(Duration::from_secs(2));
    let phase = Duration::from_secs_f64(a.phase);
    let mut phases = Vec::new();
    let mut keys_asked = Vec::new();
    // The selection keeps moving, so frames are not all tiny.
    let mut right = true;
    for (i, &loss) in a.loss.iter().enumerate() {
        let len = if i + 1 == a.loss.len() {
            phase + Duration::from_secs(5)
        } else {
            phase
        };
        testhooks::set_fake_loss(loss);
        let start = Instant::now();
        println!(
            "reporting {:.0}% loss for {:.0} s",
            loss * 100.0,
            len.as_secs_f64()
        );
        let mut next_key = start + Duration::from_secs(2);
        let mut next_tap = start;
        let mut alive = true;
        while alive && start.elapsed() < len {
            let now = Instant::now();
            if now >= next_key {
                if let Err(e) = lab.session.request_idr() {
                    log::warn!("asking for a keyframe: {e}");
                }
                keys_asked.push(now);
                next_key = now + Duration::from_secs(3);
            }
            if now >= next_tap {
                let b = if right {
                    Button::DpadRight
                } else {
                    Button::DpadLeft
                };
                right = !right;
                lab.press(b, true);
                lab.wait(Duration::from_millis(80));
                lab.press(b, false);
                next_tap = now + Duration::from_millis(700);
            }
            alive = lab.pump(next_key.min(next_tap).min(start + len));
        }
        phases.push((loss, start, Instant::now()));
        if !alive {
            break;
        }
    }
    testhooks::set_fake_loss(0.0);
    let closed = lab.close()?;
    let quality: Vec<(Instant, Quality)> = closed
        .log
        .iter()
        .filter_map(|(at, l)| Quality::parse(l).map(|q| (*at, q)))
        .collect();
    println!(
        "\n{:>6} {:>9} {:>12} {:>10} {:>10} {:>9} {:>8}",
        "loss", "Mbit/s", "keyframe KiB", "P-frame B", "target", "rtt", "headers"
    );
    for &(loss, from, to) in &phases {
        let secs = (to - from).as_secs_f64();
        let in_phase: Vec<&Frame> = closed
            .frames
            .iter()
            .filter(|f| f.at >= from && f.at < to)
            .collect();
        let bytes: usize = in_phase.iter().map(|f| f.bytes).sum();
        let mut keys: Vec<f64> = in_phase
            .iter()
            .filter(|f| f.kind == Kind::Key)
            .map(|f| f.bytes as f64 / 1024.0)
            .collect();
        let mut ps: Vec<f64> = in_phase
            .iter()
            .filter(|f| f.kind == Kind::Inter)
            .map(|f| f.bytes as f64)
            .collect();
        // The console's figure over the second half, once it has reacted.
        let mid = from + (to - from) / 2;
        let mut targets: Vec<f64> = quality
            .iter()
            .filter(|(at, _)| *at >= mid && *at < to)
            .filter_map(|(_, q)| q.target_bitrate.map(f64::from))
            .collect();
        let mut rtts: Vec<f64> = quality
            .iter()
            .filter(|(at, _)| *at >= from && *at < to)
            .filter_map(|(_, q)| q.rtt)
            .collect();
        let headers = closed
            .headers
            .iter()
            .filter(|&&h| h >= from && h < to)
            .count();
        println!(
            "{:>5.0}% {:>9.2} {:>12} {:>10.0} {:>10} {:>9} {:>8}",
            loss * 100.0,
            bytes as f64 * 8.0 / secs / 1e6,
            if keys.is_empty() {
                "-".into()
            } else {
                format!("{:.0} ({})", median(&mut keys), keys.len())
            },
            median(&mut ps),
            if targets.is_empty() {
                "-".into()
            } else {
                format!("{:.0}", median(&mut targets))
            },
            if rtts.is_empty() {
                "-".into()
            } else {
                format!("{:.4}", median(&mut rtts))
            },
            headers
        );
    }
    println!(
        "\nthe console's connection-quality reports (target_bitrate etc.), first and last per phase:"
    );
    for &(loss, from, to) in &phases {
        let q: Vec<&(Instant, String)> = closed
            .log
            .iter()
            .filter(|(at, l)| *at >= from && *at < to && l.contains("connection quality"))
            .collect();
        if let (Some(first), Some(last)) = (q.first(), q.last()) {
            println!("  {:.0}%: {} reports", loss * 100.0, q.len());
            println!("    [{:>8.0} ms] {}", closed.ms(first.0), first.1);
            println!("    [{:>8.0} ms] {}", closed.ms(last.0), last.1);
        }
    }
    closed.print_log("stream info");
    closed.print_log("Switched to profile");
    closed.print_quit();
    let csv = closed.write_csv(&[])?;
    println!("frames: {}", csv.display());
    let _ = keys_asked;
    Ok(())
}

/// One "connection quality" line from the console, as chiaki logs it.
#[derive(Debug, Default, PartialEq)]
struct Quality {
    target_bitrate: Option<u32>,
    upstream_bitrate: Option<u32>,
    upstream_loss: Option<f64>,
    rtt: Option<f64>,
    loss: Option<u64>,
}

impl Quality {
    fn parse(line: &str) -> Option<Quality> {
        let rest = line.split_once("connection quality:")?.1;
        let mut q = Quality::default();
        for part in rest.split(',') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            match k {
                "target_bitrate" => q.target_bitrate = v.parse().ok(),
                "upstream_bitrate" => q.upstream_bitrate = v.parse().ok(),
                "upstream_loss" => q.upstream_loss = v.parse().ok(),
                "rtt" => q.rtt = v.parse().ok(),
                "loss" => q.loss = v.parse().ok(),
                _ => {}
            }
        }
        Some(q)
    }
}

// --- Item 6: corrupt frames ----------------------------------------------------

fn corrupt(a: CorruptArgs) -> Result<()> {
    let mut lab = Lab::open(&a.common, "corrupt")?;
    lab.wait(Duration::from_secs(3));
    let mut reports: Vec<(u16, Instant)> = Vec::new();
    let mut keys: Vec<Instant> = Vec::new();
    let mut right = true;
    for _ in 0..a.reports {
        // Some motion first, so the frames around the report carry change.
        let b = if right {
            Button::DpadRight
        } else {
            Button::DpadLeft
        };
        right = !right;
        lab.press(b, true);
        lab.wait(Duration::from_millis(80));
        lab.press(b, false);
        lab.wait(Duration::from_millis(150));
        let Some(k) = lab.frames.last().map(|f| f.index) else {
            continue;
        };
        let at = Instant::now();
        if let Err(e) = lab.session.report_lost_frames(k, k) {
            log::warn!("reporting frame {k}: {e}");
        }
        reports.push((k, at));
        if !lab.wait(Duration::from_millis(2500)) {
            break;
        }
    }
    for _ in 0..a.keyframes {
        let at = Instant::now();
        if let Err(e) = lab.session.request_idr() {
            log::warn!("asking for a keyframe: {e}");
        }
        keys.push(at);
        if !lab.wait(Duration::from_millis(2500)) {
            break;
        }
    }
    let closed = lab.close()?;
    let frames = &closed.frames;
    let mut ps: Vec<f64> = frames
        .iter()
        .filter(|f| f.kind == Kind::Inter)
        .map(|f| f.bytes as f64)
        .collect();
    let p_median = median(&mut ps);
    let with_ref = frames.iter().filter(|f| f.reference.is_some()).count();
    let older = frames
        .iter()
        .filter(|f| f.reference.is_some_and(|r| r != f.index.wrapping_sub(1)))
        .count();
    println!(
        "\n{} frames; {} P-frames say which frame they predict from, {} of them not the one just before; \
         median P-frame {:.0} B",
        frames.len(),
        with_ref,
        older,
        p_median
    );
    println!("\nreported corrupt → the console's answer:");
    let mut delays = Vec::new();
    let mut keyframe_answers = 0;
    for &(k, at) in &reports {
        // Frames after the report; the answer is the first that no longer
        // leans on k: a keyframe, or a P-frame predicting from before k.
        let after: Vec<&Frame> = frames
            .iter()
            .filter(|f| f.at > at && before(k, f.index))
            .collect();
        let answer = after
            .iter()
            .position(|f| f.kind == Kind::Key || f.reference.is_some_and(|r| before(r, k)));
        let mut line = String::new();
        write!(line, "frame {k:>5}: ")?;
        match answer {
            Some(i) => {
                let f = after[i];
                let d = ms(f.at - at);
                delays.push(d);
                if f.kind == Kind::Key {
                    keyframe_answers += 1;
                    write!(
                        line,
                        "keyframe {} after {d:.1} ms ({} frames later), {} B",
                        f.index,
                        i + 1,
                        f.bytes
                    )?;
                } else {
                    let back = k.wrapping_sub(f.reference.unwrap_or(k));
                    write!(
                        line,
                        "frame {} predicts from {} ({back} before the reported one) after {d:.1} ms ({} frames later), {} B",
                        f.index,
                        f.reference.unwrap_or(0),
                        i + 1,
                        f.bytes
                    )?;
                }
            }
            None => write!(line, "no answer seen")?,
        }
        println!("  {line}");
    }
    if !delays.is_empty() {
        println!(
            "  {} answers, {} of them keyframes; median {:.1} ms",
            delays.len(),
            keyframe_answers,
            median(&mut delays)
        );
    }
    println!("\nkeyframe asked for → keyframe:");
    let mut kd = Vec::new();
    for &at in &keys {
        match frames.iter().find(|f| f.at > at && f.kind == Kind::Key) {
            Some(f) => {
                kd.push(ms(f.at - at));
                println!(
                    "  after {:.1} ms, {} KiB ({:.0}× a median P-frame)",
                    ms(f.at - at),
                    f.bytes / 1024,
                    f.bytes as f64 / p_median
                );
            }
            None => println!("  none"),
        }
    }
    if !kd.is_empty() {
        println!("  median {:.1} ms", median(&mut kd));
    }
    closed.print_log("corrupt frame");
    closed.print_quit();
    let csv = closed.write_csv(&[])?;
    println!("frames: {}", csv.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_lines_parse() {
        let q = Quality::parse(
            "StreamConnection received connection quality: target_bitrate=15000, upstream_bitrate=0, \
             upstream_loss=0.0000, disable_upstream_audio=0, rtt=0.0042, loss=3",
        )
        .unwrap();
        assert_eq!(q.target_bitrate, Some(15000));
        assert_eq!(q.upstream_loss, Some(0.0));
        assert_eq!(q.rtt, Some(0.0042));
        assert_eq!(q.loss, Some(3));
        assert!(Quality::parse("something else").is_none());
    }

    #[test]
    fn frame_order_wraps() {
        assert!(before(65_535, 0));
        assert!(before(10, 11));
        assert!(!before(11, 10));
    }

    #[test]
    fn motion_counts_bursts() {
        let t = Instant::now();
        let f = |ms: u64| Frame {
            at: t + Duration::from_millis(ms),
            index: ms as u16,
            bytes: 0,
            kind: Kind::Inter,
            reference: None,
        };
        let frames: Vec<Frame> = (0..10).map(|i| f(i * 16)).collect();
        let scores = [0.0, 5.0, 6.0, 0.1, 0.0, 7.0, 0.0, 0.0, 0.0, 0.0];
        let m = motion(&frames, &scores, t, t + Duration::from_secs(1), 1.0);
        assert_eq!((m.frames, m.changed, m.bursts), (10, 3, 2));
        assert_eq!(m.last_change, Some(Duration::from_millis(80)));
        assert_eq!(
            m.onsets,
            [Duration::from_millis(16), Duration::from_millis(80)]
        );
        let quiet = (0..40).map(|i| if i == 7 { 9.0 } else { 0.3 + i as f64 / 1000.0 });
        assert!((threshold(quiet) - 0.678).abs() < 1e-9);
        assert_eq!(threshold([0.01].into_iter()), 0.5);
    }
}
