// SPDX-License-Identifier: AGPL-3.0-only
//! The window's root view: which screen is up, the calls into `backend`
//! (run on the background executor), and the header shell over the pages
//! in `pages/`.

use std::collections::HashSet;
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
use gpui_component::{IconName, IndexPath, Selectable as _, WindowExt as _, h_flex, v_flex};

use gwproto::api::{ConsoleInfo, Request};

use crate::backend::{self, Backend};
use crate::model::*;
use crate::stream::{self, Stream, StreamEvent, StreamRequest, StreamStats};
use crate::theme as t;
use crate::ui;

pub use crate::backend::WAKE_TIMEOUT;

/// Space each side of a page, the same as the header's.
pub const PAGE_GUTTER: f32 = 24.;
/// The widest a page's content gets; past it, on very wide windows, the
/// page centres.
pub const PAGE_MAX: f32 = 1600.;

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
    /// Waking the console before the stream.
    Connecting,
    /// Stands in for the stream until the video pipeline is wired in.
    Streaming,
    /// One session's report, reached from 诊断, 历史记录 or when a stream
    /// ends.
    Report,
    /// Every session kept, newest first; each opens its report.
    Reports,
    /// How to deploy a Peer Relay, from the DERP banner or the gateway page.
    RelayGuide,
}

pub type Choice = Entity<SelectState<SearchableVec<SharedString>>>;

/// What a rediscovery found: on the home network, or the named gateway's
/// list.
enum Discovered {
    Lan(anyhow::Result<Vec<Found>>),
    Gateway(String, anyhow::Result<Vec<ConsoleInfo>>),
}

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
/// hold the session while we reconnect (L4). A direct stream has no gateway
/// to hold it, so it stays `Playing` until it ends.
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
    Resuming {
        since: Instant,
        until: Instant,
    },
    /// The picture is back; the badge says so until `until`.
    Recovered {
        cut: Duration,
        until: Instant,
    },
    /// The gateway stopped holding the session after `played` of play.
    Expired {
        played: Duration,
        reconnecting: Option<Instant>,
    },
}

/// The reconnect panel replaces the badge after this long (L3 → L4).
pub const PANEL_AFTER: Duration = Duration::from_secs(3);
/// After 立即重试, how long the gateway has to answer before the break
/// shows again (the link keeps trying either way).
const RESUME_WAIT: Duration = Duration::from_secs(5);
/// The gateway's console list again this often on the main pages: sessions
/// start, end and count down.
const GATEWAY_REFRESH: Duration = Duration::from_secs(5);
/// Notes over the picture (a step down, a rebuild) stay this long.
const NOTE_FOR: Duration = Duration::from_secs(6);

pub struct Session {
    pub host: usize,
    pub started: Instant,
    pub cuts: u32,
    /// When the last break began, "20:31".
    pub last_cut: Option<String>,
    pub link: Link,
    /// What it felt like, for its report.
    pub log: SessionLog,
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
    /// Scanning the networks for gateways.
    pub scanning: bool,
    /// Asking a gateway who it is.
    pub gateway: bool,
    /// Handing this console's pairing (by MAC) to the gateway.
    pub syncing: Option<String>,
}

pub struct Inputs {
    pub gateway_addr: Entity<InputState>,
    pub pair_addr: Entity<InputState>,
    /// What to call the console being added; empty keeps its own name.
    pub pair_name: Entity<InputState>,
    /// The name in 编辑主机.
    pub rename: Entity<InputState>,
    /// The note (备注) in 编辑主机.
    pub note: Entity<InputState>,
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
}

