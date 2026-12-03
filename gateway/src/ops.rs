// SPDX-License-Identifier: AGPL-3.0-only
//! The ops page's data (FR-GW-02, FR-GW-04): the host's resources sampled
//! every second, health checks every ten, pings to the consoles every
//! five, and the whole status as one JSON document for `/api/status`.

use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gwproto::api::{ConsoleInfo, PathHint, PowerState};
use serde_json::{Value, json};

use crate::events;
use crate::gateway::Gateway;
use crate::session::{Sample, Status};
use crate::sysinfo::{self, CpuTimes, Memory};

const SAMPLE_EVERY: Duration = Duration::from_secs(1);
pub const CHECK_EVERY: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(5);
/// UDP receive drops are counted over this.
const DROP_WINDOW: Duration = Duration::from_secs(600);
/// No console answered discovery for this long: worth a look.
const QUIET_LAN: Duration = Duration::from_secs(30);
/// What the gateway asks for as UDP receive buffer (media.rs).
const WANTED_RCVBUF: u64 = 4 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Warn,
    Error,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Check {
    pub id: &'static str,
    pub name: &'static str,
    pub level: Level,
    pub value: String,
    pub advice: Option<String>,
    /// A command to run on the gateway's host, shown apart from the advice.
    pub command: Option<String>,
}

impl Check {
    fn ok(id: &'static str, name: &'static str, value: impl Into<String>) -> Check {
        Check {
            id,
            name,
            level: Level::Ok,
            value: value.into(),
            advice: None,
            command: None,
        }
    }

    fn warn(
        id: &'static str,
        name: &'static str,
        value: impl Into<String>,
        advice: impl Into<String>,
    ) -> Check {
        Check {
            level: Level::Warn,
            advice: Some(advice.into()),
            ..Check::ok(id, name, value)
        }
    }

    fn level(mut self, level: Level) -> Check {
        self.level = level;
        self
    }

    fn command(mut self, c: impl Into<String>) -> Check {
        self.command = Some(c.into());
        self
    }
}

#[derive(Debug, Clone)]
pub struct Net {
    pub iface: String,
    pub wireless: bool,
    pub speed: Option<u32>,
    pub rx_kbps: u32,
    pub tx_kbps: u32,
}

#[derive(Debug, Default, Clone)]
struct State {
    cpu: Option<f32>,
    cores: usize,
    load: Option<f32>,
    memory: Option<Memory>,
    own_memory: Option<u64>,
    temperature: Option<f32>,
    disk: Option<(u64, u64)>,
    net: Option<Net>,
    lan_addr: Option<Ipv4Addr>,
    tailnet_addr: Option<Ipv4Addr>,
    clock_synced: Option<bool>,
    /// (when, RcvbufErrors) over `DROP_WINDOW`.
    udp_drops: VecDeque<(Instant, u64)>,
    pings: HashMap<Ipv4Addr, f32>,
    checks: Vec<Check>,
    checked_at: Option<SystemTime>,
}

/// What the ops page needs that the rest of the gateway doesn't keep.
pub struct Ops {
    pub started: Instant,
    pub started_at: SystemTime,
    pub data: PathBuf,
    pub config: Option<PathBuf>,
    pub port: u16,
    state: Mutex<State>,
}

fn ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// When something that happened at `at` happened, by the wall clock.
fn wall(at: Instant) -> u64 {
    ms(SystemTime::now()).saturating_sub(at.elapsed().as_millis() as u64)
}

fn round1(x: f32) -> f64 {
    (f64::from(x) * 10.0).round() / 10.0
}

/// "2.6 GB", "46 MB".
fn bytes(b: u64) -> String {
    let gb = b as f64 / (1u64 << 30) as f64;
    if gb >= 10.0 {
        format!("{gb:.0} GB")
    } else if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else {
        format!("{:.0} MB", b as f64 / (1u64 << 20) as f64)
    }
}

