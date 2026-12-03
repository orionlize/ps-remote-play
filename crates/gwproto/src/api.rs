// SPDX-License-Identifier: AGPL-3.0-only
//! What the gateway and its clients say to each other, as JSON:
//!
//! - The control connection (TCP, [`PORT`]): one request per line, one
//!   response per line. Listing consoles, waking, pairing, and opening a
//!   stream, which hands out the attachment and token the media datagrams
//!   then use (same port, UDP).
//! - Messages inside the media stream ([`GatewayMsg`], [`ClientMsg`]),
//!   carried reliably by `wire::Body::Msg`.
//!
//! There is no authentication (FR-CON-05): whoever reaches the gateway, at
//! home or through the tailnet, may use it.

use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The gateway's port, TCP for control and UDP for media.
pub const PORT: u16 = 9420;
/// Longest control line accepted.
pub const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    H264,
    H265,
    H265Hdr,
}

/// A console session's stream profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    pub codec: Codec,
}

/// What a client asks for; None fields are "auto": the gateway measures the
/// way to the client and decides (FR-AV-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProfileRequest {
    /// 1080, 720, 540 or 360.
    pub lines: Option<u32>,
    /// 30 or 60.
    pub fps: Option<u32>,
    pub kbps: Option<u32>,
    pub codec: Option<Codec>,
}

/// How much parity to send (the presets' FEC column).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protection {
    Low,
    #[default]
    Adaptive,
    High,
}

/// How the client reaches the gateway, as the client sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathHint {
    Lan,
    Direct,
    PeerRelay,
    Derp,
    /// Tailscale, but which way is unknown.
    Tailscale,
    Tunnel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamRequest {
    /// The console, by MAC (12 hex digits).
    pub mac: String,
    /// Identifies the device across connections: takeover is by device.
    pub device_id: String,
    /// Shown to whoever else wants the console.
    pub device_name: String,
    #[serde(default)]
    pub profile: ProfileRequest,
    #[serde(default)]
    pub protection: Protection,
    pub path: Option<PathHint>,
    /// Take the console from the device that has it.
    #[serde(default)]
    pub takeover: bool,
    /// How long the gateway keeps the console session after this client
    /// goes (FR-INT-05); None: the gateway's own setting.
    #[serde(default)]
    pub keep_minutes: Option<u32>,
}

/// A pairing made on another device (the client's, `probe`'s), handed to
/// the gateway to keep (`Request::Import`): the same Remote Play keys then
/// work from both. They are secret, so this prints without them, and the
/// gateway never sends a pairing back.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pairing {
    /// 12 hex digits.
    pub mac: String,
    /// The console's name.
    pub name: String,
    /// chiaki's target: the console and its firmware generation.
    pub target: u32,
    /// 16 bytes, hex.
    pub regist_key: String,
    pub rp_key_type: u32,
    /// 16 bytes, hex.
    pub rp_key: String,
    pub console_pin: u32,
    /// Where it was paired.
    #[serde(default)]
    pub addr: Option<String>,
    /// The console user's login passcode, if remembered there.
    #[serde(default)]
    pub login_pin: Option<String>,
    /// The user's note on the console (备注).
    #[serde(default)]
    pub note: Option<String>,
}

