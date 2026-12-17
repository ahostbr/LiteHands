//! The monitor list: one entry per physical monitor in VIRTUAL-DESKTOP
//! coordinates (T2.1). Left monitors carry negative `left`; the whole list is
//! part of every frame record so WS3 can map model coordinates back to screen.

/// One monitor in virtual-desktop pixels. `scale` is the DPI scale factor
/// (1.0, 1.25, ...) captured at enumeration time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Monitor {
    /// Zero-based index, stable within one enumeration pass.
    pub id: u32,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub scale: f64,
}

impl Monitor {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left
            && x < self.left + self.width as i32
            && y >= self.top
            && y < self.top + self.height as i32
    }

    pub fn long_side(&self) -> u32 {
        self.width.max(self.height)
    }
}

/// The monitor list. A struct, not a `Vec` alias: it owns the query methods
/// (orphan rule) and makes "the list" a value WS5 can hold across cycles.
#[derive(Clone, Debug, Default)]
pub struct Layout(Vec<Monitor>);

impl Layout {
    pub fn from_monitors(monitors: Vec<Monitor>) -> Self {
        Self(monitors)
    }

    pub fn monitors(&self) -> &[Monitor] {
        &self.0
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Monitor> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, id: u32) -> Option<&Monitor> {
        self.0.iter().find(|m| m.id == id)
    }

    pub fn ids(&self) -> Vec<u32> {
        self.0.iter().map(|m| m.id).collect()
    }

    pub fn push(&mut self, m: Monitor) {
        self.0.push(m);
    }

    pub fn retain(&mut self, keep: impl FnMut(&Monitor) -> bool) {
        self.0.retain(keep);
    }

    /// Monitors present here but missing from `newer` (unplugged/disabled
    /// mid-run): the negative path logs one `monitor_lost` per entry and
    /// keeps capturing the rest.
    pub fn lost_since(&self, newer: &Layout) -> Vec<Monitor> {
        self.0
            .iter()
            .filter(|m| !newer.ids().contains(&m.id))
            .copied()
            .collect()
    }
}

impl<'a> IntoIterator for &'a Layout {
    type Item = &'a Monitor;
    type IntoIter = std::slice::Iter<'a, Monitor>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Tracks which monitors the run believes exist. Each cycle hands the fresh
/// enumeration to [`MonitorWatch::reconcile`]; the returned `lost` list is
/// what the caller logs (`perceive/monitor_lost`) while capture continues on
/// the rest (sub-ws2-perception.md negative path).
#[derive(Clone, Debug)]
pub struct MonitorWatch {
    known: Layout,
}

impl MonitorWatch {
    pub fn new(initial: Layout) -> Self {
        Self { known: initial }
    }

    pub fn reconcile(&mut self, current: Layout) -> Vec<Monitor> {
        let lost = self.known.lost_since(&current);
        self.known = current;
        lost
    }

