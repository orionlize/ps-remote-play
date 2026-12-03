// SPDX-License-Identifier: AGPL-3.0-only
//! Clicks through the pages on gpui's headless test platform, against a
//! fake backend: a home network with one paired console in standby and one
//! unpaired console that is on. Elements are found by their ids
//! (`ui::button` and friends register them as debug selectors), and the
//! executor's clock is stepped where the app waits.
//!
//! The gateway is a fake too: the same consoles, answering on the control
//! connection, with the sessions our fake streams leave behind.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext};
use gpui_component::Root;
use gwproto::api::{ConsoleInfo, ErrorCode, Pairing, PowerState, Request, Response, SessionInfo};

use crate::app::{
    AppView, ConnectFailure, Ended, Link, Page, PairStage, Passcode, PsnStage, Screen,
};
use crate::backend::Backend;
use crate::model::*;
use crate::stream::{
    self, Pad, Quality, Stream, StreamEvent, StreamInfo, StreamRequest, StreamStats, Via,
};

const LIVING: &str = "aa0000000001";
/// Whose PSN sign-in the fake backend reports; "AQIDBAUGBwg=" in base64.
const TESTER: psn::Account = psn::Account {
    user_id: 0x0807_0605_0403_0201,
    online_id: None,
};
const STUDY: &str = "bb0000000002";
/// The fake gateway's MagicDNS name, and this computer's device ID.
const GW: &str = "home-gw.tail1234.ts.net";
const ME: &str = "this-laptop";

/// The gateway at home: it sees what discovery here sees, and has paired
/// with the living-room console.
struct FakeGateway {
    /// It answers on these addresses.
    addrs: Vec<String>,
    consoles: Vec<ConsoleInfo>,
    /// What the app asked it, in order (Consoles left out).
    asked: Vec<Request>,
    /// Its pairing store fails: Import is refused.
    import_fails: bool,
}

/// The fake gateway's answer when asked at `addr`.
fn self_hello(addr: &str) -> Gateway {
    Gateway {
        name: "home-gw".into(),
        address: addr.into(),
        version: "0.1.0".into(),
        id: "gw-1".into(),
        path: if addr.starts_with("192.168.") {
            PathKind::Lan
        } else {
            PathKind::Direct
        },
        rtt_ms: Some(31),
    }
}

fn home_gateway() -> FakeGateway {
    let console = |mac: &str, name: &str, addr: &str, state, paired| ConsoleInfo {
        note: None,
        mac: mac.into(),
        name: name.into(),
        addr: Some(addr.into()),
        state,
        paired,
        ps5: true,
        session: None,
    };
    FakeGateway {
        addrs: vec![
            GW.into(),
            "nas.tail1234.ts.net".into(),
            "192.168.1.2".into(),
        ],
        consoles: vec![
            console(
                LIVING,
                "客厅 PS5",
                "192.168.1.23",
                PowerState::Standby,
                true,
            ),
            console(STUDY, "书房 PS5", "192.168.1.31", PowerState::Ready, false),
        ],
        asked: Vec::new(),
        import_fails: false,
    }
}

impl FakeGateway {
    fn console(&mut self, mac: &str) -> &mut ConsoleInfo {
        self.consoles
            .iter_mut()
            .find(|c| c.mac == mac)
            .expect("a console the gateway knows")
    }
}

fn session(
    device_id: &str,
    device_name: &str,
    attached: bool,
    kept_left: Option<u64>,
) -> SessionInfo {
    SessionInfo {
        device_id: device_id.into(),
        device_name: device_name.into(),
        attached,
        seconds: 42 * 60,
        kept_left,
        profile: None,
    }
}

/// What the fake backend's world looks like; tests change it as they go.
struct World {
    registered: Vec<Registered>,
    found: Vec<Found>,
    /// The next wakeup fails this way; `None` wakes.
    wake: Option<WakeError>,
    wakes: usize,
    /// The next pairing fails this way; `None` pairs.
    pair: Option<PairError>,
    /// The next PSN sign-in fails this way; `None` is account TESTER.
    psn: Option<psn::Error>,
    /// The sign-in codes asked about.
    psn_codes: Vec<String>,
    /// Gateway scans run.
    scans: usize,
    powersave: bool,
    /// The next stream fails to start this way; `None` starts.
    stream_fails: Option<String>,
    streams: usize,
    /// What the last stream was asked for: 画质 and the jitter buffer's cap.
    asked: Option<(Quality, Duration)>,
    /// ...and 补帧 + FEC 保护策略.
    asked_synthesis: Option<stream::SynthMode>,
    asked_protection: Option<gwproto::api::Protection>,
    /// What a new stream reports at once.
    stream_answers: Vec<StreamEvent>,
    /// The current stream's events, for the tests to add to.
    stream_events: Arc<Mutex<Vec<StreamEvent>>>,
    /// Every keyboard state the app sent.
    keys: Arc<Mutex<Vec<Pad>>>,
    /// Whether the picture is over the window.
    on_top: Arc<Mutex<bool>>,
    /// What the stream measures.
    stats: Arc<Mutex<StreamStats>>,
    /// Stalls the stream has worked out, for the app to take.
    stalls: Arc<Mutex<Vec<stream::stalls::Gap>>>,
    /// Settings on disk, and the session reports kept, oldest first.
    settings: Option<Settings>,
    reports: Vec<SessionReport>,
    /// The HUD over the picture.
    hud: Arc<Mutex<Option<String>>>,
    /// Login passcodes sent to the console.
    pins: Arc<Mutex<Vec<String>>>,
    /// The gateway on the tailnet, if any.
    gateway: Option<Arc<Mutex<FakeGateway>>>,
    saved_gateway: Option<String>,
    sync_skipped: Vec<(String, String)>,
    /// How the last stream was to go: through which gateway, taking over.
    asked_via: Option<Option<Via>>,
    /// What the app asked of its streams besides the above: "retry",
    /// "step_down", "end_session".
    calls: Arc<Mutex<Vec<&'static str>>>,
}

struct FakeStream {
    info: StreamInfo,
    events: Arc<Mutex<Vec<StreamEvent>>>,
    keys: Arc<Mutex<Vec<Pad>>>,
    on_top: Arc<Mutex<bool>>,
    stats: Arc<Mutex<StreamStats>>,
    stalls: Arc<Mutex<Vec<stream::stalls::Gap>>>,
    hud: Arc<Mutex<Option<String>>>,
    pins: Arc<Mutex<Vec<String>>>,
    calls: Arc<Mutex<Vec<&'static str>>>,
    /// Through the gateway: which console, and how long it's kept after.
    gateway: Option<(Arc<Mutex<FakeGateway>>, String, u32)>,
    end: AtomicBool,
}

impl Drop for FakeStream {
    /// The gateway keeps the session, or ends it when asked to.
    fn drop(&mut self) {
        if let Some((gw, mac, keep)) = &self.gateway {
            let mut g = gw.lock().unwrap();
            let c = g.console(mac);
            // Unless another device has taken it.
            if c.session.as_ref().is_some_and(|s| s.device_id == ME) {
                c.session = (!self.end.load(Ordering::Relaxed))
                    .then(|| session(ME, "laptop", false, Some(u64::from(*keep) * 60)));
            }
        }
    }
}

impl Stream for FakeStream {
    fn info(&self) -> StreamInfo {
        self.info
    }

    fn events(&self) -> Vec<StreamEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    fn set_size(&self, _: u32, _: u32, _: f32) {}

    fn set_on_top(&self, on_top: bool) {
        *self.on_top.lock().unwrap() = on_top;
    }

    fn set_keys(&self, keys: Pad) {
        self.keys.lock().unwrap().push(keys);
    }

    fn stats(&self) -> StreamStats {
        *self.stats.lock().unwrap()
    }

    fn set_hud(&self, hud: Option<stream::Hud>) {
        *self.hud.lock().unwrap() = hud.map(|h| h.to_string());
    }

    fn set_login_pin(&self, pin: &str) {
        self.pins.lock().unwrap().push(pin.to_owned());
    }

    fn retry(&self) {
        self.calls.lock().unwrap().push("retry");
    }

    fn step_down(&self) {
        self.calls.lock().unwrap().push("step_down");
    }

    fn end_session(&self) {
        self.calls.lock().unwrap().push("end_session");
        self.end.store(true, Ordering::Relaxed);
    }

    fn stalls(&self, _all: bool) -> Vec<stream::stalls::Gap> {
        std::mem::take(&mut *self.stalls.lock().unwrap())
    }
}

fn home() -> World {
    World {
        registered: vec![Registered {
            note: None,
            mac: LIVING.into(),
            name: "客厅 PS5".into(),
            addr: Some("192.168.1.23".into()),
            login_pin: None,
        }],
        found: vec![
            Found {
                mac: Some(LIVING.into()),
                name: "客厅 PS5".into(),
                addr: "192.168.1.23".into(),
                ready: false,
            },
            Found {
                mac: Some(STUDY.into()),
                name: "书房 PS5".into(),
                addr: "192.168.1.31".into(),
                ready: true,
            },
        ],
        wake: None,
        wakes: 0,
        pair: None,
        psn: None,
        psn_codes: Vec::new(),
        scans: 0,
        powersave: false,
        stream_fails: None,
        streams: 0,
        asked: None,
        asked_synthesis: None,
        asked_protection: None,
        stream_answers: vec![StreamEvent::Connected, StreamEvent::FirstFrame],
        stream_events: Arc::default(),
        keys: Arc::default(),
        on_top: Arc::default(),
        stats: Arc::default(),
        stalls: Arc::default(),
        settings: None,
        reports: Vec::new(),
        hud: Arc::default(),
        pins: Arc::default(),
        gateway: None,
        saved_gateway: None,
        sync_skipped: Vec::new(),
        asked_via: None,
        calls: Arc::default(),
    }
}

struct Fake(Mutex<World>);

impl Fake {
    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }
}

impl Backend for Fake {
    fn registered(&self) -> anyhow::Result<Vec<Registered>> {
        Ok(self.world().registered.clone())
    }

    fn pairing(&self, mac: &str) -> anyhow::Result<Pairing> {
        let w = self.world();
        let r = w
            .registered
            .iter()
            .find(|r| r.mac == mac)
            .ok_or_else(|| anyhow::anyhow!("not paired here"))?;
        Ok(Pairing {
            note: r.note.clone(),
            mac: r.mac.clone(),
            name: r.name.clone(),
            target: 1_000_100,
            regist_key: "11".repeat(16),
            rp_key_type: 2,
            rp_key: "22".repeat(16),
            console_pin: 0,
            addr: r.addr.clone(),
            login_pin: r.login_pin.clone(),
        })
    }

    fn forget(&self, mac: &str) -> anyhow::Result<()> {
        self.world().registered.retain(|r| r.mac != mac);
        Ok(())
    }

    fn edit(&self, mac: &str, name: Option<&str>, note: Option<&str>) -> anyhow::Result<()> {
        let mut w = self.world();
        let r = w
            .registered
            .iter_mut()
            .find(|r| r.mac == mac)
            .expect("paired");
        if let Some(name) = name {
            r.name = name.to_owned();
        }
        if let Some(note) = note {
            r.note = consoles::console_note(note);
        }
        Ok(())
    }

    fn remember_login_pin(&self, mac: &str, pin: Option<&str>) -> anyhow::Result<()> {
        let mut w = self.world();
        let r = w
            .registered
            .iter_mut()
            .find(|r| r.mac == mac)
            .expect("paired");
        r.login_pin = pin.map(str::to_owned);
        Ok(())
    }

    fn discover(&self, _: &[Registered]) -> anyhow::Result<Vec<Found>> {
        Ok(self.world().found.clone())
    }

    fn register(
        &self,
        addr: &str,
        _: [u8; 8],
        _: u32,
        name: Option<&str>,
    ) -> Result<Registered, PairError> {
        let mut w = self.world();
        if let Some(e) = w.pair.take() {
            return Err(e);
        }
        let known = w.found.iter().find(|f| f.addr == addr);
        let r = Registered {
            note: None,
            mac: known
                .and_then(|f| f.mac.clone())
                .unwrap_or_else(|| "cafe00000001".into()),
            name: name.map_or_else(
                || known.map_or_else(|| "PS5-777".into(), |f| f.name.clone()),
                str::to_owned,
            ),
            addr: Some(addr.into()),
            login_pin: None,
        };
        w.registered.push(r.clone());
        Ok(r)
    }

