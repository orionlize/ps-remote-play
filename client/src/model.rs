// SPDX-License-Identifier: AGPL-3.0-only
//! What the pages show. Consoles come from this computer's pairings and the
//! home network (`backend`), or from the home gateway once one is
//! connected; each session is written down (`SessionLog`) for its report.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// How we reach the gateway, by the route to it and `tailscale status`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PathKind {
    Direct,
    PeerRelay,
    Derp,
    /// At home, straight to the gateway's LAN address; Tailscale not involved.
    Lan,
    /// Tailscale, but `tailscale status` doesn't say which way.
    Tailscale,
    /// Some other VPN.
    Tunnel,
}

impl PathKind {
    pub fn label(self) -> &'static str {
        match self {
            PathKind::Direct => "直连",
            PathKind::PeerRelay => "Peer Relay",
            PathKind::Derp => "DERP",
            PathKind::Lan => "局域网",
            PathKind::Tailscale => "Tailscale",
            PathKind::Tunnel => "VPN",
        }
    }
}

impl From<crate::stream::Path> for PathKind {
    fn from(p: crate::stream::Path) -> PathKind {
        use crate::stream::Path;
        match p {
            Path::Lan => PathKind::Lan,
            Path::TsDirect => PathKind::Direct,
            Path::TsPeerRelay => PathKind::PeerRelay,
            Path::TsDerp => PathKind::Derp,
            Path::Tailscale => PathKind::Tailscale,
            Path::Tunnel => PathKind::Tunnel,
        }
    }
}

/// The home gateway, as it answered.
#[derive(Clone, Debug, PartialEq)]
pub struct Gateway {
    pub name: String,
    /// How we reach it, as typed: its MagicDNS name or Tailscale IP, or its
    /// LAN IP at home.
    pub address: String,
    pub version: String,
    /// Stable per gateway.
    pub id: String,
    pub path: PathKind,
    /// How long its answer took, a round trip and a bit.
    pub rtt_ms: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Power {
    /// Paired, and the first discovery hasn't finished yet.
    Unknown,
    Standby,
    Ready,
    Offline,
}

impl Power {
    pub fn label(self) -> &'static str {
        match self {
            Power::Unknown => "查找中",
            Power::Standby => "待机",
            Power::Ready => "运行中",
            Power::Offline => "离线",
        }
    }
}

pub struct Host {
    /// Lowercase hex without separators, as the pairing files are named.
    /// `None` for a console whose discovery reply had no host ID.
    pub mac: Option<String>,
    pub name: String,
    pub addr: String,
    pub power: Power,
    pub paired: bool,
    /// Through a gateway that isn't paired with it: this computer is, and
    /// can hand its pairing over (同步到网关, FR-CON-09).
    pub local_pairing: bool,
    pub last_stream: Option<String>,
    /// The gateway still holds this console's session until then (FR-INT-05).
    pub kept_until: Option<Instant>,
    /// Another device is streaming it (FR-GW-05).
    pub in_use_by: Option<Controller>,
}

/// The device holding a console's controls; one at a time (FR-GW-05).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Controller {
    pub device: String,
    /// How long it has been streaming.
    pub minutes: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    Latency,
    Balanced,
    Smooth,
}

impl Preset {
    pub const ALL: [Preset; 3] = [Preset::Latency, Preset::Balanced, Preset::Smooth];

    pub fn label(self) -> &'static str {
        match self {
            Preset::Latency => "延迟优先",
            Preset::Balanced => "均衡",
            Preset::Smooth => "流畅优先",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Preset::Latency => {
                "竞技、格斗、动作游戏。720p 60 fps · 10 Mbps，补帧关闭，优先压低延迟。"
            }
            Preset::Balanced => {
                "大多数游戏。分辨率与码率按网络自动选，60 fps，补帧按网络和耗时自动切换。"
            }
            Preset::Smooth => "剧情、开放世界。1080p 30 fps 省一半带宽，本机倍帧补回 60 fps。",
        }
    }

    /// The jitter buffer's cap when 抖动缓冲上限 follows the preset.
    pub fn jitter_cap_ms(self) -> u32 {
        match self {
            Preset::Latency => 20,
            Preset::Balanced => 50,
            Preset::Smooth => 100,
        }
    }

    /// FEC parity policy on the gateway link for this preset.
    pub fn protection(self) -> gwproto::api::Protection {
        use gwproto::api::Protection;
        match self {
            Preset::Latency => Protection::Low,
            Preset::Balanced => Protection::Adaptive,
            Preset::Smooth => Protection::High,
        }
    }

    /// Default `(interp, resolution, fps, bitrate_kbps, codec)` for this preset.
    pub fn defaults(self) -> (Interp, Option<u32>, u32, Option<u32>, CodecPref) {
        match self {
            Preset::Latency => (Interp::Off, Some(720), 60, Some(10_000), CodecPref::Auto),
            Preset::Balanced => (Interp::Auto, None, 60, None, CodecPref::Auto),
            Preset::Smooth => (Interp::Double, Some(1080), 30, None, CodecPref::Auto),
        }
    }

    pub fn facts(self) -> &'static str {
        match self {
            Preset::Latency => "720p 60 fps · 10 Mbps · 补帧关闭 · 缓冲 20 ms · FEC 低",
            Preset::Balanced => "画质自动 · 60 fps · 补帧自动 · 缓冲 50 ms · FEC 自适应",
            Preset::Smooth => "1080p 30 fps · 码率自动 · 倍帧 · 缓冲 100 ms · FEC 高",
        }
    }
}

/// The screen's refresh rate. Taken as 60 Hz until the video plane reads it
/// off its output.
pub const DISPLAY_HZ: u32 = 60;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Interp {
    Auto,
    Double,
    /// Doubling by prediction: no delay, worse pictures.
    Lowlat,
    Off,
}

impl Interp {
    pub const ALL: [Interp; 4] = [Interp::Auto, Interp::Double, Interp::Lowlat, Interp::Off];

