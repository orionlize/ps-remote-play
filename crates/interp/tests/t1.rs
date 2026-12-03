// SPDX-License-Identifier: AGPL-3.0-only
//! T1 on synthetic frames with known motion. Needs a Vulkan device; the tests
//! pass with a note if there is none. Pick one with `PS_VK_DEVICE` (or
//! `VK_DRIVER_FILES`) and add `PS_VK_VALIDATION=1` to check API usage.

use std::sync::Arc;

use interp::{Frame, Gpu, Params, T1};

const W: u32 = 256;
const H: u32 = 192;

fn gpu() -> Option<Arc<Gpu>> {
    match Gpu::new() {
        Ok(gpu) => Some(gpu),
        Err(e) => {
            eprintln!("skipping, no usable Vulkan device: {e:#}");
            None
        }
    }
}

fn params() -> Params {
    Params {
        levels: 4,
        ..Params::default()
    }
}

fn hash(x: i32, y: i32, seed: u32) -> f32 {
    let mut h = (x as u32).wrapping_mul(0x8da6_b343)
        ^ (y as u32).wrapping_mul(0xd816_3841)
        ^ seed.wrapping_mul(0xcb1a_b31f);
    h ^= h >> 13;
    h = h.wrapping_mul(0x5bd1_e995);
    h ^= h >> 15;
    (h & 0xffff) as f32 / 65535.0
}

/// Bilinear value noise with lattice spacing `cell`.
fn noise(x: f32, y: f32, cell: f32, seed: u32) -> f32 {
    let (fx, fy) = (x / cell, y / cell);
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = (fx - x0, fy - y0);
    let (x0, y0) = (x0 as i32, y0 as i32);
    let top = hash(x0, y0, seed) * (1.0 - tx) + hash(x0 + 1, y0, seed) * tx;
    let bottom = hash(x0, y0 + 1, seed) * (1.0 - tx) + hash(x0 + 1, y0 + 1, seed) * tx;
    top * (1.0 - ty) + bottom * ty
}

/// A textured, high-contrast test pattern.
fn pattern(x: f32, y: f32, seed: u32) -> u8 {
    let n = 0.5 * noise(x, y, 16.0, seed)
        + 0.3 * noise(x, y, 6.0, seed + 1)
        + 0.2 * noise(x, y, 3.0, seed + 2);
    (128.0 + (n - 0.5) * 600.0).clamp(0.0, 255.0).round() as u8
}

/// The pattern moved by `t * d` luma pixels (chroma moves half as far).
fn moving(t: f32, d: (f32, f32), seed: u32) -> Frame {
    let mut f = Frame::new(W, H);
    for y in 0..H {
        for x in 0..W {
            f.y_mut()[(y * W + x) as usize] = pattern(x as f32 - t * d.0, y as f32 - t * d.1, seed);
        }
    }
    let (u, v) = f.uv_mut();
    for y in 0..H / 2 {
        for x in 0..W / 2 {
            let (px, py) = (x as f32 - t * d.0 / 2.0, y as f32 - t * d.1 / 2.0);
            u[(y * W / 2 + x) as usize] = pattern(px, py, seed + 10);
            v[(y * W / 2 + x) as usize] = pattern(px, py, seed + 20);
        }
    }
    f
}

/// Mean absolute difference of the luma inside `rect` (x0, y0, x1, y1).
fn luma_error(a: &Frame, b: &Frame, rect: (u32, u32, u32, u32)) -> f64 {
    let mut sum = 0u64;
    for y in rect.1..rect.3 {
        for x in rect.0..rect.2 {
            let i = (y * W + x) as usize;
            sum += u64::from(a.y()[i].abs_diff(b.y()[i]));
        }
    }
    sum as f64 / f64::from((rect.2 - rect.0) * (rect.3 - rect.1))
}

