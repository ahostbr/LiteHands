//! The Skydive baseline gate (T1466 WS1 T1.4, decision D13).
//!
//! `harness/baseline.toml` stays EMPTY until Ryan measures Skydive himself.
//! While it is empty the runner prints `BASELINE MISSING` and exits 2 — the
//! suite still runs and still writes its receipt; only the verdict gate is
//! deferred. When filled: print our p50 latency, pass rate and both ratios;
//! exit 1 if speed < 0.8x or accuracy < 0.5x of the baseline.

use std::{fs, path::Path};

use serde::Deserialize;

/// Parsed baseline file. `None` = slot empty (or absent): Ryan has not
/// measured it yet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Baseline {
    /// Skydive voice-to-action latency in seconds.
    pub speed_s: Option<f64>,
    /// Skydive suite pass rate in percent (0-100).
    pub accuracy_pct: Option<f64>,
}

/// The gate's verdict plus the lines the runner should print.
#[derive(Clone, Debug)]
pub struct Gate {
    /// True while the baseline file is (partly) empty.
    pub missing: bool,
    /// Print-ready lines: our numbers and the ratios.
    pub lines: Vec<String>,
    /// None while missing; otherwise the pass/fail of the ratio rules.
    pub ok: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    // Sub-plan spelling is canonical; master.md's shorter spelling is
    // accepted so a filled file cannot fail on wording alone.
    #[serde(rename = "SKYDIVE_SPEED_BASELINE_S", alias = "SKYDIVE_SPEED_BASELINE", default)]
    speed: Option<String>,
    #[serde(rename = "SKYDIVE_ACCURACY_BASELINE", default)]
    accuracy: Option<String>,
}

/// Load and parse the baseline file. A missing FILE is not an error: it is
/// the same state as empty (D13 — nothing blocks before Phase 3).
pub fn load(path: &Path) -> Result<Baseline, String> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Ok(Baseline::default()),
    };
    let raw: Raw = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let parse = |value: Option<String>| -> Result<Option<f64>, String> {
        match value {
            None => Ok(None),
            Some(v) if v.trim().is_empty() => Ok(None),
            Some(v) => v
                .trim()
                .parse::<f64>()
                .map(Some)
                .map_err(|e| format!("{}: bad baseline value {v:?}: {e}", path.display())),
        }
    };
    Ok(Baseline {
        speed_s: parse(raw.speed)?,
        accuracy_pct: parse(raw.accuracy)?,
    })
}

