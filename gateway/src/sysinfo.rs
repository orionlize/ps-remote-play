// SPDX-License-Identifier: AGPL-3.0-only
//! The host the gateway runs on, as Linux tells it: /proc, /sys and a few
//! system calls. Everything is best effort: a reading that isn't there is
//! None, and the ops page says so.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::FromRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

/// Jiffies since boot, all CPUs together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CpuTimes {
    pub busy: u64,
    pub total: u64,
}

impl CpuTimes {
    /// Percent busy between `self` (earlier) and `later`.
    pub fn busy_since(self, later: CpuTimes) -> Option<f32> {
        let total = later.total.checked_sub(self.total)?;
        let busy = later.busy.checked_sub(self.busy)?;
        (total > 0).then(|| (busy as f64 * 100.0 / total as f64) as f32)
    }
}

/// The first line of /proc/stat, and how many CPUs it lists.
pub fn parse_cpu(stat: &str) -> Option<(CpuTimes, usize)> {
    let mut lines = stat.lines();
    let first = lines.next()?;
    let mut fields = first.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let v: Vec<u64> = fields.filter_map(|f| f.parse().ok()).collect();
    if v.len() < 4 {
        return None;
    }
    // user nice system idle iowait irq softirq steal (guest is in user).
    let idle = v[3] + v.get(4).copied().unwrap_or(0);
    let total: u64 = v.iter().take(8).sum();
    let cores = lines
        .take_while(|l| l.starts_with("cpu"))
        .filter(|l| l.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
        .count();
    Some((
        CpuTimes {
            busy: total.saturating_sub(idle),
            total,
        },
        cores.max(1),
    ))
}

pub fn parse_loadavg(s: &str) -> Option<f32> {
    s.split_whitespace().next()?.parse().ok()
}

/// Bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub total: u64,
    pub available: u64,
}

pub fn parse_meminfo(s: &str) -> Option<Memory> {
    let field = |name: &str| {
        s.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .map(|kb| kb * 1024)
    };
    Some(Memory {
        total: field("MemTotal")?,
        available: field("MemAvailable").or_else(|| field("MemFree"))?,
    })
}

/// The process's resident memory in bytes, from /proc/self/status.
pub fn parse_vmrss(s: &str) -> Option<u64> {
    s.lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        .map(|kb| kb * 1024)
}

/// Bytes received and sent on `iface`, from /proc/net/dev.
pub fn parse_net_dev(s: &str, iface: &str) -> Option<(u64, u64)> {
    s.lines().find_map(|l| {
        let (name, rest) = l.split_once(':')?;
        if name.trim() != iface {
            return None;
        }
        let v: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|f| f.parse().ok())
            .collect();
        Some((*v.first()?, *v.get(8)?))
    })
}

/// The interface of the default route with the lowest metric, from
/// /proc/net/route.
pub fn parse_default_route(s: &str) -> Option<String> {
    s.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (iface, dest, flags, metric) = (f.first()?, f.get(1)?, f.get(3)?, f.get(6)?);
            let up = u32::from_str_radix(flags, 16).ok()? & 1 != 0;
            (*dest == "00000000" && up)
                .then(|| (metric.parse::<u32>().unwrap_or(u32::MAX), iface.to_string()))
        })
        .min()
        .map(|(_, iface)| iface)
}

