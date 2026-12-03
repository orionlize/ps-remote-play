// SPDX-License-Identifier: AGPL-3.0-only
//! Switches for the M0 experiments against a real console (`probe m0`),
//! patched into chiaki by `chiaki-sys`. They act on every session in the
//! process and are off unless set; the client and the gateway never set them.

use crate::sys;

/// Drops every Takion (UDP) packet sessions send, and holds their ctrl (TCP)
/// messages until the cut ends: the console hears nothing from us, as in an
/// outage of the uplink. What the console sends still comes in.
pub fn set_uplink_cut(cut: bool) {
    // SAFETY: an atomic store.
    unsafe { sys::ps_test_set_uplink_cut(cut) }
}

pub fn uplink_cut() -> bool {
    // SAFETY: an atomic load.
    unsafe { sys::ps_test_uplink_cut() }
}

/// Makes congestion reports claim this share of packets lost (0.0 to 1.0;
/// 0.0 reports the real figures).
pub fn set_fake_loss(share: f64) {
    let permille = (share.clamp(0.0, 1.0) * 1000.0).round() as u32;
    // SAFETY: an atomic store.
    unsafe { sys::ps_test_set_fake_loss(permille) }
}

pub fn fake_loss() -> f64 {
    // SAFETY: an atomic load.
    f64::from(unsafe { sys::ps_test_fake_loss() }) / 1000.0
}

/// What the next sessions' LaunchSpec asks for as `afkTimeout` and
/// `afkTimeoutDisconnect`; chiaki-ng always sends 100 for both.
pub fn set_afk_timeouts(afk: u32, afk_disconnect: u32) {
    // SAFETY: atomic stores.
    unsafe { sys::ps_test_set_afk_timeouts(afk, afk_disconnect) }
}

pub fn afk_timeouts() -> (u32, u32) {
    // SAFETY: atomic loads.
    unsafe {
        (
            sys::ps_test_afk_timeout(),
            sys::ps_test_afk_timeout_disconnect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_read_back() {
        assert!(!uplink_cut());
        set_uplink_cut(true);
        assert!(uplink_cut());
        set_uplink_cut(false);
        assert_eq!(fake_loss(), 0.0);
        set_fake_loss(0.25);
        assert_eq!(fake_loss(), 0.25);
        set_fake_loss(7.0);
        assert_eq!(fake_loss(), 1.0);
        set_fake_loss(0.0);
        assert_eq!(afk_timeouts(), (100, 100));
        set_afk_timeouts(1, 2);
        assert_eq!(afk_timeouts(), (1, 2));
        set_afk_timeouts(100, 100);
    }
}
