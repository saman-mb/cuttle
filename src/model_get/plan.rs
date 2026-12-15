use anyhow::{anyhow, bail, Result};
use reqwest::Client;
use serde_yaml_ng::Value as YamlValue;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::controller::adapters::strip_v1;
use crate::engines::{install_llama_cpp, install_llama_cpp_from_release, Release};
use crate::proc;
use crate::schema::Site;

use super::quant::{estimate_memory_gb, format_bytes};
use super::types::*;

// ---------------------------------------------------------------------------
// Install Plan & Confirmation Preview
// ---------------------------------------------------------------------------

pub fn host_is_local_in_site(site: &Site, host: &str) -> bool {
    host_is_local_in_yaml(&site.raw, host)
}

pub fn host_is_local_in_yaml(raw: &YamlValue, host: &str) -> bool {
    let Some(hmap) = raw
        .get("hosts")
        .and_then(|h| h.get(host))
        .and_then(|v| v.as_mapping())
    else {
        return false;
    };
    if hmap
        .get("agent_url")
        .and_then(YamlValue::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return false;
    }
    let Some(backends) = hmap
        .get(YamlValue::from("backend"))
        .and_then(|v| v.as_mapping())
    else {
        return true;
    };
    if backends.is_empty() {
        return true;
    }
    for bv in backends.values() {
        let Some(bm) = bv.as_mapping() else { continue };
        for key in ["control_url", "gateway_url"] {
            if let Some(u) = bm.get(YamlValue::from(key)).and_then(|v| v.as_str()) {
                if reqwest::Url::parse(u).ok().is_some_and(|url| {
                    matches!(
                        url.host_str(),
                        Some(
                            "127.0.0.1"
                                | "localhost"
                                | "[::1]"
                                | "0.0.0.0"
                                | "host.docker.internal"
                        )
                    )
                }) {
                    return true;
                }
            }
        }
    }
    false
}

struct InstallTarget {
    host: String,
    local: bool,
    engine: TargetEngine,
    backend_key: String,
    memory_gb: Option<f64>,
    ceiling_gb: Option<f64>,
    context: u64,
    estimated_memory_gb: f64,
}

#[derive(Debug, thiserror::Error)]
#[error("estimated memory {needed:.2} GiB plus {headroom:.1} GiB headroom exceeds host '{host}' ceiling {ceiling:.1} GiB. Lower --context, choose a smaller quant, or pick another host")]
struct OverCapacity {
    host: String,
    needed: f64,
    ceiling: f64,
    headroom: f64,
}

