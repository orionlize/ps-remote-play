// SPDX-License-Identifier: AGPL-3.0-only
//! The client's end of a gateway stream: one thread that receives the
//! gateway's datagrams, puts frames back together (`video`), plays the
//! small channels (`stream`), estimates the bandwidth (`bwe`), and sends
//! feedback, repair requests, pings, input and messages back.
//!
//! The socket is unconnected, so after a network change the kernel simply
//! sends from the new address; `Hello` goes out again whenever the gateway
//! falls silent, which re-attaches from wherever we are now (FR-INT-07).

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::api::{self, ClientMsg, GatewayMsg, Request, Response, StreamRequest};
use crate::bwe::{DelayEstimator, ProbeMeter};
use crate::stream::{AudioReceiver, InputSender, MsgReceiver, MsgSender};
use crate::video::{Frame, ReceiverStats, VideoOut, VideoReceiver};
use crate::wire::{
    self, Body, ByeReason, Feedback, Header, MAX_DATAGRAM, MAX_NACKS, PadState, TOKEN_LEN, Writer,
    seq_after,
};

/// Feedback goes out at least this often.
const FEEDBACK_EVERY: Duration = Duration::from_millis(50);
const PING_EVERY: Duration = Duration::from_millis(250);
/// `Hello` again this often until welcomed, and while interrupted.
const HELLO_EVERY: Duration = Duration::from_millis(200);
/// Silence from the gateway this long is an interruption.
const INTERRUPTED_AFTER: Duration = Duration::from_millis(1000);
/// No video this long while streaming: the player can't see, so the
/// controller is let go (FR-INT-01, FR-INT-02 downlink half).
pub const PROTECT_AFTER: Duration = Duration::from_millis(150);

/// Network trouble on purpose, for testing: applied to what arrives.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Impair {
    /// Fraction of datagrams dropped.
    pub loss: f32,
    /// Added one-way delay.
    pub delay: Duration,
    /// Up to this much more, at random (so datagrams reorder).
    pub jitter: Duration,
}

impl Impair {
    pub fn is_none(&self) -> bool {
        self.loss <= 0.0 && self.delay.is_zero() && self.jitter.is_zero()
    }
}

#[derive(Debug, Clone)]
pub struct LinkConfig {
    pub gateway: SocketAddr,
    pub session: u64,
    pub token: [u8; TOKEN_LEN],
    /// How long a frame is waited for (see `VideoReceiver`).
    pub deadline: Duration,
    pub impair: Impair,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// `Hello` sent, no answer yet.
    Connecting,
    Up,
    /// The gateway fell silent; still trying.
    Interrupted,
    /// Over: what the gateway said, or how we left.
    Closed(ByeReason),
}

