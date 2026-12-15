//! Typed, validated edits to cluster.yaml. The CLI goes through here (and the
//! TUI will): read → mutate → validate → back up → atomic write, under an
//! advisory lock so concurrent invocations cannot interleave. An invalid edit
//! never touches the file.
//!
//! Note: the file is rewritten from the parsed value, so comments and anchors
//! in a hand-authored cluster.yaml are not preserved.

use anyhow::{anyhow, Result};
use chrono::Local;
use serde_yaml_ng::{Mapping, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::schema::{validate_site, Site};

/// Keep this many backups per cluster file.
const KEEP_BACKUPS: usize = 5;

#[derive(Debug, Clone)]
pub struct Change {
    pub path: PathBuf,
    pub summary: String,
    pub backup: Option<PathBuf>,
    /// Set by `add_model` when a placement's `model_file` lives on a remote
    /// host and its existence could not be verified locally. The CLI prints it.
    pub model_file_note: Option<String>,
}

/// Serialise edits to one cluster file. Two concurrent invocations would
/// otherwise interleave read-modify-write on the same inode.
#[cfg(unix)]
pub struct EditLock {
    _file: fs::File,
}

#[cfg(unix)]
impl EditLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        use std::os::unix::io::AsRawFd;
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "cluster.yaml".into());
        let lock_path = dir.join(format!(".{name}.lock"));
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        // flock blocks; retry only on interrupt.
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(anyhow!("cannot lock {}: {err}", lock_path.display()));
        }
        Ok(Self { _file: file })
    }
}

#[cfg(not(unix))]
pub struct EditLock {
    _guard: crate::proc::FileLockGuard,
}

#[cfg(not(unix))]
impl EditLock {
    /// Fail closed (issue #1): non-unix has no flock, so use proc's portable
    /// create_new lockfile. A held lock is an error, never a no-op proceed.
    pub fn acquire(path: &Path) -> Result<Self> {
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "cluster.yaml".into());
        let lock_path = dir.join(format!(".{name}.lock"));
        let _guard = crate::proc::try_lock_file_exclusive(&lock_path).ok_or_else(|| {
            anyhow::anyhow!(
                "another cuttle edit holds {}; refusing to proceed unlocked",
                lock_path.display()
            )
        })?;
        Ok(Self { _guard })
    }
}

fn read_raw(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path)
        .map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
    serde_yaml_ng::from_str(&text).map_err(|e| anyhow!("YAML parse error: {e}"))
}

fn map_entry<'a>(root: &'a mut Mapping, key: &str) -> Result<&'a mut Mapping> {
    let value = root
        .entry(Value::from(key))
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    value
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("'{key}' must be a mapping"))
}

fn seq_entry<'a>(root: &'a mut Mapping, key: &str) -> Result<&'a mut Vec<Value>> {
    let value = root
        .entry(Value::from(key))
        .or_insert_with(|| Value::Sequence(Vec::new()));
    value
        .as_sequence_mut()
        .ok_or_else(|| anyhow!("'{key}' must be a sequence"))
}

/// Accept a pasted engine URL and derive the OpenAI-compatible gateway URL and
/// the admin/control URL from it.
pub fn split_gateway_url(input: &str) -> (String, String) {
    let trimmed = input.trim().trim_end_matches('/');
    if let Some(base) = trimmed.strip_suffix("/v1") {
        (trimmed.to_string(), base.to_string())
    } else {
        (format!("{trimmed}/v1"), trimmed.to_string())
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "cluster.yaml".into())
}

fn prune_backups(path: &Path) {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = file_name(path);
    let prefix = format!("{name}.bak.");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut backups: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
        })
        .collect();
    // Timestamped names sort chronologically.
    backups.sort();
    for stale in backups.iter().skip(KEEP_BACKUPS) {
        let _ = fs::remove_file(stale);
    }
}

fn commit(path: &Path, raw: Value, summary: String) -> Result<Change> {
    commit_with_preflight(path, raw, summary, true)
}

