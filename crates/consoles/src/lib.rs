// SPDX-License-Identifier: AGPL-3.0-only
//! The consoles this computer knows: registrations stored on disk
//! (`store`), finding consoles on the LAN, and waking them. Shared by
//! `probe` and the client, so both see the same pairings.

pub mod netif;
pub mod route;
pub mod store;

use std::fmt;
use std::net::{Ipv4Addr, ToSocketAddrs};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chiaki::Log;
use chiaki::discovery::{self, DiscoveryOptions, DiscoveryService, Host, HostState};
use chiaki::regist::{self, RegisteredHost};

/// Broadcasts on every LAN interface (and 255.255.255.255) and collects
/// whoever answers within `timeout`.
pub fn discover(timeout: Duration, log: &Arc<Log>) -> Result<Vec<Host>> {
    let mut broadcast_addrs: Vec<Ipv4Addr> = netif::broadcast_interfaces()
        .context("listing network interfaces")?
        .into_iter()
        .map(|i| i.broadcast)
        .collect();
    broadcast_addrs.sort();
    broadcast_addrs.dedup();
    let options = DiscoveryOptions {
        broadcast_addrs,
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel();
    let _service = DiscoveryService::start(&options, log.clone(), move |hosts| {
        let _ = tx.send(hosts.to_vec());
    })
    .context("starting discovery")?;
    let deadline = Instant::now() + timeout;
    let mut hosts = Vec::new();
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(update) => hosts = update,
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return Ok(hosts),
        }
    }
}

/// Unicast discovery of one console: its first reply, if any.
pub fn discover_one(addr: Ipv4Addr, timeout: Duration, log: &Arc<Log>) -> Result<Option<Host>> {
    let (tx, rx) = mpsc::channel();
    let options = DiscoveryOptions {
        target: Some(addr),
        ..Default::default()
    };
    let _service = DiscoveryService::start(&options, log.clone(), move |hosts| {
        let _ = tx.send(hosts.to_vec());
    })
    .context("starting discovery")?;
    let deadline = Instant::now() + timeout;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(hosts) => {
                if let Some(host) = pick(&hosts, addr) {
                    return Ok(Some(host.clone()));
                }
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

fn pick(hosts: &[Host], addr: Ipv4Addr) -> Option<&Host> {
    let addr = addr.to_string();
    hosts
        .iter()
        .find(|h| h.addr.as_deref() == Some(addr.as_str()))
        .or(hosts.first())
}

pub fn ipv4_of(host: &str) -> Result<Ipv4Addr> {
    (host, 0)
        .to_socket_addrs()
        .with_context(|| format!("resolving {host}"))?
        .find_map(|a| match a.ip() {
            std::net::IpAddr::V4(v4) => Some(v4),
            std::net::IpAddr::V6(_) => None,
        })
        .with_context(|| format!("{host} has no IPv4 address"))
}

/// What `wake` reports as it goes.
#[derive(Clone, Copy, Debug)]
pub enum WakeEvent {
    /// The first wakeup packet went out.
    Sending,
    /// Discovery saw the console in this state.
    State(HostState),
}

/// The console did not report ready in time.
#[derive(Debug)]
pub struct NotReady {
    pub waited: Duration,
    pub sent: u32,
}

impl fmt::Display for NotReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "console not ready after {:?} ({} wakeup packets sent)",
            self.waited, self.sent
        )
    }
}

impl std::error::Error for NotReady {}

/// `on` returned false.
#[derive(Debug)]
pub struct Canceled;

impl fmt::Display for Canceled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("canceled")
    }
}

impl std::error::Error for Canceled {}