impl Ops {
    pub fn new(data: PathBuf, config: Option<PathBuf>, port: u16) -> Ops {
        Ops {
            started: Instant::now(),
            started_at: SystemTime::now(),
            data,
            config,
            port,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Starts sampling, checking and pinging, for the life of the gateway.
pub fn start(gateway: &Arc<Gateway>) -> std::io::Result<()> {
    let gw = gateway.clone();
    std::thread::Builder::new()
        .name("ops".into())
        .spawn(move || sampler(&gw))?;
    let gw = gateway.clone();
    std::thread::Builder::new()
        .name("ops-ping".into())
        .spawn(move || pinger(&gw))?;
    Ok(())
}

fn sampler(gw: &Gateway) {
    let mut last_cpu: Option<CpuTimes> = None;
    let mut last_net: Option<(String, Instant, u64, u64)> = None;
    let mut next_check = Instant::now();
    loop {
        let now = Instant::now();
        let cpu = sysinfo::cpu();
        let iface = sysinfo::default_iface();
        let bytes = iface.as_deref().and_then(sysinfo::iface_bytes);
        {
            let mut st = gw.ops.state();
            if let Some((t, cores)) = cpu {
                st.cpu = last_cpu.and_then(|l| l.busy_since(t));
                st.cores = cores;
                last_cpu = Some(t);
            }
            st.load = sysinfo::load();
            st.memory = sysinfo::memory();
            st.own_memory = sysinfo::own_memory();
            st.net = match (&iface, bytes) {
                (Some(iface), Some((rx, tx))) => {
                    let rate = |was: u64, is: u64, secs: f64| {
                        (is.saturating_sub(was) as f64 * 8.0 / secs / 1000.0) as u32
                    };
                    let (rx_kbps, tx_kbps) = match &last_net {
                        Some((i, at, r, t)) if i == iface => {
                            let secs = now.saturating_duration_since(*at).as_secs_f64().max(0.001);
                            (rate(*r, rx, secs), rate(*t, tx, secs))
                        }
                        _ => (0, 0),
                    };
                    last_net = Some((iface.clone(), now, rx, tx));
                    Some(Net {
                        iface: iface.clone(),
                        wireless: sysinfo::wireless(iface),
                        speed: sysinfo::link_speed(iface),
                        rx_kbps,
                        tx_kbps,
                    })
                }
                _ => None,
            };
        }
        if now >= next_check {
            next_check = now + CHECK_EVERY;
            slow_readings(gw, iface.as_deref(), now);
            let checks = run_checks(gw, now);
            let mut st = gw.ops.state();
            st.checks = checks;
            st.checked_at = Some(SystemTime::now());
        }
        std::thread::sleep(SAMPLE_EVERY.saturating_sub(now.elapsed()));
    }
}

/// What changes slowly or costs more to read: every check.
fn slow_readings(gw: &Gateway, iface: Option<&str>, now: Instant) {
    let addrs = sysinfo::ipv4_addrs();
    let lan_addr = iface.and_then(|i| addrs.iter().find(|(n, _)| n == i).map(|(_, a)| *a));
    let tailnet_addr = addrs
        .iter()
        .map(|(_, a)| *a)
        .find(|a| sysinfo::is_tailnet(*a));
    let drops = sysinfo::udp_rcvbuf_errors();
    let mut st = gw.ops.state();
    st.temperature = sysinfo::cpu_temperature();
    st.disk = sysinfo::disk(&gw.ops.data);
    st.clock_synced = sysinfo::clock_synced();
    st.lan_addr = lan_addr;
    st.tailnet_addr = tailnet_addr;
    let grew = st.udp_drops.back().is_some_and(|(_, was)| drops > *was);
    st.udp_drops.push_back((now, drops));
    while st
        .udp_drops
        .front()
        .is_some_and(|(at, _)| now.saturating_duration_since(*at) > DROP_WINDOW)
    {
        st.udp_drops.pop_front();
    }
    drop(st);
    if grew {
        events::warn(None, "UDP 收包有丢弃：系统接收缓冲偏小".into());
    }
}

fn pinger(gw: &Gateway) {
    let mut warned = false;
    loop {
        let started = Instant::now();
        let addrs: Vec<Ipv4Addr> = gw
            .console_list()
            .unwrap_or_default()
            .iter()
            .filter(|c| c.mac != crate::gateway::FAKE_MAC)
            .filter_map(|c| c.addr.as_deref()?.parse().ok())
            .collect();
        let pings = if addrs.is_empty() {
            Ok(HashMap::new())
        } else {
            sysinfo::ping(&addrs, Duration::from_secs(1))
        };
        match pings {
            Ok(p) => gw.ops.state().pings = p,
            Err(e) if !warned => {
                warned = true;
                log::info!("no pings to the consoles ({e}); see net.ipv4.ping_group_range");
            }
            Err(_) => {}
        }
        std::thread::sleep(PING_EVERY.saturating_sub(started.elapsed()));
    }
}

fn run_checks(gw: &Gateway, now: Instant) -> Vec<Check> {
    let st = gw.ops.state().clone();
    let sessions = gw.sessions_view();
    let mut out = Vec::new();

    // The way to each client streaming now.
    let streaming: Vec<&(String, Status, Vec<Sample>)> =
        sessions.iter().filter(|(_, s, _)| s.active(now)).collect();
    let derp: Vec<&str> = streaming
        .iter()
        .filter(|(_, s, _)| s.path == Some(PathHint::Derp))
        .map(|(_, s, _)| s.device_name.as_str())
        .collect();
    out.push(if !derp.is_empty() {
        Check::warn(
            "path",
            "客户端的路",
            format!("{} 经 DERP 中继（TCP）", derp.join("、")),
            "DERP 走 TCP，丢一个包后面的都要等它重传，画面会整段卡住。在国内云服务器上部署 Peer Relay 换成 UDP 中转，见 docs/gateway.md 的「Peer Relay」。",
        )
    } else if let Some((_, s, _)) = streaming.first() {
        let way = s.path.map_or("没说走哪条路", events::path);
        Check::ok("path", "客户端的路", format!("{} {way}", s.device_name))
    } else {
        Check::ok("path", "客户端的路", "现在没有串流")
    });

    // UDP drops in the kernel.
    let drops = match (st.udp_drops.front(), st.udp_drops.back()) {
        (Some((_, a)), Some((_, b))) => b.saturating_sub(*a),
        _ => 0,
    };
    out.push(if drops > 0 {
        let small = sysinfo::rmem_max().is_some_and(|m| m < WANTED_RCVBUF);
        let c = Check::warn(
            "udp",
            "UDP 收包丢弃",
            format!("最近 10 分钟 {drops} 次"),
            if small {
                "系统的 UDP 接收缓冲偏小，包在网关读到之前就被内核丢了。在网关主机上调大："
            } else {
                "包在网关读到之前就被内核丢了：网关主机忙不过来，或者别的程序收得太慢。看看 CPU 占用。"
            },
        );
        if small { c.command(format!("sudo sysctl -w net.core.rmem_max={WANTED_RCVBUF}")) } else { c }
    } else {
        Check::ok("udp", "UDP 收包丢弃", "最近 10 分钟没有")
    });

    // The gateway's own network.
    out.push(match &st.net {
        Some(n) if n.wireless => Check::warn(
            "net",
            "网关网络",
            format!("{} 无线", n.iface),
            "网关走的是 Wi-Fi。网关和 PS5 都接网线，Wi-Fi 的抖动会直接变成卡顿。",
        ),
        Some(n) => Check::ok(
            "net",
            "网关网络",
            match n.speed {
                Some(s) => format!("{} 有线 · {s} Mb/s", n.iface),
                None => format!("{} 有线", n.iface),
            },
        ),
        None => Check::warn(
            "net",
            "网关网络",
            "没有默认路由",
            "网关连不到外面，客户端在外网时连不上它。检查网线和路由器。",
        )
        .level(Level::Error),
    });

    out.push(match st.tailnet_addr {
        Some(ip) => Check::ok("tailscale", "Tailscale", format!("在线 · {ip}")),
        None => Check::warn(
            "tailscale",
            "Tailscale",
            "不在线",
            "在外面连网关要靠 Tailscale。只在家里用可以不管；要从外面连，在网关主机上登录：",
        )
        .command("sudo tailscale up"),
    });

    // Discovery on the LAN.
    out.push(if !gw.directory.discovering() {
        Check::warn(
            "lan",
            "局域网发现",
            "没开起来",
            "网关找不到局域网里的 PS5，也就不能唤醒它们。看网关的日志里 discovery 的报错。",
        )
        .level(Level::Error)
    } else {
        match gw
            .directory
            .last_answer()
            .map(|at| now.saturating_duration_since(at))
        {
            Some(ago) if ago < QUIET_LAN => Check::ok(
                "lan",
                "局域网发现",
                format!("正常 · {} 秒前有应答", ago.as_secs()),
            ),
            Some(ago) => Check::warn(
                "lan",
                "局域网发现",
                format!("{} 没有 PS5 应答", events::seconds(ago)),
                "PS5 可能关机了（不是待机），或者和网关不在同一个局域网，或者路由器挡了广播。",
            ),
            None => Check::warn(
                "lan",
                "局域网发现",
                "还没有 PS5 应答过",
                "PS5 可能关机了（不是待机），或者和网关不在同一个局域网，或者路由器挡了广播。",
            ),
        }
    });

    // Frames dropped because the way couldn't take them.
    let dropped: u64 = sessions
        .iter()
        .flat_map(|(_, _, h)| h.iter())
        .map(|s| u64::from(s.dropped))
        .sum();
    out.push(if dropped > 0 {
        Check::warn(
            "queue",
            "发送队列",
            format!("最近 5 分钟丢了 {dropped} 帧"),
            "到客户端的路比画质要的慢，网关丢掉了来不及发的帧。在客户端降低画质，或者换一条更快的路。",
        )
    } else {
        Check::ok("queue", "发送队列", "最近 5 分钟没有丢帧")
    });

    out.push(match st.temperature {
        Some(t) if t >= 90.0 => Check::warn(
            "temp",
            "CPU 温度",
            format!("{t:.0} °C"),
            "网关主机太热，已经在降频了，串流会掉帧。给它加散热片或风扇，别放在密闭的柜子里。",
        )
        .level(Level::Error),
        Some(t) if t >= 80.0 => Check::warn(
            "temp",
            "CPU 温度",
            format!("{t:.0} °C"),
            "网关主机偏热，再热就会降频。给它加散热片或风扇，别放在密闭的柜子里。",
        ),
        Some(t) => Check::ok("temp", "CPU 温度", format!("{t:.0} °C")),
        None => Check::ok("temp", "CPU 温度", "这台机器读不到"),
    });

    out.push(match st.memory {
        Some(m) if m.available < 200 << 20 => Check::warn(
            "memory",
            "内存",
            format!("只剩 {}", bytes(m.available)),
            "内存快用完了，系统会开始杀进程。看看网关主机上还跑着什么。",
        ),
        Some(m) => Check::ok("memory", "内存", format!("可用 {}", bytes(m.available))),
        None => Check::ok("memory", "内存", "读不到"),
    });

    out.push(match st.disk {
        Some((free, _)) if free < 1 << 30 => Check::warn(
            "disk",
            "磁盘",
            format!("数据目录只剩 {}", bytes(free)),
            "磁盘快满了，配对会存不进去。清理一下网关主机的磁盘。",
        ),
        Some((free, _)) => Check::ok("disk", "磁盘", format!("数据目录剩余 {}", bytes(free))),
        None => Check::warn(
            "disk",
            "磁盘",
            "读不到数据目录",
            format!("{} 不存在或者读不了。", gw.ops.data.display()),
        ),
    });

    out.push(match st.clock_synced {
        Some(true) => Check::ok("clock", "时钟", "已和 NTP 同步"),
        Some(false) => Check::warn(
            "clock",
            "时钟",
            "没有同步",
            "时钟不准时，登录 PSN 和加密连接可能失败。在网关主机上打开时间同步：",
        )
        .command("sudo timedatectl set-ntp true"),
        None => Check::ok("clock", "时钟", "读不到"),
    });

    out.push(Check::ok(
        "port",
        "监听端口",
        format!("{} TCP/UDP · 只接受局域网和 Tailscale", gw.ops.port),
    ));

    // What needs a look first; the order above within a level.
    out.sort_by_key(|c| std::cmp::Reverse(c.level));
    out
}

fn console_state(s: PowerState) -> &'static str {
    match s {
        PowerState::Ready => "ready",
        PowerState::Standby => "standby",
        PowerState::Offline => "offline",
    }
}

fn path_name(p: PathHint) -> &'static str {
    match p {
        PathHint::Lan => "lan",
        PathHint::Direct => "direct",
        PathHint::PeerRelay => "peer_relay",
        PathHint::Derp => "derp",
        PathHint::Tailscale => "tailscale",
        PathHint::Tunnel => "tunnel",
    }
}

fn history(h: &[Sample]) -> Value {
    json!({
        "t": h.iter().map(|s| ms(s.at)).collect::<Vec<_>>(),
        "on": h.iter().map(|s| u8::from(s.attached)).collect::<Vec<_>>(),
        "fps_in": h.iter().map(|s| round1(s.fps_in)).collect::<Vec<_>>(),
        "fps_out": h.iter().map(|s| round1(s.fps_out)).collect::<Vec<_>>(),
        "kbps": h.iter().map(|s| s.kbps).collect::<Vec<_>>(),
        "estimate_kbps": h.iter().map(|s| s.estimate_kbps).collect::<Vec<_>>(),
        "loss": h.iter().map(|s| round1(s.loss * 100.0)).collect::<Vec<_>>(),
        "rtt_ms": h.iter().map(|s| s.rtt_ms.map(round1)).collect::<Vec<_>>(),
        "dropped": h.iter().map(|s| s.dropped).collect::<Vec<_>>(),
    })
}

/// Everything the ops page shows, for `/api/status`. No pairing keys:
/// nothing here reads them.
pub fn status(gw: &Gateway) -> Value {
    let now = Instant::now();
    let st = gw.ops.state().clone();
    let consoles: Vec<ConsoleInfo> = gw.console_list().unwrap_or_default();
    let name_of = |mac: &str| {
        consoles
            .iter()
            .find(|c| c.mac == mac)
            .map_or_else(|| mac.to_owned(), |c| c.name.clone())
    };

    let sessions: Vec<Value> = gw
        .sessions_view()
        .iter()
        .map(|(mac, s, h)| {
            let attached = s.active(now);
            json!({
                "mac": mac,
                "console": name_of(mac),
                "device": s.device_name,
                "attached": attached,
                "started_ms": s.started.map(wall),
                "kept_since_ms": s.kept_since.map(wall),
                "kept_left_s": s.kept_since.map(|k| s.keep.saturating_sub(now.saturating_duration_since(k)).as_secs()),
                "keep_s": s.keep.as_secs(),
                "profile": s.profile.map(|p| json!({
                    "width": p.width, "height": p.height, "fps": p.fps, "kbps": p.kbps,
                    "text": events::profile(&p),
                })),
                "path": s.path.map(path_name),
                "path_text": s.path.map(events::path),
                "live": s.live.filter(|_| attached).map(|l| json!({
                    "fps_in": round1(l.fps_in),
                    "fps_out": round1(l.fps_out),
                    "kbps": l.kbps,
                    "estimate_kbps": l.estimate_kbps,
                    "loss": round1(l.loss * 100.0),
                    "rtt_ms": l.rtt_ms.map(round1),
                    "parity": round1(l.parity * 100.0),
                    "repairs": l.repairs,
                    "repairs_skipped": l.repairs_skipped,
                    "dropped": l.dropped,
                    "send_avg_ms": round1(l.send_avg_ms),
                    "send_max_ms": round1(l.send_max_ms),
                    "suggestions": l.suggestions,
                })),
                "history": history(h),
            })
        })
        .collect();

    let console_rows: Vec<Value> = consoles
        .iter()
        .map(|c| {
            let ip: Option<Ipv4Addr> = c.addr.as_deref().and_then(|a| a.parse().ok());
            json!({
                "mac": c.mac,
                "name": c.name,
                "state": console_state(c.state),
                "addr": c.addr,
                "paired": c.paired,
                "ps5": c.ps5,
                "fake": c.mac == crate::gateway::FAKE_MAC,
                "session": c.session.as_ref().map(|s| json!({
                    "device": s.device_name,
                    "attached": s.attached,
                    "kept_left_s": s.kept_left,
                })),
                "last_seen_ms": gw.directory.last_seen(&c.mac).map(wall),
                "ping_ms": ip.and_then(|ip| st.pings.get(&ip)).copied().map(round1),
            })
        })
        .collect();

    let checks: Vec<Value> = st
        .checks
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "name": c.name,
                "level": c.level.name(),
                "value": c.value,
                "advice": c.advice,
                "command": c.command,
            })
        })
        .collect();
    let count = |l: Level| st.checks.iter().filter(|c| c.level == l).count();
    let level = st.checks.iter().map(|c| c.level).max().unwrap_or(Level::Ok);

    let events: Vec<Value> = events::recent()
        .iter()
        .map(|e| {
            json!({
                "at_ms": ms(e.at),
                "level": e.level.name(),
                "console": e.mac.as_deref().map(name_of),
                "text": e.text,
                "count": e.count,
            })
        })
        .collect();

    json!({
        "gateway": {
            "name": gw.config.name,
            "id": gw.config.id,
            "version": env!("CARGO_PKG_VERSION"),
            "port": gw.ops.port,
            "data": gw.ops.data.display().to_string(),
            "config": gw.ops.config.as_ref().map(|p| p.display().to_string()),
            "lan_addr": st.lan_addr.map(|a| a.to_string()),
            "tailnet_addr": st.tailnet_addr.map(|a| a.to_string()),
            "started_ms": ms(gw.ops.started_at),
            "uptime_s": gw.ops.started.elapsed().as_secs(),
            "now_ms": ms(SystemTime::now()),
            "keep_s": gw.config.keep.as_secs(),
        },
        "health": {
            "level": level.name(),
            "ok": count(Level::Ok),
            "warn": count(Level::Warn),
            "error": count(Level::Error),
            "checked_ms": st.checked_at.map(ms),
            "every_s": CHECK_EVERY.as_secs(),
        },
        "resources": {
            "cpu": { "percent": st.cpu.map(round1), "cores": st.cores, "load": st.load.map(|l| (f64::from(l) * 100.0).round() / 100.0) },
            "memory": st.memory.map(|m| json!({ "total": m.total, "available": m.available, "gateway": st.own_memory })),
            "temperature": st.temperature.map(round1),
            "disk": st.disk.map(|(free, total)| json!({ "free": free, "total": total })),
            "net": st.net.as_ref().map(|n| json!({
                "iface": n.iface, "wireless": n.wireless, "speed": n.speed,
                "rx_kbps": n.rx_kbps, "tx_kbps": n.tx_kbps,
            })),
        },
        "sessions": sessions,
        "consoles": console_rows,
        "checks": checks,
        "events": events,
        "events_keep": events::KEEP,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_like_people_say_them() {
        assert_eq!(bytes(46 << 20), "46 MB");
        assert_eq!(bytes(2_800_000_000), "2.6 GB");
        assert_eq!(bytes(21 << 30), "21 GB");
    }

    #[test]
    fn worst_check_first() {
        let mut v = [
            Check::ok("a", "a", ""),
            Check::warn("b", "b", "", ""),
            Check::ok("c", "c", "").level(Level::Error),
        ];
        v.sort_by_key(|c| std::cmp::Reverse(c.level));
        assert_eq!(v.iter().map(|c| c.id).collect::<Vec<_>>(), ["c", "b", "a"]);
    }
}