fn commit_with_preflight(
    path: &Path,
    raw: Value,
    summary: String,
    run_preflight: bool,
) -> Result<Change> {
    let site = Site::from_value(path.to_path_buf(), raw.clone())?;
    let errors = validate_site(&site);
    if !errors.is_empty() {
        return Err(anyhow!(
            "refusing to write — the result would be invalid:\n  {}",
            errors.join("\n  ")
        ));
    }
    if run_preflight {
        let preflight = crate::fit::preflight_check_site(&site, None);
        if !preflight.ok {
            return Err(anyhow!(
                "refusing to write — pre-flight capacity check failed:\n  {}",
                preflight.errors.join("\n  ")
            ));
        }
    }

    let text = serde_yaml_ng::to_string(&raw)?;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = file_name(path);
    let backup = if path.exists() {
        // Milliseconds: several edits in the same second must not collide.
        let stamp = Local::now().format("%Y%m%d-%H%M%S%.3f");
        let dest = dir.join(format!("{name}.bak.{stamp}"));
        fs::copy(path, &dest).map_err(|e| {
            anyhow!("cannot back up {}: {e} — refusing to write unprotected", path.display())
        })?;
        prune_backups(path);
        Some(dest)
    } else {
        None
    };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{name}.tmp.{}.{nanos}", std::process::id()));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)?;

    Ok(Change {
        path: path.to_path_buf(),
        summary,
        backup,
        model_file_note: None,
    })
}

fn model_exists(raw: &Value, name: &str) -> bool {
    raw.get("models").and_then(|m| m.get(name)).is_some()
}