    fn psn_account(&self, code: &str) -> Result<psn::Account, psn::Error> {
        let mut w = self.world();
        w.psn_codes.push(code.to_owned());
        match w.psn.take() {
            Some(e) => Err(e),
            None => Ok(TESTER),
        }
    }

    fn wake(&self, mac: &str, _: &str, _: &AtomicBool) -> Result<(), WakeError> {
        let mut w = self.world();
        w.wakes += 1;
        if let Some(e) = w.wake.take() {
            return Err(e);
        }
        for f in w.found.iter_mut().filter(|f| f.mac.as_deref() == Some(mac)) {
            f.ready = true;
        }
        Ok(())
    }

    fn scan_gateways(&self) -> Vec<Gateway> {
        let mut w = self.world();
        w.scans += 1;
        // It answers on the home network.
        match &w.gateway {
            Some(_) => vec![self_hello("192.168.1.2")],
            None => Vec::new(),
        }
    }

    fn environment(&self) -> Environment {
        let w = self.world();
        let mut checks = vec![
            Check::ok("局域网", "在 wlan0 192.168.1.5 上找 PS5", "1 个网卡"),
            Check::ok("手柄", "DualSense · USB", "DualSense · USB"),
        ];
        checks.push(if w.powersave {
            Check::warn("Wi-Fi 省电", "已开启（wlan0）", "已开启")
        } else {
            Check::ok("Wi-Fi 省电", "已关闭（wlan0）", "已关闭")
        });
        Environment {
            checks,
            powersave: w.powersave.then(|| Powersave {
                iface: "wlan0".into(),
                connection: Some("家里的 Wi-Fi".into()),
            }),
            controller: Some("DualSense · USB".into()),
        }
    }

    fn start_stream(&self, req: StreamRequest) -> anyhow::Result<Box<dyn Stream>> {
        let mut w = self.world();
        assert!(
            req.surface.is_none(),
            "the test window has no Wayland surface"
        );
        w.streams += 1;
        w.asked = Some((req.quality, req.jitter_cap));
        w.asked_synthesis = Some(req.synthesis);
        w.asked_protection = Some(req.protection);
        w.asked_via = Some(req.via.clone());
        if let Some(e) = w.stream_fails.take() {
            anyhow::bail!(e);
        }
        let gateway = match &req.via {
            Some(via) => {
                let gw = w.gateway.clone().expect("a gateway to stream through");
                let mut g = gw.lock().unwrap();
                assert!(g.addrs.contains(&via.gateway));
                let c = g.console(&req.mac);
                if let Some(s) = c
                    .session
                    .as_ref()
                    .filter(|s| s.attached && s.device_id != ME)
                    && !via.takeover
                {
                    return Err(stream::InUse {
                        device: s.device_name.clone(),
                        seconds: s.seconds,
                    }
                    .into());
                }
                c.session = Some(session(ME, "laptop", true, None));
                drop(g);
                Some((gw, req.mac.clone(), via.keep_minutes))
            }
            None => None,
        };
        let events = Arc::new(Mutex::new(w.stream_answers.clone()));
        w.stream_events = events.clone();
        let profile = stream::profile::pick(stream::Path::Lan, req.quality);
        Ok(Box::new(FakeStream {
            info: StreamInfo {
                path: stream::Path::Lan,
                profile,
                mtu: None,
                synthesis: req.synthesis.initial(
                    req.display_hz,
                    profile.max_fps,
                    profile.bitrate_kbps < 8_000,
                ),
                auto_synthesis: req.synthesis == stream::SynthMode::Auto,
                gateway: req.via.is_some(),
            },
            events,
            keys: w.keys.clone(),
            on_top: w.on_top.clone(),
            stats: w.stats.clone(),
            stalls: w.stalls.clone(),
            hud: w.hud.clone(),
            pins: w.pins.clone(),
            calls: w.calls.clone(),
            gateway,
            end: AtomicBool::new(false),
        }))
    }

    fn saved_gateway(&self) -> Option<String> {
        self.world().saved_gateway.clone()
    }

    fn save_gateway(&self, addr: Option<&str>) -> anyhow::Result<()> {
        self.world().saved_gateway = addr.map(str::to_owned);
        Ok(())
    }

    fn sync_skipped(&self) -> Vec<(String, String)> {
        self.world().sync_skipped.clone()
    }

    fn save_sync_skipped(&self, skipped: &[(String, String)]) -> anyhow::Result<()> {
        self.world().sync_skipped = skipped.to_vec();
        Ok(())
    }

    fn gateway_hello(&self, addr: &str) -> anyhow::Result<Gateway> {
        let w = self.world();
        match &w.gateway {
            Some(g) if g.lock().unwrap().addrs.iter().any(|a| a == addr) => Ok(self_hello(addr)),
            _ => anyhow::bail!("{addr}:9420 上没有网关在应答"),
        }
    }

    fn gateway_call(&self, addr: &str, req: &Request, _: Duration) -> anyhow::Result<Response> {
        let gw = self.world().gateway.clone();
        let Some(gw) = gw else {
            anyhow::bail!("网关 {addr} 没有应答");
        };
        let mut g = gw.lock().unwrap();
        if !g.addrs.iter().any(|a| a == addr) {
            anyhow::bail!("网关 {addr} 没有应答");
        }
        if *req != Request::Consoles {
            g.asked.push(req.clone());
        }
        Ok(match req {
            Request::Consoles => Response::Consoles {
                consoles: g.consoles.clone(),
            },
            Request::Wake { mac } => {
                g.console(mac).state = PowerState::Ready;
                Response::Woke { ms: 12_000 }
            }
            Request::Register { addr, name, .. } => {
                let c = g
                    .consoles
                    .iter_mut()
                    .find(|c| c.addr.as_deref() == Some(addr.as_str()))
                    .expect("a console the gateway sees");
                c.paired = true;
                if let Some(name) = name {
                    c.name = name.clone();
                }
                Response::Registered {
                    mac: c.mac.clone(),
                    name: c.name.clone(),
                }
            }
            Request::Import { .. } if g.import_fails => {
                Response::error(ErrorCode::Internal, "disk full")
            }
            Request::Import { pairing, replace } => {
                let p = pairing.clone();
                match g.consoles.iter_mut().find(|c| c.mac == p.mac) {
                    Some(c) if c.paired && !replace => Response::error(
                        ErrorCode::AlreadyPaired,
                        "already paired with this gateway",
                    ),
                    Some(c) => {
                        c.paired = true;
                        Response::Registered {
                            mac: p.mac,
                            name: c.name.clone(),
                        }
                    }
                    None => {
                        g.consoles.push(ConsoleInfo {
                            note: None,
                            mac: p.mac.clone(),
                            name: p.name.clone(),
                            addr: p.addr,
                            state: PowerState::Offline,
                            paired: true,
                            ps5: true,
                            session: None,
                        });
                        Response::Registered {
                            mac: p.mac,
                            name: p.name,
                        }
                    }
                }
            }
            Request::Forget { mac } => {
                g.console(mac).paired = false;
                Response::Ok
            }
            Request::Edit { mac, name, note } => {
                let c = g.console(mac);
                if let Some(name) = name {
                    c.name = name.clone();
                }
                if let Some(note) = note {
                    c.note = consoles::console_note(note);
                }
                Response::Ok
            }
            Request::End { mac } => {
                g.console(mac).session = None;
                Response::Ok
            }
            Request::LoginPin { .. } => Response::Ok,
            other => panic!("the fake gateway doesn't do {other:?}"),
        })
    }

    fn device_id(&self) -> String {
        ME.into()
    }

    fn settings(&self) -> Option<Settings> {
        self.world().settings.clone()
    }

    fn save_settings(&self, settings: &Settings) -> anyhow::Result<()> {
        self.world().settings = Some(settings.clone());
        Ok(())
    }

    fn reports(&self) -> Vec<SessionReport> {
        self.world().reports.iter().rev().cloned().collect()
    }

    fn save_report(&self, report: &SessionReport) -> anyhow::Result<()> {
        self.world().reports.push(report.clone());
        Ok(())
    }
}

fn open<'a>(
    cx: &'a mut TestAppContext,
    world: World,
    flags: &[&str],
) -> (Arc<Fake>, Entity<AppView>, &'a mut VisualTestContext) {
    let args = Args::parse(flags.iter().map(|f| f.to_string())).unwrap();
    let fake = Arc::new(Fake(Mutex::new(world)));
    cx.update(|cx| {
        gpui_component::init(cx);
        crate::theme::apply(cx);
    });
    let mut view = None;
    let backend: Arc<dyn Backend> = fake.clone();
    let (_, cx) = cx.add_window_view(|window, cx| {
        let app = cx.new(|cx| AppView::new(backend, args, window, cx));
        view = Some(app.clone());
        Root::new(app, window, cx)
    });
    draw(cx);
    (fake, view.unwrap(), cx)
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    draw(cx);
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("nothing on screen is called {selector}"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    draw(cx);
}

/// Scrolls the page under the pointer until `selector` is in the window.
fn scroll_to(cx: &mut VisualTestContext, selector: &'static str) {
    for _ in 0..20 {
        draw(cx);
        let bounds = cx.debug_bounds(selector).expect(selector);
        let height = cx.update(|window, _| window.viewport_size().height);
        let dy = if bounds.bottom() > height {
            -400.
        } else if bounds.top() < gpui::px(0.) {
            400.
        } else {
            return;
        };
        let at = gpui::point(bounds.center().x, height / 2.);
        cx.simulate_mouse_move(at, None, Modifiers::default());
        cx.simulate_event(gpui::ScrollEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(dy))),
            ..Default::default()
        });
    }
    panic!("{selector} never scrolled into view");
}

fn shows(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    draw(cx);
    cx.debug_bounds(selector).is_some()
}

/// Steps the clock in the ticker's 100 ms beats, so every tick runs.
fn wait(cx: &mut VisualTestContext, total: Duration) {
    let beat = Duration::from_millis(100);
    let mut left = total;
    while !left.is_zero() {
        cx.executor().advance_clock(beat);
        cx.run_until_parked();
        left = left.saturating_sub(beat);
    }
    draw(cx);
}

fn screen(view: &Entity<AppView>, cx: &mut VisualTestContext) -> Screen {
    view.read_with(cx, |v, _| v.screen)
}

fn link(view: &Entity<AppView>, cx: &mut VisualTestContext) -> Link {
    view.read_with(cx, |v, _| v.session.as_ref().unwrap().link)
}

/// Wakes the living-room console and lands on the stream stand-in.
fn stream(view: &Entity<AppView>, cx: &mut VisualTestContext) {
    click(cx, "wake-connect-0");
    assert_eq!(screen(view, cx), Screen::Streaming);
}

fn lose_link(view: &Entity<AppView>, cx: &mut VisualTestContext, heals: Option<Duration>) {
    view.update(cx, |v, cx| v.link_lost(heals, cx));
    draw(cx);
}

/// The gateway at home comes up, and the app connects to it as if picked
/// on the gateway page.
fn with_gateway(fake: &Fake, view: &Entity<AppView>, cx: &mut VisualTestContext) {
    fake.world().gateway = Some(Arc::new(Mutex::new(home_gateway())));
    cx.update(|window, cx| view.update(cx, |v, cx| v.connect_gateway(GW.into(), true, window, cx)));
    draw(cx);
    view.read_with(cx, |v, _| {
        assert_eq!(v.gateway.as_ref().unwrap().name, "home-gw")
    });
}

fn gateway_asked(fake: &Fake) -> Vec<Request> {
    let gw = fake.world().gateway.clone().unwrap();
    gw.lock().unwrap().asked.clone()
}

fn calls(fake: &Fake) -> Vec<&'static str> {
    fake.world().calls.lock().unwrap().clone()
}

fn with_report(view: &Entity<AppView>, cx: &mut VisualTestContext) {
    view.update(cx, |v, _| {
        v.reports = vec![SessionReport::demo("经 home-gw 直连".into())]
    });
    draw(cx);
}

#[gpui::test]
fn the_header_switches_pages(cx: &mut TestAppContext) {
    let (_, view, cx) = open(cx, home(), &[]);
    for (item, page) in [
        ("nav-settings", Page::Settings),
        ("nav-diagnostics", Page::Diagnostics),
        ("nav-about", Page::About),
        ("nav-hosts", Page::Hosts),
    ] {
        click(cx, item);
        assert_eq!(screen(&view, cx), Screen::Main(page));
    }
}

