//! Did the screen change? (idea #2 in docs/ideas-from-skydive-clones.md, Ryan
//! picked it 2026-12-16.) And has the spot the model is about to click changed
//! since the screenshot it saw? (idea #3.)
//!
//! Everything here is pure: a [`Gray`] is a luminance image on the SAME grid
//! as the screenshot the model was sent (one gray pixel per image pixel), so a
//! model point `(x, y)` indexes it directly.
//!
//! Noise this must not call a change:
//! - a blinking text caret: a changed region one or two pixels thin
//!   ([`THIN_PX`]);
//! - a clock ticking somewhere else on the screen: a small region away from
//!   where LiteHands acted (below [`ELSEWHERE_PX`]);
//! - a clock ticking inside the region it acted on: pixels that were already
//!   changing before the action, between the screenshot the model saw and the
//!   moment before the action (the [`Mask`] of volatile pixels).
//!
//! Reference read on GitHub only, not copied: BOT-HARI-01/opendive
//! `src/core/frameDiff.ts` (`diffGray`, `roiDiff`), saadkamal/opensky
//! `app/controls/guard.js` (`after`, `patchMatches`), EschatiaLabs/localdive
//! `src/localdive/agent/decision.py` (`_screen_signature`).

/// A pixel counts as changed when its luminance moved by more than this
/// (0..255). Same order as opendive's 24: JPEG and resampling noise stay under.
pub const PIXEL_DELTA: u8 = 24;
/// A changed region at most this many pixels across (in either direction) and
/// at most [`THIN_LEN`] long is a caret, not a change.
pub const THIN_PX: u32 = 2;
pub const THIN_LEN: u32 = 48;
/// Changed pixels needed inside the action's region to call it "changed here".
pub const NEAR_PX: usize = 6;
/// Changed pixels needed outside the action's region to call it "changed
/// elsewhere": about a 30x30 patch, so a ticking clock does not count.
pub const ELSEWHERE_PX: usize = 900;
/// Any one region this big counts wherever it is.
pub const BLOB_PX: usize = 400;
/// For "send this monitor again?": any real (non-caret) change of this many
/// pixels. Low on purpose: a typed word must never be judged "unchanged".
pub const ANY_PX: usize = 12;
/// Half-size of the patch around a target point the stale check compares.
pub const STALE_RADIUS: i32 = 24;

/// A luminance image (one byte per pixel, row-major).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gray {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

impl Gray {
    /// Area-average an RGBA buffer of `src_w`x`src_h` down to `w`x`h` and
    /// take its luminance (BT.601 integer weights). Exact: the same pixels in
    /// give the same bytes out, so a still screen compares equal.
    pub fn downsample(rgba: &[u8], src_w: u32, src_h: u32, w: u32, h: u32) -> Result<Gray, String> {
        if rgba.len() != (src_w as usize) * (src_h as usize) * 4 {
            return Err(format!("rgba is {} bytes, not {src_w}x{src_h}x4", rgba.len()));
        }
        if w == 0 || h == 0 || w > src_w || h > src_h {
            return Err(format!("cannot sample {src_w}x{src_h} to {w}x{h}"));
        }
        let (sw, sh) = (src_w as usize, src_h as usize);
        let (w, h) = (w as usize, h as usize);
        // Column spans once; row spans per output row.
        let cols: Vec<(usize, usize)> = (0..w).map(|x| (x * sw / w, ((x + 1) * sw / w).max(x * sw / w + 1))).collect();
        let mut px = vec![0u8; w * h];
        let mut row_sum = vec![0u32; w];
        for (y, out_row) in px.chunks_exact_mut(w).enumerate() {
            let (y0, y1) = (y * sh / h, ((y + 1) * sh / h).max(y * sh / h + 1));
            row_sum.iter_mut().for_each(|s| *s = 0);
            for sy in y0..y1 {
                let line = &rgba[sy * sw * 4..(sy + 1) * sw * 4];
                for (x, &(x0, x1)) in cols.iter().enumerate() {
                    let mut s = 0u32;
                    for p in line[x0 * 4..x1 * 4].chunks_exact(4) {
                        s += 77 * p[0] as u32 + 150 * p[1] as u32 + 29 * p[2] as u32;
                    }
                    row_sum[x] += s;
                }
            }
            for (x, out) in out_row.iter_mut().enumerate() {
                let n = ((y1 - y0) * (cols[x].1 - cols[x].0)) as u32;
                *out = (row_sum[x] / (n * 256)) as u8;
            }
        }
        Ok(Gray { w: w as u32, h: h as u32, px })
    }