/// UDP datagrams the kernel dropped for want of receive buffer, IPv4 and
/// IPv6 together (/proc/net/snmp and /proc/net/snmp6).
pub fn parse_udp_rcvbuf_errors(snmp: &str, snmp6: &str) -> u64 {
    let mut lines = snmp.lines().filter(|l| l.starts_with("Udp:"));
    let v4 = match (lines.next(), lines.next()) {
        (Some(names), Some(values)) => names
            .split_whitespace()
            .zip(values.split_whitespace())
            .find(|(n, _)| *n == "RcvbufErrors")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0),
        _ => 0,
    };
    let v6 = snmp6
        .lines()
        .find_map(|l| l.strip_prefix("Udp6RcvbufErrors"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    v4 + v6
}

fn read(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok()
}

pub fn cpu() -> Option<(CpuTimes, usize)> {
    parse_cpu(&read("/proc/stat")?)
}

pub fn load() -> Option<f32> {
    parse_loadavg(&read("/proc/loadavg")?)
}

pub fn memory() -> Option<Memory> {
    parse_meminfo(&read("/proc/meminfo")?)
}

pub fn own_memory() -> Option<u64> {
    parse_vmrss(&read("/proc/self/status")?)
}

pub fn default_iface() -> Option<String> {
    parse_default_route(&read("/proc/net/route")?)
}

pub fn iface_bytes(iface: &str) -> Option<(u64, u64)> {
    parse_net_dev(&read("/proc/net/dev")?, iface)
}

pub fn udp_rcvbuf_errors() -> u64 {
    parse_udp_rcvbuf_errors(
        &read("/proc/net/snmp").unwrap_or_default(),
        &read("/proc/net/snmp6").unwrap_or_default(),
    )
}

/// The most a socket may ask for as receive buffer.
pub fn rmem_max() -> Option<u64> {
    read("/proc/sys/net/core/rmem_max")?.trim().parse().ok()
}

pub fn wireless(iface: &str) -> bool {
    let dir = Path::new("/sys/class/net").join(iface);
    dir.join("wireless").exists() || dir.join("phy80211").exists()
}

/// Link speed in Mb/s, for wired links that report it.
pub fn link_speed(iface: &str) -> Option<u32> {
    let v: i64 = read(Path::new("/sys/class/net").join(iface).join("speed"))?
        .trim()
        .parse()
        .ok()?;
    (v > 0).then_some(v as u32)
}

/// Sensors that are the CPU's (or the SoC's): thermal zones by type, then
/// hwmon chips by name. A battery or a disk doesn't count.
fn is_cpu_sensor(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        "cpu",
        "soc",
        "x86_pkg_temp",
        "coretemp",
        "k10temp",
        "zenpower",
        "package",
    ]
    .iter()
    .any(|k| n.contains(k))
}

/// °C, the hottest CPU sensor.
pub fn cpu_temperature() -> Option<f32> {
    let celsius = |milli: Option<String>| {
        milli
            .and_then(|m| m.trim().parse::<f32>().ok())
            .map(|m| m / 1000.0)
            .filter(|t| (-40.0..150.0).contains(t))
    };
    let sensors = |dir: &str, label: &str, value: &str| -> Vec<f32> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| read(p.join(label)).is_some_and(|n| is_cpu_sensor(&n)))
            .filter_map(|p| celsius(read(p.join(value))))
            .collect()
    };
    let mut temps = sensors("/sys/class/thermal", "type", "temp");
    if temps.is_empty() {
        temps = sensors("/sys/class/hwmon", "name", "temp1_input");
    }
    temps.into_iter().reduce(f32::max)
}

/// Bytes free (for unprivileged users) and in all, on the file system
/// that holds `path`.
pub fn disk(path: &Path) -> Option<(u64, u64)> {
    let c = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: statvfs fills `st`; c is a valid C string.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let unit = st.f_frsize as u64;
    Some((st.f_bavail as u64 * unit, st.f_blocks as u64 * unit))
}

/// Whether the kernel's clock is kept in sync (NTP), per adjtimex.
pub fn clock_synced() -> Option<bool> {
    // SAFETY: modes 0 only reads; tx is a valid timex.
    let mut tx: libc::timex = unsafe { std::mem::zeroed() };
    let state = unsafe { libc::adjtimex(&mut tx) };
    (state >= 0).then_some(state != libc::TIME_ERROR)
}

/// Up interfaces' IPv4 addresses, by interface name.
pub fn ipv4_addrs() -> Vec<(String, Ipv4Addr)> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills head with a list freed below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: cur is a node of the list getifaddrs returned.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if (ifa.ifa_flags as libc::c_int) & libc::IFF_UP == 0 || ifa.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: ifa_addr is a valid sockaddr; AF_INET means sockaddr_in.
        let addr = unsafe {
            if libc::c_int::from((*ifa.ifa_addr).sa_family) != libc::AF_INET {
                continue;
            }
            let sin = &*ifa.ifa_addr.cast::<libc::sockaddr_in>();
            Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))
        };
        // SAFETY: ifa_name is a valid C string.
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .into_owned();
        out.push((name, addr));
    }
    // SAFETY: head came from getifaddrs and is not used afterwards.
    unsafe { libc::freeifaddrs(head) };
    out
}

/// Tailscale's 100.64.0.0/10.
pub fn is_tailnet(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..128).contains(&b)
}

