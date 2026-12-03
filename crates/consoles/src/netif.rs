// SPDX-License-Identifier: AGPL-3.0-only
//! IPv4 interface listing (getifaddrs): for directed-broadcast discovery,
//! and the networks this machine is on.

use std::ffi::CStr;
use std::io;
use std::net::Ipv4Addr;

pub struct Interface {
    pub name: String,
    pub addr: Ipv4Addr,
    pub broadcast: Ipv4Addr,
}

/// Container and VM bridges: a console is never behind these.
const SKIPPED_PREFIXES: &[&str] = &["docker", "br-", "veth", "virbr", "podman", "cni"];

/// Up, broadcast-capable, non-loopback IPv4 interfaces. Point-to-point links
/// such as tun0 or tailscale0 have no broadcast address and are left out.
pub fn broadcast_interfaces() -> io::Result<Vec<Interface>> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills head with a list that we free below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut out = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: cur is a node of the list getifaddrs returned.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as libc::c_int;
        if flags & libc::IFF_UP == 0
            || flags & libc::IFF_BROADCAST == 0
            || flags & libc::IFF_LOOPBACK != 0
        {
            continue;
        }
        // SAFETY: ifa_addr and ifa_ifu (the broadcast address when
        // IFF_BROADCAST is set) are null or valid sockaddrs.
        let (Some(addr), Some(broadcast)) =
            (unsafe { ipv4(ifa.ifa_addr) }, unsafe { ipv4(ifa.ifa_ifu) })
        else {
            continue;
        };
        // SAFETY: ifa_name is a valid C string.
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .into_owned();
        if SKIPPED_PREFIXES.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        out.push(Interface {
            name,
            addr,
            broadcast,
        });
    }
    // SAFETY: head came from getifaddrs and is not used afterwards.
    unsafe { libc::freeifaddrs(head) };
    Ok(out)
}

/// An IPv4 network this machine is on: its address there and the prefix.
pub struct Network {
    pub name: String,
    pub addr: Ipv4Addr,
    pub prefix: u8,
}

/// Up, non-loopback IPv4 interfaces of any kind (Ethernet, Wi-Fi, VPN and
/// overlay tunnels alike), without container and VM bridges.
pub fn ipv4_networks() -> io::Result<Vec<Network>> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills head with a list that we free below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut out = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: cur is a node of the list getifaddrs returned.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as libc::c_int;
        if flags & libc::IFF_UP == 0 || flags & libc::IFF_LOOPBACK != 0 {
            continue;
        }
        // SAFETY: ifa_addr and ifa_netmask are null or valid sockaddrs.
        let addr = unsafe { ipv4(ifa.ifa_addr) };
        // SAFETY: as above.
        let mask = unsafe { ipv4(ifa.ifa_netmask) };
        let (Some(addr), Some(mask)) = (addr, mask) else {
            continue;
        };
        // SAFETY: ifa_name is a valid C string.
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .into_owned();
        if SKIPPED_PREFIXES.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        out.push(Network {
            name,
            addr,
            prefix: u32::from(mask).leading_ones() as u8,
        });
    }
    // SAFETY: head came from getifaddrs and is not used afterwards.
    unsafe { libc::freeifaddrs(head) };
    Ok(out)
}

unsafe fn ipv4(sa: *const libc::sockaddr) -> Option<Ipv4Addr> {
    // SAFETY: caller guarantees sa is null or valid; AF_INET means sockaddr_in.
    unsafe {
        if sa.is_null() || libc::c_int::from((*sa).sa_family) != libc::AF_INET {
            return None;
        }
        let sin = &*sa.cast::<libc::sockaddr_in>();
        Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
    }
}