    fn at(&self, x: u32, y: u32) -> u8 {
        self.px[(y * self.w + x) as usize]
    }
}

/// A rectangle in gray pixels, `x0..x1` by `y0..y1` (end exclusive).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Rect {
    /// A square of half-size `r` around a point.
    pub fn around(x: i32, y: i32, r: i32) -> Rect {
        Rect { x0: x - r, y0: y - r, x1: x + r + 1, y1: y + r + 1 }
    }

    pub fn grow(self, r: i32) -> Rect {
        Rect { x0: self.x0 - r, y0: self.y0 - r, x1: self.x1 + r, y1: self.y1 + r }
    }

    pub fn union(self, o: Rect) -> Rect {
        Rect { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }

    /// Clipped to a `w`x`h` image; `None` when nothing is left.
    pub fn clip(self, w: u32, h: u32) -> Option<Rect> {
        let r = Rect { x0: self.x0.max(0), y0: self.y0.max(0), x1: self.x1.min(w as i32), y1: self.y1.min(h as i32) };
        (r.x0 < r.x1 && r.y0 < r.y1).then_some(r)
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

/// Pixels that were changing on their own (a clock, an animation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mask {
    w: u32,
    h: u32,
    on: Vec<bool>,
}

impl Mask {
    pub fn count(&self) -> usize {
        self.on.iter().filter(|b| **b).count()
    }
}

/// The pixels that differ between two frames taken with no action of ours in
/// between: each changed region's box, widened sideways by three times its
/// own height and by 2 up and down. A clock whose seconds digit ticked is
/// masked along its line, so the next digits ticking (tens, then the minute
/// across the colon) are not taken for a change. Measured 2026-12-17 with
/// `litehands-app --probe change` on the fixture window, key samples: 3 of
/// 14 false with a 2 px growth, 2 of 25 with one height (both minute
/// rollovers). `None` when the frames are not the same size.
pub fn volatile(a: &Gray, b: &Gray) -> Option<Mask> {
    if (a.w, a.h) != (b.w, b.h) {
        return None;
    }
    let changed: Vec<bool> = a.px.iter().zip(&b.px).map(|(p, q)| p.abs_diff(*q) > PIXEL_DELTA).collect();
    let (w, h) = (a.w as i32, a.h as i32);
    let mut on = vec![false; a.px.len()];
    for (bx, _) in regions(&changed, a.w, a.h) {
        let side = 3 * (bx.y1 - bx.y0).max(2);
        let r = Rect { x0: bx.x0 - side, y0: bx.y0 - 2, x1: bx.x1 + side, y1: bx.y1 + 2 };
        for y in r.y0.max(0)..r.y1.min(h) {
            for x in r.x0.max(0)..r.x1.min(w) {
                on[(y * w + x) as usize] = true;
            }
        }
    }
    Some(Mask { w: a.w, h: a.h, on })
}

/// The 8-connected regions of `marked` pixels: each region's box and its
/// pixel indexes.
fn regions(marked: &[bool], w: u32, h: u32) -> Vec<(Rect, Vec<usize>)> {
    let (w, h) = (w as usize, h as usize);
    let mut seen = vec![false; w * h];
    let mut out = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for start in 0..w * h {
        if !marked[start] || seen[start] {
            continue;
        }
        seen[start] = true;
        stack.push(start);
        let mut members = Vec::new();
        let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
        while let Some(i) = stack.pop() {
            members.push(i);
            let (x, y) = (i % w, i / w);
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
            for ny in y.saturating_sub(1)..(y + 2).min(h) {
                for nx in x.saturating_sub(1)..(x + 2).min(w) {
                    let n = ny * w + nx;
                    if marked[n] && !seen[n] {
                        seen[n] = true;
                        stack.push(n);
                    }
                }
            }
        }
        let bx = Rect { x0: x0 as i32, y0: y0 as i32, x1: x1 as i32 + 1, y1: y1 as i32 + 1 };
        out.push((bx, members));
    }
    out
}

/// What changed between `before` and `after`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// Pixels over [`PIXEL_DELTA`], before any filtering.
    pub raw_px: usize,
    /// Of those, in caret-thin regions (ignored).
    pub thin_px: usize,
    /// Of those, in the volatile mask (ignored).
    pub volatile_px: usize,
    /// Counted pixels (not thin, not volatile) inside the action's region.
    pub near_px: usize,
    /// Counted pixels outside it.
    pub elsewhere_px: usize,
    /// Pixels in the largest counted region.
    pub largest_px: usize,
    /// Counted regions.
    pub regions: usize,
    /// The frames were different sizes: everything changed.
    pub resized: bool,
}