/// Sends a wakeup packet every second (as chiaki-ng does) until discovery
/// reports the console ready. Returns how long that took; zero if it
/// already was. `on` hears each step, at most every 200 ms otherwise, and
/// stops the wait by returning false. Fails with `NotReady` after `wait`.
pub fn wake(
    registration: &RegisteredHost,
    addr: &str,
    log: &Arc<Log>,
    wait: Duration,
    mut on: impl FnMut(Duration, Option<WakeEvent>) -> bool,
) -> Result<Duration> {
    let credential = registration
        .wakeup_credential()
        .context("registration has no usable wakeup credential")?;
    let ip = ipv4_of(addr)?;
    let (tx, rx) = mpsc::channel();
    let options = DiscoveryOptions {
        target: Some(ip),
        ..Default::default()
    };
    let _service = DiscoveryService::start(&options, log.clone(), move |hosts| {
        let _ = tx.send(hosts.to_vec());
    })
    .context("starting discovery")?;

    let t0 = Instant::now();
    let deadline = t0 + wait;
    // Let discovery answer first: no wakeup needed if it is already up.
    let mut next_wakeup = t0 + Duration::from_millis(1500);
    let mut state = None;
    let mut sent = 0u32;
    loop {
        if !on(t0.elapsed(), None) {
            return Err(Canceled.into());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(NotReady { waited: wait, sent }.into());
        }
        if now >= next_wakeup {
            discovery::wakeup(log, addr, credential, registration.is_ps5())
                .context("sending wakeup")?;
            if sent == 0 && !on(t0.elapsed(), Some(WakeEvent::Sending)) {
                return Err(Canceled.into());
            }
            sent += 1;
            next_wakeup = now + Duration::from_secs(1);
        }
        let until = next_wakeup.min(deadline);
        let timeout = until
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(200));
        match rx.recv_timeout(timeout) {
            Ok(hosts) => {
                let Some(host) = pick(&hosts, ip) else {
                    continue;
                };
                if state != Some(host.state) {
                    state = Some(host.state);
                    if !on(t0.elapsed(), Some(WakeEvent::State(host.state))) {
                        return Err(Canceled.into());
                    }
                }
                if host.state == HostState::Ready {
                    return Ok(if sent == 0 {
                        Duration::ZERO
                    } else {
                        t0.elapsed()
                    });
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("discovery stopped"),
        }
    }
}

/// A PSN account ID: chiaki-ng's base64 form (12 characters ending in
/// '='), or the numeric user ID it encodes as 8 little-endian bytes.
pub fn parse_account_id(text: &str) -> Option<[u8; regist::PSN_ACCOUNT_ID_SIZE]> {
    let text = text.trim();
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        return text.parse::<u64>().ok().map(u64::to_le_bytes);
    }
    regist::decode_psn_account_id(text)
}

/// The 8 digits the console shows under Link Device.
pub fn parse_pin(text: &str) -> Option<u32> {
    let text = text.trim();
    (text.len() == 8 && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().expect("8 digits"))
}

/// The longest name a console gets, in characters.
pub const NAME_MAX: usize = 32;

/// A name typed for a console: one line, trimmed, at most `NAME_MAX`
/// characters. None when nothing is left, which keeps the console's own.
pub fn console_name(text: &str) -> Option<String> {
    let name = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().take(NAME_MAX).collect();
    let name = name.trim_end().to_owned();
    (!name.is_empty()).then_some(name)
}

/// The longest note on a console, in characters.
pub const NOTE_MAX: usize = 64;

/// A note typed for a console (备注), tidied like a name: None when empty.
pub fn console_note(text: &str) -> Option<String> {
    let note = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let note: String = note.chars().take(NOTE_MAX).collect();
    let note = note.trim_end().to_owned();
    (!note.is_empty()).then_some(note)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_names() {
        assert_eq!(console_name("  客厅\n PS5 "), Some("客厅 PS5".into()));
        assert_eq!(console_name(" \t "), None);
        assert_eq!(
            console_name(&"长".repeat(40)).unwrap().chars().count(),
            NAME_MAX
        );
    }

    #[test]
    fn account_id_forms() {
        let n: u64 = 0x0807_0605_0403_0201;
        assert_eq!(
            parse_account_id(&n.to_string()),
            Some([1, 2, 3, 4, 5, 6, 7, 8])
        );
        assert_eq!(
            parse_account_id(" AQIDBAUGBwg= "),
            Some([1, 2, 3, 4, 5, 6, 7, 8])
        );
        assert_eq!(parse_account_id("99999999999999999999"), None, "over u64");
        assert_eq!(parse_account_id(""), None);
        assert_eq!(parse_account_id("AbCd EfGh12="), None);
    }

    #[test]
    fn pins() {
        assert_eq!(parse_pin(" 01234567 "), Some(1_234_567));
        assert_eq!(parse_pin("1234567"), None);
        assert_eq!(parse_pin("1234567a"), None);
    }
}
