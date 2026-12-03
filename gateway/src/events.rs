// SPDX-License-Identifier: AGPL-3.0-only
//! What happened lately, for the ops page (FR-GW-02): sessions, pairings
//! and wake-ups in words, plus the gateway's own warnings and errors from
//! the log. Only the last `KEEP` stay, in memory; the log (journald) has
//! everything.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use gwproto::api::{Codec, PathHint, Profile};

pub const KEEP: usize = 500;
/// A log target for lines that already have an event in words: the log
/// keeps them, the event list doesn't take them twice.
pub const SAID: &str = "ps_gateway::said";
/// The same event again within this is counted, not listed again.
const REPEAT_WITHIN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    pub at: SystemTime,
    pub level: Level,
    /// The console it's about, by MAC; the page puts its name in front.
    pub mac: Option<String>,
    pub text: String,
    /// How many times in a row it happened.
    pub count: u32,
}

static EVENTS: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());

pub fn record(level: Level, mac: Option<&str>, text: String) {
    let at = SystemTime::now();
    let mut events = EVENTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(last) = events.back_mut()
        && last.level == level
        && last.mac.as_deref() == mac
        && last.text == text
        && at.duration_since(last.at).is_ok_and(|d| d < REPEAT_WITHIN)
    {
        last.at = at;
        last.count += 1;
        return;
    }
    if events.len() >= KEEP {
        events.pop_front();
    }
    events.push_back(Event {
        at,
        level,
        mac: mac.map(str::to_owned),
        text,
        count: 1,
    });
}

pub fn info(mac: Option<&str>, text: String) {
    record(Level::Info, mac, text);
}

pub fn warn(mac: Option<&str>, text: String) {
    record(Level::Warn, mac, text);
}

pub fn error(mac: Option<&str>, text: String) {
    record(Level::Error, mac, text);
}

/// Oldest first.
pub fn recent() -> Vec<Event> {
    EVENTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .cloned()
        .collect()
}

/// Passes everything to env_logger, and takes the gateway's own warnings
/// and errors as events.
struct Logger {
    inner: env_logger::Logger,
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.inner.enabled(metadata)
    }

    fn log(&self, r: &log::Record) {
        if !self.inner.matches(r) {
            return;
        }
        self.inner.log(r);
        let level = match r.level() {
            log::Level::Error => Level::Error,
            log::Level::Warn => Level::Warn,
            _ => return,
        };
        if r.target().starts_with("ps_gateway") && r.target() != SAID {
            record(level, None, r.args().to_string());
        }
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

pub fn init_logging() {
    let inner = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,chiaki=warn"),
    )
    .build();
    let max = inner.filter();
    if log::set_boxed_logger(Box::new(Logger { inner })).is_ok() {
        log::set_max_level(max);
    }
}

/// "15 Mbit/s", "9.6 Mbit/s".
pub fn mbps(kbps: u32) -> String {
    let m = f64::from(kbps) / 1000.0;
    if m >= 10.0 || m.fract() < 0.05 {
        format!("{m:.0} Mbit/s")
    } else {
        format!("{m:.1} Mbit/s")
    }
}

/// "1080p60 HEVC 15 Mbit/s".
pub fn profile(p: &Profile) -> String {
    let codec = match p.codec {
        Codec::H264 => "H.264",
        Codec::H265 => "HEVC",
        Codec::H265Hdr => "HEVC HDR",
    };
    format!("{}p{} {codec} {}", p.height, p.fps, mbps(p.kbps))
}

/// How the client reaches the gateway, in words.
pub fn path(p: PathHint) -> &'static str {
    match p {
        PathHint::Lan => "局域网直连",
        PathHint::Direct => "经 Tailscale 直连",
        PathHint::PeerRelay => "经 Tailscale Peer Relay 中转",
        PathHint::Derp => "经 Tailscale DERP 中继",
        PathHint::Tailscale => "经 Tailscale",
        PathHint::Tunnel => "经隧道",
    }
}

/// "38 秒", "2 分 5 秒".
pub fn seconds(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s} 秒")
    } else {
        format!("{} 分 {} 秒", s / 60, s % 60)
    }
}

/// "10 分钟".
pub fn minutes(d: Duration) -> String {
    let s = d.as_secs();
    if s.is_multiple_of(60) {
        format!("{} 分钟", s / 60)
    } else {
        seconds(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_are_counted_and_old_ones_go() {
        let text = format!("repeat test {}", std::process::id());
        record(Level::Warn, Some("aa"), text.clone());
        record(Level::Warn, Some("aa"), text.clone());
        let last = recent().into_iter().rev().find(|e| e.text == text).unwrap();
        assert_eq!(last.count, 2);
        for i in 0..KEEP + 10 {
            record(Level::Info, None, format!("filler {i}"));
        }
        let all = recent();
        assert_eq!(all.len(), KEEP);
        assert!(all.iter().all(|e| e.text != text));
        assert!(all.iter().any(|e| e.text == format!("filler {}", KEEP + 9)));
    }

    #[test]
    fn words() {
        assert_eq!(mbps(15_000), "15 Mbit/s");
        assert_eq!(mbps(9_600), "9.6 Mbit/s");
        assert_eq!(seconds(Duration::from_secs(38)), "38 秒");
        assert_eq!(seconds(Duration::from_secs(125)), "2 分 5 秒");
        assert_eq!(minutes(Duration::from_secs(600)), "10 分钟");
        let p = Profile {
            width: 1920,
            height: 1080,
            fps: 60,
            kbps: 15_000,
            codec: Codec::H265,
        };
        assert_eq!(profile(&p), "1080p60 HEVC 15 Mbit/s");
    }
}
