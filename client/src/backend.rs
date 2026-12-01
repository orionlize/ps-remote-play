// SPDX-License-Identifier: AGPL-3.0-only
//! Where the pages' data comes from. `Local` is this computer: the pairings
//! saved next to `probe`'s (`~/.config/ps-streaming/hosts`), discovery and
//! wakeup on the home network, the home gateway's control connection,
//! `tailscale status`, and checks of the machine itself. The tests swap in
//! a fake.
//!
//! Every call blocks (discovery listens for two seconds, a wakeup waits up
//! to 30), so the app runs them on the background executor.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use chiaki::Log;
use chiaki::discovery::HostState;
use chiaki::regist::{self, RegistError, RegistRequest};
use consoles::store;
use gwproto::api::{self, ConsoleInfo, ErrorCode, Request, Response};

use crate::model::*;
use crate::stream::{self, Device, LiveStream, Reach, Stream, StreamRequest};

pub trait Backend: Send + Sync + 'static {
    /// The consoles paired from this computer.
    fn registered(&self) -> Result<Vec<Registered>>;
    /// This computer's pairing with a console, keys and all: only to hand
    /// to the gateway (`gw_import`).
    fn pairing(&self, mac: &str) -> Result<api::Pairing>;
    /// Deletes a pairing.
    fn forget(&self, mac: &str) -> Result<()>;
    /// Remembers the console user's login passcode with its pairing, or
    /// forgets it (`None`).
    fn remember_login_pin(&self, mac: &str, pin: Option<&str>) -> Result<()>;
    /// The consoles that answer on the home network, paired or not.
    fn discover(&self, registered: &[Registered]) -> Result<Vec<Found>>;
    fn register(&self, addr: &str, account: [u8; 8], pin: u32) -> Result<Registered, PairError>;
    /// Whose PSN sign-in `code` is (from the address Sony's page ends on).
    fn psn_account(&self, code: &str) -> Result<psn::Account, psn::Error>;
    /// Wakes the console and waits until it is ready, or `WAKE_TIMEOUT`.
    fn wake(&self, mac: &str, addr: &str, cancel: &AtomicBool) -> Result<(), WakeError>;
    fn tailscale(&self) -> TailscaleStatus;
    fn environment(&self) -> Environment;
    /// Logs in to a paired console, or asks the gateway in `req.via` for
    /// it, and starts streaming; the rest arrives as the stream's events.
    /// Another device's console fails with `stream::InUse`.
    fn start_stream(&self, req: StreamRequest) -> Result<Box<dyn Stream>>;

    /// The gateway this computer uses, as saved; None: none.
    fn saved_gateway(&self) -> Option<String>;
    /// Remembers the gateway, or that there is none.
    fn save_gateway(&self, addr: Option<&str>) -> Result<()>;
    /// (gateway id, MAC): pairings deleted on a gateway from here, which
    /// this computer's own isn't handed back to on its own.
    fn sync_skipped(&self) -> Vec<(String, String)>;
    fn save_sync_skipped(&self, skipped: &[(String, String)]) -> Result<()>;
    /// Asks the gateway at `addr` who it is, and how we reach it.
    fn gateway_hello(&self, addr: &str) -> Result<Gateway>;
    /// One request to the gateway at `addr`. Its refusals come back as
    /// `Response::Error`; `gw_*` below turn them into errors.
    fn gateway_call(&self, addr: &str, req: &Request, timeout: Duration) -> Result<Response>;
    /// This computer, as gateways know it (takeover is by device).
    fn device_id(&self) -> String;
}

pub const WAKE_TIMEOUT: Duration = Duration::from_secs(30);
const DISCOVER_FOR: Duration = Duration::from_secs(2);
const REGIST_TIMEOUT: Duration = Duration::from_secs(10);
/// A gateway answers at once, but over DERP that can take a while.
const GATEWAY_TIMEOUT: Duration = Duration::from_secs(5);
/// The gateway waits for the console: a wakeup up to 30 s, pairing 10.
const GATEWAY_WAKE_TIMEOUT: Duration = Duration::from_secs(40);
const GATEWAY_PAIR_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Local {
    log: Arc<Log>,
    device: Device,
}

impl Local {
    pub fn new() -> Local {
        if let Err(e) = chiaki::init() {
            log::error!("chiaki init: {e}");
        }
        Local {
            log: Arc::new(Log::new()),
            device: Device {
                id: device_id(),
                name: hostname(),
            },
        }
    }
}

