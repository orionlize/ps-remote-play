// SPDX-License-Identifier: AGPL-3.0-only
//! A stream through the home gateway: gwproto's link brings whole frames,
//! sound and the gateway's messages; frames go through the reference
//! tracker (a frame lost on the way to us is re-referenced or dropped, as
//! chiaki does for losses between the console and the gateway), then to the
//! same decoder, plane, speakers and gamepad as a direct stream. The link
//! itself repairs losses, notices breaks, lets go of the controller when
//! the picture stops, and follows us to a new address.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use chiaki::Log;
use chiaki::bitstream::{RefTracker, Verdict};
use chiaki::session::{AudioHeader, Codec, VideoProfile};
use gwproto::api::{
    self, ClientMsg, ErrorCode, GatewayMsg, PathHint, Profile, ProfileRequest, Protection,
};
use gwproto::link::{Impair, Link, LinkHandler, LinkState, OpenError};
use gwproto::video::Frame;
use gwproto::wire::{ByeReason, FRAME_KEY, PadState};

use super::native::Opus;
use super::{
    LiveStream, Pad, Path, Pipeline, Reach, Sample, Shared, StreamEvent, StreamInfo, StreamRequest,
    SynthMode, Synthesis, Upstream, lock, profile,
};

/// Streaming through the gateway rather than from the console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Via {
    /// The gateway's address as given: a name or an IP, port optional.
    pub gateway: String,
    /// Take the console from the device streaming it (FR-GW-05).
    pub takeover: bool,
    /// How long the gateway keeps the console session after we go
    /// (FR-INT-05).
    pub keep_minutes: u32,
}

/// The gateway turned the stream down: another device has the console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InUse {
    pub device: String,
    /// How long it has been streaming.
    pub seconds: u64,
}

impl std::fmt::Display for InUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} 正在用这台 PS5", self.device)
    }
}

impl std::error::Error for InUse {}

/// How long a frame is waited for before it's given up.
const DEADLINE: Duration = Duration::from_millis(60);
/// At most one keyframe request this often while waiting for one.
const KEY_ASK_EVERY: Duration = Duration::from_millis(500);

/// The link, shared by the stream's threads. Empty once closed.
pub(super) struct Gw {
    link: Mutex<Option<Link>>,
    /// The decoder failed: frames wait for the next keyframe.
    want_key: AtomicBool,
    /// The step down the gateway suggested last.
    suggestion: Mutex<Option<Profile>>,
    /// End the console session on close instead of leaving it kept.
    end: AtomicBool,
}

impl Gw {
    fn with<R>(&self, f: impl FnOnce(&Link) -> R) -> Option<R> {
        lock(&self.link).as_ref().map(f)
    }

    fn send(&self, msg: &ClientMsg) {
        self.with(|l| l.send(msg));
    }

    pub(super) fn set_input(&self, pad: Pad) {
        self.with(|l| {
            l.set_input(PadState {
                buttons: pad.buttons,
                l2: pad.l2,
                r2: pad.r2,
                left: pad.left,
                right: pad.right,
            })
        });
    }

    pub(super) fn request_keyframe(&self) {
        self.want_key.store(true, Ordering::Release);
        self.send(&ClientMsg::Keyframe);
    }

    pub(super) fn link_health(&self) -> (Option<Duration>, bool) {
        self.with(|l| {
            let st = l.stats();
            (st.rtt, st.overuse)
        })
        .unwrap_or((None, false))
    }

    pub(super) fn set_login_pin(&self, pin: &str) {
        self.send(&ClientMsg::LoginPin {
            pin: pin.to_owned(),
        });
        log::info!("sent the login passcode through the gateway");
    }

    pub(super) fn retry(&self) {
        match self.with(|l| l.rebind()) {
            Some(Ok(())) => log::info!("carrying on from a fresh socket"),
            Some(Err(e)) => log::warn!("a fresh socket: {e}"),
            None => {}
        }
    }

    pub(super) fn step_down(&self) {
        if let Some(to) = lock(&self.suggestion).take() {
            log::info!("taking the gateway up on {}", describe(to));
            self.send(&ClientMsg::Rebuild(ProfileRequest {
                lines: Some(to.height),
                fps: Some(to.fps),
                kbps: Some(to.kbps),
                codec: Some(to.codec),
            }));
        }
    }

