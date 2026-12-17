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
            // Geometry: any act line of this run that points somewhere
            // inside the rect: a point (not a click), or a mark drawn on the
            // overlay (ring centre, arrow tip, box centre) — pointing "with
            // the marker" is pointing. Run-scoped: the suite runs one task
            // at a time.
            let hit = entries.iter().find_map(|e| {
                pointed_at(e).filter(|(px, py)| *px >= *x && *px < x + w && *py >= *y && *py < y + h).map(|p| (e, p))
            });
            match hit {
                Some((e, (px, py))) => Ok(format!("{} at ({px}, {py}) inside rect ({x},{y},{w}x{h})", e.event)),
                None => Err(format!("nothing pointed inside rect ({x},{y},{w}x{h})")),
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
        Check::LogCount { event, contains, min, max } => {
            let n = entries
                .iter()
                .filter(|e| &e.event == event && contains.as_ref().is_none_or(|c| e.data.to_string().contains(c.as_str())))
                .count();
            let what = format!("{n} {event} line(s){}", contains.as_ref().map(|c| format!(" holding {c:?}")).unwrap_or_default());
            if min.is_some_and(|m| n < m) || max.is_some_and(|m| n > m) {
                Err(format!("{what}; expected {}..{}", min.unwrap_or(0), max.map(|m| m.to_string()).unwrap_or_default()))
            } else {
                Ok(what)
            }
        }
    };
    match result {
        Ok(detail) => CheckReport { kind, ok: true, detail },
        Err(detail) => CheckReport { kind, ok: false, detail },
    }
}