    pub fn label(self) -> &'static str {
        match self {
            Interp::Auto => "自动",
            Interp::Double => "倍帧",
            Interp::Lowlat => "低延迟倍帧",
            Interp::Off => "关闭",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Interp::Auto => {
                "网络好且补帧额外耗时 ≤ 5 ms 时倍帧；网络状态不好（延迟高或码率低）时自动切换为低延迟倍帧；屏幕刷新率不够倍帧时只在缺帧时补偿。"
            }
            Interp::Double => "每两帧之间插 1 帧。下一帧迟到时退回补帧，不会为了补帧多等。",
            Interp::Lowlat => {
                "真帧到了就上屏，不加延迟。下一帧已在缓冲里时照常在两帧之间插帧，否则用前两帧预测半帧；预测的画面比倍帧差，快速转镜头时可能错位。"
            }
            Interp::Off => "缺帧时重复上一帧。",
        }
    }

    pub fn cost(self) -> &'static str {
        match self {
            Interp::Auto => "+0 ms 或倍帧延迟",
            Interp::Double => "约 +8 ms 起（60→120）",
            Interp::Lowlat | Interp::Off => "+0 ms",
        }
    }

    /// What the stream is asked for.
    pub fn mode(self) -> crate::stream::SynthMode {
        use crate::stream::SynthMode;
        match self {
            Interp::Auto => SynthMode::Auto,
            Interp::Double => SynthMode::Double,
            Interp::Lowlat => SynthMode::Lowlat,
            Interp::Off => SynthMode::Off,
        }
    }

    /// What the mode does on this screen, for the host card.
    pub fn effect(self, display_hz: u32, fps: u32) -> String {
        let doubles = display_hz >= fps * 2;
        match self {
            Interp::Auto if doubles => {
                format!("屏幕 {display_hz} Hz：网络好且耗时 ≤ 5 ms 时倍帧，弱网切低延迟倍帧")
            }
            Interp::Auto => format!("屏幕 {display_hz} Hz：只在缺帧时补偿，+0 ms"),
            Interp::Double if doubles => "每两帧插一帧，约 +8 ms 起".into(),
            Interp::Double => format!("屏幕 {display_hz} Hz 不够倍帧，只在缺帧时补偿"),
            Interp::Lowlat if doubles => "每两帧插一帧（来不及时预测），+0 ms".into(),
            Interp::Lowlat => format!("屏幕 {display_hz} Hz 不够倍帧，只在缺帧时补偿"),
            Interp::Off => "缺帧时重复上一帧，+0 ms".into(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnWeak {
    Ask,
    Auto,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Overlay {
    Off,
    Simple,
    Detail,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecPref {
    /// HEVC: better pictures for the bits.
    Auto,
    Hevc,
    H264,
}

/// Kept in settings.json; fields missing there take their defaults.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub preset: Preset,
    pub interp: Interp,
    /// Vertical resolution; None picks by the way to the console.
    pub resolution: Option<u32>,
    pub fps: u32,
    /// None picks by the way to the console.
    pub bitrate_kbps: Option<u32>,
    pub codec: CodecPref,
    /// None follows the preset.
    pub jitter_cap_ms: Option<u32>,
    pub on_weak: OnWeak,
    /// FR-INT-01: how long without data before freezing and releasing keys.
    pub cut_ms: u32,
    pub overlay: Overlay,
    pub fullscreen: bool,
    pub keep_minutes: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            preset: Preset::Balanced,
            interp: Interp::Auto,
            resolution: None,
            fps: 60,
            bitrate_kbps: None,
            codec: CodecPref::Auto,
            jitter_cap_ms: None,
            on_weak: OnWeak::Ask,
            cut_ms: 150,
            overlay: Overlay::Simple,
            fullscreen: true,
            keep_minutes: 10,
        }
    }
}

pub const CUT_MS_RANGE: std::ops::RangeInclusive<u32> = 50..=2000;

/// Where `value` is in a settings list; the first entry if it isn't.
pub fn index_in<T: PartialEq>(list: &[T], value: &T) -> usize {
    list.iter().position(|v| v == value).unwrap_or(0)
}

impl Settings {
    /// Read from disk: values the pages can't show become their defaults.
    pub fn sanitized(mut self) -> Settings {
        let d = Settings::default();
        if !RESOLUTION_LINES.contains(&self.resolution) {
            self.resolution = d.resolution;
        }
        if !BITRATE_KBPS.contains(&self.bitrate_kbps) {
            self.bitrate_kbps = d.bitrate_kbps;
        }
        if !JITTER_CAP_MS.contains(&self.jitter_cap_ms) {
            self.jitter_cap_ms = d.jitter_cap_ms;
        }
        if !KEEP_MINUTES.contains(&self.keep_minutes) {
            self.keep_minutes = d.keep_minutes;
        }
        if !CUT_MS_RANGE.contains(&self.cut_ms) {
            self.cut_ms = d.cut_ms;
        }
        if !matches!(self.fps, 30 | 60) {
            self.fps = d.fps;
        }
        self
    }

    /// Applies a streaming preset's corresponding frame-synthesis, video-quality,
    /// and jitter-buffer choices.
    pub fn apply_preset(&mut self, p: Preset) {
        self.preset = p;
        let (interp, resolution, fps, bitrate_kbps, codec) = p.defaults();
        self.interp = interp;
        self.resolution = resolution;
        self.fps = fps;
        self.bitrate_kbps = bitrate_kbps;
        self.codec = codec;
        self.jitter_cap_ms = None;
    }

    /// True if any preset-linked field has been tweaked away from `self.preset`.
    pub fn is_customized(&self) -> bool {
        (
            self.interp,
            self.resolution,
            self.fps,
            self.bitrate_kbps,
            self.codec,
        ) != self.preset.defaults()
            || self.jitter_cap_ms.is_some()
    }

    /// One-line summary of the configured video quality, for the host card.
    pub fn quality_summary(&self) -> String {
        let res = match self.resolution {
            Some(lines) => format!("{lines}p"),
            None => "自动分辨率".to_owned(),
        };
        let bitrate = match self.bitrate_kbps {
            Some(kbps) => format!("{} Mbps", kbps / 1000),
            None => "自动码率".to_owned(),
        };
        let mut s = format!("{res} · {} fps · {bitrate}", self.fps);
        match self.codec {
            CodecPref::Auto => {}
            CodecPref::Hevc => s.push_str(" · HEVC"),
            CodecPref::H264 => s.push_str(" · H.264"),
        }
        s
    }

    /// How long the jitter buffer may hold the picture back.
    pub fn jitter_cap(&self) -> Duration {
        let ms = self.jitter_cap_ms.unwrap_or(self.preset.jitter_cap_ms());
        Duration::from_millis(ms as u64)
    }
}

pub const RESOLUTIONS: [&str; 5] = ["自动（推荐）", "1080p", "720p", "540p", "360p"];
/// What each of `RESOLUTIONS` means.
pub const RESOLUTION_LINES: [Option<u32>; 5] = [None, Some(1080), Some(720), Some(540), Some(360)];
pub const BITRATES: [&str; 6] = ["自动", "30 Mbps", "20 Mbps", "15 Mbps", "10 Mbps", "6 Mbps"];
pub const BITRATE_KBPS: [Option<u32>; 6] = [
    None,
    Some(30_000),
    Some(20_000),
    Some(15_000),
    Some(10_000),
    Some(6_000),
];
pub const CODECS: [&str; 3] = ["自动（HEVC 优先）", "HEVC", "H.264"];
pub const CODEC_PREFS: [CodecPref; 3] = [CodecPref::Auto, CodecPref::Hevc, CodecPref::H264];
pub const JITTER_CAPS: [&str; 5] = ["跟随预设", "20 ms", "50 ms", "100 ms", "200 ms"];
pub const JITTER_CAP_MS: [Option<u32>; 5] = [None, Some(20), Some(50), Some(100), Some(200)];
pub const KEEP_MINUTES: [u32; 4] = [5, 10, 30, 60];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CheckState {
    Ok,
    /// Worth fixing before streaming.
    Warn,
    /// Not checked, or doesn't matter yet.
    Info,
}

pub struct Check {
    pub name: &'static str,
    pub state: CheckState,
    /// On the page; may name devices and addresses.
    pub detail: String,
    /// In the diagnostics bundle: no names or addresses.
    pub public: String,
}

/// Wi-Fi power saving is on, and where.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Powersave {
    pub iface: String,
    /// NetworkManager's connection on it, for the fix command.
    pub connection: Option<String>,
}

impl Powersave {
    /// The command that turns it off for good.
    pub fn fix(&self) -> String {
        match &self.connection {
            Some(c) => format!(
                "sudo nmcli connection modify \"{}\" 802-11-wireless.powersave 2",
                c.replace('"', "\\\"")
            ),
            None => format!("sudo iw dev {} set power_save off", self.iface),
        }
    }
}

pub struct Environment {
    pub checks: Vec<Check>,
    pub powersave: Option<Powersave>,
    /// "DualSense · USB"
    pub controller: Option<String>,
}

/// A pairing saved on this computer.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Registered {
    pub mac: String,
    pub name: String,
    /// Where it was paired.
    pub addr: Option<String>,
    /// The console user's login passcode, if remembered here.
    pub login_pin: Option<String>,
}