impl fmt::Debug for Pairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pairing")
            .field("mac", &self.mac)
            .field("name", &self.name)
            .field("target", &self.target)
            .field("addr", &self.addr)
            .field("keys", &"<secret>")
            .field("login_pin", &self.login_pin.as_ref().map(|_| "<secret>"))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Hello,
    Consoles,
    /// Wakes a paired console and waits until it's ready.
    Wake {
        mac: String,
    },
    /// Pairs with a console ("Link Device"); the keys stay on the gateway.
    Register {
        addr: String,
        /// Base64 as chiaki-ng shows it, or the numeric user ID.
        account_id: String,
        pin: String,
        /// What to call the console; None keeps the name it gives.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Keeps a pairing made elsewhere, so the gateway needn't pair again.
    /// One the gateway has already is `AlreadyPaired` unless `replace`.
    Import {
        pairing: Pairing,
        #[serde(default)]
        replace: bool,
    },
    Forget {
        mac: String,
    },
    /// Changes a paired console's name and note (备注). None keeps what
    /// it has; an empty note removes it.
    Edit {
        mac: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        note: Option<String>,
    },
    /// Saves the console user's login passcode with the gateway's pairing
    /// (sent when the console asks), or forgets it.
    LoginPin {
        mac: String,
        pin: Option<String>,
    },
    Stream(StreamRequest),
    /// Ends a console's session, kept or not.
    End {
        mac: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerState {
    Ready,
    Standby,
    /// Paired, but not answering discovery.
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub device_id: String,
    pub device_name: String,
    /// A client is streaming it now; otherwise the gateway keeps it.
    pub attached: bool,
    pub seconds: u64,
    /// While kept: seconds until the gateway ends it.
    pub kept_left: Option<u64>,
    pub profile: Option<Profile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleInfo {
    pub mac: String,
    pub name: String,
    /// The user's note on a paired console (备注).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub addr: Option<String>,
    pub state: PowerState,
    pub paired: bool,
    pub ps5: bool,
    pub session: Option<SessionInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    NotFound,
    NotPaired,
    /// Another device is streaming the console; ask again with `takeover`.
    InUse,
    /// The console didn't do what was asked (wake, pair).
    Console,
    /// The console didn't wake in time.
    NotReady,
    /// Pairing: the console said no (wrong PIN or account ID).
    Rejected,
    /// Pairing: the console didn't answer.
    NoAnswer,
    /// Import: the gateway has its own pairing with that console.
    AlreadyPaired,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InUse {
    pub device_name: String,
    pub seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "r", rename_all = "snake_case")]
pub enum Response {
    Hello {
        name: String,
        version: String,
        /// Stable per gateway, to tell two apart.
        id: String,
    },
    Consoles {
        consoles: Vec<ConsoleInfo>,
    },
    Ok,
    Woke {
        ms: u64,
    },
    Registered {
        mac: String,
        name: String,
    },
    Stream {
        /// The attachment, for the media header.
        session: u64,
        /// Hex; proves the attachment in `Hello` datagrams.
        token: String,
        /// UDP port for media.
        port: u16,
        /// The console session was already running (kept or taken over).
        resumed: bool,
    },
    Error {
        code: ErrorCode,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        in_use: Option<InUse>,
    },
}

impl Response {
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Response {
        Response::Error {
            code,
            message: message.into(),
            in_use: None,
        }
    }
}

/// Gateway → client, inside the stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum GatewayMsg {
    /// The stream's profile, when the console session starts or restarts.
    Profile(Profile),
    /// The console is sending.
    Connected,
    /// Parameter sets for the decoder (hex), before the frames that need
    /// them; sent again to each new client.
    CodecHeader {
        hex: String,
    },
    AudioHeader {
        channels: u8,
        bits: u8,
        rate: u32,
        frame_size: u32,
    },
    Rumble {
        left: u8,
        right: u8,
    },
    /// The console asks for its PSN login passcode.
    PinNeeded {
        incorrect: bool,
    },
    /// A bandwidth probe is coming: `count` datagrams under `id`.
    Probe {
        id: u16,
        count: u16,
        kbps: u32,
    },
    /// The way can't carry the stream; a lower profile would (FR-NET-04).
    SuggestDowngrade {
        to: Profile,
        measured_kbps: u32,
    },
    /// The console session is restarting at a new profile.
    Rebuilding {
        to: Profile,
    },
    /// The console session is over.
    Ended {
        reason: Option<String>,
    },
    /// Another device took the console.
    TakenOver {
        by: String,
    },
}

/// Client → gateway, inside the stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Frames (the gateway's numbers) that won't be shown: tell the console
    /// so it stops referencing them.
    Lost {
        first: u32,
        last: u32,
    },
    /// Nothing decodes until a keyframe.
    Keyframe,
    ProbeResult {
        id: u16,
        kbps: u32,
        loss: f32,
    },
    /// Restart the console session at this profile.
    Rebuild(ProfileRequest),
    LoginPin {
        pin: String,
    },
}

pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    serde_json::to_vec(msg).expect("messages serialize")
}

pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Option<T> {
    serde_json::from_slice(bytes).ok()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// "host", "host:port", "[v6]:port": with the default port if none.
pub fn resolve(addr: &str) -> io::Result<SocketAddr> {
    let with_port = if addr.parse::<SocketAddr>().is_ok() || has_port(addr) {
        addr.to_string()
    } else if addr.contains(':') {
        format!("[{addr}]:{PORT}")
    } else {
        format!("{addr}:{PORT}")
    };
    with_port
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{addr} has no address")))
}

fn has_port(addr: &str) -> bool {
    match addr.rsplit_once(':') {
        Some((host, port)) => {
            port.parse::<u16>().is_ok() && (!host.contains(':') || host.starts_with('['))
        }
        None => false,
    }
}

/// One request on a fresh control connection, waiting up to `timeout` for
/// the answer.
pub fn call(addr: SocketAddr, req: &Request, timeout: Duration) -> io::Result<Response> {
    let stream = TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(5)))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut line = encode(req);
    line.push(b'\n');
    (&stream).write_all(&line)?;
    let mut reader = BufReader::new(stream).take(MAX_LINE as u64);
    let mut answer = Vec::new();
    reader.read_until(b'\n', &mut answer)?;
    decode(&answer).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unexpected answer: {}",
                String::from_utf8_lossy(&answer).trim()
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_read_as_documented() {
        let r: Request = serde_json::from_str(r#"{"op":"wake","mac":"aabbccddeeff"}"#).unwrap();
        assert_eq!(
            r,
            Request::Wake {
                mac: "aabbccddeeff".into()
            }
        );
        let r: Request = serde_json::from_str(
            r#"{"op":"stream","mac":"m","device_id":"d","device_name":"laptop","path":"derp"}"#,
        )
        .unwrap();
        let Request::Stream(s) = r else { panic!() };
        assert_eq!(s.profile, ProfileRequest::default());
        assert_eq!(s.protection, Protection::Adaptive);
        assert_eq!(s.path, Some(PathHint::Derp));
        assert!(!s.takeover);
        let text = String::from_utf8(encode(&Response::error(ErrorCode::InUse, "x"))).unwrap();
        assert_eq!(text, r#"{"r":"error","code":"in_use","message":"x"}"#);
    }

    #[test]
    fn messages_round_trip() {
        for m in [
            GatewayMsg::Connected,
            GatewayMsg::CodecHeader {
                hex: hex(&[0, 0, 0, 1, 0x40]),
            },
            GatewayMsg::Profile(Profile {
                width: 1920,
                height: 1080,
                fps: 60,
                kbps: 15_000,
                codec: Codec::H265,
            }),
            GatewayMsg::Ended { reason: None },
        ] {
            assert_eq!(decode::<GatewayMsg>(&encode(&m)), Some(m));
        }
        let m = ClientMsg::Lost { first: 3, last: 5 };
        assert_eq!(decode::<ClientMsg>(&encode(&m)), Some(m));
        assert_eq!(decode::<ClientMsg>(b"{\"t\":\"nope\"}"), None);
    }

    #[test]
    fn a_pairing_prints_without_its_keys() {
        let p = Pairing {
            mac: "aabbccddeeff".into(),
            name: "PS5-123".into(),
            target: 1_000_100,
            regist_key: format!("3061316232633364{}", "0".repeat(16)),
            rp_key_type: 2,
            rp_key: "ab".repeat(16),
            console_pin: 0,
            addr: Some("192.168.1.23".into()),
            login_pin: Some("0427".into()),
            note: None,
        };
        let req = Request::Import {
            pairing: p.clone(),
            replace: false,
        };
        let shown = format!("{req:?}");
        assert!(shown.contains("PS5-123"), "{shown}");
        for secret in [&p.regist_key, &p.rp_key, "0427"] {
            assert!(!shown.contains(secret), "{shown}");
        }
        let line = String::from_utf8(encode(&req)).unwrap();
        assert!(
            line.starts_with(r#"{"op":"import","pairing":{"mac":"aabbccddeeff""#),
            "{line}"
        );
        assert_eq!(decode::<Request>(line.as_bytes()), Some(req));
        // Older senders leave out what has a default.
        let bare = r#"{"op":"import","pairing":{"mac":"m","name":"n","target":1,"regist_key":"k","rp_key_type":2,"rp_key":"r","console_pin":0}}"#;
        let Some(Request::Import { pairing, replace }) = decode::<Request>(bare.as_bytes()) else {
            panic!("{bare}");
        };
        assert!(!replace);
        assert_eq!((pairing.addr, pairing.login_pin), (None, None));
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(
            unhex(&hex(&[0, 1, 0xab, 0xff])),
            Some(vec![0, 1, 0xab, 0xff])
        );
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn addresses_get_the_default_port() {
        assert_eq!(
            resolve("127.0.0.1").unwrap(),
            "127.0.0.1:9420".parse().unwrap()
        );
        assert_eq!(
            resolve("127.0.0.1:80").unwrap(),
            "127.0.0.1:80".parse().unwrap()
        );
        assert_eq!(resolve("::1").unwrap(), "[::1]:9420".parse().unwrap());
        assert_eq!(resolve("[::1]:7").unwrap(), "[::1]:7".parse().unwrap());
    }
}
