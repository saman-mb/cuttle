//! Sticky-tier store and session identity keys (issue #40 / #55 / #81):
//! conversation hashing, session-prompt keys, and the LRU/TTL tier cache
//! with optional disk persistence. Split out of `server.rs` (issue #63);
//! pure move, behavior unchanged.

use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::classify::{is_stub_message, message_text, msg_role};

fn now_hhmm() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let local = secs + (chrono::Local::now().offset().local_minus_utc() as u64);
    format!("{:02}:{:02}", (local / 3600) % 24, (local % 3600) / 60)
}

pub(crate) fn affinity_session_key(
    headers: &HeaderMap,
    messages: &[Value],
    worker: Option<&str>,
) -> Option<String> {
    for name in ["x-cuttle-session", "x-session-id"] {
        if let Some(val) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(format!("hdr:{val}"));
        }
    }
    // Parallel workers can share the entire opening prompt. Keep separate
    // placement histories without retaining their IDs as scheduler keys.
    if let Some(worker) = worker {
        let digest = Sha256::digest(worker.as_bytes());
        return Some(format!("worker:{}", hex::encode(&digest[..16])));
    }
    if messages.is_empty() {
        return None;
    }
    Some(session_prompt_key(messages).unwrap_or_else(|| sticky_key(messages)))
}

#[test]
fn worker_affinity_is_private_and_defers_to_explicit_sessions() {
    let worker = "ac000000-0000-0000-0000-000000000001";
    let mut headers = HeaderMap::new();
    let key = affinity_session_key(&headers, &[], Some(worker)).unwrap();
    assert!(!key.contains(worker));
    assert_eq!(affinity_session_key(&headers, &[], None), None);
    for name in ["x-session-id", "x-cuttle-session"] {
        headers.insert(name, name.parse().unwrap());
        assert_eq!(affinity_session_key(&headers, &[], Some(worker)), Some(format!("hdr:{name}")));
    }
}

/// Issue #40: conversation identity = hash(system + first user text). Stable
/// across appended turns; hex of the first 16 sha256 bytes.
pub fn sticky_key(messages: &[Value]) -> String {
    let mut basis = String::new();
    if let Some(sys) = messages.iter().find(|m| msg_role(m) == Some("system")) {
        basis.push_str(&message_text(sys.get("content")));
        basis.push('\n');
    }
    if let Some(first) = messages.iter().find(|m| msg_role(m) == Some("user")) {
        basis.push_str(&message_text(first.get("content")));
    }
    let mut hasher = Sha256::new();
    hasher.update(basis.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..16])
}

/// Issue #40: classification outcome with the human-readable reason the
/// decision log records (`sticky`, `classified`, floors).
#[derive(Debug, Clone)]
pub struct ClassifyHit {
    pub tier: String,
    pub reason: String,
}

/// Secondary sticky key anchored purely on the first substantive user prompt
/// (>= 24 chars), so sessions resumed after dynamic system-prompt mutations
/// (timestamps, git status, reminders) still recover their tier.
pub fn session_prompt_key(messages: &[Value]) -> Option<String> {
    let first_user = messages
        .iter()
        .find(|m| msg_role(m) == Some("user"))
        .map(|m| message_text(m.get("content")))?;
    let trimmed = first_user.trim();
    if trimmed.chars().count() < 24 || is_stub_message(trimmed) {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"first-user:");
    hasher.update(trimmed.as_bytes());
    let digest = hasher.finalize();
    Some(hex::encode(&digest[..16]))
}