/// Mean absolute difference of both chroma planes inside `rect` (luma
/// coordinates).
fn chroma_error(a: &Frame, b: &Frame, rect: (u32, u32, u32, u32)) -> f64 {
    let mut sum = 0u64;
    for y in rect.1 / 2..rect.3 / 2 {
        for x in rect.0 / 2..rect.2 / 2 {
            let i = (y * W / 2 + x) as usize;
            sum += u64::from(a.u()[i].abs_diff(b.u()[i])) + u64::from(a.v()[i].abs_diff(b.v()[i]));
        }
    }
    sum as f64 / f64::from((rect.2 - rect.0) / 2 * ((rect.3 - rect.1) / 2) * 2)
}

fn max_error(a: &Frame, b: &Frame) -> u8 {
    a.data
        .iter()
        .zip(&b.data)
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0)
}

fn check_validation() {
    assert_eq!(
        interp::validation_errors(),
        0,
        "the validation layer reported errors"
    );
}

#[test]
fn translation() {
    let Some(gpu) = gpu() else { return };
    let variants = [
        params(),
        // The lighter search: a vector per 32x32 pixels.
        Params {
            me_finest: 2,
            subpel: 3,
            sparse: false,
            ..params()
        },
        Params {
            sparse: false,
            ..params()
        },
        Params {
            subpel: 0,
            temporal: false,
            ..params()
        },
        // The most levels these frames hold: the coarsest (level 4) gives
        // the second call's temporal candidates `temporal_lambda`.
        Params {
            levels: 5,
            ..params()
        },
    ];
    for p in variants {
        let mut t1 = T1::new(gpu.clone(), W, H, 2, p).unwrap();
        // Chosen so that every compared position is a whole pixel, luma and
        // chroma.
        let d = (8.0, -4.0);
        t1.upload(0, &moving(0.0, d, 1)).unwrap();
        t1.upload(1, &moving(1.0, d, 1)).unwrap();
        let mut out = Frame::new(W, H);

        // Doubling the frame rate.
        let stats = t1.synthesize(0, 1, 0.5, Some(&mut out)).unwrap();
        assert!(!stats.scene_cut, "{p:?}: {stats:?}");
        let truth = moving(0.5, d, 1);
        let inner = (24, 24, W - 24, H - 24);
        let (le, ce) = (
            luma_error(&out, &truth, inner),
            chroma_error(&out, &truth, inner),
        );
        assert!(
            le < 1.0 && ce < 1.0,
            "{p:?}: interpolation error: luma {le:.2}, chroma {ce:.2}"
        );

        // Predicting the next frame; the edges show what enters the picture.
        let stats = t1.synthesize(0, 1, 2.0, Some(&mut out)).unwrap();
        assert!(!stats.scene_cut, "{p:?}: {stats:?}");
        let truth = moving(2.0, d, 1);
        let inner = (32, 32, W - 32, H - 32);
        let (le, ce) = (
            luma_error(&out, &truth, inner),
            chroma_error(&out, &truth, inner),
        );
        assert!(
            le < 1.0 && ce < 1.0,
            "{p:?}: extrapolation error: luma {le:.2}, chroma {ce:.2}"
        );

        // Repeating the last frame instead would be far off.
        let repeat = luma_error(&moving(1.0, d, 1), &truth, inner);
        assert!(repeat > 10.0, "the test pattern is too flat: {repeat:.2}");
    }
    check_validation();
}

