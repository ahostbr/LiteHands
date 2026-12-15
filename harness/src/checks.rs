//! Outcome checks: disk and geometry verdicts over the run's log entries.
//!
//! Every check returns a [`CheckReport`] — kind, ok, and a human-readable
//! detail that lands in the receipt. A check never panics; a missing file or
//! unparseable log line is a failed check with a reason, not a crash.

use std::path::Path;

use lh_log::{Entry, Stage, events};
use sha2::{Digest, Sha256};

use crate::task::{Check, subst};

#[derive(Clone, Debug, serde::Serialize)]
pub struct CheckReport {
    pub kind: &'static str,
    pub ok: bool,
    pub detail: String,
}

/// Evaluate one check. `root` anchors relative paths; `vars` feeds
/// `{name}` substitution; `entries` are the run's parsed log lines.
pub fn evaluate(check: &Check, root: &Path, vars: &std::collections::BTreeMap<String, String>, entries: &[Entry]) -> CheckReport {
    let kind = check.kind();
    let result = match check {
        Check::FileExists { path } => {
            match subst(path, vars) {
                Ok(p) => {
                    let full = root.join(&p);
                    if full.is_file() {
                        Ok(format!("exists: {}", full.display()))
                    } else {
                        Err(format!("missing: {}", full.display()))
                    }
                }
                Err(e) => Err(e),
            }
        }
        Check::ShaMatch { path, reference } => {
            let pair = subst(path, vars).and_then(|p| subst(reference, vars).map(|r| (p, r)));
            match pair {
                Err(e) => Err(e),
                Ok((p, r)) => {
                    let (full_p, full_r) = (root.join(&p), root.join(&r));
                    match (sha256_file(&full_p), sha256_file(&full_r)) {
                        (Ok(a), Ok(b)) if a == b => Ok(format!("sha-256 match ({})", &a[..16])),
                        (Ok(a), Ok(b)) => Err(format!("sha mismatch: {} != {}", &a[..16], &b[..16])),
                        (Err(e), _) | (_, Err(e)) => Err(format!("sha_match: {e}")),
                    }
                }
            }
        }
        Check::FileContains { path, text } => {
            let pair = subst(path, vars).and_then(|p| subst(text, vars).map(|t| (p, t)));
            match pair {
                Ok((p, needle)) => {
                    match std::fs::read_to_string(root.join(&p)) {
                        Ok(content) if content.contains(&needle) => Ok(format!("contains {needle:?}")),
                        Ok(_) => Err(format!("{} does not contain {needle:?}", p)),
                        Err(e) => Err(format!("cannot read {p}: {e}")),
                    }
                }
                Err(e) => Err(e),
            }
        }
        Check::JsonField { path, field, equals } => {
            match subst(path, vars) {
                Ok(p) => match std::fs::read_to_string(root.join(&p)) {
                    Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
                        Ok(v) => match v.get(field) {
                            Some(got) if got == equals => Ok(format!("{field} == {equals}")),
                            Some(got) => Err(format!("{field} is {got}, expected {equals}")),
                            None => Err(format!("field {field:?} absent in {p}")),
                        },
                        Err(e) => Err(format!("cannot parse JSON {p}: {e}")),
                    },
                    Err(e) => Err(format!("cannot read {p}: {e}")),
                },
                Err(e) => Err(e),
            }
        }
        Check::PointInRect { x, y, w, h } => {
            // Geometry: any act/point event of this run inside the rect.
            // Points carry no task_id by schema; the suite runs one task at
            // a time, so run-scoped matching is unambiguous.
            let hit = entries.iter().find(|e| {
                e.stage == Stage::Act && e.event == events::POINT && inside(e, *x, *y, *w, *h)
            });
            match hit {
                Some(e) => Ok(format!("point ({}, {}) inside rect ({x},{y},{w}x{h})", e.data["x"], e.data["y"])),
                None => Err(format!("no point event inside rect ({x},{y},{w}x{h})")),
            }
        }
        Check::AnswerContains { text } => {
            match subst(text, vars) {
                Ok(needle) => {
                    let hit = entries.iter().find(|e| {
                        e.stage == Stage::Model
                            && e.event == events::TURN_END
                            && e.data.get("text").and_then(|t| t.as_str()).is_some_and(|t| t.contains(&needle))
                    });
                    match hit {
                        Some(_) => Ok(format!("answer contains {needle:?}")),
                        None => Err(format!("no turn_end answer contains {needle:?}")),
                    }
                }
                Err(e) => Err(e),
            }
        }
    };
    match result {
        Ok(detail) => CheckReport { kind, ok: true, detail },
        Err(detail) => CheckReport { kind, ok: false, detail },
    }
}

