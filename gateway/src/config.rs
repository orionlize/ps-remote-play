// SPDX-License-Identifier: AGPL-3.0-only
//! The configuration file: `key = value` lines, `#` comments.
//!
//! ```text
//! name = home-gw            # what clients show (default: the host name)
//! port = 9420               # control (TCP) and media (UDP)
//! data = /var/lib/ps-gateway
//! keep_minutes = 10         # how long a session outlives its client
//! fake_console = false      # offer FAKE-PS5, for testing
//! ```

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

/// Read when `run` isn't given a file, if it exists.
pub const DEFAULT_PATH: &str = "/etc/ps-gateway.conf";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub name: String,
    pub port: u16,
    pub data: PathBuf,
    pub keep_minutes: u64,
    pub fake_console: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            name: hostname().unwrap_or_else(|| "ps-gateway".into()),
            port: gwproto::api::PORT,
            data: default_data(),
            keep_minutes: 10,
            fake_console: false,
        }
    }
}

/// `$STATE_DIRECTORY` under systemd, else `$XDG_DATA_HOME/ps-gateway`.
fn default_data() -> PathBuf {
    if let Some(d) = std::env::var_os("STATE_DIRECTORY").filter(|v| !v.is_empty()) {
        return PathBuf::from(d);
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("/var/lib"));
    base.join("ps-gateway")
}

fn hostname() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

impl Settings {
    pub fn load(path: &Path) -> Result<Settings> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Settings::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Settings> {
        let mut s = Settings::default();
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| anyhow!("line {}: expected key = value", n + 1))?;
            let value = value.trim();
            let bad = || anyhow!("line {}: bad value for {}", n + 1, key.trim());
            match key.trim() {
                "name" => s.name = value.to_owned(),
                "port" => s.port = value.parse().map_err(|_| bad())?,
                "data" => s.data = PathBuf::from(value),
                "keep_minutes" => s.keep_minutes = value.parse().map_err(|_| bad())?,
                "fake_console" => s.fake_console = value.parse().map_err(|_| bad())?,
                other => bail!("line {}: unknown key {other:?}", n + 1),
            }
        }
        Ok(s)
    }
}

/// A random ID made on first start and kept in the data directory, so
/// clients can tell gateways apart.
pub fn gateway_id(data: &Path) -> Result<String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data)
        .with_context(|| format!("creating {}", data.display()))?;
    let path = data.join("gateway-id");
    if let Ok(id) = fs::read_to_string(&path) {
        let id = id.trim();
        if !id.is_empty() {
            return Ok(id.to_owned());
        }
    }
    let id = gwproto::api::hex(&crate::gateway::random_bytes::<8>());
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    writeln!(f, "{id}")?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_documented_keys() {
        let s = Settings::parse(
            "# comment\nname = home-gw\nport = 9500 # trailing\ndata = /tmp/x\nkeep_minutes = 3\nfake_console = true\n",
        )
        .unwrap();
        assert_eq!(s.name, "home-gw");
        assert_eq!(s.port, 9500);
        assert_eq!(s.data, PathBuf::from("/tmp/x"));
        assert_eq!(s.keep_minutes, 3);
        assert!(s.fake_console);
        assert!(Settings::parse("port = x").is_err());
        assert!(Settings::parse("nope = 1").is_err());
        assert!(Settings::parse("just text").is_err());
    }

    #[test]
    fn the_id_sticks() {
        let dir = std::env::temp_dir().join(format!("gw-id-{}", std::process::id()));
        let a = gateway_id(&dir).unwrap();
        let b = gateway_id(&dir).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        fs::remove_dir_all(&dir).unwrap();
    }
}