#[test]
fn scene_cut_after_steady_motion() {
    // A cut between two busy pictures that the search can half-match: caught
    // by the jump against the recent average, not the absolute limit.
    let Some(gpu) = gpu() else { return };
    let mut t1 = T1::new(
        gpu,
        W,
        H,
        2,
        Params {
            cut_mean: 1000.0,
            cut_bad_fraction: 2.0,
            ..params()
        },
    )
    .unwrap();
    let d = (8.0, -4.0);
    let mut out = Frame::new(W, H);
    for k in 0..5 {
        t1.upload(0, &moving(k as f32, d, 1)).unwrap();
        t1.upload(1, &moving(k as f32 + 1.0, d, 1)).unwrap();
        let stats = t1.synthesize(0, 1, 0.5, None).unwrap();
        assert!(!stats.scene_cut, "steady motion, call {k}: {stats:?}");
    }
    let other = moving(0.0, d, 100);
    t1.upload(1, &other).unwrap();
    let stats = t1.synthesize(0, 1, 0.75, Some(&mut out)).unwrap();
    assert!(stats.scene_cut, "{stats:?}");
    assert!(max_error(&out, &other) <= 1, "not the nearest frame");
    check_validation();
}

#[test]
fn prediction_keeps_objects_over_flat_background() {
    // A busy patch on nearly flat background, all panning together. Matching
    // on the predicted frame's own grid lets a trajectory through background
    // in both A and B win, and the patch vanished from predictions.
    let Some(gpu) = gpu() else { return };
    let d = (8.0f32, -4.0f32);
    let patch = (96.0, 96.0, 160.0, 128.0); // at time 0
    let frame = |t: f32| {
        let mut f = Frame::new(W, H);
        for y in 0..H {
            for x in 0..W {
                let (px, py) = (x as f32 - t * d.0, y as f32 - t * d.1);
                let inside = px >= patch.0 && px < patch.2 && py >= patch.1 && py < patch.3;
                let v = if inside {
                    pattern(px, py, 5)
                } else {
                    80 + pattern(px, py, 6) / 64
                };
                f.y_mut()[(y * W + x) as usize] = v;
            }
        }
        let (u, v) = f.uv_mut();
        u.fill(128);
        v.fill(128);
        f
    };
    let mut t1 = T1::new(gpu, W, H, 2, params()).unwrap();
    t1.upload(0, &frame(0.0)).unwrap();
    t1.upload(1, &frame(1.0)).unwrap();
    let mut out = Frame::new(W, H);
    for t in [2.0, 3.0] {
        t1.synthesize(0, 1, t, Some(&mut out)).unwrap();
        let truth = frame(t);
        let at = |v: f32, dv: f32| (v + t * dv) as u32;
        let rect = (
            at(patch.0, d.0) + 2,
            at(patch.1, d.1) + 2,
            at(patch.2, d.0) - 2,
            at(patch.3, d.1) - 2,
        );
        let e = luma_error(&out, &truth, rect);
        assert!(e < 2.0, "t {t}: patch luma error {e:.2}");
    }
    check_validation();
}

#[test]
fn still_frames_stay_unchanged() {
    let Some(gpu) = gpu() else { return };
    let mut t1 = T1::new(gpu, W, H, 2, params()).unwrap();
    let still = moving(0.0, (0.0, 0.0), 7);
    t1.upload(0, &still).unwrap();
    t1.upload(1, &still).unwrap();
    let mut out = Frame::new(W, H);
    for t in [0.5, 2.0, 3.0] {
        let stats = t1.synthesize(0, 1, t, Some(&mut out)).unwrap();
        assert!(
            !stats.scene_cut && stats.mean_cost < 0.5,
            "t {t}: {stats:?}"
        );
        assert!(
            max_error(&out, &still) <= 1,
            "t {t}: output differs from the input"
        );
    }
    check_validation();
}

#[test]
fn scene_cut_shows_the_nearest_frame() {
    let Some(gpu) = gpu() else { return };
    let mut t1 = T1::new(gpu, W, H, 2, params()).unwrap();
    let a = moving(0.0, (0.0, 0.0), 1);
    let b = moving(0.0, (0.0, 0.0), 100);
    t1.upload(0, &a).unwrap();
    t1.upload(1, &b).unwrap();
    let mut out = Frame::new(W, H);
    for (t, nearest) in [(0.25, &a), (0.5, &a), (0.75, &b), (2.0, &b)] {
        let stats = t1.synthesize(0, 1, t, Some(&mut out)).unwrap();
        assert!(stats.scene_cut, "t {t}: {stats:?}");
        assert!(
            max_error(&out, nearest) <= 1,
            "t {t}: not the nearest frame"
        );
    }
    check_validation();
}