    pub(super) fn end_on_close(&self) {
        self.end.store(true, Ordering::Release);
    }

    /// Says goodbye (keeping the console session unless told otherwise)
    /// and waits for the link's thread.
    pub(super) fn close(&self) {
        let link = lock(&self.link).take();
        if let Some(l) = link {
            let end = self.end.load(Ordering::Acquire);
            l.close(if end {
                ByeReason::End
            } else {
                ByeReason::Detach
            });
        }
    }
}

/// The link's callbacks, on its thread.
struct GwSink {
    shared: Arc<Shared>,
    gw: Arc<Gw>,
    decode: SyncSender<Sample>,
    opus: Option<Opus>,
    log: Arc<Log>,
    codec: Codec,
    tracker: RefTracker,
    /// Parameter sets, for the front of the next frame the decoder gets.
    header: Option<Vec<u8>>,
    last_key_ask: Option<Instant>,
    interrupted: bool,
    /// Ended, taken over: said once.
    over: bool,
}

impl GwSink {
    fn push(&self, e: StreamEvent) {
        self.shared.push(e);
    }

    /// A frame that won't be decoded: the console is told (through the
    /// gateway) to stop referencing it.
    fn drop_frame(&mut self, frame: u32) {
        self.shared.frames_lost(1);
        self.gw.send(&ClientMsg::Lost {
            first: frame,
            last: frame,
        });
    }

    fn over(&mut self, e: StreamEvent) {
        if !std::mem::replace(&mut self.over, true) {
            self.push(e);
        }
    }
}

impl LinkHandler for GwSink {
    fn frame(&mut self, mut f: Frame) {
        let s = self.shared.clone();
        s.bytes.fetch_add(f.data.len() as u64, Ordering::Relaxed);
        if self.gw.want_key.swap(false, Ordering::AcqRel) {
            self.tracker.wait_for_key();
        }
        let key = f.flags & FRAME_KEY != 0;
        match self.tracker.check(&mut f.data, f.ps5_index, key) {
            Verdict::Decode | Verdict::Rewritten { .. } => {
                let header = self.header.take();
                let mut parts: Vec<&[u8]> = Vec::with_capacity(2);
                if let Some(h) = &header {
                    parts.push(h);
                }
                parts.push(&f.data);
                if s.queue(&self.decode, &parts, f.ps5_index) {
                    self.tracker.decoded(f.ps5_index);
                } else {
                    self.header = header;
                    self.drop_frame(f.frame);
                }
            }
            Verdict::Drop { .. } => self.drop_frame(f.frame),
            Verdict::WaitKey => {
                if self
                    .last_key_ask
                    .is_none_or(|at| at.elapsed() >= KEY_ASK_EVERY)
                {
                    self.last_key_ask = Some(Instant::now());
                    self.gw.send(&ClientMsg::Keyframe);
                }
            }
        }
    }

    fn lost(&mut self, first: u32, last: u32) {
        let n = u64::from(last.wrapping_sub(first)) + 1;
        self.shared.frames_lost(n);
    }

    fn audio(&mut self, opus: &[u8]) {
        self.shared.play(&mut self.opus, opus);
    }

