// SPDX-License-Identifier: AGPL-3.0-only
//! `probe gw-stream`: a stream through the gateway, as a client would get
//! it, with optional made-up network trouble on the way in. Reports how
//! long each step took, what the protocol had to repair, and what a decoder
//! could have used.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chiaki::Log;
use chiaki::bitstream::{RefTracker, Verdict};
use chiaki::controller::Button;
use chiaki::session::Codec;
use gwproto::api::{
    self, ClientMsg, GatewayMsg, PathHint, PowerState, ProfileRequest, Protection, Request,
    Response, StreamRequest,
};
use gwproto::link::{Impair, Link, LinkHandler, LinkState};
use gwproto::video::Frame;
use gwproto::wire::{ByeReason, FRAME_KEY, PadState};

use crate::sigint;

#[derive(clap::Args)]
pub struct GwStreamArgs {
    /// The gateway (host or host:port).
    #[arg(long, default_value = "127.0.0.1")]
    gateway: String,
    /// The console, by MAC. Default: the first paired one the gateway knows.
    #[arg(long)]
    mac: Option<String>,
    /// Seconds to stream once the first frame is in.
    #[arg(long, default_value_t = 10.0)]
    seconds: f64,
    /// 360, 540, 720 or 1080; default: the gateway decides.
    #[arg(long)]
    resolution: Option<u32>,
    #[arg(long)]
    fps: Option<u32>,
    /// kbit/s; default: the gateway decides.
    #[arg(long)]
    bitrate: Option<u32>,
    #[arg(long, value_enum, default_value_t = ProtectionArg::Adaptive)]
    protection: ProtectionArg,
    /// How we reach the gateway, as a client would tell it.
    #[arg(long, value_enum)]
    path: Option<PathArg>,
    /// How long a frame is waited for before it's given up, ms.
    #[arg(long, default_value_t = 60)]
    deadline_ms: u64,
    /// Drop this percentage of incoming datagrams.
    #[arg(long, default_value_t = 0.0)]
    loss: f32,
    /// Delay incoming datagrams this many ms.
    #[arg(long, default_value_t = 0)]
    delay_ms: u64,
    /// And up to this many ms more, at random.
    #[arg(long, default_value_t = 0)]
    jitter_ms: u64,
    /// Write the video (Annex B) as a decoder would get it.
    #[arg(long)]
    out: Option<PathBuf>,
    /// One CSV row per frame: arrival (µs), frame, console index, bytes, verdict.
    #[arg(long)]
    timing: Option<PathBuf>,
    /// Buttons to tap once streaming, comma separated.
    #[arg(long, value_delimiter = ',', value_parser = parse_button)]
    tap: Vec<Button>,
    /// Take the console from another device.
    #[arg(long)]
    takeover: bool,
    /// Leave the session kept on the gateway at the end instead of ending it.
    #[arg(long)]
    keep: bool,
    /// Wake the console through the gateway first.
    #[arg(long)]
    wake: bool,
    /// Switch to a fresh local port this many seconds in, as a network
    /// change would: the gateway has to follow.
    #[arg(long)]
    rebind_after: Option<f64>,
    /// Take the gateway up on a suggested step down (rebuild the session).
    #[arg(long)]
    accept_downgrade: bool,
    /// Device ID to present (takeover is by device).
    #[arg(long, default_value = "probe")]
    device: String,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ProtectionArg {
    Low,
    Adaptive,
    High,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum PathArg {
    Lan,
    Direct,
    PeerRelay,
    Derp,
}

fn parse_button(name: &str) -> Result<Button, String> {
    Button::from_name(name.trim()).ok_or_else(|| format!("unknown button {name:?}"))
}

enum Msg {
    Frame(Instant, Frame),
    Lost(u32, u32),
    Audio,
    Message(Instant, GatewayMsg),
    State(Instant, LinkState),
}

struct Forward(Sender<Msg>);

impl LinkHandler for Forward {
    fn frame(&mut self, frame: Frame) {
        let _ = self.0.send(Msg::Frame(Instant::now(), frame));
    }
    fn lost(&mut self, first: u32, last: u32) {
        let _ = self.0.send(Msg::Lost(first, last));
    }
    fn audio(&mut self, _opus: &[u8]) {
        let _ = self.0.send(Msg::Audio);
    }
    fn message(&mut self, msg: GatewayMsg) {
        let _ = self.0.send(Msg::Message(Instant::now(), msg));
    }
    fn state(&mut self, state: LinkState) {
        let _ = self.0.send(Msg::State(Instant::now(), state));
    }
}

#[derive(Default)]
struct Counts {
    frames: u64,
    keyframes: u64,
    bytes: u64,
    lost_frames: u64,
    decodable: u64,
    rewritten: u64,
    dropped: u64,
    waited_for_key: u64,
    audio: u64,
    intervals_us: Vec<u64>,
    last_at: Option<Instant>,
}

pub fn run(args: GwStreamArgs) -> Result<()> {
    let addr =
        api::resolve(&args.gateway).with_context(|| format!("resolving {}", args.gateway))?;
    let t0 = Instant::now();
    let mac = match &args.mac {
        Some(m) => m.clone(),
        None => {
            let Response::Consoles { consoles } =
                api::call(addr, &Request::Consoles, Duration::from_secs(5))?
            else {
                bail!("unexpected answer to consoles");
            };
            let c = consoles
                .iter()
                .find(|c| c.paired && c.state == PowerState::Ready)
                .or_else(|| consoles.iter().find(|c| c.paired))
                .context("the gateway has no paired console")?;
            println!("console   {} ({}, {:?})", c.name, c.mac, c.state);
            c.mac.clone()
        }
    };
    if args.wake {
        match api::call(
            addr,
            &Request::Wake { mac: mac.clone() },
            Duration::from_secs(40),
        )? {
            Response::Woke { ms } => println!("woke      in {ms} ms"),
            Response::Error { message, .. } => bail!("waking: {message}"),
            other => bail!("unexpected {other:?}"),
        }
    }

    let req = StreamRequest {
        mac: mac.clone(),
        device_id: args.device.clone(),
        device_name: format!("probe ({})", args.device),
        profile: ProfileRequest {
            lines: args.resolution,
            fps: args.fps,
            kbps: args.bitrate,
            codec: None,
        },
        protection: match args.protection {
            ProtectionArg::Low => Protection::Low,
            ProtectionArg::Adaptive => Protection::Adaptive,
            ProtectionArg::High => Protection::High,
        },
        path: args.path.map(|p| match p {
            PathArg::Lan => PathHint::Lan,
            PathArg::Direct => PathHint::Direct,
            PathArg::PeerRelay => PathHint::PeerRelay,
            PathArg::Derp => PathHint::Derp,
        }),
        takeover: args.takeover,
        keep_minutes: None,
    };
    let impair = Impair {
        loss: args.loss / 100.0,
        delay: Duration::from_millis(args.delay_ms),
        jitter: Duration::from_millis(args.jitter_ms),
    };
    let (tx, rx) = mpsc::channel();
    let (link, resumed) = Link::open(
        addr,
        req,
        Duration::from_millis(args.deadline_ms),
        impair,
        Box::new(Forward(tx)),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let opened = Instant::now();
    println!(
        "opened    {} ms ({} session)",
        ms(opened - t0),
        if resumed { "joined a running" } else { "a new" }
    );
    sigint::install();

    let log = Arc::new(Log::new());
    let mut out = args
        .out
        .as_ref()
        .map(|p| File::create(p).map(BufWriter::new))
        .transpose()?;
    let mut timing = args
        .timing
        .as_ref()
        .map(|p| File::create(p).map(BufWriter::new))
        .transpose()?;
    if let Some(t) = timing.as_mut() {
        writeln!(t, "arrival_us,frame,console_index,bytes,verdict")?;
    }
    let mut tracker: Option<RefTracker> = None;
    let mut pending_header: Option<Vec<u8>> = None;
    let mut c = Counts::default();
    let mut up_at = None;
    let mut connected_at = None;
    let mut first_frame: Option<Instant> = None;
    let mut first_decodable: Option<Instant> = None;
    let mut until: Option<Instant> = None;
    let mut last_key_ask: Option<Instant> = None;
    let mut taps = args.tap.clone().into_iter();
    let mut next_tap: Option<Instant> = None;
    let mut ended: Option<String> = None;
    let mut rebind_at: Option<Instant> = None;

    loop {
        if sigint::interrupted() {
            println!("interrupted");
            break;
        }
        let now = Instant::now();
        if until.is_some_and(|u| now >= u) {
            break;
        }
        if let Some(at) = rebind_at
            && now >= at
        {
            rebind_at = None;
            match link.rebind() {
                Ok(()) => println!("rebound   at {} ms (a new local port)", ms(now - t0)),
                Err(e) => println!("rebind failed: {e}"),
            }
        }
        if first_frame.is_none() && now.saturating_duration_since(opened) > Duration::from_secs(40)
        {
            ended = Some("no frames within 40 s".into());
            break;
        }
        // Taps: press for 100 ms, release, next.
        if let Some(at) = next_tap
            && now >= at
        {
            match taps.next() {
                Some(b) => {
                    let i = Button::ALL.iter().position(|&x| x == b).unwrap();
                    link.set_input(PadState {
                        buttons: 1 << i,
                        ..PadState::IDLE
                    });
                    std::thread::sleep(Duration::from_millis(100));
                    link.set_input(PadState::IDLE);
                    println!("tapped    {}", b.name());
                    next_tap = Some(now + Duration::from_millis(600));
                }
                None => next_tap = None,
            }
        }
        let msg = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match msg {
            Msg::State(at, s) => match s {
                LinkState::Up if up_at.is_none() => up_at = Some(at),
                LinkState::Closed(reason) => {
                    ended.get_or_insert_with(|| format!("gateway said {reason:?}"));
                    break;
                }
                LinkState::Interrupted => println!("link      interrupted at {} ms", ms(at - t0)),
                _ => {}
            },
            Msg::Message(at, m) => match m {
                GatewayMsg::Profile(p) => {
                    println!(
                        "profile   {}x{}@{} {:?} {} kbit/s",
                        p.width, p.height, p.fps, p.codec, p.kbps
                    );
                    let codec = match p.codec {
                        api::Codec::H264 => Codec::H264,
                        api::Codec::H265 => Codec::H265,
                        api::Codec::H265Hdr => Codec::H265Hdr,
                    };
                    tracker = Some(RefTracker::new(codec, log.clone()));
                    if let (Some(t), Some(h)) = (tracker.as_mut(), pending_header.take()) {
                        t.header(&h);
                    }
                }
                GatewayMsg::Connected => {
                    connected_at.get_or_insert(at);
                }
                GatewayMsg::CodecHeader { hex } => {
                    let h = api::unhex(&hex).context("bad codec header")?;
                    if let Some(o) = out.as_mut() {
                        o.write_all(&h)?;
                    }
                    match tracker.as_mut() {
                        Some(t) => t.header(&h),
                        None => pending_header = Some(h),
                    }
                }
                GatewayMsg::Ended { reason } => {
                    ended = Some(reason.unwrap_or_else(|| "the console session ended".into()));
                    break;
                }
                GatewayMsg::TakenOver { by } => {
                    ended = Some(format!("taken over by {by}"));
                    break;
                }
                GatewayMsg::SuggestDowngrade { to, measured_kbps } => {
                    println!(
                        "suggest   {}p {} kbit/s (way carries ~{measured_kbps} kbit/s) at {} ms",
                        to.height,
                        to.kbps,
                        ms(at - t0)
                    );
                    if args.accept_downgrade {
                        link.send(&ClientMsg::Rebuild(ProfileRequest {
                            lines: Some(to.height),
                            fps: Some(to.fps),
                            kbps: Some(to.kbps),
                            codec: Some(to.codec),
                        }));
                    }
                }
                GatewayMsg::Rebuilding { to } => println!(
                    "rebuild   {}x{}@{} {} kbit/s at {} ms",
                    to.width,
                    to.height,
                    to.fps,
                    to.kbps,
                    ms(at - t0)
                ),
                other => log::debug!("{other:?}"),
            },
            Msg::Audio => c.audio += 1,
            Msg::Lost(first, last) => c.lost_frames += u64::from(last.wrapping_sub(first)) + 1,
            Msg::Frame(at, mut f) => {
                if first_frame.is_none() {
                    first_frame = Some(at);
                    until = Some(at + Duration::from_secs_f64(args.seconds));
                    rebind_at = args.rebind_after.map(|s| at + Duration::from_secs_f64(s));
                    next_tap = (!args.tap.is_empty()).then_some(at + Duration::from_millis(500));
                }
                c.frames += 1;
                c.bytes += f.data.len() as u64;
                let key = f.flags & FRAME_KEY != 0;
                c.keyframes += u64::from(key);
                if let Some(prev) = c.last_at {
                    c.intervals_us
                        .push(at.saturating_duration_since(prev).as_micros() as u64);
                }
                c.last_at = Some(at);
                let verdict = match tracker.as_mut() {
                    Some(t) => t.check(&mut f.data, f.ps5_index, key),
                    None => Verdict::Decode,
                };
                let use_it = match verdict {
                    Verdict::Decode => {
                        c.decodable += 1;
                        true
                    }
                    Verdict::Rewritten { .. } => {
                        c.rewritten += 1;
                        true
                    }
                    Verdict::Drop { .. } => {
                        c.dropped += 1;
                        link.send(&ClientMsg::Lost {
                            first: f.frame,
                            last: f.frame,
                        });
                        false
                    }
                    Verdict::WaitKey => {
                        c.waited_for_key += 1;
                        if last_key_ask.is_none_or(|t| {
                            at.saturating_duration_since(t) > Duration::from_millis(500)
                        }) {
                            last_key_ask = Some(at);
                            link.send(&ClientMsg::Keyframe);
                        }
                        false
                    }
                };
                if use_it {
                    first_decodable.get_or_insert(at);
                    if let Some(t) = tracker.as_mut() {
                        t.decoded(f.ps5_index);
                    }
                    if let Some(o) = out.as_mut() {
                        o.write_all(&f.data)?;
                    }
                }
                if let Some(t) = timing.as_mut() {
                    writeln!(
                        t,
                        "{},{},{},{},{:?}",
                        at.saturating_duration_since(t0).as_micros(),
                        f.frame,
                        f.ps5_index,
                        f.data.len(),
                        verdict
                    )?;
                }
            }
        }
    }

    let stats = link.stats();
    link.close(if args.keep {
        ByeReason::Detach
    } else {
        ByeReason::End
    });
    if let Some(o) = out.as_mut() {
        o.flush()?;
    }
    if let Some(t) = timing.as_mut() {
        t.flush()?;
    }

    println!();
    let since = |a: Option<Instant>| a.map_or("-".to_string(), |a| format!("{} ms", ms(a - t0)));
    println!("welcomed  {}", since(up_at));
    println!("connected {} (console streaming)", since(connected_at));
    println!("1st frame {}", since(first_frame));
    println!("decodable {}", since(first_decodable));
    if let (Some(first), Some(last)) = (first_frame, c.last_at) {
        let secs = last
            .saturating_duration_since(first)
            .as_secs_f64()
            .max(1e-3);
        println!(
            "video     {} frames ({} key) in {secs:.1} s = {:.1} fps, {:.2} Mbit/s",
            c.frames,
            c.keyframes,
            c.frames.saturating_sub(1) as f64 / secs,
            c.bytes as f64 * 8.0 / secs / 1e6
        );
    }
    println!(
        "decoder   {} as sent, {} with a rewritten reference, {} dropped, {} waiting for a keyframe",
        c.decodable, c.rewritten, c.dropped, c.waited_for_key
    );
    let lost_dgrams = stats.expected.saturating_sub(stats.received);
    println!(
        "network   {} of {} datagrams lost ({:.2}%), rtt {}",
        lost_dgrams,
        stats.expected,
        100.0 * lost_dgrams as f64 / stats.expected.max(1) as f64,
        stats
            .rtt
            .map_or("-".into(), |r| format!("{:.1} ms", r.as_secs_f64() * 1e3))
    );
    let v = stats.video;
    println!(
        "repair    {} blocks rebuilt by parity, {} after a repair request ({} requests), {} frames given up, {} late shards",
        v.fec_blocks, v.repaired_blocks, v.nacks, v.lost_frames, v.late_shards
    );
    println!(
        "bandwidth estimate {} kbit/s, receiving {} kbit/s{}",
        stats.estimate_kbps,
        stats.receive_kbps,
        if stats.overuse { ", overuse" } else { "" }
    );
    println!("audio     {} frames", c.audio);
    if !c.intervals_us.is_empty() {
        let mut sorted = c.intervals_us.clone();
        sorted.sort_unstable();
        let pct = |p: f64| {
            let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
            sorted[rank.clamp(1, sorted.len()) - 1] as f64 / 1e3
        };
        println!(
            "interval  p50 {:.1}  p95 {:.1}  p99 {:.1}  max {:.1} ms (frames out of the link)",
            pct(50.0),
            pct(95.0),
            pct(99.0),
            pct(100.0)
        );
    }
    if let Some(e) = ended {
        println!("ended     {e}");
    }
    Ok(())
}

fn ms(d: Duration) -> u128 {
    d.as_millis()
}