#[test]
fn brightness_jump_is_a_scene_cut() {
    // A flash: the same picture, much brighter. Only the histogram test is
    // left on (no absolute limit, no history yet for a spike), so it alone
    // has to catch it, and a plain pan must not trip it.
    let Some(gpu) = gpu() else { return };
    let p = Params {
        cut_mean: 1000.0,
        cut_bad_fraction: 2.0,
        ..params()
    };
    let mut t1 = T1::new(gpu, W, H, 2, p).unwrap();
    let d = (8.0, -4.0);
    t1.upload(0, &moving(0.0, d, 1)).unwrap();
    t1.upload(1, &moving(1.0, d, 1)).unwrap();
    let stats = t1.synthesize(0, 1, 0.5, None).unwrap();
    assert!(
        !stats.scene_cut && stats.hist_change < 0.2,
        "pan: {stats:?}"
    );
    let mut flash = moving(1.0, d, 1);
    for y in flash.y_mut() {
        *y = y.saturating_add(90);
    }
    t1.upload(1, &flash).unwrap();
    let stats = t1.synthesize(0, 1, 0.5, None).unwrap();
    assert!(
        stats.scene_cut && stats.hist_change > 0.6,
        "flash: {stats:?}"
    );
    check_validation();
}

#[test]
fn switching_parameters_keeps_the_frames() {
    let Some(gpu) = gpu() else { return };
    let mut t1 = T1::new(gpu, W, H, 2, params()).unwrap();
    let d = (8.0, -4.0);
    t1.upload(0, &moving(0.0, d, 1)).unwrap();
    t1.upload(1, &moving(1.0, d, 1)).unwrap();
    t1.synthesize(0, 1, 0.5, None).unwrap();
    let light = Params {
        levels: params().levels,
        ..Params::light()
    };
    assert!(
        t1.set_params(Params { levels: 3, ..light }).is_err(),
        "levels are fixed"
    );
    t1.set_params(light).unwrap();
    let mut out = Frame::new(W, H);
    t1.synthesize(0, 1, 0.5, Some(&mut out)).unwrap();
    let e = luma_error(&out, &moving(0.5, d, 1), (24, 24, W - 24, H - 24));
    assert!(e < 1.0, "luma error {e:.2} after switching");
    check_validation();
}

#[test]
fn params_fit_the_frame_size() {
    let d = Params::default();
    assert_eq!(d.fit(1920, 1080), d);
    let small = d.fit(640, 360);
    assert_eq!((small.levels, small.me_finest), (d.levels - 1, d.me_finest));
    let Some(gpu) = gpu() else { return };
    assert!(
        T1::new(gpu.clone(), 640, 360, 2, d).is_err(),
        "too many levels"
    );
    T1::new(gpu, 640, 360, 2, small).unwrap();
    check_validation();
}

