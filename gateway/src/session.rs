// SPDX-License-Identifier: AGPL-3.0-only
//! One console session on the gateway, on a thread of its own: the console's
//! stream comes in (`source`), goes out to at most one client over the media
//! protocol, and outlives that client.
//!
//! - Pass-through (FR-GW-03): frames are cut into shards with parity, paced
//!   out, and repaired on request; frames that waited too long in the queue
//!   are dropped and reported to the console, so delay never piles up.
//! - Keeping the session (FR-INT-05): when the client goes quiet or detaches,
//!   the console session runs on for `keep`; the client, or another device,
//!   comes back to it in a second without a new handshake (FR-INT-06), and
//!   gets a keyframe right away.
//! - Input watchdog (FR-INT-02): when nothing has come from the client for
//!   `INPUT_TIMEOUT`, every button is let go at the console.
//! - Takeover (FR-GW-05): a new attachment replaces the old one, which is
//!   told who took over.
//! - Profile (FR-AV-05, FR-NET-04): a bandwidth probe before the console
//!   session starts picks the profile; a way that can't keep up gets a
//!   suggestion to step down, and the client may ask to rebuild.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use chiaki::Log;
use chiaki::regist::RegisteredHost;
use chiaki::session::AudioHeader;
use gwproto::api::{self, ClientMsg, GatewayMsg, PathHint, Profile, ProfileRequest, Protection};
use gwproto::bwe::LossTracker;
use gwproto::stream::{AudioSender, InputReceiver, MsgReceiver, MsgSender};
use gwproto::video::{Shard, VideoSender};
use gwproto::wire::{
    self, Body, ByeReason, FRAME_KEY, FRAME_RECOVERED, Header, MAX_DATAGRAM, PadState, TOKEN_LEN,
    Writer,
};

use crate::events;
use crate::media::Media;
use crate::profile;
use crate::source::{ChiakiSource, FakeSource, Source, SourceEvent};

/// Nothing from the client this long: let go of every button.
pub const INPUT_TIMEOUT: Duration = Duration::from_millis(200);
/// Nothing from the client this long: stop sending it video.
const SILENT_AFTER: Duration = Duration::from_millis(1000);
/// Nothing from the client this long: it's gone; the session is kept.
pub const GONE_AFTER: Duration = Duration::from_secs(3);
/// A new session whose client never says hello is dropped after this.
const HELLO_TIMEOUT: Duration = Duration::from_secs(15);
const PING_EVERY: Duration = Duration::from_millis(250);
/// Frames older than this in the send queue are dropped (keyframes get
/// `KEY_QUEUE_AGE`): the way is slower than the stream, and waiting would
/// only add delay.
const QUEUE_AGE: Duration = Duration::from_millis(150);
const KEY_QUEUE_AGE: Duration = Duration::from_millis(500);
/// A new frame isn't queued at all (and the console is told it's lost)
/// when what's queued already takes this long to go out: better one gap
/// now than every frame late.
const ADMIT_WITHIN: Duration = Duration::from_millis(100);
/// Repairs are made only while those queued take less than this to go
/// out, and are dropped after `REPAIR_AGE`: by then the client has given
/// the frame up.
const REPAIR_QUEUE: Duration = Duration::from_millis(30);
const REPAIR_AGE: Duration = Duration::from_millis(80);
/// The same block is repaired at most once this often.
const MIN_REPAIR_GAP: Duration = Duration::from_millis(10);
/// At most one keyframe request to the console this often.
const KEY_REQUEST_EVERY: Duration = Duration::from_millis(500);
/// The bandwidth probe: datagrams and rate.
const PROBE_COUNT: u16 = 160;
const PROBE_KBPS: u32 = 40_000;
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// The way has to fall short this long before a step down is suggested,
/// and suggestions come at most this often.
const SHORT_FOR: Duration = Duration::from_secs(3);
const SUGGEST_EVERY: Duration = Duration::from_secs(30);
/// The ops page's charts: a sample a second, for five minutes.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
pub const HISTORY: usize = 300;

pub enum Inbox {
    Datagram {
        from: SocketAddr,
        bytes: Vec<u8>,
        at: Instant,
    },
    /// From the source of the given generation (older ones are ignored).
    Source(u64, SourceEvent),
    Attach(Attach),
    End,
}

#[derive(Debug, Clone)]
pub struct Attach {
    pub id: u64,
    pub token: [u8; TOKEN_LEN],
    pub device_id: String,
    pub device_name: String,
    pub profile: ProfileRequest,
    pub protection: Protection,
    pub path: Option<PathHint>,
    /// Overrides the gateway's keep time from now on.
    pub keep: Option<Duration>,
}

/// What the gateway's listing and takeover checks see of a session.
#[derive(Debug, Default, Clone)]
pub struct Status {
    pub device_id: String,
    pub device_name: String,
    pub attachment: Option<u64>,
    pub last_heard: Option<Instant>,
    pub started: Option<Instant>,
    pub kept_since: Option<Instant>,
    /// How long it's kept with nobody attached (a client may ask).
    pub keep: Duration,
    pub profile: Option<Profile>,
    /// The client's way here, as it said.
    pub path: Option<PathHint>,
    /// The latest second of the stream, while a client is attached.
    pub live: Option<Live>,
    pub ended: bool,
}

/// What the ops page shows of a client's stream (FR-GW-02): the latest
/// second, and counts since it attached.
#[derive(Debug, Default, Clone, Copy)]
pub struct Live {
    pub fps_in: f32,
    pub fps_out: f32,
    pub kbps: u32,
    pub estimate_kbps: Option<u32>,
    /// 0..1, as the client's feedback has it.
    pub loss: f32,
    pub rtt_ms: Option<f32>,
    /// Parity per data shard, 0..1.
    pub parity: f32,
    pub repairs: u64,
    pub repairs_skipped: u64,
    pub dropped: u64,
    /// From the console's frame to its last shard on the wire, over the
    /// last ten seconds.
    pub send_avg_ms: f32,
    pub send_max_ms: f32,
    pub suggestions: u64,
}