pub struct AppView {
    pub backend: Arc<dyn Backend>,
    pub screen: Screen,
    /// The home gateway, once connected; without one, consoles are streamed
    /// straight from the home network.
    pub gateway: Option<Gateway>,
    /// The gateway saved from last time, while it doesn't answer, and why.
    pub gateway_down: Option<(String, SharedString)>,
    /// The gateway's last console list, and when it came.
    gateway_consoles: Vec<ConsoleInfo>,
    gateway_at: Option<Instant>,
    /// Its last refresh failed (said once, not every few seconds).
    gateway_failing: bool,
    /// This computer, as the gateway knows it.
    device_id: String,
    /// The next connect to this host takes the console over.
    take_over: Option<usize>,
    /// A step down the gateway suggested, for the stream menu.
    pub downgrade: Option<String>,
    /// A note over the picture, until then.
    hud_note: Option<(String, Instant)>,
    /// The gateways the last scan found; `None` before the first one ends.
    pub found_gateways: Option<Vec<Gateway>>,
    /// The pairings the hosts page shows: this computer's, or through a
    /// gateway the gateway's.
    pub registered: Vec<Registered>,
    /// The pairings on this computer, gateway or not.
    pub local: Vec<Registered>,
    /// (gateway id, MAC): this computer's pairings handed to that gateway
    /// on their own, or tried, this run; after that 同步到网关 does it.
    auto_synced: HashSet<(String, String)>,
    /// ...and never on their own: deleted there from here (saved).
    sync_skipped: Vec<(String, String)>,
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
    /// The 添加主机 dialog is open.
    pub adding: bool,
    /// The console the 编辑主机 dialog (name, note) is for.
    pub editing: Option<usize>,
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
    /// The sessions' reports kept on disk, newest first.
    pub reports: Vec<SessionReport>,
    /// The one the report page shows, and where its back link goes.
    pub report_ix: usize,
    pub report_back: Screen,
    /// The settings as last written to disk; the ticker saves changes.
    saved_settings: Settings,
    pub pair: Pair,
    /// Where the Peer Relay guide's 返回 goes.
    pub relay_back: Screen,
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
        let settings = backend.settings().unwrap_or_default();
        let keep_ix = index_in(&KEEP_MINUTES, &settings.keep_minutes);
        let inputs = Inputs {
            gateway_addr: cx.new(|cx| {
                InputState::new(window, cx).placeholder("home-gw、100.x.y.z 或 192.168.x.y")
            }),
            pair_addr: cx.new(|cx| InputState::new(window, cx).placeholder("192.168.1.40")),
            rename: cx.new(|cx| InputState::new(window, cx)),
            note: cx.new(|cx| {
                InputState::new(window, cx).placeholder("比如「楼下电视那台」「孩子的账号」")
            }),
            pair_name: cx.new(|cx| {
                InputState::new(window, cx).placeholder("比如「客厅 PS5」，留空就用 PS5 自己的名字")
            }),
            account: cx.new(|cx| {
                InputState::new(window, cx).placeholder("Base64（如 AbCdEfGh123=）或数字 ID")
            }),
            psn_redirect: cx.new(|cx| {
                InputState::new(window, cx).placeholder(format!("{}?code=…", psn::REDIRECT))
            }),
            pin: cx.new(|cx| OtpState::new(8, window, cx)),
            login_pin: cx.new(|cx| OtpState::new(4, window, cx).masked(true)),
            cut_ms: cx
                .new(|cx| InputState::new(window, cx).default_value(settings.cut_ms.to_string())),
            resolution: choice(
                labels(&RESOLUTIONS),
                index_in(&RESOLUTION_LINES, &settings.resolution),
                window,
                cx,
            ),
            bitrate: choice(
                labels(&BITRATES),
                index_in(&BITRATE_KBPS, &settings.bitrate_kbps),
                window,
                cx,
            ),
            codec: choice(
                labels(&CODECS),
                index_in(&CODEC_PREFS, &settings.codec),
                window,
                cx,
            ),
            jitter: choice(
                labels(&JITTER_CAPS),
                index_in(&JITTER_CAP_MS, &settings.jitter_cap_ms),
                window,
                cx,
            ),
            keep: choice(
                KEEP_MINUTES.iter().map(|m| format!("{m} 分钟").into()),
                keep_ix,
                window,
                cx,
            ),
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
            (&inputs.resolution, &RESOLUTIONS, |s, i| {
                s.resolution = RESOLUTION_LINES[i]
            }),
            (&inputs.bitrate, &BITRATES, |s, i| {
                s.bitrate_kbps = BITRATE_KBPS[i]
            }),
            (&inputs.codec, &CODECS, |s, i| s.codec = CODEC_PREFS[i]),
            (&inputs.jitter, &JITTER_CAPS, |s, i| {
                s.jitter_cap_ms = JITTER_CAP_MS[i]
            }),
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
                let edited =
                    matches!(&this.pair.psn.filled, Some((_, id)) if *id != state.read(cx).value());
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
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change if this.gateway_error.is_some() => {
                    this.gateway_error = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.connect_manual_gateway(window, cx),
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
            Some("pair") => Screen::Main(Page::Hosts),
            Some("report") => Screen::Report,
            Some("reports") => Screen::Reports,
            Some("relay") => Screen::RelayGuide,
            _ => Screen::Main(Page::Hosts),
        };
        // With a gateway saved, its consoles are the ones to show.
        let saved_gateway = backend.saved_gateway();
        let local = backend::registered_or_log(&*backend);
        let registered = if saved_gateway.is_some() {
            Vec::new()
        } else {
            local.clone()
        };
        let hosts = merge_hosts(&registered, None, Vec::new());
        let device_id = backend.device_id();
        let sync_skipped = backend.sync_skipped();
        let saved_settings = settings.clone();
        let reports = backend.reports();

        let mut view = AppView {
            backend,
            screen,
            gateway: None,
            gateway_down: None,
            gateway_consoles: Vec::new(),
            gateway_at: None,
            gateway_failing: false,
            device_id,
            take_over: None,
            downgrade: None,
            hud_note: None,
            found_gateways: None,
            registered,
            local,
            found: None,
            hosts,
            settings,
            env: None,
            checked_at: None,
            takeover: None,
            forgetting: None,
            adding: args.page.as_deref() == Some("pair"),
            editing: None,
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
            saved_settings,
            reports,
            report_ix: 0,
            report_back: Screen::Main(Page::Diagnostics),
            pair: Pair::default(),
            relay_back: Screen::Main(Page::Hosts),
            gateway_error: None,
            export: None,
            cut_ms_error: None,
            busy: Busy::default(),
            auto_synced: HashSet::new(),
            sync_skipped,
            inputs,
            dialog_focus: cx.focus_handle(),
            entered_fullscreen: false,
            next_id: 0,
            last_countdown: None,
            last_checked_minutes: 0,
            _ticker: ticker,
            _subscriptions: subscriptions,
        };
        match saved_gateway {
            Some(addr) => view.connect_gateway(addr, false, window, cx),
            None => view.rediscover(false, window, cx),
        }
        view.recheck(window, cx);
        if view.screen == Screen::Gateway {
            view.scan_gateways(cx);
        }
        view
    }

    /// The first paired console, which `--connect` streams from.
    pub fn primary_host(&self) -> Option<usize> {
        self.hosts.iter().position(|h| h.paired)
    }

