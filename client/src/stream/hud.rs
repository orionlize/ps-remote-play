// SPDX-License-Identifier: AGPL-3.0-only
//! The numbers over the picture (frame rate and latency), drawn on the CPU
//! into a small bitmap that the video plane blends over its top-left corner.
//! GPUI can't draw there while the picture is over its window (see
//! stream::video). Looks like the app's HUD pills (pages::stream::hud_pill)
//! and uses the app's font, through cosmic-text, which GPUI uses too.
//!
//! Stands in for the requirements' egui overlay (5.4) until that comes.

use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};

use crate::theme;

/// A premultiplied RGBA picture, rows top to bottom, and where it goes on
/// the window, in physical pixels.
pub struct Bitmap {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

// In logical pixels, as hud_pill and the stream page's HUD bar.
const LEFT: f32 = 24.0;
const TOP: f32 = 20.0;
const FONT: f32 = 13.0;
const LINE: f32 = 18.0;
const PAD_X: f32 = 12.0;
const PAD_Y: f32 = 4.0;
const RADIUS: f32 = 8.0;
/// theme::hud(), straight RGBA.
const BACKGROUND: [u8; 4] = [0x0C, 0x10, 0x14, 0xDB];
/// theme's `text`.
const TEXT: Color = Color::rgb(0xE8, 0xEB, 0xEF);

pub struct Painter {
    fonts: FontSystem,
    cache: SwashCache,
}

impl Painter {
    /// Reads the system's fonts: a moment's work, so before the picture
    /// starts.
    pub fn new() -> Painter {
        Painter {
            fonts: FontSystem::new(),
            cache: SwashCache::new(),
        }
    }

    pub fn paint(&mut self, text: &str, scale: f32) -> Bitmap {
        let mut buffer = Buffer::new(&mut self.fonts, Metrics::new(FONT * scale, LINE * scale));
        buffer.set_size(None, None);
        let attrs = Attrs::new()
            .family(Family::Name(theme::UI_FONT))
            .weight(Weight::MEDIUM);
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.fonts, false);
        let text_width = buffer.layout_runs().map(|r| r.line_w).fold(0.0, f32::max);

        let (pad_x, pad_y) = ((PAD_X * scale).round(), (PAD_Y * scale).round());
        let width = (text_width + 2.0 * pad_x).ceil().max(1.0) as u32;
        let height = (LINE * scale + 2.0 * pad_y).ceil().max(1.0) as u32;
        let mut pixels = vec![0u8; width as usize * height as usize * 4];
        let (w, h, r) = (width as f32, height as f32, RADIUS * scale);
        for y in 0..height {
            for x in 0..width {
                let cover = rounded_rect(x as f32 + 0.5, y as f32 + 0.5, w, h, r);
                blend(&mut pixels, width, x, y, BACKGROUND, cover);
            }
        }
        buffer.draw(&mut self.fonts, &mut self.cache, TEXT, |gx, gy, gw, gh, color| {
            for y in gy..gy + gh as i32 {
                for x in gx..gx + gw as i32 {
                    let (px, py) = (x + pad_x as i32, y + pad_y as i32);
                    if px >= 0 && py >= 0 && (px as u32) < width && (py as u32) < height {
                        blend(&mut pixels, width, px as u32, py as u32, color.as_rgba(), 1.0);
                    }
                }
            }
        });
        Bitmap {
            x: (LEFT * scale).round() as i32,
            y: (TOP * scale).round() as i32,
            width,
            height,
            pixels,
        }
    }
}

/// How much of the pixel centred at (x, y) a w×h rectangle with corners of
/// radius r covers, antialiased over about a pixel.
fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let qx = (x - w / 2.0).abs() - (w / 2.0 - r);
    let qy = (y - h / 2.0).abs() - (h / 2.0 - r);
    let outside = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
    (0.5 - outside).clamp(0.0, 1.0)
}

/// Straight-alpha `rgba` at `cover`, over the premultiplied pixel.
fn blend(pixels: &mut [u8], width: u32, x: u32, y: u32, rgba: [u8; 4], cover: f32) {
    let a = f32::from(rgba[3]) / 255.0 * cover;
    if a <= 0.0 {
        return;
    }
    let i = (y as usize * width as usize + x as usize) * 4;
    for c in 0..4 {
        let src = if c == 3 { a } else { f32::from(rgba[c]) / 255.0 * a };
        let dst = f32::from(pixels[i + c]) / 255.0;
        pixels[i + c] = ((src + dst * (1.0 - a)) * 255.0).round() as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_are_cut_and_the_middle_is_full() {
        assert_eq!(rounded_rect(50.0, 10.0, 100.0, 20.0, 8.0), 1.0);
        assert_eq!(rounded_rect(0.5, 0.5, 100.0, 20.0, 8.0), 0.0);
        assert_eq!(rounded_rect(50.0, 0.5, 100.0, 20.0, 8.0), 1.0);
    }

    #[test]
    fn the_pill_fits_its_text_and_has_text_in_it() {
        let mut p = Painter::new();
        let short = p.paint("帧率 60", 1.0);
        let long = p.paint("帧率 60 · 延迟 12 ms", 1.0);
        assert!(long.width > short.width + 40, "{} vs {}", long.width, short.width);
        assert_eq!(long.height, 26);
        // Light text pixels on the dark pill.
        let bright = long.pixels.chunks(4).filter(|p| p[0] > 0x80).count();
        assert!(bright > 50, "{bright}");
        let at2 = p.paint("帧率 60", 2.0);
        assert_eq!((at2.x, at2.y, at2.height), (48, 40, 52));
    }
}