fn choose_target_host(
    site: Option<&Site>,
    resolved: &ResolvedModel,
    opts: &PlanOptions,
    model_name: &str,
) -> Result<InstallTarget> {
    use TargetEngine::*;
    let engines: &[TargetEngine] = if let Some(ref engine) = opts.engine {
        format_engine_compatible(resolved.format, *engine)?;
        std::slice::from_ref(engine)
    } else {
        match resolved.format {
            ModelFormat::Gguf => &[LlamaCpp, LlamaSwap, LmStudio],
            ModelFormat::Mlx => &[Omlx, LmStudio],
            ModelFormat::Safetensors => &[Vllm, Omlx],
            ModelFormat::Ollama => &[Ollama],
        }
    };
    let hosts = if let Some(site) = site {
        crate::fit::cluster_hosts_from_site(site)
    } else {
        let mut host = crate::fit::local_hardware().clone();
        if let Some(name) = &opts.target_host {
            host.name.clone_from(name);
        }
        vec![host]
    };
    if let Some(name) = &opts.target_host {
        if !hosts.iter().any(|h| &h.name == name) {
            let names: Vec<_> = hosts.iter().map(|h| h.name.as_str()).collect();
            bail!("unknown host '{name}' (available: {})", names.join(", "));
        }
    }

    let model =
        crate::fit::placement_catalog_model(model_name, opts.context.unwrap_or(resolved.context));
    let mut candidates = Vec::new();
    let mut over_capacity = None;
    let mut rejected = Vec::new();
    for host in hosts {
        if opts
            .target_host
            .as_ref()
            .is_some_and(|name| name != &host.name)
        {
            continue;
        }
        let local = site.is_none_or(|s| host_is_local_in_site(s, &host.name));
        let ceiling = host.effective_ceiling_gb();
        if !ceiling.is_finite()
            || ceiling <= 0.0
            || !host.memory_gb.is_finite()
            || host.memory_gb <= 0.0
        {
            rejected.push(format!(
                "{} needs a valid memory_gb and ceiling_gb",
                host.name
            ));
            continue;
        }
        let headroom = site.map_or_else(
            || crate::fit::starter_headroom_gb(ceiling),
            |s| {
                s.routing_map()
                    .and_then(|r| r.get("policy")?.get("headroom_gb")?.as_f64())
                    .unwrap_or(0.0)
            },
        );
        let budget = (ceiling - headroom).max(0.0);
        let (context, estimated_memory_gb, needed) =
            fit_context_to_ceiling(resolved, opts.context, model, budget);
        for (priority, &engine) in engines.iter().enumerate() {
            let kind = engine.backend_name();
            let existing = host
                .backends
                .iter()
                .filter(|key| crate::probe::backend_kind(key) == kind)
                .filter(|key| site.and_then(|s| s.host_backend(&host.name, key)).is_some())
                .min();
            let auto_add = site.is_none() || (local && matches!(engine, LlamaCpp | Ollama));
            if existing.is_none() && !auto_add {
                rejected.push(format!(
                    "host '{}' has no '{kind}' backend in cluster.yaml",
                    host.name
                ));
                continue;
            }
            if (engine == Omlx || resolved.format == ModelFormat::Mlx) && !host.supports_mlx() {
                rejected.push(format!(
                    "{kind} on '{}' needs Apple Silicon with unified memory",
                    host.name
                ));
                continue;
            }
            if engine == Vllm
                && (!host.supports_vllm() || (!host.unified() && host.gpu_vram_gb.is_none()))
            {
                rejected.push(format!(
                    "vllm on '{}' needs a CUDA or ROCm GPU with known memory",
                    host.name
                ));
                continue;
            }
            if needed > budget {
                over_capacity = Some(OverCapacity {
                    host: host.name.clone(),
                    needed,
                    ceiling,
                    headroom,
                });
                break;
            }
            // Prefer a configured engine with room for the requested context.
            // Locality only breaks ties between otherwise suitable targets.
            let score = (
                existing.is_some(),
                context,
                host.unified() || host.gpu_vram_gb.is_some(),
                local,
                std::cmp::Reverse(priority),
            );
            candidates.push((
                score,
                InstallTarget {
                    host: host.name.clone(),
                    local,
                    engine,
                    backend_key: existing.cloned().unwrap_or_else(|| kind.into()),
                    memory_gb: Some(host.memory_gb),
                    ceiling_gb: Some(ceiling),
                    context,
                    estimated_memory_gb,
                },
            ));
        }
    }
    candidates.sort_by(|(a, left), (b, right)| b.cmp(a).then_with(|| left.host.cmp(&right.host)));
    if let Some((_, target)) = candidates.into_iter().next() {
        return Ok(target);
    }
    if let Some(reason) = over_capacity {
        return Err(reason.into());
    }
    bail!(
        "no compatible host for {} in cluster.yaml: {}",
        resolved.format,
        rejected.join(", ")
    )
}

