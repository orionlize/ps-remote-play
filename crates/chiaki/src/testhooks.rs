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
    }
}