/// The verdict on one action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Something changed in the action's region.
    Near,
    /// Nothing changed there, but something sizeable did elsewhere.
    Elsewhere,
    /// No visible change.
    None,
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Near => "near",
            Verdict::Elsewhere => "elsewhere",
            Verdict::None => "none",
        }
    }
}

impl Change {
    pub fn counted_px(&self) -> usize {
        self.near_px + self.elsewhere_px
    }

    /// The verdict for an action whose region was compared.
    pub fn verdict(&self) -> Verdict {
        if self.resized || self.near_px >= NEAR_PX {
            Verdict::Near
        } else if self.elsewhere_px >= ELSEWHERE_PX || self.largest_px >= BLOB_PX {
            Verdict::Elsewhere
        } else {
            Verdict::None
        }
    }

    /// For "has this monitor changed since it was last sent?": any change
    /// that is not a caret blink.
    pub fn any(&self) -> bool {
        self.resized || self.counted_px() >= ANY_PX
    }
}

/// A spot redrawn this many times since the last look, at least
/// [`VOLATILE_RATE`] times a second, is a clock or an animation, not news.
pub const VOLATILE_REPEATS: usize = 3;
pub const VOLATILE_RATE: f64 = 0.6;

/// Auto vision (Ryan 2026-12-17 via Sentinel becb7072): did a monitor
/// really change since the model's last look, judged from the stream's
/// dirty rectangles (`rects`, every one logged in `seconds`)? Caret-thin
/// rectangles are ignored; so is a spot redrawn [`VOLATILE_REPEATS`] or more
/// times at [`VOLATILE_RATE`] a second or faster (a ticking clock: once a
/// second at the same place). Whatever is left is real motion. Returns the
/// verdict and why, for the turn's log line.
pub fn real_motion(rects: &[Rect], seconds: f64) -> (bool, String) {
    let area = |r: &Rect| ((r.x1 - r.x0).max(0) as i64) * ((r.y1 - r.y0).max(0) as i64);
    let thin = |r: &Rect| {
        let (w, h) = ((r.x1 - r.x0) as u32, (r.y1 - r.y0) as u32);
        (w <= THIN_PX && h <= THIN_LEN) || (h <= THIN_PX && w <= THIN_LEN)
    };
    let overlap = |a: &Rect, b: &Rect| {
        let w = (a.x1.min(b.x1) - a.x0.max(b.x0)).max(0) as i64;
        let h = (a.y1.min(b.y1) - a.y0.max(b.y0)).max(0) as i64;
        2 * w * h >= area(a).min(area(b)).max(1)
    };
    let solid: Vec<&Rect> = rects.iter().filter(|r| !thin(r) && area(r) > 0).collect();
    let thin_n = rects.len() - solid.len();
    let mut volatile = 0;
    let mut real: Vec<&Rect> = Vec::new();
    for r in &solid {
        let times = solid.iter().filter(|o| overlap(r, o)).count();
        if times >= VOLATILE_REPEATS && times as f64 / seconds.max(0.1) >= VOLATILE_RATE {
            volatile += 1;
        } else {
            real.push(r);
        }
    }
    let why = format!(
        "{} change(s) in {seconds:.1} s: {thin_n} caret-thin, {volatile} at a spot redrawn {VOLATILE_REPEATS}+ times (clock, animation), {} real",
        rects.len(),
        real.len()
    );
    (!real.is_empty(), why)
}

