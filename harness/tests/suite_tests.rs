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
    }
}

#[derive(Deserialize)]
struct ErrorMeta {
    key_phrase: String,
    error_box: Rect,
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
    assert_eq!(
        rect,
        (meta.error_box.x, meta.error_box.y, meta.error_box.w, meta.error_box.h),
        "error box drifted from error.meta.toml"
    );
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