    fn message(&mut self, msg: GatewayMsg) {
        let s = self.shared.clone();
        match msg {
            GatewayMsg::Profile(p) => {
                let video = video_profile(p);
                if video.codec.is_hevc() != self.codec.is_hevc() {
                    log::error!(
                        "the gateway streams {:?}; the decoder is for {:?}",
                        p.codec,
                        self.codec
                    );
                    self.over(StreamEvent::Ended(Some(
                        "网关发来的视频编码和请求的不一样".into(),
                    )));
                    return;
                }
                if video.codec != self.codec {
                    self.codec = video.codec;
                    self.tracker = RefTracker::new(video.codec, self.log.clone());
                }
                s.update_profile(video);
                log::info!("the gateway streams at {}", describe(p));
            }
            GatewayMsg::Connected => {
                s.push(StreamEvent::Connected);
                // Whatever is held now goes out with the first packets.
                s.send_input(|i| i.sent = None);
            }
            GatewayMsg::CodecHeader { hex } => match api::unhex(&hex) {
                Some(h) => {
                    self.tracker.header(&h);
                    self.header = Some(h);
                }
                None => log::warn!("an unreadable codec header from the gateway"),
            },
            GatewayMsg::AudioHeader {
                channels,
                bits,
                rate,
                frame_size,
            } => {
                self.opus = s.audio_header(AudioHeader {
                    channels,
                    bits,
                    rate,
                    frame_size,
                });
            }
            GatewayMsg::Rumble { left, right } => *lock(&s.rumble) = Some((left, right)),
            GatewayMsg::PinNeeded { incorrect } => s.push(StreamEvent::PinNeeded { incorrect }),
            GatewayMsg::Probe { .. } => {}
            GatewayMsg::SuggestDowngrade { to, measured_kbps } => {
                *lock(&self.gw.suggestion) = Some(to);
                s.push(StreamEvent::SuggestDowngrade {
                    to: describe(to),
                    measured_kbps,
                });
            }
            GatewayMsg::Rebuilding { to } => {
                s.plane.note(super::stalls::Mark::Rebuild);
                s.update_profile(video_profile(to));
                s.push(StreamEvent::Rebuilding { to: describe(to) });
            }
            GatewayMsg::Ended { reason } => self.over(StreamEvent::Ended(reason)),
            GatewayMsg::TakenOver { by } => self.over(StreamEvent::TakenOver { by }),
        }
    }

    fn state(&mut self, state: LinkState) {
        match state {
            LinkState::Up => {
                if std::mem::take(&mut self.interrupted) {
                    self.push(StreamEvent::Resumed);
                }
            }
            LinkState::Interrupted => {
                if !self.over && !std::mem::replace(&mut self.interrupted, true) {
                    self.push(StreamEvent::Interrupted);
                }
            }
            LinkState::Closed(reason) => match reason {
                // Said with a message first, normally.
                ByeReason::TakenOver => self.over(StreamEvent::TakenOver {
                    by: "另一台设备".into(),
                }),
                ByeReason::Ended => self.over(StreamEvent::Ended(None)),
                ByeReason::Unknown => self.over(StreamEvent::Ended(Some(
                    "网关那边已经没有这个会话了（保留时间过了，或者网关重启过）".into(),
                ))),
                ByeReason::End | ByeReason::Detach => {}
            },
            LinkState::Connecting => {}
        }
    }
}

fn video_profile(p: Profile) -> VideoProfile {
    VideoProfile {
        width: p.width,
        height: p.height,
        max_fps: p.fps,
        bitrate_kbps: p.kbps,
        codec: match p.codec {
            api::Codec::H264 => Codec::H264,
            api::Codec::H265 => Codec::H265,
            api::Codec::H265Hdr => Codec::H265Hdr,
        },
    }
}

/// "720p · 60 帧 · 6 Mbps · HEVC".
fn describe(p: Profile) -> String {
    profile::describe(&video_profile(p))
}

fn path_hint(path: Path) -> PathHint {
    match path {
        Path::Lan => PathHint::Lan,
        Path::TsDirect => PathHint::Direct,
        Path::TsPeerRelay => PathHint::PeerRelay,
        Path::TsDerp => PathHint::Derp,
        Path::Tailscale => PathHint::Tailscale,
        Path::Tunnel => PathHint::Tunnel,
    }
}

/// This computer, as the gateway knows it: takeover is by device.
pub struct Device {
    pub id: String,
    pub name: String,
}