pub fn format_engine_compatible(format: ModelFormat, engine: TargetEngine) -> Result<()> {
    match (format, engine) {
        (ModelFormat::Gguf, TargetEngine::LlamaCpp | TargetEngine::LlamaSwap | TargetEngine::LmStudio) => Ok(()),
        (ModelFormat::Mlx, TargetEngine::Omlx | TargetEngine::LmStudio) => Ok(()),
        (ModelFormat::Safetensors, TargetEngine::Vllm | TargetEngine::Omlx) => Ok(()),
        (ModelFormat::Ollama, TargetEngine::Ollama) => Ok(()),
        (ModelFormat::Gguf, TargetEngine::Ollama) => bail!(
            "use an Ollama tag (e.g. `llama3.2:latest`) with `--engine ollama`, or use `--engine llama_cpp` for Hugging Face GGUF weights"
        ),
        (fmt, eng) => bail!("format '{fmt}' is not compatible with engine '{eng}'"),
    }
}

pub(crate) fn validate_safe_rel_path(rel: &str) -> Result<PathBuf> {
    let p = Path::new(rel);
    if rel.trim().is_empty() || p.is_absolute() {
        bail!("unsafe relative file path '{rel}'");
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            _ => bail!("unsafe path traversal component in '{rel}'"),
        }
    }
    Ok(clean)
}

pub(crate) fn repo_dest_dir(models_dir: &Path, repo_id: &str) -> Result<PathBuf> {
    let mut out = models_dir.to_path_buf();
    for part in repo_id.split('/') {
        let safe = validate_safe_rel_path(part)?;
        out.push(safe);
    }
    Ok(out)
}

fn fit_context_to_ceiling(
    resolved: &ResolvedModel,
    explicit_ctx: Option<u64>,
    model: Option<&crate::fit::LlmModel>,
    budget: f64,
) -> (u64, f64, f64) {
    let estimate = |ctx| {
        let mem = estimate_memory_gb(
            resolved.download_bytes,
            ctx,
            resolved.parameters_raw,
            resolved.quant.as_deref(),
        );
        let extra = crate::fit::placement_kv_delta_gb(model, mem, ctx.min(u32::MAX as u64) as u32);
        (ctx, mem, mem + extra)
    };
    let mut fit = estimate(explicit_ctx.unwrap_or_else(|| resolved.context.max(1024)));
    if explicit_ctx.is_none() {
        for candidate in [131_072, 65_536, 32_768, 16_384, 8_192, 4_096] {
            if fit.2 <= budget {
                break;
            }
            if candidate < fit.0 {
                fit = estimate(candidate);
            }
        }
    }
    fit
}

