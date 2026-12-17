//! The active stream (D5, Ryan: video while a task runs, screenshots only
//! while idle). One thread per monitor holds a Desktop Duplication
//! (`dupl`) and waits for the OS to report a change; each change updates the
//! model's grid of that monitor (`grid`) in the changed cells only, and is
//! published as the monitor's latest frame. A still monitor costs nothing.
//!
//! Kept per monitor, for the length of a task:
//! - the latest frame (RGBA and luminance on the model's grid): what the
//!   model is sent for exact pointing, and what the screen checks read
//!   instead of a BitBlt;
//! - where and when the picture changed (the OS dirty and move rectangles,
//!   on the grid): "did anything change since t" without comparing pixels;
//! - one frame per slot of `1/fps` s over the last [`WINDOW_S_MAX`] s: the
//!   clip each model turn gets of what happened since its last look.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::change::{Gray, Rect};
use crate::grid::Grid;
use crate::monitors::Monitor;
use crate::video::{PART_FRAMES_MIN, RawFrame, SegmentEncoder, SegmentSpec, WINDOW_S_MAX};

/// Longest wait for one desktop change before looking at the stop flag.
const WAIT_MS: u32 = 50;
/// Changes closer together than this are folded into one (the OS keeps
/// collecting dirty rectangles meanwhile): at most ~30 updates a second.
const MIN_GAP: Duration = Duration::from_millis(33);
/// How long the change log keeps entries.
const CHANGES_FOR: Duration = Duration::from_secs(15);
/// Wait between attempts to open a lost duplication again.
const REOPEN_AFTER: Duration = Duration::from_millis(250);

/// One monitor's picture at one moment, on the model's grid.
#[derive(Debug)]
pub struct Snapshot {
    pub w: u32,
    pub h: u32,
    pub rgba: Arc<Vec<u8>>,
    pub gray: Arc<Gray>,
    /// Counts the published changes of this monitor.
    pub seq: u64,
    pub at: Instant,
}

impl Snapshot {
    /// The frame as the JPEG a screenshot would be (`idle::JPEG_QUALITY`).
    pub fn jpeg(&self) -> Result<Vec<u8>, String> {
        let rgb: Vec<u8> = self.rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        let img = image::RgbImage::from_raw(self.w, self.h, rgb).ok_or("frame size mismatch")?;
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, crate::idle::JPEG_QUALITY)
            .encode_image(&img)
            .map_err(|e| format!("jpeg encode: {e}"))?;
        Ok(out)
    }
}

/// What a monitor's thread did, for the probe and the receipts.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub monitor: u32,
    /// Published changes.
    pub updates: u64,
    /// Rectangles the OS reported in them.
    pub rects: u64,
    /// Times the duplication was lost and opened again.
    pub reopened: u64,
    /// Time to copy the changed rectangles and recompute their cells, per
    /// update, in microseconds (the last 512).
    pub work_us: Vec<u32>,
    pub error: Option<String>,
}

#[derive(Default)]
struct State {
    latest: Option<Arc<Snapshot>>,
    /// (when, where on the grid) per published change.
    changes: VecDeque<(Instant, Vec<Rect>)>,
    /// (slot, frame): the last frame of each slot that had a change.
    slots: VecDeque<(i64, Arc<Snapshot>)>,
    stats: Stats,
    /// The thread gave up (or never started): why.
    failed: Option<String>,
}

/// A task's stream of every monitor. Dropping it stops the threads.
pub struct Recorder {
    monitors: Vec<Monitor>,
    states: Vec<Arc<Mutex<State>>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    origin: Instant,
    pub fps: u32,
}

/// One clip on disk: what a model turn is sent of a monitor.
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub monitor: u32,
    pub path: PathBuf,
    pub fps: u32,
    pub frames: usize,
    /// Frames that differ from the one before.
    pub distinct: usize,
    pub seconds: f64,
    pub bytes: u64,
    pub encode_ms: u64,
}

/// Frames of one monitor for a clip, one per slot, oldest first.
pub struct Frames {
    pub w: u32,
    pub h: u32,
    pub frames: Vec<Arc<Vec<u8>>>,
    /// Frames that differ from the one before (the first counts).
    pub distinct: usize,
}