#[gpui::test]
fn hosts_are_the_pairings_and_what_discovery_finds(cx: &mut TestAppContext) {
    let mut world = home();
    world.registered.push(Registered {
        note: None,
        mac: "cc0000000003".into(),
        name: "卧室 PS5".into(),
        addr: Some("192.168.1.44".into()),
        login_pin: None,
    });
    let (fake, view, cx) = open(cx, world, &[]);
    view.read_with(cx, |v, _| {
        let hosts: Vec<(&str, Power, bool)> = v
            .hosts
            .iter()
            .map(|h| (h.name.as_str(), h.power, h.paired))
            .collect();
        assert_eq!(
            hosts,
            [
                ("客厅 PS5", Power::Standby, true),
                ("卧室 PS5", Power::Offline, true),
                ("书房 PS5", Power::Ready, false),
            ]
        );
        assert!(v.gateway.is_none());
    });
    assert!(shows(cx, "gateway-empty"));
    // A card for each one added; the study's waits on the pairing page.
    assert!(shows(cx, "host-card-0") && shows(cx, "host-card-1"));
    assert!(!shows(cx, "host-card-2"));
    click(cx, "pair-new");
    assert!(shows(cx, "pair-choice-0"));
    click(cx, "nav-hosts");

    // The bedroom console comes on; rediscovering picks it up.
    fake.world().found.push(Found {
        mac: Some("cc0000000003".into()),
        name: "卧室 PS5".into(),
        addr: "192.168.1.44".into(),
        ready: true,
    });
    click(cx, "rediscover");
    view.read_with(cx, |v, _| assert_eq!(v.hosts[1].power, Power::Ready));
}

#[gpui::test]
fn waking_then_streaming_without_a_gateway_keeps_nothing(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    stream(&view, cx);
    assert_eq!(fake.world().wakes, 1);
    view.read_with(cx, |v, _| assert_eq!(v.hosts[0].power, Power::Ready));

    click(cx, "disconnect");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| {
        assert!(v.hosts[0].kept_until.is_none(), "no gateway to hold it");
        assert!(v.session.is_none());
    });
    // It's on now, so connecting goes straight in.
    click(cx, "connect-0");
    assert_eq!(screen(&view, cx), Screen::Streaming);
    assert_eq!(fake.world().wakes, 1);
}

#[gpui::test]
fn a_console_that_never_wakes_can_be_retried(cx: &mut TestAppContext) {
    let mut world = home();
    world.wake = Some(WakeError::NotReady);
    let (fake, view, cx) = open(cx, world, &[]);
    click(cx, "wake-connect-0");
    assert_eq!(screen(&view, cx), Screen::Connecting);
    view.read_with(cx, |v, _| {
        let c = v.connect.as_ref().unwrap();
        assert!(matches!(c.failed, Some(ConnectFailure::NotReady)));
    });
    click(cx, "retry");
    assert_eq!(screen(&view, cx), Screen::Streaming);
    assert_eq!(fake.world().wakes, 2);
}

#[gpui::test]
fn a_failed_wake_says_why_and_goes_back(cx: &mut TestAppContext) {
    let mut world = home();
    world.wake = Some(WakeError::Other("no registration for aa0000000001".into()));
    let (_, view, cx) = open(cx, world, &[]);
    click(cx, "wake-connect-0");
    view.read_with(cx, |v, _| {
        let c = v.connect.as_ref().unwrap();
        assert!(
            matches!(&c.failed, Some(ConnectFailure::Other(e)) if e.contains("no registration"))
        );
    });
    click(cx, "back");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| assert!(v.connect.is_none()));
}

#[gpui::test]
fn waking_only_leaves_the_console_ready(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    click(cx, "wake-0");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| {
        assert_eq!(v.hosts[0].power, Power::Ready);
        assert!(v.busy.waking.is_none());
    });
    assert_eq!(fake.world().wakes, 1);
}

#[gpui::test]
fn deleting_a_pairing_asks_first(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    click(cx, "forget-0");
    view.read_with(cx, |v, _| assert_eq!(v.forgetting, Some(0)));
    cx.simulate_keystrokes("escape");
    draw(cx);
    view.read_with(cx, |v, _| assert_eq!(v.forgetting, None));

    click(cx, "forget-0");
    click(cx, "forget-cancel");
    assert_eq!(fake.world().registered.len(), 1);

    click(cx, "forget-0");
    click(cx, "forget-confirm");
    assert!(fake.world().registered.is_empty());
    view.read_with(cx, |v, _| {
        assert_eq!(v.forgetting, None);
        // Still on the network, now as a console to pair.
        assert_eq!(v.hosts.len(), 2);
        assert!(v.hosts.iter().all(|h| !h.paired));
    });
    assert!(shows(cx, "pair-first"));
}

#[gpui::test]
fn taking_over_asks_first(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    {
        let gw = fake.world().gateway.clone().unwrap();
        let mut g = gw.lock().unwrap();
        let c = g.console(LIVING);
        c.state = PowerState::Ready;
        c.session = Some(session("study", "study-pc", true, None));
    }
    click(cx, "rediscover");
    view.read_with(cx, |v, _| {
        let other = v.hosts[0].in_use_by.as_ref().unwrap();
        assert_eq!((other.device.as_str(), other.minutes), ("study-pc", 42));
    });
    click(cx, "takeover-0");
    view.read_with(cx, |v, _| assert_eq!(v.takeover, Some(0)));
    cx.simulate_keystrokes("escape");
    draw(cx);
    view.read_with(cx, |v, _| assert_eq!(v.takeover, None));

    click(cx, "takeover-0");
    click(cx, "takeover-cancel");
    view.read_with(cx, |v, _| assert_eq!(v.takeover, None));

    // The gateway ends the other stream as ours starts.
    click(cx, "takeover-0");
    click(cx, "takeover-confirm");
    assert_eq!(screen(&view, cx), Screen::Streaming);
    let via = fake.world().asked_via.clone().unwrap().unwrap();
    assert!(via.takeover);
    view.read_with(cx, |v, _| {
        assert_eq!(v.takeover, None);
        assert!(v.hosts[0].in_use_by.is_none());
    });
}

#[gpui::test]
fn a_console_taken_meanwhile_offers_the_takeover(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    // Another device starts streaming after the list came.
    {
        let gw = fake.world().gateway.clone().unwrap();
        gw.lock().unwrap().console(LIVING).session = Some(session("study", "study-pc", true, None));
    }
    click(cx, "wake-connect-0");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| {
        assert_eq!(v.takeover, Some(0));
        assert_eq!(v.hosts[0].in_use_by.as_ref().unwrap().device, "study-pc");
        assert!(v.connect.is_none());
    });
    assert!(!fake.world().asked_via.clone().unwrap().unwrap().takeover);
    click(cx, "takeover-confirm");
    assert_eq!(screen(&view, cx), Screen::Streaming);
    assert!(fake.world().asked_via.clone().unwrap().unwrap().takeover);
}

#[gpui::test]
fn a_short_break_only_freezes_the_picture(cx: &mut TestAppContext) {
    let (_, view, cx) = open(cx, home(), &[]);
    stream(&view, cx);
    lose_link(&view, cx, Some(Duration::from_secs(2)));
    wait(cx, Duration::from_millis(1500));
    assert!(matches!(link(&view, cx), Link::Lost { .. }));
    assert!(!shows(cx, "lost-retry"), "no panel under 3 s");
    wait(cx, Duration::from_secs(1));
    assert!(matches!(link(&view, cx), Link::Recovered { .. }));
    wait(cx, Duration::from_secs(4));
    assert_eq!(link(&view, cx), Link::Playing);
    view.read_with(cx, |v, _| assert_eq!(v.session.as_ref().unwrap().cuts, 1));
}

#[gpui::test]
fn a_long_break_resumes_with_the_session_token(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    stream(&view, cx);
    stream_says(&fake, StreamEvent::Interrupted);
    wait(cx, Duration::from_secs(4));
    assert!(matches!(link(&view, cx), Link::Lost { .. }));
    // The panel is up from three seconds on.
    click(cx, "lost-retry");
    assert!(matches!(link(&view, cx), Link::Resuming { .. }));
    assert_eq!(calls(&fake), ["retry"]);
    // No answer in time: the break shows again; the link keeps trying.
    wait(cx, Duration::from_secs(6));
    assert!(matches!(link(&view, cx), Link::Lost { .. }));
    stream_says(&fake, StreamEvent::Resumed);
    wait(cx, Duration::from_millis(200));
    assert!(matches!(link(&view, cx), Link::Recovered { .. }));
    wait(cx, Duration::from_secs(4));
    assert_eq!(link(&view, cx), Link::Playing);
    view.read_with(cx, |v, _| assert_eq!(v.session.as_ref().unwrap().cuts, 1));
}

#[gpui::test]
fn disconnecting_during_a_break_keeps_the_session_from_the_break(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    stream(&view, cx);
    lose_link(&view, cx, None);
    wait(cx, Duration::from_secs(12));
    click(cx, "lost-disconnect");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, app| {
        let left = v.hosts[0].kept_until.unwrap() - crate::app::now(app);
        // Ten minutes from the break 12 s ago.
        assert!(left <= Duration::from_secs(10 * 60 - 12), "{left:?}");
        assert!(v.session.is_none());
    });
    // Then the gateway's own count.
    wait(cx, Duration::from_millis(200));
    view.read_with(cx, |v, _| assert!(v.hosts[0].kept_until.is_some()));
    assert!(calls(&fake).is_empty(), "detached, not ended");
    // Resuming skips waking: the gateway still holds the session.
    click(cx, "resume-0");
    assert_eq!(screen(&view, cx), Screen::Streaming);
    let asked = gateway_asked(&fake);
    assert_eq!(
        asked
            .iter()
            .filter(|r| matches!(r, Request::Wake { .. }))
            .count(),
        1
    );
}

#[gpui::test]
fn a_kept_session_can_be_ended(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    stream(&view, cx);
    click(cx, "disconnect");
    wait(cx, Duration::from_millis(200));
    view.read_with(cx, |v, _| assert!(v.hosts[0].kept_until.is_some()));
    assert!(shows(cx, "resume-0"));
    click(cx, "end-session-0");
    assert!(gateway_asked(&fake).contains(&Request::End { mac: LIVING.into() }));
    view.read_with(cx, |v, _| assert!(v.hosts[0].kept_until.is_none()));
    assert!(!shows(cx, "resume-0"));
}

#[gpui::test]
fn the_gateway_gives_up_after_the_keep_time(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    stream(&view, cx);
    lose_link(&view, cx, None);
    wait(cx, Duration::from_secs(10 * 60));
    assert!(matches!(link(&view, cx), Link::Expired { .. }));
    view.read_with(cx, |v, _| assert!(v.live.is_none(), "nothing more comes"));

    // A new session from the start.
    click(cx, "expired-reconnect");
    assert_eq!(screen(&view, cx), Screen::Streaming);
    assert_eq!(link(&view, cx), Link::Playing);
    view.read_with(cx, |v, _| assert_eq!(v.session.as_ref().unwrap().cuts, 0));
    assert_eq!(fake.world().streams, 2);
}

#[gpui::test]
fn the_gateway_saying_the_session_is_gone_during_a_break_expires_it(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    stream(&view, cx);
    stream_says(&fake, StreamEvent::Interrupted);
    wait(cx, Duration::from_secs(1));
    stream_says(
        &fake,
        StreamEvent::Ended(Some("网关那边已经没有这个会话了".into())),
    );
    wait(cx, Duration::from_millis(200));
    assert_eq!(screen(&view, cx), Screen::Streaming);
    assert!(matches!(link(&view, cx), Link::Expired { .. }));
}

#[gpui::test]
fn an_expired_session_leads_to_its_report(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    with_report(&view, cx);
    stream(&view, cx);
    lose_link(&view, cx, None);
    wait(cx, Duration::from_secs(10 * 60));
    click(cx, "expired-report");
    assert_eq!(screen(&view, cx), Screen::Report);
    view.read_with(cx, |v, _| assert!(v.session.is_none()));
    click(cx, "report-back");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Diagnostics));
    click(cx, "open-report");
    assert_eq!(screen(&view, cx), Screen::Report);
}

