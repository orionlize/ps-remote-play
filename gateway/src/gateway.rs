// SPDX-License-Identifier: AGPL-3.0-only
//! The gateway's state: the consoles it knows, their sessions, and what each
//! control request does with them.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use chiaki::Log;
use chiaki::discovery::HostState;
use chiaki::regist::{self, RegistError, RegistRequest};
use gwproto::api::{
    self, ConsoleInfo, ErrorCode, InUse, PowerState, Request, Response, SessionInfo, StreamRequest,
};
use gwproto::wire::TOKEN_LEN;

use crate::directory::Directory;
use crate::media::Media;
use crate::session::{self, Attach, Console, Inbox, SessionHandle, Settings};

/// The fake console's MAC, for testing without a console.
pub const FAKE_MAC: &str = "020000000001";
/// The longest keep time a client may ask for.
const MAX_KEEP_MINUTES: u32 = 120;

pub struct Config {
    pub name: String,
    pub id: String,
    pub keep: Duration,
    pub fake_console: bool,
}

pub struct Gateway {
    pub config: Config,
    pub log: Arc<Log>,
    pub directory: Directory,
    pub media: Arc<Media>,
    sessions: Mutex<HashMap<String, SessionHandle>>,
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut out))
        .expect("reading /dev/urandom");
    out
}

fn error(code: ErrorCode, message: impl Into<String>) -> Response {
    Response::error(code, message)
}

impl Gateway {
    pub fn new(config: Config, log: Arc<Log>, directory: Directory, media: Arc<Media>) -> Gateway {
        Gateway {
            config,
            log,
            directory,
            media,
            sessions: Mutex::default(),
        }
    }

    pub fn handle(&self, req: Request) -> Response {
        match req {
            Request::Hello => Response::Hello {
                name: self.config.name.clone(),
                version: env!("CARGO_PKG_VERSION").into(),
                id: self.config.id.clone(),
            },
            Request::Consoles => self.consoles(),
            Request::Wake { mac } => self.wake(&mac),
            Request::Register {
                addr,
                account_id,
                pin,
            } => self.register(&addr, &account_id, &pin),
            Request::Forget { mac } => match normalize(&mac) {
                Ok(mac) => match self.directory.store.forget(&mac) {
                    Ok(true) => Response::Ok,
                    Ok(false) => error(ErrorCode::NotFound, "not paired"),
                    Err(e) => error(ErrorCode::Internal, format!("{e:#}")),
                },
                Err(r) => r,
            },
            Request::LoginPin { mac, pin } => match normalize(&mac) {
                Ok(mac) => {
                    let pin = match pin.as_deref().map(consoles::store::parse_login_pin) {
                        Some(None) => return error(ErrorCode::BadRequest, "pin: 4 digits"),
                        Some(Some(p)) => Some(p),
                        None => None,
                    };
                    match self.directory.store.set_login_pin(&mac, pin) {
                        Ok(()) => Response::Ok,
                        Err(_) if self.directory.store.load(&mac).is_err() => {
                            error(ErrorCode::NotPaired, "not paired with this gateway")
                        }
                        Err(e) => error(ErrorCode::Internal, format!("{e:#}")),
                    }
                }
                Err(r) => r,
            },
            Request::Stream(req) => self.stream(req),
            Request::End { mac } => match normalize(&mac) {
                Ok(mac) => {
                    let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
                    match sessions.get(&mac) {
                        Some(h) => {
                            let _ = h.inbox.send(Inbox::End);
                            Response::Ok
                        }
                        None => error(ErrorCode::NotFound, "no session"),
                    }
                }
                Err(r) => r,
            },
        }
    }

    fn session_info(&self, mac: &str, now: Instant) -> Option<SessionInfo> {
        let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let st = sessions.get(mac)?.status.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if st.ended {
            return None;
        }
        Some(SessionInfo {
            device_id: st.device_id.clone(),
            device_name: st.device_name.clone(),
            attached: st.active(now),
            seconds: st.started.map_or(0, |s| now.saturating_duration_since(s).as_secs()),
            kept_left: st
                .kept_since
                .map(|k| st.keep.saturating_sub(now.saturating_duration_since(k)).as_secs()),
            profile: st.profile,
        })
    }

    fn consoles(&self) -> Response {
        let now = Instant::now();
        let saved = match self.directory.store.list() {
            Ok(s) => s,
            Err(e) => return error(ErrorCode::Internal, format!("{e:#}")),
        };
        let mut out = Vec::new();
        for s in &saved {
            let mac = s.host.mac_hex();
            let seen = self.directory.seen(&mac);
            out.push(ConsoleInfo {
                name: s.host.server_nickname.clone(),
                addr: self.directory.addr(&mac, s.addr.as_deref()),
                state: match seen.as_ref().map(|s| s.host.state) {
                    Some(HostState::Ready) => PowerState::Ready,
                    Some(HostState::Standby) => PowerState::Standby,
                    _ => PowerState::Offline,
                },
                paired: true,
                ps5: s.host.is_ps5(),
                session: self.session_info(&mac, now),
                mac,
            });
        }
        // Consoles on the LAN that aren't paired yet, to pair through us.
        for (mac, seen) in self.directory.all_seen() {
            if out.iter().any(|c| c.mac == mac) {
                continue;
            }
            out.push(ConsoleInfo {
                name: seen.host.name.clone().unwrap_or_else(|| mac.clone()),
                addr: seen.host.addr.clone(),
                state: if seen.host.state == HostState::Ready {
                    PowerState::Ready
                } else {
                    PowerState::Standby
                },
                paired: false,
                ps5: seen.host.ps5,
                session: None,
                mac,
            });
        }
        if self.config.fake_console {
            out.push(ConsoleInfo {
                mac: FAKE_MAC.into(),
                name: "FAKE-PS5".into(),
                addr: Some("127.0.0.1".into()),
                state: PowerState::Ready,
                paired: true,
                ps5: true,
                session: self.session_info(FAKE_MAC, now),
            });
        }
        Response::Consoles { consoles: out }
    }

