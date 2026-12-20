//! Typed, validated edits to cluster.yaml. The CLI goes through here (and the
//! TUI will): read → mutate → validate → back up → atomic write, under an
//! advisory lock so concurrent invocations cannot interleave. An invalid edit
//! never touches the file.
#[path = "cluster_edit_text.rs"]
mod text;

pub(crate) use text::edited_text;

use anyhow::{anyhow, ensure, Context, Result};
use chrono::Local;
use serde_yaml_ng::{Mapping, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::io::Write;

use crate::nodes;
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

fn prune_backups(path: &Path, dir: &Path, keep: usize) {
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
    for stale in backups.iter().rev().skip(keep) {
        let _ = fs::remove_file(stale);
    }
}

pub(crate) fn commit(path: &Path, raw: Value, summary: String) -> Result<Change> {
    commit_with_preflight(path, raw, summary, true)
}

fn commit_with_preflight(
    path: &Path,
    raw: Value,
    summary: String,
    run_preflight: bool,
) -> Result<Change> {
    checked_site(path, &raw, run_preflight)?;
    let text = if path.try_exists()? {
        edited_text(&fs::read_to_string(path)?, &raw)?
    } else {
        serde_yaml_ng::to_string(&raw)?
    };
    let backup = write_locked(path, &text, false)?;
    Ok(Change {
        path: path.to_path_buf(),
        summary,
        backup,
        model_file_note: None,
    })
}

pub(crate) fn checked_site(path: &Path, raw: &Value, run_preflight: bool) -> Result<Site> {
    let site = Site::from_value(path.to_path_buf(), raw.clone())?;
    let errors = validate_site(&site);
    ensure!(errors.is_empty(), "refusing to write — the result would be invalid:\n  {}", errors.join("\n  "));
    if run_preflight {
        let check = crate::fit::preflight_check_site(&site, None);
        ensure!(check.ok, "refusing to write — pre-flight capacity check failed:\n  {}", check.errors.join("\n  "));
    }
    Ok(site)
}

pub fn revision(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

pub(crate) fn check_revision(current: &str, expected: &str) -> Result<()> {
    ensure!(revision(current) == expected, "cluster changed, reload before saving this draft");
    Ok(())
}

pub(crate) fn backup(path: &Path, data: &[u8], dashboard: bool) -> Result<PathBuf> {
    let dir = if dashboard {
        std::env::var_os("CUTTLE_BACKUP_DIR").filter(|s| !s.is_empty()).map(PathBuf::from)
    } else { None }.unwrap_or_else(|| parent(path).to_owned());
    fs::create_dir_all(&dir)?;
    let prefix = format!("{}.bak.{}.", file_name(path), Local::now().format("%Y%m%d-%H%M%S%.9f"));
    let mut saved = tempfile::Builder::new().prefix(&prefix).tempfile_in(&dir)?;
    saved.write_all(data)?;
    saved.as_file().sync_all()?;
    ensure!(fs::read(saved.path())? == data, "backup verification failed");
    let (_, dest) = saved.keep()?;
    prune_backups(path, &dir, if dashboard { 10 } else { KEEP_BACKUPS });
    Ok(dest)
}

pub(crate) fn parent(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// Caller holds EditLock. The dashboard supports single-file Docker bind
/// mounts, which require writing through the original inode.
pub(crate) fn write_locked(path: &Path, text: &str, in_place: bool) -> Result<Option<PathBuf>> {
    let original = if path.try_exists()? { Some(fs::read(path)?) } else { None };
    let saved = original.as_deref()
        .map(|data| backup(path, data, in_place))
        .transpose()
        .with_context(|| format!("cannot back up {} — refusing to write unprotected", path.display()))?;
    if let (true, Some(previous), Some(backup)) = (in_place, &original, &saved) {
        let mut file = fs::OpenOptions::new().write(true).open(path)?;
        let replace = |file: &mut fs::File, bytes: &[u8]| -> std::io::Result<()> {
            use std::io::Seek;
            file.rewind()?;
            file.write_all(bytes)?;
            file.set_len(bytes.len() as u64)?;
            file.sync_all()
        };
        if let Err(e) = replace(&mut file, text.as_bytes()) {
            replace(&mut file, previous).with_context(|| format!(
                "write failed ({e}) and restore failed, recover from {}", backup.display()))?;
            return Err(e.into());
        }
    } else {
        let mut staged = tempfile::NamedTempFile::new_in(parent(path))?;
        if original.is_some() {
            staged.as_file().set_permissions(fs::metadata(path)?.permissions())?;
        }
        staged.write_all(text.as_bytes())?;
        staged.as_file().sync_all()?;
        staged.persist(path)?;
    }
    Ok(saved)
}

/// Repeatable edits made after an asynchronous probe must see other writers' changes.
pub fn update_yaml(path: &Path, summary: &str, edit: impl FnOnce(&mut Value) -> Result<()>) -> Result<()> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    let previous = raw.clone();
    edit(&mut raw)?;
    if raw != previous {
        commit(path, raw, summary.to_string())?;
    }
    Ok(())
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
    let gateway = add_host_to_value(&mut raw, name, os, memory_gb, ceiling_gb, backend, url, api_key, launcher, kind, command, port, readiness_path)?;
    commit(
        path,
        raw,
        format!("host {name} → {backend} at {gateway}"),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn add_host_to_value(
    raw: &mut Value,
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
) -> Result<String> {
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

    Ok(gateway)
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
    add_model_with_quant(path, name, host, backend, model_id, memory_gb, context, model_file, embedding, None)
}

#[allow(clippy::too_many_arguments)]
pub fn add_model_with_quant(
    path: &Path,
    name: &str,
    host: &str,
    backend: &str,
    model_id: &str,
    memory_gb: Option<f64>,
    context: Option<u64>,
    model_file: Option<&str>,
    embedding: bool,
    quant: Option<&str>,
) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    let model_file_note = add_model_to_value(&mut raw, name, host, backend, model_id, memory_gb, context, model_file, embedding, quant)?;
    let mut change = commit(
        path,
        raw,
        format!("model {name} → {host}/{backend}:{model_id}"),
    )?;
    change.model_file_note = model_file_note;
    Ok(change)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn add_model_to_value(
    raw: &mut Value,
    name: &str,
    host: &str,
    backend: &str,
    model_id: &str,
    memory_gb: Option<f64>,
    context: Option<u64>,
    model_file: Option<&str>,
    embedding: bool,
    quant: Option<&str>,
) -> Result<Option<String>> {
    if !host_backend_exists(raw, host, backend) {
        return Err(anyhow!(
            "unknown host/backend {host}/{backend} — add it first with `cuttle host add`"
        ));
    }
    let exists = model_exists(raw, name);

    // model_file acceptance: local hosts must have the file on disk; remote
    // hosts get a note the CLI prints (existence is not verifiable from here).
    let mut model_file_note = None;
    if let Some(file) = model_file {
        if crate::model_get::host_is_local_in_yaml(raw, host) {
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
            if map.get("model_id").and_then(Value::as_str) != Some(model_id) {
                map.remove("quant");
            }
            if let Some(q) = quant {
                map.insert("quant".into(), q.into());
            }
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
        if let Some(q) = quant {
            placement.insert("quant".into(), q.into());
        }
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

    Ok(model_file_note)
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
/// callers commit the tree after validating the entire edit.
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


pub fn set_tier(path: &Path, tier: &str, model: &str, present: bool) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    let mut raw = read_raw(path)?;
    set_tier_on_value(&mut raw, tier, model, present)?;
    commit(
        path,
        raw,
        format!(
            "tier {tier} {} {model}",
            if present { "includes" } else { "drops" }
        ),
    )
}

pub(crate) fn set_tier_on_value(
    raw: &mut Value, tier: &str, model: &str, present: bool
) -> Result<()> {
    if present {
        if !model_exists(raw, model) {
            return Err(anyhow!(
                "model {model} is not configured — add it first with `cuttle model add`"
            ));
        }
        if is_embedding(raw, model) {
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
    Ok(())
}

/// The three tier slots the author screen edits. The schema allows any tier
/// name, but the TUI deliberately does not invent tier creation (#112).
pub const TIER_SLOTS: [&str; 3] = ["fast", "mid", "heavy"];

/// Pool name rules (#112): non-empty, no whitespace — it becomes a LiteLLM
/// deployment id (`pool/<name>`), so spaces would break rendering.
fn validate_pool_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(anyhow!("pool name must not be empty"));
    }
    if name.chars().any(char::is_whitespace) {
        return Err(anyhow!(
            "pool name '{name}' must not contain whitespace — it renders as pool/{name}"
        ));
    }
    Ok(())
}

/// The model must be declared under `models` to appear in routing (#112).
fn require_declared_model(raw: &Value, model: &str) -> Result<()> {
    if !model_exists(raw, model) {
        return Err(anyhow!(
            "model {model} is not configured — add it first with `cuttle model add`"
        ));
    }
    Ok(())
}

/// Create `routing.pools.<name>` with an empty membership list. Pool scalars
/// (`local_only`, `thinking_budget`, `reasoning_effort`) are owned by policy
/// ticket #114 and deliberately not set here. Until the first model is added
/// the draft carries a schema warning (pools must not be empty). Pure: no disk.
pub fn create_pool_from_value(raw: &mut Value, name: &str) -> Result<()> {
    validate_pool_name(name)?;
    let root = root_mapping(raw)?;
    let pools = root
        .get_mut(Value::from("routing"))
        .and_then(|r| r.as_mapping_mut())
        .and_then(|r| {
            let entry = r
                .entry(Value::from("pools"))
                .or_insert_with(|| Value::Mapping(Mapping::new()));
            entry.as_mapping_mut()
        })
        .ok_or_else(|| anyhow!("'routing.pools' must be a mapping"))?;
    if pools.contains_key(Value::from(name)) {
        return Err(anyhow!("routing pool '{name}' already exists"));
    }
    let mut pool = Mapping::new();
    pool.insert(
        Value::from("models"),
        Value::Sequence(Vec::new()),
    );
    pools.insert(Value::from(name), Value::Mapping(pool));
    Ok(())
}

/// Delete `routing.pools.<name>` entirely. Pure: no disk.
pub fn delete_pool_from_value(raw: &mut Value, name: &str) -> Result<()> {
    let root = root_mapping(raw)?;
    let pools = root
        .get_mut(Value::from("routing"))
        .and_then(|r| r.as_mapping_mut())
        .and_then(|r| r.get_mut(Value::from("pools")))
        .and_then(|p| p.as_mapping_mut())
        .ok_or_else(|| anyhow!("no routing pools are configured"))?;
    pools
        .remove(Value::from(name))
        .map(|_| ())
        .ok_or_else(|| anyhow!("unknown routing pool '{name}'"))
}

/// Append `model` to `routing.pools.<name>.models`. Duplicate membership is
/// an error — the diff preview should show one change at a time. Pure: no disk.
pub fn add_pool_model_from_value(raw: &mut Value, pool: &str, model: &str) -> Result<()> {
    require_declared_model(raw, model)?;
    let root = root_mapping(raw)?;
    let pools = root
        .get_mut(Value::from("routing"))
        .and_then(|r| r.as_mapping_mut())
        .and_then(|r| r.get_mut(Value::from("pools")))
        .and_then(|p| p.as_mapping_mut())
        .ok_or_else(|| anyhow!("no routing pools are configured"))?;
    let pool_map = pools
        .get_mut(Value::from(pool))
        .and_then(|v| v.as_mapping_mut())
        .ok_or_else(|| anyhow!("unknown routing pool '{pool}'"))?;
    let models = pool_map
        .get_mut(Value::from("models"))
        .and_then(|v| v.as_sequence_mut())
        .ok_or_else(|| anyhow!("routing pool '{pool}'.models must be a list"))?;
    if models.iter().any(|v| v.as_str() == Some(model)) {
        return Err(anyhow!(
            "model {model} is already in routing pool '{pool}'"
        ));
    }
    models.push(Value::from(model));
    Ok(())
}

/// Remove `model` from `routing.pools.<name>.models`. The schema requires
/// non-empty pools, so removals that would empty the pool are rejected —
/// delete the pool instead. Pure: no disk.
pub fn remove_pool_model_from_value(raw: &mut Value, pool: &str, model: &str) -> Result<()> {
    let root = root_mapping(raw)?;
    let pools = root
        .get_mut(Value::from("routing"))
        .and_then(|r| r.as_mapping_mut())
        .and_then(|r| r.get_mut(Value::from("pools")))
        .and_then(|p| p.as_mapping_mut())
        .ok_or_else(|| anyhow!("no routing pools are configured"))?;
    let pool_map = pools
        .get_mut(Value::from(pool))
        .and_then(|v| v.as_mapping_mut())
        .ok_or_else(|| anyhow!("unknown routing pool '{pool}'"))?;
    let models = pool_map
        .get_mut(Value::from("models"))
        .and_then(|v| v.as_sequence_mut())
        .ok_or_else(|| anyhow!("routing pool '{pool}'.models must be a list"))?;
    // Check before mutating: a refused edit must leave the tree untouched.
    let hits = models.iter().filter(|v| v.as_str() == Some(model)).count();
    if hits == 0 {
        return Err(anyhow!("model {model} is not in routing pool '{pool}'"));
    }
    if models.len() == hits {
        return Err(anyhow!(
            "routing pool '{pool}' would be empty — pools must keep at least \
             one model; delete the pool instead"
        ));
    }
    models.retain(|v| v.as_str() != Some(model));
    Ok(())
}

/// Validate an engine/backend URL: http(s), strict authority, no whitespace,
/// userinfo, or control characters. Shared by decisioning base_url (#112) and
/// backend gateway/control URLs (#113).
fn validate_engine_url(url: &str) -> Result<()> {
    // The router appends /chat/completions to base_url, so a path (e.g. /v1)
    // is legitimate. Validate the authority (host[:port]) strictly and reject
    // whitespace, userinfo, and control characters anywhere in the URL.
    let valid = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .is_some_and(|rest| {
            if rest
                .chars()
                .any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '/' | '-' | '_' | ':' | '[' | ']' | '?' | '=' | '&' | '%' | '#')))
            {
                return false;
            }
            if rest.contains('@') {
                return false;
            }
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            let host = authority.rsplit_once(':').map(|(h, _)| h).unwrap_or(authority);
            !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
                && authority
                    .rsplit_once(':')
                    .is_none_or(|(_, port)| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
        });
    if !valid {
        return Err(anyhow!(
            "'{url}' must be an http(s) URL with a host, e.g. http://127.0.0.1:8000/v1"
        ));
    }
    Ok(())
}

/// Validate `decisioning.base_url` with the #112-specific message (#112).
fn validate_decisioning_base_url(url: &str) -> Result<()> {
    validate_engine_url(url).map_err(|_| {
        anyhow!(
            "decisioning base_url '{url}' must be an http(s) URL, \
             e.g. http://127.0.0.1:8000/v1"
        )
    })
}

/// Set or clear the top-level `decisioning` mapping (#112). `model: None`
/// clears the whole block back to heuristic-only routing (the schema requires
/// a non-empty model + base_url whenever the key exists). A set requires both
/// a declared model name and an http(s) base_url. Pure: no disk.
pub fn set_decisioning_from_value(
    raw: &mut Value,
    model: Option<&str>,
    base_url: Option<&str>,
) -> Result<()> {
    let Some(model) = model.filter(|m| !m.trim().is_empty()) else {
        root_mapping(raw)?.remove(Value::from("decisioning"));
        return Ok(());
    };
    require_declared_model(raw, model)?;
    if is_embedding(raw, model) {
        return Err(anyhow!(
            "{model} is an embedding model and cannot decide routes"
        ));
    }
    let base_url = base_url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| anyhow!("decisioning needs a base_url (http(s) URL)"))?;
    validate_decisioning_base_url(base_url)?;
    let root = root_mapping(raw)?;
    let mut dec = Mapping::new();
    dec.insert(Value::from("model"), Value::from(model));
    dec.insert(Value::from("base_url"), Value::from(base_url));
    root.insert(Value::from("decisioning"), Value::Mapping(dec));
    Ok(())
}

fn require_known_tier(tier: &str) -> Result<()> {
    if TIER_SLOTS.contains(&tier) {
        Ok(())
    } else {
        Err(anyhow!(
            "unknown tier '{tier}' — the author screen edits {} only",
            TIER_SLOTS.join(", ")
        ))
    }
}

fn tier_seq_mut<'a>(raw: &'a mut Value, tier: &str) -> Result<&'a mut Vec<Value>> {
    require_known_tier(tier)?;
    let root = root_mapping(raw)?;
    let tiers = root
        .get_mut(Value::from("routing"))
        .and_then(|r| r.as_mapping_mut())
        .and_then(|r| r.get_mut(Value::from("tiers")))
        .and_then(|t| t.as_mapping_mut())
        .ok_or_else(|| anyhow!("routing.tiers is not configured"))?;
    let seq = tiers
        .get_mut(Value::from(tier))
        .and_then(|v| v.as_sequence_mut())
        .ok_or_else(|| anyhow!("unknown routing tier '{tier}'"))?;
    Ok(seq)
}

/// Append `model` to `routing.tiers.<tier>`. Duplicate membership is an
/// error; the model must be declared. Tier names are the fixed author-screen
/// slots — creation of arbitrary tiers is deliberately out of scope (#112).
pub fn add_tier_model_from_value(raw: &mut Value, tier: &str, model: &str) -> Result<()> {
    require_declared_model(raw, model)?;
    let seq = tier_seq_mut(raw, tier)?;
    if seq.iter().any(|v| v.as_str() == Some(model)) {
        return Err(anyhow!("model {model} is already in tier {tier}"));
    }
    seq.push(Value::from(model));
    Ok(())
}

/// Remove `model` from `routing.tiers.<tier>`. Unknown tier/model is an error.
/// Pure: no disk.
pub fn remove_tier_model_from_value(raw: &mut Value, tier: &str, model: &str) -> Result<()> {
    let seq = tier_seq_mut(raw, tier)?;
    // Check before mutating: a refused edit must leave the tree untouched.
    if !seq.iter().any(|v| v.as_str() == Some(model)) {
        return Err(anyhow!("model {model} is not in tier {tier}"));
    }
    seq.retain(|v| v.as_str() != Some(model));
    Ok(())
}

/// Swap `model`'s position in `routing.tiers.<tier>` toward the head
/// (`up = true`) or tail. Position is priority/fallback order (#112). Moving
/// past either end is an error, not a silent no-op.
pub fn move_tier_model_from_value(
    raw: &mut Value,
    tier: &str,
    model: &str,
    up: bool,
) -> Result<()> {
    let seq = tier_seq_mut(raw, tier)?;
    let idx = seq
        .iter()
        .position(|v| v.as_str() == Some(model))
        .ok_or_else(|| anyhow!("model {model} is not in tier {tier}"))?;
    let target = if up {
        idx.checked_sub(1)
            .ok_or_else(|| anyhow!("{model} is already top of tier {tier}"))?
    } else {
        (idx < seq.len() - 1)
            .then_some(idx + 1)
            .ok_or_else(|| anyhow!("{model} is already last in tier {tier}"))?
    };
    seq.swap(idx, target);
    Ok(())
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

/// Create a new cluster under the advisory lock. Existing drafts must use
/// a revision check or a locked update.
pub fn apply_yaml_value(path: &Path, raw: Value, summary: impl Into<String>) -> Result<Change> {
    let _lock = EditLock::acquire(path)?;
    ensure!(!path.try_exists()?, "cluster changed, file already exists");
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

/// Host/backend YAML key rules (#113): non-empty, no whitespace — keys land
/// unquoted in cluster.yaml and name CLI arguments (`cuttle node probe <name>`).
fn validate_host_key(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(anyhow!("host name must not be empty"));
    }
    if name.chars().any(char::is_whitespace) {
        return Err(anyhow!(
            "host name '{name}' must not contain whitespace — it names CLI arguments"
        ));
    }
    Ok(())
}

/// Models whose placements pin `host` by name or select it by labels/os/
/// memory — the placement guard behind host deletion (#113).
fn placements_pinning_host(raw: &Value, host: &str) -> Vec<String> {
    let mut blocking = Vec::new();
    let Some(models) = raw.get("models").and_then(|m| m.as_mapping()) else {
        return blocking;
    };
    let host_map = raw
        .get("hosts")
        .and_then(|h| h.get(host))
        .and_then(|v| v.as_mapping());
    for (key, value) in models {
        let Some(name) = key.as_str() else { continue };
        let placements = match value
            .as_mapping()
            .and_then(|m| m.get(Value::from("placements")))
            .and_then(|v| v.as_sequence())
        {
            Some(seq) => seq,
            None => continue,
        };
        let pins = placements.iter().any(|p| {
            let Some(pmap) = p.as_mapping() else {
                return false;
            };
            if pmap
                .get(Value::from("host"))
                .and_then(|v| v.as_str())
                == Some(host)
            {
                return true;
            }
            // A `select:` placement pins every host it matches — replicate
            // the match_hosts combination (labels + memory_gb + os).
            let Some(select) = pmap.get(Value::from("select")).and_then(|v| v.as_mapping())
            else {
                return false;
            };
            let Some(host_map) = host_map else {
                return false;
            };
            let mut combined = std::collections::BTreeMap::new();
            if let Some(labels) = host_map.get(Value::from("labels")).and_then(|v| v.as_mapping())
            {
                for (k, v) in labels {
                    if let Some(ks) = k.as_str() {
                        combined.insert(ks.to_string(), v.clone());
                    }
                }
            }
            if let Some(mem) = host_map.get(Value::from("memory_gb")) {
                combined.insert("memory_gb".to_string(), mem.clone());
            }
            if let Some(os) = host_map.get(Value::from("os")) {
                combined.insert("os".to_string(), os.clone());
            }
            select.iter().all(|(k, v)| {
                let Some(ks) = k.as_str() else {
                    return false;
                };
                nodes::matches_value(combined.get(ks), v)
            })
        });
        if pins {
            blocking.push(name.to_string());
        }
    }
    blocking.sort();
    blocking
}

/// Create `hosts.<name>` with `os` + `memory_gb` (#113). The schema requires
/// at least one backend, so a fresh host carries a schema warning until a
/// backend is added — same draft pattern as empty pools (#112). Pure: no disk.
pub fn create_host_from_value(raw: &mut Value, name: &str, os: &str, memory_gb: f64) -> Result<()> {
    validate_host_key(name)?;
    if os.trim().is_empty() {
        return Err(anyhow!("host '{name}' needs an os (e.g. macos, linux)"));
    }
    if !memory_gb.is_finite() || memory_gb <= 0.0 {
        return Err(anyhow!(
            "host '{name}' memory_gb must be > 0, got {memory_gb}"
        ));
    }
    let root = root_mapping(raw)?;
    let hosts = root
        .get_mut(Value::from("hosts"))
        .and_then(|h| h.as_mapping_mut())
        .ok_or_else(|| anyhow!("no hosts are configured"))?;
    if hosts.contains_key(Value::from(name)) {
        return Err(anyhow!("host '{name}' already exists"));
    }
    let mut host = Mapping::new();
    host.insert(Value::from("os"), Value::from(os));
    host.insert(Value::from("memory_gb"), Value::from(memory_gb));
    hosts.insert(Value::from(name), Value::Mapping(host));
    Ok(())
}

/// Delete `hosts.<name>` (#113). REFUSED while any model placement still
/// pins or selects it — the error names the blocking models. Pure: no disk.
pub fn delete_host_from_value(raw: &mut Value, name: &str) -> Result<()> {
    // Guard pass first, then the mutation: never hold a root borrow across
    // the placements scan (it re-borrows raw).
    {
        let root = root_mapping(raw)?;
        let known = root
            .get(Value::from("hosts"))
            .and_then(|h| h.as_mapping())
            .is_some_and(|hosts| hosts.contains_key(Value::from(name)));
        if !known {
            return Err(anyhow!("unknown host '{name}'"));
        }
    }
    let blocking = placements_pinning_host(raw, name);
    if !blocking.is_empty() {
        return Err(anyhow!(
            "host '{name}' is still referenced by model placement(s): {} — \
             remove or move those placements first",
            blocking.join(", ")
        ));
    }
    let root = root_mapping(raw)?;
    let hosts = root
        .get_mut(Value::from("hosts"))
        .and_then(|h| h.as_mapping_mut())
        .ok_or_else(|| anyhow!("no hosts are configured"))?;
    hosts.remove(Value::from(name));
    Ok(())
}

/// Set `hosts.<name>.memory_gb` (#113). Must stay > 0. Pure: no disk.
pub fn set_host_memory_from_value(raw: &mut Value, name: &str, memory_gb: f64) -> Result<()> {
    if !memory_gb.is_finite() || memory_gb <= 0.0 {
        return Err(anyhow!(
            "host '{name}' memory_gb must be > 0, got {memory_gb}"
        ));
    }
    let root = root_mapping(raw)?;
    let host = root
        .get_mut(Value::from("hosts"))
        .and_then(|h| h.get_mut(Value::from(name)))
        .and_then(|v| v.as_mapping_mut())
        .ok_or_else(|| anyhow!("unknown host '{name}'"))?;
    host.insert(Value::from("memory_gb"), Value::from(memory_gb));
    Ok(())
}

/// Set or clear `hosts.<name>.ceiling_gb` — pure twin of `set_host_ceiling`
/// (#113). `None` clears the key. Pure: no disk.
pub fn set_host_ceiling_from_value(raw: &mut Value, name: &str, ceiling_gb: Option<f64>) -> Result<()> {
    if let Some(c) = ceiling_gb {
        if !c.is_finite() || c <= 0.0 {
            return Err(anyhow!("host '{name}' ceiling_gb must be > 0, got {c}"));
        }
    }
    let root = root_mapping(raw)?;
    let host = root
        .get_mut(Value::from("hosts"))
        .and_then(|h| h.get_mut(Value::from(name)))
        .and_then(|v| v.as_mapping_mut())
        .ok_or_else(|| anyhow!("unknown host '{name}'"))?;
    match ceiling_gb {
        Some(c) => {
            host.insert(Value::from("ceiling_gb"), Value::from(c));
        }
        None => {
            host.remove(Value::from("ceiling_gb"));
        }
    }
    Ok(())
}

/// Add `hosts.<host>.<backend>` with a validated gateway/control URL pair
/// (#113). Backend names are free-form (the schema/doctor accept any name;
/// unknown kinds fall back to the generic adapter), so only non-empty and
/// whitespace-free are enforced. Pure: no disk.
pub fn add_backend_from_value(
    raw: &mut Value,
    host: &str,
    backend: &str,
    url: &str,
) -> Result<()> {
    if backend.is_empty() {
        return Err(anyhow!("backend name must not be empty"));
    }
    if backend.chars().any(char::is_whitespace) {
        return Err(anyhow!(
            "backend name '{backend}' must not contain whitespace"
        ));
    }
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(anyhow!(
            "backend {host}/{backend} needs a URL (e.g. http://127.0.0.1:8000)"
        ));
    }
    validate_engine_url(trimmed)?;
    let root = root_mapping(raw)?;
    let host_map = root
        .get_mut(Value::from("hosts"))
        .and_then(|h| h.get_mut(Value::from(host)))
        .and_then(|v| v.as_mapping_mut())
        .ok_or_else(|| anyhow!("unknown host '{host}'"))?;
    let backends = host_map
        .entry(Value::from("backend"))
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    let backends = backends
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("hosts.{host}.backend must be a mapping"))?;
    if backends.contains_key(Value::from(backend)) {
        return Err(anyhow!(
            "host '{host}' already has backend '{backend}'"
        ));
    }
    let (gateway, control) = split_gateway_url(trimmed);
    let mut entry = Mapping::new();
    entry.insert(Value::from("gateway_url"), Value::from(gateway));
    entry.insert(Value::from("control_url"), Value::from(control));
    backends.insert(Value::from(backend), Value::Mapping(entry));
    Ok(())
}

