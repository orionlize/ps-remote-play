// SPDX-License-Identifier: AGPL-3.0-only
use std::cell::UnsafeCell;
use std::ffi::{CStr, c_char, c_void};

use crate::sys;

/// A `ChiakiLog` that forwards library messages to the `log` crate under the
/// target `chiaki`.
///
/// chiaki objects keep a raw pointer to their log, so wrappers hold it in an
/// `Arc<Log>` for as long as they live. Levels map as ERROR→Error,
/// WARNING→Warn, INFO→Info, VERBOSE→Debug, DEBUG→Trace.
pub struct Log {
    raw: Box<UnsafeCell<sys::ChiakiLog>>,
}

// SAFETY: chiaki only reads the struct after chiaki_log_init, and the callback
// is thread-safe (the `log` crate is).
unsafe impl Send for Log {}
unsafe impl Sync for Log {}

impl Log {
    /// Captures `log::max_level()` when called, so set up the logger first:
    /// chiaki skips formatting the levels this filters out.
    pub fn new() -> Self {
        let raw = Box::new(UnsafeCell::new(sys::ChiakiLog::default()));
        // SAFETY: raw points to a live ChiakiLog; the callback is a valid ChiakiLogCb.
        unsafe {
            sys::chiaki_log_init(
                raw.get(),
                level_mask(log::max_level()),
                Some(log_cb),
                std::ptr::null_mut(),
            )
        };
        Log { raw }
    }

    pub(crate) fn as_ptr(&self) -> *mut sys::ChiakiLog {
        self.raw.get()
    }
}

impl Default for Log {
    fn default() -> Self {
        Self::new()
    }
}

fn level_mask(max: log::LevelFilter) -> u32 {
    use log::LevelFilter::*;
    match max {
        Off => 0,
        Error => sys::CHIAKI_LOG_ERROR,
        Warn => sys::CHIAKI_LOG_ERROR | sys::CHIAKI_LOG_WARNING,
        Info => sys::CHIAKI_LOG_ERROR | sys::CHIAKI_LOG_WARNING | sys::CHIAKI_LOG_INFO,
        Debug => sys::CHIAKI_LOG_ALL & !sys::CHIAKI_LOG_DEBUG,
        Trace => sys::CHIAKI_LOG_ALL,
    }
}

unsafe extern "C" fn log_cb(level: sys::ChiakiLogLevel, msg: *const c_char, _user: *mut c_void) {
    if msg.is_null() {
        return;
    }
    // SAFETY: chiaki passes a NUL-terminated message that is valid for the call.
    let msg = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
    let level = match level {
        sys::CHIAKI_LOG_ERROR => log::Level::Error,
        sys::CHIAKI_LOG_WARNING => log::Level::Warn,
        sys::CHIAKI_LOG_INFO => log::Level::Info,
        sys::CHIAKI_LOG_VERBOSE => log::Level::Debug,
        _ => log::Level::Trace,
    };
    log::log!(target: "chiaki", level, "{}", msg.trim_end());
}