/// Hears what the link brings, on the link's thread. Keep it short: the
/// next datagrams wait.
pub trait LinkHandler: Send + 'static {
    /// A whole frame, in order.
    fn frame(&mut self, frame: Frame);
    /// Frames given up (the gateway is told).
    fn lost(&mut self, first: u32, last: u32) {
        let _ = (first, last);
    }
    /// One Opus frame, in order.
    fn audio(&mut self, opus: &[u8]) {
        let _ = opus;
    }
    fn message(&mut self, msg: GatewayMsg) {
        let _ = msg;
    }
    fn state(&mut self, state: LinkState) {
        let _ = state;
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct LinkStats {
    pub rtt: Option<Duration>,
    /// Datagrams from the gateway: expected (by sequence) and received,
    /// since the start. Their difference is the loss before FEC.
    pub expected: u64,
    pub received: u64,
    pub bytes: u64,
    pub video: ReceiverStats,
    pub estimate_kbps: u32,
    pub receive_kbps: u32,
    pub overuse: bool,
    /// The controller is let go because video stopped.
    pub protecting: bool,
}

struct InputState {
    sender: InputSender,
    /// What the player holds; sent unless protecting.
    wanted: PadState,
    protecting: bool,
}

struct Shared {
    sock: UdpSocket,
    gateway: SocketAddr,
    session: u64,
    epoch: Instant,
    seq: AtomicU32,
    input: Mutex<InputState>,
    msgs: Mutex<MsgSender>,
    stats: Mutex<LinkStats>,
    stop: AtomicBool,
    /// How we left, once we have.
    bye: Mutex<Option<ByeReason>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn send(&self, body: &Body<'_>) {
        let header = Header {
            kind: wire::kind_of(body),
            session: self.session,
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            time_us: self.now_us(),
        };
        let mut w = Writer::default();
        let bytes = w.write(header, body);
        if let Err(e) = self.sock.send_to(bytes, self.gateway) {
            log::debug!(target: "gwlink", "send: {e}");
        }
    }

    fn now_us(&self) -> u32 {
        self.epoch.elapsed().as_micros() as u32
    }

    fn send_input(&self, input: &mut InputState, now: Instant, fresh: bool) {
        let (seq, states) = input.sender.datagram(now, fresh);
        self.send(&Body::Input { seq, states });
    }
}

/// A running gateway stream. Dropping it detaches (the gateway keeps the
/// console session); [`Link::close`] says which.
pub struct Link {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Link {
    /// Asks the gateway at `gateway` (control address) for a stream and
    /// starts receiving it.
    pub fn open(
        gateway: SocketAddr,
        req: StreamRequest,
        deadline: Duration,
        impair: Impair,
        handler: Box<dyn LinkHandler>,
    ) -> Result<(Link, bool), OpenError> {
        let answer = api::call(gateway, &Request::Stream(req), Duration::from_secs(10))
            .map_err(OpenError::Io)?;
        let (session, token, port, resumed) = match answer {
            Response::Stream {
                session,
                token,
                port,
                resumed,
            } => (session, token, port, resumed),
            Response::Error {
                code,
                message,
                in_use,
            } => {
                return Err(OpenError::Refused {
                    code,
                    message,
                    in_use,
                });
            }
            other => {
                return Err(OpenError::Io(io::Error::other(format!(
                    "unexpected {other:?}"
                ))));
            }
        };
        let token: [u8; TOKEN_LEN] = api::unhex(&token)
            .and_then(|t| t.try_into().ok())
            .ok_or_else(|| OpenError::Io(io::Error::other("bad token")))?;
        let cfg = LinkConfig {
            gateway: SocketAddr::new(gateway.ip(), port),
            session,
            token,
            deadline,
            impair,
        };
        Ok((Link::start(cfg, handler).map_err(OpenError::Io)?, resumed))
    }

    pub fn start(cfg: LinkConfig, handler: Box<dyn LinkHandler>) -> io::Result<Link> {
        let sock = bind_for(cfg.gateway)?;
        let shared = Arc::new(Shared {
            sock,
            gateway: cfg.gateway,
            session: cfg.session,
            epoch: Instant::now(),
            seq: AtomicU32::new(0),
            input: Mutex::new(InputState {
                sender: InputSender::default(),
                wanted: PadState::IDLE,
                protecting: false,
            }),
            msgs: Mutex::default(),
            stats: Mutex::default(),
            stop: AtomicBool::new(false),
            bye: Mutex::default(),
        });
        let for_thread = shared.clone();
        let thread = std::thread::Builder::new()
            .name("gwlink".into())
            .spawn(move || run(for_thread, cfg, handler))?;
        Ok(Link {
            shared,
            thread: Some(thread),
        })
    }

    /// The controller as the player holds it.
    pub fn set_input(&self, pad: PadState) {
        let mut input = lock(&self.shared.input);
        input.wanted = pad;
        if !input.protecting && input.sender.set(pad) {
            self.shared.send_input(&mut input, Instant::now(), true);
        }
    }

    pub fn send(&self, msg: &ClientMsg) {
        lock(&self.shared.msgs).push(api::encode(msg));
    }

    pub fn stats(&self) -> LinkStats {
        *lock(&self.shared.stats)
    }

    /// Carries on from a fresh socket (a new local port): after the
    /// network changed under the old one, say. The gateway follows the
    /// session to wherever its datagrams now come from (FR-INT-07).
    pub fn rebind(&self) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let fresh = bind_for(self.shared.gateway)?;
        // Swapped in under the same descriptor, so both threads simply go
        // on using it (a receive already waiting finishes on the old one).
        // SAFETY: both descriptors are open sockets we own; dup2 replaces
        // the first's file atomically, and `fresh` closes its own copy.
        if unsafe { libc::dup2(fresh.as_raw_fd(), self.shared.sock.as_raw_fd()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut input = lock(&self.shared.input);
        self.shared.send_input(&mut input, Instant::now(), true);
        Ok(())
    }

    /// Ends the stream: `Detach` keeps the console session on the gateway,
    /// `End` ends it.
    pub fn close(mut self, reason: ByeReason) {
        self.finish(reason);
    }

    fn finish(&mut self, reason: ByeReason) {
        lock(&self.shared.bye).get_or_insert(reason);
        if self.shared.stop.swap(true, Ordering::AcqRel) {
            return;
        }
        // Released before leaving; then goodbye, a few times in case of loss.
        {
            let mut input = lock(&self.shared.input);
            if input.sender.set(PadState::IDLE) {
                self.shared.send_input(&mut input, Instant::now(), true);
            }
        }
        for _ in 0..3 {
            self.shared.send(&Body::Bye(reason));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.finish(ByeReason::Detach);
    }
}

#[derive(Debug)]
pub enum OpenError {
    Io(io::Error),
    Refused {
        code: api::ErrorCode,
        message: String,
        in_use: Option<api::InUse>,
    },
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Io(e) => write!(f, "can't reach the gateway: {e}"),
            OpenError::Refused { message, .. } => write!(f, "the gateway refused: {message}"),
        }
    }
}

impl std::error::Error for OpenError {}

/// An unconnected socket on any local port, for the gateway's family.
fn bind_for(gateway: SocketAddr) -> io::Result<UdpSocket> {
    let any: SocketAddr = if gateway.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    let sock = UdpSocket::bind(any)?;
    set_recv_buffer(&sock, 2 << 20);
    Ok(sock)
}

fn set_recv_buffer(sock: &UdpSocket, bytes: libc::c_int) {
    use std::os::fd::AsRawFd;
    // SAFETY: a valid socket; the option value is a c_int.
    let r = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&bytes as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if r != 0 {
        log::debug!(target: "gwlink", "SO_RCVBUF: {}", io::Error::last_os_error());
    }
}

/// xorshift, for the test impairments.
struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

struct Receiver {
    shared: Arc<Shared>,
    handler: Box<dyn LinkHandler>,
    state: LinkState,
    video: VideoReceiver,
    audio: AudioReceiver,
    msgs: MsgReceiver,
    bwe: DelayEstimator,
    probe: ProbeMeter,
    /// The probe announced: (id, count, give up at).
    probe_expected: Option<(u16, u16, Instant)>,
    probe_reported: Option<u16>,
    last_oob: Option<Vec<u8>>,
    first_seq: Option<u32>,
    highest: Option<u32>,
    received: u32,
    bytes: u64,
    last_rx: Option<Instant>,
    last_video: Option<Instant>,
    rtt: Option<Duration>,
}

impl Receiver {
    fn set_state(&mut self, s: LinkState) {
        if self.state != s {
            self.state = s;
            log::info!(target: "gwlink", "{s:?}");
            self.handler.state(s);
        }
    }

    fn handle(&mut self, bytes: &[u8], now: Instant) {
        let packet = match wire::parse(bytes) {
            Ok(p) => p,
            Err(e) => {
                log::debug!(target: "gwlink", "dropping a datagram: {e}");
                return;
            }
        };
        let h = packet.header;
        if h.session != self.shared.session {
            return;
        }
        self.first_seq.get_or_insert(h.seq);
        if self.highest.is_none_or(|top| seq_after(h.seq, top)) {
            self.highest = Some(h.seq);
        }
        self.received = self.received.wrapping_add(1);
        self.bytes += bytes.len() as u64;
        self.last_rx = Some(now);
        self.bwe.packet(h.time_us, now, bytes.len());
        if matches!(self.state, LinkState::Interrupted) {
            self.set_state(LinkState::Up);
        }
        match packet.body {
            Body::Welcome => self.set_state(LinkState::Up),
            Body::Video(v) => {
                self.last_video = Some(now);
                self.video.put(&v, now);
            }
            Body::Audio { seq, frames } => {
                for f in self.audio.put(seq, &frames) {
                    self.handler.audio(f);
                }
            }
            Body::Msg {
                seq: wire::OOB_SEQ,
                payload,
            } => {
                // Sent a few times over: once is enough.
                if self.last_oob.as_deref() != Some(payload) {
                    self.last_oob = Some(payload.to_vec());
                    match api::decode::<GatewayMsg>(payload) {
                        Some(msg) => self.handler.message(msg),
                        None => {
                            log::warn!(target: "gwlink", "unknown message {}", String::from_utf8_lossy(payload))
                        }
                    }
                }
            }
            Body::Msg { seq, payload } => {
                let (ready, next) = self.msgs.put(seq, payload);
                self.shared.send(&Body::Ack { next });
                for m in ready {
                    match api::decode::<GatewayMsg>(&m) {
                        Some(GatewayMsg::Probe { id, count, kbps }) => {
                            // The train lasts count datagrams at kbps; give
                            // it that and a margin.
                            let secs = f64::from(count) * (MAX_DATAGRAM * 8) as f64
                                / (f64::from(kbps.max(1)) * 1000.0);
                            let give_up =
                                now + Duration::from_secs_f64(secs) + Duration::from_millis(500);
                            self.probe_expected = Some((id, count, give_up));
                        }
                        Some(msg) => self.handler.message(msg),
                        None => {
                            log::warn!(target: "gwlink", "unknown message {}", String::from_utf8_lossy(&m))
                        }
                    }
                }
            }
            Body::Ack { next } => lock(&self.shared.msgs).ack(next),
            Body::Ping => self.shared.send(&Body::Pong { echo_us: h.time_us }),
            Body::Pong { echo_us } => {
                let rtt =
                    Duration::from_micros(u64::from(self.shared.now_us().wrapping_sub(echo_us)));
                if rtt < Duration::from_secs(10) {
                    self.rtt = Some(rtt);
                    self.video.set_rtt(rtt);
                }
            }
            Body::Probe { id, index, count } => {
                self.probe.packet(id, count, bytes.len(), now);
                if index + 1 == count {
                    self.report_probe(now);
                }
            }
            Body::Bye(reason) => self.set_state(LinkState::Closed(reason)),
            Body::Hello { .. } | Body::Input { .. } | Body::Feedback(_) => {}
        }
    }

    fn report_probe(&mut self, _now: Instant) {
        let Some((id, count, _)) = self.probe_expected else {
            return;
        };
        if self.probe_reported == Some(id) {
            return;
        }
        self.probe_reported = Some(id);
        let (kbps, loss) = if self.probe.id() == Some(id) {
            self.probe.result().unwrap_or((0, 1.0))
        } else {
            (0, 1.0)
        };
        log::info!(target: "gwlink", "probe {id}: {kbps} kbit/s, {:.0}% of {count} lost", loss * 100.0);
        lock(&self.shared.msgs).push(api::encode(&ClientMsg::ProbeResult { id, kbps, loss }));
    }
}

fn run(shared: Arc<Shared>, cfg: LinkConfig, handler: Box<dyn LinkHandler>) {
    let mut rx = Receiver {
        shared: shared.clone(),
        handler,
        state: LinkState::Connecting,
        video: VideoReceiver::new(cfg.deadline),
        audio: AudioReceiver::default(),
        msgs: MsgReceiver::default(),
        bwe: DelayEstimator::default(),
        probe: ProbeMeter::default(),
        probe_expected: None,
        probe_reported: None,
        last_oob: None,
        first_seq: None,
        highest: None,
        received: 0,
        bytes: 0,
        last_rx: None,
        last_video: None,
        rtt: None,
    };
    rx.handler.state(LinkState::Connecting);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d ^ u64::from(cfg.token[0]));
    let mut delayed: BinaryHeap<Reverse<(Instant, u64, Vec<u8>)>> = BinaryHeap::new();
    let mut replied_from: Option<SocketAddr> = None;
    let mut order = 0u64;
    let mut buf = vec![0u8; 2048];
    let mut next_hello = Instant::now();
    let mut next_feedback = Instant::now();
    let mut next_ping = Instant::now();

    while !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let mut wake = now + Duration::from_millis(20);
        wake = wake.min(next_feedback).min(next_ping);
        if rx.state != LinkState::Up {
            wake = wake.min(next_hello);
        }
        if let Some(due) = rx.video.next_due() {
            wake = wake.min(due);
        }
        if let Some(Reverse((at, _, _))) = delayed.peek() {
            wake = wake.min(*at);
        }
        wake = wake.min(lock(&shared.input).sender.next_due());
        let wait = wake
            .saturating_duration_since(now)
            .max(Duration::from_micros(500));
        let _ = shared.sock.set_read_timeout(Some(wait));
        match shared.sock.recv_from(&mut buf) {
            // The gateway may answer from another of its addresses: reached
            // on a LAN address through a Tailscale subnet route, it replies
            // from its tailnet address. The session check in `handle` is
            // what keeps strangers out.
            Ok((n, from)) if from.port() == cfg.gateway.port() => {
                if from != cfg.gateway && replied_from != Some(from) {
                    log::info!(target: "gwlink", "the gateway answers from {from}");
                    replied_from = Some(from);
                }
                let now = Instant::now();
                if cfg.impair.is_none() {
                    rx.handle(&buf[..n], now);
                } else if rng.unit() >= f64::from(cfg.impair.loss) {
                    let extra = cfg.impair.jitter.mul_f64(rng.unit());
                    order += 1;
                    delayed.push(Reverse((
                        now + cfg.impair.delay + extra,
                        order,
                        buf[..n].to_vec(),
                    )));
                }
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => {
                log::debug!(target: "gwlink", "recv: {e}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let now = Instant::now();
        while delayed.peek().is_some_and(|Reverse((at, _, _))| *at <= now) {
            let Reverse((_, _, bytes)) = delayed.pop().unwrap();
            rx.handle(&bytes, now);
        }
        if let LinkState::Closed(_) = rx.state {
            break;
        }

        // Frames out, in order; losses reported.
        for out in rx.video.poll(now) {
            match out {
                VideoOut::Frame(f) => rx.handler.frame(f),
                VideoOut::Lost { first, last } => {
                    rx.handler.lost(first, last);
                    lock(&shared.msgs).push(api::encode(&ClientMsg::Lost { first, last }));
                }
            }
        }

        // Repairs and feedback.
        let nacks = rx.video.nacks(now, MAX_NACKS);
        if !nacks.is_empty() || now >= next_feedback {
            if let Some(highest) = rx.highest {
                let receive_kbps = (rx.bwe.receive_rate() / 1000.0) as u32;
                shared.send(&Body::Feedback(Feedback {
                    highest,
                    received: rx.received,
                    estimate_kbps: rx.bwe.estimate_bps().map_or(0, |b| (b / 1000.0) as u32),
                    receive_kbps,
                    delay_state: rx.bwe.state().to_u8(),
                    nacks,
                }));
            }
            next_feedback = now + FEEDBACK_EVERY;
        }
        if now >= next_ping {
            shared.send(&Body::Ping);
            next_ping = now + PING_EVERY;
        }

        // Attaching, and coming back after silence.
        if rx.state == LinkState::Up
            && rx
                .last_rx
                .is_some_and(|at| now.saturating_duration_since(at) >= INTERRUPTED_AFTER)
        {
            rx.set_state(LinkState::Interrupted);
        }
        if rx.state != LinkState::Up && now >= next_hello {
            shared.send(&Body::Hello { token: cfg.token });
            next_hello = now + HELLO_EVERY;
        }

        // A probe that ended without its last datagram.
        if let Some((id, _, give_up)) = rx.probe_expected
            && rx.probe_reported != Some(id)
            && now >= give_up
        {
            rx.report_probe(now);
        }

        // Input: let go while the picture is gone, resend, heartbeat.
        {
            let mut input = lock(&shared.input);
            let blind = rx.state == LinkState::Up
                && rx
                    .last_video
                    .is_some_and(|at| now.saturating_duration_since(at) >= PROTECT_AFTER)
                || rx.state == LinkState::Interrupted;
            if blind != input.protecting {
                input.protecting = blind;
                let pad = if blind { PadState::IDLE } else { input.wanted };
                if input.sender.set(pad) {
                    shared.send_input(&mut input, now, true);
                }
            }
            if input.sender.due(now) {
                shared.send_input(&mut input, now, false);
            }
        }

        // Reliable messages.
        let resend = rx
            .rtt
            .map_or(Duration::from_millis(100), |r| r.mul_f32(1.5))
            .max(Duration::from_millis(30));
        let due = lock(&shared.msgs).due(now, resend);
        for (seq, payload) in due {
            shared.send(&Body::Msg {
                seq,
                payload: &payload,
            });
        }

        let mut stats = lock(&shared.stats);
        stats.rtt = rx.rtt;
        stats.expected = match (rx.first_seq, rx.highest) {
            (Some(first), Some(top)) => u64::from(top.wrapping_sub(first)) + 1,
            _ => 0,
        };
        stats.received = u64::from(rx.received);
        stats.bytes = rx.bytes;
        stats.video = rx.video.stats();
        stats.estimate_kbps = rx.bwe.estimate_bps().map_or(0, |b| (b / 1000.0) as u32);
        stats.receive_kbps = (rx.bwe.receive_rate() / 1000.0) as u32;
        stats.overuse = rx.bwe.state() == crate::bwe::DelayState::Overuse;
        stats.protecting = lock(&shared.input).protecting;
    }
    if !matches!(rx.state, LinkState::Closed(_)) {
        let ours = lock(&shared.bye).unwrap_or(ByeReason::Detach);
        rx.set_state(LinkState::Closed(ours));
    }
}
