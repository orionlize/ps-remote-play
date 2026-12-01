// SPDX-License-Identifier: AGPL-3.0-only
//! Safe API over chiaki-ng's PlayStation Remote Play protocol library.
//!
//! Library log output goes to the [`log`](https://docs.rs/log) crate under the
//! target `chiaki`; see [`Log`].

pub mod bitstream;
pub mod controller;
pub mod discovery;
mod error;
mod logging;
pub mod regist;
pub mod session;
pub mod testhooks;

pub use chiaki_sys as sys;
pub use error::{Error, Result};
pub use logging::Log;

use std::sync::OnceLock;

/// Initializes the library (FEC tables, RNG seed). Wrappers in this crate call
/// it themselves; only the first call does any work.
pub fn init() -> Result<()> {
    static INIT: OnceLock<Result<()>> = OnceLock::new();
    // SAFETY: no preconditions; OnceLock ensures it runs once.
    *INIT.get_or_init(|| Error::check(unsafe { sys::chiaki_lib_init() }))
}
