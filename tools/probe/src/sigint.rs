// SPDX-License-Identifier: AGPL-3.0-only
//! Ctrl-C as a flag, so a stream can be stopped cleanly instead of leaving
//! the console waiting for a client that is gone.

use std::sync::atomic::{AtomicBool, Ordering};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_: libc::c_int) {
    // Only async-signal-safe work here: one atomic store.
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Routes SIGINT to [`interrupted`]. A second Ctrl-C still kills the
/// process (SA_RESETHAND).
pub fn install() {
    // SAFETY: sigaction with a handler that only stores to an atomic.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_sigint as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESETHAND;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut()) != 0 {
            log::warn!(
                "could not install the SIGINT handler: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}