#[gpui::test]
fn being_taken_over_ends_the_stream_and_offers_it_back(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    stream(&view, cx);
    {
        let gw = fake.world().gateway.clone().unwrap();
        gw.lock().unwrap().console(LIVING).session = Some(session("study", "study-pc", true, None));
    }
    stream_says(
        &fake,
        StreamEvent::TakenOver {
            by: "study-pc".into(),
        },
    );
    wait(cx, Duration::from_millis(100));
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| {
        assert_eq!(v.ended.as_ref().unwrap().by, "study-pc");
        assert_eq!(v.hosts[0].in_use_by.as_ref().unwrap().device, "study-pc");
    });
    click(cx, "ended-takeback");
    view.read_with(cx, |v, _| {
        assert!(v.ended.is_none());
        assert_eq!(v.takeover, Some(0));
    });
}

#[gpui::test]
fn the_taken_over_dialog_links_to_the_report(cx: &mut TestAppContext) {
    let (_, view, cx) = open(cx, home(), &[]);
    with_report(&view, cx);
    view.update(cx, |v, _| {
        v.ended = Some(Ended {
            host: 0,
            by: "study-pc".into(),
            at: "20:41".into(),
            minutes: 42,
        })
    });
    click(cx, "ended-report");
    assert_eq!(screen(&view, cx), Screen::Report);
    view.read_with(cx, |v, _| assert!(v.ended.is_none()));
    click(cx, "report-network");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Diagnostics));
}

#[gpui::test]
fn without_sessions_the_report_is_empty(cx: &mut TestAppContext) {
    let (_, view, cx) = open(cx, home(), &["--page", "report"]);
    assert!(shows(cx, "report-empty"));
    click(cx, "report-back");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Diagnostics));
    assert!(shows(cx, "last-session-empty"));
    assert!(!shows(cx, "open-report"));
}

#[gpui::test]
fn unified_presets_configure_interp_quality_and_protection(cx: &mut TestAppContext) {
    use gwproto::api::Protection;
    use stream::SynthMode;
    let mut world = home();
    world.stream_answers = vec![StreamEvent::Connected];
    let (fake, view, cx) = open(cx, world, &[]);

    // Host card has no per-host preset switch; its link goes straight to Settings.
    assert!(!shows(cx, "host-preset-0"));
    click(cx, "change-profile");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Settings));

    // 延迟优先 -> 720p 60fps 10Mbps, 补帧关闭, 缓冲 20ms, FEC Low.
    click(cx, "preset-0");
    view.read_with(cx, |v, _| {
        assert_eq!(v.settings.preset, Preset::Latency);
        assert_eq!(v.settings.interp, Interp::Off);
        assert_eq!(v.settings.resolution, Some(720));
        assert_eq!(v.settings.fps, 60);
        assert_eq!(v.settings.bitrate_kbps, Some(10_000));
        assert!(!v.settings.is_customized());
    });
    click(cx, "nav-hosts");
    click(cx, "wake-connect-0");
    assert_eq!(
        fake.world().asked,
        Some((
            Quality {
                lines: Some(720),
                kbps: Some(10_000),
                fps: 60,
                codec: None,
            },
            Duration::from_millis(20),
        ))
    );
    assert_eq!(fake.world().asked_synthesis, Some(SynthMode::Off));
    assert_eq!(fake.world().asked_protection, Some(Protection::Low));
    click(cx, "cancel");

    // 流畅优先 -> 1080p 30fps 自动码率, 倍帧, 缓冲 100ms, FEC High; then tweak 补帧 -> 已微调.
    click(cx, "nav-settings");
    click(cx, "preset-2");
    view.read_with(cx, |v, _| {
        assert_eq!(v.settings.preset, Preset::Smooth);
        assert_eq!(v.settings.interp, Interp::Double);
        assert_eq!(
            (
                v.settings.resolution,
                v.settings.fps,
                v.settings.bitrate_kbps
            ),
            (Some(1080), 30, None)
        );
        assert!(!v.settings.is_customized());
    });
    scroll_to(cx, "interp-2");
    click(cx, "interp-2");
    view.read_with(cx, |v, _| {
        assert_eq!(v.settings.interp, Interp::Lowlat);
        assert!(v.settings.is_customized());
    });
    click(cx, "nav-hosts");
    click(cx, "connect-0");
    assert_eq!(fake.world().asked_synthesis, Some(SynthMode::Lowlat));
    assert_eq!(fake.world().asked_protection, Some(Protection::High));
}

fn fill_pairing(view: &Entity<AppView>, cx: &mut VisualTestContext, account: &str, pin: &str) {
    let (account, pin) = (account.to_owned(), pin.to_owned());
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.inputs
                .account
                .update(cx, |s, cx| s.set_value(account.as_str(), window, cx));
            v.inputs
                .pin
                .update(cx, |s, cx| s.set_value(pin.as_str(), window, cx));
        })
    });
    draw(cx);
}

fn name_pairing(view: &Entity<AppView>, cx: &mut VisualTestContext, name: &str) {
    let name = name.to_owned();
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.inputs
                .pair_name
                .update(cx, |s, cx| s.set_value(name.as_str(), window, cx));
        })
    });
    draw(cx);
}

#[gpui::test]
fn a_console_added_takes_the_name_typed(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    click(cx, "pair-new");
    name_pairing(&view, cx, "  游戏房\n PS5 ");
    fill_pairing(&view, cx, "AQIDBAUGBwg=", "12345678");
    click(cx, "pair-start");
    view.read_with(cx, |v, _| {
        assert!(matches!(&v.pair.stage, PairStage::Done(name) if name.as_ref() == "游戏房 PS5"));
    });
    assert_eq!(fake.world().registered[1].name, "游戏房 PS5");
    // The next one starts with the field empty again.
    click(cx, "pair-done");
    click(cx, "pair-new");
    view.read_with(cx, |v, cx| {
        assert!(v.inputs.pair_name.read(cx).value().is_empty())
    });
}

#[gpui::test]
fn a_console_added_through_the_gateway_takes_the_name_typed(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    click(cx, "pair-new");
    name_pairing(&view, cx, "游戏房 PS5");
    fill_pairing(&view, cx, "AQIDBAUGBwg=", "12345678");
    click(cx, "pair-start");
    assert!(matches!(
        gateway_asked(&fake).as_slice(),
        [Request::Register { name: Some(n), .. }] if n == "游戏房 PS5"
    ));
    view.read_with(cx, |v, _| {
        assert!(v.hosts.iter().any(|h| h.paired && h.name == "游戏房 PS5"))
    });
}

#[gpui::test]
fn pairing_checks_the_input_then_pairs(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    click(cx, "pair-new");
    // A dialog over the hosts page.
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| assert!(v.adding));

    click(cx, "pair-start");
    view.read_with(cx, |v, _| {
        assert!(v.pair.error.is_some());
        assert!(matches!(v.pair.stage, PairStage::Editing));
    });

    fill_pairing(&view, cx, "AQIDBAUGBwg=", "1234567");
    click(cx, "pair-start");
    view.read_with(cx, |v, _| assert!(v.pair.error.is_some(), "7 digits"));

    fill_pairing(&view, cx, "AQIDBAUGBwg=", "12345678");
    click(cx, "pair-start");
    view.read_with(cx, |v, _| {
        assert!(matches!(&v.pair.stage, PairStage::Done(name) if name.as_ref() == "书房 PS5"));
        assert!(v.hosts.iter().all(|h| h.paired));
        assert_eq!(v.hosts[1].power, Power::Ready);
    });
    assert_eq!(fake.world().registered.len(), 2);
    click(cx, "pair-done");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| assert!(!v.adding));
    // 取消 closes it too.
    click(cx, "pair-new");
    click(cx, "pair-cancel");
    view.read_with(cx, |v, _| assert!(!v.adding));
}

fn type_edit(view: &Entity<AppView>, cx: &mut VisualTestContext, name: &str, note: &str) {
    let (name, note) = (name.to_owned(), note.to_owned());
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.inputs
                .rename
                .update(cx, |s, cx| s.set_value(name.as_str(), window, cx));
            v.inputs
                .note
                .update(cx, |s, cx| s.set_value(note.as_str(), window, cx));
        })
    });
    draw(cx);
}

#[gpui::test]
fn a_console_added_can_be_renamed_and_noted(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    assert!(!shows(cx, "host-note-0"));
    click(cx, "edit-0");
    view.read_with(cx, |v, cx| {
        assert_eq!(v.editing, Some(0));
        assert_eq!(v.inputs.rename.read(cx).value().as_ref(), "客厅 PS5");
        assert!(v.inputs.note.read(cx).value().is_empty());
    });
    // An empty name keeps the dialog open.
    type_edit(&view, cx, "   ", "");
    click(cx, "edit-save");
    view.read_with(cx, |v, _| assert_eq!(v.editing, Some(0)));
    type_edit(&view, cx, " 大厅 PS5 ", " 楼下电视那台 ");
    click(cx, "edit-save");
    view.read_with(cx, |v, _| {
        assert_eq!(v.editing, None);
        assert_eq!(v.hosts[0].name, "大厅 PS5");
        assert_eq!(v.hosts[0].note.as_deref(), Some("楼下电视那台"));
    });
    assert!(shows(cx, "host-note-0"));
    assert_eq!(
        fake.world().registered[0].note.as_deref(),
        Some("楼下电视那台")
    );
    // Opening again shows both; clearing the note removes it.
    click(cx, "edit-0");
    view.read_with(cx, |v, cx| {
        assert_eq!(v.inputs.note.read(cx).value().as_ref(), "楼下电视那台")
    });
    type_edit(&view, cx, "大厅 PS5", "");
    click(cx, "edit-save");
    assert!(!shows(cx, "host-note-0"));
    assert_eq!(fake.world().registered[0].note, None);
}

#[gpui::test]
fn editing_through_the_gateway_saves_there_and_here(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, paired_here_too(), &[]);
    with_gateway(&fake, &view, cx);
    click(cx, "edit-0");
    type_edit(&view, cx, "大厅 PS5", "楼下");
    click(cx, "edit-save");
    assert!(gateway_asked(&fake).contains(&Request::Edit {
        mac: LIVING.into(),
        name: Some("大厅 PS5".into()),
        note: Some("楼下".into()),
    }));
    view.read_with(cx, |v, _| {
        assert_eq!(v.hosts[0].name, "大厅 PS5");
        assert_eq!(v.hosts[0].note.as_deref(), Some("楼下"));
    });
    // This computer's copy agrees.
    assert_eq!(fake.world().registered[0].name, "大厅 PS5");
    assert_eq!(fake.world().registered[0].note.as_deref(), Some("楼下"));
}

#[gpui::test]
fn a_rejected_pairing_can_be_retried(cx: &mut TestAppContext) {
    let mut world = home();
    world.pair = Some(PairError::Rejected);
    let (_, view, cx) = open(cx, world, &["--page", "pair"]);
    fill_pairing(&view, cx, "1234567890", "12345678");
    click(cx, "pair-start");
    view.read_with(cx, |v, app| {
        assert!(matches!(
            v.pair.stage,
            PairStage::Failed(PairError::Rejected)
        ));
        assert!(!v.hosts[1].paired);
        // The console shows new digits on the next try.
        assert!(v.inputs.pin.read(app).value().is_empty());
    });
    fill_pairing(&view, cx, "1234567890", "87654321");
    click(cx, "pair-start");
    view.read_with(cx, |v, _| assert!(v.hosts[1].paired));
}

#[gpui::test]
fn pairing_by_address(cx: &mut TestAppContext) {
    let (_, view, cx) = open(cx, home(), &["--page", "pair"]);
    // 书房 PS5 is the only one found; the next row is by address.
    click(cx, "pair-choice-1");
    fill_pairing(&view, cx, "1234567890", "12345678");
    click(cx, "pair-start");
    view.read_with(cx, |v, _| {
        assert!(v.pair.error.as_ref().unwrap().contains("IPv4"))
    });

    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.inputs
                .pair_addr
                .update(cx, |s, cx| s.set_value("192.168.1.40", window, cx))
        })
    });
    click(cx, "pair-start");
    view.read_with(cx, |v, _| {
        let h = v.hosts.iter().find(|h| h.name == "PS5-777").unwrap();
        assert!(h.paired);
        assert_eq!(h.addr, "192.168.1.40");
        assert_eq!(h.power, Power::Ready);
    });
}

