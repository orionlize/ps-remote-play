// SPDX-License-Identifier: AGPL-3.0-only
use std::ffi::CStr;
use std::fmt;

use crate::sys;

/// A failed `ChiakiErrorCode` (never `CHIAKI_ERR_SUCCESS`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Error(sys::ChiakiErrorCode);

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// Wraps a failure code; `code` must not be `CHIAKI_ERR_SUCCESS`.
    pub(crate) fn from_code(code: sys::ChiakiErrorCode) -> Self {
        debug_assert_ne!(code, sys::CHIAKI_ERR_SUCCESS);
        Error(code)
    }

    pub(crate) fn check(code: sys::ChiakiErrorCode) -> Result<()> {
        if code == sys::CHIAKI_ERR_SUCCESS {
            Ok(())
        } else {
            Err(Error(code))
        }
    }

    pub fn code(self) -> sys::ChiakiErrorCode {
        self.0
    }

    pub fn message(self) -> &'static str {
        // SAFETY: chiaki_error_string returns a static string for any code.
        unsafe { CStr::from_ptr(sys::chiaki_error_string(self.0)) }
            .to_str()
            .unwrap_or("(invalid error string)")
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (chiaki error {})", self.message(), self.0)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Error({}: {})", self.0, self.message())
    }
}

impl std::error::Error for Error {}
