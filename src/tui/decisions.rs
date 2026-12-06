use chrono::{DateTime, Local};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionEntry {
    pub time_str: String,
    pub tier: String,
    pub model: String,
    pub preflight: String,
}

pub fn default_log_path() -> PathBuf {
    std::env::var("CUTTLE_DECISION_LOG")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/cuttle-decisions.jsonl"))
}

pub fn read_recent_decisions(path: &Path, limit: usize) -> Vec<DecisionEntry> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for line in text.lines().rev() {
        if entries.len() >= limit {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ts = v.get("ts").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let time_str = DateTime::from_timestamp(ts as i64, 0)
            .map(|dt| dt.with_timezone(&Local).format("%H:%M:%S").to_string())
            .unwrap_or_else(|| "--:--:--".to_string());
        let tier = v
            .get("tier")
            .and_then(|x| x.as_str())
            .unwrap_or("?")
            .to_string();
        let model = v
            .get("model")
            .and_then(|x| x.as_str())
            .unwrap_or("?")
            .to_string();
        let preflight = v
            .get("preflight")
            .and_then(|x| x.as_str())
            .unwrap_or("-")
            .to_string();
        entries.push(DecisionEntry {
            time_str,
            tier,
            model,
            preflight,
        });
    }
    entries
}