/// `~/.config/ps-streaming`, where `probe` keeps its pairings too.
/// In the config directory: `Backend::sync_skipped`, a line each.
const SYNC_SKIPPED: &str = "gateway-sync-skipped";

fn config_dir() -> Result<PathBuf> {
    let hosts = store::dir()?;
    Ok(hosts.parent().map(Path::to_path_buf).unwrap_or(hosts))
}

/// A random ID made on first use and kept in the config directory.
fn device_id() -> String {
    let path = config_dir().map(|d| d.join("device-id"));
    if let Ok(p) = &path
        && let Ok(text) = std::fs::read_to_string(p)
        && text.trim().len() == 32
    {
        return text.trim().to_owned();
    }
    let mut bytes = [0u8; 16];
    if let Err(e) = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes)) {
        log::warn!("no randomness for the device ID: {e}");
        bytes[..8].copy_from_slice(&(std::process::id() as u64 ^ 0x5053_3553).to_le_bytes());
    }
    let id = api::hex(&bytes);
    let saved = path.and_then(|p| {
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Ok(std::fs::write(&p, format!("{id}\n"))?)
    });
    if let Err(e) = saved {
        log::warn!("can't keep the device ID: {e:#}");
    }
    id
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_owned())
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "Linux".into())
}

fn registered_from(saved: &store::Saved) -> Registered {
    Registered {
        mac: saved.host.mac_hex(),
        name: saved.host.server_nickname.clone(),
        addr: saved.addr.clone(),
        login_pin: saved.login_pin.clone(),
    }
}

impl Backend for Local {
    fn registered(&self) -> Result<Vec<Registered>> {
        Ok(store::list()?.iter().map(registered_from).collect())
    }

    fn pairing(&self, mac: &str) -> Result<api::Pairing> {
        Ok(store::load(mac)?.to_wire())
    }

    fn forget(&self, mac: &str) -> Result<()> {
        store::forget(mac).map(|_| ())
    }

    fn remember_login_pin(&self, mac: &str, pin: Option<&str>) -> Result<()> {
        store::set_login_pin(mac, pin)
    }

    fn start_stream(&self, req: StreamRequest) -> Result<Box<dyn Stream>> {
        if let Some(via) = &req.via {
            let addr = api::resolve(&via.gateway).with_context(|| format!("找不到网关 {}", via.gateway))?;
            let reach = reach(&addr.ip().to_string());
            let stream = LiveStream::through_gateway(req, addr, reach, &self.device, self.log.clone())?;
            return Ok(Box::new(stream));
        }
        let reach = reach(&req.addr);
        Ok(Box::new(LiveStream::start(req, reach, self.log.clone())?))
    }

    fn saved_gateway(&self) -> Option<String> {
        let text = std::fs::read_to_string(config_dir().ok()?.join("gateway")).ok()?;
        Some(text.trim().to_owned()).filter(|t| !t.is_empty())
    }