    fn wake(&self, mac: &str) -> Response {
        let mac = match normalize(mac) {
            Ok(m) => m,
            Err(r) => return r,
        };
        if self.config.fake_console && mac == FAKE_MAC {
            return Response::Woke { ms: 0 };
        }
        let saved = match self.directory.store.load(&mac) {
            Ok(s) => s,
            Err(_) => return error(ErrorCode::NotPaired, "not paired with this gateway"),
        };
        let Some(addr) = self.directory.addr(&mac, saved.addr.as_deref()) else {
            return error(ErrorCode::NotFound, "no address for the console");
        };
        log::info!("{mac}: waking at {addr}");
        match consoles::wake(&saved.host, &addr, &self.log, Duration::from_secs(30), |_, _| true) {
            Ok(took) => Response::Woke {
                ms: took.as_millis() as u64,
            },
            Err(e) if e.is::<consoles::NotReady>() => error(ErrorCode::NotReady, format!("{e:#}")),
            Err(e) => error(ErrorCode::Console, format!("{e:#}")),
        }
    }

    fn register(&self, addr: &str, account_id: &str, pin: &str) -> Response {
        let Some(psn_account_id) = consoles::parse_account_id(account_id) else {
            return error(ErrorCode::BadRequest, "account_id: base64 PSN account ID or numeric user ID");
        };
        let Some(pin) = consoles::parse_pin(pin) else {
            return error(ErrorCode::BadRequest, "pin: the 8 digits the console shows");
        };
        let request = RegistRequest {
            host: addr.to_owned(),
            ps5: true,
            psn_account_id,
            pin,
        };
        log::info!("registering with {addr}");
        match regist::register(&request, self.log.clone(), Duration::from_secs(10)) {
            Ok(host) => match self.directory.store.save(&host, addr) {
                Ok(_) => Response::Registered {
                    mac: host.mac_hex(),
                    name: host.server_nickname.clone(),
                },
                Err(e) => error(ErrorCode::Internal, format!("{e:#}")),
            },
            Err(RegistError::Failed) => error(ErrorCode::Rejected, "the console turned the PIN or account ID down"),
            Err(RegistError::TimedOut) => error(ErrorCode::NoAnswer, "the console didn't answer"),
            Err(e) => error(ErrorCode::Console, e.to_string()),
        }
    }

    fn stream(&self, req: StreamRequest) -> Response {
        let mac = match normalize(&req.mac) {
            Ok(m) => m,
            Err(r) => return r,
        };
        let now = Instant::now();
        let id = u64::from_le_bytes(random_bytes());
        let token: [u8; TOKEN_LEN] = random_bytes();
        let attach = Attach {
            id,
            token,
            device_id: req.device_id.clone(),
            device_name: req.device_name.clone(),
            profile: req.profile,
            protection: req.protection,
            path: req.path,
            keep: req.keep_minutes.map(|m| Duration::from_secs(u64::from(m.clamp(1, MAX_KEEP_MINUTES)) * 60)),
        };
        let answer = |resumed| Response::Stream {
            session: id,
            token: api::hex(&token),
            port: self.media.port(),
            resumed,
        };

        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.retain(|_, h| !h.status.lock().unwrap_or_else(PoisonError::into_inner).ended);
        if let Some(h) = sessions.get(&mac) {
            let st = h.status.lock().unwrap_or_else(PoisonError::into_inner).clone();
            if st.active(now) && st.device_id != req.device_id && !req.takeover {
                return Response::Error {
                    code: ErrorCode::InUse,
                    message: format!("{} is streaming it", st.device_name),
                    in_use: Some(InUse {
                        device_name: st.device_name,
                        seconds: st.started.map_or(0, |s| now.saturating_duration_since(s).as_secs()),
                    }),
                };
            }
            log::info!("{mac}: {} joins the running session", req.device_name);
            if h.inbox.send(Inbox::Attach(attach.clone())).is_ok() {
                return answer(true);
            }
            // The thread just ended; start over below.
            sessions.remove(&mac);
        }

        let console = if self.config.fake_console && mac == FAKE_MAC {
            Console::Fake
        } else {
            let saved = match self.directory.store.load(&mac) {
                Ok(s) => s,
                Err(_) => return error(ErrorCode::NotPaired, "not paired with this gateway"),
            };
            let Some(addr) = self.directory.addr(&mac, saved.addr.as_deref()) else {
                return error(ErrorCode::NotFound, "no address for the console");
            };
            if self
                .directory
                .seen(&mac)
                .is_some_and(|s| s.host.state == HostState::Standby)
            {
                return error(ErrorCode::Console, "the console is in rest mode; wake it first");
            }
            Console::Real {
                addr,
                registration: saved.host,
                login_pin: saved.login_pin,
            }
        };
        let settings = Settings {
            keep: self.config.keep,
            log: self.log.clone(),
        };
        match session::spawn(mac.clone(), console, settings, self.media.clone(), attach) {
            Ok(handle) => {
                sessions.insert(mac, handle);
                answer(false)
            }
            Err(e) => error(ErrorCode::Internal, format!("starting the session: {e}")),
        }
    }
}

fn normalize(mac: &str) -> Result<String, Response> {
    consoles::store::normalize_mac(mac).map_err(|_| error(ErrorCode::BadRequest, "mac: 12 hex digits"))
}
