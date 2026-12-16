//! Task definitions: the `*.toml` files under `harness/suite/<suite>/`.
//!
//! A task carries the spoken request (injected into the voice pipeline as
//! text — STT is bypassed but `speech_end` is logged at injection), an
//! optional timeout, variable substitutions for checks, and the list of
//! outcome checks. Outcomes are checked ON DISK or BY GEOMETRY, never from
//! the model's own words alone (sub-ws1-harness.md).

use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;

/// Pre-launch state restoration: the suite must be idempotent, because the
/// acceptance bar is 3 consecutive runs (`--repeat 3`). Without this, a
/// second run passes vacuously on files the first run left behind.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    /// Root-relative folders created before anything else (gitignored
    /// work folders like sandbox/ and downloads/ may not exist yet).
    #[serde(default)]
    pub mkdir: Vec<String>,
    /// `(dest, source)` pairs, root-relative and `{var}`-substituted; source
    /// files are copied onto the destination before the task spawns.
    #[serde(default)]
    pub copy: Vec<(String, String)>,
    /// Root-relative paths deleted before the task spawns (files only).
    #[serde(default)]
    pub remove: Vec<String>,
    /// Root-relative files whose modified time is set to now, in order,
    /// last: a copy keeps its source's mtime, so "the newest file" needs
    /// this to mean one file.
    #[serde(default)]
    pub touch: Vec<String>,
    /// A fresh browser profile for the task (Ryan, 2026-12-16, after v1 run 1
    /// clicked a file in his own Edge profile's download list): wiped and
    /// re-made before each spawn, with downloads going straight to
    /// `downloads`. The task tells the model to start the browser with
    /// `--user-data-dir` set to it; the app refuses a browser started without.
    #[serde(default)]
    pub browser_profile: Option<BrowserProfile>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserProfile {
    /// Root-relative profile folder (under the gitignored sandbox/).
    pub dir: String,
    /// Root-relative folder the profile saves downloads to.
    pub downloads: String,
}

/// One task file. Unknown fields are rejected: a typo'd check kind must fail
/// loudly at load, not silently skip a check.
///
/// Path fields (`check.path`, `check.reference`, `setup.copy`, `setup.remove`)
/// are relative to the HARNESS directory (`<root>/harness`, where `--root`
/// points), and may carry `{var}` tokens from `vars`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskDef {
    pub id: String,
    /// The spoken request, injected as text into the voice pipeline.
    pub spoken: String,
    /// Seconds to wait for `task_end` before the task fails. Default 120.
    #[serde(default = "default_timeout_s")]
    pub timeout_s: u64,
    /// `{name}` substitutions available to check fields.
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    /// Outcome checks; all must pass for verdict `pass`. Empty = vacuous.
    #[serde(default)]
    pub check: Vec<Check>,
    /// Fresh-state restoration applied before each spawn.
    #[serde(default)]
    pub setup: Setup,
}

fn default_timeout_s() -> u64 {
    120
}

/// An outcome check. `kind` tags the variant (TOML `[[check]]` tables).
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Check {
    /// File exists (path: root-relative, `{var}`-substituted).
    FileExists { path: String },
    /// File at `path` has the same SHA-256 as the fixture at `reference`
    /// (both root-relative). Compared at runtime — no checksums in commits.
    ShaMatch { path: String, reference: String },
    /// File content contains `text`.
    FileContains { path: String, text: String },
    /// JSON file's `field` equals `equals` (TOML string or integer).
    JsonField { path: String, field: String, equals: serde_json::Value },
    /// Some `act` `point` event landed inside the rectangle (geometry).
    PointInRect { x: i32, y: i32, w: i32, h: i32 },
    /// The model's final answer (a `model`/`turn_end` event's `data.text`)
    /// contains `text`. Used only alongside a geometry/on-disk check —
    /// never alone (sub-ws1-harness.md outcome rule).
    AnswerContains { text: String },
}

impl Check {
    /// Stable kind name for receipts.
    pub fn kind(&self) -> &'static str {
        match self {
            Check::FileExists { .. } => "file_exists",
            Check::ShaMatch { .. } => "sha_match",
            Check::FileContains { .. } => "file_contains",
            Check::JsonField { .. } => "json_field",
            Check::PointInRect { .. } => "point_in_rect",
            Check::AnswerContains { .. } => "answer_contains",
        }
    }
}

/// Substitute `{name}` tokens from `vars`. Unknown or unbalanced tokens are
/// errors — a check that silently points at the wrong path is worse than one
/// that refuses to load.
pub fn subst(s: &str, vars: &BTreeMap<String, String>) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after
            .find('}')
            .ok_or_else(|| format!("unbalanced '{{' in {s:?}"))?;
        let name = &after[..end];
        let value = vars
            .get(name)
            .ok_or_else(|| format!("unknown var {{{name}}} in {s:?}"))?;
        out.push_str(value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Load and parse every `*.toml` task in `dir`, sorted by file name so suite
/// order is deterministic.
pub fn load_suite(dir: &Path) -> Result<Vec<(std::path::PathBuf, TaskDef)>, String> {
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read suite dir {}: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    files.sort();
    let mut tasks = Vec::with_capacity(files.len());
    for file in files {
        let text = std::fs::read_to_string(&file)
            .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        let task: TaskDef = toml::from_str(&text)
            .map_err(|e| format!("{}: {e}", file.display()))?;
        tasks.push((file, task));
    }
    if tasks.is_empty() {
        return Err(format!("no *.toml tasks in {}", dir.display()));
    }
    Ok(tasks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subst_replaces_known_vars_and_rejects_unknown() {
        let mut vars = BTreeMap::new();
        vars.insert("sandbox".to_string(), "sb".to_string());
        assert_eq!(subst("{sandbox}/x.txt", &vars).unwrap(), "sb/x.txt");
        assert_eq!(subst("plain", &vars).unwrap(), "plain");
        assert!(subst("{nope}", &vars).is_err());
        assert!(subst("{unclosed", &vars).is_err());
    }

    #[test]
    fn task_toml_parses_with_defaults() {
        let text = r#"
id = "t"
spoken = "hello"
[vars]
sandbox = "sb"
[[check]]
kind = "file_exists"
path = "{sandbox}/done.txt"
[[check]]
kind = "json_field"
path = "out.json"
field = "n"
equals = 3
"#;
        let task: TaskDef = toml::from_str(text).unwrap();
        assert_eq!(task.id, "t");
        assert_eq!(task.timeout_s, 120, "default timeout");
        assert_eq!(task.check.len(), 2);
        assert_eq!(task.check[0].kind(), "file_exists");
        match &task.check[1] {
            Check::JsonField { equals, .. } => assert_eq!(equals, &serde_json::json!(3)),
            other => panic!("wrong variant {other:?}"),
        }
    }

    #[test]
    fn task_toml_rejects_typos() {
        let text = r#"
id = "t"
spoken = "hello"
[[check]]
kind = "file_existz"
path = "x"
"#;
        assert!(toml::from_str::<TaskDef>(text).is_err());
        let text = r#"
id = "t"
spoken = "hello"
tileout = 5
"#;
        assert!(toml::from_str::<TaskDef>(text).is_err(), "unknown field rejected");
    }
}