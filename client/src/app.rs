// SPDX-License-Identifier: AGPL-3.0-only
//! The window's root view: which screen is up, the calls into `backend`
//! (run on the background executor), and the sidebar shell around the pages
//! in `pages/`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext as _, Context, Entity, FocusHandle, FontWeight, Hsla, IntoElement,
    KeyDownEvent, KeyUpEvent, ParentElement, Render, SharedString, Styled, Subscription, Task,
    Window, div, prelude::*, px,
};
use gpui_component::input::{InputEvent, InputState, OtpEvent, OtpState};
use gpui_component::notification::Notification;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::searchable_list::SearchableVec;
use gpui_component::select::{SelectEvent, SelectState};
use gpui_component::{IconName, IndexPath, WindowExt as _, h_flex, v_flex};

use crate::backend::{self, Backend};
use crate::model::*;
use crate::stream::{self, Stream, StreamEvent, StreamRequest, StreamStats};
use crate::theme as t;
use crate::ui;

pub use crate::backend::WAKE_TIMEOUT;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Hosts,
    Settings,
    Diagnostics,
    About,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Screen {
    /// Pick the gateway ("连接网关" on the hosts page).
    Gateway,
    Main(Page),
    Pair,
    /// Waking the console before the stream.
    Connecting,
    /// Stands in for the stream until the video pipeline is wired in.
    Streaming,
    /// One session's report, reached from 诊断 or when a stream ends.
    Report,
}

pub type Choice = Entity<SelectState<SearchableVec<SharedString>>>;

/// The executor's clock: real time when running, simulated in tests.
pub fn now(cx: &gpui::App) -> Instant {
    cx.background_executor().now()
}

pub struct Step {
    pub title: &'static str,
    pub detail: SharedString,
    pub took: Option<Duration>,
}

pub enum ConnectFailure {
    /// The console didn't wake within `WAKE_TIMEOUT`.
    NotReady,
    Other(SharedString),
    /// Awake, but the stream didn't start.
    Stream(SharedString),
}

/// A stream from `backend.start_stream`, from the connecting page on.
pub struct Live {
    pub host: usize,
    pub stream: Box<dyn Stream>,
    /// The picture is on our own plane under the window (Wayland); without
    /// it the stream screen says why there is no picture.
    pub video: bool,
    /// The connect attempt that started it.
    id: u64,
}

/// Give up on a connecting step after this long (chiaki's own login
/// timeout is shorter; this catches a stream that never shows a picture).
const STREAM_STEP_TIMEOUT: Duration = Duration::from_secs(30);
/// The HUD says how to open the menu for this long after the picture comes.
const MENU_HINT_FOR: Duration = Duration::from_secs(10);

pub struct Connect {
    pub host: usize,
    pub steps: Vec<Step>,
    pub current: usize,
    pub since: Instant,
    pub failed: Option<ConnectFailure>,
    /// The console's user has a login passcode and the console asked for it.
    pub passcode: Option<Passcode>,
    /// Tells a late result from the current attempt's.
    id: u64,
    cancel: Arc<AtomicBool>,
}