/// Compare two frames. `region` is where the action happened (gray pixels);
/// `None` means "anywhere" (everything is near). `ignore` masks pixels that
/// were changing on their own.
pub fn compare(before: &Gray, after: &Gray, region: Option<Rect>, ignore: Option<&Mask>) -> Change {
    if (before.w, before.h) != (after.w, after.h) {
        return Change { resized: true, ..Default::default() };
    }
    let w = before.w as usize;
    let ignore = ignore.filter(|m| (m.w, m.h) == (before.w, before.h));
    let mut change = Change::default();
    let mut marked = vec![false; before.px.len()];
    for (i, (p, q)) in before.px.iter().zip(&after.px).enumerate() {
        if p.abs_diff(*q) > PIXEL_DELTA {
            change.raw_px += 1;
            if ignore.is_some_and(|m| m.on[i]) {
                change.volatile_px += 1;
            } else {
                marked[i] = true;
            }
        }
    }
    for (bx, members) in regions(&marked, before.w, before.h) {
        let (bw, bh) = ((bx.x1 - bx.x0) as u32, (bx.y1 - bx.y0) as u32);
        if bw.min(bh) <= THIN_PX && bw.max(bh) <= THIN_LEN {
            change.thin_px += members.len();
            continue;
        }
        change.regions += 1;
        change.largest_px = change.largest_px.max(members.len());
        for &i in &members {
            let (x, y) = ((i % w) as i32, (i / w) as i32);
            if region.is_none_or(|r| r.contains(x, y)) {
                change.near_px += 1;
            } else {
                change.elsewhere_px += 1;
            }
        }
    }
    change
}

/// The stale check (idea #3): compare the patch around `(x, y)` in the frame
/// the model saw with the frame now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Patch {
    /// Mean absolute luminance difference in the patch.
    pub mean: f64,
    /// Fraction of patch pixels over [`PIXEL_DELTA`].
    pub fraction: f64,
    pub stale: bool,
}