    /// Unpaired consoles that answered (through a gateway, it saw them).
    pub fn pair_candidates(&self) -> Vec<usize> {
        (0..self.hosts.len())
            .filter(|&i| !self.hosts[i].paired && self.hosts[i].power != Power::Offline)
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
            PathKind::Tailscale | PathKind::Tunnel => t::muted(),
        }
    }

    /// The report the report page shows.
    pub fn shown_report(&self) -> Option<&SessionReport> {
        self.reports.get(self.report_ix)
    }

    /// Opens the `ix`th newest report; its back link goes to `back`.
    pub fn open_report(&mut self, ix: usize, back: Screen, cx: &mut Context<Self>) {
        self.report_ix = ix.min(self.reports.len().saturating_sub(1));
        self.report_back = back;
        self.go(Screen::Report, cx);
    }

    pub fn go(&mut self, screen: Screen, cx: &mut Context<Self>) {
        if screen == Screen::Gateway && self.screen != Screen::Gateway {
            self.scan_gateways(cx);
        }
        self.screen = screen;
        cx.notify();
    }

    pub fn notify(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        text: impl Into<SharedString>,
    ) {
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
        // Once the gateway's list is in: what this computer could give it.
        if self.gateway.is_some() && self.found.is_some() {
            offer_local(&mut self.hosts, &self.local);
        }
    }

    fn reload_registered(&mut self) {
        self.local = backend::registered_or_log(&*self.backend);
        self.registered = self.local.clone();
        self.remerge();
    }

    /// Asks the home network who is there, or the gateway what it sees.
    /// `announce` says how it went.
    pub fn rediscover(&mut self, announce: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.rediscover {
            return;
        }
        self.busy.rediscover = true;
        let backend = self.backend.clone();
        let registered = self.registered.clone();
        let gateway = self.gateway.as_ref().map(|g| g.address.clone());
        cx.spawn_in(window, async move |this, cx| {
            let found = cx
                .background_spawn(async move {
                    match gateway {
                        Some(gw) => {
                            let consoles = backend::gw_consoles(&*backend, &gw);
                            Discovered::Gateway(gw, consoles)
                        }
                        None => Discovered::Lan(backend.discover(&registered)),
                    }
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.busy.rediscover = false;
                this.discovered(found, announce, window, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn discovered(
        &mut self,
        found: Discovered,
        announce: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answered = match found {
            Discovered::Lan(Ok(found)) => {
                let n = found.len();
                self.found = Some(found);
                self.remerge();
                Ok(n)
            }
            Discovered::Gateway(gw, Ok(consoles)) => {
                // Switched meanwhile: not this gateway's any more.
                if self.gateway.as_ref().is_none_or(|g| g.address != gw) {
                    return;
                }
                self.apply_gateway(consoles, now(cx));
                self.gateway_failing = false;
                self.auto_sync(window, cx);
                Ok(self.found.as_ref().map_or(0, Vec::len))
            }
            Discovered::Lan(Err(e)) => Err(format!("没能在局域网里找 PS5：{e}")),
            Discovered::Gateway(gw, Err(e)) => {
                if self.gateway.as_ref().is_none_or(|g| g.address != gw) {
                    return;
                }
                // Tried again on the next refresh.
                self.gateway_at = Some(now(cx));
                let first = !std::mem::replace(&mut self.gateway_failing, true);
                if !first && !announce {
                    log::debug!("the gateway still doesn't answer: {e:#}");
                    return;
                }
                Err(format!("网关没有回答：{e:#}"))
            }
        };
        match answered {
            Ok(n) => {
                if std::mem::take(&mut self.autoconnect) {
                    match self.primary_host() {
                        Some(host) if self.hosts[host].power != Power::Offline => {
                            self.start_connect(host, window, cx)
                        }
                        Some(host) => {
                            let name = self.hosts[host].name.clone();
                            let where_ = if self.gateway.is_some() {
                                "网关在家里"
                            } else {
                                "在"
                            };
                            self.fail(
                                window,
                                cx,
                                format!("{name} {where_}局域网里没有回应，没法连接"),
                            );
                        }
                        None => self.fail(window, cx, "还没有配对过的 PS5"),
                    }
                }
                if announce {
                    let text = match (n, self.gateway.as_ref()) {
                        (0, None) => {
                            "没有 PS5 回应。确认 PS5 开着或在待机，和这台电脑在同一个局域网里"
                                .to_owned()
                        }
                        (0, Some(gw)) => format!(
                            "网关 {} 在家里没找到 PS5。确认 PS5 开着或在待机，和网关在同一个局域网里",
                            gw.name
                        ),
                        (n, _) => format!("发现完成：{n} 台 PS5 有回应"),
                    };
                    self.notify(window, cx, text);
                }
            }
            Err(e) => {
                log::warn!("discovery: {e}");
                if self.found.is_none() {
                    self.found = Some(Vec::new());
                    self.remerge();
                }
                self.fail(window, cx, e);
            }
        }
    }

    /// The gateway's console list: its pairings, what it sees on the home
    /// network, and the sessions it holds.
    fn apply_gateway(&mut self, consoles: Vec<ConsoleInfo>, now: Instant) {
        let (registered, found) = from_gateway(&consoles);
        self.registered = registered;
        self.found = Some(found);
        self.remerge();
        apply_sessions(&mut self.hosts, &consoles, &self.device_id, now);
        // The one we stream is ours, whatever the list says.
        if let Some(s) = &self.session {
            let h = &mut self.hosts[s.host];
            h.kept_until = None;
            h.in_use_by = None;
        }
        self.gateway_consoles = consoles;
        self.gateway_at = Some(now);
    }

    /// The MAC and address to wake a paired console at. The gateway needs
    /// only the MAC.
    fn wake_target(&self, ix: usize) -> Option<(String, String)> {
        let h = self.hosts.get(ix).filter(|h| h.paired)?;
        Some((h.mac.clone()?, h.addr.clone()))
            .filter(|(_, addr)| !addr.is_empty() || self.gateway.is_some())
    }

    fn host_by_mac(&self, mac: &str) -> Option<usize> {
        self.hosts
            .iter()
            .position(|h| h.mac.as_deref() == Some(mac))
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

    /// Wakes a console, through the gateway if there is one.
    fn wake_task(
        &self,
        mac: String,
        addr: String,
        cancel: Arc<AtomicBool>,
    ) -> impl FnOnce() -> Result<(), WakeError> + Send + 'static {
        let backend = self.backend.clone();
        let gateway = self.gateway.as_ref().map(|g| g.address.clone());
        move || match gateway {
            Some(gw) => backend::gw_wake(&*backend, &gw, &mac, &cancel),
            None => backend.wake(&mac, &addr, &cancel),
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
        let task = self.wake_task(mac.clone(), addr, Arc::default());
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move { task() }).await;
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
                        format!(
                            "{name} 30 秒内没有醒来。看看 PS5 的省电设置里是否允许通过网络开机。"
                        ),
                    ),
                    Err(WakeError::Canceled) => {}
                    Err(WakeError::Other(e)) => {
                        this.fail(window, cx, format!("没能唤醒{name}：{e}"))
                    }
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
        if let (Some(gw), Some(mac)) = (self.gateway.as_ref(), mac.clone()) {
            // Deleted on purpose: this computer's isn't handed back on its own.
            let key = (gw.id.clone(), mac.clone());
            if !self.sync_skipped.contains(&key) {
                self.sync_skipped.push(key);
                self.save_sync_skipped();
            }
            let (backend, gw) = (self.backend.clone(), gw.address.clone());
            cx.spawn_in(window, async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        backend::gw_ok(&*backend, &gw, &Request::Forget { mac })
                    })
                    .await;
                this.update_in(cx, |this, window, cx| {
                    match result {
                        Ok(()) => this.notify(window, cx, format!("网关已删除{name} 的配对")),
                        Err(e) => this.fail(window, cx, format!("没能删除{name} 的配对：{e:#}")),
                    }
                    this.rediscover(false, window, cx);
                })
                .ok();
            })
            .detach();
            cx.notify();
            return;
        }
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

    /// 同步到网关: hands this computer's pairing with the console to the
    /// gateway, which then streams it without pairing again (FR-CON-09).
    pub fn sync_pairing(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_host(ix, false, window, cx);
    }

    /// Hands the gateway, on its own, the next of this computer's pairings
    /// it lacks; each answer asks the list again, which hands the next.
    fn auto_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(gw) = self.gateway.as_ref() else {
            return;
        };
        if self.busy.syncing.is_some() {
            return;
        }
        let next = self.hosts.iter().enumerate().find_map(|(ix, h)| {
            let mac = h.mac.as_ref().filter(|_| h.local_pairing)?;
            let key = (gw.id.clone(), mac.clone());
            (!self.auto_synced.contains(&key) && !self.sync_skipped.contains(&key))
                .then_some((ix, key))
        });
        let Some((ix, key)) = next else {
            return;
        };
        self.auto_synced.insert(key);
        self.sync_host(ix, true, window, cx);
    }

    fn save_sync_skipped(&self) {
        if let Err(e) = self.backend.save_sync_skipped(&self.sync_skipped) {
            log::warn!("saving the pairings not to sync: {e:#}");
        }
    }

    fn sync_host(&mut self, ix: usize, auto: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(gw), Some(h)) = (
            self.gateway.as_ref(),
            self.hosts.get(ix).filter(|h| h.local_pairing),
        ) else {
            return;
        };
        let Some(mac) = h.mac.clone() else {
            return;
        };
        if self.busy.syncing.is_some() {
            return;
        }
        self.busy.syncing = Some(mac.clone());
        let (backend, address, gw_name, name) = (
            self.backend.clone(),
            gw.address.clone(),
            gw.name.clone(),
            h.name.clone(),
        );
        let key = (gw.id.clone(), mac.clone());
        let how = if auto { "自动" } else { "" };
        cx.spawn_in(window, async move |this, cx| {
            let asked = address.clone();
            let result = cx
                .background_spawn(async move { backend::gw_import(&*backend, &asked, &mac) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.busy.syncing = None;
                match result {
                    Ok(Some(r)) => {
                        // Handed back by hand: on its own again from now.
                        if let Some(i) = this.sync_skipped.iter().position(|k| *k == key) {
                            this.sync_skipped.remove(i);
                            this.save_sync_skipped();
                        }
                        if this.gateway.as_ref().is_some_and(|g| g.address == address) {
                            if !this.registered.iter().any(|x| x.mac == r.mac) {
                                this.registered.push(r);
                            }
                            this.remerge();
                        }
                        this.notify(window, cx, format!("已把{name} 的配对{how}同步到网关 {gw_name}"));
                    }
                    // Paired through the gateway meanwhile; the list asked
                    // again shows it.
                    Ok(None) if auto => {}
                    Ok(None) => this.notify(window, cx, format!("网关 {gw_name} 已经和{name} 配对过了，用它自己的配对")),
                    Err(e) if auto => this.fail(
                        window,
                        cx,
                        format!("没能把{name} 的配对自动同步到网关：{e:#}。可以在主机页点「同步到网关」再试"),
                    ),
                    Err(e) => this.fail(window, cx, format!("没能把{name} 的配对同步到网关：{e:#}")),
                }
                this.rediscover(false, window, cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    // --- Connecting -------------------------------------------------------

    /// 连接: wakes the console first if it is in standby, then logs in and
    /// waits for the first picture.
    pub fn start_connect(&mut self, host: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(h) = self.hosts.get(host) else {
            return;
        };
        // A retry starts over.
        self.live = None;
        // A session the gateway keeps has the console up.
        let standby = h.power == Power::Standby && h.kept_until.is_none();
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
        let task = self.wake_task(mac, addr, cancel);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move { task() }).await;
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
        let kept = h.kept_until.is_some();
        c.steps.push(match (&self.gateway, kept) {
            (Some(_), true) => Step {
                title: "接回会话",
                detail: "网关一直开着和 PS5 的会话，不用重新登录".into(),
                took: None,
            },
            (Some(gw), false) => Step {
                title: "登录 PS5",
                detail: format!("网关 {} 用它配对时存下的密钥建立串流会话", gw.name).into(),
                took: None,
            },
            (None, _) => Step {
                title: "登录 PS5",
                detail: "用配对时存下的密钥建立串流会话".into(),
                took: None,
            },
        });
        c.steps.push(Step {
            title: "接收画面",
            // The way and the profile, once the stream has picked them.
            detail: if self.gateway.is_some() {
                "网关先测这条路的带宽，再选档位".into()
            } else {
                "按网络选档位".into()
            },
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
        let via = self.gateway.as_ref().map(|gw| stream::Via {
            gateway: gw.address.clone(),
            takeover: self.take_over.take() == Some(host),
            keep_minutes: self.settings.keep_minutes,
        });
        let req = StreamRequest {
            mac,
            addr: h.addr.clone(),
            quality: quality(&self.settings),
            jitter_cap: self.settings.jitter_cap(),
            protection: self.settings.preset.protection(),
            synthesis: self.settings.interp.mode(),
            display_hz: DISPLAY_HZ,
            surface,
            via,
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
                let detail = self.stream_detail(&stream.info());
                if let Some(step) = self.connect.as_mut().and_then(|c| c.steps.last_mut()) {
                    step.detail = detail;
                }
                self.live = Some(Live {
                    host,
                    stream,
                    video,
                    id,
                });
                self.poll_stream(window, cx);
            }
            Err(e) => match e.downcast_ref::<stream::InUse>() {
                // Another device has it: offer to take it over.
                Some(in_use) => {
                    self.hosts[host].in_use_by = Some(Controller {
                        device: in_use.device.clone(),
                        minutes: (in_use.seconds / 60) as u32,
                    });
                    self.connect = None;
                    self.go(Screen::Main(Page::Hosts), cx);
                    self.open_takeover(host, window, cx);
                }
                None => c.failed = Some(ConnectFailure::Stream(format!("{e:#}").into())),
            },
        }
        cx.notify();
    }

    /// "经网关 home-gw · Tailscale 直连 · 1080p · 60 帧 · 10 Mbps · HEVC".
    fn stream_detail(&self, info: &stream::StreamInfo) -> SharedString {
        let profile = stream::profile::describe(&info.profile);
        match (&self.gateway, info.gateway) {
            (Some(gw), true) => format!("经网关 {} · {} · {profile}", gw.name, info.path.label()),
            _ => format!("{} · {profile}", info.path.label()),
        }
        .into()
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
            // The gateway has said what it asked the console for.
            let detail = matches!(event, StreamEvent::Connected)
                .then(|| {
                    self.live
                        .as_ref()
                        .map(|l| self.stream_detail(&l.stream.info()))
                })
                .flatten();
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
                        if let (Some(step), Some(detail)) = (c.steps.last_mut(), detail) {
                            step.detail = detail;
                        }
                    }
                    // The console took it: worth remembering.
                    if let Some(Passcode::Sent {
                        pin,
                        remember: true,
                    }) = unlocked
                    {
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
                // The gateway gave up the session while we were cut off.
                StreamEvent::Ended(_)
                    if self.session.as_ref().is_some_and(|s| {
                        matches!(s.link, Link::Lost { .. } | Link::Resuming { .. })
                    }) =>
                {
                    self.expire(now);
                }
                StreamEvent::Ended(why) => match why {
                    Some(why) => self.stream_failed(why.into(), window, cx),
                    None => {
                        let name = self.hosts[host].name.clone();
                        self.stream_failed(format!("{name} 结束了串流").into(), window, cx);
                    }
                },
                StreamEvent::Interrupted => self.link_lost(None, cx),
                StreamEvent::Resumed => {
                    if let Some(s) = &mut self.session
                        && let Link::Lost { since, .. } | Link::Resuming { since, .. } = s.link
                    {
                        s.log.cut_ended(now, true);
                        s.link = Link::Recovered {
                            cut: now.saturating_duration_since(since),
                            until: now + PANEL_AFTER,
                        };
                    }
                }
                StreamEvent::TakenOver { by } => {
                    if self.session.is_some() {
                        self.taken_over(&by, window, cx);
                    } else {
                        self.stream_failed(format!("{by} 接管了这台 PS5").into(), window, cx);
                    }
                }
                StreamEvent::SuggestDowngrade { to, measured_kbps } => {
                    let mbps = measured_kbps as f32 / 1000.0;
                    if self.settings.on_weak == OnWeak::Auto {
                        if let Some(l) = &self.live {
                            l.stream.step_down();
                        }
                        self.hud_note = Some((
                            format!("网络只够 {mbps:.1} Mbps，降到 {to}"),
                            now + NOTE_FOR,
                        ));
                    } else {
                        self.hud_note = Some((
                            format!("网络只够 {mbps:.1} Mbps · 按 Esc 可以降档"),
                            now + NOTE_FOR,
                        ));
                        self.downgrade = Some(to);
                    }
                    self.update_hud(now);
                }
                StreamEvent::Rebuilding { to } => {
                    self.downgrade = None;
                    self.hud_note = Some((format!("正在切换到 {to}…"), now + NOTE_FOR));
                    self.update_hud(now);
                }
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
                    Some(Passcode::Remembered) => {
                        "记住的密码不对了（可能在 PS5 上改过），已经忘掉，请重新输入。"
                    }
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
        let gateway = self.gateway.as_ref().map(|g| g.address.clone());
        cx.background_spawn(async move {
            let what = if pin.is_some() {
                "remembering"
            } else {
                "forgetting"
            };
            let done = match gateway {
                Some(gw) => backend::gw_ok(
                    &*backend,
                    &gw,
                    &Request::LoginPin {
                        mac: mac.clone(),
                        pin,
                    },
                ),
                None => backend.remember_login_pin(&mac, pin.as_deref()),
            };
            if let Err(e) = done {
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
            self.leave_stream(window, cx);
            self.go(Screen::Main(Page::Hosts), cx);
            self.fail(window, cx, format!("串流断了：{why}"));
        }
    }

    pub fn cancel_connect(&mut self, cx: &mut Context<Self>) {
        self.connect = None;
        // Half started: nothing for the gateway to keep.
        if let Some(live) = self.live.take() {
            live.stream.end_session();
        }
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
        let name = h.name.clone();
        let info = self.live.as_ref().map(|l| l.stream.info());
        let (route, profile) = match info {
            Some(info) => {
                let route = match (&self.gateway, info.gateway) {
                    (Some(gw), true) => format!("经网关 {} · {}", gw.name, info.path.label()),
                    _ => info.path.label().to_string(),
                };
                (route, stream::profile::describe(&info.profile).to_string())
            }
            None => (String::new(), String::new()),
        };
        let wifi = self.backend.wifi();
        let log = SessionLog::new(
            name,
            route,
            profile,
            (
                crate::pages::local_date(),
                crate::pages::local_time_of_day(),
            ),
            now(cx),
            wifi,
        );
        self.session = Some(Session {
            host,
            started,
            cuts: 0,
            last_cut: None,
            link,
            log,
        });
        if self.settings.fullscreen && !window.is_fullscreen() {
            window.toggle_fullscreen();
            self.entered_fullscreen = true;
        }
        self.stream_menu = false;
        self.downgrade = None;
        self.hud_note = None;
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
    fn leave_stream(&mut self, window: &mut Window, cx: &gpui::App) {
        if let Some(mut s) = self.session.take() {
            if let Some(live) = &self.live {
                for gap in live.stream.stalls(true) {
                    s.log.gap(gap);
                }
            }
            if let Some(report) = s.log.report(now(cx)) {
                if let Err(e) = self.backend.save_report(&report) {
                    log::warn!("keeping the session report: {e:#}");
                }
                self.reports.insert(0, report);
                self.reports.truncate(backend::KEEP_REPORTS);
                self.report_ix = 0;
                self.report_back = Screen::Main(Page::Diagnostics);
            }
        }
        self.live = None;
        self.downgrade = None;
        // The gateway's sessions changed: ask soon.
        self.gateway_at = None;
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
            let note = self
                .hud_note
                .as_ref()
                .filter(|(_, until)| now < *until)
                .map(|(n, _)| n.as_str());
            live.stream.set_hud(crate::pages::stream::hud(
                &self.stats,
                self.settings.overlay,
                hint,
                note,
            ));
        }
    }

    pub fn stream_key_down(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        let plain = !(m.control || m.alt || m.platform || m.function);
        // Esc isn't one of the gamepad's keys, so it can open the menu.
        if (m.control && m.alt && ks.key == "m")
            || (plain && ks.key == "escape" && !self.stream_menu)
        {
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

    /// 降档 in the stream menu: the gateway restarts the console session at
    /// the profile it suggested.
    pub fn accept_downgrade(&mut self, cx: &mut Context<Self>) {
        if self.downgrade.take().is_some()
            && let Some(live) = &self.live
        {
            live.stream.step_down();
        }
        self.stream_menu = false;
        cx.notify();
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
        self.leave_stream(window, cx);
        self.go(Screen::Main(Page::Hosts), cx);
    }

    /// The stream stopped getting data from the gateway. `heals_after`:
    /// the tests' network comes back by itself.
    pub fn link_lost(&mut self, heals_after: Option<Duration>, cx: &mut Context<Self>) {
        let now = now(cx);
        if let Some(s) = self
            .session
            .as_mut()
            .filter(|s| !matches!(s.link, Link::Lost { .. } | Link::Expired { .. }))
        {
            s.cuts += 1;
            s.last_cut = Some(hh_mm(crate::pages::local_time_of_day()));
            s.log.cut_began(now);
            s.link = Link::Lost {
                since: now,
                heals: heals_after.map(|d| now + d),
            };
            cx.notify();
        }
    }

    /// 立即重试: the link carries on from a fresh socket, as after a
    /// network change.
    pub fn retry_link(&mut self, cx: &mut Context<Self>) {
        let now = now(cx);
        if let Some(s) = &mut self.session
            && let Link::Lost { since, .. } = s.link
        {
            if let Some(live) = &self.live {
                live.stream.retry();
            }
            s.link = Link::Resuming {
                since,
                until: now + RESUME_WAIT,
            };
            cx.notify();
        }
    }

    /// The gateway no longer holds the session.
    fn expire(&mut self, now: Instant) {
        if let Some(s) = &mut self.session {
            let since = match s.link {
                Link::Lost { since, .. } | Link::Resuming { since, .. } => since,
                _ => now,
            };
            s.link = Link::Expired {
                played: since.saturating_duration_since(s.started),
                reconnecting: None,
            };
            s.log.end(now);
            // Nothing more will come; the panel shows without the picture.
            self.live = None;
        }
    }

    /// 重新连接 after the session expired: a new session from the start,
    /// on the connecting page. `false` (取消) leaves the panel up.
    pub fn reconnect(&mut self, start: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.session.as_ref().map(|s| s.host) else {
            return;
        };
        if start {
            self.leave_stream(window, cx);
            self.start_connect(host, window, cx);
        }
        cx.notify();
    }

    /// Off the stream to the hosts page or the report.
    pub fn end_stream(&mut self, to: Screen, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_stream(window, cx);
        self.go(to, cx);
    }

    /// Another device took the console over (FR-GW-05), as the gateway
    /// says. Its input watchdog has already released every key.
    pub fn taken_over(&mut self, by: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = &self.session else {
            return;
        };
        let (host, played) = (s.host, now(cx) - s.started);
        if let Some(s) = &mut self.session {
            s.log.taken_over(by);
        }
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
        self.leave_stream(window, cx);
        self.dialog_focus.focus(window, cx);
        self.go(Screen::Main(Page::Hosts), cx);
    }

    /// 接管: connects, telling the gateway to end the other device's stream.
    pub fn confirm_takeover(&mut self, host: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.takeover = None;
        self.take_over = Some(host);
        self.hosts[host].in_use_by = None;
        self.start_connect(host, window, cx);
    }

    /// 结束会话 on a console the gateway keeps.
    pub fn end_kept(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(gw), Some(mac)) = (
            self.gateway.as_ref(),
            self.hosts.get(ix).and_then(|h| h.mac.clone()),
        ) else {
            return;
        };
        let name = self.hosts[ix].name.clone();
        self.hosts[ix].kept_until = None;
        let (backend, gw) = (self.backend.clone(), gw.address.clone());
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(
                    async move { backend::gw_ok(&*backend, &gw, &Request::End { mac }) },
                )
                .await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(()) => this.notify(window, cx, format!("网关已结束{name}的会话")),
                    Err(e) => this.fail(window, cx, format!("没能结束{name}的会话：{e:#}")),
                }
                this.rediscover(false, window, cx);
            })
            .ok();
        })
        .detach();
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
        self.inputs
            .pair_name
            .update(cx, |name, cx| name.set_value("", window, cx));
        self.adding = true;
        self.dialog_focus.focus(window, cx);
        self.go(Screen::Main(Page::Hosts), cx);
    }

    /// Closes 添加主机; not while the console is being paired.
    pub fn close_pair(&mut self, cx: &mut Context<Self>) {
        if matches!(self.pair.stage, PairStage::Busy) {
            return;
        }
        self.adding = false;
        cx.notify();
    }

    pub fn open_edit(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(h) = self.hosts.get(ix) else {
            return;
        };
        let (name, note) = (h.name.clone(), h.note.clone().unwrap_or_default());
        self.editing = Some(ix);
        self.inputs
            .note
            .update(cx, |input, cx| input.set_value(note, window, cx));
        self.inputs.rename.update(cx, |input, cx| {
            input.set_value(name, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub fn close_edit(&mut self, cx: &mut Context<Self>) {
        self.editing = None;
        cx.notify();
    }

    /// Saves the name and note where the card's pairing is: the gateway's,
    /// or this computer's. This computer's copy of a gateway's pairing gets
    /// them too, so the two agree.
    pub fn confirm_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.editing else {
            return;
        };
        let Some(name) = consoles::console_name(&self.inputs.rename.read(cx).value()) else {
            return self.fail(window, cx, "名称不能是空的");
        };
        let note = consoles::console_note(&self.inputs.note.read(cx).value());
        self.editing = None;
        let Some(h) = self.hosts.get(ix) else {
            return;
        };
        let Some(mac) = h.mac.clone() else {
            return;
        };
        if h.name == name && h.note == note {
            return cx.notify();
        }
        let note_text = note.clone().unwrap_or_default();
        let local = self.local.iter().any(|r| r.mac == mac);
        let saved_here = local.then(|| self.backend.edit(&mac, Some(&name), Some(&note_text)));
        match (&self.gateway, h.paired) {
            (Some(gw), true) => {
                let (backend, gw) = (self.backend.clone(), gw.address.clone());
                let req = Request::Edit {
                    mac,
                    name: Some(name),
                    note: Some(note_text),
                };
                cx.spawn_in(window, async move |this, cx| {
                    let result = cx
                        .background_spawn(async move { backend::gw_ok(&*backend, &gw, &req) })
                        .await;
                    this.update_in(cx, |this, window, cx| {
                        match result {
                            Ok(()) => this.notify(window, cx, "已保存"),
                            Err(e) => this.fail(window, cx, format!("没能保存：{e:#}")),
                        }
                        this.local = backend::registered_or_log(&*this.backend);
                        this.rediscover(false, window, cx);
                    })
                    .ok();
                })
                .detach();
            }
            _ => match saved_here {
                Some(Ok(())) => {
                    if self.gateway.is_some() {
                        self.local = backend::registered_or_log(&*self.backend);
                        self.remerge();
                    } else {
                        self.reload_registered();
                    }
                    self.notify(window, cx, "已保存");
                }
                Some(Err(e)) => self.fail(window, cx, format!("没能保存：{e:#}")),
                None => {}
            },
        }
        cx.notify();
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
        let picked = candidates
            .get(self.pair.choice)
            .map(|&i| self.hosts[i].addr.clone());
        let typed = self.inputs.pair_addr.read(cx).value().trim().to_owned();
        let account = consoles::parse_account_id(&self.inputs.account.read(cx).value());
        let pin = consoles::parse_pin(self.inputs.pin.read(cx).value());
        let name = consoles::console_name(&self.inputs.pair_name.read(cx).value());
        let addr = picked.unwrap_or(typed);
        let (account, pin) = match (valid_ipv4(&addr), account, pin) {
            (false, _, _) => {
                return self.pair_error("填 PS5 在家里局域网的 IPv4 地址，比如 192.168.1.40", cx);
            }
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
        let gateway = self.gateway.as_ref().map(|g| g.address.clone());
        cx.spawn_in(window, async move |this, cx| {
            let target = addr.clone();
            let result = cx
                .background_spawn(async move {
                    match gateway {
                        Some(gw) => backend::gw_register(
                            &*backend,
                            &gw,
                            &target,
                            account,
                            pin,
                            name.as_deref(),
                        ),
                        None => backend.register(&target, account, pin, name.as_deref()),
                    }
                })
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
                if self.gateway.is_some() {
                    if !self.registered.iter().any(|x| x.mac == r.mac) {
                        self.registered.push(r.clone());
                    }
                    self.remerge();
                    self.rediscover(false, window, cx);
                } else {
                    self.reload_registered();
                }
                let name = if r.name.is_empty() {
                    "PS5".to_owned()
                } else {
                    r.name
                };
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

    /// 连接 under 手动填写.
    pub fn connect_manual_gateway(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let addr = self.inputs.gateway_addr.read(cx).value().trim().to_owned();
        if addr.is_empty() {
            self.gateway_error = Some("先填网关的 IP 或主机名".into());
            cx.notify();
        } else {
            self.connect_gateway(addr, true, window, cx);
        }
    }

    /// Asks `addr` whether it's a gateway; if so, uses it from now on.
    /// `chosen`: picked on the gateway page (otherwise the saved one, at
    /// start).
    pub fn connect_gateway(
        &mut self,
        addr: String,
        chosen: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy.gateway {
            return;
        }
        self.busy.gateway = true;
        self.gateway_error = None;
        let backend = self.backend.clone();
        let asked = addr.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { backend.gateway_hello(&asked) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.gateway_answered(addr, chosen, result, window, cx)
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn gateway_answered(
        &mut self,
        addr: String,
        chosen: bool,
        result: anyhow::Result<Gateway>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy.gateway = false;
        match result {
            Ok(gw) => {
                let switched = self.gateway.as_ref().is_none_or(|old| old.id != gw.id);
                log::info!(
                    "gateway {} ({}) at {addr}, {} · {:?} ms",
                    gw.name,
                    gw.version,
                    gw.path.label(),
                    gw.rtt_ms
                );
                if chosen {
                    self.notify(window, cx, format!("已连上网关 {}", gw.name));
                    let backend = self.backend.clone();
                    let saved = addr.clone();
                    cx.background_spawn(async move {
                        if let Err(e) = backend.save_gateway(Some(&saved)) {
                            log::warn!("saving the gateway: {e:#}");
                        }
                    })
                    .detach();
                    self.go(Screen::Main(Page::Hosts), cx);
                }
                self.gateway = Some(gw);
                self.gateway_down = None;
                self.local = backend::registered_or_log(&*self.backend);
                if switched {
                    // Its consoles, not this computer's or another gateway's.
                    self.registered.clear();
                    self.found = None;
                    self.gateway_consoles.clear();
                    self.remerge();
                }
                self.rediscover(false, window, cx);
            }
            Err(e) => {
                let why = format!("{e:#}");
                log::warn!("gateway at {addr}: {why}");
                if chosen {
                    self.gateway_error = Some(format!("没能连上 {addr}：{why}").into());
                } else {
                    // The saved one is away: home consoles meanwhile.
                    self.gateway_down = Some((addr, why.into()));
                    if self.gateway.is_none() {
                        self.reload_registered();
                        self.rediscover(false, window, cx);
                    }
                }
            }
        }
        cx.notify();
    }

    /// 不用网关: back to consoles on the home network, from this computer.
    pub fn forget_gateway(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.gateway = None;
        self.gateway_down = None;
        self.gateway_consoles.clear();
        self.gateway_at = None;
        self.found = None;
        for h in &mut self.hosts {
            h.kept_until = None;
            h.in_use_by = None;
        }
        self.reload_registered();
        let backend = self.backend.clone();
        cx.background_spawn(async move {
            if let Err(e) = backend.save_gateway(None) {
                log::warn!("forgetting the gateway: {e:#}");
            }
        })
        .detach();
        self.go(Screen::Main(Page::Hosts), cx);
        self.rediscover(false, window, cx);
    }

    /// Looks for gateways on every network this computer is on.
    pub fn scan_gateways(&mut self, cx: &mut Context<Self>) {
        if self.busy.scanning {
            return;
        }
        self.busy.scanning = true;
        let backend = self.backend.clone();
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move { backend.scan_gateways() })
                .await;
            this.update(cx, |this, cx| {
                this.busy.scanning = false;
                this.found_gateways = Some(found);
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
            let env = cx
                .background_spawn(async move { backend.environment() })
                .await;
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

        // Settings changed on the page: onto disk.
        if self.settings != self.saved_settings {
            self.saved_settings = self.settings.clone();
            if let Err(e) = self.backend.save_settings(&self.settings) {
                log::warn!("saving the settings: {e:#}");
            }
        }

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
            if let Some(s) = &mut self.session {
                let st = &self.stats;
                if let Some(rtt) = st.rtt_ms {
                    let ms = rtt + st.buffer_ms + st.decode_ms + st.synth_delay_ms.unwrap_or(0.0);
                    s.log.latency(now, ms);
                }
                for gap in live.stream.stalls(false) {
                    s.log.gap(gap);
                }
            }
            self.update_hud(now);
            dirty |= self.stream_menu;
        }

        // The gateway's sessions change by themselves.
        if self.gateway.is_some()
            && matches!(self.screen, Screen::Main(_))
            && !self.busy.rediscover
            && self.gateway_at.is_none_or(|at| now >= at + GATEWAY_REFRESH)
        {
            self.gateway_at = Some(now);
            self.rediscover(false, window, cx);
        }

        if self
            .hud_note
            .as_ref()
            .is_some_and(|(_, until)| now >= *until)
        {
            self.hud_note = None;
            self.update_hud(now);
        }

        let keep = self.keep();
        let mut expired = false;
        if let Some(s) = &mut self.session {
            let next = match s.link {
                Link::Playing => None,
                // The gateway has given up on it too by now.
                Link::Lost { since, .. } if now >= since + keep => {
                    expired = true;
                    None
                }
                Link::Lost {
                    since,
                    heals: Some(heals),
                } if now >= heals => {
                    s.log.cut_ended(now, true);
                    Some(Link::Recovered {
                        cut: now - since,
                        until: now + PANEL_AFTER,
                    })
                }
                // No answer to 立即重试 yet: the break shows again.
                Link::Resuming { since, until } if now >= until => {
                    Some(Link::Lost { since, heals: None })
                }
                Link::Recovered { until, .. } if now >= until => Some(Link::Playing),
                _ => None,
            };
            // Counting up or down while the link is anything but fine.
            dirty |= s.link != Link::Playing;
            if let Some(next) = next {
                s.link = next;
            }
        }
        if expired {
            self.expire(now);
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
    pub fn page_body(body: impl IntoElement) -> AnyElement {
        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                div()
                    .px(px(PAGE_GUTTER))
                    .pt(px(32.))
                    .pb(px(56.))
                    .child(div().w_full().max_w(px(PAGE_MAX)).mx_auto().child(body)),
            )
            .into_any_element()
    }

    /// A header button for one of the pages besides 主机, lit while it shows.
    fn header_button(
        &self,
        page: Page,
        active: bool,
        icon: impl Into<gpui_component::Icon>,
        tip: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id: SharedString = format!("nav-{page:?}").to_lowercase().into();
        ui::icon_button(id, icon, tip)
            .size(px(36.))
            .when(active, |b| b.selected(true))
            .on_click(cx.listener(move |this, _, _, cx| this.go(Screen::Main(page), cx)))
    }

    /// Where the hosts come from: the gateway in use, or the home network
    /// alone. Opens the gateway page.
    fn gateway_pill(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (selector, dot, label, detail) = match (&self.gateway, &self.gateway_down) {
            (Some(gw), _) => (
                "switch-gateway",
                Self::path_color(gw.path),
                format!("网关 {}", gw.name),
                Some(match gw.rtt_ms {
                    Some(ms) => format!("{} · {ms} ms", gw.path.label()),
                    None => gw.path.label().to_owned(),
                }),
            ),
            (None, Some((addr, _))) => (
                "gateway-pill-down",
                t::warn(),
                format!("网关 {addr} 连不上"),
                None,
            ),
            (None, None) => (
                "open-gateway",
                t::subtle(),
                "局域网直连".to_owned(),
                Some("连接网关".to_owned()),
            ),
        };
        let alone = self.gateway.is_none() && self.gateway_down.is_none();
        let pill = h_flex()
            .debug_selector(move || selector.into())
            .id("gateway-pill")
            .gap(px(8.))
            .h(px(32.))
            .px(px(12.))
            .rounded_full()
            .border_1()
            .border_color(t::line_strong())
            .bg(t::card())
            .cursor_pointer()
            .hover(|s| s.bg(t::raised()))
            .text_size(px(13.))
            .child(div().size(px(8.)).rounded_full().bg(dot))
            .child(div().font_weight(FontWeight::MEDIUM).child(label))
            .children(detail.map(|d| div().text_color(t::muted()).child(d)))
            .on_click(cx.listener(|this, _, _, cx| this.go(Screen::Gateway, cx)));
        // A second selector for "no gateway", which tests look for.
        div()
            .when(alone, |d| d.debug_selector(|| "gateway-empty".into()))
            .child(pill)
    }

    /// The bar over every page but the gateway's, connecting and the
    /// stream: the name (back to 主机) on the left; the gateway, 诊断, 关于
    /// and 设置 on the right.
    fn header(&self, active: Option<Page>, cx: &mut Context<Self>) -> impl IntoElement {
        let home = active == Some(Page::Hosts);
        let brand = h_flex()
            .debug_selector(|| "nav-hosts".into())
            .id("nav-hosts")
            .gap(px(10.))
            .px(px(6.))
            .py(px(4.))
            .rounded(px(8.))
            .when(!home, |d| d.cursor_pointer().hover(|s| s.bg(t::raised())))
            .when(!home, |d| {
                d.child(ui::icon(IconName::ChevronLeft, 18., t::muted()))
            })
            .child(ui::app_mark(28.))
            .child(
                div()
                    .text_size(px(15.))
                    .line_height(px(20.))
                    .font_weight(FontWeight::BOLD)
                    .child(crate::APP_NAME),
            )
            .on_click(cx.listener(|this, _, _, cx| this.go(Screen::Main(Page::Hosts), cx)));
        h_flex()
            .flex_none()
            .w_full()
            .h(px(60.))
            .px(px(24.))
            .gap(px(12.))
            .border_b_1()
            .border_color(t::divider())
            .bg(t::sidebar())
            .child(brand)
            .child(div().flex_1())
            .child(self.gateway_pill(cx))
            .child(div().w(px(1.)).h(px(20.)).mx(px(4.)).bg(t::line_strong()))
            .child(self.header_button(
                Page::Diagnostics,
                active == Some(Page::Diagnostics),
                gpui_kit_assets::IconName::Activity,
                "诊断",
                cx,
            ))
            .child(self.header_button(
                Page::About,
                active == Some(Page::About),
                IconName::Info,
                "关于",
                cx,
            ))
            .child(self.header_button(
                Page::Settings,
                active == Some(Page::Settings),
                IconName::Settings,
                "设置",
                cx,
            ))
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let screen = match self.screen {
            Screen::Connecting => self.render_connecting(window, cx),
            Screen::Streaming => self.render_streaming(window, cx),
            screen @ (Screen::Main(_)
            | Screen::Gateway
            | Screen::Report
            | Screen::Reports
            | Screen::RelayGuide) => {
                // The report pages light 诊断, where they are reached from.
                let (active, body) = match screen {
                    Screen::Main(Page::Hosts) => (Some(Page::Hosts), self.render_hosts(window, cx)),
                    Screen::Main(Page::Settings) => {
                        (Some(Page::Settings), self.render_settings(window, cx))
                    }
                    Screen::Main(Page::Diagnostics) => {
                        (Some(Page::Diagnostics), self.render_diagnostics(window, cx))
                    }
                    Screen::Main(Page::About) => (Some(Page::About), self.render_about(window, cx)),
                    Screen::Report => (Some(Page::Diagnostics), self.render_report(window, cx)),
                    Screen::Reports => (Some(Page::Diagnostics), self.render_reports(cx)),
                    Screen::RelayGuide => (None, self.render_relay_guide(window, cx)),
                    Screen::Gateway => (None, self.render_gateway(window, cx)),
                    _ => unreachable!("screens with their own layout"),
                };
                v_flex()
                    .size_full()
                    .child(self.header(active, cx))
                    .child(div().flex_1().min_h_0().w_full().child(body))
                    .into_any_element()
            }
        };
        let dialog = match (self.takeover, &self.ended, self.forgetting, self.editing) {
            (Some(host), _, _, _) => Some(self.render_takeover(host, cx)),
            (None, Some(_), _, _) => Some(self.render_taken_over(cx)),
            (None, None, Some(host), _) => Some(self.render_forget(host, cx)),
            (None, None, None, Some(host)) => Some(self.render_edit(host, cx)),
            _ if self.adding && matches!(self.screen, Screen::Main(_)) => {
                Some(self.render_pair(window, cx))
            }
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
                && self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.link == Link::Playing);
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