/// Logging in to a console whose user has a login passcode: the console
/// waits at login until it gets the right one, so this step has no timeout
/// while it is being typed.
pub enum Passcode {
    /// Sent the one remembered on this computer.
    Remembered,
    /// Waiting for it to be typed; with why, after one was turned down.
    Asking { wrong: Option<&'static str> },
    /// Typed and sent; remembered once the console takes it, if asked to.
    Sent { pin: String, remember: bool },
}

impl Drop for Connect {
    /// Stops the wakeup loop on the background thread.
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// The stream's link to the gateway, by the requirements' interruption
/// levels: a short break freezes the picture (L3), a long one has the gateway
/// hold the session while we reconnect (L4). Until the stream pipeline and
/// the gateway are wired in, nothing but the tests leaves `Playing`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Link {
    Playing,
    /// No data since `since`. Only the badge shows for the first
    /// `PANEL_AFTER`. `heals` is when the network comes back by itself.
    Lost {
        since: Instant,
        heals: Option<Instant>,
    },
    /// Back on the network, resuming with the session token.
    Resuming { since: Instant, until: Instant },
    /// The picture is back; the badge says so until `until`.
    Recovered { cut: Duration, until: Instant },
    /// The gateway stopped holding the session after `played` of play.
    Expired {
        played: Duration,
        reconnecting: Option<Instant>,
    },
}

/// The reconnect panel replaces the badge after this long (L3 → L4).
pub const PANEL_AFTER: Duration = Duration::from_secs(3);
/// Stand-ins for the gateway's answers, until there is one: resuming with
/// the session token (FR-INT-06: within 1 s), a new session after the old
/// one expired, and ending another device's stream before taking over.
const RESUME_TAKES: Duration = Duration::from_millis(1200);
const RECONNECT_TAKES: Duration = Duration::from_secs(2);
const TAKEOVER_TAKES: Duration = Duration::from_millis(800);

pub struct Session {
    pub host: usize,
    pub started: Instant,
    pub cuts: u32,
    /// When the last break began, "20:31".
    pub last_cut: Option<String>,
    pub link: Link,
}

/// Our stream ended because another device took the console over.
pub struct Ended {
    pub host: usize,
    pub by: String,
    /// "20:41"
    pub at: String,
    pub minutes: u64,
}

#[derive(Default)]
pub enum PairStage {
    #[default]
    Editing,
    Busy,
    Failed(PairError),
    Done(SharedString),
}

#[derive(Default)]
pub struct Pair {
    /// Index into `AppView::pair_candidates()`; one past the end is "按地址添加".
    pub choice: usize,
    pub stage: PairStage,
    pub error: Option<SharedString>,
    pub psn: PsnLogin,
}

/// "用 PSN 登录获取": Sony's sign-in page is open in the browser, and the
/// address it ends on is pasted back here (see crates/psn).
#[derive(Default)]
pub struct PsnLogin {
    pub stage: PsnStage,
    /// "已填入 Someone 的账号 ID", and the ID, until the ID is edited.
    pub filled: Option<(SharedString, SharedString)>,
    /// Bumped on every open, fetch and cancel, so a late answer from an
    /// earlier try is dropped.
    attempt: u64,
    /// The address box's text as of its last change. A paste into an empty
    /// box is taken straight away; typing isn't.
    typed: SharedString,
}

#[derive(Default)]
pub enum PsnStage {
    #[default]
    Closed,
    /// The browser is open; waiting for the address.
    Waiting,
    Busy,
    Failed(psn::Error),
}

/// Calls into the backend that are under way.
#[derive(Default)]
pub struct Busy {
    pub rediscover: bool,
    pub recheck: bool,
    pub waking: Option<usize>,
    pub tailscale: bool,
    /// Taking a console over from another device.
    pub taking: Option<(usize, Instant)>,
}

pub struct Inputs {
    pub gateway_addr: Entity<InputState>,
    pub pair_addr: Entity<InputState>,
    pub account: Entity<InputState>,
    /// The address Sony's sign-in ends on, pasted back.
    pub psn_redirect: Entity<InputState>,
    pub pin: Entity<OtpState>,
    /// The console user's login passcode, when the console asks for it.
    pub login_pin: Entity<OtpState>,
    pub cut_ms: Entity<InputState>,
    pub resolution: Choice,
    pub bitrate: Choice,
    pub codec: Choice,
    pub jitter: Choice,
    pub keep: Choice,
    pub host_interp: Choice,
}

pub struct AppView {
    pub backend: Arc<dyn Backend>,
    pub screen: Screen,
    /// None until the gateway exists (M1); the tests set one.
    pub gateway: Option<Gateway>,
    pub tailscale: Tailscale,
    pub devices: Vec<TsDevice>,
    /// The pairings on this computer.
    pub registered: Vec<Registered>,
    /// The last discovery's answers; None before the first finishes.
    pub found: Option<Vec<Found>>,
    pub hosts: Vec<Host>,
    pub settings: Settings,
    /// The environment checks; None before the first run finishes.
    pub env: Option<Environment>,
    pub checked_at: Option<Instant>,
    /// Host whose "接管" dialog is open.
    pub takeover: Option<usize>,
    /// Host whose "删除" dialog is open.
    pub forgetting: Option<usize>,
    pub connect: Option<Connect>,
    /// While on the stream screen.
    pub session: Option<Session>,
    /// The stream itself, from connecting to disconnecting.
    pub live: Option<Live>,
    /// The stream menu (串流菜单, Esc or Ctrl+Alt+M) is open.
    pub stream_menu: bool,
    /// Remember a login passcode once the console takes it ("记住").
    pub remember_passcode: bool,
    /// Until when the HUD says how to open the menu (and leave).
    menu_hint_until: Option<Instant>,
    /// Holds keyboard focus on the stream screen, for the keys-as-gamepad.
    pub stream_focus: FocusHandle,
    /// Keys held down that stand in for gamepad buttons.
    held_keys: Vec<SharedString>,
    /// The gamepad the stream reads, by name.
    pub gamepad: Option<String>,
    pub stats: StreamStats,
    stats_at: Option<Instant>,
    /// `--connect`: connect once the first discovery says whether the
    /// console is on.
    autoconnect: bool,
    /// The "串流已结束" dialog after a takeover.
    pub ended: Option<Ended>,
    /// The last session's report; none until the stream records sessions.
    pub report: Option<SessionReport>,
    pub pair: Pair,
    pub gateway_error: Option<SharedString>,
    /// The last diagnostics export: where it went and its size, or why not.
    pub export: Option<Result<(PathBuf, u64), SharedString>>,
    pub cut_ms_error: Option<SharedString>,
    pub busy: Busy,
    pub inputs: Inputs,
    /// Focused while a dialog is open, so Escape reaches it.
    pub dialog_focus: FocusHandle,
    /// We went fullscreen for the stream, so leave it when it ends.
    entered_fullscreen: bool,
    next_id: u64,
    last_countdown: Option<u64>,
    /// For "2 分钟前" on the diagnostics page.
    last_checked_minutes: u64,
    _ticker: Task<()>,
    _subscriptions: Vec<Subscription>,
}

/// GPUI's Wayland surface, for the stream's picture; None elsewhere (X11,
/// the tests' window).
fn video_surface(window: &Window) -> Option<stream::Surface> {
    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    let wh = HasWindowHandle::window_handle(window).ok()?;
    let dh = HasDisplayHandle::display_handle(window).ok()?;
    match (wh.as_raw(), dh.as_raw()) {
        (RawWindowHandle::Wayland(w), RawDisplayHandle::Wayland(d)) => Some(stream::Surface {
            display: d.display.as_ptr(),
            surface: w.surface.as_ptr(),
        }),
        _ => None,
    }
}

/// What 画质 asks the console for.
pub fn quality(s: &Settings) -> stream::Quality {
    use chiaki::session::Codec;
    stream::Quality {
        lines: s.resolution,
        kbps: s.bitrate_kbps,
        fps: s.fps,
        codec: match s.codec {
            CodecPref::Auto => None,
            CodecPref::Hevc => Some(Codec::H265),
            CodecPref::H264 => Some(Codec::H264),
        },
    }
}

fn choice(
    items: impl IntoIterator<Item = SharedString>,
    selected: usize,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> Choice {
    let items = SearchableVec::new(items.into_iter().collect::<Vec<_>>());
    cx.new(|cx| SelectState::new(items, Some(IndexPath::new(selected)), window, cx))
}

fn labels(items: &[&'static str]) -> Vec<SharedString> {
    items.iter().map(|s| SharedString::from(*s)).collect()
}

impl AppView {
    pub fn new(
        backend: Arc<dyn Backend>,
        args: Args,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = Settings::default();
        let keep_ix = KEEP_MINUTES
            .iter()
            .position(|&m| m == settings.keep_minutes)
            .unwrap_or(1);
        let inputs = Inputs {
            gateway_addr: cx
                .new(|cx| InputState::new(window, cx).placeholder("home-gw、100.x.y.z 或 192.168.x.y")),
            pair_addr: cx.new(|cx| InputState::new(window, cx).placeholder("192.168.1.40")),
            account: cx.new(|cx| {
                InputState::new(window, cx).placeholder("Base64（如 AbCdEfGh123=）或数字 ID")
            }),
            psn_redirect: cx.new(|cx| {
                InputState::new(window, cx).placeholder(format!("{}?code=…", psn::REDIRECT))
            }),
            pin: cx.new(|cx| OtpState::new(8, window, cx)),
            login_pin: cx.new(|cx| OtpState::new(4, window, cx).masked(true)),
            cut_ms: cx.new(|cx| {
                InputState::new(window, cx).default_value(settings.cut_ms.to_string())
            }),
            resolution: choice(labels(&RESOLUTIONS), 0, window, cx),
            bitrate: choice(labels(&BITRATES), 0, window, cx),
            codec: choice(labels(&CODECS), 0, window, cx),
            jitter: choice(labels(&JITTER_CAPS), 0, window, cx),
            keep: choice(
                KEEP_MINUTES.iter().map(|m| format!("{m} 分钟").into()),
                keep_ix,
                window,
                cx,
            ),
            host_interp: choice(Interp::ALL.iter().map(|i| i.label().into()), 0, window, cx),
        };

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &inputs.cut_ms,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = state.read(cx).value();
                    match text.trim().parse::<u32>() {
                        Ok(ms) if CUT_MS_RANGE.contains(&ms) => {
                            this.settings.cut_ms = ms;
                            this.cut_ms_error = None;
                        }
                        _ => {
                            this.cut_ms_error = Some(
                                format!(
                                    "填 {} 到 {} 之间的整数",
                                    CUT_MS_RANGE.start(),
                                    CUT_MS_RANGE.end()
                                )
                                .into(),
                            )
                        }
                    }
                    cx.notify();
                }
            },
        ));
        // 画质 and 抖动缓冲上限: each list's label picks its value.
        type Pick = fn(&mut Settings, usize);
        let picks: [(&Choice, &'static [&'static str], Pick); 4] = [
            (&inputs.resolution, &RESOLUTIONS, |s, i| s.resolution = RESOLUTION_LINES[i]),
            (&inputs.bitrate, &BITRATES, |s, i| s.bitrate_kbps = BITRATE_KBPS[i]),
            (&inputs.codec, &CODECS, |s, i| s.codec = CODEC_PREFS[i]),
            (&inputs.jitter, &JITTER_CAPS, |s, i| s.jitter_cap_ms = JITTER_CAP_MS[i]),
        ];
        for (input, labels, pick) in picks {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, _, event: &SelectEvent<SearchableVec<SharedString>>, _, cx| {
                    if let SelectEvent::Confirm(Some(value)) = event
                        && let Some(i) = labels.iter().position(|l| *l == value.as_ref())
                    {
                        pick(&mut this.settings, i);
                        cx.notify();
                    }
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &inputs.keep,
            window,
            |this, _, event: &SelectEvent<SearchableVec<SharedString>>, _, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    if let Some(m) = KEEP_MINUTES
                        .iter()
                        .find(|m| value.as_ref() == format!("{m} 分钟"))
                    {
                        this.settings.keep_minutes = *m;
                        cx.notify();
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &inputs.host_interp,
            window,
            |this, _, event: &SelectEvent<SearchableVec<SharedString>>, _, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    let picked = Interp::ALL.into_iter().find(|i| i.label() == value.as_ref());
                    if let (Some(picked), Some(host)) = (picked, this.primary_host()) {
                        this.hosts[host].interp = Some(picked);
                        cx.notify();
                    }
                }
            },
        ));
        for input in [&inputs.account, &inputs.pair_addr] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) && this.pair.error.is_some() {
                        this.pair.error = None;
                        cx.notify();
                    }
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &inputs.account,
            window,
            |this, state, event: &InputEvent, _, cx| {
                // Edited by hand: no longer what PSN said.
                let edited = matches!(&this.pair.psn.filled, Some((_, id)) if *id != state.read(cx).value());
                if matches!(event, InputEvent::Change) && edited {
                    this.pair.psn.filled = None;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &inputs.psn_redirect,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                // Also sent when the text stays the same (after Enter).
                InputEvent::Change => {
                    let text = state.read(cx).value();
                    let before = std::mem::replace(&mut this.pair.psn.typed, text.clone());
                    if text == before {
                        return;
                    }
                    let pasted = before.is_empty();
                    if matches!(this.pair.psn.stage, PsnStage::Failed(_)) {
                        this.pair.psn.stage = PsnStage::Waiting;
                        cx.notify();
                    }
                    if pasted && psn::code_from_redirect(&text).is_ok() {
                        this.fetch_psn_account(window, cx);
                    }
                }
                InputEvent::PressEnter { .. } => this.fetch_psn_account(window, cx),
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &inputs.login_pin,
            window,
            |this, _, event: &OtpEvent, window, cx| match event {
                OtpEvent::Complete => this.submit_passcode(window, cx),
                OtpEvent::Change => cx.notify(),
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &inputs.gateway_addr,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change if this.gateway_error.is_some() => {
                    this.gateway_error = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.connect_manual_gateway(cx),
                _ => {}
            },
        ));

        // Keys held when the window loses focus never see their release.
        subscriptions.push(cx.observe_window_activation(window, |this, window, _| {
            if !window.is_window_active() {
                this.release_keys();
            }
        }));
        // The picture's surface hangs off this window's: take it down first.
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            if let Some(view) = weak.upgrade() {
                view.update(cx, |view, _| view.live = None);
            }
            true
        });

        let ticker = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                if this
                    .update_in(cx, |this, window, cx| this.tick(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let screen = match args.page.as_deref() {
            Some("gateway") => Screen::Gateway,
            Some("settings") => Screen::Main(Page::Settings),
            Some("diagnostics") => Screen::Main(Page::Diagnostics),
            Some("about") => Screen::Main(Page::About),
            Some("pair") => Screen::Pair,
            Some("report") => Screen::Report,
            _ => Screen::Main(Page::Hosts),
        };
        let registered = backend::registered_or_log(&*backend);
        let hosts = merge_hosts(&registered, None, Vec::new());

        let mut view = AppView {
            backend,
            screen,
            gateway: None,
            tailscale: Tailscale::NotRunning,
            devices: Vec::new(),
            registered,
            found: None,
            hosts,
            settings,
            env: None,
            checked_at: None,
            takeover: None,
            forgetting: None,
            connect: None,
            session: None,
            live: None,
            stream_menu: false,
            remember_passcode: true,
            menu_hint_until: None,
            stream_focus: cx.focus_handle(),
            held_keys: Vec::new(),
            gamepad: None,
            stats: StreamStats::default(),
            stats_at: None,
            autoconnect: args.connect,
            ended: None,
            report: None,
            pair: Pair::default(),
            gateway_error: None,
            export: None,
            cut_ms_error: None,
            busy: Busy::default(),
            inputs,
            dialog_focus: cx.focus_handle(),
            entered_fullscreen: false,
            next_id: 0,
            last_countdown: None,
            last_checked_minutes: 0,
            _ticker: ticker,
            _subscriptions: subscriptions,
        };
        view.rediscover(false, window, cx);
        view.recheck(window, cx);
        view.refresh_tailscale(window, cx);
        view
    }

    /// The first paired console: the big card on the hosts page.
    pub fn primary_host(&self) -> Option<usize> {
        self.hosts.iter().position(|h| h.paired)
    }

    pub fn pair_candidates(&self) -> Vec<usize> {
        (0..self.hosts.len())
            .filter(|&i| !self.hosts[i].paired)
            .collect()
    }

    /// Wi-Fi power saving is on, by the last environment check.
    pub fn powersave(&self) -> Option<&Powersave> {
        self.env.as_ref().and_then(|e| e.powersave.as_ref())
    }

    pub fn path_color(path: PathKind) -> Hsla {
        match path {
            PathKind::Direct | PathKind::Lan => t::ok(),
            PathKind::PeerRelay => t::accent_text(),
            PathKind::Derp => t::warn(),
        }
    }

    pub fn go(&mut self, screen: Screen, cx: &mut Context<Self>) {
        self.screen = screen;
        cx.notify();
    }

    pub fn notify(&self, window: &mut Window, cx: &mut Context<Self>, text: impl Into<SharedString>) {
        window.push_notification(Notification::info(text.into()), cx);
    }

    pub fn fail(&self, window: &mut Window, cx: &mut Context<Self>, text: impl Into<SharedString>) {
        window.push_notification(Notification::error(text.into()), cx);
    }

    pub fn copy(&self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_owned()));
        window.push_notification(Notification::success("已复制"), cx);
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    // --- Consoles ---------------------------------------------------------

    fn remerge(&mut self) {
        let old = std::mem::take(&mut self.hosts);
        self.hosts = merge_hosts(&self.registered, self.found.as_deref(), old);
    }

    fn reload_registered(&mut self) {
        self.registered = backend::registered_or_log(&*self.backend);
        self.remerge();
    }

    /// Asks the home network who is there. `announce` says how it went.
    pub fn rediscover(&mut self, announce: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.rediscover {
            return;
        }
        self.busy.rediscover = true;
        let backend = self.backend.clone();
        let registered = self.registered.clone();
        cx.spawn_in(window, async move |this, cx| {
            let found = cx
                .background_spawn(async move { backend.discover(&registered) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.busy.rediscover = false;
                match found {
                    Ok(found) => {
                        let n = found.len();
                        this.found = Some(found);
                        this.remerge();
                        if std::mem::take(&mut this.autoconnect) {
                            match this.primary_host() {
                                Some(host) if this.hosts[host].power != Power::Offline => {
                                    this.start_connect(host, window, cx)
                                }
                                Some(host) => {
                                    let name = this.hosts[host].name.clone();
                                    this.fail(window, cx, format!("{name} 在局域网里没有回应，没法连接"));
                                }
                                None => this.fail(window, cx, "还没有配对过的 PS5"),
                            }
                        }
                        if announce {
                            let text = if n == 0 {
                                "没有 PS5 回应。确认 PS5 开着或在待机，和这台电脑在同一个局域网里".to_owned()
                            } else {
                                format!("发现完成：{n} 台 PS5 有回应")
                            };
                            this.notify(window, cx, text);
                        }
                    }
                    Err(e) => {
                        log::warn!("discovery: {e:#}");
                        if this.found.is_none() {
                            this.found = Some(Vec::new());
                            this.remerge();
                        }
                        this.fail(window, cx, format!("没能在局域网里找 PS5：{e}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The MAC and address to wake a paired console at.
    fn wake_target(&self, ix: usize) -> Option<(String, String)> {
        let h = self.hosts.get(ix).filter(|h| h.paired)?;
        Some((h.mac.clone()?, h.addr.clone())).filter(|(_, addr)| !addr.is_empty())
    }

    fn host_by_mac(&self, mac: &str) -> Option<usize> {
        self.hosts.iter().position(|h| h.mac.as_deref() == Some(mac))
    }

    /// The console answered as ready: so it stays when discovery merges.
    fn mark_ready(&mut self, ix: usize) {
        let Some(h) = self.hosts.get_mut(ix) else {
            return;
        };
        h.power = Power::Ready;
        if let (Some(found), Some(mac)) = (&mut self.found, &h.mac) {
            match found.iter_mut().find(|f| f.mac.as_ref() == Some(mac)) {
                Some(f) => f.ready = true,
                None => found.push(Found {
                    mac: Some(mac.clone()),
                    name: h.name.clone(),
                    addr: h.addr.clone(),
                    ready: true,
                }),
            }
        }
    }

    /// 仅唤醒.
    pub fn wake(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((mac, addr)) = self.wake_target(ix) else {
            return;
        };
        if self.busy.waking.is_some() {
            return;
        }
        self.busy.waking = Some(ix);
        let name = self.hosts[ix].name.clone();
        let backend = self.backend.clone();
        cx.spawn_in(window, async move |this, cx| {
            let which = mac.clone();
            let result = cx
                .background_spawn(async move {
                    backend.wake(&which, &addr, &AtomicBool::new(false))
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.busy.waking = None;
                match result {
                    Ok(()) => {
                        if let Some(ix) = this.host_by_mac(&mac) {
                            this.mark_ready(ix);
                        }
                        this.notify(window, cx, format!("{name} 已唤醒"));
                    }
                    Err(WakeError::NotReady) => this.fail(
                        window,
                        cx,
                        format!("{name} 30 秒内没有醒来。看看 PS5 的省电设置里是否允许通过网络开机。"),
                    ),
                    Err(WakeError::Canceled) => {}
                    Err(WakeError::Other(e)) => this.fail(window, cx, format!("没能唤醒{name}：{e}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn open_forget(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.forgetting = Some(ix);
        self.dialog_focus.focus(window, cx);
        cx.notify();
    }

    pub fn close_forget(&mut self, cx: &mut Context<Self>) {
        self.forgetting = None;
        cx.notify();
    }

    /// Deletes the pairing saved on this computer.
    pub fn confirm_forget(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.forgetting.take() else {
            return;
        };
        let Some(h) = self.hosts.get(ix).filter(|h| h.paired) else {
            return;
        };
        let (name, mac) = (h.name.clone(), h.mac.clone());
        match mac.map(|mac| self.backend.forget(&mac)) {
            Some(Ok(())) => {
                self.reload_registered();
                self.notify(window, cx, format!("已删除{name} 的配对"));
            }
            Some(Err(e)) => self.fail(window, cx, format!("没能删除{name} 的配对：{e:#}")),
            None => {}
        }
        cx.notify();
    }

    // --- Connecting -------------------------------------------------------

    /// 连接: wakes the console first if it is in standby, then logs in and
    /// waits for the first picture.
    pub fn start_connect(&mut self, host: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(h) = self.hosts.get(host) else {
            return;
        };
        // The gateway still holds this one (only the tests have a gateway).
        if h.kept_until.is_some() {
            self.enter_stream(host, now(cx), Link::Playing, window, cx);
            return;
        }
        // A retry starts over.
        self.live = None;
        let standby = h.power == Power::Standby;
        let id = self.id();
        let cancel = Arc::new(AtomicBool::new(false));
        self.connect = Some(Connect {
            host,
            steps: Vec::new(),
            current: 0,
            since: now(cx),
            failed: None,
            passcode: None,
            id,
            cancel: cancel.clone(),
        });
        self.go(Screen::Connecting, cx);
        if !standby {
            self.begin_stream(window, cx);
            return;
        }
        let Some((mac, addr)) = self.wake_target(host) else {
            self.connect = None;
            self.go(Screen::Main(Page::Hosts), cx);
            return;
        };
        if let Some(c) = &mut self.connect {
            c.steps.push(Step {
                title: "唤醒 PS5",
                detail: "等主机从待机醒来，通常 10–20 秒".into(),
                took: None,
            });
        }
        let backend = self.backend.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { backend.wake(&mac, &addr, &cancel) })
                .await;
            this.update_in(cx, |this, window, cx| this.woke(id, result, window, cx))
                .ok();
        })
        .detach();
    }

    fn woke(
        &mut self,
        id: u64,
        result: Result<(), WakeError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = now(cx);
        let Some(c) = self.connect.as_mut().filter(|c| c.id == id) else {
            return;
        };
        match result {
            Ok(()) => {
                c.steps[c.current].took = Some(now - c.since);
                let host = c.host;
                self.mark_ready(host);
                self.begin_stream(window, cx);
            }
            Err(WakeError::Canceled) => {}
            Err(WakeError::NotReady) => c.failed = Some(ConnectFailure::NotReady),
            Err(WakeError::Other(e)) => c.failed = Some(ConnectFailure::Other(e.into())),
        }
        cx.notify();
    }

    /// The console is on: log in and wait for the first picture.
    fn begin_stream(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = now(cx);
        let Some(c) = self.connect.as_mut() else {
            return;
        };
        let (host, id) = (c.host, c.id);
        let h = &self.hosts[host];
        c.steps.push(Step {
            title: "登录 PS5",
            detail: "用配对时存下的密钥建立串流会话".into(),
            took: None,
        });
        c.steps.push(Step {
            title: "接收画面",
            // The way and the profile, once the stream has picked them.
            detail: "按网络选档位".into(),
            took: None,
        });
        c.current = c.steps.len() - 2;
        c.since = now;
        let Some(mac) = h.mac.clone() else {
            c.failed = Some(ConnectFailure::Stream("这台主机没有配对记录".into()));
            cx.notify();
            return;
        };
        let surface = video_surface(window);
        let video = surface.is_some();
        let req = StreamRequest {
            mac,
            addr: h.addr.clone(),
            quality: quality(&self.settings),
            jitter_cap: self.settings.jitter_cap(),
            synthesis: h.interp.unwrap_or(self.settings.interp).synthesis(),
            display_hz: DISPLAY_HZ,
            surface,
        };
        let backend = self.backend.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { backend.start_stream(req) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.stream_started(id, host, video, result, window, cx)
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn stream_started(
        &mut self,
        id: u64,
        host: usize,
        video: bool,
        result: anyhow::Result<Box<dyn Stream>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Canceled meanwhile: dropping the stream ends it.
        let Some(c) = self.connect.as_mut().filter(|c| c.id == id) else {
            return;
        };
        match result {
            Ok(stream) => {
                let info = stream.info();
                if let Some(step) = c.steps.last_mut() {
                    step.detail = format!("{} · {}", info.path.label(), stream::profile::describe(&info.profile)).into();
                }
                self.live = Some(Live {
                    host,
                    stream,
                    video,
                    id,
                });
                self.poll_stream(window, cx);
            }
            Err(e) => c.failed = Some(ConnectFailure::Stream(format!("{e:#}").into())),
        }
        cx.notify();
    }

    /// Takes in what the stream reports; the ticker calls this.
    fn poll_stream(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(live) = &self.live else {
            return;
        };
        let (host, id) = (live.host, live.id);
        for event in live.stream.events() {
            log::info!("stream: {event:?}");
            let now = now(cx);
            let connecting = self
                .connect
                .as_mut()
                .filter(|c| c.id == id && c.failed.is_none());
            match event {
                StreamEvent::Connected => {
                    let mut unlocked = None;
                    if let Some(c) = connecting {
                        if let Some(p) = c.passcode.take() {
                            c.steps[c.current].detail = "已用登录密码解锁".into();
                            unlocked = Some(p);
                        }
                        c.steps[c.current].took = Some(now - c.since);
                        c.current = (c.current + 1).min(c.steps.len() - 1);
                        c.since = now;
                    }
                    // The console took it: worth remembering.
                    if let Some(Passcode::Sent { pin, remember: true }) = unlocked {
                        self.remember_login_pin(host, Some(pin), cx);
                    }
                }
                StreamEvent::FirstFrame => {
                    if connecting.is_some() {
                        self.connect = None;
                        self.enter_stream(host, now, Link::Playing, window, cx);
                    }
                }
                StreamEvent::Gamepad(name) => {
                    if let Some(n) = &name {
                        self.notify(window, cx, format!("手柄已连上：{n}"));
                    } else if self.gamepad.is_some() {
                        self.notify(window, cx, "手柄断开了，可以先用键盘操作");
                    }
                    self.gamepad = name;
                }
                StreamEvent::PinNeeded { incorrect } => {
                    if connecting.is_some() {
                        self.passcode_needed(incorrect, window, cx);
                    }
                }
                StreamEvent::Ended(why) => match why {
                    Some(why) => self.stream_failed(why.into(), window, cx),
                    None => {
                        let name = self.hosts[host].name.clone();
                        self.stream_failed(format!("{name} 结束了串流").into(), window, cx);
                    }
                },
            }
            if self.live.is_none() {
                break;
            }
        }
        cx.notify();
    }

    /// The console waits for its user's login passcode: send the one
    /// remembered here, or ask for it.
    fn passcode_needed(&mut self, incorrect: bool, window: &mut Window, cx: &mut Context<Self>) {
        let now = now(cx);
        let (Some(c), Some(live)) = (self.connect.as_mut(), self.live.as_ref()) else {
            return;
        };
        let host = c.host;
        let previous = c.passcode.take();
        let remembered = self.hosts[host]
            .mac
            .as_deref()
            .and_then(|mac| self.registered.iter().find(|r| r.mac == mac))
            .and_then(|r| r.login_pin.clone());
        let step = &mut c.steps[c.current];
        match remembered {
            Some(pin) if !incorrect => {
                live.stream.set_login_pin(&pin);
                c.passcode = Some(Passcode::Remembered);
                step.detail = "用这台电脑记住的登录密码解锁".into();
                c.since = now;
            }
            _ => {
                let wrong = incorrect.then(|| match previous {
                    Some(Passcode::Remembered) => "记住的密码不对了（可能在 PS5 上改过），已经忘掉，请重新输入。",
                    _ => "密码不对，再输一次。",
                });
                c.passcode = Some(Passcode::Asking { wrong });
                step.detail = "PS5 上的用户设了登录密码".into();
                self.inputs.login_pin.update(cx, |pin, cx| {
                    pin.set_value("", window, cx);
                    pin.focus(window, cx);
                });
                // Out of date: don't send it next time.
                if incorrect && matches!(previous, Some(Passcode::Remembered)) {
                    self.remember_login_pin(host, None, cx);
                }
            }
        }
        cx.notify();
    }

    /// 解锁 (or the fourth digit): sends the typed passcode.
    pub fn submit_passcode(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let typed = self.inputs.login_pin.read(cx).value().clone();
        let Some(pin) = consoles::store::parse_login_pin(&typed) else {
            return;
        };
        let now = now(cx);
        let Some(c) = self
            .connect
            .as_mut()
            .filter(|c| c.failed.is_none() && matches!(c.passcode, Some(Passcode::Asking { .. })))
        else {
            return;
        };
        let Some(live) = self.live.as_ref().filter(|l| l.id == c.id) else {
            return;
        };
        live.stream.set_login_pin(pin);
        c.passcode = Some(Passcode::Sent {
            pin: pin.to_owned(),
            remember: self.remember_passcode,
        });
        c.steps[c.current].detail = "已发送，等 PS5 确认".into();
        // The login step's clock starts again.
        c.since = now;
        cx.notify();
    }

    /// Remembers a console user's login passcode with its pairing, or
    /// forgets it.
    fn remember_login_pin(&mut self, host: usize, pin: Option<String>, cx: &mut Context<Self>) {
        let Some(mac) = self.hosts.get(host).and_then(|h| h.mac.clone()) else {
            return;
        };
        let Some(r) = self.registered.iter_mut().find(|r| r.mac == mac) else {
            return;
        };
        if r.login_pin == pin {
            return;
        }
        r.login_pin = pin.clone();
        let backend = self.backend.clone();
        cx.background_spawn(async move {
            let what = if pin.is_some() { "remembering" } else { "forgetting" };
            if let Err(e) = backend.remember_login_pin(&mac, pin.as_deref()) {
                log::warn!("{what} the login passcode of {mac}: {e:#}");
            }
        })
        .detach();
    }

    /// The stream is over before or after its first picture.
    fn stream_failed(&mut self, why: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let Some(live) = self.live.take() else {
            return;
        };
        if let Some(c) = self.connect.as_mut().filter(|c| c.id == live.id) {
            c.failed = Some(ConnectFailure::Stream(why));
        } else if self.screen == Screen::Streaming {
            self.leave_stream(window);
            self.go(Screen::Main(Page::Hosts), cx);
            self.fail(window, cx, format!("串流断了：{why}"));
        }
    }

    pub fn cancel_connect(&mut self, cx: &mut Context<Self>) {
        self.connect = None;
        self.live = None;
        self.go(Screen::Main(Page::Hosts), cx);
    }

    pub fn retry_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(host) = self.connect.as_ref().map(|c| c.host) {
            self.start_connect(host, window, cx);
        }
    }

    pub(crate) fn enter_stream(
        &mut self,
        host: usize,
        started: Instant,
        link: Link,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let h = &mut self.hosts[host];
        h.kept_until = None;
        h.in_use_by = None;
        self.session = Some(Session {
            host,
            started,
            cuts: 0,
            last_cut: None,
            link,
        });
        if self.settings.fullscreen && !window.is_fullscreen() {
            window.toggle_fullscreen();
            self.entered_fullscreen = true;
        }
        self.stream_menu = false;
        self.held_keys.clear();
        // The first numbers count from here, not from the login.
        self.stats = StreamStats::default();
        self.stats_at = Some(now(cx));
        self.menu_hint_until = Some(now(cx) + MENU_HINT_FOR);
        if let Some(live) = &self.live {
            live.stream.stats();
        }
        self.update_hud(now(cx));
        self.stream_focus.focus(window, cx);
        self.go(Screen::Streaming, cx);
    }

    fn keep(&self) -> Duration {
        Duration::from_secs(self.settings.keep_minutes as u64 * 60)
    }

    /// Leaves the stream screen: ends the stream, out of fullscreen if we
    /// went in.
    fn leave_stream(&mut self, window: &mut Window) {
        self.session = None;
        self.live = None;
        self.held_keys.clear();
        self.stream_menu = false;
        if self.entered_fullscreen && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        self.entered_fullscreen = false;
    }

    // --- Keys as a gamepad ------------------------------------------------

    /// The numbers and the menu hint over the picture (stream::hud).
    fn update_hud(&self, now: Instant) {
        if let Some(live) = &self.live {
            let hint = self.menu_hint_until.is_some_and(|until| now < until);
            live.stream
                .set_hud(crate::pages::stream::hud_text(&self.stats, self.settings.overlay, hint));
        }
    }

    pub fn stream_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        let plain = !(m.control || m.alt || m.platform || m.function);
        // Esc isn't one of the gamepad's keys, so it can open the menu.
        if (m.control && m.alt && ks.key == "m") || (plain && ks.key == "escape" && !self.stream_menu) {
            self.stream_menu = !self.stream_menu;
            self.stats_at = None;
            self.menu_hint_until = None;
            self.release_keys();
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.stream_menu {
            if plain && ks.key == "escape" {
                self.stream_menu = false;
                cx.stop_propagation();
                cx.notify();
            } else if plain && ks.key == "q" && !ev.is_held {
                cx.stop_propagation();
                self.disconnect(window, cx);
            }
            return;
        }
        if m.control || m.alt || m.platform || m.function || !stream::keys::is_mapped(&ks.key) {
            return;
        }
        cx.stop_propagation();
        if ev.is_held || self.held_keys.iter().any(|k| *k == ks.key) {
            return;
        }
        self.held_keys.push(ks.key.clone().into());
        self.send_keys();
    }

    pub fn stream_key_up(&mut self, ev: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let before = self.held_keys.len();
        self.held_keys.retain(|k| *k != ev.keystroke.key);
        if self.held_keys.len() != before {
            cx.stop_propagation();
            self.send_keys();
        }
    }

    fn release_keys(&mut self) {
        if !self.held_keys.is_empty() {
            self.held_keys.clear();
            self.send_keys();
        }
    }

    fn send_keys(&self) {
        if let Some(live) = &self.live {
            live.stream
                .set_keys(stream::keys::pad(self.held_keys.iter().map(|k| k.as_ref())));
        }
    }

    pub fn close_stream_menu(&mut self, cx: &mut Context<Self>) {
        self.stream_menu = false;
        cx.notify();
    }

    /// 断开: a gateway keeps the session for a while (FR-INT-05), counted
    /// from the break if the network is down. Without one it just ends.
    pub fn disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(s), true) = (&self.session, self.gateway.is_some()) {
            let from = match s.link {
                Link::Lost { since, .. } | Link::Resuming { since, .. } => Some(since),
                Link::Expired { .. } => None,
                Link::Playing | Link::Recovered { .. } => Some(now(cx)),
            };
            if let Some(from) = from {
                self.hosts[s.host].kept_until = Some(from + self.keep());
            }
        }
        self.leave_stream(window);
        self.go(Screen::Main(Page::Hosts), cx);
    }

    /// The stream stopped getting data. The stream pipeline will call this;
    /// the tests do now.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn link_lost(&mut self, heals_after: Option<Duration>, cx: &mut Context<Self>) {
        let now = now(cx);
        if let Some(s) = &mut self.session {
            s.cuts += 1;
            s.last_cut = Some(hh_mm(crate::pages::local_time_of_day()));
            s.link = Link::Lost {
                since: now,
                heals: heals_after.map(|d| now + d),
            };
            cx.notify();
        }
    }

    /// 立即重试.
    pub fn retry_link(&mut self, cx: &mut Context<Self>) {
        let now = now(cx);
        if let Some(s) = &mut self.session {
            if let Link::Lost { since, .. } = s.link {
                s.link = Link::Resuming {
                    since,
                    until: now + RESUME_TAKES,
                };
                cx.notify();
            }
        }
    }

    /// 重新连接 after the session expired, or 取消 with `false`.
    pub fn reconnect(&mut self, start: bool, cx: &mut Context<Self>) {
        let now = now(cx);
        if let Some(Session {
            link: Link::Expired { reconnecting, .. },
            ..
        }) = &mut self.session
        {
            *reconnecting = start.then_some(now + RECONNECT_TAKES);
            cx.notify();
        }
    }

    /// Off the stream to the hosts page or the report.
    pub fn end_stream(&mut self, to: Screen, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_stream(window);
        self.go(to, cx);
    }

    /// Another device took the console over (FR-GW-05). The gateway will
    /// say so; the tests do now. The input watchdog has already released
    /// every key.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn taken_over(&mut self, by: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = &self.session else {
            return;
        };
        let (host, played) = (s.host, now(cx) - s.started);
        self.hosts[host].in_use_by = Some(Controller {
            device: by.into(),
            minutes: 0,
        });
        self.ended = Some(Ended {
            host,
            by: by.into(),
            at: hh_mm(crate::pages::local_time_of_day()),
            minutes: played.as_secs() / 60,
        });
        self.leave_stream(window);
        self.dialog_focus.focus(window, cx);
        self.go(Screen::Main(Page::Hosts), cx);
    }

    pub fn confirm_takeover(&mut self, host: usize, cx: &mut Context<Self>) {
        self.busy.taking = Some((host, now(cx) + TAKEOVER_TAKES));
        cx.notify();
    }

    // --- Pairing ----------------------------------------------------------

    pub fn open_pair(&mut self, host: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let candidates = self.pair_candidates();
        let choice = host
            .and_then(|h| candidates.iter().position(|&c| c == h))
            .unwrap_or(0);
        let attempt = self.pair.psn.attempt + 1;
        self.pair = Pair {
            choice,
            psn: PsnLogin {
                attempt,
                ..PsnLogin::default()
            },
            ..Pair::default()
        };
        self.inputs
            .pin
            .update(cx, |pin, cx| pin.set_value("", window, cx));
        self.go(Screen::Pair, cx);
    }

    /// Opens Sony's sign-in page in the browser and waits for the address it
    /// ends on. Again from the start if it is open already.
    pub fn open_psn_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.open_url(&psn::login_url());
        let psn = &mut self.pair.psn;
        psn.attempt += 1;
        psn.stage = PsnStage::Waiting;
        psn.typed = SharedString::default();
        self.inputs.psn_redirect.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub fn cancel_psn_login(&mut self, cx: &mut Context<Self>) {
        self.pair.psn.attempt += 1;
        self.pair.psn.stage = PsnStage::Closed;
        cx.notify();
    }

    /// Trades the pasted address for the account ID and fills it in.
    pub fn fetch_psn_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.pair.psn.stage, PsnStage::Waiting | PsnStage::Failed(_)) {
            return;
        }
        let code = match psn::code_from_redirect(&self.inputs.psn_redirect.read(cx).value()) {
            Ok(code) => code,
            Err(e) => {
                self.pair.psn.stage = PsnStage::Failed(e);
                cx.notify();
                return;
            }
        };
        self.pair.psn.attempt += 1;
        self.pair.psn.stage = PsnStage::Busy;
        let attempt = self.pair.psn.attempt;
        let backend = self.backend.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { backend.psn_account(&code) })
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.pair.psn.attempt == attempt {
                    this.psn_answered(result, window, cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn psn_answered(
        &mut self,
        result: Result<psn::Account, psn::Error>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(account) => {
                let id: SharedString = account.id_base64().into();
                self.inputs
                    .account
                    .update(cx, |input, cx| input.set_value(id.clone(), window, cx));
                self.inputs
                    .psn_redirect
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.pair.psn.stage = PsnStage::Closed;
                let note = match account.online_id {
                    Some(name) => format!("已填入 {name} 的账号 ID").into(),
                    None => "已填入 PSN 账号 ID".into(),
                };
                self.pair.psn.filled = Some((note, id));
                self.pair.error = None;
            }
            Err(e) => self.pair.psn.stage = PsnStage::Failed(e),
        }
        cx.notify();
    }

    pub fn start_pairing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.pair.stage, PairStage::Busy) {
            return;
        }
        let candidates = self.pair_candidates();
        let picked = candidates.get(self.pair.choice).map(|&i| self.hosts[i].addr.clone());
        let typed = self.inputs.pair_addr.read(cx).value().trim().to_owned();
        let account = consoles::parse_account_id(&self.inputs.account.read(cx).value());
        let pin = consoles::parse_pin(self.inputs.pin.read(cx).value());
        let addr = picked.unwrap_or(typed);
        let (account, pin) = match (valid_ipv4(&addr), account, pin) {
            (false, _, _) => return self.pair_error("填 PS5 在家里局域网的 IPv4 地址，比如 192.168.1.40", cx),
            (_, None, _) => {
                return self.pair_error(
                    "账号 ID 的格式不对：Base64 是 12 个字符、以 = 结尾，数字 ID 只有数字",
                    cx,
                );
            }
            (_, _, None) => return self.pair_error("PS5 上显示的数字要填满 8 位", cx),
            (true, Some(account), Some(pin)) => (account, pin),
        };
        self.pair.error = None;
        self.pair.stage = PairStage::Busy;
        let backend = self.backend.clone();
        cx.spawn_in(window, async move |this, cx| {
            let target = addr.clone();
            let result = cx
                .background_spawn(async move { backend.register(&target, account, pin) })
                .await;
            this.update_in(cx, |this, window, cx| this.paired(addr, result, window, cx))
                .ok();
        })
        .detach();
        cx.notify();
    }

    fn pair_error(&mut self, text: &'static str, cx: &mut Context<Self>) {
        self.pair.error = Some(text.into());
        cx.notify();
    }

    fn paired(
        &mut self,
        addr: String,
        result: Result<Registered, PairError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(r) => {
                // It answered, so it's on.
                let found = self.found.get_or_insert_default();
                found.retain(|f| f.mac.as_deref() != Some(r.mac.as_str()) && f.addr != addr);
                found.push(Found {
                    mac: Some(r.mac.clone()),
                    name: r.name.clone(),
                    addr,
                    ready: true,
                });
                self.reload_registered();
                let name = if r.name.is_empty() { "PS5".to_owned() } else { r.name };
                self.pair.stage = PairStage::Done(name.into());
            }
            Err(e) => {
                self.pair.stage = PairStage::Failed(e);
                // The console shows new digits on the next try.
                self.inputs
                    .pin
                    .update(cx, |pin, cx| pin.set_value("", window, cx));
            }
        }
        cx.notify();
    }

    // --- Gateway and environment -----------------------------------------

    pub fn connect_manual_gateway(&mut self, cx: &mut Context<Self>) {
        let addr = self.inputs.gateway_addr.read(cx).value().trim().to_owned();
        self.gateway_error = Some(if addr.is_empty() {
            "先填网关的名称或 IP".into()
        } else if !is_lan_ip(&addr) && !matches!(self.tailscale, Tailscale::Running { .. }) {
            "本机 Tailscale 没在运行。在家可以直接填网关的局域网 IP；在外面要先按上面的步骤启动 Tailscale。"
                .into()
        } else if let Some(d) = self.devices.iter().find(|d| {
            d.status == DeviceStatus::Offline && (d.name == addr || d.magic_dns == addr || d.ip == addr)
        }) {
            format!("{} 现在离线。确认它开着、登录着 Tailscale。", d.name).into()
        } else {
            format!(
                "没能连上 {addr}：网关程序还在开发（M1），现在还没有可连的网关。在家不用网关也行，主机页直接在局域网里找 PS5。"
            )
            .into()
        });
        cx.notify();
    }

    pub fn refresh_tailscale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.tailscale {
            return;
        }
        self.busy.tailscale = true;
        let backend = self.backend.clone();
        cx.spawn_in(window, async move |this, cx| {
            let status = cx.background_spawn(async move { backend.tailscale() }).await;
            this.update(cx, |this, cx| {
                this.busy.tailscale = false;
                this.tailscale = status.tailscale;
                this.devices = status.devices;
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Runs the environment checks again.
    pub fn recheck(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.recheck {
            return;
        }
        self.busy.recheck = true;
        let backend = self.backend.clone();
        cx.spawn_in(window, async move |this, cx| {
            let env = cx.background_spawn(async move { backend.environment() }).await;
            this.update(cx, |this, cx| {
                this.busy.recheck = false;
                this.env = Some(env);
                this.checked_at = Some(now(cx));
                this.last_checked_minutes = 0;
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    // --- Timers -----------------------------------------------------------

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = now(cx);
        let mut dirty = false;

        // The wake step counts up.
        if self.screen == Screen::Connecting {
            dirty |= self.connect.as_ref().is_some_and(|c| c.failed.is_none());
        }

        if self.live.is_some() {
            self.poll_stream(window, cx);
        }
        // Logged in but no picture, or never logged in.
        // Not while the console waits for its passcode to be typed.
        if let Some(c) = &mut self.connect
            && c.failed.is_none()
            && !matches!(c.passcode, Some(Passcode::Asking { .. }))
            && self.live.as_ref().is_some_and(|l| l.id == c.id)
            && now >= c.since + STREAM_STEP_TIMEOUT
        {
            let what = if c.current + 1 == c.steps.len() {
                "PS5 30 秒内没有发来画面"
            } else {
                "PS5 30 秒内没有完成登录"
            };
            c.failed = Some(ConnectFailure::Stream(what.into()));
            self.live = None;
            dirty = true;
        }
        // The numbers for the HUD over the picture and for the menu.
        if self.screen == Screen::Streaming
            && let Some(live) = &self.live
            && self
                .stats_at
                .is_none_or(|at| now >= at + Duration::from_millis(500))
        {
            self.stats = live.stream.stats();
            self.stats_at = Some(now);
            self.update_hud(now);
            dirty |= self.stream_menu;
        }

        if let Some((host, until)) = self.busy.taking {
            if now >= until {
                self.busy.taking = None;
                self.takeover = None;
                self.hosts[host].in_use_by = None;
                self.start_connect(host, window, cx);
                dirty = true;
            }
        }

        let keep = self.keep();
        if let Some(s) = &mut self.session {
            let next = match s.link {
                Link::Playing => None,
                Link::Lost { since, .. } if now >= since + keep => Some(Link::Expired {
                    played: since.saturating_duration_since(s.started),
                    reconnecting: None,
                }),
                Link::Lost {
                    since,
                    heals: Some(heals),
                } if now >= heals => Some(Link::Recovered {
                    cut: now - since,
                    until: now + PANEL_AFTER,
                }),
                Link::Resuming { since, until } if now >= until => Some(Link::Recovered {
                    cut: until - since,
                    until: now + PANEL_AFTER,
                }),
                Link::Recovered { until, .. } if now >= until => Some(Link::Playing),
                Link::Expired {
                    reconnecting: Some(until),
                    ..
                } if now >= until => {
                    // A new session: a new start, nothing carried over.
                    s.started = now;
                    s.cuts = 0;
                    s.last_cut = None;
                    Some(Link::Playing)
                }
                _ => None,
            };
            // Counting up or down while the link is anything but fine.
            dirty |= s.link != Link::Playing;
            if let Some(next) = next {
                s.link = next;
            }
        }

        for h in &mut self.hosts {
            if h.kept_until.is_some_and(|until| now >= until) {
                h.kept_until = None;
                dirty = true;
            }
        }
        let countdown = self
            .hosts
            .iter()
            .filter_map(|h| h.kept_until)
            .map(|until| (until - now).as_secs())
            .min();
        if countdown != self.last_countdown {
            self.last_countdown = countdown;
            dirty = true;
        }

        if let Some(at) = self.checked_at {
            let minutes = (now - at).as_secs() / 60;
            if minutes != self.last_checked_minutes {
                self.last_checked_minutes = minutes;
                dirty = true;
            }
        }
        if dirty {
            cx.notify();
        }
    }

    // --- Shell ------------------------------------------------------------

    /// A scrolling page body. `track_caller` gives each page its own scroll
    /// position, since the scrollbar's id comes from the call site.
    #[track_caller]
    pub fn page_body(max_width: f32, body: impl IntoElement) -> AnyElement {
        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                div()
                    .px(px(40.))
                    .pt(px(32.))
                    .pb(px(56.))
                    .child(div().max_w(px(max_width)).child(body)),
            )
            .into_any_element()
    }

    fn nav_item(
        &self,
        page: Page,
        active: bool,
        icon: impl Into<gpui_component::Icon>,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .debug_selector(move || format!("nav-{page:?}").to_lowercase())
            .id(("nav", page as usize))
            .gap(px(12.))
            .h(px(40.))
            .px(px(12.))
            .rounded(px(8.))
            .cursor_pointer()
            .when(active, |d| {
                d.bg(t::accent_soft())
                    .text_color(t::text())
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!active, |d| {
                d.text_color(t::muted())
                    .hover(|s| s.bg(t::raised()).text_color(t::text()))
            })
            .child(ui::icon(
                icon,
                18.,
                if active { t::accent_text() } else { t::muted() },
            ))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| this.go(Screen::Main(page), cx)))
    }

    fn sidebar(&self, active: Page, cx: &mut Context<Self>) -> impl IntoElement {
        let status = match &self.gateway {
            Some(gw) => h_flex()
                .gap(px(8.))
                .child(
                    div()
                        .size(px(8.))
                        .rounded_full()
                        .bg(Self::path_color(gw.path)),
                )
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(gw.name.clone()),
                )
                .child(div().ml_auto().text_color(t::muted()).child(format!(
                    "{} · {} ms",
                    gw.path.label(),
                    gw.path.rtt_ms()
                ))),
            None => h_flex()
                .gap(px(8.))
                .text_color(t::muted())
                .child(div().size(px(8.)).rounded_full().bg(t::subtle()))
                .child("没连网关 · 局域网直连"),
        };
        let controller = match self.env.as_ref().map(|e| e.controller.clone()) {
            Some(Some(pad)) => pad,
            Some(None) => "没检测到手柄".to_owned(),
            None => "正在检查手柄…".to_owned(),
        };
        v_flex()
            .flex_none()
            .w(px(232.))
            .h_full()
            .gap(px(24.))
            .px(px(12.))
            .py(px(20.))
            .bg(t::sidebar())
            .border_r_1()
            .border_color(t::divider())
            .child(
                h_flex()
                    .gap(px(10.))
                    .px(px(8.))
                    .child(ui::app_mark(32.))
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .line_height(px(20.))
                                    .font_weight(FontWeight::BOLD)
                                    .child(crate::APP_NAME),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .text_color(t::muted())
                                    .child("弱网串流"),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(self.nav_item(
                        Page::Hosts,
                        active == Page::Hosts,
                        gpui_kit_assets::IconName::Gamepad2,
                        "主机",
                        cx,
                    ))
                    .child(self.nav_item(
                        Page::Settings,
                        active == Page::Settings,
                        IconName::Settings,
                        "设置",
                        cx,
                    ))
                    .child(self.nav_item(
                        Page::Diagnostics,
                        active == Page::Diagnostics,
                        gpui_kit_assets::IconName::Activity,
                        "诊断",
                        cx,
                    ))
                    .child(self.nav_item(
                        Page::About,
                        active == Page::About,
                        IconName::Info,
                        "关于",
                        cx,
                    )),
            )
            .child(div().flex_1())
            .child(
                v_flex()
                    .gap(px(8.))
                    .p(px(12.))
                    .rounded(px(10.))
                    .bg(t::card())
                    .border_1()
                    .border_color(t::line())
                    .text_size(px(13.))
                    .line_height(px(18.))
                    .child(status)
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .text_color(t::muted())
                            .child(ui::icon(
                                gpui_kit_assets::IconName::Gamepad2,
                                14.,
                                t::muted(),
                            ))
                            .child(controller),
                    ),
            )
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let screen = match self.screen {
            Screen::Gateway => self.render_gateway(window, cx),
            Screen::Connecting => self.render_connecting(window, cx),
            Screen::Streaming => self.render_streaming(window, cx),
            screen @ (Screen::Main(_) | Screen::Pair | Screen::Report) => {
                // Pairing is reached from the hosts page, so its item stays lit.
                let (active, body) = match screen {
                    Screen::Main(Page::Hosts) => (Page::Hosts, self.render_hosts(window, cx)),
                    Screen::Main(Page::Settings) => {
                        (Page::Settings, self.render_settings(window, cx))
                    }
                    Screen::Main(Page::Diagnostics) => {
                        (Page::Diagnostics, self.render_diagnostics(window, cx))
                    }
                    Screen::Main(Page::About) => (Page::About, self.render_about(window, cx)),
                    Screen::Report => (Page::Diagnostics, self.render_report(window, cx)),
                    _ => (Page::Hosts, self.render_pair(window, cx)),
                };
                h_flex()
                    .size_full()
                    .items_start()
                    .child(self.sidebar(active, cx))
                    .child(div().flex_1().min_w_0().h_full().child(body))
                    .into_any_element()
            }
        };
        let dialog = match (self.takeover, &self.ended, self.forgetting) {
            (Some(host), _, _) => Some(self.render_takeover(host, cx)),
            (None, Some(_), _) => Some(self.render_taken_over(cx)),
            (None, None, Some(host)) => Some(self.render_forget(host, cx)),
            _ => None,
        };
        // The picture's plane follows the window from the connecting page
        // on: it shows its first picture (under the page) before the stream
        // screen brings it up. It covers the whole window while playing, and
        // goes back under for anything GPUI draws: the stream menu, the
        // network panels, a dialog (stream::video). Set here, before GPUI
        // commits this frame, which is what applies it.
        if let Some(live) = &self.live {
            let vs = window.viewport_size();
            live.stream.set_size(
                f32::from(vs.width).round() as u32,
                f32::from(vs.height).round() as u32,
                window.scale_factor(),
            );
            let on_top = self.screen == Screen::Streaming
                && !self.stream_menu
                && dialog.is_none()
                && self.session.as_ref().is_some_and(|s| s.link == Link::Playing);
            live.stream.set_on_top(on_top);
        }
        div()
            .size_full()
            .relative()
            .bg(t::bg())
            .text_color(t::text())
            .font_family(t::UI_FONT)
            .text_size(px(14.))
            .line_height(px(22.))
            .child(screen)
            .children(dialog)
    }
}
