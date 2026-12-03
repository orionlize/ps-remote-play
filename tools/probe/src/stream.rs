// SPDX-License-Identifier: AGPL-3.0-only
//! `probe stream`: one Remote Play session, recording when each video frame
//! arrives, optionally dumping the elementary stream and tapping buttons.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chiaki::Log;
use chiaki::controller::{Button, ControllerState};
use chiaki::session::{
    AudioHeader, Codec, Event, Handler, QuitReason, Session, SessionConfig, VideoProfile,
    VideoSample,
};

use crate::console::{self, ConsoleArgs};
use crate::sigint;
use gwproto::annexb;

#[derive(clap::Args)]
pub struct StreamArgs {
    #[command(flatten)]
    console: ConsoleArgs,
    /// Seconds to stream once connected.
    #[arg(long, default_value_t = 10.0)]
    seconds: f64,
    /// Vertical resolution: 360, 540, 720 or 1080.
    #[arg(long, default_value_t = 1080)]
    resolution: u32,
    /// 30 or 60.
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// kbit/s. Default: chiaki-ng's preset for the resolution.
    #[arg(long)]
    bitrate: Option<u32>,
    #[arg(long, value_enum, default_value_t = CodecArg::H265)]
    codec: CodecArg,
    /// Don't let the console pick a lower profile than asked for.
    #[arg(long)]
    no_downgrade: bool,
    /// Ask for an IDR frame whenever FEC cannot rebuild a frame.
    #[arg(long)]
    idr_on_fec_failure: bool,
    /// Write the video elementary stream (Annex B; play with ffplay).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Write one CSV row per video sample: arrival time, size, kind, loss.
    #[arg(long)]
    timing: Option<PathBuf>,
    /// Buttons to tap once connected, comma separated: cross, circle, square,
    /// triangle, up, down, left, right, l1, r1, l3, r3, options, create,
    /// touchpad, ps.
    #[arg(long, value_delimiter = ',', value_parser = parse_button)]
    tap: Vec<Button>,
    /// Wake the console first if it is in rest mode.
    #[arg(long)]
    wake: bool,
    /// The console user's 4-digit login passcode, if the console asks for
    /// one. Defaults to the one the client remembered with the pairing.
    #[arg(long)]
    login_pin: Option<String>,
    /// MTU (whole IP packets): "auto" takes the route's interface MTU when it
    /// is below 1454 (a tunnel) and lets chiaki search otherwise; "search"
    /// always lets chiaki search; or a number.
    #[arg(long, default_value = "auto", value_parser = parse_mtu)]
    mtu: MtuArg,
    /// SO_RCVBUF for the stream socket, in KiB. Default: chiaki's 100 KiB.
    #[arg(long)]
    recv_buffer_kib: Option<u32>,
}

#[derive(Clone, Copy)]
enum MtuArg {
    Auto,
    Search,
    Fixed(u32),
}

fn parse_mtu(s: &str) -> Result<MtuArg, String> {
    match s {
        "auto" => Ok(MtuArg::Auto),
        "search" => Ok(MtuArg::Search),
        n => match n.parse() {
            Ok(m) if (576..=1500).contains(&m) => Ok(MtuArg::Fixed(m)),
            _ => Err("auto, search, or a number from 576 to 1500".into()),
        },
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum CodecArg {
    H264,
    H265,
    #[value(name = "h265-hdr")]
    H265Hdr,
}

impl From<CodecArg> for Codec {
    fn from(c: CodecArg) -> Codec {
        match c {
            CodecArg::H264 => Codec::H264,
            CodecArg::H265 => Codec::H265,
            CodecArg::H265Hdr => Codec::H265Hdr,
        }
    }
}

fn parse_button(name: &str) -> Result<Button, String> {
    Button::from_name(name.trim()).ok_or_else(|| {
        let names: Vec<_> = Button::ALL.iter().map(|b| b.name()).collect();
        format!("unknown button {name:?}; one of {}", names.join(", "))
    })
}

/// Give up if the stream is not up by then.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for the session to end after asking it to stop.
const QUIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Taps start this long after connecting, so the first frames show the
/// screen before any input.
const TAP_DELAY: Duration = Duration::from_secs(2);
const TAP_HOLD: Duration = Duration::from_millis(100);
const TAP_GAP: Duration = Duration::from_secs(1);

enum Msg {
    Event(Event),
    Video {
        at: Instant,
        data: Vec<u8>,
        frames_lost: i32,
        recovered: bool,
    },
    AudioHeader(AudioHeader),
    Audio,
}

/// Hands everything to the main thread; the arrival time is taken first
/// thing in the callback.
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
            frames_lost: sample.frames_lost,
            recovered: sample.recovered,
        });
        true
    }

    fn audio_header(&mut self, header: AudioHeader) {
        let _ = self.0.send(Msg::AudioHeader(header));
    }

    fn audio_frame(&mut self, _opus: &[u8]) {
        let _ = self.0.send(Msg::Audio);
    }
}