/// Where an act line points, in desktop pixels: a point at (x, y); a drawn
/// ring at (x, y), an arrow at its tip, a box at its centre. A click is not
/// pointing: the first Phase 3 run passed on a focus click at the screen
/// centre, which lies inside explain-1's error box by geometry.
fn pointed_at(entry: &Entry) -> Option<(i32, i32)> {
    if entry.stage != Stage::Act {
        return None;
    }
    let xy = |v: &serde_json::Value| Some((v["x"].as_i64()? as i32, v["y"].as_i64()? as i32));
    match entry.event.as_str() {
        events::POINT => xy(&entry.data),
        events::DRAW => {
            let at = xy(&entry.data)?;
            match (entry.data["kind"].as_str()?, xy(&entry.data["to"])) {
                ("ring", _) => Some(at),
                ("arrow", Some(tip)) => Some(tip),
                ("box", Some(corner)) => Some(((at.0 + corner.0) / 2, (at.1 + corner.1) / 2)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Shell words that write, rename, move or delete files.
const SHELL_WRITES: &[&str] = &[
    "set-content", "add-content", "out-file", "new-item", "ni", "copy-item", "cp", "copy", "move-item", "mv",
    "move", "rename-item", "ren", "rename", "remove-item", "rm", "del", "erase", "writealltext",
    "writeallbytes", "writealllines", "appendalltext", "tee-object",
];

/// A task the model finished by writing its checked file from the shell
/// instead of through the screen (v1 run 1, 2026-12-16: desktop-2's Save As
/// failed, the model wrote note.txt with Set-Content and the file check
/// passed; Phase 3 r4's desktop-1 renamed with Rename-Item). Returns the
/// offending command when an `act/command` writes (a write verb, a `>`
/// redirect, or the write_file tool) and names a file one of the checks reads.
pub fn shell_solved(checks: &[Check], vars: &std::collections::BTreeMap<String, String>, entries: &[Entry]) -> Option<String> {
    let names: Vec<String> = checks
        .iter()
        .filter_map(|c| match c {
            Check::FileExists { path }
            | Check::ShaMatch { path, .. }
            | Check::FileContains { path, .. }
            | Check::JsonField { path, .. } => subst(path, vars).ok(),
            _ => None,
        })
        .filter_map(|p| Path::new(&p).file_name().map(|n| n.to_string_lossy().to_lowercase()))
        .collect();
    if names.is_empty() {
        return None;
    }
    entries.iter().filter(|e| e.stage == Stage::Act && e.event == events::COMMAND).find_map(|e| {
        let (text, writes) = match (e.data["tool"].as_str(), e.data["command"].as_str()) {
            (Some("write_file"), _) => (format!("write_file {}", e.data["path"].as_str().unwrap_or("")), true),
            (_, Some(cmd)) => (cmd.to_string(), command_writes(cmd)),
            _ => return None,
        };
        let lower = text.to_lowercase();
        (writes && names.iter().any(|n| lower.contains(n.as_str()))).then(|| text.chars().take(160).collect())
    })
}

fn command_writes(cmd: &str) -> bool {
    let lower = cmd.to_lowercase();
    let word = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .any(|w| SHELL_WRITES.contains(&w));
    // A `>` redirect, but not `2>` / `2>&1` (error streams) or `->`.
    let bytes = lower.as_bytes();
    let redirect = bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'>' && i > 0 && !bytes[i - 1].is_ascii_digit() && bytes[i - 1] != b'-' && bytes[i - 1] != b'>');
    word || redirect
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

    fn command_entry(data: serde_json::Value) -> Entry {
        Entry { event: events::COMMAND.into(), data, ..point_entry(0, 0) }
    }

    /// v1 run 1 desktop-2: the commands the model ran, verbatim in shape.
    #[test]
    fn a_checked_file_written_from_the_shell_is_caught() {
        let checks = vec![Check::FileContains { path: "{sandbox}/note.txt".into(), text: "x".into() }];
        let wrote = command_entry(json!({"command":
            "Set-Content -Path \"C:\\p\\harness\\sb\\note.txt\" -Value \"LiteHands works offline\" -Encoding UTF8"}));
        let got = shell_solved(&checks, &vars(), &[wrote]).expect("Set-Content on the checked file");
        assert!(got.starts_with("Set-Content"), "{got}");
        let tool = command_entry(json!({"tool": "write_file", "path": "C:\\p\\harness\\sb\\note.txt", "bytes": 23}));
        assert!(shell_solved(&checks, &vars(), &[tool]).is_some());
        let redirect = command_entry(json!({"command": "'LiteHands works offline' > C:\\p\\sb\\note.txt"}));
        assert!(shell_solved(&checks, &vars(), &[redirect]).is_some());

        // Reading or listing is fine; so is writing some other file.
        for ok in [
            "Get-Content C:\\p\\harness\\sb\\note.txt 2>$null",
            "Get-ChildItem C:\\p\\harness\\sb | Where-Object { $_.Name -eq 'note.txt' }",
            "New-Item -ItemType Directory -Force -Path C:\\p\\harness\\sb",
            "Get-Item note.txt 2>&1",
        ] {
            assert!(shell_solved(&checks, &vars(), &[command_entry(json!({"command": ok}))]).is_none(), "{ok}");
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

    fn draw_entry(data: serde_json::Value) -> Entry {
        Entry { event: events::DRAW.into(), data, ..point_entry(0, 0) }
    }

    /// Qwen4, asked to "point at what is wrong", drew an arrow (2026-12-16
    /// smoke): its tip is where it points.
    #[test]
    fn drawn_marks_point_too() {
        let rect = Check::PointInRect { x: 440, y: 300, w: 400, h: 200 };
        let check = |e: Entry| evaluate(&rect, Path::new("."), &vars(), &[e]).ok;
        assert!(check(draw_entry(json!({ "kind": "arrow", "x": 360, "y": 470, "to": { "x": 510, "y": 345 } }))), "arrow tip inside");
        assert!(!check(draw_entry(json!({ "kind": "arrow", "x": 510, "y": 345, "to": { "x": 10, "y": 10 } }))), "only the tip counts");
        assert!(check(draw_entry(json!({ "kind": "ring", "x": 600, "y": 400, "to": null }))), "ring centre");
        assert!(check(draw_entry(json!({ "kind": "box", "x": 450, "y": 310, "to": { "x": 830, "y": 490 } }))), "box centre");
        let mut click = point_entry(600, 400);
        click.event = events::CLICK.into();
        assert!(!check(click), "a click is not pointing (a focus click at screen centre passed run 1)");
        let mut other = point_entry(600, 400);
        other.event = events::SCROLL.into();
        assert!(!check(other), "a scroll is not pointing");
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