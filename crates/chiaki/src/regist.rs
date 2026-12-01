// SPDX-License-Identifier: AGPL-3.0-only
//! Registration ("Link Device"): trades the 8-digit PIN the console shows
//! under Settings → System → Remote Play → Link Device for the keys that
//! sessions and wakeup need.

use std::ffi::{CString, c_char, c_void};
use std::fmt;
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender};
use std::time::Duration;

use crate::{Error, Log, sys};

/// Length of a PSN account ID (`CHIAKI_PSN_ACCOUNT_ID_SIZE`).
pub const PSN_ACCOUNT_ID_SIZE: usize = sys::CHIAKI_PSN_ACCOUNT_ID_SIZE as usize;

/// Decodes a PSN account ID from its base64 form (12 characters for 8 bytes),
/// as chiaki-ng and its helper scripts print it.
pub fn decode_psn_account_id(base64: &str) -> Option<[u8; PSN_ACCOUNT_ID_SIZE]> {
    let mut out = [0u8; 16];
    let mut len = out.len();
    // SAFETY: in/out pointers and lengths describe valid buffers; chiaki
    // checks the output size.
    let err = unsafe {
        sys::chiaki_base64_decode(
            base64.as_ptr().cast(),
            base64.len(),
            out.as_mut_ptr(),
            &mut len,
        )
    };
    if err != sys::CHIAKI_ERR_SUCCESS || len != PSN_ACCOUNT_ID_SIZE {
        return None;
    }
    out[..PSN_ACCOUNT_ID_SIZE].try_into().ok()
}

/// What registration returns. `regist_key` and `rp_key` are secrets: whoever
/// holds them can start Remote Play on the console as this user.
#[derive(Clone, PartialEq, Eq)]
pub struct RegisteredHost {
    pub target: sys::ChiakiTarget,
    pub server_mac: [u8; 6],
    pub server_nickname: String,
    /// `rp_regist_key`: hex text, NUL-padded to 16 bytes.
    pub regist_key: [u8; 16],
    pub rp_key_type: u32,
    /// `rp_key`; the session's connect info calls it "morning".
    pub rp_key: [u8; 16],
    pub console_pin: u32,
}

impl RegisteredHost {
    pub fn is_ps5(&self) -> bool {
        self.target >= sys::CHIAKI_TARGET_PS5_UNKNOWN
    }

    /// The console's MAC as lowercase hex, which matches the host ID that
    /// discovery reports (case aside).
    pub fn mac_hex(&self) -> String {
        self.server_mac.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Credential for wakeup packets: the regist key's hex text read as a
    /// number, as chiaki-ng's GUI does.
    pub fn wakeup_credential(&self) -> Option<u64> {
        let end = self
            .regist_key
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.regist_key.len());
        let text = std::str::from_utf8(&self.regist_key[..end]).ok()?;
        if text.is_empty() || text.len() > 8 {
            return None;
        }
        u64::from_str_radix(text, 16).ok()
    }

    fn from_raw(raw: &sys::ChiakiRegisteredHost) -> Self {
        RegisteredHost {
            target: raw.target,
            server_mac: raw.server_mac,
            server_nickname: c_chars_to_string(&raw.server_nickname),
            regist_key: raw.rp_regist_key.map(byte),
            rp_key_type: raw.rp_key_type,
            rp_key: raw.rp_key,
            console_pin: raw.console_pin,
        }
    }
}

impl fmt::Debug for RegisteredHost {
    /// Leaves the keys out.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredHost")
            .field("target", &self.target)
            .field("server_mac", &self.mac_hex())
            .field("server_nickname", &self.server_nickname)
            .field("rp_key_type", &self.rp_key_type)
            .finish_non_exhaustive()
    }
}

/// Reads a NUL-terminated (or full-length) C char array.
pub(crate) fn c_chars_to_string(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| byte(c))
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `c_char` is `i8` on x86_64 and `u8` on aarch64 Linux; either way this
/// keeps the bit pattern.
#[allow(clippy::unnecessary_cast)]
fn byte(c: c_char) -> u8 {
    c as u8
}

/// What to register with.
#[derive(Debug, Clone)]
pub struct RegistRequest {
    /// Console address.
    pub host: String,
    pub ps5: bool,
    pub psn_account_id: [u8; PSN_ACCOUNT_ID_SIZE],
    /// The 8-digit PIN from Link Device.
    pub pin: u32,
}

#[derive(Debug)]
pub enum RegistError {
    Start(Error),
    /// The console refused or gave an unexpected answer; chiaki's log says why.
    Failed,
    Canceled,
    TimedOut,
}

impl fmt::Display for RegistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegistError::Start(e) => write!(f, "could not start registration: {e}"),
            RegistError::Failed => f.write_str("registration failed (wrong PIN or account ID?)"),
            RegistError::Canceled => f.write_str("registration canceled"),
            RegistError::TimedOut => f.write_str("registration timed out"),
        }
    }
}