impl LiveStream {
    /// Asks the gateway at `gateway` (resolved from `req.via`) for the
    /// console's stream, and starts receiving it. `reach` is the way to the
    /// gateway. Blocks until the gateway answers (a few seconds at most);
    /// the console session's progress comes as events. A console another
    /// device streams fails with [`InUse`] unless `via.takeover`.
    pub fn through_gateway(
        req: StreamRequest,
        gateway: SocketAddr,
        reach: Reach,
        device: &Device,
        log: Arc<Log>,
    ) -> Result<LiveStream> {
        let via = req.via.clone().expect("a stream through the gateway");
        let q = req.quality;
        let codec = q.codec.unwrap_or(Codec::H265);
        // What we'd get straight from the console that way; the gateway
        // says what it really asked for once it has measured the way.
        let guess = profile::pick(reach.path, q);
        let weak_start = reach.path == Path::TsDerp || guess.bitrate_kbps < 8_000;
        let synthesis = req
            .synthesis
            .initial(req.display_hz, guess.max_fps, weak_start);
        let info = StreamInfo {
            path: reach.path,
            profile: guess,
            mtu: None,
            synthesis: if req.surface.is_some() {
                synthesis
            } else {
                Synthesis::Off
            },
            auto_synthesis: req.surface.is_some() && req.synthesis == SynthMode::Auto,
            gateway: true,
        };
        let pipeline = Pipeline::new(&req, info, None)?;
        let gw = Arc::new(Gw {
            link: Mutex::default(),
            want_key: AtomicBool::new(false),
            suggestion: Mutex::default(),
            end: AtomicBool::new(false),
        });
        let sink = GwSink {
            shared: pipeline.shared.clone(),
            gw: gw.clone(),
            decode: pipeline.to_decoder.clone(),
            opus: None,
            log: log.clone(),
            codec,
            tracker: RefTracker::new(codec, log),
            header: None,
            last_key_ask: None,
            interrupted: false,
            over: false,
        };
        let ask = api::StreamRequest {
            mac: req.mac.clone(),
            device_id: device.id.clone(),
            device_name: device.name.clone(),
            profile: ProfileRequest {
                lines: q.lines,
                fps: Some(guess.max_fps),
                kbps: q.kbps,
                codec: Some(match codec {
                    Codec::H264 => api::Codec::H264,
                    Codec::H265 => api::Codec::H265,
                    Codec::H265Hdr => api::Codec::H265Hdr,
                }),
            },
            protection: req.protection,
            path: Some(path_hint(reach.path)),
            takeover: via.takeover,
            keep_minutes: Some(via.keep_minutes),
        };
        let (link, resumed) =
            match Link::open(gateway, ask, DEADLINE, Impair::default(), Box::new(sink)) {
                Ok(opened) => opened,
                Err(OpenError::Refused {
                    code: ErrorCode::InUse,
                    in_use: Some(u),
                    ..
                }) => {
                    return Err(InUse {
                        device: u.device_name,
                        seconds: u.seconds,
                    }
                    .into());
                }
                Err(OpenError::Refused { code, message, .. }) => {
                    anyhow::bail!(refused(code, &message))
                }
                Err(OpenError::Io(e)) => anyhow::bail!("连不上网关 {}：{e}", via.gateway),
            };
        *lock(&gw.link) = Some(link);
        *lock(&pipeline.shared.upstream) = Some(Upstream::Gateway(gw));
        log::info!(
            "streaming {} through the gateway at {gateway} ({}; {} session), jitter buffer up to {:?}, synthesis {:?} ({} Hz screen)",
            req.mac,
            reach.path.label(),
            if resumed { "a kept" } else { "a new" },
            req.jitter_cap,
            synthesis,
            req.display_hz
        );
        pipeline.run(req.surface, None)
    }
}