#[gpui::test]
fn the_bundle_leaves_out_names_and_addresses(cx: &mut TestAppContext) {
    let (_, view, cx) = open(cx, home(), &[]);
    let dir = std::env::temp_dir().join(format!("client-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (path, bytes) = view.read_with(cx, |v, _| v.write_bundle(&dir)).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(bytes, text.len() as u64);
    for private in [
        "客厅",
        "192.168.1",
        LIVING,
        "wlan0",
        "laptop",
        "nas",
        "100.88.12.40",
    ] {
        assert!(
            !text.contains(private),
            "{private} is in the bundle:\n{text}"
        );
    }
    assert!(text.contains("已配对的主机：1 台"));
    assert!(text.contains("== 设置"));
}

fn fill_gateway(view: &Entity<AppView>, cx: &mut VisualTestContext, addr: &str) {
    let addr = addr.to_owned();
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.inputs
                .gateway_addr
                .update(cx, |s, cx| s.set_value(addr.as_str(), window, cx));
        })
    });
    draw(cx);
}

fn gateway_error(view: &Entity<AppView>, cx: &mut VisualTestContext) -> String {
    view.read_with(cx, |v, _| v.gateway_error.as_ref().unwrap().to_string())
}

#[gpui::test]
fn the_gateway_page_checks_the_address_then_asks_it(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    click(cx, "open-gateway");
    assert_eq!(screen(&view, cx), Screen::Gateway);
    // The scan finds nothing yet.
    view.read_with(cx, |v, _| {
        assert_eq!(v.found_gateways.as_ref().map(Vec::len), Some(0))
    });
    assert!(shows(cx, "found-empty"));

    click(cx, "gateway-manual");
    assert!(gateway_error(&view, cx).contains("先填"));
    // Nothing runs a gateway yet.
    fill_gateway(&view, cx, "nas.tail1234.ts.net");
    click(cx, "gateway-manual");
    assert!(gateway_error(&view, cx).contains("没有网关在应答"));
    view.read_with(cx, |v, _| assert!(v.gateway.is_none()));

    // Now the NAS does: typed in, it connects.
    fake.world().gateway = Some(Arc::new(Mutex::new(home_gateway())));
    click(cx, "gateway-manual");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| {
        let gw = v.gateway.as_ref().unwrap();
        assert_eq!(
            (gw.name.as_str(), gw.address.as_str()),
            ("home-gw", "nas.tail1234.ts.net")
        );
        assert!(v.gateway_error.is_none());
    });
    assert_eq!(
        fake.world().saved_gateway.as_deref(),
        Some("nas.tail1234.ts.net")
    );
    assert!(!shows(cx, "gateway-empty"));

    // And the way back to the home network alone.
    click(cx, "switch-gateway");
    click(cx, "gateway-forget");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| assert!(v.gateway.is_none()));
    assert_eq!(fake.world().saved_gateway, None);
    assert!(shows(cx, "gateway-empty"));
}

#[gpui::test]
fn the_gateway_page_scans_for_gateways(cx: &mut TestAppContext) {
    let mut world = home();
    world.gateway = Some(Arc::new(Mutex::new(home_gateway())));
    let (fake, view, cx) = open(cx, world, &["--page", "gateway"]);
    assert_eq!(fake.world().scans, 1);
    view.read_with(cx, |v, _| {
        let found = v.found_gateways.as_ref().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].address, "192.168.1.2");
    });
    assert!(!shows(cx, "found-empty"));

    // Its row connects, and stays marked in use on the next scan.
    click(cx, "found-connect-0");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| {
        assert_eq!(v.gateway.as_ref().unwrap().path, PathKind::Lan)
    });
    assert_eq!(fake.world().saved_gateway.as_deref(), Some("192.168.1.2"));
    click(cx, "switch-gateway");
    assert_eq!(fake.world().scans, 2);
    assert!(!shows(cx, "found-connect-0"));
    click(cx, "rescan");
    assert_eq!(fake.world().scans, 3);
}

#[gpui::test]
fn the_gateway_s_consoles_replace_the_home_network_s(cx: &mut TestAppContext) {
    let mut world = home();
    let mut gw = home_gateway();
    gw.consoles.push(ConsoleInfo {
        note: None,
        mac: "cc0000000003".into(),
        name: "卧室 PS5".into(),
        addr: None,
        state: PowerState::Offline,
        paired: true,
        ps5: true,
        session: None,
    });
    world.gateway = Some(Arc::new(Mutex::new(gw)));
    world.saved_gateway = Some(GW.into());
    let (fake, view, cx) = open(cx, world, &[]);
    view.read_with(cx, |v, _| {
        assert_eq!(v.gateway.as_ref().unwrap().address, GW);
        let hosts: Vec<(&str, Power, bool)> = v
            .hosts
            .iter()
            .map(|h| (h.name.as_str(), h.power, h.paired))
            .collect();
        assert_eq!(
            hosts,
            [
                ("客厅 PS5", Power::Standby, true),
                ("卧室 PS5", Power::Offline, true),
                ("书房 PS5", Power::Ready, false),
            ]
        );
    });
    // Its list again every few seconds.
    {
        let gw = fake.world().gateway.clone().unwrap();
        gw.lock().unwrap().console(LIVING).session = Some(session("study", "study-pc", true, None));
    }
    wait(cx, Duration::from_secs(6));
    view.read_with(cx, |v, _| {
        assert_eq!(v.hosts[0].in_use_by.as_ref().unwrap().device, "study-pc")
    });
}

#[gpui::test]
fn a_saved_gateway_that_does_not_answer_leaves_the_home_network(cx: &mut TestAppContext) {
    let mut world = home();
    world.saved_gateway = Some(GW.into());
    let (fake, view, cx) = open(cx, world, &[]);
    view.read_with(cx, |v, _| {
        assert!(v.gateway.is_none());
        assert_eq!(v.gateway_down.as_ref().unwrap().0, GW);
        // This computer's pairing, found here.
        assert_eq!(v.hosts[0].power, Power::Standby);
        assert!(v.hosts[0].paired);
    });
    assert!(shows(cx, "gateway-down"));
    fake.world().gateway = Some(Arc::new(Mutex::new(home_gateway())));
    click(cx, "gateway-retry");
    view.read_with(cx, |v, _| {
        assert!(v.gateway.is_some());
        assert!(v.gateway_down.is_none());
    });
    assert!(!shows(cx, "gateway-down"));
}

#[gpui::test]
fn wakes_and_streams_go_through_the_gateway(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    stream(&view, cx);
    assert_eq!(fake.world().wakes, 0, "not from here");
    assert_eq!(gateway_asked(&fake), [Request::Wake { mac: LIVING.into() }]);
    let via = fake.world().asked_via.clone().unwrap().unwrap();
    assert_eq!(
        via,
        Via {
            gateway: GW.into(),
            takeover: false,
            keep_minutes: 10,
        }
    );
    // 断开 leaves the session with the gateway.
    click(cx, "disconnect");
    wait(cx, Duration::from_millis(200));
    view.read_with(cx, |v, app| {
        let left = v.hosts[0].kept_until.unwrap() - crate::app::now(app);
        assert!(left > Duration::from_secs(9 * 60), "{left:?}");
    });
}

#[gpui::test]
fn canceling_while_connecting_ends_the_gateway_s_session(cx: &mut TestAppContext) {
    let mut world = home();
    world.stream_answers = Vec::new();
    let (fake, view, cx) = open(cx, world, &[]);
    with_gateway(&fake, &view, cx);
    click(cx, "wake-connect-0");
    assert_eq!(screen(&view, cx), Screen::Connecting);
    click(cx, "cancel");
    assert_eq!(calls(&fake), ["end_session"]);
    wait(cx, Duration::from_millis(200));
    view.read_with(cx, |v, _| assert!(v.hosts[0].kept_until.is_none()));
}

#[gpui::test]
fn a_suggested_step_down_waits_for_the_menu_unless_automatic(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    stream(&view, cx);
    stream_says(
        &fake,
        StreamEvent::SuggestDowngrade {
            to: "720p · 60 帧 · 6 Mbps · HEVC".into(),
            measured_kbps: 7_400,
        },
    );
    wait(cx, Duration::from_millis(100));
    assert!(calls(&fake).is_empty());
    let hud = fake.world().hud.lock().unwrap().clone().unwrap();
    assert!(hud.contains("7.4 Mbps"), "{hud}");
    cx.simulate_keystrokes("escape");
    click(cx, "menu-downgrade");
    assert_eq!(calls(&fake), ["step_down"]);
    view.read_with(cx, |v, _| {
        assert!(v.downgrade.is_none());
        assert!(!v.stream_menu);
    });

    // 弱网时：自动降档.
    view.update(cx, |v, _| v.settings.on_weak = OnWeak::Auto);
    stream_says(
        &fake,
        StreamEvent::SuggestDowngrade {
            to: "540p · 60 帧 · 2.5 Mbps · HEVC".into(),
            measured_kbps: 3_100,
        },
    );
    wait(cx, Duration::from_millis(100));
    assert_eq!(calls(&fake), ["step_down", "step_down"]);
    let hud = fake.world().hud.lock().unwrap().clone().unwrap();
    assert!(hud.contains("降到 540p"), "{hud}");
    wait(cx, Duration::from_secs(7));
    let hud = fake.world().hud.lock().unwrap().clone().unwrap_or_default();
    assert!(!hud.contains("540p"), "the note goes: {hud}");
}

#[gpui::test]
fn pairing_through_the_gateway(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    click(cx, "pair-new");
    fill_pairing(&view, cx, "AQIDBAUGBwg=", "12345678");
    click(cx, "pair-start");
    view.read_with(cx, |v, _| {
        assert!(matches!(&v.pair.stage, PairStage::Done(name) if name.as_ref() == "书房 PS5"));
        assert!(v.hosts.iter().all(|h| h.paired));
    });
    assert_eq!(
        gateway_asked(&fake),
        [Request::Register {
            addr: "192.168.1.31".into(),
            account_id: "578437695752307201".into(),
            pin: "12345678".into(),
            name: None,
        }]
    );
    // Not on this computer.
    assert_eq!(fake.world().registered.len(), 1);
}

/// This computer has paired with the study console too, and remembered its
/// login passcode; the gateway hasn't paired with it.
fn paired_here_too() -> World {
    let mut world = home();
    world.registered.push(Registered {
        note: None,
        mac: STUDY.into(),
        name: "书房 PS5".into(),
        addr: Some("192.168.1.31".into()),
        login_pin: Some("0427".into()),
    });
    world
}

fn host_flags(view: &Entity<AppView>, cx: &mut VisualTestContext) -> Vec<(String, bool, bool)> {
    view.read_with(cx, |v, _| {
        v.hosts
            .iter()
            .map(|h| (h.name.clone(), h.paired, h.local_pairing))
            .collect()
    })
}

fn imports(fake: &Fake) -> Vec<String> {
    gateway_asked(fake)
        .into_iter()
        .filter_map(|r| match r {
            Request::Import { pairing, .. } => Some(pairing.mac),
            _ => None,
        })
        .collect()
}

#[gpui::test]
fn this_computer_s_pairing_goes_to_the_gateway_on_its_own(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, paired_here_too(), &[]);
    // At home both are this computer's own: nothing to hand over.
    assert!(!shows(cx, "sync-host-1"));
    // The gateway's list comes without the study console's pairing; this
    // computer's goes over without a click.
    with_gateway(&fake, &view, cx);
    let asked = gateway_asked(&fake);
    let [
        Request::Import {
            pairing,
            replace: false,
        },
    ] = asked.as_slice()
    else {
        panic!("{asked:?}");
    };
    assert_eq!(pairing.mac, STUDY);
    assert_eq!(pairing.rp_key, "22".repeat(16), "the keys go along");
    assert_eq!(pairing.login_pin.as_deref(), Some("0427"));
    assert_eq!(
        host_flags(&view, cx),
        [
            ("客厅 PS5".into(), true, false),
            ("书房 PS5".into(), true, false)
        ]
    );
    assert!(!shows(cx, "sync-host-1"));
    assert_eq!(
        fake.world().registered.len(),
        2,
        "this computer keeps its own"
    );
    // Later lists don't hand it again.
    wait(cx, Duration::from_secs(12));
    assert_eq!(imports(&fake), [STUDY]);
}