/// One second of a session, for the charts. `attached` is false while
/// nobody is streaming it (kept, or the client went quiet).
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub at: SystemTime,
    pub attached: bool,
    pub fps_in: f32,
    pub fps_out: f32,
    pub kbps: u32,
    pub estimate_kbps: Option<u32>,
    pub loss: f32,
    pub rtt_ms: Option<f32>,
    pub dropped: u32,
}

impl Status {
    /// A client is streaming it right now.
    pub fn active(&self, now: Instant) -> bool {
        self.attachment.is_some()
            && self
                .last_heard
                .is_some_and(|at| now.saturating_duration_since(at) < GONE_AFTER)
    }
}

pub struct SessionHandle {
    pub inbox: Sender<Inbox>,
    pub status: Arc<Mutex<Status>>,
    /// The last `HISTORY` seconds, oldest first.
    pub history: Arc<Mutex<VecDeque<Sample>>>,
}

pub enum Console {
    Real {
        addr: String,
        registration: RegisteredHost,
        /// The console's login passcode, if it has one and it was saved
        /// with the pairing: given when asked, once.
        login_pin: Option<String>,
    },
    Fake,
}

pub struct Settings {
    pub keep: Duration,
    pub log: Arc<Log>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Item {
    Shard(Shard),
}

struct Queued {
    item: Item,
    at: Instant,
    key: bool,
    /// The frame's last shard: once it's out, the frame is.
    last: bool,
}

impl Queued {
    fn wire_len(&self) -> usize {
        let Item::Shard(s) = &self.item;
        wire::HEADER_LEN + wire::VIDEO_HEADER_LEN + s.data.len()
    }
}

/// Sends video no faster than `rate`, repairs first.
struct Pacer {
    urgent: VecDeque<Queued>,
    queue: VecDeque<Queued>,
    urgent_bytes: usize,
    queue_bytes: usize,
    rate_bps: f64,
    next: Instant,
}

impl Pacer {
    fn new(rate_bps: f64) -> Pacer {
        Pacer {
            urgent: VecDeque::new(),
            queue: VecDeque::new(),
            urgent_bytes: 0,
            queue_bytes: 0,
            rate_bps,
            next: Instant::now(),
        }
    }

    fn is_empty(&self) -> bool {
        self.urgent.is_empty() && self.queue.is_empty()
    }

    fn clear(&mut self) {
        self.urgent.clear();
        self.queue.clear();
        self.urgent_bytes = 0;
        self.queue_bytes = 0;
    }

    fn push(&mut self, q: Queued) {
        self.queue_bytes += q.wire_len();
        self.queue.push_back(q);
    }

    fn push_urgent(&mut self, q: Queued) {
        self.urgent_bytes += q.wire_len();
        self.urgent.push_back(q);
    }

    fn pop_queue(&mut self) -> Option<Queued> {
        let q = self.queue.pop_front()?;
        self.queue_bytes -= q.wire_len();
        Some(q)
    }

    fn pop_urgent(&mut self) -> Option<Queued> {
        let q = self.urgent.pop_front()?;
        self.urgent_bytes -= q.wire_len();
        Some(q)
    }

    fn time_for(&self, bytes: usize) -> Duration {
        Duration::from_secs_f64(bytes as f64 * 8.0 / self.rate_bps.max(1e6))
    }

    /// How long everything queued takes to go out.
    fn backlog(&self) -> Duration {
        self.time_for(self.urgent_bytes + self.queue_bytes)
    }

    fn urgent_backlog(&self) -> Duration {
        self.time_for(self.urgent_bytes)
    }
}

struct Probing {
    id: u16,
    count: u16,
    sent: u16,
    next: Instant,
    gap: Duration,
    deadline: Instant,
}

struct Client {
    id: u64,
    token: [u8; TOKEN_LEN],
    device_id: String,
    device_name: String,
    profile_req: ProfileRequest,
    protection: Protection,
    path: Option<PathHint>,
    peer: Option<SocketAddr>,
    welcomed: bool,
    attached_at: Instant,
    last_heard: Option<Instant>,
    /// Quiet for `SILENT_AFTER`: no video goes out until it's heard again.
    silent: bool,
    seq: u32,
    epoch: Instant,
    video: VideoSender,
    audio: AudioSender,
    msgs: MsgSender,
    msgrx: MsgReceiver,
    input: InputReceiver,
    loss: LossTracker,
    rtt: Option<Duration>,
    estimate_kbps: Option<u32>,
    receive_kbps: u32,
    overuse: bool,
    pacer: Pacer,
    next_ping: Instant,
    short_since: Option<Instant>,
    suggested: Option<Instant>,
    /// When a frame was last dropped for want of bandwidth.
    last_drop: Option<Instant>,
    /// Last heard when it went quiet.
    quiet_from: Option<Instant>,
    /// The log's ten seconds, the ops page's second, and everything since
    /// it attached.
    stats: Stats,
    second: Stats,
    total: Stats,
    /// The ops page's view of the last ten seconds' sending times.
    send_avg_ms: f32,
    send_max_ms: f32,
}

/// What a client's stream looked like lately, for the log and the ops page.
#[derive(Default, Clone)]
struct Stats {
    since: Option<Instant>,
    frames_in: u64,
    frames_out: u64,
    /// From the console's frame to its last shard on the wire.
    send_total: Duration,
    send_max: Duration,
    bytes: u64,
    /// Frames not sent: the way was behind.
    dropped: u64,
    /// Repair requests not answered: repairs were already backed up.
    repairs_skipped: u64,
    /// The sender's repair count when this stretch began.
    repairs_before: u64,
    /// Step downs suggested.
    suggestions: u64,
}

const STATS_EVERY: Duration = Duration::from_secs(10);

impl Client {
    fn dropped(&mut self, now: Instant) {
        self.count(|s| s.dropped += 1);
        self.last_drop = Some(now);
    }

    /// Counts into each stretch.
    fn count(&mut self, f: impl Fn(&mut Stats)) {
        f(&mut self.stats);
        f(&mut self.second);
        f(&mut self.total);
    }