fn is_embedding(raw: &Value, name: &str) -> bool {
    raw.get("models")
        .and_then(|m| m.get(name))
        .and_then(|m| m.get("embedding"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Mirror of model_get's locality decision: a host counts as local when any of
/// its backends points at a loopback or host-gateway URL. Used to decide
/// whether a placement's `model_file` can be checked on this machine.
fn host_is_local(raw: &Value, host: &str) -> bool {
    let Some(hmap) = raw
        .get("hosts")
        .and_then(|h| h.get(host))
        .and_then(|v| v.as_mapping())
    else {
        return true;
    };
    let Some(backends) = hmap
        .get(Value::from("backend"))
        .and_then(|v| v.as_mapping())
    else {
        return true;
    };
    for bv in backends.values() {
        let Some(bm) = bv.as_mapping() else { continue };
        for key in ["control_url", "gateway_url"] {
            if let Some(u) = bm.get(Value::from(key)).and_then(|v| v.as_str()) {
                if u.contains("127.0.0.1")
                    || u.contains("localhost")
                    || u.contains("host.docker.internal")
                {
                    return true;
                }
            }
        }
    }
    false
}

fn host_backend_exists(raw: &Value, host: &str, backend: &str) -> bool {
    raw.get("hosts")
        .and_then(|h| h.get(host))
        .and_then(|h| h.get("backend"))
        .and_then(|b| b.get(backend))
        .is_some()
}

#[allow(clippy::too_many_arguments)]
pub fn add_host(
    path: &Path,
    name: &str,
    os: &str,
    memory_gb: f64,
    ceiling_gb: Option<f64>,
    backend: &str,
    url: &str,
    api_key: Option<&str>,
    launcher: Option<&str>,
    kind: Option<&str>,
    command: Option<&str>,
    port: Option<u64>,
    readiness_path: Option<&str>,
) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    let (gateway, control) = split_gateway_url(url);
    let root = raw
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?;
    let hosts = map_entry(root, "hosts")?;
    let host = map_entry(hosts, name)?;
    host.insert(Value::from("os"), Value::from(os));
    host.insert(Value::from("memory_gb"), Value::from(memory_gb));
    if let Some(ceiling) = ceiling_gb {
        host.insert(Value::from("ceiling_gb"), Value::from(ceiling));
    }
    let backends = map_entry(host, "backend")?;
    let entry = backends
        .entry(Value::from(backend))
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    let entry = entry
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("backend '{backend}' must be a mapping"))?;
    entry.insert(Value::from("gateway_url"), Value::from(gateway.clone()));
    entry.insert(Value::from("control_url"), Value::from(control.clone()));
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        entry.insert(Value::from("api_key"), Value::from(key));
    }
    if backend == "llama_swap" && !entry.contains_key(Value::from("launcher")) {
        entry.insert(
            Value::from("launcher"),
            Value::from(launcher.unwrap_or("llama-server")),
        );
    } else if let Some(launcher) = launcher {
        entry.insert(Value::from("launcher"), Value::from(launcher));
    }

    let resolved_kind = kind
        .map(ToString::to_string)
        .or_else(|| (backend == "supervised").then(|| "supervised".to_string()));
    if let Some(kind) = resolved_kind {
        if kind == "supervised" && (command.is_none() || port.is_none()) {
            return Err(anyhow!(
                "a supervised backend needs --command and --port (cuttle owns its process)"
            ));
        }
        entry.insert(Value::from("kind"), Value::from(kind));
        if let Some(command) = command {
            entry.insert(Value::from("command"), Value::from(command));
        }
        if let Some(port) = port {
            entry.insert(Value::from("port"), Value::from(port));
        }
        if let Some(path) = readiness_path {
            entry.insert(Value::from("readiness_path"), Value::from(path));
        }
    }

    commit(
        path,
        raw,
        format!("host {name} → {backend} at {gateway}"),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn set_host_hardware(
    path: &Path,
    name: &str,
    chip: Option<&str>,
    gpu: Option<&str>,
    memory_bandwidth_gbps: Option<f64>,
    hardware_profile: Option<&str>,
) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    let root = raw
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?;
    let hosts = map_entry(root, "hosts")?;
    let host = hosts
        .get_mut(Value::from(name))
        .and_then(|v| v.as_mapping_mut())
        .ok_or_else(|| anyhow!("unknown host '{name}'"))?;
    if let Some(c) = chip.filter(|s| !s.trim().is_empty()) {
        host.insert(Value::from("chip"), Value::from(c));
    }
    if let Some(g) = gpu.filter(|s| !s.trim().is_empty()) {
        host.insert(Value::from("gpu"), Value::from(g));
    }
    if let Some(bw) = memory_bandwidth_gbps {
        host.insert(Value::from("memory_bandwidth_gbps"), Value::from(bw));
    }
    if let Some(prof) = hardware_profile.filter(|s| !s.trim().is_empty()) {
        host.insert(Value::from("hardware_profile"), Value::from(prof));
    }
    commit(path, raw, format!("host {name} hardware metadata updated"))
}

#[allow(clippy::too_many_arguments)]
pub fn add_model(
    path: &Path,
    name: &str,
    host: &str,
    backend: &str,
    model_id: &str,
    memory_gb: Option<f64>,
    context: Option<u64>,
    model_file: Option<&str>,
    embedding: bool,
) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    if !host_backend_exists(&raw, host, backend) {
        return Err(anyhow!(
            "unknown host/backend {host}/{backend} — add it first with `cuttle host add`"
        ));
    }
    let exists = model_exists(&raw, name);

    // model_file acceptance: local hosts must have the file on disk; remote
    // hosts get a note the CLI prints (existence is not verifiable from here).
    let mut model_file_note = None;
    if let Some(file) = model_file {
        if host_is_local(&raw, host) {
            if !Path::new(file).exists() {
                return Err(anyhow!(
                    "model {name}: model_file '{file}' does not exist on local host '{host}'"
                ));
            }
        } else {
            model_file_note = Some(format!(
                "model {name}: model_file '{file}' is on remote host '{host}' \
                 — existence not verified remotely"
            ));
        }
    }

    let root = raw
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?;
    let models = map_entry(root, "models")?;
    let model = map_entry(models, name)?;

    // An existing model's memory_gb is model-level truth: a re-add only records
    // memory on the placement being added, never clobbering the model-level value.
    let mut placement_memory_gb = None;
    if let Some(mem) = memory_gb {
        if exists {
            placement_memory_gb = Some(mem);
        } else {
            model.insert(Value::from("memory_gb"), Value::from(mem));
        }
    } else if !exists {
        return Err(anyhow!("model {name}: memory_gb is required for a new model"));
    }
    if embedding {
        model.insert(Value::from("embedding"), Value::Bool(true));
    }
    if backend == "llama_swap" && model_file.is_none() {
        let has_file = model
            .get(Value::from("placements"))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter().any(|p| {
                    p.get(Value::from("model_file"))
                        .and_then(|v| v.as_str())
                        .is_some()
                })
            })
            .unwrap_or(false);
        if !has_file {
            return Err(anyhow!(
                "model {name}: placement on {host}/{backend} needs model_file — \
                 pass --model-file (the GGUF path on {host})"
            ));
        }
    }

    let placements = seq_entry(model, "placements")?;
    let existing = placements.iter_mut().find(|p| {
        p.as_mapping().is_some_and(|m| {
            m.get(Value::from("host")).and_then(|v| v.as_str()) == Some(host)
                && m.get(Value::from("backend")).and_then(|v| v.as_str()) == Some(backend)
        })
    });

    if let Some(existing) = existing {
        if let Some(map) = existing.as_mapping_mut() {
            map.insert(Value::from("model_id"), Value::from(model_id));
            if let Some(mem) = placement_memory_gb {
                map.insert(Value::from("memory_gb"), Value::from(mem));
            }
            if let Some(ctx) = context {
                map.insert(Value::from("context"), Value::from(ctx));
            }
            if let Some(file) = model_file {
                map.insert(Value::from("model_file"), Value::from(file));
            }
        }
    } else {
        let mut placement = Mapping::new();
        placement.insert(Value::from("host"), Value::from(host));
        placement.insert(Value::from("backend"), Value::from(backend));
        placement.insert(Value::from("model_id"), Value::from(model_id));
        if let Some(mem) = placement_memory_gb {
            placement.insert(Value::from("memory_gb"), Value::from(mem));
        }
        if let Some(ctx) = context {
            placement.insert(Value::from("context"), Value::from(ctx));
        }
        if let Some(file) = model_file {
            placement.insert(Value::from("model_file"), Value::from(file));
        }
        placements.push(Value::Mapping(placement));
    }

    let mut change = commit(
        path,
        raw,
        format!("model {name} → {host}/{backend}:{model_id}"),
    )?;
    change.model_file_note = model_file_note;
    Ok(change)
}

