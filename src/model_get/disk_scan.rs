use std::fs;
use std::path::{Path, PathBuf};

use crate::fit::cluster_hosts_from_site;
use crate::model_families::{classify_family, family_defaults, Family};
use crate::proc;
use crate::schema::Site;

// ---------------------------------------------------------------------------
// On-disk model scan (#76): dry-run adoption of models already on local disk.
// ---------------------------------------------------------------------------

/// Dry-run verdict for a model found on local disk. Nothing is written.
#[derive(Debug, Clone, PartialEq)]
pub enum ScanVerdict {
    Add { reason: String },
    Skip { reason: String },
}

/// A model weight directory/file found under a local model cache root.
#[derive(Debug, Clone)]
pub struct DiskScanCandidate {
    pub path: PathBuf,
    pub model_id: String,
    pub family: Family,
    pub context: Option<u64>,
    pub verdict: ScanVerdict,
}

/// Local cache roots scanned by [`scan_disk_models_with_roots`]. Exposed so
/// tests can point at temp dirs without touching `$HOME`.
#[derive(Debug, Clone, Default)]
pub(crate) struct DiskScanRoots {
    pub hf_hub: PathBuf,
    pub lmstudio_models: PathBuf,
    pub omlx_models: PathBuf,
}

fn sum_dir_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(dir) else {
        return total;
    };
    for entry in entries.flatten() {
        // `metadata` follows symlinks, so HF `snapshots/` links resolve to
        // real blob sizes.
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            total += sum_dir_bytes(&entry.path());
        } else {
            total += meta.len();
        }
    }
    total
}

fn find_gguf_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            find_gguf_files(&entry.path(), out);
        } else if entry
            .path()
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
        {
            out.push(entry.path());
        }
    }
}

/// Derive an HF-style `org/repo` id from a `models--org--repo` cache dir name.
fn hf_cache_dir_id(dir_name: &str) -> Option<String> {
    let rest = dir_name.strip_prefix("models--")?;
    let (org, repo) = rest.split_once("--")?;
    if org.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{org}/{repo}"))
}

/// Scan local model cache dirs (`~/.cache/huggingface/hub`,
/// `~/.lmstudio/models`, `~/.omlx/models`) and decide Add vs Skip per
/// candidate. Read-only; the result is meant for `render_disk_scan` dry runs.
pub fn scan_disk_models(site: &Site) -> Vec<DiskScanCandidate> {
    let home = proc::home_dir();
    scan_disk_models_with_roots(
        site,
        &DiskScanRoots {
            hf_hub: home.join(".cache").join("huggingface").join("hub"),
            lmstudio_models: home.join(".lmstudio").join("models"),
            omlx_models: home.join(".omlx").join("models"),
        },
    )
}

