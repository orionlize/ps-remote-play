// SPDX-License-Identifier: AGPL-3.0-only
//! Registrations on disk: one `key = value` file per console under
//! `$XDG_CONFIG_HOME/ps-streaming/hosts/<mac>.conf`.
//!
//! The files hold the Remote Play keys, so the directory is kept at 0700 and
//! the files at 0600, and nothing here prints a key.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use chiaki::regist::RegisteredHost;
use chiaki::sys;
use gwproto::api::Pairing;

/// A stored registration.
pub struct Saved {
    pub host: RegisteredHost,
    /// Address the console was registered at, used when none is given.
    pub addr: Option<String>,
    /// The PS5 user's login passcode, if it has one and it was remembered:
    /// sent when the console asks for it at login, so a locked console
    /// unlocks without asking. Digits as typed (it may start with 0).
    pub login_pin: Option<String>,
    /// The user's note on the console (备注), one line.
    pub note: Option<String>,
    pub path: PathBuf,
}

impl Saved {
    /// The pairing as it goes to a gateway (`Request::Import`), keys and
    /// all: only for sending there.
    pub fn to_wire(&self) -> Pairing {
        Pairing {
            mac: self.host.mac_hex(),
            name: self.host.server_nickname.clone(),
            target: self.host.target,
            regist_key: hex(&self.host.regist_key),
            rp_key_type: self.host.rp_key_type,
            rp_key: hex(&self.host.rp_key),
            console_pin: self.host.console_pin,
            addr: self.addr.clone(),
            login_pin: self.login_pin.clone(),
            note: self.note.clone(),
        }
    }
}

/// A registration and what goes with it, before it is saved.
pub struct Record {
    pub host: RegisteredHost,
    pub addr: Option<String>,
    pub login_pin: Option<String>,
    pub note: Option<String>,
}

/// A pairing another device sent, checked as strictly as a file is read.
/// Its text ends up in a `key = value` file, so nothing in it may start a
/// line of its own.
pub fn from_wire(p: &Pairing) -> Result<Record> {
    let mac = normalize_mac(&p.mac)?;
    let server_mac = unhex(&mac).ok_or_else(|| anyhow!("not a MAC address: {:?}", p.mac))?;
    let regist_key =
        unhex(p.regist_key.trim()).ok_or_else(|| anyhow!("regist_key: 32 hex digits"))?;
    let rp_key = unhex(p.rp_key.trim()).ok_or_else(|| anyhow!("rp_key: 32 hex digits"))?;
    let addr = match p.addr.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        Some(a)
            if a.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".:-_[]%".contains(&b)) =>
        {
            Some(a.to_owned())
        }
        Some(_) => bail!("addr: an IP address or host name"),
        None => None,
    };
    let login_pin = match p.login_pin.as_deref() {
        Some(pin) => Some(
            parse_login_pin(pin)
                .ok_or_else(|| anyhow!("login_pin: 4 digits"))?
                .to_owned(),
        ),
        None => None,
    };
    let name = p
        .name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned();
    Ok(Record {
        host: RegisteredHost {
            target: p.target,
            server_mac,
            server_nickname: name,
            regist_key,
            rp_key_type: p.rp_key_type,
            rp_key,
            console_pin: p.console_pin,
        },
        addr,
        login_pin,
        note: p.note.as_deref().and_then(crate::console_note),
    })
}

/// A PS5 login passcode: 4 digits. Returns it trimmed.
pub fn parse_login_pin(text: &str) -> Option<&str> {
    let text = text.trim();
    (text.len() == 4 && text.bytes().all(|b| b.is_ascii_digit())).then_some(text)
}

pub fn dir() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(v) => PathBuf::from(v),
        None => PathBuf::from(
            std::env::var_os("HOME").context("neither XDG_CONFIG_HOME nor HOME is set")?,
        )
        .join(".config"),
    };
    Ok(base.join("ps-streaming").join("hosts"))
}

/// Lowercase hex without separators, as used in file names. Accepts
/// discovery's uppercase host ID and colon or dash separated MACs.
pub fn normalize_mac(mac: &str) -> Result<String> {
    let hex: String = mac
        .chars()
        .filter(|c| !matches!(c, ':' | '-'))
        .collect::<String>()
        .to_ascii_lowercase();
    if hex.len() != 12 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("not a MAC address: {mac:?}");
    }
    Ok(hex)
}