/// Delete `hosts.<host>.backend.<backend>` (#113). REFUSED while any model
/// placement still references that host+backend pair — the error names the
/// blocking models. Pure: no disk.
pub fn delete_backend_from_value(raw: &mut Value, host: &str, backend: &str) -> Result<()> {
    let root = root_mapping(raw)?;
    // Guard pass first (immutable), then the mutation: one borrow at a time.
    let known = root
        .get(Value::from("hosts"))
        .and_then(|h| h.get(Value::from(host)))
        .and_then(|v| v.as_mapping())
        .and_then(|h| h.get(Value::from("backend")))
        .and_then(|v| v.as_mapping())
        .is_some_and(|b| b.contains_key(Value::from(backend)));
    if !known {
        return Err(anyhow!(
            "host '{host}' has no backend '{backend}'"
        ));
    }
    let mut blocking: Vec<String> = Vec::new();
    if let Some(models) = root.get("models").and_then(|m| m.as_mapping()) {
        for (key, value) in models {
            let Some(name) = key.as_str() else { continue };
            let referenced = value
                .as_mapping()
                .and_then(|m| m.get(Value::from("placements")))
                .and_then(|v| v.as_sequence())
                .is_some_and(|seq| {
                    seq.iter().any(|p| {
                        p.get(Value::from("host")).and_then(|v| v.as_str()) == Some(host)
                            && p.get(Value::from("backend")).and_then(|v| v.as_str()) == Some(backend)
                    })
                });
            if referenced {
                blocking.push(name.to_string());
            }
        }
    }
    if !blocking.is_empty() {
        blocking.sort();
        return Err(anyhow!(
            "backend {host}/{backend} is still used by model placement(s): {} — \
             remove or move those placements first",
            blocking.join(", ")
        ));
    }
    let backends = root
        .get_mut(Value::from("hosts"))
        .and_then(|h| h.get_mut(Value::from(host)))
        .and_then(|v| v.as_mapping_mut())
        .and_then(|h| h.get_mut(Value::from("backend")))
        .and_then(|v| v.as_mapping_mut())
        .ok_or_else(|| anyhow!("host '{host}' has no backends"))?;
    backends.remove(Value::from(backend));
    Ok(())
}