pub fn run(args: StreamArgs) -> Result<()> {
    let log = Arc::new(Log::new());
    let target = console::resolve(&args.console, &log)?;
    sigint::install();
    if args.wake {
        let took = console::wake(&target, &log, Duration::from_secs(30))?;
        if !took.is_zero() {
            println!("console woke up after {} ms", took.as_millis());
        }
    }

    let codec = Codec::from(args.codec);
    let mut video = VideoProfile::preset(args.resolution, args.fps, codec)
        .context("--resolution must be 360, 540, 720 or 1080 and --fps 30 or 60")?;
    if let Some(bitrate) = args.bitrate {
        video.bitrate_kbps = bitrate;
    }
    let login_pin = args
        .login_pin
        .clone()
        .or_else(|| target.saved.login_pin.clone());
    let mut config = SessionConfig::new(target.addr.clone(), target.saved.host.clone(), video);
    config.auto_downgrade = !args.no_downgrade;
    config.idr_on_fec_failure = args.idr_on_fec_failure;
    config.recv_buffer = args.recv_buffer_kib.map(|k| k.saturating_mul(1024));
    let route = consoles::route::to(&target.addr);
    match &route {
        Ok(r) => println!(
            "route     {:?} via {} ({}), interface MTU {}",
            r.via,
            r.iface,
            r.local,
            r.mtu.map_or("?".into(), |m| m.to_string())
        ),
        Err(e) => println!("route     unknown: {e}"),
    }
    config.mtu = match args.mtu {
        MtuArg::Auto => route.as_ref().ok().and_then(|r| r.chiaki_mtu()),
        MtuArg::Search => None,
        MtuArg::Fixed(m) => Some(m),
    };
    println!(
        "mtu       {}",
        config
            .mtu
            .map_or("searched by chiaki".into(), |m| format!("{m} (preset)"))
    );
    let seconds = Duration::try_from_secs_f64(args.seconds).context("invalid --seconds")?;

    let mut out = args.out.as_deref().map(create).transpose()?;
    let mut timing = args.timing.as_deref().map(create).transpose()?;
    if let Some(t) = timing.as_mut() {
        writeln!(t, "sample,t_us,bytes,kind,frames_lost,recovered")?;
    }

    let (tx, rx) = mpsc::channel();
    let mut session =
        Session::new(&config, log, Box::new(Forward(tx))).context("setting up the session")?;
    println!(
        "connecting to {} ({:?}): {}x{}@{} {:?} {} kbit/s",
        target.addr,
        target.saved.host.server_nickname,
        video.width,
        video.height,
        video.max_fps,
        codec,
        video.bitrate_kbps
    );
    let t0 = Instant::now();
    session.start().context("starting the session")?;

    let mut rec = Recorder::new(
        t0,
        if codec.is_hevc() {
            annexb::Codec::Hevc
        } else {
            annexb::Codec::H264
        },
    );
    let mut connected_at = None;
    let mut stop_at: Option<Instant> = None;
    let mut stopping: Option<(Instant, &str)> = None;
    let mut taps: VecDeque<(Instant, Button, bool)> = VecDeque::new();
    let mut controller = ControllerState::idle();
    let mut pin_tries = 0;
    let mut quit: Option<(QuitReason, Option<String>)> = None;

    loop {
        let now = Instant::now();
        match stopping {
            None => {
                let why = if sigint::interrupted() {
                    Some("interrupted")
                } else if stop_at.is_some_and(|t| now >= t) {
                    Some("time is up")
                } else if connected_at.is_none() && now >= t0 + CONNECT_TIMEOUT {
                    Some("not connected in time")
                } else {
                    None
                };
                if let Some(why) = why {
                    log::info!("stopping: {why}");
                    session.stop();
                    stopping = Some((now, why));
                }
            }
            Some((since, _)) if now >= since + QUIT_TIMEOUT => {
                log::warn!("session did not end within {QUIT_TIMEOUT:?} of stopping");
                break;
            }
            Some(_) => {}
        }

        while let Some(&(at, button, pressed)) = taps.front() {
            if at > now || stopping.is_some() {
                break;
            }
            taps.pop_front();
            controller.set_button(button, pressed);
            session
                .set_controller_state(&controller)
                .context("sending controller state")?;
            if pressed {
                println!("[{:>6} ms] tap {}", t0.elapsed().as_millis(), button.name());
            }
        }

        // Once stopping, only the Quit event matters (and stop_at is past).
        let next = match stopping {
            None => [taps.front().map(|t| t.0), stop_at]
                .into_iter()
                .flatten()
                .min(),
            Some(_) => None,
        };
        let wait = next
            .map_or(Duration::MAX, |t| t.saturating_duration_since(now))
            .min(Duration::from_millis(100));
        let msg = match rx.recv_timeout(wait) {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match msg {
            Msg::Event(Event::Connected) => {
                let at = Instant::now();
                connected_at = Some(at);
                println!("[{:>6} ms] connected", t0.elapsed().as_millis());
                session
                    .set_controller_state(&controller)
                    .context("sending controller state")?;
                stop_at = Some(at + seconds);
                for (i, &button) in args.tap.iter().enumerate() {
                    let press = at + TAP_DELAY + (TAP_HOLD + TAP_GAP) * i as u32;
                    taps.push_back((press, button, true));
                    taps.push_back((press + TAP_HOLD, button, false));
                }
            }
            Msg::Event(Event::LoginPinRequest { pin_incorrect }) => match &login_pin {
                Some(pin) if !pin_incorrect && pin_tries == 0 => {
                    pin_tries += 1;
                    session
                        .set_login_pin(pin)
                        .context("sending the login PIN")?;
                }
                Some(_) => {
                    eprintln!("the console rejected the login passcode");
                    session.stop();
                    stopping.get_or_insert((Instant::now(), "login PIN rejected"));
                }
                None => {
                    eprintln!("the console asks for its user's login passcode; pass --login-pin");
                    session.stop();
                    stopping.get_or_insert((Instant::now(), "login PIN needed"));
                }
            },
            Msg::Event(Event::Quit { reason, message }) => {
                quit = Some((reason, message));
                break;
            }
            Msg::Event(Event::VideoFecFailure { .. }) => rec.fec_failures += 1,
            Msg::Event(Event::NicknameReceived(name)) => log::info!("console nickname: {name}"),
            Msg::Event(other) => log::debug!("event {other:?}"),
            Msg::Video {
                at,
                data,
                frames_lost,
                recovered,
            } => {
                rec.video(at, &data, frames_lost, recovered, timing.as_mut())?;
                if let Some(out) = out.as_mut() {
                    out.write_all(&data)?;
                }
            }
            Msg::AudioHeader(header) => rec.audio_header = Some(header),
            Msg::Audio => rec.audio_frames += 1,
        }
    }
    drop(session); // stops and joins chiaki's threads
    for msg in rx.try_iter() {
        if let Msg::Video {
            at,
            data,
            frames_lost,
            recovered,
        } = msg
        {
            rec.video(at, &data, frames_lost, recovered, timing.as_mut())?;
            if let Some(out) = out.as_mut() {
                out.write_all(&data)?;
            }
        }
    }
    for file in [out.as_mut(), timing.as_mut()].into_iter().flatten() {
        file.flush()?;
    }

    rec.report(connected_at);
    for (flag, path) in [("video", &args.out), ("timing", &args.timing)] {
        if let Some(path) = path {
            println!("{flag:<9} {}", path.display());
        }
    }
    match quit {
        Some((reason, message)) => {
            let detail = message.map(|m| format!(" ({m})")).unwrap_or_default();
            println!("{:<9} {reason}{detail}", "quit");
            // Our own stop ends with STOPPED, which is not an error.
            if reason.is_error() {
                bail!("session ended with an error: {reason}{detail}");
            }
        }
        None => println!("{:<9} (no quit event)", "quit"),
    }
    if connected_at.is_none() {
        bail!("never connected");
    }
    Ok(())
}

fn create(path: &Path) -> Result<BufWriter<File>> {
    Ok(BufWriter::new(
        File::create(path).with_context(|| format!("creating {}", path.display()))?,
    ))
}

struct Recorder {
    t0: Instant,
    codec: Option<annexb::Codec>,
    fallback_codec: annexb::Codec,
    samples: u64,
    headers: u64,
    frames: u64,
    keyframes: u64,
    bytes: u64,
    max_frame: usize,
    first_frame: Option<(Instant, bool)>,
    last_frame: Option<Instant>,
    intervals_us: Vec<u64>,
    frames_lost: u64,
    loss_events: u64,
    recovered: u64,
    fec_failures: u64,
    audio_header: Option<AudioHeader>,
    audio_frames: u64,
}

impl Recorder {
    fn new(t0: Instant, fallback_codec: annexb::Codec) -> Self {
        Recorder {
            t0,
            codec: None,
            fallback_codec,
            samples: 0,
            headers: 0,
            frames: 0,
            keyframes: 0,
            bytes: 0,
            max_frame: 0,
            first_frame: None,
            last_frame: None,
            intervals_us: Vec::new(),
            frames_lost: 0,
            loss_events: 0,
            recovered: 0,
            fec_failures: 0,
            audio_header: None,
            audio_frames: 0,
        }
    }

    fn video(
        &mut self,
        at: Instant,
        data: &[u8],
        frames_lost: i32,
        recovered: bool,
        timing: Option<&mut BufWriter<File>>,
    ) -> Result<()> {
        if self.codec.is_none() {
            self.codec = annexb::Codec::sniff(data);
        }
        let nal = annexb::summarize(data, self.codec.unwrap_or(self.fallback_codec));
        let kind = match (nal.vcl, nal.keyframe) {
            (false, _) => "header",
            (true, true) => "key",
            (true, false) => "frame",
        };
        if nal.vcl {
            self.frames += 1;
            self.bytes += data.len() as u64;
            self.max_frame = self.max_frame.max(data.len());
            self.keyframes += u64::from(nal.keyframe);
            if let Some(prev) = self.last_frame {
                self.intervals_us
                    .push(at.saturating_duration_since(prev).as_micros() as u64);
            }
            self.last_frame = Some(at);
            self.first_frame.get_or_insert((at, nal.keyframe));
        } else {
            self.headers += 1;
        }
        if frames_lost > 0 {
            self.frames_lost += frames_lost as u64;
            self.loss_events += 1;
        }
        self.recovered += u64::from(recovered);
        if let Some(t) = timing {
            writeln!(
                t,
                "{},{},{},{kind},{frames_lost},{}",
                self.samples,
                at.saturating_duration_since(self.t0).as_micros(),
                data.len(),
                u8::from(recovered)
            )?;
        }
        self.samples += 1;
        Ok(())
    }

    fn report(&self, connected_at: Option<Instant>) {
        println!();
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        match connected_at {
            Some(c) => println!("{:<9} {:.0} ms after start", "connected", ms(c - self.t0)),
            None => println!("{:<9} no", "connected"),
        }
        if let (Some(c), Some((first, key))) = (connected_at, self.first_frame) {
            println!(
                "{:<9} {:.0} ms after connecting ({})",
                "1st frame",
                ms(first.saturating_duration_since(c)),
                if key { "keyframe" } else { "not a keyframe" }
            );
        }
        if self.frames == 0 {
            println!("{:<9} none", "video");
        } else {
            self.report_video();
        }
        match self.audio_header {
            Some(h) => println!(
                "{:<9} {} ch, {} Hz, {} samples/frame, {} frames",
                "audio", h.channels, h.rate, h.frame_size, self.audio_frames
            ),
            None => println!("{:<9} none", "audio"),
        }
    }

    fn report_video(&self) {
        let codec = match self.codec {
            Some(annexb::Codec::H264) => "H.264",
            Some(annexb::Codec::Hevc) => "HEVC",
            None => "unknown codec",
        };
        let span = match (self.first_frame, self.last_frame) {
            (Some((first, _)), Some(last)) => last.saturating_duration_since(first),
            _ => Duration::ZERO,
        };
        let secs = span.as_secs_f64();
        let (fps, mbps) = if secs > 0.0 {
            (
                (self.frames.saturating_sub(1)) as f64 / secs,
                self.bytes as f64 * 8.0 / secs / 1e6,
            )
        } else {
            (0.0, 0.0)
        };
        println!(
            "{:<9} {codec}, {} frames in {secs:.1} s = {fps:.1} fps, {mbps:.1} Mbit/s, {} keyframes, \
             {} headers, largest frame {} KiB",
            "video",
            self.frames,
            self.keyframes,
            self.headers,
            self.max_frame / 1024
        );
        println!(
            "{:<9} {} frames lost in {} gaps, {} frames rebuilt by FEC, {} FEC failure events",
            "loss", self.frames_lost, self.loss_events, self.recovered, self.fec_failures
        );
        if !self.intervals_us.is_empty() {
            let mut sorted = self.intervals_us.clone();
            sorted.sort_unstable();
            let pct = |p: f64| {
                let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
                sorted[rank.clamp(1, sorted.len()) - 1] as f64 / 1e3
            };
            println!(
                "{:<9} p50 {:.1}  p95 {:.1}  p99 {:.1}  max {:.1} ms (frame arrival gaps)",
                "interval",
                pct(50.0),
                pct(95.0),
                pct(99.0),
                pct(100.0)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEVC_HEADER: [u8; 18] = [
        0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x42, 0x01, 0, 0, 0, 1, 0x44, 0x01,
    ];
    const HEVC_IDR: [u8; 7] = [0, 0, 0, 1, 0x26, 0x01, 0xaf];
    const HEVC_TRAIL: [u8; 7] = [0, 0, 0, 1, 0x02, 0x01, 0xd0];

    #[test]
    fn recorder_classifies_and_times_samples() {
        let t0 = Instant::now();
        let mut rec = Recorder::new(t0, annexb::Codec::H264); // sniffing must win
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        rec.video(at(100), &HEVC_HEADER, 0, false, None).unwrap();
        rec.video(at(100), &HEVC_IDR, 0, false, None).unwrap();
        rec.video(at(117), &HEVC_TRAIL, 0, true, None).unwrap();
        rec.video(at(167), &HEVC_TRAIL, 2, false, None).unwrap();

        assert_eq!(rec.codec, Some(annexb::Codec::Hevc));
        assert_eq!(
            (rec.samples, rec.headers, rec.frames, rec.keyframes),
            (4, 1, 3, 1)
        );
        assert_eq!((rec.frames_lost, rec.loss_events, rec.recovered), (2, 1, 1));
        assert_eq!(rec.intervals_us, [17_000, 50_000]);
        assert_eq!(rec.first_frame, Some((at(100), true)));
        assert_eq!(rec.bytes, (HEVC_IDR.len() + 2 * HEVC_TRAIL.len()) as u64);
    }
}
