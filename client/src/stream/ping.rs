// SPDX-License-Identifier: AGPL-3.0-only
//! The network round trip to the console, for the latency on the HUD: ICMP
//! echo over an unprivileged ping socket (Linux lets the groups in
//! net.ipv4.ping_group_range open one; systemd opens it to everyone).
//!
//! chiaki-ng measures the round trip once, before the stream starts, and
//! only logs the console's own reports of it, so we measure it ourselves.
//! Direct mode only: through the gateway the round trip is the gateway's to
//! report.

use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

pub struct Pinger {
    fd: OwnedFd,
    seq: u16,
    /// Sent and not answered yet.
    waiting: Vec<(u16, Instant)>,
}

/// Unanswered requests are forgotten after this long.
const FORGET: Duration = Duration::from_secs(5);

impl Pinger {
    pub fn new(addr: &str) -> io::Result<Pinger> {
        let ip = (addr, 0u16)
            .to_socket_addrs()?
            .find_map(|a| match a {
                SocketAddr::V4(v4) => Some(*v4.ip()),
                SocketAddr::V6(_) => None,
            })
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no IPv4 address"))?;
        // SAFETY: plain socket call; the fd is owned below.
        let raw = unsafe {
            libc::socket(
                libc::AF_INET,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::IPPROTO_ICMP,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh fd that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let to = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 0,
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(ip.octets()),
            },
            sin_zero: [0; 8],
        };
        // Connected: replies from the console only, and plain send/recv.
        // SAFETY: `to` is a valid sockaddr_in of the given size.
        let r = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                (&to as *const libc::sockaddr_in).cast(),
                size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Pinger {
            fd,
            seq: 0,
            waiting: Vec::new(),
        })
    }

    /// Sends the next echo request.
    pub fn send(&mut self) -> io::Result<()> {
        let now = Instant::now();
        self.waiting
            .retain(|&(_, at)| now.duration_since(at) < FORGET);
        self.seq = self.seq.wrapping_add(1);
        // Type 8 (echo request), code 0; the kernel fills in the checksum
        // and the identifier, and hands us only replies to this socket.
        let mut packet = [0u8; 16];
        packet[0] = 8;
        packet[6..8].copy_from_slice(&self.seq.to_be_bytes());
        // SAFETY: the packet is readable for its length.
        let n = unsafe { libc::send(self.fd.as_raw_fd(), packet.as_ptr().cast(), packet.len(), 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        self.waiting.push((self.seq, now));
        Ok(())
    }

    /// Waits up to `timeout` for a reply: the round trip of the first one.
    pub fn receive(&mut self, timeout: Duration) -> io::Result<Option<Duration>> {
        let mut pfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let ready = unsafe {
            libc::poll(
                &mut pfd,
                1,
                timeout.as_millis().min(i32::MAX as u128) as i32,
            )
        };
        if ready < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(None)
            } else {
                Err(e)
            };
        }
        loop {
            let mut buf = [0u8; 128];
            // SAFETY: buf is writable for its length.
            let n =
                unsafe { libc::recv(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                let e = io::Error::last_os_error();
                return if e.kind() == io::ErrorKind::WouldBlock {
                    Ok(None)
                } else {
                    Err(e)
                };
            }
            // Type 0: echo reply. Ping sockets get the ICMP header, no IP.
            if n >= 8 && buf[0] == 0 {
                let seq = u16::from_be_bytes([buf[6], buf[7]]);
                if let Some(i) = self.waiting.iter().position(|&(s, _)| s == seq) {
                    let (_, at) = self.waiting.swap_remove(i);
                    return Ok(Some(at.elapsed()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs ping sockets allowed for this user (they are on most systems).
    #[test]
    fn the_loopback_answers_quickly() {
        let mut p = match Pinger::new("127.0.0.1") {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("{e}"),
        };
        p.send().unwrap();
        let rtt = p
            .receive(Duration::from_secs(1))
            .unwrap()
            .expect("no reply");
        assert!(rtt < Duration::from_millis(100), "{rtt:?}");
    }
}