    fn save_gateway(&self, addr: Option<&str>) -> Result<()> {
        let path = config_dir()?.join("gateway");
        match addr {
            Some(a) => {
                std::fs::create_dir_all(config_dir()?)?;
                std::fs::write(&path, format!("{a}\n")).with_context(|| format!("writing {}", path.display()))
            }
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            },
        }
    }

    fn sync_skipped(&self) -> Vec<(String, String)> {
        let Ok(text) = config_dir().and_then(|d| Ok(std::fs::read_to_string(d.join(SYNC_SKIPPED))?)) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(id, mac)| (id.to_owned(), mac.trim().to_owned()))
            .collect()
    }

    fn save_sync_skipped(&self, skipped: &[(String, String)]) -> Result<()> {
        let dir = config_dir()?;
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(SYNC_SKIPPED);
        let text: String = skipped.iter().map(|(id, mac)| format!("{id} {mac}\n")).collect();
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
    }

    fn gateway_hello(&self, addr: &str) -> Result<Gateway> {
        let sock = api::resolve(addr.trim()).with_context(|| format!("找不到 {addr}"))?;
        let asked = Instant::now();
        let answer = api::call(sock, &Request::Hello, GATEWAY_TIMEOUT)
            .with_context(|| format!("{sock} 上没有网关在应答"))?;
        // A connection and a request: two round trips.
        let rtt_ms = (asked.elapsed().as_millis() / 2) as u32;
        let Response::Hello { name, version, id } = answer else {
            bail!("{sock} 的回答不像网关：{answer:?}");
        };
        let path = reach(&sock.ip().to_string()).path.into();
        Ok(Gateway {
            name,
            address: addr.trim().to_owned(),
            version,
            id,
            path,
            rtt_ms: Some(rtt_ms),
        })
    }

    fn gateway_call(&self, addr: &str, req: &Request, timeout: Duration) -> Result<Response> {
        let sock = api::resolve(addr).with_context(|| format!("找不到网关 {addr}"))?;
        api::call(sock, req, timeout).with_context(|| format!("网关 {addr} 没有应答"))
    }

    fn device_id(&self) -> String {
        self.device.id.clone()
    }

    fn discover(&self, registered: &[Registered]) -> Result<Vec<Found>> {
        let found = |h: &chiaki::discovery::Host| {
            let addr = h.addr.clone()?;
            (h.ps5 && h.state != HostState::Unknown).then(|| Found {
                mac: h.id.as_deref().and_then(|id| store::normalize_mac(id).ok()),
                name: h.name.clone().unwrap_or_else(|| "PS5".into()),
                addr,
                ready: h.state == HostState::Ready,
            })
        };
        let mut all: Vec<Found> = consoles::discover(DISCOVER_FOR, &self.log)?
            .iter()
            .filter_map(found)
            .collect();
        // A paired console on another subnet doesn't hear the broadcast, so
        // ask the address it was paired at.
        let missing: Vec<&str> = registered
            .iter()
            .filter(|r| !all.iter().any(|f| f.mac.as_deref() == Some(r.mac.as_str())))
            .filter_map(|r| r.addr.as_deref())
            .collect();
        let direct: Vec<Found> = std::thread::scope(|s| {
            let asks: Vec<_> = missing
                .iter()
                .map(|addr| {
                    s.spawn(|| {
                        let ip = consoles::ipv4_of(addr).ok()?;
                        consoles::discover_one(ip, Duration::from_millis(1500), &self.log)
                            .ok()
                            .flatten()
                    })
                })
                .collect();
            asks.into_iter()
                .filter_map(|a| a.join().ok().flatten())
                .filter_map(|h| found(&h))
                .collect()
        });
        for f in direct {
            if !all.iter().any(|a| a.mac.is_some() && a.mac == f.mac) {
                all.push(f);
            }
        }
        Ok(all)
    }

    fn register(&self, addr: &str, account: [u8; 8], pin: u32) -> Result<Registered, PairError> {
        let request = RegistRequest {
            host: addr.to_owned(),
            ps5: true,
            psn_account_id: account,
            pin,
        };
        let host = match regist::register(&request, self.log.clone(), REGIST_TIMEOUT) {
            Ok(host) => host,
            Err(RegistError::Failed) => return Err(PairError::Rejected),
            Err(RegistError::TimedOut) => return Err(PairError::NoAnswer),
            Err(e) => return Err(PairError::Other(e.to_string())),
        };
        let path = store::save(&host, addr).map_err(|e| PairError::Other(format!("{e:#}")))?;
        let saved = store::Saved {
            host,
            addr: Some(addr.to_owned()),
            login_pin: None,
            path,
        };
        Ok(registered_from(&saved))
    }

    fn psn_account(&self, code: &str) -> Result<psn::Account, psn::Error> {
        psn::account(code)
    }

    fn wake(&self, mac: &str, addr: &str, cancel: &AtomicBool) -> Result<(), WakeError> {
        let saved = store::load(mac).map_err(|e| WakeError::Other(format!("{e:#}")))?;
        consoles::wake(&saved.host, addr, &self.log, WAKE_TIMEOUT, |_, _| {
            !cancel.load(Ordering::Relaxed)
        })
        .map(|_| ())
        .map_err(|e| {
            if e.is::<consoles::NotReady>() {
                WakeError::NotReady
            } else if e.is::<consoles::Canceled>() {
                WakeError::Canceled
            } else {
                WakeError::Other(format!("{e:#}"))
            }
        })
    }

    fn tailscale(&self) -> TailscaleStatus {
        tailscale_status()
    }

    fn environment(&self) -> Environment {
        let tailscale = tailscale_status();
        let mut checks = vec![lan_check(), tailscale_check(&tailscale.tailscale)];
        let (wifi, powersave) = wifi_check();
        checks.push(wifi);
        checks.push(gpu_check());
        checks.push(realtime_check());
        let controller = controller();
        checks.push(match &controller {
            Some(c) => Check::ok("手柄", c.clone(), c.clone()),
            None => Check::info(
                "手柄",
                "没检测到 PlayStation 手柄（USB 或蓝牙连上后点重新检查）",
                "没检测到",
            ),
        });
        Environment {
            checks,
            powersave,
            controller,
        }
    }
}