#[gpui::test]
fn a_pairing_the_gateway_does_not_see_goes_too(cx: &mut TestAppContext) {
    let mut world = home();
    world.registered.push(Registered {
        note: None,
        mac: "cc0000000003".into(),
        name: "卧室 PS5".into(),
        addr: Some("192.168.1.40".into()),
        login_pin: None,
    });
    let (fake, view, cx) = open(cx, world, &[]);
    with_gateway(&fake, &view, cx);
    assert_eq!(imports(&fake), ["cc0000000003"]);
    view.read_with(cx, |v, _| {
        let h = v.hosts.iter().find(|h| h.name == "卧室 PS5").unwrap();
        assert_eq!(
            (h.addr.as_str(), h.power, h.paired, h.local_pairing),
            ("192.168.1.40", Power::Offline, true, false)
        );
        // Still the one to pair through the gateway: the study console.
        let candidates: Vec<_> = v
            .pair_candidates()
            .into_iter()
            .map(|i| v.hosts[i].name.as_str())
            .collect();
        assert_eq!(candidates, ["书房 PS5"]);
    });
}

#[gpui::test]
fn every_missing_pairing_goes_one_after_another(cx: &mut TestAppContext) {
    let mut world = paired_here_too();
    world.registered.push(Registered {
        note: None,
        mac: "cc0000000003".into(),
        name: "卧室 PS5".into(),
        addr: Some("192.168.1.40".into()),
        login_pin: None,
    });
    let (fake, view, cx) = open(cx, world, &[]);
    with_gateway(&fake, &view, cx);
    assert_eq!(imports(&fake), [STUDY, "cc0000000003"]);
    let flags = host_flags(&view, cx);
    assert!(
        flags.iter().all(|(_, paired, local)| *paired && !local),
        "{flags:?}"
    );
}

#[gpui::test]
fn a_sync_that_failed_is_left_to_the_button(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, paired_here_too(), &[]);
    let mut gw = home_gateway();
    gw.import_fails = true;
    fake.world().gateway = Some(Arc::new(Mutex::new(gw)));
    cx.update(|window, cx| view.update(cx, |v, cx| v.connect_gateway(GW.into(), true, window, cx)));
    draw(cx);
    assert_eq!(imports(&fake), [STUDY]);
    assert_eq!(host_flags(&view, cx)[1], ("书房 PS5".into(), false, true));
    assert!(shows(cx, "sync-host-1"));
    // Not tried again on every refresh.
    wait(cx, Duration::from_secs(12));
    assert_eq!(imports(&fake), [STUDY]);
    // Fixed on the gateway; the button hands it over.
    fake.world()
        .gateway
        .clone()
        .unwrap()
        .lock()
        .unwrap()
        .import_fails = false;
    click(cx, "sync-host-1");
    assert_eq!(imports(&fake), [STUDY, STUDY]);
    assert_eq!(host_flags(&view, cx)[1], ("书房 PS5".into(), true, false));
}

#[gpui::test]
fn the_gateway_s_own_pairing_is_not_overwritten(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, paired_here_too(), &[]);
    let mut gw = home_gateway();
    gw.import_fails = true;
    fake.world().gateway = Some(Arc::new(Mutex::new(gw)));
    cx.update(|window, cx| view.update(cx, |v, cx| v.connect_gateway(GW.into(), true, window, cx)));
    draw(cx);
    // Paired through the gateway from elsewhere since its list came.
    {
        let gw = fake.world().gateway.clone().unwrap();
        let mut gw = gw.lock().unwrap();
        gw.import_fails = false;
        gw.console(STUDY).paired = true;
    }
    click(cx, "sync-host-1");
    // Refused; the list asked again shows the gateway's.
    let asked = gateway_asked(&fake);
    assert!(
        asked
            .iter()
            .all(|r| matches!(r, Request::Import { replace: false, .. })),
        "{asked:?}"
    );
    assert_eq!(
        host_flags(&view, cx),
        [
            ("客厅 PS5".into(), true, false),
            ("书房 PS5".into(), true, false)
        ]
    );
}

#[gpui::test]
fn deleting_the_gateway_s_pairing_offers_this_computer_s(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    click(cx, "forget-0");
    click(cx, "forget-confirm");
    assert!(gateway_asked(&fake).contains(&Request::Forget { mac: LIVING.into() }));
    assert_eq!(fake.world().registered.len(), 1, "not this computer's");
    assert_eq!(
        host_flags(&view, cx),
        [
            ("客厅 PS5".into(), false, true),
            ("书房 PS5".into(), false, false)
        ]
    );
    // Deleted on purpose: this computer's isn't handed back on its own,
    // this run or the next.
    wait(cx, Duration::from_secs(12));
    assert!(imports(&fake).is_empty());
    assert_eq!(
        fake.world().sync_skipped,
        [("gw-1".to_owned(), LIVING.to_owned())]
    );
    assert!(shows(cx, "sync-host-0"));
    click(cx, "sync-host-0");
    assert_eq!(imports(&fake), [LIVING]);
    assert_eq!(host_flags(&view, cx)[0], ("客厅 PS5".into(), true, false));
    assert!(
        fake.world().sync_skipped.is_empty(),
        "handed back by hand: on its own again"
    );
}

#[gpui::test]
fn one_deleted_on_the_gateway_last_time_stays_off_it(cx: &mut TestAppContext) {
    let mut world = paired_here_too();
    world.sync_skipped = vec![("gw-1".into(), STUDY.into())];
    let (fake, view, cx) = open(cx, world, &[]);
    with_gateway(&fake, &view, cx);
    assert!(imports(&fake).is_empty());
    assert_eq!(host_flags(&view, cx)[1], ("书房 PS5".into(), false, true));
    assert!(shows(cx, "sync-host-1"));
}

#[gpui::test]
fn a_passcode_typed_here_is_remembered_on_the_gateway(cx: &mut TestAppContext) {
    let mut world = home();
    world.stream_answers = vec![StreamEvent::PinNeeded { incorrect: false }];
    let (fake, view, cx) = open(cx, world, &[]);
    with_gateway(&fake, &view, cx);
    click(cx, "wake-connect-0");
    wait(cx, Duration::from_millis(100));
    cx.simulate_keystrokes("0 4 2 7");
    draw(cx);
    assert_eq!(pins(&fake), ["0427"]);
    stream_says(&fake, StreamEvent::Connected);
    wait(cx, Duration::from_millis(100));
    assert!(gateway_asked(&fake).contains(&Request::LoginPin {
        mac: LIVING.into(),
        pin: Some("0427".into()),
    }));
    assert_eq!(remembered(&fake), None, "not on this computer");
}

#[gpui::test]
fn wifi_power_saving_is_flagged_with_its_fix(cx: &mut TestAppContext) {
    let mut world = home();
    world.powersave = true;
    let (fake, view, cx) = open(cx, world, &[]);
    click(cx, "wifi-fix");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Diagnostics));
    assert!(shows(cx, "copy-wifi-fix"));

    fake.world().powersave = false;
    click(cx, "recheck");
    assert!(!shows(cx, "copy-wifi-fix"));
    click(cx, "nav-hosts");
    assert!(!shows(cx, "wifi-fix"));
}

fn psn_stage(view: &Entity<AppView>, cx: &mut VisualTestContext) -> String {
    view.read_with(cx, |v, _| match &v.pair.psn.stage {
        PsnStage::Closed => "closed".into(),
        PsnStage::Waiting => "waiting".into(),
        PsnStage::Busy => "busy".into(),
        PsnStage::Failed(e) => format!("failed: {e:?}"),
    })
}

fn input_value(
    view: &Entity<AppView>,
    cx: &mut VisualTestContext,
    pick: fn(&crate::app::Inputs) -> &Entity<gpui_component::input::InputState>,
) -> String {
    view.read_with(cx, |v, cx| pick(&v.inputs).read(cx).value().to_string())
}

fn redirect(code: &str) -> String {
    format!("{}?code={code}&cid=1", psn::REDIRECT)
}

#[gpui::test]
fn psn_sign_in_fills_the_account_id(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &["--page", "pair"]);
    assert_eq!(psn_stage(&view, cx), "closed");
    click(cx, "psn-login");
    assert_eq!(
        cx.opened_url(),
        Some(psn::login_url()),
        "the browser got Sony's page"
    );
    assert_eq!(psn_stage(&view, cx), "waiting");

    // The address box has focus; a paste into it is taken straight away.
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(redirect("v3.abc")));
    cx.simulate_keystrokes("ctrl-v");
    draw(cx);
    assert_eq!(fake.world().psn_codes, ["v3.abc"]);
    assert_eq!(psn_stage(&view, cx), "closed");
    assert_eq!(input_value(&view, cx, |i| &i.account), "AQIDBAUGBwg=");
    view.read_with(cx, |v, _| {
        let note = v.pair.psn.filled.as_ref().map(|(note, _)| note.as_ref());
        assert_eq!(note, Some("已填入 PSN 账号 ID"));
    });

    // Editing the ID by hand drops the "filled from PSN" note.
    view.update_in(cx, |v, window, cx| {
        v.inputs.account.update(cx, |s, cx| s.focus(window, cx))
    });
    cx.simulate_input("x");
    draw(cx);
    view.read_with(cx, |v, _| assert_eq!(v.pair.psn.filled, None));

    // The ID it filled in pairs.
    fill_pairing(&view, cx, "AQIDBAUGBwg=", "12345678");
    click(cx, "pair-start");
    view.read_with(cx, |v, _| {
        assert!(matches!(v.pair.stage, PairStage::Done(_)))
    });
}

#[gpui::test]
fn psn_sign_in_says_what_went_wrong(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &["--page", "pair"]);
    click(cx, "psn-login");

    // Typed, not pasted: nothing happens until Enter or the button.
    cx.simulate_input("https://example.com/?code=x");
    draw(cx);
    assert_eq!(psn_stage(&view, cx), "waiting");
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert_eq!(psn_stage(&view, cx), "failed: NotRedirect");
    assert!(fake.world().psn_codes.is_empty(), "never asked Sony");

    // Editing clears the error.
    cx.simulate_input("/");
    draw(cx);
    assert_eq!(psn_stage(&view, cx), "waiting");

    // Sony refuses a used code.
    fake.world().psn = Some(psn::Error::CodeRejected);
    let used = redirect("used");
    view.update_in(cx, |v, window, cx| {
        v.inputs
            .psn_redirect
            .update(cx, |s, cx| s.set_value(used.as_str(), window, cx))
    });
    click(cx, "psn-fetch");
    assert_eq!(psn_stage(&view, cx), "failed: CodeRejected");
    assert_eq!(
        input_value(&view, cx, |i| &i.account),
        "",
        "nothing filled in"
    );

    // Again from the start: an empty box, then the next code works.
    click(cx, "psn-reopen");
    assert_eq!(psn_stage(&view, cx), "waiting");
    assert_eq!(input_value(&view, cx, |i| &i.psn_redirect), "");
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(redirect("fresh")));
    cx.simulate_keystrokes("ctrl-v");
    draw(cx);
    assert_eq!(fake.world().psn_codes, ["used", "fresh"]);
    assert_eq!(input_value(&view, cx, |i| &i.account), "AQIDBAUGBwg=");

    click(cx, "psn-login");
    click(cx, "psn-cancel");
    assert_eq!(psn_stage(&view, cx), "closed");
}

// --- The stream -------------------------------------------------------------

/// The paired console is on, so 连接 goes straight to the stream.
fn on() -> World {
    let mut w = home();
    w.found[0].ready = true;
    w
}

fn stream_says(fake: &Fake, event: StreamEvent) {
    let events = fake.world().stream_events.clone();
    events.lock().unwrap().push(event);
}

#[gpui::test]
fn connecting_logs_in_then_waits_for_the_picture(cx: &mut TestAppContext) {
    let mut world = on();
    world.stream_answers = vec![];
    let (fake, view, cx) = open(cx, world, &[]);
    click(cx, "connect-0");
    assert_eq!(screen(&view, cx), Screen::Connecting);
    assert_eq!(fake.world().streams, 1);
    let current = |view: &Entity<AppView>, cx: &mut VisualTestContext| {
        view.read_with(cx, |v, _| {
            let c = v.connect.as_ref().unwrap();
            c.steps[c.current].title
        })
    };
    assert_eq!(current(&view, cx), "登录 PS5");
    stream_says(&fake, StreamEvent::Connected);
    wait(cx, Duration::from_millis(100));
    assert_eq!(current(&view, cx), "接收画面");
    stream_says(&fake, StreamEvent::FirstFrame);
    wait(cx, Duration::from_millis(100));
    assert_eq!(screen(&view, cx), Screen::Streaming);
    view.read_with(cx, |v, _| assert!(v.connect.is_none() && v.live.is_some()));
}

