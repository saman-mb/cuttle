//! Quota-aware auto local-only flip (issue #26).
//!
//! The router classifies cloud upstream responses and appends quota events
//! (402 billing, 429 rate-limit/quota) as JSONL to the run-dir events file.
//! The controller sweep tails that file and applies [`should_flip_local_only`];
//! when the decision fires, the flip goes through the same edit path as
//! `cuttle local on` (`cluster_edit::set_local_only`: validate → backup →
//! atomic write) plus [`crate::apply::apply_rendered_cluster`]. The flip is
//! sticky — nothing here ever flips back; `cuttle local off` is the only
//! way out, and the next sweep after it clears the visibility marker.

use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

/// One cloud-model response the router classified as quota trouble.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaEvent {
    /// Unix epoch seconds (the router's decision-log timestamp shape).
    pub ts: f64,
    pub model: String,
    pub provider: String,
    /// Upstream HTTP status: 402 (billing) or 429 (rate limit/quota).
    pub status: u16,
}

/// Sliding window for rate-limit accumulation, in seconds. One 429 is rate
/// limiting; two or more inside this window is quota death. A 402 flips on
/// its own but only while it is inside the window.
pub const FLIP_WINDOW_SECS: f64 = 600.0;

/// 429 events within [`FLIP_WINDOW_SECS`] needed to flip.
pub const RATE_LIMIT_FLIP_COUNT: usize = 2;

/// `gateway.cloud_budget` from cluster.yaml. The percent thresholds are
/// parsed here so the config shape is accepted today; the live flip trigger
/// is the 402/429 event stream, so [`should_flip_local_only`] only reads
/// events (quota-API-driven budget checks are a later wave).
#[derive(Debug, Clone, PartialEq)]
pub struct CloudBudgetConfig {
    pub warn_at_pct: Option<f64>,
    pub flip_at_pct: Option<f64>,
}

impl CloudBudgetConfig {
    /// Parse the `gateway.cloud_budget` value. `None` means the feature is
    /// off: the key is absent, or the value is a shape the parser refuses.
    /// Like the other optional gateway maps, a bad shape never hard-fails
    /// validation — it simply disables the watcher.
    pub fn parse(v: &serde_yaml_ng::Value) -> Option<Self> {
        let map = v.as_mapping()?;
        let pct = |key: &str| {
            map.get(serde_yaml_ng::Value::from(key))
                .and_then(|n| n.as_f64())
                .filter(|n| n.is_finite())
        };
        Some(Self {
            warn_at_pct: pct("warn_at_pct"),
            flip_at_pct: pct("flip_at_pct"),
        })
    }
}

/// The outcome of a fired flip decision: the cloud models behind it and the
/// in-window events that triggered it (named in the decision log and state).
#[derive(Debug, Clone, PartialEq)]
pub struct FlipDecision {
    /// Distinct model names, in first-seen order.
    pub models: Vec<String>,
    /// Every fresh 402/429 event inside the window.
    pub triggers: Vec<QuotaEvent>,
}

/// Decide whether the cluster should flip to local-only: one 402 inside the
/// sliding window flips immediately; two or more 429s inside the window also
/// flip. Inert when `has_cloud_models` is false — a local-only cluster has
/// nothing to monitor.
pub fn should_flip_local_only(
    events: &[QuotaEvent],
    cfg: &CloudBudgetConfig,
    now: f64,
    has_cloud_models: bool,
) -> bool {
    evaluate_flip(events, cfg, now, has_cloud_models).is_some()
}

/// [`should_flip_local_only`] with the decision details attached.
pub fn evaluate_flip(
    events: &[QuotaEvent],
    _cfg: &CloudBudgetConfig,
    now: f64,
    has_cloud_models: bool,
) -> Option<FlipDecision> {
    if !has_cloud_models {
        return None;
    }
    // `_cfg` carries the declared budget thresholds; the current trigger is
    // the 402/429 event stream, so the decision reads events only.
    let fresh: Vec<QuotaEvent> = events
        .iter()
        .filter(|e| now - e.ts <= FLIP_WINDOW_SECS)
        .cloned()
        .collect();
    let has_402 = fresh.iter().any(|e| e.status == 402);
    let rate_limit_count = fresh.iter().filter(|e| e.status == 429).count();
    if !has_402 && rate_limit_count < RATE_LIMIT_FLIP_COUNT {
        return None;
    }
    let mut models: Vec<String> = Vec::new();
    for e in &fresh {
        if !models.contains(&e.model) {
            models.push(e.model.clone());
        }
    }
    Some(FlipDecision { models, triggers: fresh })
}