#[test]
fn static_overlay_stays_in_place() {
    let Some(gpu) = gpu() else { return };
    let mut t1 = T1::new(gpu, W, H, 2, params()).unwrap();
    let d = (8.0, -4.0);
    // A HUD panel with its own texture, fixed on screen.
    let hud = (64, 112, 160, 160);
    let with_hud = |t: f32| {
        let mut f = moving(t, d, 1);
        for y in hud.1..hud.3 {
            for x in hud.0..hud.2 {
                let stripe = ((x / 4 + y / 6) % 2) * 200 + 30;
                f.y_mut()[(y * W + x) as usize] = stripe as u8;
            }
        }
        f
    };
    t1.upload(0, &with_hud(0.0)).unwrap();
    t1.upload(1, &with_hud(1.0)).unwrap();
    let mut out = Frame::new(W, H);
    for t in [0.5, 2.0] {
        t1.synthesize(0, 1, t, Some(&mut out)).unwrap();
        let truth = with_hud(t);
        let inside = (hud.0 + 2, hud.1 + 2, hud.2 - 2, hud.3 - 2);
        let e = luma_error(&out, &truth, inside);
        // Predicting loses a corner of the panel: the four nearest blocks
        // there are background carried over it, and B's own block straddles
        // its edge, so nothing supports zero. (Losing the panel costs 20.)
        let limit = if t > 1.0 { 3.0 } else { 2.0 };
        assert!(e < limit, "t {t}: HUD luma error {e:.2}");
        // Background well clear of the panel (and of what it uncovers).
        let above = (32, 24, W - 32, hud.1 - 24);
        let e = luma_error(&out, &truth, above);
        assert!(e < 1.5, "t {t}: background luma error {e:.2}");
    }
    check_validation();
}

#[test]
fn rejects_bad_input() {
    let Some(gpu) = gpu() else { return };
    assert!(
        T1::new(gpu.clone(), 255, 192, 2, params()).is_err(),
        "odd width"
    );
    assert!(
        T1::new(
            gpu.clone(),
            W,
            H,
            2,
            Params {
                levels: 7,
                ..params()
            }
        )
        .is_err(),
        "too many levels"
    );
    assert!(T1::new(gpu.clone(), W, H, 1, params()).is_err(), "one slot");
    let mut t1 = T1::new(gpu, W, H, 2, params()).unwrap();
    assert!(t1.upload(2, &Frame::new(W, H)).is_err(), "no such slot");
    assert!(t1.upload(0, &Frame::new(W, H + 2)).is_err(), "wrong size");
    assert!(t1.synthesize(0, 0, 0.5, None).is_err(), "same slot twice");
    assert!(t1.synthesize(0, 1, 1.0, None).is_err(), "t = 1 is frame B");
    assert!(t1.synthesize(0, 1, f32::NAN, None).is_err(), "NaN");
    check_validation();
}

#[test]
fn async_gpu_pipeline_matches_sync_and_validates() {
    let Some(gpu) = gpu() else { return };
    let mut t1 = T1::new(gpu, W, H, 2, params()).unwrap();
    let d = (8.0, -4.0);
    let f0 = moving(0.0, d, 1);
    let f1 = moving(1.0, d, 1);
    let f2 = moving(2.0, d, 1);
    // Async upload + combined upload-and-synthesize + separate async synth.
    assert!(
        t1.upload_planes_async(0, [f0.y(), f0.u(), f0.v()])
            .unwrap()
            .is_none()
    );
    let prev = t1
        .upload_and_synthesize_gpu_async(1, [f1.y(), f1.u(), f1.v()], 0, 1, 0.5)
        .unwrap();
    assert!(prev.is_none());
    let (oy, ouv) = t1.output_views();
    assert_ne!(oy, ash::vk::ImageView::null());
    assert_ne!(ouv, ash::vk::ImageView::null());
    assert!(t1.slot_views(0).is_some());
    assert!(t1.slot_views(1).is_some());
    // Next async synth returns the previous synth's GPU time.
    let ms1 = t1.synthesize_gpu_async(0, 1, 2.0).unwrap();
    assert!(ms1.is_some());
    let ms2 = t1.upload_planes_async(0, [f2.y(), f2.u(), f2.v()]).unwrap();
    assert!(ms2.is_some());
    assert!(t1.wait_idle().unwrap().is_none());
    // Mixing sync after async works cleanly.
    let mut out = Frame::new(W, H);
    let stats = t1.synthesize(1, 0, 0.5, Some(&mut out)).unwrap();
    assert!(!stats.scene_cut);
    let truth = moving(1.5, d, 1);
    let e = luma_error(&out, &truth, (24, 24, W - 24, H - 24));
    assert!(e < 1.0, "sync after async luma error {e:.2}");
    check_validation();
}