/// A console that answered discovery.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Found {
    pub mac: Option<String>,
    pub name: String,
    pub addr: String,
    /// Otherwise in standby.
    pub ready: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PairError {
    /// Wrong digits or account ID.
    Rejected,
    NoAnswer,
    Other(String),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum WakeError {
    /// Not ready within `WAKE_TIMEOUT`.
    NotReady,
    Canceled,
    Other(String),
}

/// The hosts page's consoles: every pairing, then the unpaired consoles
/// that answered. `found` is `None` until the first discovery finishes.
/// Choices and session state carry over from `old`, by MAC.
pub fn merge_hosts(
    registered: &[Registered],
    found: Option<&[Found]>,
    old: Vec<Host>,
) -> Vec<Host> {
    let mut old = old;
    let mut take = |mac: Option<&str>, addr: &str| {
        let i = old.iter().position(|h| match (mac, h.mac.as_deref()) {
            (Some(a), Some(b)) => a == b,
            _ => h.addr == addr,
        })?;
        Some(old.swap_remove(i))
    };
    let power_of = |f: &Found| {
        if f.ready {
            Power::Ready
        } else {
            Power::Standby
        }
    };
    let mut hosts = Vec::new();
    for r in registered {
        let f = found.and_then(|all| {
            all.iter()
                .find(|f| f.mac.as_deref() == Some(r.mac.as_str()))
        });
        let addr = f
            .map(|f| f.addr.clone())
            .or_else(|| r.addr.clone())
            .unwrap_or_default();
        let prev = take(Some(&r.mac), &addr);
        let power = match (found, f) {
            (_, Some(f)) => power_of(f),
            (Some(_), None) => Power::Offline,
            (None, None) => prev.as_ref().map_or(Power::Unknown, |h| h.power),
        };
        let name = if r.name.is_empty() {
            f.map_or_else(|| "PS5".to_owned(), |f| f.name.clone())
        } else {
            r.name.clone()
        };
        hosts.push(carry(prev, r.mac.clone().into(), name, addr, power, true));
    }
    for f in found.unwrap_or_default() {
        let paired = registered
            .iter()
            .any(|r| f.mac.as_deref() == Some(r.mac.as_str()));
        if !paired {
            let prev = take(f.mac.as_deref(), &f.addr);
            hosts.push(carry(
                prev,
                f.mac.clone(),
                f.name.clone(),
                f.addr.clone(),
                power_of(f),
                false,
            ));
        }
    }
    hosts
}

fn carry(
    prev: Option<Host>,
    mac: Option<String>,
    name: String,
    addr: String,
    power: Power,
    paired: bool,
) -> Host {
    let prev = prev.filter(|p| p.paired == paired);
    Host {
        mac,
        name,
        addr,
        power,
        paired,
        local_pairing: false,
        last_stream: prev.as_ref().and_then(|p| p.last_stream.clone()),
        kept_until: prev.as_ref().and_then(|p| p.kept_until),
        in_use_by: prev.as_ref().and_then(|p| p.in_use_by.clone()),
    }
}

/// Through a gateway: the consoles this computer has paired with and the
/// gateway hasn't, marked so their pairing can go to it. One the gateway
/// doesn't see at home is added, offline, with where it was paired.
pub fn offer_local(hosts: &mut Vec<Host>, local: &[Registered]) {
    for r in local {
        match hosts
            .iter_mut()
            .find(|h| h.mac.as_deref() == Some(r.mac.as_str()))
        {
            Some(h) => h.local_pairing = !h.paired,
            None => {
                let name = if r.name.is_empty() {
                    "PS5".to_owned()
                } else {
                    r.name.clone()
                };
                let addr = r.addr.clone().unwrap_or_default();
                let mut h = carry(None, Some(r.mac.clone()), name, addr, Power::Offline, false);
                h.local_pairing = true;
                hosts.push(h);
            }
        }
    }
}

/// Command-line flags (see `USAGE`).
#[derive(Clone, Debug, Default)]
pub struct Args {
    pub page: Option<String>,
    pub fullscreen: bool,
    /// Connect to the first paired console once discovery has run.
    pub connect: bool,
}

pub const PAGES: [&str; 8] = [
    "hosts",
    "settings",
    "diagnostics",
    "about",
    "pair",
    "gateway",
    "report",
    "reports",
];

pub const USAGE: &str = "\
用法: tether [选项]

  --page PAGE    打开哪页：hosts（默认）| settings | diagnostics | about | pair
                 | gateway（连接网关）| report（最近一局的会话报告）| reports（历史记录）
  --fullscreen   全屏启动
  --connect      启动后直接连接第一台已配对的 PS5（待机时先唤醒）

配对记录和 probe 共用，存在 ~/.config/ps-streaming/hosts（权限 600）。
";

impl Args {
    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
        let mut a = Args::default();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--page" => {
                    let page = args.next().ok_or("--page 后面要跟一个值")?;
                    if !PAGES.contains(&page.as_str()) {
                        return Err(format!("不认识的页面：{page}"));
                    }
                    a.page = Some(page);
                }
                "--fullscreen" => a.fullscreen = true,
                "--connect" => a.connect = true,
                v => return Err(format!("不认识的选项：{v}")),
            }
        }
        Ok(a)
    }
}

