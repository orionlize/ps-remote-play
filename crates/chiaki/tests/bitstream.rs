// SPDX-License-Identifier: AGPL-3.0-only
//! Slice-header parsing and the reference tracker, on PS5 HEVC samples
//! from chiaki-ng's own tests.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chiaki::Log;
use chiaki::bitstream::{Bitstream, RefTracker, SliceType, Verdict};
use chiaki::session::Codec;

const HEADER: &[u8] = &[
    0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00,
    0xb0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x96, 0x0a, 0xc0, 0x90, 0x00, 0x00, 0x00, 0x01,
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x96, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xcb, 0xc2, 0xb9, 0x24, 0x29, 0x52, 0x70, 0x16,
    0xa0, 0x20, 0x20, 0x20, 0x80, 0x00, 0x07, 0xd2, 0x00, 0x01, 0xd4, 0xc0, 0x20, 0xe5, 0xa1, 0xe3,
    0xd0, 0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xc0, 0xf3, 0xc0, 0x4c, 0x90,
];

/// An IDR slice.
const SLICE_I: &[u8] = &[
    0x00, 0x00, 0x00, 0x01, 0x28, 0x01, 0xac, 0x25, 0xcf, 0x83, 0xff, 0x23, 0x54, 0xab, 0x5c, 0xf5,
    0x7a, 0x06, 0x7c, 0x3f, 0x31, 0x9b, 0xe6, 0x10, 0x57, 0xe8, 0x0e, 0xcf, 0xdd, 0xda, 0xdb, 0x3f,
];

/// A P slice with nine earlier frames to choose from, using the one just
/// before.
const SLICE_P9: &[u8] = &[
    0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xd2, 0x85, 0x7a, 0xaa, 0xa6, 0x08, 0x60, 0x13, 0x55, 0x17,
    0x6b, 0x71, 0x72, 0xf9, 0x6e, 0xd4, 0xf2, 0x66, 0x78, 0x0c, 0x12, 0xe7, 0x79, 0xf0, 0xbc, 0xc9,
];

fn log() -> Arc<Log> {
    Arc::new(Log::new())
}

#[test]
fn ps5_slices_parse() {
    let mut b = Bitstream::new(Codec::H265, log());
    assert!(b.header(HEADER));
    let s = b.slice(SLICE_I).unwrap();
    assert_eq!(s.kind, SliceType::I);
    let s = b.slice(SLICE_P9).unwrap();
    assert_eq!((s.kind, s.reference_frame), (SliceType::P, 0));
    let mut p = SLICE_P9.to_vec();
    assert!(b.set_reference_frame(&mut p, 4));
    assert_eq!(p.len(), SLICE_P9.len());
    assert_eq!(b.slice(&p).unwrap().reference_frame, 4);
    assert!(!b.set_reference_frame(&mut p, 10));
}

#[test]
fn malformed_input_ends() {
    // Parameter sets cut short: the parser used to read zeros past the end
    // for ever.
    let short: &[u8] = &[
        0, 0, 0, 1, 0x40, 0x01, 0xc, 0, 0, 0, 1, 0x42, 0x01, 1, 0, 0, 0, 1, 0x44, 0x01, 0xc0,
    ];
    let started = Instant::now();
    let mut b = Bitstream::new(Codec::H265, log());
    let _ = b.header(short);
    let _ = b.header(&[0, 0, 0, 1, 0x42, 0x01, 0, 0, 0, 0]);
    assert!(b.header(HEADER));
    let _ = b.slice(&[0, 0, 0, 1, 0x02, 0x01]);
    let _ = b.slice(&[0, 0, 0, 1, 0x02, 0x01, 0, 0, 0, 0, 0]);
    let mut p = vec![0, 0, 0, 1, 0x02, 0x01, 0xd2];
    let _ = b.set_reference_frame(&mut p, 1);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_lost_reference_is_rewritten_to_an_older_frame() {
    let mut t = RefTracker::new(Codec::H265, log());
    t.header(HEADER);
    let mut p = SLICE_P9.to_vec();
    // Nothing before a keyframe.
    assert_eq!(t.check(&mut p, 9, false), Verdict::WaitKey);
    let mut i = SLICE_I.to_vec();
    assert_eq!(t.check(&mut i, 10, true), Verdict::Decode);
    t.decoded(10);
    assert_eq!(t.check(&mut p, 11, false), Verdict::Decode);
    t.decoded(11);
    // 12 and 13 lost: 14 points at 13, and is made to point at 11.
    let mut p = SLICE_P9.to_vec();
    assert_eq!(
        t.check(&mut p, 14, false),
        Verdict::Rewritten {
            missing: 13,
            now: 11
        }
    );
    let mut b = Bitstream::new(Codec::H265, log());
    b.header(HEADER);
    assert_eq!(b.slice(&p).unwrap().reference_frame, 2);
    // Nothing old enough: dropped.
    let mut t = RefTracker::new(Codec::H265, log());
    t.header(HEADER);
    let mut i = SLICE_I.to_vec();
    t.check(&mut i, 1, true);
    t.decoded(1);
    let mut p = SLICE_P9.to_vec();
    assert_eq!(t.check(&mut p, 20, false), Verdict::Drop { missing: 19 });
}
