//! The shadow of an icon's name: the letters themselves, blurred, on a picture of their own that is drawn under the white text.
//!
//! WHY (2026-12-30): it was a blurred box as wide as the line. On a plain wallpaper that box was what one saw: a dark smudge behind
//! every name, not a shadow. In the shape of the letters it hugs the words and leaves the picture between two names alone. GPUI blurs
//! boxes only, so the picture is made here, on a worker, once for a name at a size; how dark it is (`label_shadow`) is the picture's
//! opacity, and needs no new one.

use std::sync::Arc;

use gpui::SharedString;
use rf_win::thumbs::Bgra;

/// The letters are drawn this many times bigger and averaged down: GDI rounds the width of every small letter to whole pixels, and the
/// line then ends a few pixels away from where GPUI's does.
const FINE: u32 = 4;
/// The share of black at its thickest: close around the letters, and in the soft part around that.
const CLOSE: f32 = 0.85;
const SOFT: f32 = 0.40;

/// What the picture depends on, in physical pixels.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub lines: Arc<[SharedString]>,
    pub family: SharedString,
    pub font: u32,
    /// The room one line has (its text stands in the middle), and its height.
    pub line: (u32, u32),
}

fn radius(font: u32) -> usize {
    (font as usize + 6) / 12
}

/// How far the picture reaches past the lines on every side.
pub(super) fn room(font: u32) -> u32 {
    // (three passes of the wide blur, and the fall)
    7 * radius(font).max(1) as u32
}

/// How opaque the picture is for a `glow` that `label_shadow` asks for (0 on a dark picture, 0.6 on a white one).
pub(super) fn opacity(glow: f32) -> f32 {
    (0.45 + glow / 0.6 * 0.55).clamp(0.0, 1.0)
}

/// The picture: black, its alpha the shadow. It draws text and blurs: not on the interface thread.
pub(super) fn draw(key: &Key) -> Option<Bgra> {
    crate::ui_font::for_gdi(&key.family);
    let m = room(key.font);
    let (w, h) = (key.line.0 + 2 * m, key.line.1 * key.lines.len() as u32 + 2 * m);
    let mut ink = vec![0f32; w as usize * h as usize];
    for (n, text) in key.lines.iter().enumerate().filter(|(_, t)| !t.is_empty()) {
        // (with the room above and below it: a tall letter is not cut)
        let tall = key.line.1 + 2 * m;
        let fine = rf_win::text_mask::line(text, &key.family, key.font * FINE, (w * FINE, tall * FINE), crate::rtl::first_strong_is_rtl(text))?;
        let top = n * key.line.1 as usize;
        for (y, rows) in fine.chunks_exact((w * FINE * FINE) as usize).enumerate() {
            for x in 0..w as usize {
                let sum: u32 = rows.chunks_exact((w * FINE) as usize).flat_map(|r| &r[x * FINE as usize..(x + 1) * FINE as usize]).map(|&a| a as u32).sum();
                let at = &mut ink[(top + y) * w as usize + x];
                *at = at.max(sum as f32 / (255 * FINE * FINE) as f32);
            }
        }
    }
    let mut data = Vec::with_capacity(ink.len() * 4);
    for a in shade(&ink, w as usize, radius(key.font).max(1)) {
        data.extend([0, 0, 0, (a * 255.0).round() as u8]);
    }
    Some(Bgra { width: w, height: h, data })
}

/// The shadow (0..1) of letters that cover `ink`: a close part that keeps their edges readable, their upper ones too, and a soft one
/// that fades it out below them. (Fallen as a whole, it left the tops of the letters bare on a white picture.)
fn shade(ink: &[f32], w: usize, r: usize) -> Vec<f32> {
    let mut fallen = vec![0f32; ink.len()];
    fallen[r * w..].copy_from_slice(&ink[..ink.len() - r * w]);
    let close: Vec<f32> = blurred(ink, w, r, 2).iter().zip(blurred(&fallen, w, r, 2)).map(|(a, b)| a.max(b)).collect();
    let soft = blurred(&fallen, w, 2 * r, 3);
    close.iter().zip(&soft).map(|(c, s)| 1.0 - (1.0 - CLOSE * (c * 3.2).min(1.0)) * (1.0 - SOFT * (s * 1.4).min(1.0))).collect()
}

