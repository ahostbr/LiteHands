//! The model's grid of a monitor: its pixels area-averaged down to the size
//! the model is sent (`idle::model_size`), kept up to date one changed region
//! at a time. The active stream (`stream`) feeds it the rectangles the OS
//! reports as changed, so a still screen costs nothing and a blinking caret
//! costs a few cells.
//!
//! The luminance it keeps is the same, byte for byte, as
//! [`Gray::downsample`] of the same pixels: the change checks compare a
//! stream frame with a screenshot's gray as like with like.

use std::ops::Range;

use crate::change::Gray;

/// A rectangle in source (monitor) pixels, end exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SrcRect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

/// How a monitor's `sw`x`sh` pixels fold into a `w`x`h` grid: the source
/// span of every grid column and row (the spans `Gray::downsample` uses).
#[derive(Clone, Debug)]
pub struct Grid {
    pub sw: u32,
    pub sh: u32,
    pub w: u32,
    pub h: u32,
    cols: Vec<(usize, usize)>,
    rows: Vec<(usize, usize)>,
}

fn spans(src: usize, dst: usize) -> Vec<(usize, usize)> {
    (0..dst).map(|i| (i * src / dst, ((i + 1) * src / dst).max(i * src / dst + 1))).collect()
}

/// The cells whose spans touch `a..b`.
fn touching(spans: &[(usize, usize)], a: usize, b: usize) -> Range<usize> {
    let first = spans.partition_point(|s| s.1 <= a);
    let end = spans.partition_point(|s| s.0 < b);
    first..end.max(first)
}

impl Grid {
    pub fn new(sw: u32, sh: u32, w: u32, h: u32) -> Result<Grid, String> {
        if w == 0 || h == 0 || w > sw || h > sh {
            return Err(format!("cannot fold {sw}x{sh} into {w}x{h}"));
        }
        Ok(Grid { sw, sh, w, h, cols: spans(sw as usize, w as usize), rows: spans(sh as usize, h as usize) })
    }

    /// The grid cells a source rectangle touches (columns, rows).
    pub fn cells(&self, r: SrcRect) -> (Range<usize>, Range<usize>) {
        let x1 = r.x1.min(self.sw) as usize;
        let y1 = r.y1.min(self.sh) as usize;
        (touching(&self.cols, r.x0 as usize, x1), touching(&self.rows, r.y0 as usize, y1))
    }

    /// The grid rectangle (in model pixels) a source rectangle touches.
    pub fn grid_rect(&self, r: SrcRect) -> Option<crate::change::Rect> {
        let (cx, cy) = self.cells(r);
        (!cx.is_empty() && !cy.is_empty()).then(|| crate::change::Rect {
            x0: cx.start as i32,
            y0: cy.start as i32,
            x1: cx.end as i32,
            y1: cy.end as i32,
        })
    }

    /// Recompute the cells `r` touches from `src` (BGRA when `bgra`, else
    /// RGBA; `pitch` bytes per source row) into `rgba` (the grid as RGBA) and
    /// `gray` (its luminance). `None` recomputes everything.
    pub fn update(&self, src: &[u8], pitch: usize, bgra: bool, r: Option<SrcRect>, rgba: &mut [u8], gray: &mut [u8]) -> Result<(), String> {
        let (w, h) = (self.w as usize, self.h as usize);
        if rgba.len() != w * h * 4 || gray.len() != w * h {
            return Err(format!("grid buffers are not {w}x{h}"));
        }
        if pitch < self.sw as usize * 4 || src.len() < pitch * (self.sh as usize - 1) + self.sw as usize * 4 {
            return Err(format!("source is smaller than {}x{} at pitch {pitch}", self.sw, self.sh));
        }
        let (cx, cy) = match r {
            Some(r) => self.cells(r),
            None => (0..w, 0..h),
        };
        let (ri, bi) = if bgra { (2, 0) } else { (0, 2) };
        for y in cy {
            let (y0, y1) = self.rows[y];
            for x in cx.clone() {
                let (x0, x1) = self.cols[x];
                let (mut l, mut cr, mut cg, mut cb) = (0u32, 0u32, 0u32, 0u32);
                for sy in y0..y1 {
                    let line = &src[sy * pitch + x0 * 4..sy * pitch + x1 * 4];
                    for p in line.chunks_exact(4) {
                        let (pr, pg, pb) = (p[ri] as u32, p[1] as u32, p[bi] as u32);
                        l += 77 * pr + 150 * pg + 29 * pb;
                        cr += pr;
                        cg += pg;
                        cb += pb;
                    }
                }
                let n = ((y1 - y0) * (x1 - x0)) as u32;
                let i = y * w + x;
                gray[i] = (l / (n * 256)) as u8;
                rgba[i * 4..i * 4 + 4].copy_from_slice(&[(cr / n) as u8, (cg / n) as u8, (cb / n) as u8, 255]);
            }
        }
        Ok(())
    }