/// Edit one scalar/string field of `hosts.<host>.backend.<backend>` (#113):
/// `gateway_url`/`control_url` validate as http(s), `api_key` and
/// `exclusive_group` any non-empty text, `max_parallel` a positive integer.
/// Empty value clears the key. Pure: no disk.
pub fn set_backend_field_from_value(
    raw: &mut Value,
    host: &str,
    backend: &str,
    field: &str,
    value: &str,
) -> Result<()> {
    let root = root_mapping(raw)?;
    let backend_map = root
        .get_mut(Value::from("hosts"))
        .and_then(|h| h.get_mut(Value::from(host)))
        .and_then(|v| v.as_mapping_mut())
        .and_then(|h| h.get_mut(Value::from("backend")))
        .and_then(|v| v.as_mapping_mut())
        .and_then(|b| b.get_mut(Value::from(backend)))
        .and_then(|v| v.as_mapping_mut())
        .ok_or_else(|| anyhow!("unknown host/backend {host}/{backend}"))?;
    let value = value.trim();
    match field {
        "gateway_url" | "control_url" => {
            if value.is_empty() {
                return Err(anyhow!(
                    "backend {host}/{backend}: {field} must not be empty"
                ));
            }
            validate_engine_url(value)?;
            backend_map.insert(Value::from(field), Value::from(value));
        }
        "api_key" | "exclusive_group" => {
            if value.is_empty() {
                backend_map.remove(Value::from(field));
            } else {
                backend_map.insert(Value::from(field), Value::from(value));
            }
        }
        "max_parallel" => {
            if value.is_empty() {
                backend_map.remove(Value::from(field));
            } else {
                let n: u64 = value.parse().map_err(|_| {
                    anyhow!("backend {host}/{backend}: max_parallel must be a number, got '{value}'")
                })?;
                if n == 0 {
                    return Err(anyhow!(
                        "backend {host}/{backend}: max_parallel must be > 0"
                    ));
                }
                backend_map.insert(Value::from(field), Value::from(n));
            }
        }
        other => {
            return Err(anyhow!("unknown backend field '{other}'"));
        }
    }
    Ok(())
}