fn prune_model_from_lists(map: &mut Mapping, name: &str) {
    let keys: Vec<Value> = map.keys().cloned().collect();
    for key in keys {
        let had_model = map.get(&key).and_then(|v| v.as_sequence()).map(|seq| {
            seq.iter().any(|v| v.as_str() == Some(name))
        }).unwrap_or(false);
        if key.as_str() == Some(name) {
            map.remove(&key);
            continue;
        }
        if !had_model {
            continue;
        }
        if let Some(seq) = map.get_mut(&key).and_then(|v| v.as_sequence_mut()) {
            seq.retain(|v| v.as_str() != Some(name));
            if seq.is_empty() {
                map.remove(&key);
            }
        }
    }
}

fn root_mapping(raw: &mut Value) -> Result<&mut Mapping> {
    raw.as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))
}

/// Drop routing references to a model from the sections the TUI author screen
/// edits (tiers, fallbacks, context_window_fallbacks) plus policy.wait_ms.
fn prune_routing_refs(map: &mut Mapping, name: &str) {
    for section in ["tiers", "fallbacks", "context_window_fallbacks"] {
        if let Some(section_map) = map
            .get_mut(Value::from(section))
            .and_then(|s| s.as_mapping_mut())
        {
            prune_model_from_lists(section_map, name);
        }
    }
    if let Some(policy) = map.get_mut(Value::from("policy")).and_then(|p| p.as_mapping_mut()) {
        if let Some(wait_ms) = policy
            .get_mut(Value::from("wait_ms"))
            .and_then(|w| w.as_mapping_mut())
        {
            wait_ms.remove(Value::from(name));
        }
    }
}