// --- The way to the console -----------------------------------------------

/// How packets go to the console: the interface the kernel routes them out
/// of (a console at home keeps its LAN address when we reach it through a
/// Tailscale subnet router), and over Tailscale which leg it takes.
fn reach(addr: &str) -> Reach {
    let route = match consoles::route::to(addr) {
        Ok(r) => r,
        Err(e) => {
            log::warn!("can't tell the way to {addr}: {e}");
            return Reach {
                path: stream::Path::Lan,
                mtu: None,
            };
        }
    };
    let path = match route.via {
        consoles::route::Via::Lan => stream::Path::Lan,
        consoles::route::Via::Tunnel => stream::Path::Tunnel,
        consoles::route::Via::Tailscale => {
            let status = Command::new("tailscale").args(["status", "--json"]).output();
            let json = status
                .ok()
                .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok());
            match (json, addr.parse()) {
                (Some(json), Ok(ip)) => tailscale_leg(&json, ip),
                _ => stream::Path::Tailscale,
            }
        }
    };
    log::info!("the way to {addr}: {} out of {} (MTU {:?})", path.label(), route.iface, route.mtu);
    Reach {
        path,
        mtu: route.chiaki_mtu(),
    }
}

/// The leg `tailscale status --json` reports to the peer that carries `ip`:
/// the one with the most specific of its own addresses and subnet routes.
pub fn tailscale_leg(json: &serde_json::Value, ip: std::net::Ipv4Addr) -> stream::Path {
    let Some(peers) = json["Peer"].as_object() else {
        return stream::Path::Tailscale;
    };
    let prefix = |p: &serde_json::Value| {
        ["TailscaleIPs", "AllowedIPs", "PrimaryRoutes"]
            .iter()
            .filter_map(|k| p[*k].as_array())
            .flatten()
            .filter_map(|v| v.as_str())
            .filter_map(|cidr| cidr_prefix(cidr, ip))
            .max()
    };
    let Some(peer) = peers
        .values()
        .filter_map(|p| prefix(p).map(|len| (len, p)))
        .max_by_key(|(len, _)| *len)
        .map(|(_, p)| p)
    else {
        return stream::Path::Tailscale;
    };
    let set = |k: &str| peer[k].as_str().is_some_and(|v| !v.is_empty());
    if set("CurAddr") {
        stream::Path::TsDirect
    } else if set("PeerRelay") {
        stream::Path::TsPeerRelay
    } else if set("Relay") {
        stream::Path::TsDerp
    } else {
        stream::Path::Tailscale
    }
}

/// The prefix length of `cidr` ("192.168.3.0/24", or a bare address) if it
/// holds `ip`.
fn cidr_prefix(cidr: &str, ip: std::net::Ipv4Addr) -> Option<u32> {
    let (net, len) = match cidr.split_once('/') {
        Some((net, len)) => (net, len.parse::<u32>().ok()?),
        None => (cidr, 32),
    };
    let net: std::net::Ipv4Addr = net.parse().ok()?;
    if len > 32 {
        return None;
    }
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    (u32::from(net) & mask == u32::from(ip) & mask).then_some(len)
}

// --- Tailscale -----------------------------------------------------------

fn tailscale_status() -> TailscaleStatus {
    let output = match Command::new("tailscale").args(["status", "--json"]).output() {
        Ok(o) => o,
        Err(_) => {
            return TailscaleStatus {
                tailscale: Tailscale::NotInstalled,
                devices: Vec::new(),
            };
        }
    };
    let stopped = TailscaleStatus {
        tailscale: Tailscale::NotRunning,
        devices: Vec::new(),
    };
    // It exits non-zero when stopped but still prints the JSON.
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return stopped;
    };
    parse_tailscale(&json).unwrap_or(stopped)
}