impl Recorder {
    /// Start streaming `monitors` at `fps` clip frames a second. Never fails
    /// as a whole: a monitor whose duplication cannot open reports why in
    /// [`Recorder::ready`].
    pub fn start(monitors: &[Monitor], fps: u32) -> Recorder {
        let stop = Arc::new(AtomicBool::new(false));
        let origin = Instant::now();
        let fps = fps.max(1);
        let mut states = Vec::new();
        let mut threads = Vec::new();
        for m in monitors {
            let state = Arc::new(Mutex::new(State {
                stats: Stats { monitor: m.id, ..Stats::default() },
                ..State::default()
            }));
            states.push(state.clone());
            let (m, stop) = (*m, stop.clone());
            let spawned = std::thread::Builder::new()
                .name(format!("lh-stream-{}", m.id))
                .spawn(move || run(m, fps, origin, &state, &stop));
            match spawned {
                Ok(t) => threads.push(t),
                Err(e) => states.last().unwrap().lock().unwrap().failed = Some(format!("thread: {e}")),
            }
        }
        Recorder { monitors: monitors.to_vec(), states, stop, threads, origin, fps }
    }

    fn state(&self, id: u32) -> Option<&Arc<Mutex<State>>> {
        self.monitors.iter().position(|m| m.id == id).map(|i| &self.states[i])
    }