/// Return available free bytes on the filesystem containing `path` (or its nearest existing parent).
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let mut probe = path.to_path_buf();
        while !probe.exists() {
            if !probe.pop() {
                probe = PathBuf::from("/");
                break;
            }
        }
        let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc == 0 {
            #[allow(clippy::unnecessary_cast)]
            let avail = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
            return Some(avail);
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn default_which_probe(bin: &str) -> Option<PathBuf> {
    which::which(bin).ok()
}

fn extract_binary_from_command(cmd: &str) -> Option<PathBuf> {
    let parts = shlex::split(cmd)?;
    let bin = parts.first()?;
    let p = proc::expand_tilde(bin);
    if p.exists() {
        return Some(p);
    }
    which::which(bin).ok()
}

fn detect_engine_with_probe<F>(
    cfg: &HubConfig,
    engine: TargetEngine,
    site: Option<&Site>,
    host: &str,
    backend_key: &str,
    probe_bin: &F,
) -> (Option<PathBuf>, Option<MissingEngineInfo>)
where
    F: Fn(&str) -> Option<PathBuf>,
{
    match engine {
        TargetEngine::LlamaCpp => {
            let managed = cfg.engines_dir.join("llama-cpp").join("llama-server");
            if managed.is_file() {
                return (Some(managed), None);
            }
            if let Some(site) = site {
                if let Some(b) = site.host_backend(host, backend_key) {
                    if let Some(cmd) = b.get(YamlValue::from("command")).and_then(|v| v.as_str()) {
                        if let Some(found) = extract_binary_from_command(cmd) {
                            return (Some(found), None);
                        }
                    }
                }
            }
            if let Some(on_path) = probe_bin("llama-server") {
                return (Some(on_path), None);
            }
            (
                None,
                Some(MissingEngineInfo {
                    engine,
                    binary_name: "llama-server".to_string(),
                    auto_installable: true,
                    install_target: Some(managed.clone()),
                    guidance: format!(
                        "llama-server is missing locally; cuttle will install it from official llama.cpp releases into {}",
                        managed.display()
                    ),
                }),
            )
        }
        TargetEngine::Ollama => {
            if let Some(on_path) = probe_bin("ollama") {
                return (Some(on_path), None);
            }
            let mac_app = PathBuf::from("/Applications/Ollama.app/Contents/MacOS/ollama");
            if mac_app.is_file() {
                return (Some(mac_app), None);
            }
            // If cluster.yaml points at an already-configured Ollama URL, treat engine as externally managed.
            if site.is_some_and(|s| s.host_backend(host, backend_key).is_some()) {
                return (None, None);
            }
            let guidance = if cfg!(target_os = "macos") {
                "Ollama is not installed locally. Install via `brew install ollama` (or https://ollama.com/download), then run `ollama serve`.".to_string()
            } else {
                "Ollama is not installed locally. Install via `curl -fsSL https://ollama.com/install.sh | sh` (or https://ollama.com/download), then run `ollama serve`.".to_string()
            };
            (
                None,
                Some(MissingEngineInfo {
                    engine,
                    binary_name: "ollama".to_string(),
                    auto_installable: false,
                    install_target: None,
                    guidance,
                }),
            )
        }
        other => {
            let bin = other.binary_name().unwrap_or(other.backend_name());
            if let Some(on_path) = probe_bin(bin) {
                return (Some(on_path), None);
            }
            if site.is_some_and(|s| s.host_backend(host, backend_key).is_some()) {
                return (None, None);
            }
            (
                None,
                Some(MissingEngineInfo {
                    engine: other,
                    binary_name: bin.to_string(),
                    auto_installable: false,
                    install_target: None,
                    guidance: format!(
                        "Engine '{other}' ({bin}) is not configured on host '{host}' or found on PATH. Start it or run `cuttle host add {host} --backend {} --url <url>`.",
                        other.backend_name()
                    ),
                }),
            )
        }
    }
}

/// Detect an existing local `llama-server` binary without modifying anything.
pub fn detect_existing_llama_server(
    cfg: &HubConfig,
    site: Option<&Site>,
    host: &str,
) -> Option<PathBuf> {
    detect_engine_with_probe(cfg, TargetEngine::LlamaCpp, site, host, "llama_cpp", &default_which_probe).0
}

/// Build an `InstallPlan` using default system binary lookup on `PATH`.
pub fn build_install_plan(
    cfg: &HubConfig,
    resolved: &ResolvedModel,
    site: Option<&Site>,
    opts: &PlanOptions,
) -> Result<InstallPlan> {
    build_install_plan_with_engine_probe(cfg, resolved, site, opts, default_which_probe)
}

/// For unpinned GGUF requests only. Keep the resolver's preferred quant
/// unless no compatible host can fit it, then try smaller variants in order.
pub fn build_auto_install_plan(
    cfg: &HubConfig,
    resolved: &ResolvedModel,
    site: Option<&Site>,
    opts: &PlanOptions,
) -> Result<InstallPlan> {
    let mut plan = build_install_plan(cfg, resolved, site, opts);
    if resolved.format != ModelFormat::Gguf {
        return plan;
    }
    for variant in &resolved.available_quants {
        if !matches!(&plan, Err(e) if e.is::<OverCapacity>()) {
            break;
        }
        if variant.total_bytes == 0 || variant.total_bytes >= resolved.download_bytes {
            continue;
        }
        let Some(first) = variant.files.first() else {
            continue;
        };
        let mut model = resolved.clone();
        let ModelSource::HuggingFace {
            files,
            primary_file,
            ..
        } = &mut model.source
        else {
            break;
        };
        files.clone_from(&variant.files);
        primary_file.clone_from(&first.path);
        model.download_bytes = variant.total_bytes;
        model.quant = Some(variant.quant.clone());
        model.logical_name =
            super::quant::derive_logical_model_name(&model.display_id, model.quant.as_deref());
        plan = build_install_plan(cfg, &model, site, opts);
    }
    plan
}

/// Build an `InstallPlan` with an injectable binary-probe function (for deterministic tests).
pub fn build_install_plan_with_engine_probe<F>(
    cfg: &HubConfig,
    resolved: &ResolvedModel,
    site: Option<&Site>,
    opts: &PlanOptions,
    probe_bin: F,
) -> Result<InstallPlan>
where
    F: Fn(&str) -> Option<PathBuf>,
{
    let model_name = opts
        .model_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| resolved.logical_name.clone());
    let InstallTarget {
        host: target_host,
        local: target_host_is_local,
        engine,
        backend_key,
        memory_gb: host_memory_gb,
        ceiling_gb: host_ceiling_gb,
        context,
        estimated_memory_gb,
    } = choose_target_host(site, resolved, opts, &model_name)?;

    let (dest_path, files, model_id) = match &resolved.source {
        ModelSource::HuggingFace {
            repo_id,
            files,
            primary_file,
            ..
        } => {
            let repo_dir = repo_dest_dir(&cfg.models_dir, repo_id)?;
            let dest = if resolved.format == ModelFormat::Gguf && primary_file != "." {
                repo_dir.join(validate_safe_rel_path(primary_file)?)
            } else {
                repo_dir
            };
            (dest, files.clone(), repo_id.clone())
        }
        ModelSource::Ollama { tag, .. } => (
            cfg.models_dir.join("ollama"),
            Vec::new(),
            tag.clone(),
        ),
    };

    let (existing_engine_path, missing_engine) = if target_host_is_local {
        detect_engine_with_probe(cfg, engine, site, &target_host, &backend_key, &probe_bin)
    } else {
        (None, None)
    };

    let available_disk_bytes = if target_host_is_local {
        available_disk_bytes(&cfg.models_dir)
    } else {
        None
    };

    let mut warnings = Vec::new();
    if let Some(avail) = available_disk_bytes {
        if resolved.download_bytes > 0 && avail < resolved.download_bytes {
            warnings.push(format!(
                "insufficient disk space: need {}, only {} free",
                format_bytes(resolved.download_bytes),
                format_bytes(avail)
            ));
        }
    }
    Ok(InstallPlan {
        model_name,
        model_id,
        format: resolved.format,
        quant: resolved.quant.clone(),
        target_host,
        target_host_is_local,
        engine,
        backend_key,
        download_bytes: resolved.download_bytes,
        estimated_memory_gb,
        context,
        available_disk_bytes,
        host_memory_gb,
        host_ceiling_gb,
        missing_engine,
        existing_engine_path,
        dest_path,
        files,
        source: resolved.source.clone(),
        tier: opts.tier.clone(),
        parameters_raw: resolved.parameters_raw,
        is_embedding: resolved.is_embedding,
        warnings,
    })
}