    /// The last second, which starts over.
    fn take_second(&mut self, now: Instant) -> Live {
        let since = self.second.since.unwrap_or(now);
        let secs = now
            .saturating_duration_since(since)
            .as_secs_f32()
            .max(0.001);
        let s = std::mem::replace(
            &mut self.second,
            Stats {
                since: Some(now),
                ..Stats::default()
            },
        );
        Live {
            fps_in: s.frames_in as f32 / secs,
            fps_out: s.frames_out as f32 / secs,
            kbps: (s.bytes as f32 * 8.0 / secs / 1000.0) as u32,
            estimate_kbps: self.estimate_kbps,
            loss: self.loss.loss as f32,
            rtt_ms: self.rtt.map(|r| r.as_secs_f32() * 1e3),
            parity: self.video.parity(),
            repairs: self.video.stats().repair_shards,
            repairs_skipped: self.total.repairs_skipped,
            dropped: self.total.dropped,
            send_avg_ms: self.send_avg_ms,
            send_max_ms: self.send_max_ms,
            suggestions: self.total.suggestions,
        }
    }

    fn new(a: Attach, now: Instant) -> Client {
        Client {
            id: a.id,
            token: a.token,
            device_id: a.device_id,
            device_name: a.device_name,
            profile_req: a.profile,
            protection: a.protection,
            path: a.path,
            peer: None,
            welcomed: false,
            attached_at: now,
            last_heard: None,
            silent: false,
            seq: 0,
            epoch: now,
            video: VideoSender::new(base_parity(a.protection)),
            audio: AudioSender::default(),
            msgs: MsgSender::default(),
            msgrx: MsgReceiver::default(),
            input: InputReceiver::default(),
            loss: LossTracker::default(),
            rtt: None,
            estimate_kbps: None,
            receive_kbps: 0,
            overuse: false,
            pacer: Pacer::new(8e6),
            next_ping: now,
            short_since: None,
            suggested: None,
            last_drop: None,
            quiet_from: None,
            stats: Stats::default(),
            second: Stats {
                since: Some(now),
                ..Stats::default()
            },
            total: Stats::default(),
            send_avg_ms: 0.0,
            send_max_ms: 0.0,
        }
    }

    fn send(&mut self, media: &Media, body: &Body<'_>) {
        let Some(peer) = self.peer else { return };
        let header = Header {
            kind: wire::kind_of(body),
            session: self.id,
            seq: self.seq,
            time_us: self.epoch.elapsed().as_micros() as u32,
        };
        self.seq = self.seq.wrapping_add(1);
        let mut w = Writer::default();
        media.send_to(w.write(header, body), peer);
    }

    fn msg(&mut self, m: &GatewayMsg) {
        self.msgs.push(api::encode(m));
    }

    /// Streaming to it now.
    fn live(&self) -> bool {
        self.welcomed && !self.silent && self.peer.is_some()
    }