// ---- policy knobs (#114) ----

/// The scalar `routing.policy` knobs the author policy pane edits (#114).
/// Order is the row order rendered in the pane; the yaml key matches the
/// field name. Per-host `ceiling_gb` is edited by the hosts pane (#113) and
/// is deliberately not duplicated here.
pub const POLICY_KNOBS: [&str; 6] = [
    "default_tier",
    "max_host_memory_pct",
    "direct_local_proxy",
    "fail_open",
    "queue_timeout_ms",
    "idle_minutes",
];

/// `routing.policy`, creating `routing`/`policy` on demand so a missing key
/// can be set. Pure: no disk.
fn policy_section_mut(raw: &mut Value) -> Result<&mut Mapping> {
    let root = root_mapping(raw)?;
    let routing = root
        .entry(Value::from("routing"))
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    let routing = routing
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("'routing' must be a mapping"))?;
    let policy = routing
        .entry(Value::from("policy"))
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    policy
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("'routing.policy' must be a mapping"))
}

/// Set or remove one scalar `routing.policy` knob (#114). An empty value
/// removes the key so the schema default applies again. Per-knob validation:
/// `default_tier` must be a TIER_SLOTS name; `max_host_memory_pct` a number
/// in (0, 100]; `direct_local_proxy`/`fail_open` booleans; `queue_timeout_ms`
/// a positive integer; `idle_minutes` a non-negative number. Pure: no disk.
pub fn set_policy_knob_from_value(raw: &mut Value, key: &str, value: &str) -> Result<()> {
    let value = value.trim();
    // Validate before mutating: a refused edit must leave the tree untouched.
    let inserted: Value = match key {
        "default_tier" => {
            if value.is_empty() {
                Value::Null
            } else {
                require_known_tier(value)?;
                Value::from(value)
            }
        }
        "max_host_memory_pct" => {
            if value.is_empty() {
                Value::Null
            } else {
                let n: f64 = value.parse().map_err(|_| {
                    anyhow!("max_host_memory_pct must be a number (0–100), got '{value}'")
                })?;
                if !n.is_finite() || n <= 0.0 || n > 100.0 {
                    return Err(anyhow!(
                        "max_host_memory_pct must be > 0 and <= 100, got {n}"
                    ));
                }
                Value::from(n)
            }
        }
        "direct_local_proxy" | "fail_open" => {
            if value.is_empty() {
                Value::Null
            } else {
                match value.to_ascii_lowercase().as_str() {
                    "true" | "yes" | "on" => Value::Bool(true),
                    "false" | "no" | "off" => Value::Bool(false),
                    _ => {
                        return Err(anyhow!(
                            "{key} must be true or false, got '{value}'"
                        ))
                    }
                }
            }
        }
        "queue_timeout_ms" => {
            if value.is_empty() {
                Value::Null
            } else {
                let n: u64 = value.parse().map_err(|_| {
                    anyhow!("queue_timeout_ms must be a positive number of ms, got '{value}'")
                })?;
                if n == 0 {
                    return Err(anyhow!("queue_timeout_ms must be > 0"));
                }
                Value::from(n)
            }
        }
        "idle_minutes" => {
            if value.is_empty() {
                Value::Null
            } else {
                let n: f64 = value.parse().map_err(|_| {
                    anyhow!("idle_minutes must be a non-negative number of minutes, got '{value}'")
                })?;
                if !n.is_finite() || n < 0.0 {
                    return Err(anyhow!("idle_minutes must be >= 0, got {n}"));
                }
                Value::from(n)
            }
        }
        other => {
            return Err(anyhow!(
                "unknown policy knob '{other}' — the policy pane edits {} only",
                POLICY_KNOBS.join(", ")
            ))
        }
    };
    let policy = policy_section_mut(raw)?;
    if inserted.is_null() {
        policy.remove(Value::from(key));
    } else {
        policy.insert(Value::from(key), inserted);
    }
    Ok(())
}

