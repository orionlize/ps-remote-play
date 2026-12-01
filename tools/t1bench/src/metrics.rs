// SPDX-License-Identifier: AGPL-3.0-only
//! Picture quality against ground truth: PSNR and SSIM.
//!
//! SSIM follows Wang et al. 2004 (11x11 Gaussian window, sigma 1.5, K1 0.01,
//! K2 0.03) on full-resolution luma over the 'valid' region, without the
//! reference implementation's automatic downsampling. FFmpeg's `ssim` filter
//! uses 8x8 boxes instead, so its numbers differ slightly.

use std::thread;

use interp::Frame;

/// PSNR of identical pictures, which would otherwise be infinite.
pub const PSNR_CAP: f64 = 100.0;

#[derive(Debug, Clone, Copy, Default)]
pub struct Score {
    pub psnr_y: f64,
    /// From the (6 Y + U + V) / 8 weighted MSE.
    pub psnr_yuv: f64,
    pub ssim_y: f64,
}

pub fn score(a: &Frame, b: &Frame) -> Score {
    assert!(
        a.width == b.width && a.height == b.height,
        "frame sizes differ"
    );
    let (y, u, v) = (mse(a.y(), b.y()), mse(a.u(), b.u()), mse(a.v(), b.v()));
    Score {
        psnr_y: psnr(y),
        psnr_yuv: psnr((6.0 * y + u + v) / 8.0),
        ssim_y: ssim(a.y(), b.y(), a.width as usize, a.height as usize),
    }
}

/// A rectangle of the luma plane: x, y, width, height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl std::str::FromStr for Rect {
    type Err = String;

    /// "X:Y:W:H", as FFmpeg's crop takes them (in the other order).
    fn from_str(s: &str) -> Result<Rect, String> {
        let v: Vec<u32> = s
            .split(':')
            .map(|p| p.parse().map_err(|_| format!("bad number in {s:?}")))
            .collect::<Result<_, _>>()?;
        let [x, y, w, h] = v[..] else {
            return Err(format!("expected X:Y:W:H, got {s:?}"));
        };
        if w == 0 || h == 0 {
            return Err("empty rectangle".into());
        }
        Ok(Rect { x, y, w, h })
    }
}

/// Luma PSNR inside `r`, which must lie within the frames.
pub fn psnr_rect(a: &Frame, b: &Frame, r: Rect) -> f64 {
    let width = a.width as usize;
    let mut sum = 0u64;
    for y in r.y as usize..(r.y + r.h) as usize {
        let row = y * width + r.x as usize..y * width + (r.x + r.w) as usize;
        sum += a.y()[row.clone()]
            .iter()
            .zip(&b.y()[row])
            .map(|(&p, &q)| u64::from(p.abs_diff(q)).pow(2))
            .sum::<u64>();
    }
    psnr(sum as f64 / f64::from(r.w * r.h))
}

pub fn mse(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let sum: u64 = a
        .chunks(1 << 16)
        .zip(b.chunks(1 << 16))
        .map(|(a, b)| {
            a.iter()
                .zip(b)
                .map(|(&x, &y)| u64::from(x.abs_diff(y)).pow(2))
                .sum::<u64>()
        })
        .sum();
    sum as f64 / a.len().max(1) as f64
}

pub fn psnr(mse: f64) -> f64 {
    if mse <= 0.0 {
        PSNR_CAP
    } else {
        (10.0 * (255.0f64 * 255.0 / mse).log10()).min(PSNR_CAP)
    }
}

const RADIUS: usize = 5;
const TAPS: usize = 2 * RADIUS + 1;
const C1: f32 = (0.01 * 255.0) * (0.01 * 255.0);
const C2: f32 = (0.03 * 255.0) * (0.03 * 255.0);

fn window() -> [f32; TAPS] {
    let mut w = [0.0; TAPS];
    for (i, w) in w.iter_mut().enumerate() {
        let d = i as f32 - RADIUS as f32;
        *w = (-d * d / (2.0 * 1.5 * 1.5)).exp();
    }
    let sum: f32 = w.iter().sum();
    w.map(|x| x / sum)
}

/// Mean SSIM of two 8-bit planes.
pub fn ssim(a: &[u8], b: &[u8], width: usize, height: usize) -> f64 {
    assert!(a.len() == width * height && b.len() == width * height);
    assert!(
        width >= TAPS && height >= TAPS,
        "picture smaller than the SSIM window"
    );
    let (out_w, out_h) = (width - 2 * RADIUS, height - 2 * RADIUS);
    let threads = thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(out_h);
    let rows_per = out_h.div_ceil(threads);
    let w = window();
    let total: f64 = thread::scope(|s| {
        let bands: Vec<_> = (0..out_h)
            .step_by(rows_per)
            .map(|r0| {
                let r1 = (r0 + rows_per).min(out_h);
                s.spawn(move || ssim_rows(a, b, width, r0, r1, &w))
            })
            .collect();
        bands
            .into_iter()
            .map(|h| h.join().expect("SSIM worker panicked"))
            .sum()
    });
    total / (out_w * out_h) as f64
}