/// Apply the ratio rules. `p50_latency_ms` is our t_first_action -
/// t_speech_end median; `pass_rate_pct` is the suite's pass rate this run.
pub fn evaluate(baseline: &Baseline, p50_latency_ms: Option<i64>, pass_rate_pct: f64) -> Gate {
    let mut lines = vec![format!(
        "our p50 latency: {}",
        match p50_latency_ms {
            Some(ms) => format!("{ms} ms"),
            None => "n/a (no task produced an action)".to_string(),
        }
    )];
    lines.push(format!("our pass rate: {pass_rate_pct:.1}%"));

    let (Some(baseline_s), Some(baseline_pct)) = (baseline.speed_s, baseline.accuracy_pct) else {
        return Gate { missing: true, lines, ok: None };
    };

    let mut ok = true;
    match p50_latency_ms.filter(|ms| *ms > 0) {
        Some(ms) => {
            let ratio = baseline_s / (ms as f64 / 1000.0);
            lines.push(format!("speed ratio: {ratio:.2}x (target >= 0.80)"));
            if ratio < 0.8 {
                ok = false;
            }
        }
        None => {
            // No usable latency sample: the speed gate has nothing to
            // compare. Skip it loudly rather than fail a suite of pure
            // on-disk checks; the accuracy gate still decides.
            lines.push("speed ratio: n/a — no task produced a usable action sample; speed gate skipped".to_string());
        }
    }
    if baseline_pct > 0.0 {
        let ratio = pass_rate_pct / baseline_pct;
        lines.push(format!("accuracy ratio: {ratio:.2}x (target >= 0.50)"));
        if ratio < 0.5 {
            ok = false;
        }
    } else {
        lines.push("accuracy ratio: skipped (baseline <= 0)".to_string());
    }
    Gate { missing: false, lines, ok: Some(ok) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_tmp(name: &str, body: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("lh-harness-baseline");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn empty_and_missing_slots_are_missing() {
        let empty = write_tmp("empty.toml", "SKYDIVE_SPEED_BASELINE_S = \"\"\nSKYDIVE_ACCURACY_BASELINE = \"\"\n");
        let b = load(&empty).unwrap();
        assert_eq!(b, Baseline::default());
        let gate = evaluate(&b, Some(1000), 90.0);
        assert!(gate.missing);
        assert!(gate.ok.is_none());

        let missing_file = std::env::temp_dir().join("lh-harness-baseline/no-such-file.toml");
        let _ = fs::remove_file(&missing_file);
        assert_eq!(load(&missing_file).unwrap(), Baseline::default());
    }

    #[test]
    fn filled_values_parse_and_both_spellings_work() {
        let sub = write_tmp(
            "sub.toml",
            "SKYDIVE_SPEED_BASELINE_S = \"12.5\"\nSKYDIVE_ACCURACY_BASELINE = \"80\"\n",
        );
        assert_eq!(
            load(&sub).unwrap(),
            Baseline { speed_s: Some(12.5), accuracy_pct: Some(80.0) }
        );
        let master = write_tmp(
            "master.toml",
            "SKYDIVE_SPEED_BASELINE = \"12.5\"\nSKYDIVE_ACCURACY_BASELINE = \"80\"\n",
        );
        assert_eq!(
            load(&master).unwrap(),
            Baseline { speed_s: Some(12.5), accuracy_pct: Some(80.0) }
        );
        let bad = write_tmp("bad.toml", "SKYDIVE_SPEED_BASELINE_S = \"fast\"\n");
        assert!(load(&bad).is_err());
    }

    #[test]
    fn ratio_rules_at_the_boundaries() {
        let b = Baseline { speed_s: Some(10.0), accuracy_pct: Some(80.0) };
        // speed 10s / ours 10s = 1.0x >= 0.8; accuracy 80/80 = 1.0 >= 0.5.
        let ok = evaluate(&b, Some(10_000), 80.0);
        assert_eq!(ok.ok, Some(true));
        // speed ratio just under 0.8: ours 13s -> 10/13 = 0.769 -> fail.
        let slow = evaluate(&b, Some(13_000), 80.0);
        assert_eq!(slow.ok, Some(false));
        // accuracy just under half: 39/80 = 0.4875 -> fail.
        let low_acc = evaluate(&b, Some(10_000), 39.0);
        assert_eq!(low_acc.ok, Some(false));
        // exactly at both thresholds passes.
        let edge = evaluate(&b, Some(12_500), 40.0);
        assert_eq!(edge.ok, Some(true), "0.8x and 0.5x are inclusive");
        // no latency sample -> speed gate skipped loudly, accuracy decides.
        let no_sample = evaluate(&b, None, 100.0);
        assert_eq!(no_sample.ok, Some(true));
        assert!(no_sample.lines.iter().any(|l| l.contains("speed gate skipped")));
        let no_sample_low_acc = evaluate(&b, None, 10.0);
        assert_eq!(no_sample_low_acc.ok, Some(false), "accuracy still decides");
    }

    #[test]
    fn zero_accuracy_baseline_skips_the_accuracy_gate() {
        let b = Baseline { speed_s: Some(10.0), accuracy_pct: Some(0.0) };
        let gate = evaluate(&b, Some(10_000), 0.0);
        assert_eq!(gate.ok, Some(true));
        assert!(gate.lines.iter().any(|l| l.contains("skipped")));
    }
}