/// The warm-standby knob names the schema accepts (issue #24 aliases both).
const WARM_STANDBY_KEYS: [&str; 2] = ["warm_standby", "standby"];

/// Default per-model warm-standby window (minutes) applied when a list or
/// `{models: [...]}` form is normalized into the `{model: minutes}` mapping.
pub const WARM_STANDBY_DEFAULT_MINUTES: f64 = 30.0;

/// Current warm-standby entries as (model, minutes) rows plus the yaml key
/// they live under (#114). All three schema forms normalize to the mapping:
/// a list or `{models: [...]}` carries no explicit minutes, so rows report
/// `None` until edited. `budget_gb` and other non-model keys are ignored.
/// Pure: no disk.
pub fn warm_standby_rows(raw: &Value) -> (Option<String>, Vec<(String, Option<f64>)>) {
    let policy = match raw
        .get(Value::from("routing"))
        .and_then(|r| r.get(Value::from("policy")))
        .and_then(|p| p.as_mapping())
    {
        Some(p) => p,
        None => return (None, Vec::new()),
    };
    for key in WARM_STANDBY_KEYS {
        let Some(ws) = policy.get(Value::from(key)) else {
            continue;
        };
        let mut rows: Vec<(String, Option<f64>)> = Vec::new();
        if let Some(seq) = ws.as_sequence() {
            for item in seq {
                if let Some(name) = item.as_str() {
                    rows.push((name.to_string(), None));
                }
            }
            return (Some(key.to_string()), rows);
        }
        if let Some(map) = ws.as_mapping() {
            if let Some(models) = map.get(Value::from("models")).and_then(|v| v.as_sequence()) {
                for item in models {
                    if let Some(name) = item.as_str() {
                        // A sibling `{model: minutes}` entry wins over the list.
                        let minutes = map
                            .get(Value::from(name))
                            .and_then(|v| v.as_f64());
                        rows.push((name.to_string(), minutes));
                    }
                }
            }
            for (k, v) in map {
                let Some(name) = k.as_str() else { continue };
                if name == "budget_gb" || name == "models" {
                    continue;
                }
                let Some(minutes) = v.as_f64() else { continue };
                if !rows.iter().any(|(n, _)| n == name) {
                    rows.push((name.to_string(), Some(minutes)));
                }
            }
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            return (Some(key.to_string()), rows);
        }
    }
    (None, Vec::new())
}

