//! Per-harness receipt of the config values cuttle replaced (issue #72).
//!
//! Storage choice: the receipt lives *next to* the harness config it
//! describes -- for a config file `<stem>.<ext>` the receipt is
//! `<stem>.cuttle-receipt.json` in the same directory (e.g.
//! `~/.claude/settings.cuttle-receipt.json`). A sibling file keeps the
//! receipt inside the harness's own config dir, is derivable from the
//! injectable config path (tests get placement for free), and is
//! journal-safe: a missing or corrupt receipt loads as `None` and every
//! caller falls back to the pre-#72 behavior.
//!
//! `previous` holds the values that existed before cuttle first wrote (a key
//! absent here means the key did not exist before cuttle, so uninstall
//! removes it instead of restoring). `projection` holds the values cuttle
//! last wrote, so a later install can tell a user override (current value
//! differs from the projection) from cuttle's own value and never clobber
//! the former.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::harness::write_atomic_text;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HarnessReceipt {
    pub previous: Map<String, Value>,
    pub projection: Map<String, Value>,
}

/// The receipt path for `config_path`: same directory, `<stem>.cuttle-receipt.json`.
pub fn receipt_path_for(config_path: &Path) -> PathBuf {
    let stem = config_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("config");
    let dir = config_path.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!("{stem}.cuttle-receipt.json"))
}

/// Load the receipt for `config_path`; `None` when missing or unreadable
/// (old install or corrupt file) so callers keep today's behavior.
pub fn load_receipt(config_path: &Path) -> Option<HarnessReceipt> {
    let text = fs::read_to_string(receipt_path_for(config_path)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_receipt(config_path: &Path, receipt: &HarnessReceipt) -> Result<()> {
    let mut text = serde_json::to_string_pretty(receipt)?;
    text.push('\n');
    write_atomic_text(&receipt_path_for(config_path), &text)
}

/// Consume the receipt after uninstall has restored from it.
pub fn remove_receipt(config_path: &Path) {
    let _ = fs::remove_file(receipt_path_for(config_path));
}

/// Record what cuttle is about to replace: keys whose current value
/// differs from the value being written become `previous` entries (an
/// existing receipt's `previous` is never overwritten -- it holds the
/// earliest pre-cuttle value). A key whose current value already equals
/// the written value was not replaced and stays absent from `previous`,
/// so uninstall strips it instead of restoring cuttle's own value.
pub fn record_replaced(
    receipt: &mut HarnessReceipt,
    current: &Map<String, Value>,
    written: &Map<String, Value>,
) {
    for (k, v) in written {
        if receipt.previous.contains_key(k) || receipt.projection.contains_key(k) {
            continue;
        }
        if let Some(cur) = current.get(k) {
            if cur != v {
                receipt.previous.insert(k.clone(), cur.clone());
            }
        }
    }
    for (k, v) in written {
        receipt.projection.insert(k.clone(), v.clone());
    }
}

/// What uninstall should do per key from the receipt: `Some(value)`
/// restores the prior value (only while the current value is still
/// cuttle's projection -- a user edit survives), `None` removes a key
/// cuttle created. Keys the receipt does not know about are untouched.
pub fn restore_plan(
    receipt: &HarnessReceipt,
    current: &Map<String, Value>,
    managed: &[&str],
) -> Vec<(String, Option<Value>)> {
    let mut plan = Vec::new();
    for key in managed {
        let (Some(prev), Some(proj)) = (receipt.previous.get(*key), receipt.projection.get(*key))
        else {
            continue;
        };
        let untouched = current.get(*key).is_some_and(|cur| cur == proj);
        if untouched {
            plan.push(((*key).to_string(), Some(prev.clone())));
        }
    }
    // Keys cuttle wrote with no prior value: strip them, but only while the
    // current value is still cuttle's projection (user edits survive).
    for key in managed {
        if receipt.projection.contains_key(*key) && !receipt.previous.contains_key(*key) {
            let untouched = current
                .get(*key)
                .is_some_and(|cur| cur == &receipt.projection[*key]);
            if untouched {
                plan.push(((*key).to_string(), None));
            }
        }
    }
    plan
}