impl QuotaEvent {
    /// Build from one JSONL value. Requires `ts` and `model`; `provider`
    /// defaults to empty. Non-quota statuses parse fine — callers filter.
    pub fn from_json(v: &Value) -> Option<Self> {
        let ts = crate::controller::runtime::parse_ts(v.get("ts"))?;
        let model = v.get("model")?.as_str()?.to_string();
        let status = v.get("status")?.as_u64()?;
        if !(u16::MIN as u64..=u16::MAX as u64).contains(&status) {
            return None;
        }
        let provider = v
            .get("provider")
            .and_then(|p| p.as_str())
            .unwrap_or_default()
            .to_string();
        Some(Self {
            ts,
            model,
            provider,
            status: status as u16,
        })
    }
}

/// Read the router-appended quota-events JSONL. A missing file yields no
/// events; unparseable lines and non-402/429 statuses are skipped.
pub fn parse_quota_events_file(path: &Path) -> Vec<QuotaEvent> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|v| QuotaEvent::from_json(&v))
        .filter(|e| e.status == 402 || e.status == 429)
        .collect()
}

/// Run-dir defaults. The events path is where wave-4 router emission appends.
pub fn default_quota_events_path() -> PathBuf {
    crate::proc::run_dir().join("quota-events.jsonl")
}

/// Sticky auto-flip visibility marker, reported by controller `state()` as
/// `local_only_auto`.
pub fn default_flip_marker_path() -> PathBuf {
    crate::proc::run_dir().join("local_only_auto.json")
}

/// Decision-log destination: the same `CUTTLE_DECISION_LOG` resolution the
/// router uses for its decision log, so the flip line shows up wherever
/// decisions are read from.
pub fn flip_decision_log_path() -> PathBuf {
    std::env::var("CUTTLE_DECISION_LOG")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/cuttle-decisions.jsonl"))
}

/// One decision-log line: `event: local_only_flipped`, reason and the
/// triggering models. Rotation follows the router's append-only log cap.
pub fn append_flip_decision(
    path: &Path,
    ts: f64,
    models: &[String],
    triggers: &[QuotaEvent],
) -> std::io::Result<()> {
    let entry = json!({
        "ts": ts,
        "event": "local_only_flipped",
        "reason": "cloud quota exhausted",
        "models": models,
        "triggers": triggers.iter().map(|e| json!({
            "ts": e.ts, "model": e.model, "provider": e.provider, "status": e.status,
        })).collect::<Vec<_>>(),
    });
    // Issue #81 pattern: bound the append-only decision log; a rotation
    // failure must not break the write, so the result is dropped.
    let _ = crate::router::telemetry::rotate_log_if_over_cap(
        path,
        crate::router::telemetry::log_cap_bytes(),
    );
    let mut fh = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(fh, "{entry}")
}

/// Write the sticky auto-flip marker.
pub fn write_flip_marker(path: &Path, ts: f64, models: &[String]) -> std::io::Result<()> {
    std::fs::write(path, serde_json::to_vec_pretty(&json!({ "ts": ts, "models": models }))?)
}