#[gpui::test]
fn a_stream_that_never_shows_a_picture_gives_up(cx: &mut TestAppContext) {
    let mut world = on();
    world.stream_answers = vec![StreamEvent::Connected];
    let (_, view, cx) = open(cx, world, &[]);
    click(cx, "connect-0");
    wait(cx, Duration::from_secs(31));
    view.read_with(cx, |v, _| {
        let c = v.connect.as_ref().unwrap();
        assert!(matches!(&c.failed, Some(ConnectFailure::Stream(e)) if e.contains("画面")));
        assert!(v.live.is_none(), "the stream is ended");
    });
    assert!(shows(cx, "retry"));
}

#[gpui::test]
fn a_stream_that_cannot_start_says_why(cx: &mut TestAppContext) {
    let mut world = home();
    world.stream_fails = Some("no route to host".into());
    let (fake, view, cx) = open(cx, world, &[]);
    click(cx, "wake-connect-0");
    view.read_with(cx, |v, _| {
        let c = v.connect.as_ref().unwrap();
        assert!(matches!(&c.failed, Some(ConnectFailure::Stream(e)) if e.contains("no route")));
        assert!(c.steps[0].took.is_some(), "the wake step finished");
    });
    click(cx, "retry");
    assert_eq!(screen(&view, cx), Screen::Streaming);
    assert_eq!(fake.world().streams, 2);
}

fn pins(fake: &Fake) -> Vec<String> {
    fake.world().pins.lock().unwrap().clone()
}

fn remembered(fake: &Fake) -> Option<String> {
    fake.world().registered[0].login_pin.clone()
}

fn passcode(view: &Entity<AppView>, cx: &mut VisualTestContext) -> Option<&'static str> {
    view.read_with(cx, |v, _| {
        v.connect
            .as_ref()
            .and_then(|c| c.passcode.as_ref())
            .map(|p| match p {
                Passcode::Remembered => "remembered",
                Passcode::Asking { wrong: None } => "asking",
                Passcode::Asking { wrong: Some(_) } => "asking again",
                Passcode::Sent { .. } => "sent",
            })
    })
}

#[gpui::test]
fn a_locked_console_unlocks_with_the_passcode_typed_here(cx: &mut TestAppContext) {
    let mut world = on();
    world.stream_answers = vec![StreamEvent::PinNeeded { incorrect: false }];
    let (fake, view, cx) = open(cx, world, &[]);
    click(cx, "connect-0");
    wait(cx, Duration::from_millis(100));
    assert_eq!(passcode(&view, cx), Some("asking"));
    assert!(shows(cx, "unlock"));
    assert!(!shows(cx, "passcode-wrong"));
    // The console waits as long as it takes to type.
    wait(cx, Duration::from_secs(40));
    view.read_with(cx, |v, _| {
        assert!(v.connect.as_ref().unwrap().failed.is_none())
    });

    // The digit boxes have the focus; the fourth digit sends.
    cx.simulate_keystrokes("0 4 2");
    assert!(pins(&fake).is_empty());
    cx.simulate_keystrokes("7");
    draw(cx);
    assert_eq!(pins(&fake), ["0427"]);
    assert_eq!(passcode(&view, cx), Some("sent"));
    assert_eq!(remembered(&fake), None, "not before the console takes it");

    stream_says(&fake, StreamEvent::Connected);
    wait(cx, Duration::from_millis(100));
    assert_eq!(remembered(&fake).as_deref(), Some("0427"));
    view.read_with(cx, |v, _| {
        let c = v.connect.as_ref().unwrap();
        assert_eq!(c.steps[c.current].title, "接收画面");
        assert!(c.passcode.is_none());
        assert_eq!(c.steps[c.current - 1].detail.as_ref(), "已用登录密码解锁");
    });
    stream_says(&fake, StreamEvent::FirstFrame);
    wait(cx, Duration::from_millis(100));
    assert_eq!(screen(&view, cx), Screen::Streaming);
}

#[gpui::test]
fn a_wrong_passcode_is_asked_for_again(cx: &mut TestAppContext) {
    let mut world = on();
    world.stream_answers = vec![StreamEvent::PinNeeded { incorrect: false }];
    let (fake, view, cx) = open(cx, world, &[]);
    click(cx, "connect-0");
    wait(cx, Duration::from_millis(100));
    cx.simulate_keystrokes("1 1 1 1");
    stream_says(&fake, StreamEvent::PinNeeded { incorrect: true });
    wait(cx, Duration::from_millis(100));
    assert_eq!(passcode(&view, cx), Some("asking again"));
    assert!(shows(cx, "passcode-wrong"));
    view.read_with(cx, |v, cx| {
        assert!(v.inputs.login_pin.read(cx).value().is_empty())
    });

    // Not remembered this time.
    click(cx, "remember-passcode");
    view.read_with(cx, |v, _| assert!(!v.remember_passcode));
    view.update_in(cx, |v, window, cx| {
        v.inputs
            .login_pin
            .update(cx, |pin, cx| pin.focus(window, cx))
    });
    cx.simulate_keystrokes("2 2 2 2");
    assert_eq!(pins(&fake), ["1111", "2222"]);
    stream_says(&fake, StreamEvent::Connected);
    wait(cx, Duration::from_millis(100));
    assert_eq!(remembered(&fake), None);
}

#[gpui::test]
fn a_remembered_passcode_unlocks_by_itself_until_it_is_wrong(cx: &mut TestAppContext) {
    let mut world = on();
    world.registered[0].login_pin = Some("0427".into());
    world.stream_answers = vec![StreamEvent::PinNeeded { incorrect: false }];
    let (fake, view, cx) = open(cx, world, &[]);
    click(cx, "connect-0");
    wait(cx, Duration::from_millis(100));
    assert_eq!(pins(&fake), ["0427"]);
    assert_eq!(passcode(&view, cx), Some("remembered"));
    assert!(!shows(cx, "unlock"), "nothing to type");

    // Changed on the console since: forgotten, and asked for.
    stream_says(&fake, StreamEvent::PinNeeded { incorrect: true });
    wait(cx, Duration::from_millis(100));
    assert_eq!(passcode(&view, cx), Some("asking again"));
    assert!(shows(cx, "passcode-wrong"));
    assert_eq!(remembered(&fake), None);
    assert_eq!(pins(&fake), ["0427"], "not sent again");
}

#[gpui::test]
fn the_console_ending_the_stream_goes_back_and_says_why(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    stream(&view, cx);
    stream_says(
        &fake,
        StreamEvent::Ended(Some("远程游玩被另一台设备占用".into())),
    );
    wait(cx, Duration::from_millis(100));
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    view.read_with(cx, |v, _| assert!(v.session.is_none() && v.live.is_none()));
}

#[gpui::test]
fn keys_stand_in_for_a_gamepad_and_the_menu_takes_them_back(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    stream(&view, cx);
    let cross = chiaki::controller::Button::ALL
        .iter()
        .position(|&b| b == chiaki::controller::Button::Cross)
        .unwrap();
    let on_top = || *fake.world().on_top.lock().unwrap();
    // The picture covers the window while playing.
    assert!(on_top());
    cx.simulate_keystrokes("enter");
    assert_eq!(
        fake.world().keys.lock().unwrap().last().unwrap().buttons,
        1 << cross
    );
    cx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("enter").unwrap(),
    });
    assert_eq!(
        *fake.world().keys.lock().unwrap().last().unwrap(),
        Pad::default()
    );

    // Held keys are let go when the menu opens.
    cx.simulate_keystrokes("w");
    cx.simulate_keystrokes("ctrl-alt-m");
    view.read_with(cx, |v, _| assert!(v.stream_menu));
    assert_eq!(
        *fake.world().keys.lock().unwrap().last().unwrap(),
        Pad::default()
    );
    // And goes under the menu, which GPUI draws.
    assert!(!on_top());
    cx.simulate_keystrokes("escape");
    assert!(on_top());
    cx.simulate_keystrokes("ctrl-alt-m");
    click(cx, "menu-disconnect");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
}

#[gpui::test]
fn the_picture_shows_frame_rate_and_latency(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    let hud = || fake.world().hud.lock().unwrap().clone();
    stream(&view, cx);
    // Nothing measured yet; how to get out says so for a while.
    assert_eq!(
        hud().as_deref(),
        Some(
            "帧率 -- FPS\n延迟 -- ms\nCPU -- % · 本应用 -- %\n内存 -- GB · 本应用 -- MB\n按 Esc 打开菜单"
        )
    );
    *fake.world().stats.lock().unwrap() = StreamStats {
        width: 1920,
        height: 1080,
        fps: 59.6,
        rtt_ms: Some(11.6),
        cpu: Some(23.4),
        app_cpu: Some(4.2),
        mem_used_mb: Some(6348.8),
        mem_total_mb: Some(15974.4),
        app_mem_mb: Some(412.3),
        ..StreamStats::default()
    };
    wait(cx, Duration::from_millis(600));
    assert_eq!(
        hud().as_deref(),
        Some(
            "帧率 60 FPS\n延迟 12 ms\nCPU 23 % · 本应用 4 %\n内存 6.2/16 GB · 本应用 412 MB\n按 Esc 打开菜单"
        )
    );
    wait(cx, Duration::from_secs(10));
    assert_eq!(
        hud().as_deref(),
        Some("帧率 60 FPS\n延迟 12 ms\nCPU 23 % · 本应用 4 %\n内存 6.2/16 GB · 本应用 412 MB")
    );
    // The console stopped answering pings.
    fake.world().stats.lock().unwrap().rtt_ms = None;
    wait(cx, Duration::from_millis(600));
    assert_eq!(
        hud().as_deref(),
        Some("帧率 60 FPS\n延迟 -- ms\nCPU 23 % · 本应用 4 %\n内存 6.2/16 GB · 本应用 412 MB")
    );
    // Settings: 统计浮层 off.
    view.update(cx, |v, _| v.settings.overlay = Overlay::Off);
    wait(cx, Duration::from_millis(600));
    assert_eq!(hud(), None);
}

#[gpui::test]
fn the_detailed_hud_tells_network_loss_from_skipped_pictures(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    view.update(cx, |v, _| v.settings.overlay = Overlay::Detail);
    stream(&view, cx);
    wait(cx, Duration::from_secs(11));
    *fake.world().stats.lock().unwrap() = StreamStats {
        width: 1280,
        height: 720,
        fps: 60.0,
        mbps: 5.8,
        decode_ms: 3.24,
        lost: 2,
        skipped: 7,
        buffer_ms: 23.4,
        rtt_ms: Some(68.0),
        made_share: Some(0.034),
        synth_delay_ms: Some(0.0),
        synth_make_ms: Some(3.96),
        cpu: Some(91.0),
        app_cpu: Some(12.0),
        mem_used_mb: Some(6348.8),
        mem_total_mb: Some(15974.4),
        app_mem_mb: Some(412.3),
    };
    wait(cx, Duration::from_millis(600));
    assert_eq!(
        fake.world().hud.lock().unwrap().as_deref(),
        Some(
            "帧率 60 FPS\n延迟 68 ms\n码率 5.8 Mbps\n解码 3.2 ms · 缓冲 23 ms\n丢帧 2 · 跳帧 7\n\
             补帧 +0.0 ms · 占比 3.4 % · 生成 4.0 ms\nCPU 91 % · 本应用 12 %\n内存 6.2/16 GB · 本应用 412 MB"
        )
    );
    // Doubling: half the pictures are made, each held back half a period
    // and the making.
    {
        let world = fake.world();
        let mut st = world.stats.lock().unwrap();
        st.made_share = Some(0.5);
        st.synth_delay_ms = Some(12.3);
    }
    wait(cx, Duration::from_millis(600));
    let hud = fake.world().hud.lock().unwrap().clone().unwrap();
    assert!(
        hud.contains("\n补帧 +12.3 ms · 占比 50 % · 生成 4.0 ms\n"),
        "{hud}"
    );
}

