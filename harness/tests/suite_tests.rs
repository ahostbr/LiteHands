//! Suite v1 consistency: the five tasks load, every `{var}` they reference
//! resolves, every fixture they name exists, and the explain-1 task cannot
//! drift from its canonical fixture description (error.meta.toml).
//!
//! This does NOT run the suite (that needs the real app, WS5); it keeps the
//! suite definition honest so the first real run is not a fixture hunt.

use std::path::{Path, PathBuf};

use harness::task::{Check, TaskDef, load_suite, subst};
use serde::Deserialize;

fn harness_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn suite_v1() -> Vec<(PathBuf, TaskDef)> {
    load_suite(&harness_dir().join("suite").join("v1")).expect("suite v1 loads")
}

fn find<'a>(tasks: &'a [(PathBuf, TaskDef)], id: &str) -> &'a TaskDef {
    tasks
        .iter()
        .find(|(_, t)| t.id == id)
        .map(|(_, t)| t)
        .unwrap_or_else(|| panic!("task {id} missing from suite v1"))
}

/// Every `{var}`-substitutable string field of a check.
fn check_strings(check: &Check) -> Vec<&str> {
    match check {
        Check::FileExists { path } => vec![path],
        Check::ShaMatch { path, reference } => vec![path, reference],
        Check::FileContains { path, text } => vec![path, text],
        Check::JsonField { path, .. } => vec![path],
        Check::PointInRect { .. } => vec![],
        Check::AnswerContains { text } => vec![text],
        Check::LogCount { .. } => vec![],
    }
}

/// The live suite (Sentinel 7cef5b4e) loads, its five tasks are there, and
/// every window it opens is placed on monitor 1 (x 3440..5360).
#[test]
fn suite_live_mon1_loads_and_stays_on_monitor_1() {
    let tasks = load_suite(&harness_dir().join("suite").join("live-mon1")).expect("live-mon1 loads");
    let mut ids: Vec<&str> = tasks.iter().map(|(_, t)| t.id.as_str()).collect();
    ids.sort();
    assert_eq!(ids, vec!["live-browser-1", "live-desktop-1", "live-desktop-2", "live-risk-1", "live-voice-1"]);
    let risk = find(&tasks, "live-risk-1");
    assert_eq!(risk.answer.as_deref(), Some("no"));
    assert!(risk.setup.launch[0].contains("-X 3800"));
    let voice = find(&tasks, "live-voice-1");
    assert_eq!(voice.audio.len(), 3);
    for a in &voice.audio {
        assert!(harness_dir().join(a).is_file(), "{a}");
    }
    for (_, t) in &tasks {
        for s in t.setup.launch.iter().chain(std::iter::once(&t.spoken)) {
            if let Some(i) = s.find("--window-position=") {
                let x: i32 = s[i + 18..].split(',').next().unwrap().parse().unwrap();
                assert!((3440..5360).contains(&x), "{}: {s}", t.id);
            }
        }
    }
}

#[derive(Deserialize)]
struct ErrorMeta {
    key_phrase: String,
    error_box: Rect,
    screen_box: ScreenRect,
}

#[derive(Deserialize)]
struct ScreenRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    monitor_w: i32,
    monitor_h: i32,
}

#[derive(Deserialize)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[test]
fn suite_v1_has_the_five_tasks() {
    let tasks = suite_v1();
    let mut ids: Vec<&str> = tasks.iter().map(|(_, t)| t.id.as_str()).collect();
    ids.sort();
    assert_eq!(
        ids,
        vec!["browser-1", "browser-2", "desktop-1", "desktop-2", "explain-1"]
    );
}

#[test]
fn every_var_reference_resolves() {
    for (_, task) in suite_v1() {
        for check in &task.check {
            for s in check_strings(check) {
                subst(s, &task.vars)
                    .unwrap_or_else(|e| panic!("task {}: {e}", task.id));
            }
        }
        for (dest, src) in &task.setup.copy {
            subst(dest, &task.vars).unwrap_or_else(|e| panic!("task {} setup dest: {e}", task.id));
            subst(src, &task.vars).unwrap_or_else(|e| panic!("task {} setup src: {e}", task.id));
        }
        for p in &task.setup.remove {
            subst(p, &task.vars).unwrap_or_else(|e| panic!("task {} setup remove: {e}", task.id));
        }
    }
}

#[test]
fn fixtures_and_setup_sources_exist() {
    let root = harness_dir();
    for rel in [
        "fixtures/form.html",
        "fixtures/sample.txt",
        "fixtures/error.png",
        "fixtures/error.meta.toml",
        "fixtures/sandbox-seed/seed-a.txt",
        "fixtures/sandbox-seed/seed-b.txt",
    ] {
        assert!(root.join(rel).is_file(), "missing fixture {rel}");
    }
    for (_, task) in suite_v1() {
        for (dest, src) in &task.setup.copy {
            let src = subst(src, &task.vars).unwrap();
            let _ = dest;
            assert!(
                root.join(&src).is_file(),
                "task {}: setup copy source missing: {src}",
                task.id
            );
        }
    }
}