/// Remove the model `name` — its entry and all of its placements — from a
/// parsed cluster.yaml tree, dropping routing references to it. Pure:
/// callers commit the tree via `apply_yaml_value` (TUI) or `commit` (CLI).
pub fn remove_model_from_value(raw: &mut Value, name: &str) -> Result<()> {
    let root = root_mapping(raw)?;
    let removed = root
        .get_mut(Value::from("models"))
        .and_then(|m| m.as_mapping_mut())
        .and_then(|m| m.remove(Value::from(name)))
        .is_some();
    if !removed {
        return Err(anyhow!("model {name} is not configured"));
    }
    if let Some(routing) = root
        .get_mut(Value::from("routing"))
        .and_then(|r| r.as_mapping_mut())
    {
        prune_routing_refs(routing, name);
    }
    Ok(())
}

/// Remove one placement (matched by host + backend) from the model `name`.
/// A model whose last placement is pruned is removed entirely — a non-cloud
/// model with no placements would not validate.
pub fn prune_placement_from_value(raw: &mut Value, name: &str, host: &str, backend: &str) -> Result<()> {
    let root = root_mapping(raw)?;
    let Some(models) = root
        .get_mut(Value::from("models"))
        .and_then(|m| m.as_mapping_mut())
    else {
        return Err(anyhow!("model {name} is not configured"));
    };
    let model = models
        .get_mut(Value::from(name))
        .and_then(|m| m.as_mapping_mut())
        .ok_or_else(|| anyhow!("model {name} is not configured"))?;
    let placements = model
        .get_mut(Value::from("placements"))
        .and_then(|p| p.as_sequence_mut())
        .ok_or_else(|| anyhow!("model {name} has no placements"))?;
    let before = placements.len();
    placements.retain(|p| {
        !(p.get(Value::from("host")).and_then(|v| v.as_str()) == Some(host)
            && p.get(Value::from("backend")).and_then(|v| v.as_str()) == Some(backend))
    });
    if placements.len() == before {
        return Err(anyhow!(
            "model {name} has no placement on {host}/{backend}"
        ));
    }
    if placements.is_empty() {
        models.remove(Value::from(name));
        if let Some(routing) = root
            .get_mut(Value::from("routing"))
            .and_then(|r| r.as_mapping_mut())
        {
            prune_routing_refs(routing, name);
        }
    }
    Ok(())
}

/// Models declared in `raw` whose placements' `model_id`s are all absent from
/// `discovered_model_ids` — declared but undiscovered ("ghost") entries.
/// Pure data comparison against the discovered list; no network involved.
pub fn ghost_model_names(raw: &Value, discovered_model_ids: &HashSet<String>) -> Vec<String> {
    let Some(models) = raw.get("models").and_then(|m| m.as_mapping()) else {
        return Vec::new();
    };
    let mut ghosts = Vec::new();
    for (key, value) in models {
        let Some(name) = key.as_str() else { continue };
        // Cloud models have no placements to cross-reference.
        if value
            .as_mapping()
            .and_then(|m| m.get(Value::from("cloud")))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let Some(placements) = value
            .as_mapping()
            .and_then(|m| m.get(Value::from("placements")))
            .and_then(|v| v.as_sequence())
        else {
            continue;
        };
        let undiscovered = placements.iter().all(|p| {
            p.get(Value::from("model_id"))
                .and_then(|v| v.as_str())
                .is_none_or(|id| !discovered_model_ids.contains(id))
        });
        if undiscovered {
            ghosts.push(name.to_string());
        }
    }
    ghosts.sort();
    ghosts
}

