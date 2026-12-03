// SPDX-License-Identifier: AGPL-3.0-only
//! The numbers over the picture (frame rate, latency, CPU and memory, frame
//! synthesis), drawn on the CPU into a small bitmap that the video plane
//! blends over its top-left corner. GPUI can't draw there while the picture
//! is over its window (see stream::video). Laid out like an in-game
//! monitoring overlay (MSI Afterburner's OSD): a label column in amber, the
//! numbers right-aligned in columns, their units small after them, and notes
//! under the table. Uses the app's fonts, through cosmic-text, which GPUI
//! uses too.
//!
//! Stands in for the requirements' egui overlay (5.4) until that comes.

use std::fmt;

use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};

use crate::theme;

/// What the HUD shows: rows of numbers, then lines of text.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Hud {
    pub rows: Vec<Row>,
    pub notes: Vec<String>,
}

/// One line of the table: "CPU  23 %  进程 4 %".
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub label: &'static str,
    pub cells: Vec<Cell>,
}

/// A number and its unit. `value` "--" when unknown.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    /// Small, before the number: "进程".
    pub tag: &'static str,
    pub value: String,
    pub unit: &'static str,
    pub tone: Tone,
}

/// The colour of a number.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    #[default]
    Plain,
    /// Worth a look: loss, a busy CPU.
    Warn,
    /// Something is wrong.
    Bad,
}

impl Row {
    pub fn new(label: &'static str) -> Row {
        Row {
            label,
            cells: Vec::new(),
        }
    }

    pub fn cell(mut self, value: impl Into<String>, unit: &'static str) -> Row {
        self.cells.push(Cell {
            tag: "",
            value: value.into(),
            unit,
            tone: Tone::Plain,
        });
        self
    }

    /// A cell with a small tag before the number.
    pub fn tagged(
        mut self,
        tag: &'static str,
        value: impl Into<String>,
        unit: &'static str,
    ) -> Row {
        self.cells.push(Cell {
            tag,
            value: value.into(),
            unit,
            tone: Tone::Plain,
        });
        self
    }

    /// Colours the last cell.
    pub fn tone(mut self, tone: Tone) -> Row {
        if let Some(c) = self.cells.last_mut() {
            c.tone = tone;
        }
        self
    }
}

/// As plain text, a row a line: "帧率 60 FPS", "CPU 23 % · 进程 4 %".
impl fmt::Display for Hud {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut lines = Vec::new();
        for r in &self.rows {
            let cells: Vec<String> = r
                .cells
                .iter()
                .map(|c| {
                    let mut s = String::new();
                    if !c.tag.is_empty() {
                        s.push_str(c.tag);
                        s.push(' ');
                    }
                    s.push_str(&c.value);
                    if !c.unit.is_empty() {
                        s.push(' ');
                        s.push_str(c.unit);
                    }
                    s
                })
                .collect();
            lines.push(format!("{} {}", r.label, cells.join(" · ")));
        }
        lines.extend(self.notes.iter().cloned());
        f.write_str(&lines.join("\n"))
    }
}

/// A premultiplied RGBA picture, rows top to bottom, and where it goes on
/// the window, in physical pixels.
pub struct Bitmap {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

// In logical pixels. Where the stream page's HUD bar starts.
const LEFT: f32 = 24.0;
const TOP: f32 = 20.0;
const PAD_X: f32 = 10.0;
const PAD_Y: f32 = 7.0;
const RADIUS: f32 = 6.0;
const ROW: f32 = 20.0;
const LABEL_SIZE: f32 = 13.0;
const VALUE_SIZE: f32 = 15.0;
const UNIT_SIZE: f32 = 11.0;
const NOTE_SIZE: f32 = 12.0;
const NOTE_ROW: f32 = 18.0;
/// After the label column, and between cells.
const COLUMN_GAP: f32 = 14.0;
/// Between a number and its unit, a tag and its number.
const UNIT_GAP: f32 = 3.0;
/// Between the table and the notes.
const NOTE_GAP: f32 = 4.0;
/// theme::hud(), a little more see-through: the picture shows under it.
const BACKGROUND: [u8; 4] = [0x0C, 0x10, 0x14, 0xC0];
/// Afterburner's amber labels.
const LABEL: Color = Color::rgb(0xFF, 0xA8, 0x2E);
/// theme's `text`.
const VALUE: Color = Color::rgb(0xF4, 0xF6, 0xF8);
const UNIT: Color = Color::rgb(0xA9, 0xB1, 0xBB);
const WARN: Color = Color::rgb(0xFF, 0xD2, 0x4D);
const BAD: Color = Color::rgb(0xFF, 0x6B, 0x5E);
const NOTE: Color = Color::rgb(0xE8, 0xEB, 0xEF);
/// Under the text, a pixel down and right, so it reads over bright pictures.
const SHADOW: Color = Color::rgba(0, 0, 0, 0xB0);

pub struct Painter {
    fonts: FontSystem,
    cache: SwashCache,
}

/// Text shaped at a size: its width, and how far below the top its baseline
/// sits.
struct Shaped {
    buffer: Buffer,
    width: f32,
    baseline: f32,
    color: Color,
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