#[gpui::test]
fn unified_interpolation_mode_goes_into_the_stream_request(cx: &mut TestAppContext) {
    use stream::{SynthMode, Synthesis};
    let mut world = home();
    world.stream_answers = vec![StreamEvent::Connected];
    let (fake, view, cx) = open(cx, world, &[]);
    // 自动 on 60 Hz with 60 fps stream: asks Auto, screen falls back to Conceal.
    click(cx, "wake-connect-0");
    assert_eq!(fake.world().asked_synthesis, Some(SynthMode::Auto));
    let got = view.read_with(cx, |v, _| {
        v.live.as_ref().map(|l| l.stream.info().synthesis)
    });
    assert_eq!(got, Some(Synthesis::Conceal));
    click(cx, "cancel");

    // 30 fps with 自动 on 60 Hz screen: starts in Double when network is good.
    view.update(cx, |v, _| v.settings.fps = 30);
    click(cx, "connect-0");
    let got = view.read_with(cx, |v, _| {
        v.live.as_ref().map(|l| l.stream.info().synthesis)
    });
    assert_eq!(got, Some(Synthesis::Double));
    click(cx, "cancel");

    // Unified Settings set to 关闭.
    view.update(cx, |v, _| v.settings.interp = Interp::Off);
    click(cx, "connect-0");
    assert_eq!(fake.world().asked_synthesis, Some(SynthMode::Off));
}

#[gpui::test]
fn quality_settings_go_into_the_stream_request(cx: &mut TestAppContext) {
    let mut world = home();
    // Stay on the connecting page, to read what it says it receives.
    world.stream_answers = vec![StreamEvent::Connected];
    let (fake, view, cx) = open(cx, world, &[]);
    // Defaults: auto everything, the balanced preset's 50 ms cap.
    click(cx, "wake-connect-0");
    assert_eq!(
        fake.world().asked,
        Some((Quality::default(), Duration::from_millis(50)))
    );
    view.read_with(cx, |v, _| {
        let c = v.connect.as_ref().unwrap();
        assert_eq!(
            c.steps.last().unwrap().detail.as_ref(),
            "局域网直连 · 1080p · 60 帧 · 15 Mbps · HEVC"
        );
    });
    click(cx, "cancel");

    let pick =
        |cx: &mut VisualTestContext, which: fn(&AppView) -> crate::app::Choice, label: &str| {
            let choice = view.read_with(cx, |v, _| which(v));
            let label = gpui::SharedString::from(label.to_owned());
            choice.update(cx, |_, cx| {
                cx.emit(gpui_component::select::SelectEvent::Confirm(Some(label)))
            });
            draw(cx);
        };
    pick(cx, |v| v.inputs.resolution.clone(), "720p");
    pick(cx, |v| v.inputs.bitrate.clone(), "6 Mbps");
    pick(cx, |v| v.inputs.codec.clone(), "H.264");
    pick(cx, |v| v.inputs.jitter.clone(), "100 ms");
    view.update(cx, |v, _| v.settings.fps = 30);
    // Woken the first time.
    click(cx, "connect-0");
    let asked = Quality {
        lines: Some(720),
        kbps: Some(6_000),
        fps: 30,
        codec: Some(chiaki::session::Codec::H264),
    };
    assert_eq!(
        fake.world().asked,
        Some((asked, Duration::from_millis(100)))
    );
    view.read_with(cx, |v, _| {
        let c = v.connect.as_ref().unwrap();
        assert_eq!(
            c.steps.last().unwrap().detail.as_ref(),
            "局域网直连 · 720p · 30 帧 · 6 Mbps · H.264"
        );
    });
}

#[gpui::test]
fn esc_opens_the_menu_and_q_in_it_leaves_the_stream(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    stream(&view, cx);
    cx.simulate_keystrokes("escape");
    view.read_with(cx, |v, _| assert!(v.stream_menu));
    // The hint has done its job.
    wait(cx, Duration::from_millis(200));
    assert_eq!(
        fake.world().hud.lock().unwrap().as_deref(),
        Some("帧率 -- FPS\n延迟 -- ms\nCPU -- % · 本应用 -- %\n内存 -- GB · 本应用 -- MB")
    );
    // Esc again goes back to the game.
    cx.simulate_keystrokes("escape");
    view.read_with(cx, |v, _| assert!(!v.stream_menu));
    assert_eq!(screen(&view, cx), Screen::Streaming);
    // Q is the gamepad's □ while playing...
    cx.simulate_keystrokes("q");
    assert_eq!(screen(&view, cx), Screen::Streaming);
    cx.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("q").unwrap(),
    });
    // ...and in the menu, the way out.
    cx.simulate_keystrokes("escape q");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
    assert!(view.read_with(cx, |v, _| v.live.is_none()));
}

#[gpui::test]
fn connect_on_start_wakes_the_console_and_streams(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &["--connect"]);
    assert_eq!(screen(&view, cx), Screen::Streaming);
    let w = fake.world();
    assert_eq!((w.wakes, w.streams), (1, 1));
}

#[gpui::test]
fn the_relay_guide_opens_from_derp_and_goes_back(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    assert!(!shows(cx, "derp-guide"));
    view.update(cx, |v, cx| {
        v.gateway.as_mut().unwrap().path = PathKind::Derp;
        cx.notify()
    });
    click(cx, "derp-guide");
    assert_eq!(screen(&view, cx), Screen::RelayGuide);
    assert!(shows(cx, "copy-relay-grant"));
    // The ping is for the gateway in use.
    click(cx, "copy-relay-tags");
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert!(copied.contains("tag:ps-gateway"));
    // The grant and the check are below the fold.
    scroll_to(cx, "copy-relay-grant");
    click(cx, "copy-relay-grant");
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    assert!(copied.contains("tailscale.com/cap/relay"));
    scroll_to(cx, "copy-relay-ping");
    click(cx, "copy-relay-ping");
    let copied = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(
        copied.as_deref(),
        Some(format!("tailscale ping {GW}").as_str())
    );
    scroll_to(cx, "relay-back");
    click(cx, "relay-back");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Hosts));
}

#[gpui::test]
fn a_session_leaves_its_report_behind(cx: &mut TestAppContext) {
    use stream::stalls::{Gap, Why};
    let (fake, view, cx) = open(cx, home(), &[]);
    with_gateway(&fake, &view, cx);
    view.read_with(cx, |v, _| assert!(v.reports.is_empty()));
    click(cx, "nav-diagnostics");
    assert!(shows(cx, "last-session-empty"));
    click(cx, "nav-hosts");
    stream(&view, cx);
    *fake.world().stats.lock().unwrap() = StreamStats {
        fps: 60.0,
        rtt_ms: Some(30.0),
        buffer_ms: 4.0,
        decode_ms: 6.0,
        ..StreamStats::default()
    };
    wait(cx, Duration::from_secs(70));
    // A stutter from lost frames 10 s ago.
    let at = view.read_with(cx, |_, app| crate::app::now(app)) - Duration::from_secs(10);
    fake.world().stalls.lock().unwrap().push(Gap {
        at,
        len: Duration::from_millis(300),
        why: Why::Loss { frames: 2 },
    });
    wait(cx, Duration::from_secs(1));
    // A 2 s break; a stall inside it is the break's, not counted again.
    lose_link(&view, cx, Some(Duration::from_secs(1)));
    wait(cx, Duration::from_secs(2));
    let at = view.read_with(cx, |_, app| crate::app::now(app)) - Duration::from_millis(2500);
    fake.world().stalls.lock().unwrap().push(Gap {
        at,
        len: Duration::from_millis(1800),
        why: Why::Late,
    });
    wait(cx, Duration::from_secs(20));
    click(cx, "disconnect");
    assert_eq!(fake.world().reports.len(), 1, "kept on disk");
    let report = view.read_with(cx, |v, _| {
        let r = v.shown_report().expect("a report");
        assert_eq!(Some(r), fake.world().reports.last());
        assert_eq!(r.host, "客厅 PS5");
        assert_eq!(r.minutes, 2);
        assert_eq!(r.latency[0], 40);
        assert_eq!(r.stutters().count(), 1);
        assert_eq!(r.cuts().count(), 1);
        assert_eq!(r.stalls[0].cause, Cause::Loss);
        assert_eq!(r.stalls[0].note, "路上丢了 2 帧，等能用的参考帧");
        assert_eq!(r.stalls[1].kind, StallKind::Cut);
        assert!(
            (1900..=2200).contains(&r.stalls[1].ms),
            "{}",
            r.stalls[1].ms
        );
        assert!(r.route.starts_with("经网关 home-gw"), "{}", r.route);
        r.headline()
    });
    assert_eq!(report, "这局卡了 1 次，大多来自丢包");
    click(cx, "nav-diagnostics");
    click(cx, "open-report");
    assert_eq!(screen(&view, cx), Screen::Report);
}

#[gpui::test]
fn a_stream_of_a_few_seconds_leaves_no_report(cx: &mut TestAppContext) {
    let (fake, view, cx) = open(cx, home(), &[]);
    stream(&view, cx);
    wait(cx, Duration::from_secs(2));
    click(cx, "disconnect");
    view.read_with(cx, |v, _| assert!(v.reports.is_empty()));
    assert!(fake.world().reports.is_empty());
}

#[gpui::test]
fn settings_are_saved_when_changed(cx: &mut TestAppContext) {
    let (fake, _view, cx) = open(cx, home(), &[]);
    wait(cx, Duration::from_millis(200));
    assert_eq!(
        fake.world().settings,
        None,
        "nothing changed, nothing written"
    );
    click(cx, "nav-settings");
    click(cx, "preset-2");
    wait(cx, Duration::from_millis(200));
    let saved = fake.world().settings.clone().expect("saved");
    assert_eq!(saved.preset, Preset::Smooth);
    assert_eq!(saved.resolution, Some(1080));
}

#[gpui::test]
fn saved_settings_and_the_last_report_come_back(cx: &mut TestAppContext) {
    let mut world = home();
    let mut s = Settings::default();
    s.apply_preset(Preset::Latency);
    s.overlay = Overlay::Detail;
    s.keep_minutes = 30;
    world.settings = Some(s.clone());
    let mut r = SessionReport::demo("经 home-gw 直连".into());
    r.date = "2026-11-30".into();
    world.reports = vec![SessionReport::demo(String::new()), r.clone()];
    let (_, view, cx) = open(cx, world, &[]);
    view.read_with(cx, |v, cx| {
        assert_eq!(v.settings, s);
        assert_eq!(v.shown_report(), Some(&r));
        assert_eq!(v.reports.len(), 2);
        let picked = |c: &crate::app::Choice| c.read(cx).selected_index(cx).map(|i| i.row);
        assert_eq!(picked(&v.inputs.resolution), Some(2), "720p");
        assert_eq!(picked(&v.inputs.bitrate), Some(4), "10 Mbps");
        assert_eq!(picked(&v.inputs.keep), Some(2), "30 分钟");
    });
    click(cx, "nav-diagnostics");
    click(cx, "open-report");
    assert_eq!(screen(&view, cx), Screen::Report);
}

#[gpui::test]
fn the_history_lists_every_kept_session_and_opens_each(cx: &mut TestAppContext) {
    let mut world = home();
    let mut old = SessionReport::demo(String::new());
    old.date = "2026-11-30".into();
    old.host = "卧室 PS5".into();
    old.stalls.clear();
    let mut new = SessionReport::demo("经 home-gw 直连".into());
    new.date = "2026-12-01".into();
    world.reports = vec![old.clone(), new.clone()];
    let (_, view, cx) = open(cx, world, &[]);
    click(cx, "nav-diagnostics");
    click(cx, "open-reports");
    assert_eq!(screen(&view, cx), Screen::Reports);
    assert!(shows(cx, "report-row-0") && shows(cx, "report-row-1"));
    assert!(!shows(cx, "report-row-2"));
    // The older one: its report, and back to the list.
    click(cx, "report-row-1");
    assert_eq!(screen(&view, cx), Screen::Report);
    view.read_with(cx, |v, _| {
        let r = v.shown_report().unwrap();
        assert_eq!(r.host, "卧室 PS5");
        assert_eq!(r.headline(), "这局没有卡顿");
    });
    click(cx, "report-back");
    assert_eq!(screen(&view, cx), Screen::Reports);
    click(cx, "reports-back");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Diagnostics));
    // 查看报告 is the newest again, and goes back to 诊断.
    click(cx, "open-report");
    view.read_with(cx, |v, _| assert_eq!(v.shown_report(), Some(&new)));
    click(cx, "report-back");
    assert_eq!(screen(&view, cx), Screen::Main(Page::Diagnostics));
}

#[gpui::test]
fn one_session_needs_no_history_button(cx: &mut TestAppContext) {
    let (_, view, cx) = open(cx, home(), &[]);
    with_report(&view, cx);
    click(cx, "nav-diagnostics");
    assert!(shows(cx, "open-report"));
    assert!(!shows(cx, "open-reports"));
}