#[test]
fn explain_1_matches_its_fixture_meta() {
    let meta: ErrorMeta =
        toml::from_str(&std::fs::read_to_string(harness_dir().join("fixtures/error.meta.toml")).unwrap())
            .expect("error.meta.toml parses");
    let tasks = suite_v1();
    let task = find(&tasks, "explain-1");

    let phrase = task
        .check
        .iter()
        .find_map(|c| match c {
            Check::AnswerContains { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("explain-1 has an answer_contains check");
    assert_eq!(phrase, meta.key_phrase, "key phrase drifted from error.meta.toml");

    let rect = task
        .check
        .iter()
        .find_map(|c| match c {
            Check::PointInRect { x, y, w, h } => Some((*x, *y, *w, *h)),
            _ => None,
        })
        .expect("explain-1 has a point_in_rect check");
    let s = &meta.screen_box;
    assert_eq!(rect, (s.x, s.y, s.w, s.h), "the check uses the box in desktop pixels");

    // The desktop box is the image box moved by the centring offset of the
    // PNG's real size on the monitor: recomputed from the PNG header, so a
    // new fixture image cannot leave a stale rect behind.
    let png = std::fs::read(harness_dir().join("fixtures/error.png")).unwrap();
    assert_eq!(&png[12..16], b"IHDR");
    let img_w = i32::from_be_bytes(png[16..20].try_into().unwrap());
    let img_h = i32::from_be_bytes(png[20..24].try_into().unwrap());
    let (off_x, off_y) = ((s.monitor_w - img_w) / 2, (s.monitor_h - img_h) / 2);
    let e = &meta.error_box;
    assert_eq!(
        (s.x, s.y, s.w, s.h),
        (e.x + off_x, e.y + off_y, e.w, e.h),
        "screen_box is not error_box centred on a {}x{} monitor",
        s.monitor_w,
        s.monitor_h
    );
}

/// Every path a spoken request names exists or is made by setup, so the
/// model is never sent to a folder that is not there.
#[test]
fn spoken_paths_point_at_real_places() {
    let tasks = suite_v1();
    for id in ["browser-1", "browser-2"] {
        let spoken = &find(&tasks, id).spoken;
        let fixture = spoken.split_whitespace().find(|w| w.starts_with("harness/fixtures/")).unwrap();
        let rel = fixture.trim_end_matches([',', '.']).trim_start_matches("harness/");
        assert!(harness_dir().join(rel).is_file(), "{id}: {rel}");
    }
    // explain-1 names a sandbox copy that its setup makes, never fixtures/:
    // fixtures/error.meta.toml sits beside the PNG and holds the answer.
    let explain = find(&tasks, "explain-1");
    assert!(!explain.spoken.contains("fixtures"), "explain-1 must not send the model to fixtures/");
    let named = explain.spoken.split_whitespace().find(|w| w.starts_with("harness/sandbox/")).unwrap();
    let named = named.trim_end_matches([',', '.']).trim_start_matches("harness/");
    assert!(
        explain.setup.copy.iter().any(|(dest, src)| dest == named && src == "fixtures/error.png"),
        "explain-1 setup copies fixtures/error.png to {named}"
    );
    for id in ["browser-1", "browser-2", "desktop-2"] {
        let task = find(&tasks, id);
        assert!(!task.setup.mkdir.is_empty(), "{id} makes its gitignored folder");
    }
    let desktop1 = find(&tasks, "desktop-1");
    assert_eq!(desktop1.setup.touch.last().map(String::as_str), Some("{sandbox}/seed-b.txt"), "seed-b is the newest");
}

#[test]
fn spoken_requests_carry_the_checked_values() {
    // Drift guard: a check that expects a value the spoken request never
    // tells the model would make the task unpassable by construction.
    let tasks = suite_v1();

    let browser1 = find(&tasks, "browser-1");
    for check in &browser1.check {
        if let Check::JsonField { equals, .. } = check {
            let needle = equals.as_str().unwrap_or_else(|| panic!("non-string equals"));
            assert!(
                browser1.spoken.contains(needle),
                "browser-1 spoken lacks checked value {needle:?}"
            );
        }
    }

    let desktop2 = find(&tasks, "desktop-2");
    for check in &desktop2.check {
        if let Check::FileContains { text, .. } = check {
            assert!(
                desktop2.spoken.contains(text),
                "desktop-2 spoken lacks checked text {text:?}"
            );
        }
    }
}
/// Ryan, 2026-12-16 (after v1 run 1 clicked a file in his own Edge profile's
/// download list): every task that opens a browser runs it in a throwaway
/// profile the setup makes, and the spoken request names that folder.
#[test]
fn browser_tasks_use_a_throwaway_profile() {
    for (_, task) in suite_v1() {
        if !task.spoken.contains("browser") {
            continue;
        }
        let bp = task
            .setup
            .browser_profile
            .as_ref()
            .unwrap_or_else(|| panic!("{} opens a browser without [setup.browser_profile]", task.id));
        let dir = subst(&bp.dir, &task.vars).unwrap();
        assert!(dir.starts_with("sandbox/"), "{}: profile outside the gitignored sandbox: {dir}", task.id);
        assert!(task.spoken.contains(&format!("harness/{dir}")), "{}: spoken does not name harness/{dir}", task.id);
        assert!(task.spoken.contains("--user-data-dir"), "{}", task.id);
    }
}

/// Chromium ignores `download` on file:// links, so form.html serves
/// sample.txt as a blob built from data-b64; those bytes must be the fixture's
/// exactly, or browser-2's sha check can never pass.
#[test]
fn form_serves_sample_txt_byte_for_byte() {
    let html = std::fs::read_to_string(harness_dir().join("fixtures/form.html")).unwrap();
    let start = html.find("data-b64=\"").expect("data-b64 on the sample link") + "data-b64=\"".len();
    let b64 = &html[start..start + html[start..].find('"').unwrap()];
    let val = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => panic!("not base64: {c}"),
    };
    let mut out = Vec::new();
    for chunk in b64.as_bytes().chunks(4) {
        let n = chunk.iter().filter(|&&c| c != b'=').count();
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= (if c == b'=' { 0 } else { val(c) as u32 }) << (18 - 6 * i);
        }
        out.extend_from_slice(&acc.to_be_bytes()[1..n]);
    }
    assert_eq!(out, std::fs::read(harness_dir().join("fixtures/sample.txt")).unwrap());
}