    fn shape(&mut self, text: &str, size: f32, weight: Weight, color: Color) -> Shaped {
        let mut buffer = Buffer::new(&mut self.fonts, Metrics::new(size, size * 1.4));
        buffer.set_size(None, None);
        let attrs = Attrs::new()
            .family(Family::Name(theme::UI_FONT))
            .weight(weight);
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.fonts, false);
        let (width, baseline) = buffer.layout_runs().fold((0.0f32, 0.0f32), |(w, b), r| {
            (w.max(r.line_w), if b == 0.0 { r.line_y } else { b })
        });
        Shaped {
            buffer,
            width,
            baseline,
            color,
        }
    }

    pub fn paint(&mut self, hud: &Hud, scale: f32) -> Bitmap {
        let s = |v: f32| (v * scale).round();
        let (pad_x, pad_y, row_h, note_h) = (s(PAD_X), s(PAD_Y), s(ROW), s(NOTE_ROW));
        let (col_gap, unit_gap) = (s(COLUMN_GAP), s(UNIT_GAP));

        // Shape everything, then lay the columns out to the widest in each.
        struct ShapedCell {
            tag: Option<Shaped>,
            value: Shaped,
            unit: Option<Shaped>,
        }
        let mut rows = Vec::new();
        for r in &hud.rows {
            let label = self.shape(r.label, LABEL_SIZE * scale, Weight::BOLD, LABEL);
            let cells: Vec<ShapedCell> = r
                .cells
                .iter()
                .map(|c| {
                    let color = match c.tone {
                        Tone::Plain => VALUE,
                        Tone::Warn => WARN,
                        Tone::Bad => BAD,
                    };
                    ShapedCell {
                        tag: (!c.tag.is_empty())
                            .then(|| self.shape(c.tag, UNIT_SIZE * scale, Weight::MEDIUM, UNIT)),
                        value: self.shape(&c.value, VALUE_SIZE * scale, Weight::BOLD, color),
                        unit: (!c.unit.is_empty())
                            .then(|| self.shape(c.unit, UNIT_SIZE * scale, Weight::MEDIUM, UNIT)),
                    }
                })
                .collect();
            rows.push((label, cells));
        }
        let notes: Vec<Shaped> = hud
            .notes
            .iter()
            .map(|n| self.shape(n, NOTE_SIZE * scale, Weight::MEDIUM, NOTE))
            .collect();

        let label_w = rows.iter().map(|(l, _)| l.width).fold(0.0, f32::max).ceil();
        let columns = rows.iter().map(|(_, c)| c.len()).max().unwrap_or(0);
        // Per column: tag, number and unit widths.
        let mut widths = vec![(0.0f32, 0.0f32, 0.0f32); columns];
        for (_, cells) in &rows {
            for (i, c) in cells.iter().enumerate() {
                let w = &mut widths[i];
                w.0 = w.0.max(c.tag.as_ref().map_or(0.0, |t| t.width + unit_gap));
                w.1 = w.1.max(c.value.width);
                w.2 = w.2.max(c.unit.as_ref().map_or(0.0, |u| u.width + unit_gap));
            }
        }
        let mut starts = Vec::with_capacity(columns);
        let mut x = pad_x + label_w + col_gap;
        for w in &widths {
            starts.push(x);
            x += (w.0 + w.1 + w.2).ceil() + col_gap;
        }
        let table_w = if rows.is_empty() {
            0.0
        } else {
            x - col_gap + pad_x
        };
        let notes_w = notes.iter().map(|n| n.width).fold(0.0, f32::max).ceil() + 2.0 * pad_x;
        let table_h = rows.len() as f32 * row_h;
        let gap = if rows.is_empty() || notes.is_empty() {
            0.0
        } else {
            s(NOTE_GAP)
        };
        let height = (table_h + gap + notes.len() as f32 * note_h + 2.0 * pad_y)
            .ceil()
            .max(1.0) as u32;
        let width = table_w.max(notes_w).ceil().max(1.0) as u32;

        let mut pixels = vec![0u8; width as usize * height as usize * 4];
        let (w, h, r) = (width as f32, height as f32, RADIUS * scale);
        for y in 0..height {
            for x in 0..width {
                let cover = rounded_rect(x as f32 + 0.5, y as f32 + 0.5, w, h, r);
                blend(&mut pixels, width, x, y, BACKGROUND, cover);
            }
        }

        // Everything on a row sits on one baseline, a little under the
        // middle of the row.
        let mut put: Vec<(Shaped, f32, f32)> = Vec::new();
        for (i, (label, cells)) in rows.into_iter().enumerate() {
            let base = pad_y + i as f32 * row_h + (row_h * 0.72).round();
            let at = |t: &Shaped| base - t.baseline;
            let ly = at(&label);
            put.push((label, pad_x, ly));
            for (j, c) in cells.into_iter().enumerate() {
                let (tag_w, val_w, _) = widths[j];
                let x0 = starts[j];
                if let Some(t) = c.tag {
                    let y = at(&t);
                    put.push((t, x0, y));
                }
                // Numbers right-aligned, so their digits line up.
                let right = x0 + tag_w + val_w;
                let vy = at(&c.value);
                let vx = right - c.value.width;
                put.push((c.value, vx, vy));
                if let Some(u) = c.unit {
                    let y = at(&u);
                    put.push((u, right + unit_gap, y));
                }
            }
        }
        for (i, n) in notes.into_iter().enumerate() {
            let base = pad_y + table_h + gap + i as f32 * note_h + (note_h * 0.75).round();
            let y = base - n.baseline;
            put.push((n, pad_x, y));
        }
        let shadow = scale.round().max(1.0);
        for (t, x, y) in &mut put {
            self.draw(
                &mut t.buffer,
                SHADOW,
                *x + shadow,
                *y + shadow,
                &mut pixels,
                width,
                height,
            );
            let color = t.color;
            self.draw(&mut t.buffer, color, *x, *y, &mut pixels, width, height);
        }
        Bitmap {
            x: (LEFT * scale).round() as i32,
            y: (TOP * scale).round() as i32,
            width,
            height,
            pixels,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        buffer: &mut Buffer,
        color: Color,
        x: f32,
        y: f32,
        pixels: &mut [u8],
        width: u32,
        height: u32,
    ) {
        let (ox, oy) = (x.round() as i32, y.round() as i32);
        buffer.draw(
            &mut self.fonts,
            &mut self.cache,
            color,
            |gx, gy, gw, gh, c| {
                for y in gy..gy + gh as i32 {
                    for x in gx..gx + gw as i32 {
                        let (px, py) = (x + ox, y + oy);
                        if px >= 0 && py >= 0 && (px as u32) < width && (py as u32) < height {
                            blend(pixels, width, px as u32, py as u32, c.as_rgba(), 1.0);
                        }
                    }
                }
            },
        );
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
        let src = if c == 3 {
            a
        } else {
            f32::from(rgba[c]) / 255.0 * a
        };
        let dst = f32::from(pixels[i + c]) / 255.0;
        pixels[i + c] = ((src + dst * (1.0 - a)) * 255.0).round() as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Hud {
        Hud {
            rows: vec![
                Row::new("帧率").cell("60", "FPS"),
                Row::new("CPU").cell("23", "%").tagged("进程", "4", "%"),
            ],
            notes: Vec::new(),
        }
    }

    #[test]
    fn corners_are_cut_and_the_middle_is_full() {
        assert_eq!(rounded_rect(50.0, 10.0, 100.0, 20.0, 8.0), 1.0);
        assert_eq!(rounded_rect(0.5, 0.5, 100.0, 20.0, 8.0), 0.0);
        assert_eq!(rounded_rect(50.0, 0.5, 100.0, 20.0, 8.0), 1.0);
    }

    #[test]
    fn as_text_a_row_a_line() {
        let mut hud = sample();
        hud.notes.push("按 Esc 打开菜单".into());
        assert_eq!(
            hud.to_string(),
            "帧率 60 FPS\nCPU 23 % · 进程 4 %\n按 Esc 打开菜单"
        );
    }

    #[test]
    fn the_table_grows_with_rows_and_has_amber_labels() {
        let mut p = Painter::new();
        let two = p.paint(&sample(), 1.0);
        let mut more = sample();
        more.rows.push(
            Row::new("内存")
                .cell("6.2", "GB")
                .tagged("进程", "412", "MB"),
        );
        let three = p.paint(&more, 1.0);
        assert_eq!(two.height, 2 * 20 + 2 * 7);
        assert_eq!(three.height, two.height + 20);
        // Amber label pixels: red high, blue low.
        let amber = two
            .pixels
            .chunks(4)
            .filter(|p| p[0] > 0x90 && p[2] < 0x50)
            .count();
        assert!(amber > 20, "{amber}");
        // Light number pixels.
        let bright = two
            .pixels
            .chunks(4)
            .filter(|p| p[0] > 0xB0 && p[2] > 0xB0)
            .count();
        assert!(bright > 20, "{bright}");
        let at2 = p.paint(&sample(), 2.0);
        assert_eq!((at2.x, at2.y, at2.height), (48, 40, 2 * two.height));
    }

    #[test]
    fn a_note_alone_still_paints() {
        let mut p = Painter::new();
        let hud = Hud {
            rows: Vec::new(),
            notes: vec!["按 Esc 打开菜单".into()],
        };
        let b = p.paint(&hud, 1.0);
        assert_eq!(b.height, 18 + 2 * 7);
        assert!(b.width > 60);
    }
}