/// Pings each address once and waits up to `wait` for the answers:
/// round trips in ms, for those that answered. Uses an unprivileged ICMP
/// socket (net.ipv4.ping_group_range); an error means the system doesn't
/// allow those.
pub fn ping(addrs: &[Ipv4Addr], wait: Duration) -> io::Result<HashMap<Ipv4Addr, f32>> {
    // SAFETY: plain socket(2); the descriptor is owned by the UdpSocket.
    let fd = unsafe {
        libc::socket(
            libc::AF_INET,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::IPPROTO_ICMP,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // An ICMP datagram socket reads and writes like a UDP one; the kernel
    // fills in the identifier and checksum.
    let sock = unsafe { UdpSocket::from_raw_fd(fd) };
    let mut sent: HashMap<u16, (Ipv4Addr, Instant)> = HashMap::new();
    for (i, ip) in addrs.iter().enumerate() {
        let seq = i as u16 + 1;
        let mut pkt = [0u8; 16];
        pkt[0] = 8; // echo request
        pkt[6..8].copy_from_slice(&seq.to_be_bytes());
        pkt[8..16].copy_from_slice(b"ps-gw-op");
        if sock.send_to(&pkt, SocketAddrV4::new(*ip, 0)).is_ok() {
            sent.insert(seq, (*ip, Instant::now()));
        }
    }
    let deadline = Instant::now() + wait;
    let mut out = HashMap::new();
    let mut buf = [0u8; 128];
    while out.len() < sent.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        sock.set_read_timeout(Some(left))?;
        let Ok((n, _)) = sock.recv_from(&mut buf) else {
            break;
        };
        if n < 8 || buf[0] != 0 {
            continue;
        }
        let seq = u16::from_be_bytes([buf[6], buf[7]]);
        if let Some((ip, at)) = sent.get(&seq) {
            out.insert(*ip, at.elapsed().as_secs_f32() * 1e3);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_and_load() {
        let stat = "cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 50 0 25 400 25 0 0 0 0 0\ncpu1 50 0 25 400 25 0 0 0 0 0\nintr 1\n";
        let (t, cores) = parse_cpu(stat).unwrap();
        assert_eq!(cores, 2);
        assert_eq!(
            t,
            CpuTimes {
                busy: 150,
                total: 1000
            }
        );
        let later = CpuTimes {
            busy: 250,
            total: 1400,
        };
        assert_eq!(t.busy_since(later), Some(25.0));
        assert_eq!(later.busy_since(t), None);
        assert_eq!(parse_loadavg("0.42 0.30 0.20 1/123 4567\n"), Some(0.42));
    }

    #[test]
    fn memory_files() {
        let m = parse_meminfo(
            "MemTotal:        3884000 kB\nMemFree:  100 kB\nMemAvailable:    2700000 kB\n",
        )
        .unwrap();
        assert_eq!(m.total, 3884000 * 1024);
        assert_eq!(m.available, 2700000 * 1024);
        assert_eq!(
            parse_vmrss("Name:\tps-gateway\nVmRSS:\t   47104 kB\n"),
            Some(47104 * 1024)
        );
    }

    #[test]
    fn network_files() {
        let dev = "Inter-|   Receive |  Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets\n    lo: 10 1 0 0 0 0 0 0 10 1 0 0 0 0 0 0\n  eth0: 1000 10 0 0 0 0 0 0 2000 20 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(dev, "eth0"), Some((1000, 2000)));
        assert_eq!(parse_net_dev(dev, "wlan0"), None);
        let route = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\nwlan0\t00000000\t0103A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\neth0\t00000000\t0103A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\neth0\t0003A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(parse_default_route(route).as_deref(), Some("eth0"));
        assert_eq!(parse_default_route("Iface\tDestination\n"), None);
        let snmp = "Udp: InDatagrams NoPorts InErrors OutDatagrams RcvbufErrors SndbufErrors\nUdp: 5601 20 0 2294 37 0\nUdpLite: InDatagrams RcvbufErrors\nUdpLite: 0 9\n";
        assert_eq!(
            parse_udp_rcvbuf_errors(
                snmp,
                "Udp6InDatagrams 1\nUdp6RcvbufErrors                \t5\n"
            ),
            42
        );
        assert_eq!(parse_udp_rcvbuf_errors("", ""), 0);
        assert!(is_tailnet("100.85.155.69".parse().unwrap()));
        assert!(!is_tailnet("100.128.0.1".parse().unwrap()));
    }

    #[test]
    fn reads_this_machine() {
        // Whatever the machine, these exist on Linux.
        assert!(cpu().is_some());
        assert!(memory().is_some());
        assert!(own_memory().is_some());
        assert!(disk(Path::new("/")).is_some_and(|(free, total)| free <= total && total > 0));
        assert!(clock_synced().is_some());
    }
}