pub fn remove_model(path: &Path, name: &str) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    let root = raw
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?;
    let removed = root
        .get_mut(Value::from("models"))
        .and_then(|m| m.as_mapping_mut())
        .and_then(|m| m.remove(Value::from(name)))
        .is_some();
    if !removed {
        return Err(anyhow!("model {name} is not configured"));
    }
    if let Some(routing) = root
        .get_mut(Value::from("routing"))
        .and_then(|r| r.as_mapping_mut())
    {
        prune_routing_refs(routing, name);
    }
    commit_with_preflight(path, raw, format!("removed model {name}"), false)
}

pub fn set_local_only(path: &Path, enabled: bool) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    let has_local_model = raw
        .get("models")
        .and_then(|m| m.as_mapping())
        .map(|models| {
            models.values().any(|v| {
                !v.as_mapping()
                    .and_then(|m| m.get("cloud"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    if enabled && !has_local_model {
        return Err(anyhow!(
            "no local models are configured — local-only would leave this cluster \
             unable to serve anything"
        ));
    }
    let root = raw
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?;
    let gateway = map_entry(root, "gateway")?;
    gateway.insert(Value::from("local_only"), Value::Bool(enabled));
    commit_with_preflight(
        path,
        raw,
        format!("local-only {}", if enabled { "on" } else { "off" }),
        false,
    )
}

pub fn set_tier(path: &Path, tier: &str, model: &str, present: bool) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    if present {
        if !model_exists(&raw, model) {
            return Err(anyhow!(
                "model {model} is not configured — add it first with `cuttle model add`"
            ));
        }
        if is_embedding(&raw, model) {
            return Err(anyhow!(
                "{model} is an embedding model and cannot serve a chat tier"
            ));
        }
    }
    let root = raw
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?;
    let routing = map_entry(root, "routing")?;
    let tiers = map_entry(routing, "tiers")?;
    let members = seq_entry(tiers, tier)?;
    members.retain(|m| m.as_str() != Some(model));
    if present {
        members.push(Value::from(model));
    }
    commit(
        path,
        raw,
        format!(
            "tier {tier} {} {model}",
            if present { "includes" } else { "drops" }
        ),
    )
}

/// Validate a candidate `cluster.yaml` YAML tree without touching disk.
pub fn validate_yaml_value(path: &Path, raw: &Value) -> Result<()> {
    let site = Site::from_value(path.to_path_buf(), raw.clone())?;
    let errors = validate_site(&site);
    if !errors.is_empty() {
        return Err(anyhow!(
            "invalid cluster.yaml:\n  {}",
            errors.join("\n  ")
        ));
    }
    Ok(())
}

/// Validate, back up, and atomically write a full `cluster.yaml` YAML tree under
/// the advisory edit lock.
pub fn apply_yaml_value(path: &Path, raw: Value, summary: impl Into<String>) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    commit(path, raw, summary.into())
}

/// Update a scalar or map value under `routing.policy.<key>` with full validation
/// and backup protection.
pub fn set_policy_value(path: &Path, key: &str, value: Value) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    let root = raw
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?;
    let routing = map_entry(root, "routing")?;
    let policy = map_entry(routing, "policy")?;
    policy.insert(Value::from(key), value);
    commit(path, raw, format!("policy.{key} updated"))
}

/// Update or clear `hosts.<host>.ceiling_gb` with full validation and backup protection.
pub fn set_host_ceiling(path: &Path, host: &str, ceiling_gb: Option<f64>) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    let root = raw
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("cluster.yaml must be a mapping"))?;
    let hosts = map_entry(root, "hosts")?;
    let host_map = hosts
        .get_mut(Value::from(host))
        .and_then(|v| v.as_mapping_mut())
        .ok_or_else(|| anyhow!("unknown host '{host}'"))?;
    if let Some(ceiling) = ceiling_gb {
        host_map.insert(Value::from("ceiling_gb"), Value::from(ceiling));
    } else {
        host_map.remove(Value::from("ceiling_gb"));
    }
    commit(
        path,
        raw,
        match ceiling_gb {
            Some(c) => format!("host {host} ceiling_gb → {c}"),
            None => format!("host {host} ceiling_gb cleared"),
        },
    )
}