/// Set the warm-standby window (minutes) for `model` in the mapping form
/// (#114). Any existing schema form — list, `{models: [...]}`, or
/// `{model: minutes}` — normalizes to `warm_standby: {model: minutes}` on
/// the first edit, keeping the other declared models with the default window;
/// `budget_gb` and other non-model keys are dropped. The model must be
/// declared and the minutes a finite number > 0. Pure: no disk.
pub fn set_warm_standby_minutes_from_value(
    raw: &mut Value,
    model: &str,
    minutes: f64,
) -> Result<()> {
    require_declared_model(raw, model)?;
    if !minutes.is_finite() || minutes <= 0.0 {
        return Err(anyhow!(
            "warm_standby {model}: minutes must be a finite number > 0, got {minutes}"
        ));
    }
    // Normalize from the *current* form before mutating: every existing
    // entry keeps its explicit minutes, list-form entries get the default
    // window so no model silently drops out of the policy.
    let (key, rows) = warm_standby_rows(raw);
    let key = key.unwrap_or_else(|| "warm_standby".to_string());
    let mut normalized = Mapping::new();
    for (name, mins) in rows {
        let mins = mins.unwrap_or(WARM_STANDBY_DEFAULT_MINUTES);
        normalized.insert(Value::from(name), Value::from(mins));
    }
    normalized.insert(Value::from(model), Value::from(minutes));
    let root = root_mapping(raw)?;
    let routing = root
        .get_mut(Value::from("routing"))
        .and_then(|r| r.as_mapping_mut())
        .ok_or_else(|| anyhow!("routing is not configured"))?;
    let policy = routing
        .get_mut(Value::from("policy"))
        .and_then(|p| p.as_mapping_mut())
        .ok_or_else(|| anyhow!("routing.policy is not configured"))?;
    // The legacy `standby` spelling is kept when that is the key in use.
    policy.insert(Value::from(key), Value::Mapping(normalized));
    Ok(())
}