/// Sum of the SSIM map over output rows r0..r1.
fn ssim_rows(a: &[u8], b: &[u8], width: usize, r0: usize, r1: usize, w: &[f32; TAPS]) -> f64 {
    let out_w = width - 2 * RADIUS;
    let rows = r1 - r0 + 2 * RADIUS;
    // Horizontal pass: mean x, mean y, mean x^2, mean y^2, mean xy.
    let mut h = vec![[0.0f32; 5]; rows * out_w];
    for r in 0..rows {
        let ra = &a[(r0 + r) * width..][..width];
        let rb = &b[(r0 + r) * width..][..width];
        for (x, out) in h[r * out_w..][..out_w].iter_mut().enumerate() {
            let mut acc = [0.0f32; 5];
            for (k, &wk) in w.iter().enumerate() {
                let p = f32::from(ra[x + k]);
                let q = f32::from(rb[x + k]);
                acc[0] += wk * p;
                acc[1] += wk * q;
                acc[2] += wk * p * p;
                acc[3] += wk * q * q;
                acc[4] += wk * p * q;
            }
            *out = acc;
        }
    }
    let mut sum = 0.0f64;
    let mut line = vec![0.0f32; out_w];
    for y in 0..r1 - r0 {
        for (x, out) in line.iter_mut().enumerate() {
            let mut acc = [0.0f32; 5];
            for (k, &wk) in w.iter().enumerate() {
                let v = &h[(y + k) * out_w + x];
                for c in 0..5 {
                    acc[c] += wk * v[c];
                }
            }
            let (mx, my) = (acc[0], acc[1]);
            let sxx = acc[2] - mx * mx;
            let syy = acc[3] - my * my;
            let sxy = acc[4] - mx * my;
            *out = ((2.0 * mx * my + C1) * (2.0 * sxy + C2))
                / ((mx * mx + my * my + C1) * (sxx + syy + C2));
        }
        sum += line.iter().map(|&s| f64::from(s)).sum::<f64>();
    }
    sum
}

/// Mean, worst 5 % and worst of a list of per-frame values (higher is better).
#[derive(Debug, Clone, Copy, Default)]
pub struct Summary {
    pub mean: f64,
    pub p5: f64,
    pub min: f64,
}

pub fn summarize(values: &[f64]) -> Summary {
    if values.is_empty() {
        return Summary::default();
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let p5 = sorted[((sorted.len() - 1) as f64 * 0.05).round() as usize];
    Summary {
        mean: values.iter().sum::<f64>() / values.len() as f64,
        p5,
        min: sorted[0],
    }
}

/// Mean, 95th percentile and maximum of timings (lower is better).
#[derive(Debug, Clone, Copy, Default)]
pub struct Timing {
    pub mean: f64,
    pub p95: f64,
    pub max: f64,
}

pub fn timing(values: &[f64]) -> Timing {
    if values.is_empty() {
        return Timing::default();
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let p95 = sorted[((sorted.len() - 1) as f64 * 0.95).round() as usize];
    Timing {
        mean: values.iter().sum::<f64>() / values.len() as f64,
        p95,
        max: sorted[sorted.len() - 1],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(width: usize, height: usize, seed: u32) -> Vec<u8> {
        let mut s = seed;
        (0..width * height)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn psnr_of_known_error() {
        let a = vec![100u8; 64];
        let b = vec![110u8; 64];
        assert!((mse(&a, &b) - 100.0).abs() < 1e-9);
        assert!((psnr(100.0) - 28.1308).abs() < 1e-3);
        assert_eq!(psnr(0.0), PSNR_CAP);
    }

    #[test]
    fn ssim_bounds() {
        let (w, h) = (64, 48);
        let a = noise(w, h, 1);
        assert!((ssim(&a, &a, w, h) - 1.0).abs() < 1e-5);
        let b = noise(w, h, 2);
        assert!(ssim(&a, &b, w, h) < 0.1, "unrelated noise");
        // A brightness offset costs a little; it doesn't change structure.
        let c: Vec<u8> = a.iter().map(|&x| x.saturating_add(4)).collect();
        let s = ssim(&a, &c, w, h);
        assert!(s > 0.9 && s < 1.0, "offset: {s}");
    }

    #[test]
    fn ssim_is_split_independent() {
        // Same answer whatever the number of bands (rows computed in parts).
        let (w, h) = (40, 37);
        let (a, b) = (noise(w, h, 3), noise(w, h, 4));
        let win = window();
        let whole = ssim_rows(&a, &b, w, 0, h - 10, &win);
        let parts = ssim_rows(&a, &b, w, 0, 9, &win) + ssim_rows(&a, &b, w, 9, h - 10, &win);
        assert!((whole - parts).abs() < 1e-9 * whole.abs().max(1.0));
    }

    #[test]
    fn rects() {
        assert_eq!(
            "1:2:3:4".parse::<Rect>(),
            Ok(Rect {
                x: 1,
                y: 2,
                w: 3,
                h: 4
            })
        );
        assert!("1:2:3".parse::<Rect>().is_err());
        assert!("1:2:0:4".parse::<Rect>().is_err());
        let a = Frame::new(8, 4);
        let mut b = a.clone();
        b.y_mut()[8 + 2] = 10; // (2, 1)
        assert_eq!(
            psnr_rect(
                &a,
                &b,
                Rect {
                    x: 4,
                    y: 0,
                    w: 4,
                    h: 4
                }
            ),
            PSNR_CAP
        );
        assert!(
            (psnr_rect(
                &a,
                &b,
                Rect {
                    x: 2,
                    y: 1,
                    w: 1,
                    h: 1
                }
            ) - psnr(100.0))
            .abs()
                < 1e-9
        );
    }

    #[test]
    fn summaries() {
        let s = summarize(&[3.0, 1.0, 2.0]);
        assert_eq!((s.mean, s.min), (2.0, 1.0));
        let t = timing(&[1.0, 5.0, 3.0]);
        assert_eq!((t.mean, t.max), (3.0, 5.0));
    }
}
