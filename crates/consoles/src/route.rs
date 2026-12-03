// SPDX-License-Identifier: AGPL-3.0-only
//! Which way packets to a console go: the interface the kernel routes them
//! out of, its MTU, and whether that is Tailscale. A console at home has a
//! LAN address even when we are out and reach it through a Tailscale subnet
//! router, so the address alone can't tell.

use std::ffi::CStr;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// A broadcast-capable interface: Ethernet or Wi-Fi at home.
    Lan,
    /// tailscale0, or a Tailscale address.
    Tailscale,
    /// Another point-to-point link (a VPN or other tunnel).
    Tunnel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// Our address on the way out.
    pub local: IpAddr,
    pub iface: String,
    pub mtu: Option<u32>,
    pub via: Via,
}

/// The largest packet chiaki's MTU search tries (senkusha.c).
const CHIAKI_MTU_MAX: u32 = 1454;

impl Route {
    /// The MTU to give chiaki instead of letting it search: the interface's,
    /// when it is below what the search would settle on anyway. chiaki counts
    /// whole IP packets, like the interface MTU does.
    pub fn chiaki_mtu(&self) -> Option<u32> {
        self.mtu.filter(|&m| m < CHIAKI_MTU_MAX)
    }
}

/// Asks the kernel how it would send to `addr` (an IP or a host name). No
/// packet goes out: connecting a UDP socket only picks the route.
pub fn to(addr: &str) -> io::Result<Route> {
    let dest = (addr, 9295)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{addr} has no address")))?;
    let any: SocketAddr = match dest {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let sock = UdpSocket::bind(any)?;
    sock.connect(dest)?;
    let local = sock.local_addr()?.ip();
    let (iface, flags) = interface_with(local)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, format!("no interface has {local}"))
    })?;
    let mtu = std::fs::read_to_string(format!("/sys/class/net/{iface}/mtu"))
        .ok()
        .and_then(|s| s.trim().parse().ok());
    let via = classify(&iface, local, flags);
    Ok(Route {
        local,
        iface,
        mtu,
        via,
    })
}

fn classify(iface: &str, local: IpAddr, flags: libc::c_int) -> Via {
    if iface.starts_with("tailscale") || is_tailscale_ip(local) {
        Via::Tailscale
    } else if flags & libc::IFF_POINTOPOINT != 0
        || (flags & libc::IFF_BROADCAST == 0 && flags & libc::IFF_LOOPBACK == 0)
    {
        Via::Tunnel
    } else {
        Via::Lan
    }
}

/// Tailscale hands out 100.64.0.0/10 and fd7a:115c:a1e0::/48.
pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xc0) == 64
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// The interface holding `ip`, with its flags.
fn interface_with(ip: IpAddr) -> io::Result<Option<(String, libc::c_int)>> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills head with a list that we free below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found = None;
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: cur is a node of the list getifaddrs returned.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        // SAFETY: ifa_addr is null or a valid sockaddr.
        if unsafe { ip_of(ifa.ifa_addr) } == Some(ip) {
            // SAFETY: ifa_name is a valid C string.
            let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy()
                .into_owned();
            found = Some((name, ifa.ifa_flags as libc::c_int));
            break;
        }
    }
    // SAFETY: head came from getifaddrs and is not used afterwards.
    unsafe { libc::freeifaddrs(head) };
    Ok(found)
}

unsafe fn ip_of(sa: *const libc::sockaddr) -> Option<IpAddr> {
    // SAFETY: caller guarantees sa is null or valid; the family says which
    // sockaddr it is.
    unsafe {
        if sa.is_null() {
            return None;
        }
        match libc::c_int::from((*sa).sa_family) {
            libc::AF_INET => {
                let sin = &*sa.cast::<libc::sockaddr_in>();
                Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                    sin.sin_addr.s_addr,
                ))))
            }
            libc::AF_INET6 => {
                let sin6 = &*sa.cast::<libc::sockaddr_in6>();
                Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailscale_addresses() {
        assert!(is_tailscale_ip("100.94.177.101".parse().unwrap()));
        assert!(is_tailscale_ip("100.127.0.1".parse().unwrap()));
        assert!(!is_tailscale_ip("100.128.0.1".parse().unwrap()));
        assert!(!is_tailscale_ip("100.63.0.1".parse().unwrap()));
        assert!(is_tailscale_ip(
            "fd7a:115c:a1e0::cf28:b166".parse().unwrap()
        ));
        assert!(!is_tailscale_ip("192.168.3.29".parse().unwrap()));
    }

    #[test]
    fn interfaces_classify() {
        let lan: IpAddr = "192.168.1.40".parse().unwrap();
        let wifi = libc::IFF_UP | libc::IFF_BROADCAST | libc::IFF_MULTICAST;
        let tun = libc::IFF_UP | libc::IFF_POINTOPOINT | libc::IFF_NOARP;
        assert_eq!(classify("wld0", lan, wifi), Via::Lan);
        assert_eq!(
            classify("tailscale0", "100.94.177.101".parse().unwrap(), tun),
            Via::Tailscale
        );
        assert_eq!(
            classify("tun0", "10.0.85.2".parse().unwrap(), tun),
            Via::Tunnel
        );
        assert_eq!(
            classify(
                "wg0",
                "10.8.0.2".parse().unwrap(),
                libc::IFF_UP | libc::IFF_NOARP
            ),
            Via::Tunnel
        );
        assert_eq!(
            classify(
                "lo",
                "127.0.0.1".parse().unwrap(),
                libc::IFF_UP | libc::IFF_LOOPBACK
            ),
            Via::Lan
        );
    }

    #[test]
    fn mtu_is_preset_only_below_chiakis_search() {
        let route = |mtu| Route {
            local: "100.94.177.101".parse().unwrap(),
            iface: "tailscale0".into(),
            mtu,
            via: Via::Tailscale,
        };
        assert_eq!(route(Some(1280)).chiaki_mtu(), Some(1280));
        assert_eq!(route(Some(1500)).chiaki_mtu(), None);
        assert_eq!(route(None).chiaki_mtu(), None);
    }

    #[test]
    fn loopback_routes_out_of_lo() {
        let r = to("127.0.0.1").unwrap();
        assert_eq!(r.iface, "lo");
        assert_eq!(r.via, Via::Lan);
        assert!(r.mtu.is_some());
    }
}