/// The recommended profile (FR-AV-05), as the gateway picks it: at home
/// the console's best; otherwise from a bandwidth probe at the start, at
/// most 6 Mbps over DERP. Without a gateway the client streams straight
/// from the console on the home network.
pub fn recommended(gateway: Option<&Gateway>) -> (&'static str, String) {
    match gateway {
        None => ("1080p · 60 fps · 15 Mbps", "局域网直连".into()),
        Some(gw) if gw.path == PathKind::Lan => ("1080p · 60 fps · 15 Mbps", "在家，经网关".into()),
        Some(gw) if gw.path == PathKind::Derp => {
            ("720p · 60 fps · 6 Mbps", "经 DERP，按保守档位".into())
        }
        Some(_) => (
            "按测速选档",
            "网关开始串流前先测这条路的带宽，再定分辨率和码率".into(),
        ),
    }
}

/// The gateway's console list as pairings and discovery answers, for
/// `merge_hosts`.
pub fn from_gateway(consoles: &[gwproto::api::ConsoleInfo]) -> (Vec<Registered>, Vec<Found>) {
    use gwproto::api::PowerState;
    let registered = consoles
        .iter()
        .filter(|c| c.paired)
        .map(|c| Registered {
            mac: c.mac.clone(),
            name: c.name.clone(),
            addr: c.addr.clone(),
            // The gateway keeps its own and gives it when asked.
            login_pin: None,
        })
        .collect();
    let found = consoles
        .iter()
        .filter(|c| c.ps5 && c.state != PowerState::Offline)
        .filter_map(|c| {
            Some(Found {
                mac: Some(c.mac.clone()),
                name: c.name.clone(),
                addr: c.addr.clone()?,
                ready: c.state == PowerState::Ready,
            })
        })
        .collect();
    (registered, found)
}

/// The gateway's sessions on the hosts: kept ones count down, and one
/// another device streams is in use. `me` is this computer's device ID.
pub fn apply_sessions(
    hosts: &mut [Host],
    consoles: &[gwproto::api::ConsoleInfo],
    me: &str,
    now: Instant,
) {
    for h in hosts.iter_mut() {
        let session = consoles
            .iter()
            .find(|c| h.mac.as_deref() == Some(c.mac.as_str()))
            .and_then(|c| c.session.as_ref());
        h.kept_until = None;
        h.in_use_by = None;
        let Some(s) = session else {
            continue;
        };
        if let Some(left) = s.kept_left.filter(|_| !s.attached) {
            h.kept_until = Some(now + Duration::from_secs(left));
        } else if s.attached && s.device_id != me {
            h.in_use_by = Some(Controller {
                device: s.device_name.clone(),
                minutes: (s.seconds / 60) as u32,
            });
        }
    }
}

pub fn valid_ipv4(s: &str) -> bool {
    s.trim().parse::<std::net::Ipv4Addr>().is_ok()
}

/// "8:42" for a countdown.
pub fn mm_ss(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

/// "0.4 s" under ten seconds, "12 s" above.
pub fn seconds(d: Duration) -> String {
    let s = d.as_secs_f32();
    if s < 9.95 {
        format!("{s:.1} s")
    } else {
        format!("{} s", s.round() as u32)
    }
}

/// A countdown shows whole seconds left, rounded up, so it never reads 0:00
/// while the time has not run out.
pub fn remaining(until: Instant, now: Instant) -> Duration {
    let d = until.saturating_duration_since(now);
    Duration::from_secs(d.as_secs() + u64::from(d.subsec_nanos() > 0))
}

/// "20:41" for a time of day in seconds since midnight.
pub fn hh_mm(secs: u32) -> String {
    format!("{:02}:{:02}", secs / 3600 % 24, secs / 60 % 60)
}

/// "20:05:12".
pub fn hh_mm_ss(secs: u32) -> String {
    format!("{}:{:02}", hh_mm(secs), secs % 60)
}

fn times(n: usize) -> String {
    match n {
        1 => "一次".into(),
        2 => "两次".into(),
        n => format!("{n} 次"),
    }
}

// --- Session report (FR-OBS-04/05) ----------------------------------------

/// Why a stall happened, as the client attributes it (stream::stalls).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    Loss,
    Cut,
    Bandwidth,
    Decode,
    /// Frames came late, none lost.
    Jitter,
    /// The console skipped a frame. Nothing tells the client yet.
    #[cfg_attr(not(test), allow(dead_code))]
    Source,
}