/// Read the marker: `(ts, models)`. Missing or unreadable → `None`.
pub fn read_flip_marker(path: &Path) -> Option<(f64, Vec<String>)> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let ts = v.get("ts")?.as_f64()?;
    let models = v
        .get("models")?
        .as_array()?
        .iter()
        .filter_map(|m| m.as_str())
        .map(str::to_string)
        .collect();
    Some((ts, models))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_000_000.0;

    fn cfg() -> CloudBudgetConfig {
        CloudBudgetConfig {
            warn_at_pct: Some(20.0),
            flip_at_pct: Some(5.0),
        }
    }

    fn ev(ts: f64, status: u16, model: &str) -> QuotaEvent {
        QuotaEvent {
            ts,
            model: model.to_string(),
            provider: "opencode".to_string(),
            status,
        }
    }

    #[test]
    fn one_402_in_window_flips_immediately() {
        let events = vec![ev(NOW - 1.0, 402, "glm-5.3")];
        assert!(should_flip_local_only(&events, &cfg(), NOW, true));
        let d = evaluate_flip(&events, &cfg(), NOW, true).unwrap();
        assert_eq!(d.models, vec!["glm-5.3".to_string()]);
        assert_eq!(d.triggers.len(), 1);
    }

    #[test]
    fn lone_429_does_not_flip() {
        let events = vec![ev(NOW - 1.0, 429, "glm-5.3")];
        assert!(!should_flip_local_only(&events, &cfg(), NOW, true));
        assert!(evaluate_flip(&events, &cfg(), NOW, true).is_none());
    }

    #[test]
    fn two_429s_within_window_flip() {
        let events = vec![ev(NOW - 60.0, 429, "glm-5.3"), ev(NOW - 10.0, 429, "gpt-5.3")];
        assert!(should_flip_local_only(&events, &cfg(), NOW, true));
        let d = evaluate_flip(&events, &cfg(), NOW, true).unwrap();
        assert_eq!(d.models, vec!["glm-5.3".to_string(), "gpt-5.3".to_string()]);
    }

    #[test]
    fn stale_402_outside_window_does_not_flip() {
        let events = vec![ev(NOW - FLIP_WINDOW_SECS - 1.0, 402, "glm-5.3")];
        assert!(!should_flip_local_only(&events, &cfg(), NOW, true));
    }

    #[test]
    fn stale_429s_outside_window_do_not_accumulate() {
        let events = vec![
            ev(NOW - FLIP_WINDOW_SECS - 5.0, 429, "glm-5.3"),
            ev(NOW - FLIP_WINDOW_SECS - 1.0, 429, "gpt-5.3"),
        ];
        assert!(!should_flip_local_only(&events, &cfg(), NOW, true));
    }

    #[test]
    fn window_boundary_is_inclusive() {
        let events = vec![
            ev(NOW - FLIP_WINDOW_SECS, 429, "glm-5.3"),
            ev(NOW, 429, "gpt-5.3"),
        ];
        assert!(should_flip_local_only(&events, &cfg(), NOW, true));
    }

    #[test]
    fn flip_is_inert_without_cloud_models() {
        let events = vec![ev(NOW - 1.0, 402, "glm-5.3")];
        assert!(!should_flip_local_only(&events, &cfg(), NOW, false));
        assert!(evaluate_flip(&events, &cfg(), NOW, false).is_none());
    }

    #[test]
    fn quota_event_parses_json_line() {
        let v = json!({"ts": NOW, "model": "glm-5.3", "provider": "opencode", "status": 402});
        let e = QuotaEvent::from_json(&v).unwrap();
        assert_eq!(e, ev(NOW, 402, "glm-5.3"));

        let no_provider = json!({"ts": NOW, "model": "m", "status": 429});
        assert_eq!(QuotaEvent::from_json(&no_provider).unwrap().provider, "");

        assert!(QuotaEvent::from_json(&json!({"ts": NOW, "status": 402})).is_none());
        assert!(QuotaEvent::from_json(&json!({"model": "m", "status": 402})).is_none());
        assert!(QuotaEvent::from_json(&json!({"ts": NOW, "model": "m"})).is_none());
    }

    #[test]
    fn events_file_skips_bad_lines_and_non_quota_statuses() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("quota-events.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"ts": 999999.0, "model": "glm-5.3", "provider": "p", "status": 402}"#,
                "\nnot json\n",
                r#"{"ts": 999999.0, "model": "glm-5.3", "status": 500}"#,
                "\n",
                r#"{"model": "glm-5.3", "status": 429}"#,
                "\n",
                r#"{"ts": 999999.0, "model": "gpt-5.3", "status": 429}"#,
                "\n",
            ),
        )
        .unwrap();
        let events = parse_quota_events_file(&path);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].status, 402);
        assert_eq!(events[1].model, "gpt-5.3");

        assert!(parse_quota_events_file(&dir.path().join("missing.jsonl")).is_empty());
    }

    #[test]
    fn budget_config_parses_optional_gateway_map() {
        let parse = |s: &str| {
            let v: serde_yaml_ng::Value = serde_yaml_ng::from_str(s).unwrap();
            CloudBudgetConfig::parse(&v)
        };
        assert_eq!(
            parse("warn_at_pct: 20\nflip_at_pct: 5").as_ref(),
            Some(&CloudBudgetConfig {
                warn_at_pct: Some(20.0),
                flip_at_pct: Some(5.0),
            })
        );
        // Empty map: feature on, thresholds unset.
        assert_eq!(parse("{}"), Some(cfg_stub()));
        // Bad shape: feature off, never a hard validation failure.
        assert_eq!(parse("just a string"), None);
        // Bad field types are ignored leniently.
        assert_eq!(
            parse("warn_at_pct: soon"),
            Some(CloudBudgetConfig {
                warn_at_pct: None,
                flip_at_pct: None,
            })
        );
    }

    fn cfg_stub() -> CloudBudgetConfig {
        CloudBudgetConfig {
            warn_at_pct: None,
            flip_at_pct: None,
        }
    }

    #[test]
    fn flip_marker_round_trips() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("local_only_auto.json");
        assert!(read_flip_marker(&path).is_none());
        let models = vec!["glm-5.3".to_string(), "gpt-5.3".to_string()];
        write_flip_marker(&path, NOW, &models).unwrap();
        assert_eq!(read_flip_marker(&path), Some((NOW, models)));
    }

    #[test]
    fn flip_decision_appends_one_parseable_line() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("decisions.jsonl");
        let triggers = vec![ev(NOW - 1.0, 402, "glm-5.3")];
        append_flip_decision(&path, NOW, &["glm-5.3".to_string()], &triggers).unwrap();
        append_flip_decision(&path, NOW, &["glm-5.3".to_string()], &triggers).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["event"], "local_only_flipped");
        assert_eq!(lines[0]["reason"], "cloud quota exhausted");
        assert_eq!(lines[0]["models"], json!(["glm-5.3"]));
        assert_eq!(lines[0]["triggers"][0]["status"], 402);
    }
}