/// `tailscale status --json`: running, this device's name, and its peers.
pub fn parse_tailscale(json: &serde_json::Value) -> Option<TailscaleStatus> {
    if json["BackendState"].as_str() != Some("Running") {
        return None;
    }
    let str_of = |v: &serde_json::Value, key: &str| v[key].as_str().unwrap_or("").to_owned();
    let device = str_of(&json["Self"], "HostName");
    let mut devices: Vec<TsDevice> = json["Peer"]
        .as_object()
        .map(|peers| {
            peers
                .values()
                .map(|p| {
                    let os = str_of(p, "OS").to_ascii_lowercase();
                    TsDevice {
                        name: str_of(p, "HostName"),
                        magic_dns: str_of(p, "DNSName").trim_end_matches('.').to_owned(),
                        ip: p["TailscaleIPs"][0].as_str().unwrap_or("").to_owned(),
                        kind: match os.as_str() {
                            "ios" | "android" => DeviceKind::Phone,
                            "linux" | "freebsd" | "openbsd" => DeviceKind::Server,
                            _ => DeviceKind::Computer,
                        },
                        status: if p["Online"].as_bool() == Some(true) {
                            DeviceStatus::Online
                        } else {
                            DeviceStatus::Offline
                        },
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    // Online first, then by name.
    devices.sort_by(|a, b| {
        (a.status == DeviceStatus::Offline, &a.name).cmp(&(b.status == DeviceStatus::Offline, &b.name))
    });
    Some(TailscaleStatus {
        tailscale: Tailscale::Running { device },
        devices,
    })
}

fn tailscale_check(tailscale: &Tailscale) -> Check {
    match tailscale {
        Tailscale::Running { device } => Check::ok(
            "Tailscale",
            format!("已连接 · 本机设备名 {device}"),
            "已连接",
        ),
        Tailscale::NotRunning => Check::info(
            "Tailscale",
            "装了，没在运行。在外面连家里的网关要用；在家可以不开",
            "没在运行",
        ),
        Tailscale::NotInstalled => Check::info(
            "Tailscale",
            "没装。在外面连家里的网关要用；在家可以不装",
            "没装",
        ),
    }
}

// --- This machine --------------------------------------------------------

fn lan_check() -> Check {
    match consoles::netif::broadcast_interfaces() {
        Ok(ifs) if !ifs.is_empty() => {
            let list: Vec<String> = ifs.iter().map(|i| format!("{} {}", i.name, i.addr)).collect();
            Check::ok(
                "局域网",
                format!("在 {} 上找 PS5", list.join("、")),
                format!("{} 个网卡", ifs.len()),
            )
        }
        Ok(_) => Check::warn(
            "局域网",
            "没有接入局域网的网卡，找不到家里的 PS5",
            "没有网卡",
        ),
        Err(e) => Check::info("局域网", format!("读不到网卡列表：{e}"), "读不到"),
    }
}

/// Wi-Fi power saving on any wireless interface that is up.
fn wifi_check() -> (Check, Option<Powersave>) {
    let wireless: Vec<String> = std::fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("wireless").is_dir())
        .filter(|e| {
            std::fs::read_to_string(e.path().join("operstate")).is_ok_and(|s| s.trim() == "up")
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    if wireless.is_empty() {
        return (
            Check::ok("Wi-Fi 省电", "没在用 Wi-Fi", "没在用 Wi-Fi"),
            None,
        );
    }
    let mut unknown = Vec::new();
    for iface in &wireless {
        let out = Command::new("iw").args(["dev", iface, "get", "power_save"]).output();
        match out.ok().filter(|o| o.status.success()) {
            Some(o) => {
                let text = String::from_utf8_lossy(&o.stdout).to_ascii_lowercase();
                if text.contains(": on") {
                    let p = Powersave {
                        iface: iface.clone(),
                        connection: nm_connection(iface),
                    };
                    let check = Check::warn(
                        "Wi-Fi 省电",
                        format!("已开启（{iface}）"),
                        "已开启",
                    );
                    return (check, Some(p));
                }
            }
            None => unknown.push(iface.clone()),
        }
    }
    if unknown.is_empty() {
        let check = Check::ok(
            "Wi-Fi 省电",
            format!("已关闭（{}）", wireless.join("、")),
            "已关闭",
        );
        (check, None)
    } else {
        let check = Check::info(
            "Wi-Fi 省电",
            format!("查不到 {} 的省电模式：要装 iw", unknown.join("、")),
            "查不到",
        );
        (check, None)
    }
}

/// NetworkManager's active connection on `iface`, for the fix command.
fn nm_connection(iface: &str) -> Option<String> {
    let out = Command::new("nmcli")
        .args(["-t", "-f", "NAME,DEVICE", "connection", "show", "--active"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| {
        // Terse output escapes ':' in names as "\:"; device names have none.
        let (name, dev) = l.rsplit_once(':')?;
        (dev == iface).then(|| name.replace("\\:", ":"))
    })
}

fn gpu_check() -> Check {
    // Render nodes are the GPUs; display-only controllers have none.
    let drivers_of = |prefix: &str| {
        let mut drivers: Vec<String> = std::fs::read_dir("/sys/class/drm")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with(prefix) && !name.contains('-')
            })
            .filter_map(|e| std::fs::read_link(e.path().join("device/driver")).ok())
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        drivers.sort();
        drivers.dedup();
        drivers
    };
    let mut drivers = drivers_of("renderD");
    if drivers.is_empty() {
        drivers = drivers_of("card");
    }
    let icds = vulkan_icds();
    let gpu = if drivers.is_empty() {
        "没找到显卡".to_owned()
    } else {
        format!("显卡驱动 {}", drivers.join("、"))
    };
    if icds.is_empty() {
        let text = format!("{gpu} · 没找到 Vulkan 驱动，补帧用不了");
        Check::warn("显卡", text.clone(), text)
    } else {
        let text = format!("{gpu} · Vulkan 驱动 {}", icds.join("、"));
        Check::ok("显卡", text.clone(), text)
    }
}

/// Installed Vulkan drivers, by manifest name ("radeon", "asahi").
fn vulkan_icds() -> Vec<String> {
    let mut names = Vec::new();
    for var in ["VK_DRIVER_FILES", "VK_ICD_FILENAMES"] {
        if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            for p in std::env::split_paths(&v) {
                names.push(icd_name(&p));
            }
        }
    }
    for dir in [
        "/usr/share/vulkan/icd.d",
        "/usr/local/share/vulkan/icd.d",
        "/etc/vulkan/icd.d",
    ] {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == "json") {
                names.push(icd_name(&e.path()));
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

/// "asahi_icd.aarch64.json" → "asahi".
fn icd_name(path: &Path) -> String {
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    let stem = file.split('.').next().unwrap_or(&file);
    stem.trim_end_matches("_icd").to_owned()
}

fn realtime_check() -> Check {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes into the struct we own.
    let rtprio = if unsafe { libc::getrlimit(libc::RLIMIT_RTPRIO, &mut limit) } == 0 {
        limit.rlim_cur
    } else {
        0
    };
    let rtkit = [
        "/usr/share/dbus-1/system-services/org.freedesktop.RealtimeKit1.service",
        "/usr/local/share/dbus-1/system-services/org.freedesktop.RealtimeKit1.service",
    ]
    .iter()
    .any(|p| Path::new(p).exists());
    if rtprio > 0 {
        let text = format!("可以直接拿实时优先级（RLIMIT_RTPRIO {rtprio}）");
        Check::ok("实时调度", text.clone(), text)
    } else if rtkit {
        let text = "rtkit 已安装，收包和上屏线程可以申请实时优先级";
        Check::ok("实时调度", text, text)
    } else {
        let text = "拿不到实时优先级：没装 rtkit，RLIMIT_RTPRIO 是 0。机器忙时收包和上屏可能被抢占";
        Check::warn("实时调度", text, text)
    }
}

/// The first PlayStation controller in /proc/bus/input/devices.
fn controller() -> Option<String> {
    let text = std::fs::read_to_string("/proc/bus/input/devices").ok()?;
    parse_controller(&text)
}

/// "DualSense · USB" from the kernel's input device list.
pub fn parse_controller(text: &str) -> Option<String> {
    for block in text.split("\n\n") {
        let Some(id) = block.lines().find_map(|l| l.strip_prefix("I: ")) else {
            continue;
        };
        let field = |key: &str| {
            id.split_whitespace()
                .find_map(|kv| kv.strip_prefix(key))
                .unwrap_or("")
                .to_ascii_lowercase()
        };
        if field("Vendor=") != "054c" {
            continue;
        }
        let name = block
            .lines()
            .find_map(|l| l.strip_prefix("N: Name="))
            .unwrap_or("")
            .trim_matches('"');
        // The pad also shows up as its touchpad and motion sensors.
        if name.contains("Touchpad") || name.contains("Motion") {
            continue;
        }
        let model = match field("Product=").as_str() {
            "0ce6" => "DualSense".to_owned(),
            "0df2" => "DualSense Edge".to_owned(),
            "05c4" | "09cc" | "0ba0" => "DualShock 4".to_owned(),
            _ => name.trim_start_matches("Sony Interactive Entertainment ").to_owned(),
        };
        let bus = match field("Bus=").as_str() {
            "0003" => " · USB",
            "0005" => " · 蓝牙",
            _ => "",
        };
        return Some(format!("{model}{bus}"));
    }
    None
}

impl Check {
    fn new(name: &'static str, state: CheckState, detail: impl Into<String>, public: impl Into<String>) -> Check {
        Check {
            name,
            state,
            detail: detail.into(),
            public: public.into(),
        }
    }

    pub fn ok(name: &'static str, detail: impl Into<String>, public: impl Into<String>) -> Check {
        Check::new(name, CheckState::Ok, detail, public)
    }

    pub fn warn(name: &'static str, detail: impl Into<String>, public: impl Into<String>) -> Check {
        Check::new(name, CheckState::Warn, detail, public)
    }

    pub fn info(name: &'static str, detail: impl Into<String>, public: impl Into<String>) -> Check {
        Check::new(name, CheckState::Info, detail, public)
    }
}

// --- Through the gateway ----------------------------------------------------

/// What a refusal says, as a plain error.
fn refusal(answer: Response) -> anyhow::Error {
    match answer {
        Response::Error { code, message, .. } => anyhow::anyhow!(stream::refused(code, &message)),
        other => anyhow::anyhow!("网关的回答出乎意料：{other:?}"),
    }
}

/// The consoles the gateway knows, with their sessions.
pub fn gw_consoles(b: &dyn Backend, gateway: &str) -> Result<Vec<ConsoleInfo>> {
    match b.gateway_call(gateway, &Request::Consoles, GATEWAY_TIMEOUT)? {
        Response::Consoles { consoles } => Ok(consoles),
        other => Err(refusal(other)),
    }
}

/// Has the gateway wake a console and wait until it's ready. The gateway
/// can't be stopped; `cancel` only drops the answer.
pub fn gw_wake(b: &dyn Backend, gateway: &str, mac: &str, cancel: &AtomicBool) -> Result<(), WakeError> {
    let answer = b
        .gateway_call(gateway, &Request::Wake { mac: mac.into() }, GATEWAY_WAKE_TIMEOUT)
        .map_err(|e| WakeError::Other(format!("{e:#}")));
    if cancel.load(Ordering::Relaxed) {
        return Err(WakeError::Canceled);
    }
    match answer? {
        Response::Woke { .. } => Ok(()),
        Response::Error {
            code: ErrorCode::NotReady,
            ..
        } => Err(WakeError::NotReady),
        other => Err(WakeError::Other(refusal(other).to_string())),
    }
}

/// Pairs the gateway with the console at `addr` (its LAN address).
pub fn gw_register(b: &dyn Backend, gateway: &str, addr: &str, account: [u8; 8], pin: u32) -> Result<Registered, PairError> {
    let req = Request::Register {
        addr: addr.into(),
        // The numeric form: the same 8 bytes, little-endian.
        account_id: u64::from_le_bytes(account).to_string(),
        pin: format!("{pin:08}"),
    };
    match b.gateway_call(gateway, &req, GATEWAY_PAIR_TIMEOUT) {
        Ok(Response::Registered { mac, name }) => Ok(Registered {
            mac,
            name,
            addr: Some(addr.into()),
            login_pin: None,
        }),
        Ok(Response::Error {
            code: ErrorCode::Rejected,
            ..
        }) => Err(PairError::Rejected),
        Ok(Response::Error {
            code: ErrorCode::NoAnswer,
            ..
        }) => Err(PairError::NoAnswer),
        Ok(other) => Err(PairError::Other(refusal(other).to_string())),
        Err(e) => Err(PairError::Other(format!("{e:#}"))),
    }
}

/// Hands this computer's pairing with `mac` to the gateway (FR-CON-09),
/// unless the gateway has one of its own: then None, and it keeps that.
pub fn gw_import(b: &dyn Backend, gateway: &str, mac: &str) -> Result<Option<Registered>> {
    let pairing = b.pairing(mac).context("读不出这台电脑上的配对")?;
    let addr = pairing.addr.clone();
    let req = Request::Import {
        pairing,
        replace: false,
    };
    match b.gateway_call(gateway, &req, GATEWAY_TIMEOUT)? {
        Response::Registered { mac, name } => Ok(Some(Registered {
            mac,
            name,
            addr,
            // The gateway keeps it and gives it when asked.
            login_pin: None,
        })),
        Response::Error {
            code: ErrorCode::AlreadyPaired,
            ..
        } => Ok(None),
        other => Err(refusal(other)),
    }
}

/// Forget, End, LoginPin: done or why not.
pub fn gw_ok(b: &dyn Backend, gateway: &str, req: &Request) -> Result<()> {
    match b.gateway_call(gateway, req, GATEWAY_TIMEOUT)? {
        Response::Ok => Ok(()),
        other => Err(refusal(other)),
    }
}

/// Reads the registrations, logging rather than failing: a broken file
/// shouldn't empty the hosts page.
pub fn registered_or_log(backend: &dyn Backend) -> Vec<Registered> {
    backend
        .registered()
        .context("reading registrations")
        .unwrap_or_else(|e| {
            log::warn!("{e:#}");
            Vec::new()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controllers() {
        let text = "\
I: Bus=0003 Vendor=054c Product=0ce6 Version=8111
N: Name=\"Sony Interactive Entertainment DualSense Wireless Controller Touchpad\"

I: Bus=0003 Vendor=054c Product=0ce6 Version=8111
N: Name=\"Sony Interactive Entertainment DualSense Wireless Controller\"
";
        assert_eq!(parse_controller(text).as_deref(), Some("DualSense · USB"));
        let bt = "I: Bus=0005 Vendor=054c Product=09cc Version=8100\nN: Name=\"Wireless Controller\"\n";
        assert_eq!(parse_controller(bt).as_deref(), Some("DualShock 4 · 蓝牙"));
        let other = "I: Bus=0003 Vendor=045e Product=028e Version=0110\nN: Name=\"Xbox\"\n";
        assert_eq!(parse_controller(other), None);
    }

    #[test]
    fn tailscale_json() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"BackendState":"Running","Self":{"HostName":"laptop"},
                "Peer":{"k1":{"HostName":"phone","DNSName":"phone.tail1.ts.net.","OS":"android",
                              "TailscaleIPs":["100.70.3.9","fd7a::1"],"Online":false},
                        "k2":{"HostName":"nas","DNSName":"nas.tail1.ts.net.","OS":"linux",
                              "TailscaleIPs":["100.88.12.40"],"Online":true}}}"#,
        )
        .unwrap();
        let s = parse_tailscale(&json).unwrap();
        assert!(matches!(s.tailscale, Tailscale::Running { ref device } if device == "laptop"));
        let names: Vec<&str> = s.devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["nas", "phone"], "online first");
        assert_eq!(s.devices[0].magic_dns, "nas.tail1.ts.net");
        assert_eq!(s.devices[1].kind, DeviceKind::Phone);
        let stopped: serde_json::Value = serde_json::from_str(r#"{"BackendState":"Stopped"}"#).unwrap();
        assert!(parse_tailscale(&stopped).is_none());
    }

    #[test]
    fn the_leg_to_a_console_behind_a_subnet_router() {
        let json = |pi: &str| -> serde_json::Value {
            serde_json::from_str(&format!(
                r#"{{"Peer":{{
                    "k1":{{"HostName":"exit","TailscaleIPs":["100.70.3.9"],
                           "AllowedIPs":["100.70.3.9/32","0.0.0.0/0"],"CurAddr":"1.2.3.4:41641"}},
                    "k2":{{"HostName":"pi","TailscaleIPs":["100.85.155.69"],
                           "AllowedIPs":["100.85.155.69/32","192.168.3.0/24"],{pi}}}}}}}"#
            ))
            .unwrap()
        };
        let ps5: std::net::Ipv4Addr = "192.168.3.29".parse().unwrap();
        let leg = |pi| tailscale_leg(&json(pi), ps5);
        // The subnet route beats the exit node's default route.
        assert_eq!(leg(r#""CurAddr":"","Relay":"aliyun","PeerRelay":"""#), stream::Path::TsDerp);
        assert_eq!(leg(r#""CurAddr":"","Relay":"aliyun","PeerRelay":"100.64.0.7:40000""#), stream::Path::TsPeerRelay);
        assert_eq!(leg(r#""CurAddr":"[2408::1]:41641","Relay":"aliyun""#), stream::Path::TsDirect);
        assert_eq!(leg(r#""CurAddr":"""#), stream::Path::Tailscale);
        // Nobody routes it.
        let none: serde_json::Value = serde_json::from_str(r#"{"Peer":{}}"#).unwrap();
        assert_eq!(tailscale_leg(&none, ps5), stream::Path::Tailscale);
        assert_eq!(cidr_prefix("0.0.0.0/0", ps5), Some(0));
        assert_eq!(cidr_prefix("192.168.4.0/24", ps5), None);
        assert_eq!(cidr_prefix("192.168.3.29", ps5), Some(32));
    }

    #[test]
    fn icd_names() {
        assert_eq!(icd_name(Path::new("/x/asahi_icd.aarch64.json")), "asahi");
        assert_eq!(icd_name(Path::new("radeon_icd.x86_64.json")), "radeon");
        assert_eq!(icd_name(Path::new("nvidia_icd.json")), "nvidia");
    }
}