impl Cause {
    pub fn label(self) -> &'static str {
        match self {
            Cause::Loss => "丢包",
            Cause::Cut => "网络中断",
            Cause::Bandwidth => "带宽不足",
            Cause::Decode => "解码超时",
            Cause::Jitter => "网络抖动",
            Cause::Source => "PS5 源端掉帧",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StallKind {
    /// The picture stopped for a moment.
    Stutter,
    /// No data for longer than the cut threshold (FR-INT-01).
    Cut,
}

impl StallKind {
    pub fn label(self) -> &'static str {
        match self {
            StallKind::Stutter => "卡顿",
            StallKind::Cut => "断线",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stall {
    /// Time of day, seconds since midnight.
    pub at: u32,
    pub kind: StallKind,
    pub ms: u32,
    pub cause: Cause,
    pub note: String,
}

/// This computer's Wi-Fi link while it streamed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Wifi {
    /// "5 GHz"; empty when unknown.
    pub band: String,
    pub dbm: i32,
}

/// One session: what the stream felt like and why it stalled. Kept on
/// disk as JSON, one file a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionReport {
    pub host: String,
    /// The day it started, "2026-12-02"; empty in the tests' demo.
    #[serde(default)]
    pub date: String,
    /// Time of day it started, seconds since midnight.
    pub start: u32,
    pub minutes: u32,
    /// "经 home-gw 直连"
    pub route: String,
    /// "1080p60 HEVC"
    pub profile: String,
    /// Another device took the console over at the end.
    pub taken_over_by: Option<String>,
    /// Mean end-to-end latency for each minute, in ms; 0 where nothing was
    /// measured.
    pub latency: Vec<u32>,
    pub stalls: Vec<Stall>,
    /// This computer was on Wi-Fi.
    pub wifi: Option<Wifi>,
    /// What happened at the peak, under the chart: "<minute> <note> <ms>".
    pub peak_note: String,
}

/// Breaks shorter than this freeze the picture; longer ones are the gateway
/// holding the session (requirements, interruption levels L3 and L4).
pub const SHORT_CUT_MS: u32 = 3000;

impl SessionReport {
    /// The session the canvas draws: 42 minutes on Wi-Fi, ended by study-pc.
    /// Only the tests have one until the stream records real sessions.
    #[cfg(test)]
    pub fn demo(route: String) -> SessionReport {
        let at = |h: u32, m: u32, s: u32| h * 3600 + m * 60 + s;
        let stall = |at, kind, ms, cause, note: &str| Stall {
            at,
            kind,
            ms,
            cause,
            note: note.into(),
        };
        use Cause::{Bandwidth, Decode, Loss, Source};
        use StallKind::{Cut, Stutter};
        const REFRAME: &str = "FEC 补不回来，等新的参考帧";
        SessionReport {
            host: "客厅 PS5".into(),
            date: String::new(),
            start: at(19, 59, 0),
            minutes: 42,
            route,
            profile: "1080p60 HEVC".into(),
            taken_over_by: Some("study-pc".into()),
            latency: vec![
                38, 41, 36, 44, 39, 42, 72, 40, 37, 45, 43, 39, 41, 128, 46, 40, 38, 42, 44, 64,
                41, 39, 43, 40, 37, 42, 45, 186, 58, 44, 41, 39, 43, 40, 70, 42, 38, 52, 41, 40,
                39, 42,
            ],
            stalls: vec![
                stall(at(20, 5, 12), Stutter, 300, Loss, REFRAME),
                stall(
                    at(20, 12, 40),
                    Cut,
                    1800,
                    Cause::Cut,
                    "短断：冻结画面、松开按键，恢复后跳到最新帧",
                ),
                stall(at(20, 13, 5), Stutter, 400, Loss, "短断刚恢复时的突发丢包"),
                stall(at(20, 18, 31), Stutter, 200, Decode, "这一帧软解用了 31 ms"),
                stall(
                    at(20, 26, 10),
                    Cut,
                    38_000,
                    Cause::Cut,
                    "本机 Wi-Fi 断开；网关保住了会话，接上后 0.9 s 出画",
                ),
                stall(
                    at(20, 27, 2),
                    Stutter,
                    600,
                    Bandwidth,
                    "码率从 15 降到 10 Mbps",
                ),
                stall(at(20, 33, 20), Stutter, 300, Loss, REFRAME),
                stall(
                    at(20, 37, 55),
                    Stutter,
                    200,
                    Source,
                    "PS5 那边就少了这一帧，网络没问题",
                ),
            ],
            wifi: Some(Wifi {
                band: "5 GHz".into(),
                dbm: -71,
            }),
            peak_note: "本机 Wi-Fi 断开 38 秒，接上后码率从 15 降到 10 Mbps，这一分钟平均延迟升到"
                .into(),
        }
    }

    pub fn end(&self) -> u32 {
        self.start + self.minutes * 60
    }

    /// "今天", or the day it was, "2026-11-30", for the subtitle.
    pub fn day(&self, today: &str) -> String {
        if self.date.is_empty() || self.date == today {
            "今天".into()
        } else {
            self.date.clone()
        }
    }

    /// The file it's kept in: "20261202-195900.json".
    pub fn file_name(&self) -> String {
        let s = self.start;
        format!(
            "{}-{:02}{:02}{:02}.json",
            self.date.replace('-', ""),
            s / 3600 % 24,
            s / 60 % 60,
            s % 60
        )
    }

    /// The minute of the chart a stall falls in.
    pub fn minute_of(&self, stall: &Stall) -> usize {
        (stall.at.saturating_sub(self.start) / 60) as usize
    }

    /// "20:26" for minute 27.
    pub fn minute_label(&self, minute: usize) -> String {
        hh_mm(self.start + minute as u32 * 60)
    }

    pub fn stutters(&self) -> impl Iterator<Item = &Stall> {
        self.stalls.iter().filter(|s| s.kind == StallKind::Stutter)
    }

    pub fn cuts(&self) -> impl Iterator<Item = &Stall> {
        self.stalls.iter().filter(|s| s.kind == StallKind::Cut)
    }

    /// Time the picture stood still: every stutter and every break, long
    /// ones included.
    pub fn frozen_ms(&self) -> u32 {
        self.stalls.iter().map(|s| s.ms).sum()
    }

    pub fn long_cuts(&self) -> impl Iterator<Item = &Stall> {
        self.cuts().filter(|s| s.ms >= SHORT_CUT_MS)
    }

    /// Over the minutes that measured any; 0 if none did.
    pub fn avg_latency(&self) -> u32 {
        let measured: Vec<u32> = self.latency.iter().copied().filter(|&ms| ms > 0).collect();
        let n = measured.len().max(1) as f64;
        (measured.iter().sum::<u32>() as f64 / n).round() as u32
    }

    /// The worst minute and its latency.
    pub fn peak(&self) -> (usize, u32) {
        self.latency
            .iter()
            .copied()
            .enumerate()
            .max_by_key(|&(i, ms)| (ms, std::cmp::Reverse(i)))
            .unwrap_or((0, 0))
    }

    /// Every cause with its count, most frequent first.
    pub fn causes(&self) -> Vec<(Cause, usize)> {
        let mut counts: Vec<(Cause, usize)> = Vec::new();
        for s in &self.stalls {
            match counts.iter_mut().find(|(c, _)| *c == s.cause) {
                Some((_, n)) => *n += 1,
                None => counts.push((s.cause, 1)),
            }
        }
        counts.sort_by_key(|&(c, n)| (std::cmp::Reverse(n), c));
        counts
    }

    fn cause_label(&self, cause: Cause) -> String {
        match (cause, &self.wifi) {
            (Cause::Loss, Some(_)) => "Wi-Fi 丢包".into(),
            _ => cause.label().into(),
        }
    }

    /// The page title: how often it stalled and the main reason.
    pub fn headline(&self) -> String {
        let n = self.stutters().count();
        let mut by_cause: Vec<(Cause, usize)> = Vec::new();
        for s in self.stutters() {
            match by_cause.iter_mut().find(|(c, _)| *c == s.cause) {
                Some((_, k)) => *k += 1,
                None => by_cause.push((s.cause, 1)),
            }
        }
        by_cause.sort_by_key(|&(c, k)| (std::cmp::Reverse(k), c));
        let Some(&(cause, k)) = by_cause.first() else {
            return "这局没有卡顿".into();
        };
        let label = self.cause_label(cause);
        // A space between Chinese and Latin, as everywhere else in the UI.
        let sp = if label.starts_with(|c: char| c.is_ascii()) {
            " "
        } else {
            ""
        };
        if k * 2 == n {
            format!("这局卡了 {n} 次，一半来自{sp}{label}")
        } else if k * 2 > n {
            format!("这局卡了 {n} 次，大多来自{sp}{label}")
        } else {
            format!("这局卡了 {n} 次，最常见的原因是{sp}{label}")
        }
    }

    /// "平均 7 分钟一次，单次都在 1 秒内"
    pub fn stutter_summary(&self) -> String {
        let n = self.stutters().count() as u32;
        if n == 0 {
            return format!("{} 分钟里画面一直是连续的", self.minutes);
        }
        let longest = self.stutters().map(|s| s.ms).max().unwrap_or(0);
        let every = (self.minutes as f32 / n as f32).round() as u32;
        let tail = if longest < 1000 {
            "单次都在 1 秒内".to_owned()
        } else {
            format!(
                "最长一次 {}",
                seconds(Duration::from_millis(longest as u64))
            )
        };
        format!("平均 {every} 分钟一次，{tail}")
    }

    /// "1.8 s 和 38 s，都接上了"
    pub fn cut_summary(&self) -> String {
        let lengths: Vec<String> = self
            .cuts()
            .map(|s| seconds(Duration::from_millis(s.ms as u64)))
            .collect();
        match lengths.len() {
            0 => "没有断线".into(),
            1 => format!("{}，接上了", lengths[0]),
            _ => {
                let (last, rest) = lengths.split_last().unwrap();
                format!("{} 和 {last}，都接上了", rest.join("、"))
            }
        }
    }

    /// What to change, when the numbers point at this computer's Wi-Fi.
    pub fn advice(&self, powersave: bool) -> Option<String> {
        let wifi = self.wifi.as_ref()?;
        let weak = wifi.dbm <= -67;
        if !weak && !powersave {
            return None;
        }
        let mut s = if wifi.band.is_empty() {
            "这台电脑连的是 Wi-Fi".to_owned()
        } else {
            format!("这台电脑连的是 {} Wi-Fi", wifi.band)
        };
        if weak {
            s.push_str(&format!("，信号 −{} dBm 偏弱", wifi.dbm.unsigned_abs()));
        }
        if powersave {
            s.push_str(if weak {
                "，省电模式也开着"
            } else {
                "，省电模式开着"
            });
        }
        let cuts = self.cuts().count();
        let fixes = if cuts == 0 {
            "丢包大多会消失".to_owned()
        } else {
            format!("丢包和{}断线大多会消失", times(cuts))
        };
        let fix = if weak {
            "靠近路由器或换有线"
        } else {
            "关掉省电模式"
        };
        Some(format!("{s}。{fix}，{fixes}。"))
    }

    /// The table's header: "8 条 · 丢包 3、网络中断 2、…"
    pub fn cause_summary(&self) -> String {
        if self.stalls.is_empty() {
            return "这局没有卡顿和断线".into();
        }
        let parts: Vec<String> = self
            .causes()
            .iter()
            .map(|(c, n)| format!("{} {n}", c.label()))
            .collect();
        format!("{} 条 · {}", self.stalls.len(), parts.join("、"))
    }
}

// --- Recording a session for its report ------------------------------------

/// The gateway's link calls a break after this long without data, so a
/// break began this much before the app heard of it.
const CUT_NOTICED_AFTER: Duration = Duration::from_millis(1000);
/// A stall this long with nothing lost and nothing slow is the network
/// gone quiet: a break, though no one said so (straight from the console).
const QUIET_IS_CUT: Duration = Duration::from_millis(1000);

/// What one session felt like, written down as it streams; becomes a
/// [`SessionReport`] when it ends.
pub struct SessionLog {
    host: String,
    route: String,
    profile: String,
    /// The day and time of day it started (seconds since midnight), and
    /// the same instant.
    date: String,
    start: u32,
    began: Instant,
    ended: Option<Instant>,
    /// Latency samples per minute: sum and count.
    minutes: Vec<(f64, u32)>,
    stalls: Vec<(Instant, Stall)>,
    /// Breaks that are over: from when the data stopped to when it came back.
    cuts: Vec<(Instant, Instant)>,
    /// A break going on: since when the data stopped.
    cut: Option<Instant>,
    taken_over_by: Option<String>,
    wifi: Option<Wifi>,
}

impl SessionLog {
    /// `date` and `start`: the day ("2026-12-02") and the time of day at
    /// `began`, seconds since midnight.
    pub fn new(
        host: String,
        route: String,
        profile: String,
        (date, start): (String, u32),
        began: Instant,
        wifi: Option<Wifi>,
    ) -> SessionLog {
        SessionLog {
            host,
            route,
            profile,
            date,
            start,
            began,
            ended: None,
            minutes: Vec::new(),
            stalls: Vec::new(),
            cuts: Vec::new(),
            cut: None,
            taken_over_by: None,
            wifi,
        }
    }

    fn time_of_day(&self, at: Instant) -> u32 {
        self.start + at.saturating_duration_since(self.began).as_secs() as u32
    }

    fn over(&self) -> bool {
        self.ended.is_some()
    }

    /// The estimated end-to-end latency now, in ms.
    pub fn latency(&mut self, now: Instant, ms: f32) {
        if self.over() || self.cut.is_some() || !ms.is_finite() {
            return;
        }
        let minute = (now.saturating_duration_since(self.began).as_secs() / 60) as usize;
        if self.minutes.len() <= minute {
            self.minutes.resize(minute + 1, (0.0, 0));
        }
        let m = &mut self.minutes[minute];
        m.0 += ms as f64;
        m.1 += 1;
    }

    /// A stall the stream worked out. One inside a break is the break's.
    pub fn gap(&mut self, gap: crate::stream::stalls::Gap) {
        use crate::stream::stalls::Why;
        let (from, to) = (gap.at, gap.at + gap.len);
        let in_cut = |a: Instant, b: Instant| from < b && to > a;
        if self.over()
            || from < self.began
            || self
                .cut
                .is_some_and(|since| to > since.checked_sub(CUT_NOTICED_AFTER).unwrap_or(since))
            || self.cuts.iter().any(|&(a, b)| in_cut(a, b))
        {
            return;
        }
        let ms = gap.len.as_millis().min(u32::MAX as u128) as u32;
        let (kind, cause, note) = match gap.why {
            Why::Late if gap.len >= QUIET_IS_CUT => (
                StallKind::Cut,
                Cause::Cut,
                "这段时间什么也没收到".to_owned(),
            ),
            Why::Late => (
                StallKind::Stutter,
                Cause::Jitter,
                "帧来晚了，路上没有丢".to_owned(),
            ),
            Why::Loss { frames } => (
                StallKind::Stutter,
                Cause::Loss,
                format!("路上丢了 {frames} 帧，等能用的参考帧"),
            ),
            Why::SlowDecode { ms } => (
                StallKind::Stutter,
                Cause::Decode,
                format!("一帧解码用了 {ms} ms"),
            ),
            Why::Overrun => (
                StallKind::Stutter,
                Cause::Decode,
                "解码跟不上，排队的帧丢掉了".to_owned(),
            ),
            Why::Bandwidth => (
                StallKind::Stutter,
                Cause::Bandwidth,
                "网络带宽不够，数据在路上排队".to_owned(),
            ),
            Why::Rebuild => (
                StallKind::Stutter,
                Cause::Bandwidth,
                "换档位重建 PS5 会话".to_owned(),
            ),
        };
        let stall = Stall {
            at: self.time_of_day(from),
            kind,
            ms,
            cause,
            note,
        };
        self.stalls.push((from, stall));
    }

    /// No data since `since` (the app heard of it then).
    pub fn cut_began(&mut self, since: Instant) {
        if !self.over() && self.cut.is_none() {
            self.cut = Some(since);
        }
    }

    /// The data is back at `now` (`resumed`), or never will be (the
    /// gateway let the session go, or the stream ended during the break).
    pub fn cut_ended(&mut self, now: Instant, resumed: bool) {
        let Some(since) = self.cut.take() else {
            return;
        };
        let from = since
            .checked_sub(CUT_NOTICED_AFTER)
            .unwrap_or(since)
            .max(self.began);
        let len = now.saturating_duration_since(from);
        let note = match (resumed, len.as_millis() < SHORT_CUT_MS as u128) {
            (true, true) => "短断：冻结画面、松开按键，恢复后跳到最新帧",
            (true, false) => "长断：网关保住了会话，接上后继续",
            (false, _) => "没再接上，这局到此结束",
        };
        self.cuts.push((from, now));
        self.stalls.push((
            from,
            Stall {
                at: self.time_of_day(from),
                kind: StallKind::Cut,
                ms: len.as_millis().min(u32::MAX as u128) as u32,
                cause: Cause::Cut,
                note: note.into(),
            },
        ));
    }

    pub fn taken_over(&mut self, by: &str) {
        self.taken_over_by = Some(by.into());
    }

    /// The session is over at `now`; what comes later is not its.
    pub fn end(&mut self, now: Instant) {
        if self.over() {
            return;
        }
        self.cut_ended(now, false);
        self.ended = Some(now);
    }

    /// The report; None for a session too short to say anything about.
    pub fn report(mut self, now: Instant) -> Option<SessionReport> {
        self.end(now);
        let ended = self.ended.unwrap_or(now);
        let played = ended.saturating_duration_since(self.began);
        if played < Duration::from_secs(5) {
            return None;
        }
        let minutes = played.as_secs().div_ceil(60).max(1) as u32;
        let mut latency: Vec<u32> = self
            .minutes
            .iter()
            .map(|&(sum, n)| {
                if n == 0 {
                    0
                } else {
                    (sum / n as f64).round() as u32
                }
            })
            .collect();
        latency.resize(minutes as usize, 0);
        self.stalls.sort_by_key(|(at, _)| *at);
        let mut report = SessionReport {
            host: self.host,
            date: self.date,
            start: self.start,
            minutes,
            route: self.route,
            profile: self.profile,
            taken_over_by: self.taken_over_by,
            latency,
            stalls: self.stalls.into_iter().map(|(_, s)| s).collect(),
            wifi: self.wifi,
            peak_note: String::new(),
        };
        report.peak_note = report.explain_peak();
        Some(report)
    }
}

impl SessionReport {
    /// What the worst minute had in it, to go before its latency.
    fn explain_peak(&self) -> String {
        let (minute, _) = self.peak();
        let worst = self
            .stalls
            .iter()
            .filter(|s| self.minute_of(s) == minute)
            .max_by_key(|s| s.ms);
        match worst {
            Some(s) => format!(
                "{} {}（{}），这一分钟平均延迟升到",
                s.kind.label(),
                seconds(Duration::from_millis(s.ms as u64)),
                self.cause_label(s.cause)
            ),
            None => "这一分钟平均延迟最高，".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_and_seconds() {
        assert_eq!(mm_ss(Duration::from_secs(522)), "8:42");
        assert_eq!(mm_ss(Duration::from_secs(59)), "0:59");
        assert_eq!(seconds(Duration::from_millis(400)), "0.4 s");
        assert_eq!(seconds(Duration::from_secs(12)), "12 s");
    }

    #[test]
    fn flags() {
        let args = |a: &[&str]| Args::parse(a.iter().map(|a| a.to_string()));
        let a = args(&["--page", "settings", "--fullscreen"]).unwrap();
        assert_eq!(a.page.as_deref(), Some("settings"));
        assert!(a.fullscreen && !a.connect);
        assert!(args(&["--connect"]).unwrap().connect);
        assert!(args(&["--page"]).is_err());
        assert!(args(&["--page", "connecting"]).is_err());
        assert!(
            args(&["--host", "kept"]).is_err(),
            "the demo flags are gone"
        );
    }

    #[test]
    fn powersave_fixes() {
        let p = Powersave {
            iface: "wlan0".into(),
            connection: Some("家里的 \"Wi-Fi\"".into()),
        };
        assert_eq!(
            p.fix(),
            r#"sudo nmcli connection modify "家里的 \"Wi-Fi\"" 802-11-wireless.powersave 2"#
        );
        let p = Powersave {
            iface: "wlan0".into(),
            connection: None,
        };
        assert_eq!(p.fix(), "sudo iw dev wlan0 set power_save off");
    }

    fn reg(mac: &str, name: &str, addr: &str) -> Registered {
        Registered {
            mac: mac.into(),
            name: name.into(),
            addr: Some(addr.into()),
            login_pin: None,
        }
    }

    fn found(mac: &str, name: &str, addr: &str, ready: bool) -> Found {
        Found {
            mac: Some(mac.into()),
            name: name.into(),
            addr: addr.into(),
            ready,
        }
    }

    #[test]
    fn pairings_and_discovery_merge_by_mac() {
        let registered = [
            reg("aa", "客厅 PS5", "192.168.1.23"),
            reg("bb", "书房 PS5", "192.168.1.31"),
        ];
        // Before discovery: paired ones only, state unknown.
        let hosts = merge_hosts(&registered, None, Vec::new());
        assert_eq!(hosts.len(), 2);
        assert!(hosts.iter().all(|h| h.paired && h.power == Power::Unknown));

        let mut hosts = hosts;
        hosts[0].last_stream = Some("昨天".into());
        let seen = [
            found("cc", "PS5-777", "192.168.1.40", true),
            found("aa", "PS5-123", "192.168.1.24", false),
        ];
        let hosts = merge_hosts(&registered, Some(&seen), hosts);
        let summary: Vec<(&str, &str, Power, bool)> = hosts
            .iter()
            .map(|h| (h.name.as_str(), h.addr.as_str(), h.power, h.paired))
            .collect();
        assert_eq!(
            summary,
            [
                ("客厅 PS5", "192.168.1.24", Power::Standby, true),
                ("书房 PS5", "192.168.1.31", Power::Offline, true),
                ("PS5-777", "192.168.1.40", Power::Ready, false),
            ]
        );
        assert_eq!(hosts[0].last_stream.as_deref(), Some("昨天"), "kept by MAC");

        // Forgetting one turns it into an unpaired console that answered.
        let hosts = merge_hosts(&registered[1..], Some(&seen), hosts);
        let names: Vec<(&str, bool)> = hosts.iter().map(|h| (h.name.as_str(), h.paired)).collect();
        assert_eq!(
            names,
            [("书房 PS5", true), ("PS5-777", false), ("PS5-123", false)]
        );
        assert_eq!(hosts[2].last_stream, None, "a new pairing starts fresh");
    }

    #[test]
    fn presets_apply_interp_and_quality_defaults() {
        let mut s = Settings::default();
        assert!(!s.is_customized());
        assert_eq!(s.preset, Preset::Balanced);
        assert_eq!(s.interp, Interp::Auto);

        s.apply_preset(Preset::Latency);
        assert!(!s.is_customized());
        assert_eq!(
            (s.interp, s.resolution, s.fps, s.bitrate_kbps),
            (Interp::Off, Some(720), 60, Some(10_000))
        );
        assert_eq!(s.jitter_cap(), Duration::from_millis(20));

        s.apply_preset(Preset::Smooth);
        assert!(!s.is_customized());
        assert_eq!(
            (s.interp, s.resolution, s.fps, s.bitrate_kbps),
            (Interp::Double, Some(1080), 30, None)
        );
        assert_eq!(s.jitter_cap(), Duration::from_millis(100));

        // Tweaking a single sub-option marks the preset as customized while keeping its base cap.
        s.interp = Interp::Auto;
        assert!(s.is_customized());
        assert_eq!(s.jitter_cap(), Duration::from_millis(100));
    }

    #[test]
    fn this_computer_s_pairings_the_gateway_lacks_are_offered() {
        // The gateway has paired with aa and sees bb.
        let gateway = [reg("aa", "客厅 PS5", "192.168.1.23")];
        let seen = [found("bb", "书房 PS5", "192.168.1.31", true)];
        let mut hosts = merge_hosts(&gateway, Some(&seen), Vec::new());
        let here = [
            reg("aa", "客厅 PS5", "192.168.1.23"),
            reg("bb", "书房 PS5", "192.168.1.31"),
            reg("cc", "卧室 PS5", "192.168.1.40"),
        ];
        offer_local(&mut hosts, &here);
        let summary: Vec<(&str, &str, Power, bool, bool)> = hosts
            .iter()
            .map(|h| {
                (
                    h.name.as_str(),
                    h.addr.as_str(),
                    h.power,
                    h.paired,
                    h.local_pairing,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("客厅 PS5", "192.168.1.23", Power::Offline, true, false),
                ("书房 PS5", "192.168.1.31", Power::Ready, false, true),
                ("卧室 PS5", "192.168.1.40", Power::Offline, false, true),
            ]
        );
        // Merging again starts from the gateway's list.
        let hosts = merge_hosts(&gateway, Some(&seen), hosts);
        assert!(hosts.iter().all(|h| !h.local_pairing));
    }

    #[test]
    fn the_demo_report_adds_up() {
        let r = SessionReport::demo("经 home-gw 直连".into());
        assert_eq!(r.latency.len(), r.minutes as usize);
        assert_eq!(hh_mm(r.end()), "20:41");
        assert_eq!(r.stutters().count(), 6);
        assert_eq!(r.cuts().count(), 2);
        assert_eq!(r.frozen_ms(), 41_800);
        assert_eq!(seconds(Duration::from_millis(41_800)), "42 s");
        assert_eq!(r.long_cuts().map(|s| s.ms).collect::<Vec<_>>(), [38_000]);
        assert_eq!(r.avg_latency(), 49);
        assert_eq!(r.peak(), (27, 186));
        assert_eq!(r.minute_label(27), "20:26");
        let minutes: Vec<usize> = r.stalls.iter().map(|s| r.minute_of(s)).collect();
        assert_eq!(minutes, [6, 13, 14, 19, 27, 28, 34, 38]);
        assert_eq!(r.headline(), "这局卡了 6 次，一半来自 Wi-Fi 丢包");
        assert_eq!(r.stutter_summary(), "平均 7 分钟一次，单次都在 1 秒内");
        assert_eq!(r.cut_summary(), "1.8 s 和 38 s，都接上了");
        assert_eq!(
            r.cause_summary(),
            "8 条 · 丢包 3、网络中断 2、带宽不足 1、解码超时 1、PS5 源端掉帧 1"
        );
        assert_eq!(
            r.advice(true).unwrap(),
            "这台电脑连的是 5 GHz Wi-Fi，信号 −71 dBm 偏弱，省电模式也开着。靠近路由器或换有线，丢包和两次断线大多会消失。"
        );
        assert_eq!(hh_mm_ss(r.stalls[0].at), "20:05:12");
    }

    #[test]
    fn headlines() {
        let mut r = SessionReport::demo(String::new());
        r.wifi = None;
        r.stalls.retain(|s| s.cause != Cause::Loss);
        assert_eq!(r.headline(), "这局卡了 3 次，最常见的原因是带宽不足");
        r.stalls.retain(|s| s.cause == Cause::Decode);
        assert_eq!(r.headline(), "这局卡了 1 次，大多来自解码超时");
        r.stalls.clear();
        assert_eq!(r.headline(), "这局没有卡顿");
        assert!(r.advice(true).is_none());
    }

    #[test]
    fn countdowns_round_up() {
        let t = Instant::now();
        assert_eq!(
            remaining(t + Duration::from_millis(1), t),
            Duration::from_secs(1)
        );
        assert_eq!(remaining(t, t + Duration::from_secs(1)), Duration::ZERO);
    }
}

#[cfg(test)]
mod kept_tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_bad_values_fall_back() {
        let mut s = Settings::default();
        s.apply_preset(Preset::Smooth);
        s.overlay = Overlay::Detail;
        s.cut_ms = 300;
        let json = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
        // An older file without some fields, and values the pages don't offer.
        let old: Settings = serde_json::from_str(
            r#"{"overlay":"off","keep_minutes":7,"cut_ms":5,"resolution":900}"#,
        )
        .unwrap();
        let old = old.sanitized();
        assert_eq!(old.overlay, Overlay::Off);
        assert_eq!(old.keep_minutes, 10);
        assert_eq!(old.cut_ms, 150);
        assert_eq!(old.resolution, None);
        assert_eq!(old.preset, Preset::Balanced);
    }

    #[test]
    fn a_report_round_trips_and_names_its_file() {
        let mut r = SessionReport::demo("经 home-gw 直连".into());
        r.date = "2026-12-02".into();
        let back: SessionReport =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back, r);
        assert_eq!(r.file_name(), "20261202-195900.json");
        assert_eq!(r.day("2026-12-02"), "今天");
        assert_eq!(r.day("2026-12-03"), "2026-12-02");
    }
}