/// What the gateway's refusal means, for the connecting page.
pub fn refused(code: ErrorCode, message: &str) -> String {
    match code {
        ErrorCode::NotPaired => "网关还没和这台 PS5 配对".into(),
        ErrorCode::NotFound => "网关在局域网里找不到这台 PS5".into(),
        ErrorCode::Console if message.contains("rest mode") => "PS5 在待机，要先唤醒".into(),
        ErrorCode::InUse => "另一台设备正在用这台 PS5".into(),
        ErrorCode::NotReady => "PS5 30 秒内没有醒来".into(),
        ErrorCode::AlreadyPaired => "网关已经和这台 PS5 配对过了".into(),
        _ => format!("网关拒绝了：{message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{Quality, Stream};

    fn kept_left(gateway: SocketAddr, mac: &str) -> Option<Option<u64>> {
        let api::Response::Consoles { consoles } =
            api::call(gateway, &api::Request::Consoles, Duration::from_secs(2)).unwrap()
        else {
            panic!("not a console list");
        };
        let c = consoles.into_iter().find(|c| c.mac == mac)?;
        c.session.map(|s| s.kept_left)
    }

    /// Against a gateway with its made-up console, which streams noise for
    /// the picture (so what decodes says little):
    /// `ps-gateway run --fake-console --port 19420 --data <dir>`, then
    /// `PS_GATEWAY=127.0.0.1:19420 cargo test -- --ignored --nocapture through_the_gateway`
    /// (with `PS_GATEWAY_PID=<its pid>` it's also stopped for a moment).
    #[test]
    #[ignore = "needs a gateway running with --fake-console"]
    fn through_the_gateway_to_its_fake_console() {
        let _ = env_logger::builder().is_test(true).try_init();
        let addr = std::env::var("PS_GATEWAY").unwrap_or_else(|_| "127.0.0.1:9420".into());
        let gateway = api::resolve(&addr).unwrap();
        let mac = "020000000001";
        let open = |takeover: bool| {
            let req = StreamRequest {
                mac: mac.into(),
                addr: String::new(),
                quality: Quality {
                    lines: Some(720),
                    kbps: Some(4_000),
                    ..Quality::default()
                },
                jitter_cap: Duration::from_millis(50),
                protection: Protection::Adaptive,
                synthesis: SynthMode::Off,
                display_hz: 60,
                surface: None,
                via: Some(Via {
                    gateway: addr.clone(),
                    takeover,
                    keep_minutes: 1,
                }),
            };
            let device = Device {
                id: "client-e2e".into(),
                name: "client e2e".into(),
            };
            let reach = Reach {
                path: Path::Lan,
                mtu: None,
            };
            LiveStream::through_gateway(req, gateway, reach, &device, Arc::new(Log::new())).unwrap()
        };
        let watch = |stream: &LiveStream, secs: u64| {
            let mut seen = Vec::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(secs) {
                std::thread::sleep(Duration::from_millis(100));
                seen.extend(stream.events());
            }
            seen
        };

        let t = Instant::now();
        let stream = open(true);
        let opened = t.elapsed();
        stream.stats();
        let seen = watch(&stream, 4);
        let stats = stream.stats();
        let info = stream.info();
        eprintln!("opened in {opened:?}\nevents {seen:?}\nstats {stats:?}\ninfo {info:?}");
        assert!(seen.contains(&StreamEvent::Connected), "{seen:?}");
        assert!(
            !seen.iter().any(|e| matches!(e, StreamEvent::Ended(_))),
            "{seen:?}"
        );
        assert_eq!(
            (
                info.profile.width,
                info.profile.height,
                info.profile.bitrate_kbps
            ),
            (1280, 720, 4_000)
        );
        assert!(info.gateway);
        assert!(stats.mbps > 1.0, "{stats:?}");
        assert!(stats.rtt_ms.is_some(), "{stats:?}");

        // With PS_GATEWAY_PID: the gateway falls silent for a while (stopped),
        // then carries on.
        if let Some(pid) = std::env::var("PS_GATEWAY_PID")
            .ok()
            .and_then(|p| p.parse::<i32>().ok())
        {
            // SAFETY: signals to a process we were pointed at.
            unsafe { libc::kill(pid, libc::SIGSTOP) };
            std::thread::sleep(Duration::from_millis(1600));
            unsafe { libc::kill(pid, libc::SIGCONT) };
            let seen = watch(&stream, 2);
            eprintln!("after a 1.6 s silence: {seen:?}");
            let breaks: Vec<_> = seen
                .iter()
                .filter(|e| matches!(e, StreamEvent::Interrupted | StreamEvent::Resumed))
                .collect();
            assert_eq!(breaks, [&StreamEvent::Interrupted, &StreamEvent::Resumed]);
        }

        // Dropped: the gateway keeps the session for the minute asked.
        drop(stream);
        std::thread::sleep(Duration::from_millis(500));
        let left = kept_left(gateway, mac).expect("a session");
        eprintln!("kept, {left:?} s left");
        assert!(left.is_some_and(|l| l > 50 && l <= 60), "{left:?}");

        // Back: joined, connected at once, no takeover needed.
        let t = Instant::now();
        let stream = open(false);
        let seen = watch(&stream, 2);
        eprintln!("rejoined in {:?}: {seen:?}", t.elapsed());
        assert!(seen.contains(&StreamEvent::Connected), "{seen:?}");

        // Ended this time.
        stream.end_session();
        drop(stream);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(kept_left(gateway, mac), None, "the session is over");
    }
}