/// Registrations in one directory: this computer's (`Store::default`) or,
/// on the gateway, its data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// `$XDG_CONFIG_HOME/ps-streaming/hosts`, which `probe` and the client
    /// share.
    pub fn default_location() -> Result<Store> {
        Ok(Store { dir: dir()? })
    }

    pub fn at(dir: impl Into<PathBuf>) -> Store {
        Store { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn save(&self, host: &RegisteredHost, addr: &str) -> Result<PathBuf> {
        save_in(&self.dir, host, addr, None, None)
    }

    /// Saves a registration with its address and login passcode, as
    /// another device had them; it replaces one for the same console.
    pub fn save_record(&self, record: &Record) -> Result<PathBuf> {
        save_in(
            &self.dir,
            &record.host,
            record.addr.as_deref().unwrap_or(""),
            record.login_pin.as_deref(),
            record.note.as_deref(),
        )
    }

    pub fn forget(&self, mac: &str) -> Result<bool> {
        forget_in(&self.dir, mac)
    }

    pub fn list(&self) -> Result<Vec<Saved>> {
        list_in(&self.dir)
    }

    pub fn load(&self, mac: &str) -> Result<Saved> {
        load_in(&self.dir, mac)
    }

    pub fn set_login_pin(&self, mac: &str, pin: Option<&str>) -> Result<()> {
        set_login_pin_in(&self.dir, mac, pin)
    }

    pub fn edit(&self, mac: &str, name: Option<&str>, note: Option<&str>) -> Result<()> {
        edit_in(&self.dir, mac, name, note)
    }
}

/// Saves a new registration. Pairing again starts over: a remembered login
/// passcode goes with the old one.
pub fn save(host: &RegisteredHost, addr: &str) -> Result<PathBuf> {
    save_in(&dir()?, host, addr, None, None)
}

/// Remembers the console user's login passcode, or forgets it (`None`).
pub fn set_login_pin(mac: &str, pin: Option<&str>) -> Result<()> {
    set_login_pin_in(&dir()?, mac, pin)
}

/// Changes a paired console's name and note. `None` keeps what it has;
/// an empty note removes it, an empty name is refused.
pub fn edit(mac: &str, name: Option<&str>, note: Option<&str>) -> Result<()> {
    edit_in(&dir()?, mac, name, note)
}

fn edit_in(dir: &Path, mac: &str, name: Option<&str>, note: Option<&str>) -> Result<()> {
    let mut saved = load_in(dir, mac)?;
    if let Some(name) = name {
        saved.host.server_nickname =
            crate::console_name(name).ok_or_else(|| anyhow!("a name can't be empty"))?;
    }
    if let Some(note) = note {
        saved.note = crate::console_note(note);
    }
    save_in(
        dir,
        &saved.host,
        saved.addr.as_deref().unwrap_or(""),
        saved.login_pin.as_deref(),
        saved.note.as_deref(),
    )?;
    Ok(())
}

fn set_login_pin_in(dir: &Path, mac: &str, pin: Option<&str>) -> Result<()> {
    let pin = match pin {
        Some(p) => Some(parse_login_pin(p).ok_or_else(|| anyhow!("a login passcode is 4 digits"))?),
        None => None,
    };
    let saved = load_in(dir, mac)?;
    if saved.login_pin.as_deref() == pin {
        return Ok(());
    }
    save_in(
        dir,
        &saved.host,
        saved.addr.as_deref().unwrap_or(""),
        pin,
        saved.note.as_deref(),
    )?;
    Ok(())
}

fn save_in(
    dir: &Path,
    host: &RegisteredHost,
    addr: &str,
    login_pin: Option<&str>,
    note: Option<&str>,
) -> Result<PathBuf> {
    let dir = dir.to_owned();
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;

    let mac = host.mac_hex();
    let path = dir.join(format!("{mac}.conf"));
    let tmp = dir.join(format!(".{mac}.conf.tmp"));
    let _ = fs::remove_file(&tmp);
    let mut text = format!(
        "# ps-streaming registration. Secret: whoever has this file can start\n\
         # Remote Play on the console as the registered user.\n\
         nickname = {}\nmac = {mac}\ntarget = {}\nregist_key = {}\nrp_key_type = {}\nrp_key = {}\n\
         console_pin = {}\naddr = {addr}\n",
        host.server_nickname.replace('\n', " "),
        host.target,
        hex(&host.regist_key),
        host.rp_key_type,
        hex(&host.rp_key),
        host.console_pin,
    );
    if let Some(pin) = login_pin {
        text.push_str(&format!("login_pin = {pin}\n"));
    }
    if let Some(note) = note.and_then(crate::console_note) {
        text.push_str(&format!("note = {note}\n"));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Deletes a registration. Returns false if there was none. The console
/// keeps listing this computer under Link Device until it is removed there.
pub fn forget(mac: &str) -> Result<bool> {
    forget_in(&dir()?, mac)
}

fn forget_in(dir: &Path, mac: &str) -> Result<bool> {
    let path = dir.join(format!("{}.conf", normalize_mac(mac)?));
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("deleting {}", path.display())),
    }
}

pub fn list() -> Result<Vec<Saved>> {
    list_in(&dir()?)
}

fn list_in(dir: &Path) -> Result<Vec<Saved>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut saved = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let is_conf = path.extension().is_some_and(|e| e == "conf")
            && !path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'));
        if is_conf {
            saved.push(read(&path)?);
        }
    }
    saved.sort_by(|a, b| a.host.server_nickname.cmp(&b.host.server_nickname));
    Ok(saved)
}