/// Remove `model` from the warm-standby policy (#114). Deleting the last
/// entry removes the whole key so the controller default applies again.
/// Unknown model/key is an error. Pure: no disk.
pub fn remove_warm_standby_model_from_value(raw: &mut Value, model: &str) -> Result<()> {
    let root = root_mapping(raw)?;
    let routing = root
        .get_mut(Value::from("routing"))
        .and_then(|r| r.as_mapping_mut())
        .ok_or_else(|| anyhow!("routing is not configured"))?;
    let policy = routing
        .get_mut(Value::from("policy"))
        .and_then(|p| p.as_mapping_mut())
        .ok_or_else(|| anyhow!("routing.policy is not configured"))?;
    for key in WARM_STANDBY_KEYS {
        let Some(ws) = policy.get_mut(Value::from(key)) else {
            continue;
        };
        if let Some(seq) = ws.as_sequence_mut() {
            let before = seq.len();
            seq.retain(|v| v.as_str() != Some(model));
            if seq.len() == before {
                continue;
            }
            if seq.is_empty() {
                policy.remove(Value::from(key));
            }
            return Ok(());
        }
        if let Some(map) = ws.as_mapping_mut() {
            if map.remove(Value::from(model)).is_some() {
                // Only model keys remain meaningful; drop the key entirely
                // once no `{model: minutes}` entry is left.
                let has_model_entry = map.iter().any(|(k, v)| {
                    let name = k.as_str().unwrap_or("");
                    name != "budget_gb" && name != "models" && v.as_f64().is_some()
                });
                if !has_model_entry {
                    policy.remove(Value::from(key));
                }
                return Ok(());
            }
            // `{models: [...]}` form: drop the name from the list; an empty
            // models list removes the whole key.
            if let Some(models) = map
                .get_mut(Value::from("models"))
                .and_then(|v| v.as_sequence_mut())
            {
                let before = models.len();
                models.retain(|v| v.as_str() != Some(model));
                if models.len() != before {
                    if models.is_empty() {
                        policy.remove(Value::from(key));
                    }
                    return Ok(());
                }
            }
        }
    }
    Err(anyhow!("model {model} is not in the warm-standby policy"))
}