/// Testable inner scan: same as [`scan_disk_models`] but with explicit roots.
pub(crate) fn scan_disk_models_with_roots(
    site: &Site,
    roots: &DiskScanRoots,
) -> Vec<DiskScanCandidate> {
    let registered: std::collections::HashSet<String> = site
        .models_map()
        .map(|m| {
            m.iter()
                .filter_map(|(k, _)| k.as_str().map(|s| s.to_ascii_lowercase()))
                .collect()
        })
        .unwrap_or_default();

    // Smallest honest fit gate: the most capable local host's ceiling.
    let best_host = cluster_hosts_from_site(site)
        .into_iter()
        .max_by(|a, b| {
            a.effective_ceiling_gb()
                .partial_cmp(&b.effective_ceiling_gb())
                .unwrap_or(std::cmp::Ordering::Equal)
        });

    let mut candidates = Vec::new();

    // HF cache: `models--org--repo/{blobs,snapshots}` dirs.
    if let Ok(entries) = fs::read_dir(&roots.hf_hub) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(ToString::to_string) else {
                continue;
            };
            let Some(model_id) = hf_cache_dir_id(&name) else {
                continue;
            };
            if !path.is_dir() {
                continue;
            }
            let bytes = sum_dir_bytes(&path);
            candidates.push(judge_disk_candidate(
                path, model_id, bytes, &registered, best_host.as_ref(),
            ));
        }
    }

    // LM Studio: nested `publisher/model/file.gguf` trees.
    let mut lmstudio_ggufs = Vec::new();
    find_gguf_files(&roots.lmstudio_models, &mut lmstudio_ggufs);
    for file in lmstudio_ggufs {
        let model_id = file
            .strip_prefix(&roots.lmstudio_models)
            .unwrap_or(&file)
            .to_string_lossy()
            .trim_end_matches(".gguf")
            .trim_end_matches(".GGUF")
            .to_string();
        let bytes = fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        candidates.push(judge_disk_candidate(
            file, model_id, bytes, &registered, best_host.as_ref(),
        ));
    }

    // Omlx: one directory per model id under `~/.omlx/models`.
    if let Ok(entries) = fs::read_dir(&roots.omlx_models) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(model_id) = entry.file_name().to_str().map(ToString::to_string) else {
                continue;
            };
            if !path.is_dir() {
                continue;
            }
            let bytes = sum_dir_bytes(&path);
            candidates.push(judge_disk_candidate(
                path, model_id, bytes, &registered, best_host.as_ref(),
            ));
        }
    }

    candidates
}

fn judge_disk_candidate(
    path: PathBuf,
    model_id: String,
    weight_bytes: u64,
    registered: &std::collections::HashSet<String>,
    best_host: Option<&crate::fit::HostHardwareSpec>,
) -> DiskScanCandidate {
    let family = classify_family(&model_id);
    let context = family_defaults(family).context;
    let verdict = if family == Family::Unknown {
        ScanVerdict::Skip {
            reason: "unknown family; no context to assume".to_string(),
        }
    } else if registered.contains(&model_id.to_ascii_lowercase())
        || registered
            .contains(&model_id.rsplit('/').next().unwrap_or(&model_id).to_ascii_lowercase())
    {
        ScanVerdict::Skip {
            reason: "already registered".to_string(),
        }
    } else {
        match best_host {
            None => ScanVerdict::Skip {
                reason: "no hosts in site to fit against".to_string(),
            },
            Some(host) => {
                let gib = 1024_f64.powi(3);
                let needed_gb = weight_bytes as f64 / gib;
                let ceiling = host.effective_ceiling_gb();
                if needed_gb > ceiling {
                    ScanVerdict::Skip {
                        reason: format!(
                            "needs {:.2} GB but best host '{}' ceiling is {:.2} GB",
                            needed_gb, host.name, ceiling
                        ),
                    }
                } else {
                    ScanVerdict::Add {
                        reason: format!(
                            "fits '{}' ({:.2} GB weights <= {:.2} GB ceiling)",
                            host.name, needed_gb, ceiling
                        ),
                    }
                }
            }
        }
    };
    DiskScanCandidate {
        path,
        model_id,
        family,
        context,
        verdict,
    }
}

/// Render a dry-run scan report: one line per candidate, plus header and
/// footer. Writes nothing.
pub fn render_disk_scan(candidates: &[DiskScanCandidate]) -> String {
    let adds = candidates
        .iter()
        .filter(|c| matches!(c.verdict, ScanVerdict::Add { .. }))
        .count();
    let skips = candidates.len() - adds;
    let mut lines = vec![format!("{} candidate(s): {adds} add, {skips} skip", candidates.len())];
    for c in candidates {
        match &c.verdict {
            ScanVerdict::Add { .. } => {
                let ctx = c
                    .context
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "none".to_string());
                lines.push(format!("add  {}  ({:?}, ctx {ctx})", c.model_id, c.family));
            }
            ScanVerdict::Skip { reason } => {
                lines.push(format!("skip {}  ({reason})", c.model_id));
            }
        }
    }
    lines.push("remote hosts not scanned".to_string());
    lines.join("\n")
}