/// Format an `InstallPlan` as a concise preview block for CLI confirmation and `--dry-run`.
pub fn format_install_plan(plan: &InstallPlan) -> String {
    let mut lines = Vec::new();
    lines.push(format!("Install plan for '{}':", plan.model_name));
    let quant_str = plan
        .quant
        .as_deref()
        .map(|q| format!(" ({q})"))
        .unwrap_or_default();
    lines.push(format!(
        "  source:   {} [{}{quant_str}]",
        plan.model_id, plan.format
    ));
    lines.push(format!(
        "  target:   {}/{}",
        plan.target_host, plan.backend_key
    ));
    let dl_str = if plan.download_bytes > 0 {
        format_bytes(plan.download_bytes)
    } else {
        "unknown size".to_string()
    };
    let disk_str = plan
        .available_disk_bytes
        .map(|d| format!(" ({} free)", format_bytes(d)))
        .unwrap_or_default();
    lines.push(format!("  download: {dl_str}{disk_str}"));
    lines.push(format!("  dest:     {}", plan.dest_path.display()));
    lines.push(format!(
        "  memory:   {:.2} GiB est. · context {} tokens",
        plan.estimated_memory_gb, plan.context
    ));
    if let Some(tier) = &plan.tier {
        lines.push(format!("  tier:     {tier}"));
    }
    if let Some(existing) = &plan.existing_engine_path {
        lines.push(format!(
            "  engine:   {} ready at {} (existing install preserved)",
            plan.engine,
            existing.display()
        ));
    } else if let Some(missing) = &plan.missing_engine {
        let action = if missing.auto_installable {
            "will install"
        } else {
            "missing"
        };
        lines.push(format!("  engine:   {action} — {}", missing.guidance));
    } else {
        lines.push(format!("  engine:   {} (configured)", plan.engine));
    }
    for w in &plan.warnings {
        lines.push(format!("  warning:  {w}"));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Remote delivery over ssh (#104)
// ---------------------------------------------------------------------------

/// Single-quote one argument for a POSIX shell command line.
fn shell_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', r"'\''"))
}

/// Build a non-interactive remote install command. Only execute it after
/// confirmation on the coordinator. See [`run_remote_model_get`].
pub fn remote_model_get_argv(
    id: &str,
    engine: Option<&str>,
    quant: Option<&str>,
    name: Option<&str>,
    context: Option<u64>,
    tier: Option<&str>,
) -> Vec<String> {
    let mut argv = vec!["cuttle".to_string(), "model".to_string(), "get".to_string()];
    argv.push(shell_quote(id));
    if let Some(e) = engine {
        argv.push(format!("--engine {}", shell_quote(e)));
    }
    if let Some(q) = quant {
        argv.push(format!("--quant {}", shell_quote(q)));
    }
    if let Some(n) = name {
        argv.push(format!("--name {}", shell_quote(n)));
    }
    if let Some(c) = context {
        argv.push(format!("--context {c}"));
    }
    if let Some(t) = tier {
        argv.push(format!("--tier {}", shell_quote(t)));
    }
    argv.push("--yes".to_string());
    argv
}

/// #120: failure classes of the cheap preflight probe run before the long
/// `cuttle model get` hop over ssh. Each class carries its own actionable fix.
pub enum PreflightFailure {
    /// The `ssh` binary is missing on the local machine (spawn NotFound).
    SshMissing,
    /// ssh itself failed (exit 255 or other spawn/wait error): host unreachable.
    HostUnreachable,
    /// The host answered, but `cuttle` is missing on its PATH.
    RemoteCuttleMissing,
    /// The probe exited nonzero for any other reason.
    Other(i32),
}

impl PreflightFailure {
    /// Actionable, class-specific error message. `RemoteCuttleMissing` keeps the
    /// positional `cuttle node install <host>` form used by `cmd_node_install`.
    pub fn message(&self, host: &str) -> String {
        match self {
            PreflightFailure::SshMissing => "ssh binary not found; install OpenSSH client".to_string(),
            PreflightFailure::HostUnreachable => format!(
                "cannot reach {host} over ssh; check network / try `ssh {host}`"
            ),
            PreflightFailure::RemoteCuttleMissing => format!(
                "cuttle is not installed on {host}; run `cuttle node install {host}`"
            ),
            PreflightFailure::Other(code) => {
                format!("preflight `cuttle --version` failed on {host} (ssh exit {code})")
            }
        }
    }
}

/// #120: pure classification of the preflight probe outcome. `status` is the
/// ssh child exit code (None when killed by a signal), `stderr` its captured
/// stderr. Kept pure so the classes are unit-testable; the ssh invocation in
/// [`run_remote_model_get`] is a thin untested shell around it.
pub fn classify_preflight(status: Option<i32>, stderr: &str) -> PreflightFailure {
    match status {
        None => PreflightFailure::Other(-1),
        Some(255) => PreflightFailure::HostUnreachable,
        Some(127) => PreflightFailure::RemoteCuttleMissing,
        Some(_) if stderr.contains("command not found") => PreflightFailure::RemoteCuttleMissing,
        Some(code) => PreflightFailure::Other(code),
    }
}

/// #104: run the remote `cuttle model get` on `host` over BatchMode ssh with
/// inherited stdio so download progress streams live, like `node install`.
/// #120: first probes the host with a cheap `cuttle --version` (captured, not
/// streamed) and fails with a class-specific, actionable message instead of a
/// raw ssh exit code.
pub fn run_remote_model_get(host: &str, remote_argv: &[String]) -> Result<(), String> {
    use std::process::Stdio;
    // Cheap preflight: a remote `cuttle --version` with captured output decides
    // whether the long download hop is worth starting.
    let probe = std::process::Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "StrictHostKeyChecking=accept-new",
            host,
            "cuttle --version",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PreflightFailure::SshMissing.message(host)
            } else {
                PreflightFailure::HostUnreachable.message(host)
            }
        })?;
    if !probe.status.success() {
        return Err(classify_preflight(
            probe.status.code(),
            &String::from_utf8_lossy(&probe.stderr),
        )
        .message(host));
    }
    let remote_command = remote_argv.join(" ");
    let mut child = std::process::Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=accept-new",
            host,
            &remote_command,
        ])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PreflightFailure::SshMissing.message(host)
            } else {
                format!("ssh spawn failed: {e}")
            }
        })?;
    let status = child
        .wait()
        .map_err(|e| format!("ssh wait failed: {e}"))?;
    if !status.success() {
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        return Err(format!(
            "remote model get failed on {host} (ssh exit {code}); \
             if the remote cuttle is missing or unreachable, run `cuttle node install {host}`"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Safe engine installation (never clobber)
// ---------------------------------------------------------------------------

/// Safely extract and install `llama-server` into `engines_dir/llama-cpp/llama-server`
/// only when neither `engines_dir/llama-cpp/llama-server` nor `existing_on_path` exists.
pub fn install_llama_cpp_no_clobber_with<F>(
    engines_dir: &Path,
    existing_on_path: Option<PathBuf>,
    release: &Release,
    system: &str,
    machine: &str,
    download_fn: F,
) -> Result<EngineEnsureOutcome>
where
    F: FnOnce(&str) -> std::result::Result<Vec<u8>, crate::engines::EngineFetchError>,
{
    let managed_dir = engines_dir.join("llama-cpp");
    let managed_bin = managed_dir.join("llama-server");
    if managed_bin.is_file() {
        return Ok(EngineEnsureOutcome::AlreadyPresent {
            engine: TargetEngine::LlamaCpp,
            location: "managed".to_string(),
            path: Some(managed_bin),
        });
    }
    if let Some(path_bin) = existing_on_path.filter(|p| p.is_file()) {
        return Ok(EngineEnsureOutcome::AlreadyPresent {
            engine: TargetEngine::LlamaCpp,
            location: "PATH".to_string(),
            path: Some(path_bin),
        });
    }

    let installed = install_llama_cpp_from_release(
        release,
        system,
        machine,
        Some(&managed_dir),
        download_fn,
    )
    .map_err(|e| anyhow!("installing llama.cpp: {e}"))?;

    Ok(EngineEnsureOutcome::Installed {
        engine: TargetEngine::LlamaCpp,
        path: installed,
    })
}

/// Read-only pre-flight check for engines that cannot be auto-installed (such as
/// Ollama or remote engines), returning `Some(MissingEngineInfo)` if missing.
pub async fn check_missing_engine_guidance(
    client: &Client,
    cfg: &HubConfig,
    plan: &InstallPlan,
    site: Option<&Site>,
) -> Option<MissingEngineInfo> {
    let missing = plan.missing_engine.as_ref()?;
    if missing.auto_installable {
        return None;
    }
    if plan.engine == TargetEngine::Ollama && plan.target_host_is_local {
        let api_base = site
            .and_then(|s| s.host_backend(&plan.target_host, &plan.backend_key))
            .and_then(|b| b.get(YamlValue::from("control_url")).and_then(|v| v.as_str()))
            .unwrap_or(&cfg.ollama_api_base);
        let tags_url = format!("{}/api/tags", strip_v1(api_base));
        if let Ok(resp) = client
            .get(&tags_url)
            .timeout(Duration::from_secs(2))
            .send()
            .await
        {
            if resp.status().is_success() {
                return None;
            }
        }
    }
    Some(missing.clone())
}

/// Ensure the chosen engine for `plan` is available without overwriting any
/// existing installation.
pub async fn ensure_engine_installed(
    client: &Client,
    cfg: &HubConfig,
    plan: &InstallPlan,
    site: Option<&Site>,
) -> Result<EngineEnsureOutcome> {
    if !plan.target_host_is_local {
        return Ok(EngineEnsureOutcome::AlreadyPresent {
            engine: plan.engine,
            location: format!("remote host '{}'", plan.target_host),
            path: None,
        });
    }

    if let Some(existing) = detect_engine_with_probe(
        cfg,
        plan.engine,
        site,
        &plan.target_host,
        &plan.backend_key,
        &default_which_probe,
    )
    .0
    {
        return Ok(EngineEnsureOutcome::AlreadyPresent {
            engine: plan.engine,
            location: "local".to_string(),
            path: Some(existing),
        });
    }

    match plan.engine {
        TargetEngine::LlamaCpp => {
            let managed_dir = cfg.engines_dir.join("llama-cpp");
            let managed_bin = managed_dir.join("llama-server");
            if managed_bin.is_file() {
                return Ok(EngineEnsureOutcome::AlreadyPresent {
                    engine: TargetEngine::LlamaCpp,
                    location: "managed".to_string(),
                    path: Some(managed_bin),
                });
            }
            let installed = install_llama_cpp(Some(&managed_dir))
                .await
                .map_err(|e| anyhow!("installing llama.cpp: {e}"))?;
            Ok(EngineEnsureOutcome::Installed {
                engine: TargetEngine::LlamaCpp,
                path: installed,
            })
        }
        TargetEngine::Ollama => {
            // Even if `ollama` binary isn't on default PATH, check if the API daemon answers.
            let api_base = site
                .and_then(|s| s.host_backend(&plan.target_host, &plan.backend_key))
                .and_then(|b| b.get(YamlValue::from("control_url")).and_then(|v| v.as_str()))
                .unwrap_or(&cfg.ollama_api_base);
            let tags_url = format!("{}/api/tags", strip_v1(api_base));
            if let Ok(resp) = client
                .get(&tags_url)
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                if resp.status().is_success() {
                    return Ok(EngineEnsureOutcome::AlreadyPresent {
                        engine: TargetEngine::Ollama,
                        location: api_base.to_string(),
                        path: None,
                    });
                }
            }
            let (_, missing) = detect_engine_with_probe(
                cfg,
                TargetEngine::Ollama,
                site,
                &plan.target_host,
                &plan.backend_key,
                &default_which_probe,
            );
            let info = missing.unwrap_or_else(|| MissingEngineInfo {
                engine: TargetEngine::Ollama,
                binary_name: "ollama".to_string(),
                auto_installable: false,
                install_target: None,
                guidance: "Ollama is not installed locally.".to_string(),
            });
            Ok(EngineEnsureOutcome::GuidanceRequired { info })
        }
        _ => {
            if let Some(missing) = &plan.missing_engine {
                Ok(EngineEnsureOutcome::GuidanceRequired {
                    info: missing.clone(),
                })
            } else {
                Ok(EngineEnsureOutcome::AlreadyPresent {
                    engine: plan.engine,
                    location: format!("cluster host '{}'", plan.target_host),
                    path: None,
                })
            }
        }
    }
}