fn inside(entry: &Entry, rx: i32, ry: i32, rw: i32, rh: i32) -> bool {
    let (Some(px), Some(py)) = (entry.data["x"].as_i64(), entry.data["y"].as_i64()) else {
        return false;
    };
    let (px, py) = (px as i32, py as i32);
    px >= rx && px < rx + rw && py >= ry && py < ry + rh
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn vars() -> BTreeMap<String, String> {
        [("sandbox".to_string(), "sb".to_string())].into_iter().collect()
    }

    fn point_entry(x: i32, y: i32) -> Entry {
        Entry {
            ts: lh_log::format_ts(0),
            run_id: "r".into(),
            task_id: None,
            stage: Stage::Act,
            event: events::POINT.into(),
            data: json!({ "x": x, "y": y }),
        }
    }

    #[test]
    fn file_exists_and_contains() {
        let dir = std::env::temp_dir().join("lh-harness-checks-exists");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sb")).unwrap();
        std::fs::write(dir.join("sb/a.txt"), "hello world").unwrap();

        let ok = evaluate(
            &Check::FileExists { path: "{sandbox}/a.txt".into() },
            &dir,
            &vars(),
            &[],
        );
        assert!(ok.ok, "{}", ok.detail);

        let missing = evaluate(
            &Check::FileExists { path: "{sandbox}/gone.txt".into() },
            &dir,
            &vars(),
            &[],
        );
        assert!(!missing.ok);

        let contains = evaluate(
            &Check::FileContains { path: "{sandbox}/a.txt".into(), text: "world".into() },
            &dir,
            &vars(),
            &[],
        );
        assert!(contains.ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha_match_compares_at_runtime() {
        let dir = std::env::temp_dir().join("lh-harness-checks-sha");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("orig.txt"), "same content").unwrap();
        std::fs::write(dir.join("copy.txt"), "same content").unwrap();
        std::fs::write(dir.join("diff.txt"), "different").unwrap();

        let ok = evaluate(
            &Check::ShaMatch { path: "copy.txt".into(), reference: "orig.txt".into() },
            &dir,
            &vars(),
            &[],
        );
        assert!(ok.ok, "{}", ok.detail);
        let bad = evaluate(
            &Check::ShaMatch { path: "diff.txt".into(), reference: "orig.txt".into() },
            &dir,
            &vars(),
            &[],
        );
        assert!(!bad.ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_field_check() {
        let dir = std::env::temp_dir().join("lh-harness-checks-json");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("out.json"), r#"{"name":"Ryan","n":3}"#).unwrap();

        let ok = evaluate(
            &Check::JsonField { path: "out.json".into(), field: "name".into(), equals: json!("Ryan") },
            &dir,
            &vars(),
            &[],
        );
        assert!(ok.ok, "{}", ok.detail);
        let bad = evaluate(
            &Check::JsonField { path: "out.json".into(), field: "n".into(), equals: json!(4) },
            &dir,
            &vars(),
            &[],
        );
        assert!(!bad.ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn point_in_rect_is_geometric() {
        let entries = vec![point_entry(10, 20), point_entry(500, 600)];
        let hit = evaluate(&Check::PointInRect { x: 0, y: 0, w: 100, h: 100 }, Path::new("."), &vars(), &entries);
        assert!(hit.ok, "{}", hit.detail);
        let miss = evaluate(&Check::PointInRect { x: 200, y: 200, w: 50, h: 50 }, Path::new("."), &vars(), &entries);
        assert!(!miss.ok);
        // Exclusive upper bound: (100,100) is OUTSIDE a 100x100 rect at 0,0.
        let edge = evaluate(&Check::PointInRect { x: 0, y: 0, w: 100, h: 100 }, Path::new("."), &vars(), &[point_entry(100, 100)]);
        assert!(!edge.ok);
    }

    #[test]
    fn answer_contains_scans_turn_end_text() {
        let answer = Entry {
            ts: lh_log::format_ts(0),
            run_id: "r".into(),
            task_id: None,
            stage: Stage::Model,
            event: events::TURN_END.into(),
            data: json!({ "text": "The registration failed because the DLL is missing." }),
        };
        let ok = evaluate(&Check::AnswerContains { text: "registration failed".into() }, Path::new("."), &vars(), &[answer.clone()]);
        assert!(ok.ok);
        let miss = evaluate(&Check::AnswerContains { text: "not in there".into() }, Path::new("."), &vars(), &[answer]);
        assert!(!miss.ok);
    }
}