pub fn load(mac: &str) -> Result<Saved> {
    load_in(&dir()?, mac)
}

fn load_in(dir: &Path, mac: &str) -> Result<Saved> {
    let path = dir.join(format!("{}.conf", normalize_mac(mac)?));
    if !path.exists() {
        bail!(
            "no registration for {mac} (expected {}); pair it first",
            path.display()
        );
    }
    read(&path)
}

fn read(path: &Path) -> Result<Saved> {
    let mode = fs::metadata(path)?.permissions().mode();
    if mode & 0o077 != 0 {
        log::warn!(
            "{} is readable by others (mode {:o}); run chmod 600 on it",
            path.display(),
            mode & 0o777
        );
    }
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse(&text)
        .with_context(|| format!("parsing {}", path.display()))
        .map(|(host, addr, login_pin, note)| Saved {
            host,
            addr,
            login_pin,
            note,
            path: path.to_owned(),
        })
}

type Parsed = (
    RegisteredHost,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn parse(text: &str) -> Result<Parsed> {
    let mut host = RegisteredHost {
        target: sys::CHIAKI_TARGET_PS5_UNKNOWN,
        server_mac: [0; 6],
        server_nickname: String::new(),
        regist_key: [0; 16],
        rp_key_type: 0,
        rp_key: [0; 16],
        console_pin: 0,
    };
    let (mut have_mac, mut have_target, mut have_regist_key, mut have_rp_key) =
        (false, false, false, false);
    let (mut addr, mut login_pin, mut note) = (None, None, None);
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| anyhow!("line {}: expected key = value", n + 1))?;
        let value = value.trim();
        let bad = |what: &str| anyhow!("line {}: bad {what}", n + 1);
        match key.trim() {
            "nickname" => host.server_nickname = value.to_owned(),
            "mac" => {
                host.server_mac = unhex(&normalize_mac(value)?).ok_or_else(|| bad("mac"))?;
                have_mac = true;
            }
            "target" => {
                host.target = value.parse().map_err(|_| bad("target"))?;
                have_target = true;
            }
            "regist_key" => {
                host.regist_key = unhex(value).ok_or_else(|| bad("regist_key"))?;
                have_regist_key = true;
            }
            "rp_key_type" => host.rp_key_type = value.parse().map_err(|_| bad("rp_key_type"))?,
            "rp_key" => {
                host.rp_key = unhex(value).ok_or_else(|| bad("rp_key"))?;
                have_rp_key = true;
            }
            "console_pin" => host.console_pin = value.parse().map_err(|_| bad("console_pin"))?,
            "addr" => addr = Some(value.to_owned()).filter(|a| !a.is_empty()),
            // Only a convenience: a bad one is dropped, not the pairing.
            "login_pin" => match parse_login_pin(value) {
                Some(pin) => login_pin = Some(pin.to_owned()),
                None => log::warn!("line {}: login_pin is not 4 digits; ignored", n + 1),
            },
            "note" => note = crate::console_note(value),
            other => log::warn!("line {}: unknown key {other:?}", n + 1),
        }
    }
    for (present, key) in [
        (have_mac, "mac"),
        (have_target, "target"),
        (have_regist_key, "regist_key"),
        (have_rp_key, "rp_key"),
    ] {
        if !present {
            bail!("missing {key}");
        }
    }
    Ok((host, addr, login_pin, note))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> RegisteredHost {
        let mut regist_key = [0u8; 16];
        regist_key[..8].copy_from_slice(b"0a1b2c3d");
        RegisteredHost {
            target: sys::CHIAKI_TARGET_PS5_1,
            server_mac: [0x70, 0x66, 0x2a, 0x1b, 0x2c, 0x3d],
            server_nickname: "PS5-123".into(),
            regist_key,
            rp_key_type: 2,
            rp_key: [0xab; 16],
            console_pin: 0,
        }
    }

    #[test]
    fn save_and_load_round_trip() {
        let tmp = std::env::temp_dir().join(format!("consoles-store-test-{}", std::process::id()));
        // SAFETY: test-only; no other thread in this test binary reads the
        // environment concurrently with this write.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &tmp) };
        let host = sample();
        let path = save(&host, "192.168.1.50").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        save(&host, "192.168.1.51").unwrap(); // overwrite

        let saved = load("70:66:2A:1B:2C:3D").unwrap();
        assert_eq!(saved.host, host);
        assert_eq!(saved.addr.as_deref(), Some("192.168.1.51"));
        assert_eq!(list().unwrap().len(), 1);

        assert!(forget("70662a1b2c3d").unwrap());
        assert!(!forget("70662a1b2c3d").unwrap(), "already gone");
        assert!(list().unwrap().is_empty());
        assert!(load("70662a1b2c3d").is_err());
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn a_store_keeps_to_its_directory() {
        let tmp = std::env::temp_dir().join(format!("consoles-store-at-{}", std::process::id()));
        let store = Store::at(tmp.join("gw"));
        assert!(store.list().unwrap().is_empty());
        store.save(&sample(), "10.0.0.2").unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(
            store.load("70662a1b2c3d").unwrap().addr.as_deref(),
            Some("10.0.0.2")
        );
        assert!(store.forget("70662a1b2c3d").unwrap());
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn a_login_passcode_is_remembered_until_forgotten_or_paired_again() {
        let tmp = std::env::temp_dir().join(format!("consoles-store-pin-{}", std::process::id()));
        let store = Store::at(&tmp);
        store.save(&sample(), "10.0.0.2").unwrap();
        assert_eq!(store.load("70662a1b2c3d").unwrap().login_pin, None);
        // A leading zero stays.
        store.set_login_pin("70662a1b2c3d", Some(" 0427 ")).unwrap();
        let saved = store.load("70662a1b2c3d").unwrap();
        assert_eq!(saved.login_pin.as_deref(), Some("0427"));
        assert_eq!(saved.host, sample(), "the keys stay");
        assert_eq!(saved.addr.as_deref(), Some("10.0.0.2"));
        assert_eq!(
            fs::metadata(&saved.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(store.set_login_pin("70662a1b2c3d", Some("123")).is_err());
        assert!(store.set_login_pin("70662a1b2c3d", Some("12a4")).is_err());
        assert!(
            store.set_login_pin("cafe00000001", Some("1234")).is_err(),
            "not paired"
        );
        store.set_login_pin("70662a1b2c3d", None).unwrap();
        assert_eq!(store.load("70662a1b2c3d").unwrap().login_pin, None);
        store.set_login_pin("70662a1b2c3d", Some("1234")).unwrap();
        store.save(&sample(), "10.0.0.2").unwrap();
        assert_eq!(store.load("70662a1b2c3d").unwrap().login_pin, None);
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn an_edit_keeps_the_keys_and_the_passcode() {
        let tmp = std::env::temp_dir().join(format!("consoles-store-name-{}", std::process::id()));
        let store = Store::at(&tmp);
        store.save(&sample(), "10.0.0.2").unwrap();
        store.set_login_pin("70662a1b2c3d", Some("0427")).unwrap();
        store
            .edit(
                "70662a1b2c3d",
                Some("  客厅\n PS5 "),
                Some(" 楼下电视\n那台 "),
            )
            .unwrap();
        let saved = store.load("70662a1b2c3d").unwrap();
        assert_eq!(saved.host.server_nickname, "客厅 PS5");
        assert_eq!(saved.note.as_deref(), Some("楼下电视 那台"));
        // A passcode saved later keeps the note; an empty note goes.
        store.set_login_pin("70662a1b2c3d", Some("0427")).unwrap();
        assert_eq!(
            store.load("70662a1b2c3d").unwrap().note.as_deref(),
            Some("楼下电视 那台")
        );
        store.edit("70662a1b2c3d", None, Some("")).unwrap();
        assert_eq!(store.load("70662a1b2c3d").unwrap().note, None);
        assert_eq!(saved.host.rp_key, sample().rp_key);
        assert_eq!(saved.login_pin.as_deref(), Some("0427"));
        assert_eq!(saved.addr.as_deref(), Some("10.0.0.2"));
        assert!(
            store.edit("70662a1b2c3d", Some("  "), None).is_err(),
            "empty"
        );
        assert!(
            store.edit("cafe00000001", Some("x"), None).is_err(),
            "not paired"
        );
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn a_pairing_crosses_to_another_store_whole() {
        let tmp = std::env::temp_dir().join(format!("consoles-store-wire-{}", std::process::id()));
        let here = Store::at(tmp.join("client"));
        let gateway = Store::at(tmp.join("gateway"));
        here.save(&sample(), "192.168.1.23").unwrap();
        here.set_login_pin("70662a1b2c3d", Some("0427")).unwrap();

        let wire = here.load("70662a1b2c3d").unwrap().to_wire();
        let record = from_wire(&wire).unwrap();
        let path = gateway.save_record(&record).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let there = gateway.load("70662a1b2c3d").unwrap();
        assert_eq!(there.host, sample());
        assert_eq!(there.addr.as_deref(), Some("192.168.1.23"));
        assert_eq!(there.login_pin.as_deref(), Some("0427"));
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn a_pairing_from_the_wire_is_checked() {
        let good = Saved {
            host: sample(),
            addr: Some("10.0.0.2".into()),
            login_pin: None,
            note: Some("楼下".into()),
            path: PathBuf::new(),
        }
        .to_wire();
        assert_eq!(from_wire(&good).unwrap().note.as_deref(), Some("楼下"));
        assert!(from_wire(&good).is_ok());
        let bad = |change: fn(&mut Pairing)| {
            let mut p = good.clone();
            change(&mut p);
            from_wire(&p).is_err()
        };
        assert!(bad(|p| p.mac = "70662a1b2c".into()));
        assert!(bad(|p| p.regist_key.truncate(30)));
        assert!(bad(|p| p.rp_key = "zz".repeat(16)));
        assert!(bad(|p| p.login_pin = Some("123".into())));
        // Nothing may add a line to the file.
        assert!(bad(|p| p.addr = Some("10.0.0.2\nrp_key = 00".into())));
        let mut p = good.clone();
        p.name = "客厅\nrp_key = 00".into();
        assert_eq!(
            from_wire(&p).unwrap().host.server_nickname,
            "客厅 rp_key = 00"
        );
        p.addr = Some(" ".into());
        assert_eq!(from_wire(&p).unwrap().addr, None);
    }

    #[test]
    fn rejects_incomplete_files() {
        assert!(parse("mac = 70662a1b2c3d\ntarget = 1000100\n").is_err());
        assert!(parse("mac = nope\n").is_err());
        assert_eq!(parse_login_pin(" 0042 "), Some("0042"));
        assert_eq!(parse_login_pin("12345"), None);
        assert!(normalize_mac("AABBCCDDEEFF").unwrap() == "aabbccddeeff");
        assert!(normalize_mac("aabbccddee").is_err());
    }
}