    /// Wait up to `timeout` for every monitor's first frame. Per monitor:
    /// `Ok` once it streams, `Err(why)` when it cannot.
    pub fn ready(&self, timeout: Duration) -> Vec<(u32, Result<(), String>)> {
        let until = Instant::now() + timeout;
        loop {
            let all: Vec<(u32, Option<Result<(), String>>)> = self
                .monitors
                .iter()
                .zip(&self.states)
                .map(|(m, s)| {
                    let s = s.lock().unwrap();
                    let r = match (&s.latest, &s.failed) {
                        (Some(_), _) => Some(Ok(())),
                        (None, Some(e)) => Some(Err(e.clone())),
                        (None, None) => None,
                    };
                    (m.id, r)
                })
                .collect();
            if all.iter().all(|(_, r)| r.is_some()) || Instant::now() >= until {
                return all
                    .into_iter()
                    .map(|(id, r)| (id, r.unwrap_or_else(|| Err(format!("no first frame within {} ms", timeout.as_millis())))))
                    .collect();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The monitor's latest frame; `None` when it does not stream.
    pub fn latest(&self, id: u32) -> Option<Arc<Snapshot>> {
        self.state(id)?.lock().unwrap().latest.clone()
    }

    /// Where the picture changed after `t` (grid rectangles). `None` when
    /// the monitor does not stream, so "no change" is never a guess.
    pub fn changes_since(&self, id: u32, t: Instant) -> Option<Vec<Rect>> {
        let s = self.state(id)?.lock().unwrap();
        s.latest.as_ref()?;
        if s.failed.is_some() {
            return None;
        }
        Some(s.changes.iter().filter(|(at, _)| *at > t).flat_map(|(_, r)| r.iter().copied()).collect())
    }

    fn slot_of(&self, t: Instant) -> i64 {
        (t.saturating_duration_since(self.origin).as_micros() as i64) * self.fps as i64 / 1_000_000
    }

    /// One frame per slot from `since` to now (at most the window, at least
    /// [`PART_FRAMES_MIN`]): a slot with no change repeats the frame before.
    pub fn frames_since(&self, id: u32, since: Instant, max_frames: usize) -> Option<Frames> {
        let s = self.state(id)?.lock().unwrap();
        let latest = s.latest.as_ref()?;
        let now = self.slot_of(Instant::now());
        let max = (max_frames as i64).min((WINDOW_S_MAX * self.fps) as i64).max(PART_FRAMES_MIN);
        let first = self.slot_of(since).max(now - max + 1).min(now - PART_FRAMES_MIN + 1);
        let mut frames = Vec::new();
        let mut distinct = 0;
        let mut last: Option<u64> = None;
        for slot in first..=now {
            let f = s
                .slots
                .iter()
                .rev()
                .find(|(sl, _)| *sl <= slot)
                .or_else(|| s.slots.front())
                .map(|(_, f)| f)
                .unwrap_or(latest);
            if last != Some(f.seq) {
                distinct += 1;
                last = Some(f.seq);
            }
            frames.push(f.rgba.clone());
        }
        Some(Frames { w: latest.w, h: latest.h, frames, distinct })
    }

    /// Write `monitor`'s clip since `since` to `out` as an MP4.
    pub fn clip(&self, id: u32, since: Instant, max_frames: usize, encoder: &dyn SegmentEncoder, out: &Path) -> Result<Clip, String> {
        let f = self.frames_since(id, since, max_frames).ok_or_else(|| format!("monitor {id} does not stream"))?;
        let spec = SegmentSpec::new(self.fps, WINDOW_S_MAX)?;
        let raw: Vec<RawFrame> = f.frames.iter().map(|p| RawFrame { w: f.w, h: f.h, rgba: p.clone() }).collect();
        let began = Instant::now();
        encoder.encode(&raw, &spec, out)?;
        let encode_ms = began.elapsed().as_millis() as u64;
        let bytes = std::fs::metadata(out).map_err(|e| format!("clip {}: {e}", out.display()))?.len();
        Ok(Clip {
            monitor: id,
            path: out.to_path_buf(),
            fps: self.fps,
            frames: raw.len(),
            distinct: f.distinct,
            seconds: raw.len() as f64 / self.fps as f64,
            bytes,
            encode_ms,
        })
    }

    pub fn stats(&self) -> Vec<Stats> {
        self.states
            .iter()
            .map(|s| {
                let s = s.lock().unwrap();
                let mut st = s.stats.clone();
                st.error = s.failed.clone().or(st.error);
                st
            })
            .collect()
    }

    pub fn monitors(&self) -> &[Monitor] {
        &self.monitors
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// One monitor's thread: open, wait for changes, publish, open again when
/// the OS takes the duplication away.
#[cfg(windows)]
fn run(m: Monitor, fps: u32, origin: Instant, state: &Mutex<State>, stop: &AtomicBool) {
    use crate::dupl::{Duplication, Lost, Next};
    let (w, h) = crate::idle::model_size(m.width, m.height);
    let grid = match Grid::new(m.width, m.height, w, h) {
        Ok(g) => g,
        Err(e) => {
            state.lock().unwrap().failed = Some(e);
            return;
        }
    };
    let (mut rgba, mut gray) = (vec![0u8; (w * h * 4) as usize], vec![0u8; (w * h) as usize]);
    let mut seq = 0u64;
    let mut opened_once = false;
    while !stop.load(Ordering::SeqCst) {
        let mut dupl = match Duplication::open(&m) {
            Ok(d) => d,
            Err(e) => {
                if !opened_once {
                    state.lock().unwrap().failed = Some(e);
                    return;
                }
                state.lock().unwrap().stats.error = Some(e);
                std::thread::sleep(REOPEN_AFTER);
                continue;
            }
        };
        if opened_once {
            state.lock().unwrap().stats.reopened += 1;
        }
        opened_once = true;
        while !stop.load(Ordering::SeqCst) {
            let began = Instant::now();
            let mut bad: Option<String> = None;
            let next = dupl.next(WAIT_MS, |px, pitch, rects| {
                for r in rects {
                    if let Err(e) = grid.update(px, pitch, true, Some(*r), &mut rgba, &mut gray) {
                        bad = Some(e);
                    }
                }
            });
            if let Some(e) = bad {
                state.lock().unwrap().failed = Some(e);
                return;
            }
            match next {
                Ok(Next::Quiet) | Ok(Next::PointerOnly) => {}
                Ok(Next::Changed { rects, .. }) => {
                    let work = began.elapsed();
                    seq += 1;
                    let at = Instant::now();
                    let snap = Arc::new(Snapshot {
                        w,
                        h,
                        rgba: Arc::new(rgba.clone()),
                        gray: Arc::new(grid.gray(&gray)),
                        seq,
                        at,
                    });
                    let on_grid: Vec<Rect> = rects.iter().filter_map(|r| grid.grid_rect(*r)).collect();
                    let slot = (at.saturating_duration_since(origin).as_micros() as i64) * fps as i64 / 1_000_000;
                    let mut s = state.lock().unwrap();
                    s.latest = Some(snap.clone());
                    s.changes.push_back((at, on_grid));
                    while s.changes.front().is_some_and(|(t, _)| at.duration_since(*t) > CHANGES_FOR) {
                        s.changes.pop_front();
                    }
                    if s.slots.back().is_some_and(|(sl, _)| *sl == slot) {
                        s.slots.pop_back();
                    }
                    s.slots.push_back((slot, snap));
                    let cutoff = slot - (WINDOW_S_MAX * fps) as i64;
                    while s.slots.len() > 1 && s.slots[1].0 <= cutoff {
                        s.slots.pop_front();
                    }
                    s.stats.updates += 1;
                    s.stats.rects += rects.len() as u64;
                    if s.stats.work_us.len() == 512 {
                        s.stats.work_us.remove(0);
                    }
                    s.stats.work_us.push(work.as_micros().min(u32::MAX as u128) as u32);
                    drop(s);
                    // Let the OS gather the next changes for a moment.
                    if let Some(rest) = MIN_GAP.checked_sub(began.elapsed()) {
                        std::thread::sleep(rest);
                    }
                }
                Err(Lost::Reopen(e)) => {
                    state.lock().unwrap().stats.error = Some(e);
                    break;
                }
                Err(Lost::Failed(e)) => {
                    state.lock().unwrap().stats.error = Some(e);
                    std::thread::sleep(REOPEN_AFTER);
                    break;
                }
            }
        }
    }
}

#[cfg(not(windows))]
fn run(_m: Monitor, _fps: u32, _origin: Instant, state: &Mutex<State>, _stop: &AtomicBool) {
    state.lock().unwrap().failed = Some("the stream needs Windows Desktop Duplication".into());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recorder with no threads whose state the test writes.
    fn fake(fps: u32) -> Recorder {
        let m = Monitor { id: 0, left: 0, top: 0, width: 8, height: 4, primary: true, scale: 1.0 };
        Recorder {
            monitors: vec![m],
            states: vec![Arc::new(Mutex::new(State::default()))],
            stop: Arc::new(AtomicBool::new(false)),
            threads: vec![],
            origin: Instant::now() - Duration::from_secs(20),
            fps,
        }
    }

    fn snap(seq: u64, at: Instant) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            w: 8,
            h: 4,
            rgba: Arc::new(vec![seq as u8; 128]),
            gray: Arc::new(Gray { w: 8, h: 4, px: vec![seq as u8; 32] }),
            seq,
            at,
        })
    }

    #[test]
    fn a_clip_repeats_frames_across_still_slots_and_keeps_the_minimum() {
        let r = fake(4);
        let now = Instant::now();
        let now_slot = r.slot_of(now);
        {
            let mut s = r.states[0].lock().unwrap();
            // A change 2 s ago and one 0.5 s ago.
            let a = snap(1, now - Duration::from_secs(2));
            let b = snap(2, now - Duration::from_millis(500));
            s.slots.push_back((now_slot - 8, a.clone()));
            s.slots.push_back((now_slot - 2, b.clone()));
            s.latest = Some(b);
        }
        let f = r.frames_since(0, now - Duration::from_secs(3), 40).unwrap();
        // 3 s at 4 fps, plus the current slot.
        assert!(f.frames.len() >= 12 && f.frames.len() <= 14, "{}", f.frames.len());
        assert_eq!(f.distinct, 2);
        assert_eq!(f.frames.last().unwrap()[0], 2);
        // A look 10 ms ago still gets the minimum frame count.
        let short = r.frames_since(0, now - Duration::from_millis(10), 40).unwrap();
        assert_eq!(short.frames.len() as i64, PART_FRAMES_MIN);
        // A long gap is cut to the window.
        let long = r.frames_since(0, now - Duration::from_secs(60), 400).unwrap();
        assert_eq!(long.frames.len(), (WINDOW_S_MAX * 4) as usize);
        assert!(r.frames_since(7, now, 40).is_none(), "an unknown monitor has no clip");
    }

    #[test]
    fn changes_since_is_none_without_a_stream_and_lists_rects_after_t() {
        let r = fake(3);
        let t0 = Instant::now();
        assert!(r.changes_since(0, t0).is_none(), "no frame yet: no claim");
        {
            let mut s = r.states[0].lock().unwrap();
            s.latest = Some(snap(1, t0));
            s.changes.push_back((t0 - Duration::from_millis(5), vec![Rect { x0: 0, y0: 0, x1: 1, y1: 1 }]));
            s.changes.push_back((t0 + Duration::from_millis(5), vec![Rect { x0: 2, y0: 2, x1: 3, y1: 3 }]));
        }
        assert_eq!(r.changes_since(0, t0).unwrap(), vec![Rect { x0: 2, y0: 2, x1: 3, y1: 3 }]);
        assert!(r.changes_since(0, t0 + Duration::from_secs(1)).unwrap().is_empty());
        r.states[0].lock().unwrap().failed = Some("lost".into());
        assert!(r.changes_since(0, t0).is_none(), "a failed stream makes no claim");
    }

    #[test]
    fn a_clip_goes_through_the_encoder_with_its_numbers() {
        let r = fake(3);
        let now = Instant::now();
        {
            let mut s = r.states[0].lock().unwrap();
            s.slots.push_back((r.slot_of(now), snap(1, now)));
            s.latest = Some(snap(1, now));
        }
        let dir = std::env::temp_dir().join("lh-perceive-stream-clip");
        let _ = std::fs::remove_dir_all(&dir);
        let out = dir.join("m0.mp4");
        let c = r.clip(0, now - Duration::from_secs(2), 40, &crate::video::FixtureEncoder, &out).unwrap();
        assert_eq!((c.monitor, c.fps, c.distinct), (0, 3, 1));
        assert!(c.frames >= 6 && c.frames <= 8, "{}", c.frames);
        assert!(c.bytes > 0 && c.path == out);
        assert!(r.clip(5, now, 40, &crate::video::FixtureEncoder, &out).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_snapshot_encodes_as_a_jpeg() {
        let j = snap(9, Instant::now()).jpeg().unwrap();
        assert_eq!(&j[..2], &[0xFF, 0xD8]);
    }
}