    /// The grid's luminance as a [`Gray`].
    pub fn gray(&self, px: &[u8]) -> Gray {
        Gray { w: self.w, h: self.h, px: px.to_vec() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic, busy RGBA picture.
    fn picture(w: u32, h: u32, seed: u32) -> Vec<u8> {
        (0..w * h)
            .flat_map(|i| {
                let v = i.wrapping_mul(2_654_435_761).wrapping_add(seed);
                [(v >> 3) as u8, (v >> 11) as u8, (v >> 19) as u8, 255]
            })
            .collect()
    }

    fn to_bgra(rgba: &[u8]) -> Vec<u8> {
        let mut b = rgba.to_vec();
        b.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
        b
    }

    #[test]
    fn its_gray_is_byte_for_byte_gray_downsample() {
        let (sw, sh, w, h) = (344, 144, 128, 54); // the 3440x1440 ratio
        let rgba = picture(sw, sh, 7);
        let grid = Grid::new(sw, sh, w, h).unwrap();
        let (mut small, mut gray) = (vec![0; (w * h * 4) as usize], vec![0; (w * h) as usize]);
        grid.update(&to_bgra(&rgba), sw as usize * 4, true, None, &mut small, &mut gray).unwrap();
        assert_eq!(grid.gray(&gray), Gray::downsample(&rgba, sw, sh, w, h).unwrap());
    }

    #[test]
    fn a_region_update_equals_a_full_recompute() {
        let (sw, sh, w, h) = (344, 144, 128, 54);
        let before = picture(sw, sh, 1);
        let mut after = before.clone();
        // Paint a 30x9 patch at (100, 40) in source pixels.
        let r = SrcRect { x0: 100, y0: 40, x1: 130, y1: 49 };
        for y in r.y0..r.y1 {
            for x in r.x0..r.x1 {
                let i = ((y * sw + x) * 4) as usize;
                after[i..i + 3].copy_from_slice(&[250, 10, 10]);
            }
        }
        let grid = Grid::new(sw, sh, w, h).unwrap();
        let n = (w * h) as usize;
        let (mut small, mut gray) = (vec![0; n * 4], vec![0; n]);
        grid.update(&before, sw as usize * 4, false, None, &mut small, &mut gray).unwrap();
        grid.update(&after, sw as usize * 4, false, Some(r), &mut small, &mut gray).unwrap();
        let (mut full_small, mut full_gray) = (vec![0; n * 4], vec![0; n]);
        grid.update(&after, sw as usize * 4, false, None, &mut full_small, &mut full_gray).unwrap();
        assert_eq!(gray, full_gray);
        assert_eq!(small, full_small);
        assert_ne!(gray, {
            let (mut s, mut g) = (vec![0; n * 4], vec![0; n]);
            grid.update(&before, sw as usize * 4, false, None, &mut s, &mut g).unwrap();
            g
        });
    }

    #[test]
    fn cells_cover_the_rect() {
        let grid = Grid::new(3440, 1440, 1280, 536).unwrap();
        let r = SrcRect { x0: 1000, y0: 500, x1: 1003, y1: 501 };
        let (cx, cy) = grid.cells(r);
        assert!(!cx.is_empty() && !cy.is_empty());
        assert!(grid.cols[cx.start].0 <= 1000 && grid.cols[cx.end - 1].1 >= 1003);
        assert!(grid.grid_rect(SrcRect { x0: 4000, y0: 0, x1: 4001, y1: 1 }).is_none());
        let g = grid.grid_rect(r).unwrap();
        assert!(g.x0 >= 371 && g.x1 <= 374, "{g:?}");
    }

    #[test]
    fn a_pitch_wider_than_the_row_is_read_right() {
        let (sw, sh, w, h) = (40, 20, 20, 10);
        let rgba = picture(sw, sh, 3);
        let pitch = (sw as usize + 8) * 4;
        let mut padded = vec![0u8; pitch * sh as usize];
        for y in 0..sh as usize {
            padded[y * pitch..y * pitch + sw as usize * 4].copy_from_slice(&rgba[y * sw as usize * 4..(y + 1) * sw as usize * 4]);
        }
        let grid = Grid::new(sw, sh, w, h).unwrap();
        let n = (w * h) as usize;
        let (mut a, mut ga) = (vec![0; n * 4], vec![0; n]);
        let (mut b, mut gb) = (vec![0; n * 4], vec![0; n]);
        grid.update(&rgba, sw as usize * 4, false, None, &mut a, &mut ga).unwrap();
        grid.update(&padded, pitch, false, None, &mut b, &mut gb).unwrap();
        assert_eq!((a, ga), (b, gb));
        assert!(grid.update(&rgba[..100], sw as usize * 4, false, None, &mut vec![0; n * 4], &mut vec![0; n]).is_err());
    }
}