impl std::error::Error for RegistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RegistError::Start(e) => Some(e),
            _ => None,
        }
    }
}

enum Outcome {
    Success(RegisteredHost),
    Failed,
    Canceled,
}

/// Registers with the console and blocks until it answers or `timeout` passes.
pub fn register(
    request: &RegistRequest,
    log: Arc<Log>,
    timeout: Duration,
) -> Result<RegisteredHost, RegistError> {
    crate::init().map_err(RegistError::Start)?;
    let host = CString::new(request.host.as_str())
        .map_err(|_| RegistError::Start(Error::from_code(sys::CHIAKI_ERR_PARSE_ADDR)))?;
    let info = sys::ChiakiRegistInfo {
        target: if request.ps5 {
            sys::CHIAKI_TARGET_PS5_1
        } else {
            sys::CHIAKI_TARGET_PS4_10
        },
        host: host.as_ptr(),
        broadcast: false,
        psn_online_id: ptr::null(),
        psn_account_id: request.psn_account_id,
        pin: request.pin,
        console_pin: 0,
        holepunch_info: ptr::null_mut(),
        rudp: ptr::null_mut(),
    };

    let (tx, rx) = mpsc::sync_channel::<Outcome>(1);
    let tx = NonNull::from(Box::leak(Box::new(tx)));
    let regist = NonNull::from(Box::leak(Box::<sys::ChiakiRegist>::new_uninit()))
        .cast::<sys::ChiakiRegist>();
    // SAFETY: regist is writable and stays put until fini; chiaki copies info
    // (including the host string); tx and log outlive the regist thread.
    let err = unsafe {
        sys::chiaki_regist_start(
            regist.as_ptr(),
            log.as_ptr(),
            &info,
            Some(regist_cb),
            tx.as_ptr().cast(),
        )
    };
    let result = match Error::check(err) {
        Err(e) => Err(RegistError::Start(e)),
        Ok(()) => {
            let outcome = rx.recv_timeout(timeout);
            // SAFETY: started above. fini joins the thread, so the callback
            // cannot run afterwards.
            unsafe {
                if outcome.is_err() {
                    sys::chiaki_regist_stop(regist.as_ptr());
                }
                sys::chiaki_regist_fini(regist.as_ptr());
            }
            match outcome {
                Ok(Outcome::Success(host)) => Ok(host),
                Ok(Outcome::Failed) => Err(RegistError::Failed),
                Ok(Outcome::Canceled) => Err(RegistError::Canceled),
                Err(_) => Err(RegistError::TimedOut),
            }
        }
    };
    // SAFETY: allocated above; chiaki no longer refers to either.
    unsafe {
        drop(Box::from_raw(
            regist.as_ptr().cast::<MaybeUninit<sys::ChiakiRegist>>(),
        ));
        drop(Box::from_raw(tx.as_ptr()));
    }
    result
}

unsafe extern "C" fn regist_cb(event: *mut sys::ChiakiRegistEvent, user: *mut c_void) {
    // SAFETY: user is the sender from register(), alive until after fini;
    // chiaki passes an event that is valid for the call.
    let (tx, event) = unsafe { (&*user.cast::<SyncSender<Outcome>>(), &*event) };
    let outcome = match event.type_ {
        sys::CHIAKI_REGIST_EVENT_TYPE_FINISHED_SUCCESS if !event.registered_host.is_null() => {
            // SAFETY: checked non-null; valid for the call.
            Outcome::Success(RegisteredHost::from_raw(unsafe { &*event.registered_host }))
        }
        sys::CHIAKI_REGIST_EVENT_TYPE_FINISHED_CANCELED => Outcome::Canceled,
        _ => Outcome::Failed,
    };
    let _ = tx.try_send(outcome);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_account_id() {
        assert_eq!(
            decode_psn_account_id("AQIDBAUGBwg="),
            Some([1, 2, 3, 4, 5, 6, 7, 8])
        );
        assert_eq!(decode_psn_account_id("AQIDBA=="), None, "too short");
        assert_eq!(decode_psn_account_id("AQIDBAUGBwgJ"), None, "too long");
        assert_eq!(decode_psn_account_id("not base64!"), None);
    }

    #[test]
    fn wakeup_credential_reads_hex_key() {
        let mut host = RegisteredHost {
            target: sys::CHIAKI_TARGET_PS5_1,
            server_mac: [0x70, 0x66, 0x2a, 0x1b, 0x2c, 0x3d],
            server_nickname: "PS5".into(),
            regist_key: [0; 16],
            rp_key_type: 0,
            rp_key: [0; 16],
            console_pin: 0,
        };
        host.regist_key[..8].copy_from_slice(b"deadbeef");
        assert_eq!(host.wakeup_credential(), Some(0xdead_beef));
        assert_eq!(host.mac_hex(), "70662a1b2c3d");
        assert!(host.is_ps5());
        let debug = format!("{host:?}");
        assert!(
            !debug.contains("dead") && debug.contains("70662a1b2c3d"),
            "Debug must not print keys: {debug}"
        );
    }
}