    fn resend_after(&self) -> Duration {
        self.rtt
            .map_or(Duration::from_millis(100), |r| r.mul_f32(1.5))
            .max(Duration::from_millis(30))
    }
}

fn base_parity(p: Protection) -> f32 {
    match p {
        Protection::Low => 0.05,
        Protection::Adaptive => 0.1,
        Protection::High => 0.25,
    }
}

struct Session {
    mac: String,
    console: Console,
    settings: Settings,
    media: Arc<Media>,
    tx: Sender<Inbox>,
    status: Arc<Mutex<Status>>,
    source: Option<Box<dyn Source>>,
    generation: u64,
    connected: bool,
    profile: Option<Profile>,
    header: Option<Vec<u8>>,
    audio_header: Option<AudioHeader>,
    client: Option<Client>,
    /// Every button let go after the client went quiet.
    neutral: bool,
    kept_since: Option<Instant>,
    probing: Option<Probing>,
    probe_id: u16,
    measured_kbps: Option<u32>,
    last_key_request: Option<Instant>,
    /// The saved login passcode went to this console session already.
    saved_pin_tried: bool,
    /// The console waits for the user's login passcode (`Some(incorrect)`):
    /// a client that attaches now is asked for it, or it waits forever.
    pin_wanted: Option<bool>,
    history: Arc<Mutex<VecDeque<Sample>>>,
    next_sample: Instant,
    live: Option<Live>,
    /// The client's dropped count at the last sample.
    history_dropped: u64,
    done: bool,
}

pub fn spawn(
    mac: String,
    console: Console,
    settings: Settings,
    media: Arc<Media>,
    first: Attach,
) -> std::io::Result<SessionHandle> {
    let (tx, rx) = std::sync::mpsc::channel();
    let status = Arc::new(Mutex::new(Status {
        started: Some(Instant::now()),
        ..Status::default()
    }));
    media.route(first.id, tx.clone());
    let history: Arc<Mutex<VecDeque<Sample>>> = Arc::default();
    let mut session = Session {
        mac: mac.clone(),
        console,
        settings,
        media,
        tx: tx.clone(),
        status: status.clone(),
        source: None,
        generation: 0,
        connected: false,
        profile: None,
        header: None,
        audio_header: None,
        client: None,
        neutral: true,
        kept_since: None,
        probing: None,
        probe_id: 0,
        measured_kbps: None,
        last_key_request: None,
        saved_pin_tried: false,
        pin_wanted: None,
        history: history.clone(),
        next_sample: Instant::now() + SAMPLE_EVERY,
        live: None,
        history_dropped: 0,
        done: false,
    };
    session.attach(first, Instant::now());
    std::thread::Builder::new()
        .name(format!("session-{mac}"))
        .spawn(move || session.run(rx))?;
    Ok(SessionHandle {
        inbox: tx,
        status,
        history,
    })
}

impl Session {
    fn run(mut self, inbox: Receiver<Inbox>) {
        log::info!("{}: session thread up", self.mac);
        while !self.done {
            let now = Instant::now();
            let wait = self.next_wake(now).saturating_duration_since(now);
            match inbox.recv_timeout(wait) {
                Ok(m) => {
                    self.handle(m);
                    while !self.done {
                        match inbox.try_recv() {
                            Ok(m) => self.handle(m),
                            Err(_) => break,
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if !self.done {
                self.tick(Instant::now());
            }
        }
        self.shutdown();
    }

    fn next_wake(&self, now: Instant) -> Instant {
        let mut wake = now + Duration::from_millis(20);
        if let Some(c) = &self.client {
            if !c.pacer.is_empty() {
                wake = wake.min(c.pacer.next);
            }
            if let Some(due) = c.msgs.next_due(c.resend_after()) {
                wake = wake.min(due);
            }
            if c.welcomed {
                wake = wake.min(c.next_ping);
            }
        }
        if let Some(p) = &self.probing {
            wake = wake.min(p.next);
        }
        wake.max(now + Duration::from_micros(200))
    }

    fn handle(&mut self, m: Inbox) {
        match m {
            Inbox::Datagram { from, bytes, at } => self.datagram(from, &bytes, at),
            Inbox::Source(generation, e) => {
                if generation == self.generation {
                    self.source_event(e);
                }
            }
            Inbox::Attach(a) => self.attach(a, Instant::now()),
            Inbox::End => {
                events::info(Some(&self.mac), "按请求结束了会话".into());
                self.end(None);
            }
        }
    }

    fn update_status(&self) {
        let mut st = lock(&self.status);
        match &self.client {
            Some(c) => {
                st.device_id.clone_from(&c.device_id);
                st.device_name.clone_from(&c.device_name);
                st.attachment = Some(c.id);
                st.last_heard = c.last_heard;
            }
            None => {
                st.attachment = None;
                st.last_heard = None;
            }
        }
        st.kept_since = self.kept_since;
        st.keep = self.settings.keep;
        st.profile = self.profile;
        st.path = self.client.as_ref().and_then(|c| c.path);
        st.live = self.client.as_ref().and(self.live);
        st.ended = self.done;
    }

    fn attach(&mut self, a: Attach, now: Instant) {
        let event = match &self.client {
            Some(old) if old.id != a.id && old.device_id != a.device_id => Some(format!(
                "{} 接管了会话，{} 下线",
                a.device_name, old.device_name
            )),
            old => self
                .kept_since
                .filter(|_| self.source.is_some())
                .map(|since| {
                    let from = old.as_ref().and_then(|c| c.quiet_from).unwrap_or(since);
                    format!(
                        "{} 接上了保留的会话，断开了 {}",
                        a.device_name,
                        events::seconds(now.saturating_duration_since(from))
                    )
                }),
        };
        if let Some(text) = event {
            events::info(Some(&self.mac), text);
        }
        if let Some(mut old) = self.client.take() {
            if old.id != a.id {
                log::info!(
                    "{}: {} takes over from {}",
                    self.mac,
                    a.device_name,
                    old.device_name
                );
                // It won't be around for acknowledgements: send it plainly.
                let taken = api::encode(&GatewayMsg::TakenOver {
                    by: a.device_name.clone(),
                });
                for _ in 0..3 {
                    old.send(
                        &self.media,
                        &Body::Msg {
                            seq: wire::OOB_SEQ,
                            payload: &taken,
                        },
                    );
                    old.send(&self.media, &Body::Bye(ByeReason::TakenOver));
                }
                self.media.unroute(old.id);
            }
        }
        log::info!("{}: {} attaches", self.mac, a.device_name);
        if let Some(keep) = a.keep {
            self.settings.keep = keep;
        }
        self.media.route(a.id, self.tx.clone());
        self.client = Some(Client::new(a, now));
        self.history_dropped = 0;
        self.update_status();
    }

    fn datagram(&mut self, from: SocketAddr, bytes: &[u8], at: Instant) {
        let Ok(p) = wire::parse(bytes) else { return };
        let Some(c) = self.client.as_mut() else {
            return;
        };
        if p.header.session != c.id {
            return;
        }
        if let Body::Hello { token } = p.body {
            if token != c.token {
                return;
            }
            if c.peer != Some(from) {
                log::info!("{}: client at {from}", self.mac);
            }
            c.peer = Some(from);
            c.last_heard = Some(at);
            c.send(&self.media, &Body::Welcome);
            if !c.welcomed {
                c.welcomed = true;
                self.welcomed(at);
            } else if c.silent {
                self.came_back(at);
            }
            self.update_status();
            return;
        }
        if !c.welcomed {
            return;
        }
        if c.peer != Some(from) {
            // Same attachment from a new address: the client moved.
            log::info!("{}: client moved to {from}", self.mac);
            c.peer = Some(from);
        }
        c.last_heard = Some(at);
        if c.silent {
            self.came_back(at);
        }
        let c = self.client.as_mut().unwrap();
        match p.body {
            Body::Input { seq, states } => {
                let states = c.input.put(seq, &states);
                if let Some(source) = &self.source {
                    for s in states {
                        source.set_input(s);
                    }
                    self.neutral = false;
                }
            }
            Body::Feedback(f) => {
                c.loss.feedback(f.highest, f.received);
                c.estimate_kbps = (f.estimate_kbps > 0).then_some(f.estimate_kbps);
                c.receive_kbps = f.receive_kbps;
                c.overuse = f.delay_state == 1;
                let gap = c
                    .rtt
                    .map_or(Duration::from_millis(20), |r| r.max(MIN_REPAIR_GAP));
                for nack in &f.nacks {
                    if c.pacer.urgent_backlog() >= REPAIR_QUEUE {
                        c.count(|s| s.repairs_skipped += 1);
                        continue;
                    }
                    for s in c.video.repair(*nack, gap, at) {
                        let key = s.flags & FRAME_KEY != 0;
                        c.pacer.push_urgent(Queued {
                            item: Item::Shard(s),
                            at,
                            key,
                            last: false,
                        });
                    }
                }
                self.adapt(at);
            }
            Body::Msg { seq, payload } => {
                let (ready, next) = c.msgrx.put(seq, payload);
                c.send(&self.media, &Body::Ack { next });
                for m in ready {
                    match api::decode::<ClientMsg>(&m) {
                        Some(msg) => self.client_msg(msg, at),
                        None => log::warn!(
                            "{}: unknown message {}",
                            self.mac,
                            String::from_utf8_lossy(&m)
                        ),
                    }
                }
            }
            Body::Ack { next } => c.msgs.ack(next),
            Body::Ping => c.send(
                &self.media,
                &Body::Pong {
                    echo_us: p.header.time_us,
                },
            ),
            Body::Pong { echo_us } => {
                let now_us = c.epoch.elapsed().as_micros() as u32;
                let rtt = Duration::from_micros(u64::from(now_us.wrapping_sub(echo_us)));
                if rtt < Duration::from_secs(10) {
                    c.rtt = Some(rtt);
                }
            }
            Body::Bye(ByeReason::End) => {
                log::info!("{}: the client ends the session", self.mac);
                events::info(Some(&self.mac), format!("{} 结束了会话", c.device_name));
                self.end(None);
            }
            Body::Bye(_) => {
                log::info!("{}: the client detaches; keeping the session", self.mac);
                events::info(
                    Some(&self.mac),
                    format!(
                        "{} 断开，会话保留 {}",
                        c.device_name,
                        events::minutes(self.settings.keep)
                    ),
                );
                let c = self.client.take().unwrap();
                self.media.unroute(c.id);
                self.kept_since = Some(at);
                self.update_status();
            }
            Body::Hello { .. }
            | Body::Welcome
            | Body::Video(_)
            | Body::Audio { .. }
            | Body::Probe { .. } => {}
        }
    }

    /// The client said hello for the first time.
    fn welcomed(&mut self, now: Instant) {
        self.kept_since = None;
        if self.source.is_none() {
            let c = self.client.as_ref().unwrap();
            let req = c.profile_req;
            let auto = req.lines.is_none() || req.kbps.is_none();
            if auto && self.probing.is_none() && c.path != Some(PathHint::Lan) {
                self.start_probe(now);
            } else if self.probing.is_none() {
                let p = profile::choose(&req, self.measured_kbps, c.path);
                self.start_source(p);
            }
            return;
        }
        // Joining a running session: everything a decoder needs, then a
        // fresh keyframe.
        let mut msgs = Vec::new();
        if let Some(p) = self.profile {
            msgs.push(GatewayMsg::Profile(p));
        }
        if let Some(h) = self.audio_header {
            msgs.push(audio_header_msg(h));
        }
        if let Some(h) = &self.header {
            msgs.push(GatewayMsg::CodecHeader { hex: api::hex(h) });
        }
        if self.connected {
            msgs.push(GatewayMsg::Connected);
        } else if let Some(incorrect) = self.pin_wanted {
            msgs.push(GatewayMsg::PinNeeded { incorrect });
        }
        let c = self.client.as_mut().unwrap();
        for m in &msgs {
            c.msg(m);
        }
        self.request_keyframe(now, true);
    }

    /// Heard from again after going quiet.
    fn came_back(&mut self, now: Instant) {
        let c = self.client.as_mut().unwrap();
        c.silent = false;
        log::info!("{}: client back", self.mac);
        if self.kept_since.is_some() {
            let gone = c
                .quiet_from
                .map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
            events::info(
                Some(&self.mac),
                format!(
                    "{} 接上了保留的会话，断开了 {}",
                    c.device_name,
                    events::seconds(gone)
                ),
            );
        }
        self.kept_since = None;
        self.request_keyframe(now, true);
    }

    fn request_keyframe(&mut self, now: Instant, force: bool) {
        if !force
            && self
                .last_key_request
                .is_some_and(|at| now.saturating_duration_since(at) < KEY_REQUEST_EVERY)
        {
            return;
        }
        if let Some(s) = &self.source {
            self.last_key_request = Some(now);
            s.request_keyframe();
        }
    }

    fn client_msg(&mut self, msg: ClientMsg, now: Instant) {
        match msg {
            ClientMsg::Lost { first, last } => {
                let (Some(c), Some(source)) = (&self.client, &self.source) else {
                    return;
                };
                // The console's indices, for what's still in the history;
                // frames gone from it were dropped here and reported then.
                let mut ranges: Vec<(u16, u16)> = Vec::new();
                let mut n = first;
                // The history holds 256 frames at most.
                for _ in 0..256 {
                    if let Some(i) = c.video.ps5_index(n) {
                        match ranges.last_mut() {
                            Some((_, last)) if last.wrapping_add(1) == i => *last = i,
                            _ => ranges.push((i, i)),
                        }
                    }
                    if n == last {
                        break;
                    }
                    n = n.wrapping_add(1);
                }
                log::debug!(
                    "{}: client lost frames {first}..={last} (console {ranges:?})",
                    self.mac
                );
                for (a, b) in ranges {
                    source.report_lost(a, b);
                }
            }
            ClientMsg::Keyframe => self.request_keyframe(now, false),
            ClientMsg::ProbeResult { id, kbps, loss } => {
                if self.probing.as_ref().is_some_and(|p| p.id == id) {
                    log::info!(
                        "{}: probe {id}: {kbps} kbit/s, {:.0}% lost",
                        self.mac,
                        loss * 100.0
                    );
                    let measured = if loss > 0.3 { None } else { Some(kbps) };
                    self.finish_probe(measured);
                }
            }
            ClientMsg::Rebuild(req) => {
                let path = self.client.as_ref().and_then(|c| c.path);
                let p = profile::choose(&req, self.measured_kbps, path);
                log::info!("{}: rebuilding at {}", self.mac, profile::describe(&p));
                if let Some(c) = self.client.as_mut() {
                    c.msg(&GatewayMsg::Rebuilding { to: p });
                    c.profile_req = req;
                }
                self.source = None;
                self.start_source(p);
            }
            ClientMsg::LoginPin { pin } => {
                if let Some(s) = &self.source {
                    log::info!("{}: giving the login passcode the client sent", self.mac);
                    s.set_login_pin(&pin);
                    self.pin_wanted = None;
                }
            }
        }
    }

    fn start_probe(&mut self, now: Instant) {
        self.probe_id = self.probe_id.wrapping_add(1);
        let id = self.probe_id;
        let gap =
            Duration::from_secs_f64((MAX_DATAGRAM * 8) as f64 / (f64::from(PROBE_KBPS) * 1000.0));
        if let Some(c) = self.client.as_mut() {
            c.msg(&GatewayMsg::Probe {
                id,
                count: PROBE_COUNT,
                kbps: PROBE_KBPS,
            });
        }
        log::info!("{}: probing the way to the client", self.mac);
        self.probing = Some(Probing {
            id,
            count: PROBE_COUNT,
            sent: 0,
            // Let the announcement get there first.
            next: now + Duration::from_millis(10),
            gap,
            deadline: now + PROBE_TIMEOUT,
        });
    }

    fn finish_probe(&mut self, measured: Option<u32>) {
        self.probing = None;
        self.measured_kbps = measured;
        let Some(c) = &self.client else { return };
        let p = profile::choose(&c.profile_req, measured, c.path);
        self.start_source(p);
    }

    fn start_source(&mut self, p: Profile) {
        self.generation += 1;
        self.connected = false;
        self.saved_pin_tried = false;
        self.pin_wanted = None;
        self.header = None;
        self.audio_header = None;
        self.profile = Some(p);
        let generation = self.generation;
        let tx = self.tx.clone();
        let sink = Box::new(move |e| {
            let _ = tx.send(Inbox::Source(generation, e));
        });
        log::info!(
            "{}: starting the console session at {}",
            self.mac,
            profile::describe(&p)
        );
        let started: anyhow::Result<Box<dyn Source>> = match &self.console {
            Console::Real {
                addr, registration, ..
            } => ChiakiSource::start(addr, registration, &p, self.settings.log.clone(), sink)
                .map(|s| Box::new(s) as Box<dyn Source>),
            Console::Fake => Ok(Box::new(FakeSource::start(&p, sink))),
        };
        match started {
            Ok(s) => {
                self.source = Some(s);
                if let Some(c) = self.client.as_mut() {
                    c.msg(&GatewayMsg::Profile(p));
                    c.pacer.rate_bps = initial_rate(&p);
                    let text = if self.generation > 1 {
                        format!("{} 换成 {}", c.device_name, events::profile(&p))
                    } else {
                        format!(
                            "{} 开始串流，{}{}",
                            c.device_name,
                            events::profile(&p),
                            c.path
                                .map(|p| format!("，{}", events::path(p)))
                                .unwrap_or_default()
                        )
                    };
                    events::info(Some(&self.mac), text);
                }
            }
            Err(e) => {
                log::error!(target: events::SAID, "{}: {e:#}", self.mac);
                events::error(Some(&self.mac), format!("连不上 PS5：{e:#}"));
                self.end(Some(format!("{e:#}")));
            }
        }
        self.update_status();
    }

    fn source_event(&mut self, e: SourceEvent) {
        let now = Instant::now();
        match e {
            SourceEvent::Connected => {
                log::info!("{}: the console is streaming", self.mac);
                self.connected = true;
                self.pin_wanted = None;
                if let Some(c) = self.client.as_mut().filter(|c| c.welcomed) {
                    c.msg(&GatewayMsg::Connected);
                }
            }
            SourceEvent::Header(h) => {
                if let Some(c) = self.client.as_mut().filter(|c| c.welcomed) {
                    c.msg(&GatewayMsg::CodecHeader { hex: api::hex(&h) });
                }
                self.header = Some(h);
            }
            SourceEvent::Frame {
                data,
                ps5_index,
                key,
                recovered,
            } => {
                let Some(c) = self.client.as_mut().filter(|c| c.live()) else {
                    return;
                };
                c.count(|s| s.frames_in += 1);
                if !key && c.pacer.backlog() >= ADMIT_WITHIN {
                    // Never numbered, so the client sees no gap to wait
                    // on; the console re-references past it.
                    c.dropped(now);
                    if let Some(s) = &self.source {
                        s.report_lost(ps5_index, ps5_index);
                    }
                    return;
                }
                let flags =
                    if key { FRAME_KEY } else { 0 } | if recovered { FRAME_RECOVERED } else { 0 };
                let shards = c.video.frame(&data, ps5_index, flags, now);
                let n = shards.len();
                for (i, s) in shards.into_iter().enumerate() {
                    c.pacer.push(Queued {
                        item: Item::Shard(s),
                        at: now,
                        key,
                        last: i + 1 == n,
                    });
                }
            }
            SourceEvent::AudioHeader(h) => {
                if let Some(c) = self.client.as_mut().filter(|c| c.welcomed) {
                    c.msg(&audio_header_msg(h));
                }
                self.audio_header = Some(h);
            }
            SourceEvent::Audio(opus) => {
                if let Some(c) = self.client.as_mut().filter(|c| c.live()) {
                    let (seq, frames) = c.audio.frame(&opus);
                    let frames: Vec<Vec<u8>> = frames.iter().map(|f| f.to_vec()).collect();
                    let frames: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
                    c.send(&self.media, &Body::Audio { seq, frames });
                }
            }
            SourceEvent::Rumble(left, right) => {
                if let Some(c) = self.client.as_mut().filter(|c| c.live()) {
                    c.msg(&GatewayMsg::Rumble { left, right });
                }
            }
            SourceEvent::PinNeeded { incorrect } => {
                if let Console::Real {
                    login_pin: Some(pin),
                    ..
                } = &self.console
                    && !incorrect
                    && !self.saved_pin_tried
                    && let Some(s) = &self.source
                {
                    self.saved_pin_tried = true;
                    log::info!("{}: giving the saved login passcode", self.mac);
                    events::info(
                        Some(&self.mac),
                        "PS5 要登录密码，用网关记住的那个解锁".into(),
                    );
                    s.set_login_pin(pin);
                    return;
                }
                log::info!(
                    "{}: the console wants the login passcode{}",
                    self.mac,
                    if incorrect {
                        " (the last one was wrong)"
                    } else {
                        ""
                    }
                );
                events::info(
                    Some(&self.mac),
                    if incorrect {
                        "PS5 说登录密码不对，请客户端重新输入"
                    } else {
                        "PS5 要登录密码，请客户端输入"
                    }
                    .into(),
                );
                self.pin_wanted = Some(incorrect);
                if let Some(c) = self.client.as_mut().filter(|c| c.welcomed) {
                    c.msg(&GatewayMsg::PinNeeded { incorrect });
                }
            }
            SourceEvent::Quit(reason) => {
                log::info!(
                    "{}: console session over: {}",
                    self.mac,
                    reason.as_deref().unwrap_or("normally")
                );
                match &reason {
                    Some(r) => events::error(Some(&self.mac), format!("PS5 那边的会话断了：{r}")),
                    None => events::info(Some(&self.mac), "PS5 那边的会话结束了".into()),
                }
                self.source = None;
                self.end(reason);
            }
        }
    }

    /// Parity and pacing follow the feedback; a way that falls short for a
    /// while gets a step down suggested.
    fn adapt(&mut self, now: Instant) {
        let Some(p) = self.profile else { return };
        let Some(c) = self.client.as_mut() else {
            return;
        };
        let base = base_parity(c.protection);
        let parity = if c.path == Some(PathHint::Derp) {
            // Over TCP, nothing is lost on the way: parity only costs.
            base_parity(Protection::Low)
        } else {
            (base + 2.0 * c.loss.loss as f32).clamp(base, 0.6)
        };
        c.video.set_parity(parity);
        let bitrate = f64::from(p.kbps) * 1000.0;
        // Never below what the stream needs with its parity, and some room
        // for keyframes: a way that can't take that gets a step down, not
        // a queue.
        let floor = bitrate * f64::from(1.0 + parity) * 1.3;
        c.pacer.rate_bps = match c.estimate_kbps {
            Some(e) => (f64::from(e) * 1000.0 * 1.5).clamp(floor, (bitrate * 3.0).max(floor)),
            None => initial_rate(&p).max(floor),
        };

        let dropping = c
            .last_drop
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(1));
        let short = (c.overuse
            && c.estimate_kbps
                .is_some_and(|e| f64::from(e) < 0.85 * f64::from(p.kbps)))
            || c.loss.loss > 0.1
            || dropping;
        if !short {
            c.short_since = None;
            return;
        }
        let since = *c.short_since.get_or_insert(now);
        let due = now.saturating_duration_since(since) >= SHORT_FOR
            && c.suggested
                .is_none_or(|at| now.saturating_duration_since(at) >= SUGGEST_EVERY);
        if due && let Some(to) = profile::lower(&p) {
            log::info!(
                "{}: the way carries about {} kbit/s; suggesting {}",
                self.mac,
                c.receive_kbps,
                profile::describe(&to)
            );
            c.suggested = Some(now);
            c.count(|s| s.suggestions += 1);
            let measured = c.receive_kbps;
            events::warn(
                Some(&self.mac),
                format!(
                    "这条路带不动 {}（实测 {}），建议 {} 降到 {}",
                    events::mbps(p.kbps),
                    events::mbps(measured),
                    c.device_name,
                    events::profile(&to)
                ),
            );
            c.msg(&GatewayMsg::SuggestDowngrade {
                to,
                measured_kbps: measured,
            });
        }
    }

    fn tick(&mut self, now: Instant) {
        // Probe datagrams, back to back at the probe's rate.
        if let Some(p) = self.probing.as_mut() {
            if now >= p.deadline {
                log::info!("{}: no probe result; going by the path", self.mac);
                self.finish_probe(None);
            } else if let Some(c) = self.client.as_mut() {
                while p.sent < p.count && p.next <= now {
                    c.send(
                        &self.media,
                        &Body::Probe {
                            id: p.id,
                            index: p.sent,
                            count: p.count,
                        },
                    );
                    p.sent += 1;
                    p.next += p.gap;
                }
            }
        }

        let mut lost_frames: Vec<(u16, u16)> = Vec::new();
        if let Some(c) = self.client.as_mut() {
            if c.welcomed {
                let quiet = c
                    .last_heard
                    .map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
                if quiet >= SILENT_AFTER && !c.silent {
                    log::info!("{}: client quiet; holding video", self.mac);
                    c.silent = true;
                    c.quiet_from = c.last_heard;
                    c.pacer.clear();
                }
                if quiet >= GONE_AFTER && self.kept_since.is_none() {
                    log::info!("{}: client gone; keeping the session", self.mac);
                    events::warn(
                        Some(&self.mac),
                        format!(
                            "{} {} 秒没有回包，先保留会话 {}",
                            c.device_name,
                            quiet.as_secs(),
                            events::minutes(self.settings.keep)
                        ),
                    );
                    self.kept_since = Some(now);
                }
                if now >= c.next_ping && !c.silent {
                    c.send(&self.media, &Body::Ping);
                    c.next_ping = now + PING_EVERY;
                }
            } else if now.saturating_duration_since(c.attached_at) >= HELLO_TIMEOUT
                && self.source.is_none()
            {
                log::info!("{}: the client never said hello", self.mac);
                self.done = true;
            }
            let resend = c.resend_after();
            for (seq, payload) in c.msgs.due(now, resend) {
                c.send(
                    &self.media,
                    &Body::Msg {
                        seq,
                        payload: &payload,
                    },
                );
            }
            lost_frames = pace(c, &self.media, now);
            let since = *c.stats.since.get_or_insert(now);
            if now.saturating_duration_since(since) >= STATS_EVERY {
                let secs = now.saturating_duration_since(since).as_secs_f64();
                let st = &c.stats;
                let tx = c.video.stats();
                log::info!(
                    "{}: {:.1} fps in, {:.1} out, {:.2} Mbit/s; to the wire avg {:.1} ms max {:.1} ms; \
                     loss {:.1}%, rtt {}, estimate {}, parity {:.0}%, pacing {:.1} Mbit/s, \
                     repairs {} (skipped {}), dropped {}",
                    self.mac,
                    st.frames_in as f64 / secs,
                    st.frames_out as f64 / secs,
                    st.bytes as f64 * 8.0 / secs / 1e6,
                    if st.frames_out > 0 {
                        st.send_total.as_secs_f64() * 1e3 / st.frames_out as f64
                    } else {
                        0.0
                    },
                    st.send_max.as_secs_f64() * 1e3,
                    c.loss.loss * 100.0,
                    c.rtt
                        .map_or("-".into(), |r| format!("{:.1} ms", r.as_secs_f64() * 1e3)),
                    c.estimate_kbps
                        .map_or("-".into(), |e| format!("{:.1} Mbit/s", f64::from(e) / 1e3)),
                    c.video.parity() * 100.0,
                    c.pacer.rate_bps / 1e6,
                    tx.repair_shards - st.repairs_before,
                    st.repairs_skipped,
                    st.dropped,
                );
                if st.frames_out > 0 {
                    c.send_avg_ms =
                        (st.send_total.as_secs_f64() * 1e3 / st.frames_out as f64) as f32;
                    c.send_max_ms = (st.send_max.as_secs_f64() * 1e3) as f32;
                }
                c.stats = Stats {
                    since: Some(now),
                    repairs_before: tx.repair_shards,
                    ..Stats::default()
                };
            }
        } else if self.kept_since.is_none() {
            self.kept_since = Some(now);
        }
        if !lost_frames.is_empty()
            && let Some(s) = &self.source
        {
            for (a, b) in lost_frames {
                s.report_lost(a, b);
            }
        }

        // Watchdog.
        let heard_lately = self.client.as_ref().is_some_and(|c| {
            c.last_heard
                .is_some_and(|at| now.saturating_duration_since(at) < INPUT_TIMEOUT)
        });
        if !heard_lately && !self.neutral {
            if let Some(s) = &self.source {
                log::info!(
                    "{}: nothing from the client for {INPUT_TIMEOUT:?}; letting go of the controller",
                    self.mac
                );
                s.set_input(PadState::IDLE);
            }
            if let Some(c) = self.client.as_mut() {
                // Whatever comes next is applied in full.
                c.input.reset();
            }
            self.neutral = true;
        }

        if let Some(since) = self.kept_since
            && now.saturating_duration_since(since) >= self.settings.keep
        {
            log::info!(
                "{}: kept for {:?} with nobody back; ending it",
                self.mac,
                self.settings.keep
            );
            events::info(
                Some(&self.mac),
                format!(
                    "保留了 {}，没人回来，会话结束",
                    events::minutes(self.settings.keep)
                ),
            );
            self.end(None);
        }
        if now >= self.next_sample {
            self.next_sample = (self.next_sample + SAMPLE_EVERY).max(now);
            self.sample(now);
        }
        self.update_status();
    }

    /// A second of the stream, for the ops page.
    fn sample(&mut self, now: Instant) {
        let live = self.client.as_mut().map(|c| (c.take_second(now), c.live()));
        self.live = live.map(|(l, _)| l);
        let attached = live.is_some_and(|(_, on)| on);
        let l = live.map(|(l, _)| l).unwrap_or_default();
        let dropped_before = self.history_dropped;
        self.history_dropped = l.dropped;
        let sample = Sample {
            at: SystemTime::now(),
            attached,
            fps_in: l.fps_in,
            fps_out: l.fps_out,
            kbps: l.kbps,
            estimate_kbps: l.estimate_kbps.filter(|_| attached),
            loss: l.loss,
            rtt_ms: l.rtt_ms.filter(|_| attached),
            dropped: l
                .dropped
                .saturating_sub(dropped_before)
                .min(u64::from(u32::MAX)) as u32,
        };
        let mut h = lock(&self.history);
        if h.len() >= HISTORY {
            h.pop_front();
        }
        h.push_back(sample);
    }

    fn end(&mut self, reason: Option<String>) {
        if let Some(mut c) = self.client.take() {
            let ended = api::encode(&GatewayMsg::Ended {
                reason: reason.clone(),
            });
            for _ in 0..3 {
                c.send(
                    &self.media,
                    &Body::Msg {
                        seq: wire::OOB_SEQ,
                        payload: &ended,
                    },
                );
                c.send(&self.media, &Body::Bye(ByeReason::Ended));
            }
            self.media.unroute(c.id);
        }
        self.done = true;
    }

    fn shutdown(&mut self) {
        if let Some(c) = self.client.take() {
            self.media.unroute(c.id);
        }
        // chiaki says goodbye to the console here.
        self.source = None;
        self.done = true;
        self.update_status();
        log::info!("{}: session over", self.mac);
    }
}

fn audio_header_msg(h: AudioHeader) -> GatewayMsg {
    GatewayMsg::AudioHeader {
        channels: h.channels,
        bits: h.bits,
        rate: h.rate,
        frame_size: h.frame_size,
    }
}

/// Twice the stream's bitrate until there's an estimate: a frame goes out in
/// half a frame time, and bursts stay short.
fn initial_rate(p: &Profile) -> f64 {
    (f64::from(p.kbps) * 1000.0 * 2.0).max(8e6)
}

/// Sends what the pacer allows now. Returns the console's indices of frames
/// dropped for waiting too long, to report as lost.
fn pace(c: &mut Client, media: &Media, now: Instant) -> Vec<(u16, u16)> {
    let mut dropped: Vec<(u16, u16)> = Vec::new();
    // Old frames go, whole: the client gives them up as lost. (Admission
    // keeps this rare; it's for keyframes and sudden slowdowns.)
    while let Some(q) = c.pacer.queue.front() {
        let limit = if q.key { KEY_QUEUE_AGE } else { QUEUE_AGE };
        if now.saturating_duration_since(q.at) < limit {
            break;
        }
        let Item::Shard(s) = &q.item;
        let frame = s.frame;
        let ps5 = s.ps5_index;
        while c
            .pacer
            .queue
            .front()
            .is_some_and(|q| matches!(&q.item, Item::Shard(s) if s.frame == frame))
        {
            c.pacer.pop_queue();
        }
        c.video.forget(frame);
        c.dropped(now);
        match dropped.last_mut() {
            Some((_, last)) if last.wrapping_add(1) == ps5 => *last = ps5,
            _ => dropped.push((ps5, ps5)),
        }
    }
    if !dropped.is_empty() {
        log::debug!(
            "dropped {} frame(s) that waited too long to go out",
            dropped.len()
        );
    }
    while c
        .pacer
        .urgent
        .front()
        .is_some_and(|q| now.saturating_duration_since(q.at) >= REPAIR_AGE)
    {
        c.pacer.pop_urgent();
    }
    // A little credit for idle time, no more: bursts stay short.
    let floor = now - Duration::from_millis(2).min(now.saturating_duration_since(c.epoch));
    if c.pacer.next < floor {
        c.pacer.next = floor;
    }
    while c.pacer.next <= now {
        let Some(q) = c.pacer.pop_urgent().or_else(|| c.pacer.pop_queue()) else {
            break;
        };
        let len = q.wire_len();
        let Item::Shard(s) = &q.item;
        c.send(media, &s.body());
        c.count(|s| s.bytes += len as u64);
        if q.last {
            let took = now.saturating_duration_since(q.at);
            c.count(|s| {
                s.frames_out += 1;
                s.send_total += took;
                s.send_max = s.send_max.max(took);
            });
        }
        c.pacer.next += c.pacer.time_for(len);
    }
    dropped
}