    pub fn known(&self) -> &Layout {
        &self.known
    }
}

/// The desktop area (left, top, right, bottom; right and bottom excluded) a
/// live run is limited to. Set by the harness's `--only-area`; unset, the
/// whole desktop is LiteHands'.
pub const ONLY_AREA_ENV: &str = "LITEHANDS_ONLY_AREA";

/// [`ONLY_AREA_ENV`], parsed. A bad value is an error, never "no limit".
pub fn only_area() -> Result<Option<[i32; 4]>, String> {
    match std::env::var(ONLY_AREA_ENV) {
        Ok(v) if !v.trim().is_empty() => parse_area(&v).map(Some),
        _ => Ok(None),
    }
}

/// "l,t,r,b" with l < r and t < b.
pub fn parse_area(v: &str) -> Result<[i32; 4], String> {
    let n: Vec<i32> = v
        .split(',')
        .map(|s| s.trim().parse::<i32>().map_err(|e| format!("{ONLY_AREA_ENV}: {v:?}: {e}")))
        .collect::<Result<_, _>>()?;
    match n[..] {
        [l, t, r, b] if l < r && t < b => Ok([l, t, r, b]),
        _ => Err(format!("{ONLY_AREA_ENV}: {v:?} is not left,top,right,bottom")),
    }
}

pub fn area_contains(a: [i32; 4], x: i32, y: i32) -> bool {
    x >= a[0] && x < a[2] && y >= a[1] && y < a[3]
}

/// Ryan's box, MEASURED from `capture::enumerate()` on 2026-12-15:
/// 3440x1440 primary centre at the origin, 1920x1080 right at (3440,0),
/// 1920x1080 left at (-1920,3) — negative-x left monitor included.
pub fn ryan_box_layout() -> Layout {
    Layout::from_monitors(vec![
        Monitor { id: 0, left: -1920, top: 3, width: 1920, height: 1080, primary: false, scale: 1.0 },
        Monitor { id: 1, left: 0, top: 0, width: 3440, height: 1440, primary: true, scale: 1.0 },
        Monitor { id: 2, left: 3440, top: 0, width: 1920, height: 1080, primary: false, scale: 1.0 },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_area_parses_strictly_and_excludes_its_far_edges() {
        let a = parse_area(" 3440, 0,5360 ,1080").unwrap();
        assert_eq!(a, [3440, 0, 5360, 1080]);
        assert!(area_contains(a, 3440, 0) && area_contains(a, 5359, 1079));
        assert!(!area_contains(a, 5360, 500) && !area_contains(a, 3439, 500) && !area_contains(a, 4000, 1080));
        for bad in ["", "1,2,3", "5,0,1,10", "a,b,c,d", "0,0,10,10,1"] {
            assert!(parse_area(bad).is_err(), "{bad:?}");
        }
        // Ryan's right monitor is the only one inside his Mon1 area.
        let mut l = ryan_box_layout();
        l.retain(|m| area_contains(a, m.left + m.width as i32 / 2, m.top + m.height as i32 / 2));
        assert_eq!(l.monitors().iter().map(|m| m.left).collect::<Vec<_>>(), vec![3440]);
    }

    #[test]
    fn layout_helpers() {
        let layout = ryan_box_layout();
        assert_eq!(layout.len(), 3);
        assert_eq!(layout.ids(), vec![0, 1, 2]);
        assert!(layout.get(1).unwrap().primary);
        assert!(layout.get(0).unwrap().contains(-1900, 200));
        assert!(!layout.get(0).unwrap().contains(-2000, 200));
        assert_eq!(layout.get(1).unwrap().long_side(), 3440);
    }

    #[test]
    fn watch_reconciles_a_mocked_monitor_list() {
        // Negative path, mocked list: unplug monitor 2 mid-run.
        let mut watch = MonitorWatch::new(ryan_box_layout());
        let mut current = ryan_box_layout();
        current.retain(|m| m.id != 2);
        let lost = watch.reconcile(current.clone());
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].id, 2);
        // Second cycle with the same (smaller) list: nothing new lost.
        assert!(watch.reconcile(current.clone()).is_empty());
        // And it keeps tracking what is still there.
        assert_eq!(watch.known().ids(), vec![0, 1]);
        // A monitor coming back is not "lost" again on the next drop.
        let mut back = current.clone();
        back.push(Monitor { id: 2, left: 3440, top: 180, width: 1920, height: 1080, primary: false, scale: 1.0 });
        assert!(watch.reconcile(back).is_empty());
    }

    #[test]
    fn lost_since_reports_the_missing_monitor() {
        let old = ryan_box_layout();
        let mut new = old.clone();
        new.retain(|m| m.id != 2);
        let lost = old.lost_since(&new);
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].id, 2);
        // Nothing lost when the list is unchanged or grew.
        assert!(old.lost_since(&old).is_empty());
        let mut grown = old.clone();
        grown.push(Monitor { id: 3, left: 5360, top: 180, width: 1920, height: 1080, primary: false, scale: 1.0 });
        assert!(old.lost_since(&grown).is_empty());
    }
}