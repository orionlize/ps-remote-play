// SPDX-License-Identifier: AGPL-3.0-only
//! The media socket: one UDP port for every stream. A receive thread routes
//! each datagram by its attachment ID to the console session it belongs to;
//! sessions send from their own threads.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::mpsc::Sender;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use gwproto::wire::{self, Body, ByeReason, Header, Writer};

use crate::session::Inbox;

pub struct Media {
    sock: UdpSocket,
    routes: RwLock<HashMap<u64, Sender<Inbox>>>,
}

/// Home networks and the tailnet (FR-CON-05, 7.6): private IPv4,
/// Tailscale's 100.64/10, loopback, link-local, and IPv6 ULAs (Tailscale's
/// fd7a:115c:a1e0::/48 among them). Nobody else gets an answer.
pub fn allowed_peer(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00 || v6.is_unicast_link_local()
        }
    }
}

/// Binds `[::]:port` (IPv4 too, as mapped addresses), or `0.0.0.0:port`
/// where IPv6 is off.
pub fn bind_udp(port: u16) -> io::Result<UdpSocket> {
    UdpSocket::bind(("::", port)).or_else(|_| UdpSocket::bind(("0.0.0.0", port)))
}

impl Media {
    pub fn new(sock: UdpSocket) -> Arc<Media> {
        set_buffers(&sock);
        Arc::new(Media {
            sock,
            routes: RwLock::default(),
        })
    }

    pub fn port(&self) -> u16 {
        self.sock.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    pub fn route(&self, attachment: u64, to: Sender<Inbox>) {
        self.routes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(attachment, to);
    }

    pub fn unroute(&self, attachment: u64) {
        self.routes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&attachment);
    }

    pub fn send_to(&self, bytes: &[u8], to: SocketAddr) {
        if let Err(e) = self.sock.send_to(bytes, to) {
            log::debug!("sending to {to}: {e}");
        }
    }

    /// The receive loop; runs for the life of the gateway.
    pub fn receive(self: Arc<Self>) {
        let mut buf = vec![0u8; 2048];
        let mut last_bye: HashMap<SocketAddr, Instant> = HashMap::new();
        loop {
            let (n, from) = match self.sock.recv_from(&mut buf) {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("media socket: {e}");
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            };
            if !allowed_peer(from.ip()) {
                continue;
            }
            let Ok(header) = wire::parse_header(&buf[..n]) else {
                continue;
            };
            let route = self
                .routes
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&header.session)
                .cloned();
            let at = Instant::now();
            match route {
                Some(tx) => {
                    let _ = tx.send(Inbox::Datagram {
                        from,
                        bytes: buf[..n].to_vec(),
                        at,
                    });
                }
                None if header.kind != wire::Kind::Bye => {
                    // A stale attachment (expired, taken over, or from before
                    // a restart): say so, at most a few times a second.
                    let recent = last_bye.get(&from).is_some_and(|t| {
                        at.saturating_duration_since(*t) < Duration::from_millis(250)
                    });
                    if !recent {
                        last_bye.retain(|_, t| {
                            at.saturating_duration_since(*t) < Duration::from_secs(10)
                        });
                        last_bye.insert(from, at);
                        let mut w = Writer::default();
                        let bye = w.write(
                            Header {
                                kind: wire::Kind::Bye,
                                session: header.session,
                                seq: 0,
                                time_us: 0,
                            },
                            &Body::Bye(ByeReason::Unknown),
                        );
                        self.send_to(bye, from);
                    }
                }
                None => {}
            }
        }
    }
}

fn set_buffers(sock: &UdpSocket) {
    use std::os::fd::AsRawFd;
    for opt in [libc::SO_RCVBUF, libc::SO_SNDBUF] {
        let bytes: libc::c_int = 4 << 20;
        // SAFETY: a valid socket; the option value is a c_int.
        let r = unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                opt,
                (&bytes as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if r != 0 {
            log::debug!("socket buffer: {}", io::Error::last_os_error());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_home_and_tailnet_peers() {
        for ok in [
            "192.168.3.12",
            "10.1.2.3",
            "172.16.0.1",
            "100.85.155.69",
            "127.0.0.1",
            "::1",
            "fd7a:115c:a1e0::1",
            "::ffff:192.168.1.2",
            "fe80::1",
        ] {
            assert!(allowed_peer(ok.parse().unwrap()), "{ok}");
        }
        for no in ["8.8.8.8", "100.128.0.1", "2001:4860::1", "::ffff:1.1.1.1"] {
            assert!(!allowed_peer(no.parse().unwrap()), "{no}");
        }
    }
}