/// `passes` box blurs of radius `r` along both axes (nothing outside the picture).
fn blurred(src: &[f32], w: usize, r: usize, passes: usize) -> Vec<f32> {
    let h = src.len() / w;
    let mut a = src.to_vec();
    let mut b = vec![0f32; a.len()];
    // one axis: `count` lines that begin `next_line` apart, of `n` values `step` apart
    let run = |src: &[f32], dst: &mut [f32], count: usize, next_line: usize, n: usize, step: usize| {
        for l in 0..count {
            let at = |i: usize| l * next_line + i * step;
            let mut sum: f32 = (0..r.min(n)).map(|i| src[at(i)]).sum();
            for i in 0..n {
                if i + r < n {
                    sum += src[at(i + r)];
                }
                if i > r {
                    sum -= src[at(i - r - 1)];
                }
                dst[at(i)] = sum.max(0.0) / (2 * r + 1) as f32;
            }
        }
    };
    for _ in 0..passes {
        run(&a, &mut b, h, w, w, 1);
        run(&b, &mut a, w, 1, h, w);
    }
    a
}

#[cfg(test)]
mod tests {
    use super::{Key, blurred, draw, opacity, room};
    use crate::shell::desktop::label_shadow;

    fn key(lines: &[&str], font: u32) -> Key {
        Key { lines: lines.iter().map(|s| gpui::SharedString::from(s.to_string())).collect(), family: "Segoe UI".into(), font, line: (font * 7, font * 5 / 4) }
    }

    #[test]
    fn a_blur_keeps_the_amount_and_spreads_it_evenly() {
        let mut src = vec![0f32; 21 * 21];
        src[10 * 21 + 10] = 1.0;
        let out = blurred(&src, 21, 2, 3);
        assert!((out.iter().sum::<f32>() - 1.0).abs() < 1e-3);
        assert!((out[10 * 21 + 7] - out[10 * 21 + 13]).abs() < 1e-5 && (out[7 * 21 + 10] - out[13 * 21 + 10]).abs() < 1e-5);
        assert_eq!(out[0], 0.0);
    }

    #[test]
    fn the_shadow_hugs_the_letters_and_fades_out_before_the_pictures_edge() {
        for font in [12, 15, 18, 24, 36] {
            let k = key(&["il", "Notes"], font);
            let p = draw(&k).expect("a picture");
            let (w, h) = (p.width as usize, p.height as usize);
            assert_eq!((p.width, p.height), (k.line.0 + 2 * room(font), 2 * k.line.1 + 2 * room(font)));
            let alpha = |x: usize, y: usize| p.data[(y * w + x) * 4 + 3];
            for x in 0..w {
                assert!(alpha(x, 0) <= 2 && alpha(x, h - 1) <= 2, "font {font}");
            }
            // "il" is a few pixels wide: beside it, where the longer second line still has its shadow, there is none
            let y = room(font) as usize + k.line.1 as usize / 2;
            assert!(alpha(w / 2, y) > 120, "font {font}: {}", alpha(w / 2, y));
            assert!(alpha(w / 2 - font as usize * 2, y) < 40, "font {font}: a box, not the letters");
        }
    }

    /// White letters on a white picture are read by the shadow alone: right beside the ink it has to darken the picture enough.
    #[test]
    fn the_edges_of_the_letters_read_on_a_white_picture() {
        for font in [12, 15, 18, 24] {
            let k = key(&["Notes"], font);
            let p = draw(&k).unwrap();
            let (w, tall) = (p.width, k.line.1 + 2 * room(font));
            let ink = rf_win::text_mask::line("Notes", "Segoe UI", font, (w, tall), false).unwrap();
            let covered = |x: i32, y: i32| x >= 0 && y >= 0 && x < w as i32 && y < tall as i32 && ink[(y * w as i32 + x) as usize] > 200;
            let mut beside = Vec::new();
            for y in 0..tall as i32 {
                for x in 0..w as i32 {
                    if ink[(y * w as i32 + x) as usize] == 0 && [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(dx, dy)| covered(x + dx, y + dy)) {
                        beside.push(p.data[((y * w as i32 + x) * 4 + 3) as usize] as f32 / 255.0);
                    }
                }
            }
            let mean = beside.iter().sum::<f32>() / beside.len() as f32 * opacity(0.6);
            let v = 1.0 - mean;
            let contrast = label_shadow::contrast(1.0, label_shadow::luminance((v, v, v)));
            assert!(contrast >= 4.5, "font {font}: {contrast} at {mean}");
        }
    }

    #[test]
    fn a_brighter_picture_gets_a_darker_shadow() {
        assert!(opacity(0.0) < opacity(0.3) && opacity(0.3) < opacity(0.6));
        assert_eq!(opacity(0.6), 1.0);
    }
}