/// The spot changed enough that the model's point may now hit something else:
/// a control appeared, vanished or moved. A caret blink or a ticking digit in
/// the patch moves neither number that far.
pub fn patch_stale(seen: &Gray, now: &Gray, x: i32, y: i32) -> Patch {
    if (seen.w, seen.h) != (now.w, now.h) {
        return Patch { mean: 255.0, fraction: 1.0, stale: true };
    }
    let Some(r) = Rect::around(x, y, STALE_RADIUS).clip(seen.w, seen.h) else {
        return Patch { mean: 255.0, fraction: 1.0, stale: true };
    };
    let (mut sum, mut over, mut n) = (0u64, 0u64, 0u64);
    for yy in r.y0..r.y1 {
        for xx in r.x0..r.x1 {
            let d = seen.at(xx as u32, yy as u32).abs_diff(now.at(xx as u32, yy as u32));
            sum += d as u64;
            over += (d > PIXEL_DELTA) as u64;
            n += 1;
        }
    }
    let mean = sum as f64 / n as f64;
    let fraction = over as f64 / n as f64;
    Patch { mean, fraction, stale: mean >= 12.0 || fraction >= 0.25 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(w: u32, h: u32, v: u8) -> Gray {
        Gray { w, h, px: vec![v; (w * h) as usize] }
    }

    fn paint(g: &mut Gray, r: Rect, v: u8) {
        for y in r.y0..r.y1 {
            for x in r.x0..r.x1 {
                g.px[(y as u32 * g.w + x as u32) as usize] = v;
            }
        }
    }

    #[test]
    fn a_still_screen_is_unchanged() {
        let a = flat(200, 100, 128);
        let c = compare(&a, &a.clone(), Some(Rect::around(50, 50, 10)), None);
        assert_eq!(c, Change::default());
        assert_eq!(c.verdict(), Verdict::None);
        assert!(!c.any());
    }

    #[test]
    fn auto_vision_sees_a_new_word_but_not_a_clock_or_a_caret() {
        let r = |x0, y0, x1, y1| Rect { x0, y0, x1, y1 };
        let clock = r(300, 10, 380, 24);
        let caret = r(100, 50, 101, 64);
        // A clock ticked four times and the caret blinked in 4 s: nothing new.
        let quiet = [clock, caret, clock, caret, clock, clock];
        let (real, why) = real_motion(&quiet, 4.0);
        assert!(!real, "{why}");
        assert!(why.contains("2 caret-thin") && why.contains("4 at a spot") && why.ends_with("0 real"), "{why}");
        // Plus a word appearing once: real.
        let mut words = quiet.to_vec();
        words.push(r(40, 120, 260, 140));
        assert!(real_motion(&words, 4.0).0);
        // The words line redrawn twice (a word every 5 s) is still news.
        assert!(real_motion(&[r(40, 120, 260, 140), r(40, 120, 300, 140)], 6.0).0);
        // But the same spot four times in a long wait is not volatile when slow.
        let slow = [clock, clock, clock];
        assert!(real_motion(&slow, 20.0).0, "three redraws in 20 s is a change, not a clock");
        assert!(!real_motion(&[], 3.0).0);
    }

    #[test]
    fn a_blinking_caret_is_not_a_change() {
        let a = flat(200, 100, 255);
        let mut b = a.clone();
        // A 1x14 caret right where the action happened.
        paint(&mut b, Rect { x0: 40, y0: 30, x1: 41, y1: 44 }, 0);
        let c = compare(&a, &b, Some(Rect::around(40, 36, 20)), None);
        assert_eq!(c.thin_px, 14);
        assert_eq!(c.verdict(), Verdict::None);
        assert!(!c.any(), "the monitor is not sent again for a caret");
    }

    #[test]
    fn typed_text_at_the_caret_is_a_change_here() {
        let a = flat(200, 100, 255);
        let mut b = a.clone();
        // "hi" at image scale: two 4x8 glyph blobs next to the caret.
        paint(&mut b, Rect { x0: 41, y0: 32, x1: 45, y1: 40 }, 20);
        paint(&mut b, Rect { x0: 46, y0: 32, x1: 50, y1: 40 }, 20);
        let c = compare(&a, &b, Some(Rect::around(40, 36, 20)), None);
        assert_eq!(c.near_px, 64);
        assert_eq!(c.verdict(), Verdict::Near);
        assert!(c.any());
    }

    #[test]
    fn a_clock_elsewhere_is_not_a_change_but_a_dialog_is() {
        let a = flat(400, 200, 200);
        let mut clock = a.clone();
        paint(&mut clock, Rect { x0: 350, y0: 180, x1: 362, y1: 190 }, 0); // a 12x10 digit
        let c = compare(&a, &clock, Some(Rect::around(50, 50, 20)), None);
        assert_eq!((c.near_px, c.elsewhere_px), (0, 120));
        assert_eq!(c.verdict(), Verdict::None);
        let mut dialog = a.clone();
        paint(&mut dialog, Rect { x0: 150, y0: 60, x1: 250, y1: 140 }, 30);
        assert_eq!(compare(&a, &dialog, Some(Rect::around(50, 50, 20)), None).verdict(), Verdict::Elsewhere);
    }

    #[test]
    fn a_clock_inside_the_region_is_ignored_once_seen_ticking() {
        let seen = flat(200, 100, 200);
        let mut before = seen.clone();
        paint(&mut before, Rect { x0: 60, y0: 40, x1: 70, y1: 50 }, 0); // ticked once before the action
        let mut after = before.clone();
        paint(&mut after, Rect { x0: 60, y0: 40, x1: 70, y1: 50 }, 90); // ticks again after it
        let region = Some(Rect::around(64, 44, 30));
        assert_eq!(compare(&before, &after, region, None).verdict(), Verdict::Near, "unmasked, it looks like a change");
        let mask = volatile(&seen, &before).unwrap();
        let c = compare(&before, &after, region, Some(&mask));
        assert_eq!(c.volatile_px, 100);
        assert_eq!(c.verdict(), Verdict::None);
    }

    /// The seconds digit ticked before the action; the tens digit next to it
    /// ticks after. Same line of text, so masked too.
    #[test]
    fn the_digit_next_to_a_ticking_one_is_masked_too() {
        let seen = flat(200, 100, 200);
        let mut before = seen.clone();
        paint(&mut before, Rect { x0: 72, y0: 40, x1: 80, y1: 52 }, 0); // seconds digit, 8x12
        let mut after = before.clone();
        paint(&mut after, Rect { x0: 62, y0: 40, x1: 70, y1: 52 }, 0); // tens digit, left of it
        let mask = volatile(&seen, &before).unwrap();
        let c = compare(&before, &after, Some(Rect::around(70, 46, 30)), Some(&mask));
        assert_eq!(c.verdict(), Verdict::None, "{c:?}");
        // A word typed 40 px away on the same line is not masked.
        let mut typed = before.clone();
        paint(&mut typed, Rect { x0: 20, y0: 40, x1: 40, y1: 52 }, 0);
        assert_eq!(compare(&before, &typed, Some(Rect::around(30, 46, 30)), Some(&mask)).verdict(), Verdict::Near);
    }

    #[test]
    fn a_resized_frame_is_a_change() {
        let c = compare(&flat(10, 10, 0), &flat(12, 10, 0), None, None);
        assert!(c.resized && c.any());
        assert_eq!(c.verdict(), Verdict::Near);
    }

    #[test]
    fn the_stale_check_ignores_a_caret_but_not_a_new_control() {
        let seen = flat(300, 200, 240);
        let mut caret = seen.clone();
        paint(&mut caret, Rect { x0: 100, y0: 90, x1: 101, y1: 104 }, 0);
        assert!(!patch_stale(&seen, &caret, 100, 96).stale);
        let mut menu = seen.clone();
        paint(&mut menu, Rect { x0: 80, y0: 80, x1: 160, y1: 160 }, 60); // a menu opened over the point
        let p = patch_stale(&seen, &menu, 100, 96);
        assert!(p.stale, "{p:?}");
        assert!(patch_stale(&seen, &flat(10, 10, 0), 1, 1).stale, "another size is stale");
    }

    #[test]
    fn downsample_averages_and_is_exact_on_repeat() {
        // 4x2 RGBA: left half white, right half black.
        let mut rgba = Vec::new();
        for _ in 0..2 {
            for x in 0..4 {
                let v = if x < 2 { 255 } else { 0 };
                rgba.extend([v, v, v, 255]);
            }
        }
        let g = Gray::downsample(&rgba, 4, 2, 2, 1).unwrap();
        assert_eq!(g.px, vec![255, 0]);
        assert_eq!(Gray::downsample(&rgba, 4, 2, 2, 1).unwrap(), g, "same pixels, same bytes");
        assert!(Gray::downsample(&rgba, 4, 2, 8, 1).is_err(), "never upsample");
        assert!(Gray::downsample(&rgba[..8], 4, 2, 2, 1).is_err(), "short buffer");
        // Uneven: 1280 from 3440 keeps every output pixel covered.
        let big = vec![100u8; 3440 * 4 * 3];
        let g = Gray::downsample(&big, 3440, 3, 1280, 1).unwrap();
        assert!(g.px.iter().all(|&v| v == 100), "BT.601 weights sum to 256");
    }
}
