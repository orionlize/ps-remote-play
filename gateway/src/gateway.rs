// SPDX-License-Identifier: AGPL-3.0-only
//! The gateway's state: the consoles it knows, their sessions, and what each
//! control request does with them.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use chiaki::Log;
use chiaki::discovery::HostState;
use chiaki::regist::{self, RegistError, RegistRequest};
use gwproto::api::{
    self, ConsoleInfo, ErrorCode, InUse, Pairing, PowerState, Request, Response, SessionInfo,
    StreamRequest,
};
use gwproto::wire::TOKEN_LEN;

use crate::directory::Directory;
use crate::events;
use crate::media::Media;
use crate::ops::Ops;
use crate::session::{self, Attach, Console, Inbox, Sample, SessionHandle, Settings, Status};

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
    pub ops: Ops,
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
    pub fn new(
        config: Config,
        log: Arc<Log>,
        directory: Directory,
        media: Arc<Media>,
        ops: Ops,
    ) -> Gateway {
        Gateway {
            config,
            log,
            directory,
            media,
            ops,
            sessions: Mutex::default(),
        }
    }

    /// The sessions still running, by console MAC, with their last few
    /// minutes.
    pub fn sessions_view(&self) -> Vec<(String, Status, Vec<Sample>)> {
        let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out: Vec<(String, Status, Vec<Sample>)> = sessions
            .iter()
            .map(|(mac, h)| {
                let st = h
                    .status
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let hist: Vec<Sample> = {
                    let h: &VecDeque<Sample> =
                        &h.history.lock().unwrap_or_else(PoisonError::into_inner);
                    h.iter().copied().collect()
                };
                (mac.clone(), st, hist)
            })
            .filter(|(_, st, _)| !st.ended)
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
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
                name,
            } => self.register(&addr, &account_id, &pin, name.as_deref()),
            Request::Import { pairing, replace } => self.import(&pairing, replace),
            Request::Forget { mac } => match normalize(&mac) {
                Ok(mac) => match self.directory.store.forget(&mac) {
                    Ok(true) => {
                        events::info(None, format!("删掉了 {mac} 的配对"));
                        Response::Ok
                    }
                    Ok(false) => error(ErrorCode::NotFound, "not paired"),
                    Err(e) => error(ErrorCode::Internal, format!("{e:#}")),
                },
                Err(r) => r,
            },
            Request::Edit { mac, name, note } => match normalize(&mac) {
                Ok(mac) => {
                    if name
                        .as_deref()
                        .is_some_and(|n| consoles::console_name(n).is_none())
                    {
                        return error(ErrorCode::BadRequest, "name: empty");
                    }
                    if self.directory.store.load(&mac).is_err() {
                        return error(ErrorCode::NotPaired, "not paired with this gateway");
                    }
                    match self
                        .directory
                        .store
                        .edit(&mac, name.as_deref(), note.as_deref())
                    {
                        Ok(()) => {
                            if let Some(name) = name.as_deref().and_then(consoles::console_name) {
                                events::info(Some(&mac), format!("改名为 {name}"));
                            }
                            Response::Ok
                        }
                        Err(e) => error(ErrorCode::Internal, format!("{e:#}")),
                    }
                }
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
        let st = sessions
            .get(mac)?
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if st.ended {
            return None;
        }
        Some(SessionInfo {
            device_id: st.device_id.clone(),
            device_name: st.device_name.clone(),
            attached: st.active(now),
            seconds: st
                .started
                .map_or(0, |s| now.saturating_duration_since(s).as_secs()),
            kept_left: st.kept_since.map(|k| {
                st.keep
                    .saturating_sub(now.saturating_duration_since(k))
                    .as_secs()
            }),
            profile: st.profile,
        })
    }

    fn consoles(&self) -> Response {
        match self.console_list() {
            Ok(consoles) => Response::Consoles { consoles },
            Err(e) => error(ErrorCode::Internal, format!("{e:#}")),
        }
    }

    /// The paired consoles, then those discovery sees that aren't.
    pub fn console_list(&self) -> anyhow::Result<Vec<ConsoleInfo>> {
        let now = Instant::now();
        let saved = self.directory.store.list()?;
        let mut out = Vec::new();
        for s in &saved {
            let mac = s.host.mac_hex();
            let seen = self.directory.seen(&mac);
            out.push(ConsoleInfo {
                name: s.host.server_nickname.clone(),
                note: s.note.clone(),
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
                note: None,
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
                note: None,
                addr: Some("127.0.0.1".into()),
                state: PowerState::Ready,
                paired: true,
                ps5: true,
                session: self.session_info(FAKE_MAC, now),
            });
        }
        Ok(out)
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
        match consoles::wake(
            &saved.host,
            &addr,
            &self.log,
            Duration::from_secs(30),
            |_, _| true,
        ) {
            Ok(took) => {
                events::info(
                    Some(&mac),
                    format!("唤醒完成，用时 {:.1} 秒", took.as_secs_f32()),
                );
                Response::Woke {
                    ms: took.as_millis() as u64,
                }
            }
            Err(e) if e.is::<consoles::NotReady>() => {
                events::warn(Some(&mac), format!("唤醒后没等到它就绪：{e:#}"));
                error(ErrorCode::NotReady, format!("{e:#}"))
            }
            Err(e) => {
                events::error(Some(&mac), format!("唤醒失败：{e:#}"));
                error(ErrorCode::Console, format!("{e:#}"))
            }
        }
    }

    fn register(&self, addr: &str, account_id: &str, pin: &str, name: Option<&str>) -> Response {
        let Some(psn_account_id) = consoles::parse_account_id(account_id) else {
            return error(
                ErrorCode::BadRequest,
                "account_id: base64 PSN account ID or numeric user ID",
            );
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
            Ok(mut host) => {
                if let Some(name) = name.and_then(consoles::console_name) {
                    host.server_nickname = name;
                }
                match self.directory.store.save(&host, addr) {
                    Ok(_) => {
                        events::info(Some(&host.mac_hex()), format!("配对完成，在 {addr}"));
                        Response::Registered {
                            mac: host.mac_hex(),
                            name: host.server_nickname.clone(),
                        }
                    }
                    Err(e) => error(ErrorCode::Internal, format!("{e:#}")),
                }
            }
            Err(RegistError::Failed) => {
                events::warn(None, format!("和 {addr} 配对被拒绝：PIN 或账号 ID 不对"));
                error(
                    ErrorCode::Rejected,
                    "the console turned the PIN or account ID down",
                )
            }
            Err(RegistError::TimedOut) => {
                events::warn(None, format!("和 {addr} 配对没有回应"));
                error(ErrorCode::NoAnswer, "the console didn't answer")
            }
            Err(e) => error(ErrorCode::Console, e.to_string()),
        }
    }

    /// Keeps a pairing another device made (FR-CON-09). The keys only come
    /// in: nothing here sends them back out.
    fn import(&self, pairing: &Pairing, replace: bool) -> Response {
        let record = match consoles::store::from_wire(pairing) {
            Ok(r) => r,
            Err(e) => return error(ErrorCode::BadRequest, format!("{e:#}")),
        };
        if !record.host.is_ps5() {
            return error(ErrorCode::BadRequest, "only PS5 pairings");
        }
        let mac = record.host.mac_hex();
        if !replace && self.directory.store.load(&mac).is_ok() {
            return error(ErrorCode::AlreadyPaired, "already paired with this gateway");
        }
        match self.directory.store.save_record(&record) {
            Ok(_) => {
                log::info!(
                    "{mac}: took a pairing with {} from a client{}",
                    record.host.server_nickname,
                    if record.login_pin.is_some() {
                        ", with the login passcode"
                    } else {
                        ""
                    }
                );
                events::info(
                    Some(&mac),
                    format!(
                        "收下了客户端同步来的配对{}",
                        if record.login_pin.is_some() {
                            "，带登录密码"
                        } else {
                            ""
                        }
                    ),
                );
                Response::Registered {
                    mac,
                    name: record.host.server_nickname,
                }
            }
            Err(e) => error(ErrorCode::Internal, format!("{e:#}")),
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
            keep: req
                .keep_minutes
                .map(|m| Duration::from_secs(u64::from(m.clamp(1, MAX_KEEP_MINUTES)) * 60)),
        };
        let answer = |resumed| Response::Stream {
            session: id,
            token: api::hex(&token),
            port: self.media.port(),
            resumed,
        };

        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.retain(|_, h| {
            !h.status
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .ended
        });
        if let Some(h) = sessions.get(&mac) {
            let st = h
                .status
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if st.active(now) && st.device_id != req.device_id && !req.takeover {
                return Response::Error {
                    code: ErrorCode::InUse,
                    message: format!("{} is streaming it", st.device_name),
                    in_use: Some(InUse {
                        device_name: st.device_name,
                        seconds: st
                            .started
                            .map_or(0, |s| now.saturating_duration_since(s).as_secs()),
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
                return error(
                    ErrorCode::Console,
                    "the console is in rest mode; wake it first",
                );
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
    consoles::store::normalize_mac(mac)
        .map_err(|_| error(ErrorCode::BadRequest, "mac: 12 hex digits"))
}