pub fn resolve_sticky_path() -> Option<PathBuf> {
    if let Ok(v) = std::env::var("CUTTLE_STICKY_PATH") {
        let trimmed = v.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    dirs::home_dir().map(|h| h.join(".cuttle").join("sticky_tiers.json"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedStickyEntry {
    tier: String,
    hhmm: String,
    updated_epoch_s: u64,
}

#[derive(Debug, Clone)]
struct StickyEntry {
    tier: String,
    at: Instant,
    hhmm: String,
    updated_epoch_s: u64,
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Issue #40 / #55: sticky tier store with optional disk persistence across restarts.
/// Entries expire after `ttl` from last use and are LRU-bounded.
#[derive(Debug)]
pub struct StickyTiers {
    entries: std::sync::Mutex<HashMap<String, StickyEntry>>,
    order: std::sync::Mutex<Vec<String>>,
    ttl: Duration,
    max: usize,
    persist_path: Option<PathBuf>,
}

impl StickyTiers {
    pub fn with_ttl(ttl: Duration, max: usize) -> Self {
        Self::with_persistence(ttl, max, None)
    }

    pub fn with_persistence(ttl: Duration, max: usize, persist_path: Option<PathBuf>) -> Self {
        let mut loaded_entries: HashMap<String, StickyEntry> = HashMap::new();
        let mut loaded_order: Vec<String> = Vec::new();
        let now_ep = now_epoch_s();
        if let Some(ref p) = persist_path {
            if let Ok(raw) = std::fs::read_to_string(p) {
                if let Ok(map) =
                    serde_json::from_str::<HashMap<String, PersistedStickyEntry>>(&raw)
                {
                    let mut pairs: Vec<(String, PersistedStickyEntry)> = map
                        .into_iter()
                        .filter(|(_, e)| now_ep.saturating_sub(e.updated_epoch_s) < ttl.as_secs())
                        .collect();
                    pairs.sort_by_key(|(_, e)| e.updated_epoch_s);
                    let max_cap = max.max(1);
                    if pairs.len() > max_cap {
                        pairs = pairs.split_off(pairs.len() - max_cap);
                    }
                    let now_inst = Instant::now();
                    for (k, e) in pairs {
                        let age_s = now_ep.saturating_sub(e.updated_epoch_s);
                        let at = now_inst
                            .checked_sub(Duration::from_secs(age_s))
                            .unwrap_or(now_inst);
                        loaded_order.push(k.clone());
                        loaded_entries.insert(
                            k,
                            StickyEntry {
                                tier: e.tier,
                                at,
                                hhmm: e.hhmm,
                                updated_epoch_s: e.updated_epoch_s,
                            },
                        );
                    }
                }
            }
        }
        Self {
            entries: Mutex::new(loaded_entries),
            order: Mutex::new(loaded_order),
            ttl,
            max: max.max(1),
            persist_path,
        }
    }

    pub fn get(&self, key: &str) -> Option<(String, String)> {
        let found = {
            let entries = self.entries.lock().unwrap();
            match entries.get(key) {
                Some(entry) if entry.at.elapsed() < self.ttl => {
                    Some((entry.tier.clone(), entry.hhmm.clone()))
                }
                _ => None,
            }
        };
        let (tier, hhmm) = found?;
        let mut order = self.order.lock().unwrap();
        if let Some(pos) = order.iter().position(|k| k == key) {
            order.remove(pos);
        }
        order.push(key.to_string());
        Some((tier, hhmm))
    }

    /// Lock-order contract: eviction here briefly holds `order` while locking
    /// `entries`; any helper that takes `entries` then `order` would be an ABBA
    /// deadlock (issue #63 — the old `prune_expired` did exactly that and was deleted).
    pub fn set(&self, key: String, tier: String) {
        let hhmm = now_hhmm();
        let updated_epoch_s = now_epoch_s();
        {
            let mut entries = self.entries.lock().unwrap();
            entries.insert(
                key.clone(),
                StickyEntry {
                    tier,
                    at: Instant::now(),
                    hhmm,
                    updated_epoch_s,
                },
            );
        }
        {
            let mut order = self.order.lock().unwrap();
            if let Some(pos) = order.iter().position(|k| *k == key) {
                order.remove(pos);
            }
            order.push(key);
            while order.len() > self.max {
                if let Some(evict) = order.first().cloned() {
                    order.remove(0);
                    let mut entries = self.entries.lock().unwrap();
                    entries.remove(&evict);
                }
            }
        }
        self.flush_to_disk();
    }

    /// Drop every sticky tier, including the on-disk copy, so a later process
    /// start cannot restore a tier from a routing generation that is gone.
    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
        self.order.lock().unwrap().clear();
        self.flush_to_disk();
    }

    fn flush_to_disk(&self) {
        let Some(ref path) = self.persist_path else {
            return;
        };
        let snapshot: HashMap<String, PersistedStickyEntry> = {
            let entries = self.entries.lock().unwrap();
            entries
                .iter()
                .filter(|(_, e)| e.at.elapsed() < self.ttl)
                .map(|(k, e)| {
                    (
                        k.clone(),
                        PersistedStickyEntry {
                            tier: e.tier.clone(),
                            hhmm: e.hhmm.clone(),
                            updated_epoch_s: e.updated_epoch_s,
                        },
                    )
                })
                .collect()
        };
        if let Ok(json_bytes) = serde_json::to_vec(&snapshot) {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // Issue #81: unique-tmp atomic write via telemetry::write_atomic —
            // a fixed "json.tmp" name lets two concurrent flushes interleave.
            let _ = crate::router::telemetry::write_atomic(path, &json_bytes);
        }
    }
}
