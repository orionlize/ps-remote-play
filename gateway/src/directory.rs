// SPDX-License-Identifier: AGPL-3.0-only
//! The consoles the gateway knows: its registrations (in its data directory)
//! and what discovery sees on the LAN, kept fresh by a discovery service
//! that runs for the life of the gateway (FR-CON-01).

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chiaki::Log;
use chiaki::discovery::{DiscoveryOptions, DiscoveryService, Host};
use consoles::store::{self, Store};

#[derive(Debug, Clone)]
pub struct Seen {
    pub host: Host,
    pub at: Instant,
}

pub struct Directory {
    pub store: Store,
    seen: Arc<Mutex<HashMap<String, Seen>>>,
    /// Only held, to keep it running (it's not Sync on its own).
    _discovery: Mutex<Option<DiscoveryService>>,
}

/// Discovery forgets a console after a few unanswered pings; this long
/// after its last answer it reads as offline here too.
const STALE: Duration = Duration::from_secs(5);

/// How often a paired console that broadcasts don't reach is asked at its
/// own address, and how long each ask waits.
const UNICAST_EVERY: Duration = Duration::from_secs(2);
const UNICAST_WAIT: Duration = Duration::from_millis(1500);

impl Directory {
    pub fn start(store: Store, log: &Arc<Log>) -> Result<Directory> {
        let seen: Arc<Mutex<HashMap<String, Seen>>> = Arc::default();
        let mut broadcast_addrs: Vec<Ipv4Addr> = consoles::netif::broadcast_interfaces()
            .context("listing network interfaces")?
            .into_iter()
            .map(|i| i.broadcast)
            .collect();
        broadcast_addrs.sort();
        broadcast_addrs.dedup();
        let options = DiscoveryOptions {
            broadcast_addrs,
            ping_interval: Duration::from_secs(1),
            ..Default::default()
        };
        let for_cb = seen.clone();
        let record = move |seen: &Mutex<HashMap<String, Seen>>, hosts: &[Host]| {
            let now = Instant::now();
            let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            for h in hosts {
                if let Some(mac) = h.id.as_deref().and_then(|id| store::normalize_mac(id).ok()) {
                    seen.insert(
                        mac,
                        Seen {
                            host: h.clone(),
                            at: now,
                        },
                    );
                }
            }
        };
        let discovery =
            DiscoveryService::start(&options, log.clone(), move |hosts| record(&for_cb, hosts));
        let discovery = match discovery {
            Ok(d) => Some(d),
            Err(e) => {
                log::warn!("LAN discovery is off: {e}");
                None
            }
        };
        // A console in rest mode can stop answering broadcasts while it
        // still answers a ping sent to its own address (which is how the
        // client finds it): ask the paired ones that went quiet directly.
        {
            let seen = seen.clone();
            let store = store.clone();
            let log = log.clone();
            std::thread::Builder::new()
                .name("unicast discovery".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(UNICAST_EVERY);
                        ask_quiet_consoles(&store, &seen, &log, record);
                    }
                })
                .context("starting unicast discovery")?;
        }
        Ok(Directory {
            store,
            seen,
            _discovery: Mutex::new(discovery),
        })
    }

    /// The latest discovery answer from a console, if recent.
    pub fn seen(&self, mac: &str) -> Option<Seen> {
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.get(mac).filter(|s| s.at.elapsed() < STALE).cloned()
    }

    /// Consoles that answered lately, by MAC.
    pub fn all_seen(&self) -> Vec<(String, Seen)> {
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.iter()
            .filter(|(_, s)| s.at.elapsed() < STALE)
            .map(|(m, s)| (m.clone(), s.clone()))
            .collect()
    }

    /// Whether discovery is running at all.
    pub fn discovering(&self) -> bool {
        self._discovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// When any console last answered discovery.
    pub fn last_answer(&self) -> Option<Instant> {
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.values().map(|s| s.at).max()
    }

    /// When this console last answered, however long ago.
    pub fn last_seen(&self, mac: &str) -> Option<Instant> {
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.get(mac).map(|s| s.at)
    }

    /// Where to reach a paired console: where discovery saw it, else where
    /// it was paired.
    pub fn addr(&self, mac: &str, paired_at: Option<&str>) -> Option<String> {
        self.seen(mac)
            .and_then(|s| s.host.addr)
            .or_else(|| paired_at.map(str::to_owned))
    }
}

/// One round of unicast discovery: every paired console with a saved
/// address that discovery hasn't heard from lately, asked at once.
fn ask_quiet_consoles(
    store: &Store,
    seen: &Mutex<HashMap<String, Seen>>,
    log: &Arc<Log>,
    record: impl Fn(&Mutex<HashMap<String, Seen>>, &[Host]) + Sync,
) {
    let Ok(saved) = store.list() else { return };
    let quiet: Vec<Ipv4Addr> = {
        let seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        saved
            .iter()
            .filter(|s| {
                seen.get(&s.host.mac_hex())
                    .is_none_or(|s| s.at.elapsed() > UNICAST_EVERY)
            })
            .filter_map(|s| s.addr.as_deref()?.parse().ok())
            .collect()
    };
    std::thread::scope(|scope| {
        for addr in quiet {
            let record = &record;
            scope.spawn(move || {
                if let Ok(Some(host)) = consoles::discover_one(addr, UNICAST_WAIT, log) {
                    record(seen, std::slice::from_ref(&host));
                }
            });
        }
    });
}