/// Set or remove one `routing.policy.wait_ms` entry (#114): a positive
/// integer number of milliseconds keyed by `default`, a tier name from
/// TIER_SLOTS, or a declared model. An empty value removes the entry; when
/// the map would be empty the whole `wait_ms` key is removed. Pure: no disk.
pub fn set_wait_ms_from_value(raw: &mut Value, name: &str, value: &str) -> Result<()> {
    let value = value.trim();
    // Validate the name and value before mutating: a refused edit must leave
    // the tree untouched (and `model_exists` needs an immutable borrow).
    if name != "default"
        && !TIER_SLOTS.contains(&name)
        && !model_exists(raw, name)
    {
        return Err(anyhow!(
            "wait_ms '{name}' must be 'default', a tier ({}), or a declared model",
            TIER_SLOTS.join(", ")
        ));
    }
    let ms = if value.is_empty() {
        None
    } else {
        let ms: u64 = value.parse().map_err(|_| {
            anyhow!("wait_ms {name} must be a positive number of ms, got '{value}'")
        })?;
        if ms == 0 {
            return Err(anyhow!("wait_ms {name} must be > 0"));
        }
        Some(ms)
    };
    let root = root_mapping(raw)?;
    let routing = root
        .get_mut(Value::from("routing"))
        .and_then(|r| r.as_mapping_mut())
        .ok_or_else(|| anyhow!("routing is not configured"))?;
    let policy = routing
        .get_mut(Value::from("policy"))
        .and_then(|p| p.as_mapping_mut())
        .ok_or_else(|| anyhow!("routing.policy is not configured"))?;
    if let Some(ms) = ms {
        let wait_ms = policy
            .entry(Value::from("wait_ms"))
            .or_insert_with(|| Value::Mapping(Mapping::new()));
        let map = wait_ms
            .as_mapping_mut()
            .ok_or_else(|| anyhow!("routing.policy.wait_ms must be a mapping"))?;
        map.insert(Value::from(name), Value::from(ms));
    } else if let Some(map) = policy
        .get_mut(Value::from("wait_ms"))
        .and_then(|v| v.as_mapping_mut())
    {
        map.remove(Value::from(name));
        if map.is_empty() {
            policy.remove(Value::from("wait_ms"));
        }
    }
    Ok(())
}

/// Current `routing.policy.wait_ms` entries as (name, ms) rows, `default`
/// first then sorted (#114). Pure: no disk.
pub fn wait_ms_rows(raw: &Value) -> Vec<(String, u64)> {
    let mut rows: Vec<(String, u64)> = raw
        .get(Value::from("routing"))
        .and_then(|r| r.get(Value::from("policy")))
        .and_then(|p| p.get(Value::from("wait_ms")))
        .and_then(|v| v.as_mapping())
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| {
                    let name = k.as_str()?.to_string();
                    let ms = v.as_u64()?;
                    Some((name, ms))
                })
                .collect()
        })
        .unwrap_or_default();
    rows.sort_by(|a, b| {
        let rank = |n: &str| match n {
            "default" => 0,
            _ => 1,
        };
        rank(&a.0)
            .cmp(&rank(&b.0))
            .then_with(|| a.0.cmp(&b.0))
    });
    rows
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
