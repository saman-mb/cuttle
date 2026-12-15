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

fn host_is_local_in_site(site: &Site, host: &str) -> bool {
    let Some(hmap) = site
        .hosts_map()
        .and_then(|h| h.get(YamlValue::from(host)))
        .and_then(|v| v.as_mapping())
    else {
        return true;
    };
    let Some(backends) = hmap
        .get(YamlValue::from("backend"))
        .and_then(|v| v.as_mapping())
    else {
        return true;
    };
    for bv in backends.values() {
        let Some(bm) = bv.as_mapping() else { continue };
        for key in ["control_url", "gateway_url"] {
            if let Some(u) = bm.get(YamlValue::from(key)).and_then(|v| v.as_str()) {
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

fn host_mem_and_ceiling(site: &Site, host: &str) -> (Option<f64>, Option<f64>) {
    let Some(hmap) = site
        .hosts_map()
        .and_then(|h| h.get(YamlValue::from(host)))
        .and_then(|v| v.as_mapping())
    else {
        return (None, None);
    };
    let mem = hmap.get(YamlValue::from("memory_gb")).and_then(|v| v.as_f64());
    let ceil = hmap
        .get(YamlValue::from("ceiling_gb"))
        .and_then(|v| v.as_f64())
        .or(mem);
    (mem, ceil)
}

fn host_has_backend(site: &Site, host: &str, name: &str) -> bool {
    site.host_backend(host, name).is_some()
}

fn choose_target_host(
    site: Option<&Site>,
    explicit_host: Option<&str>,
    needed_gb: f64,
    preferred_engine: Option<TargetEngine>,
) -> Result<(String, bool, Option<f64>, Option<f64>)> {
    let Some(site) = site else {
        let host = explicit_host.unwrap_or("primary").to_string();
        return Ok((host, true, None, None));
    };
    let hosts = site
        .hosts_map()
        .ok_or_else(|| anyhow!("cluster.yaml has no hosts"))?;
    if let Some(h) = explicit_host {
        if !hosts.contains_key(YamlValue::from(h)) {
            let names: Vec<&str> = hosts.keys().filter_map(|k| k.as_str()).collect();
            bail!("unknown host '{h}' (available: {})", names.join(", "));
        }
        let is_local = host_is_local_in_site(site, h);
        let (mem, ceil) = host_mem_and_ceiling(site, h);
        return Ok((h.to_string(), is_local, mem, ceil));
    }

    struct HostCandidate {
        score: i32,
        name: String,
        is_local: bool,
        mem: Option<f64>,
        ceil: Option<f64>,
    }

    let mut candidates: Vec<HostCandidate> = Vec::new();
    for hk in hosts.keys() {
        let Some(hname) = hk.as_str() else { continue };
        let is_local = host_is_local_in_site(site, hname);
        let (mem, ceil) = host_mem_and_ceiling(site, hname);
        let fits = ceil.is_none_or(|c| needed_gb <= c);
        let has_engine = preferred_engine
            .map(|e| host_has_backend(site, hname, e.backend_name()))
            .unwrap_or(false);

        // A host that can actually hold the model beats a local host that cannot:
        // fitting is the primary criterion, locality only breaks ties.
        let mut score = 0i32;
        if fits {
            score += 200;
        }
        if is_local {
            score += 100;
        }
        if has_engine {
            score += 20;
        }
        candidates.push(HostCandidate {
            score,
            name: hname.to_string(),
            is_local,
            mem,
            ceil,
        });
    }
    candidates.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    let best = candidates
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("cluster.yaml has no usable hosts"))?;
    Ok((best.name, best.is_local, best.mem, best.ceil))
}

fn choose_engine_for_plan(
    format: ModelFormat,
    explicit_engine: Option<TargetEngine>,
    site: Option<&Site>,
    target_host: &str,
) -> (TargetEngine, String) {
    if let Some(eng) = explicit_engine {
        return (eng, eng.backend_name().to_string());
    }
    if let Some(site) = site {
        match format {
            ModelFormat::Ollama => return (TargetEngine::Ollama, "ollama".to_string()),
            ModelFormat::Gguf => {
                if host_has_backend(site, target_host, "llama_cpp") {
                    return (TargetEngine::LlamaCpp, "llama_cpp".to_string());
                }
                if host_has_backend(site, target_host, "llama_swap") {
                    return (TargetEngine::LlamaSwap, "llama_swap".to_string());
                }
                if host_has_backend(site, target_host, "lmstudio") {
                    return (TargetEngine::LmStudio, "lmstudio".to_string());
                }
                return (TargetEngine::LlamaCpp, "llama_cpp".to_string());
            }
            ModelFormat::Mlx => {
                if host_has_backend(site, target_host, "omlx") {
                    return (TargetEngine::Omlx, "omlx".to_string());
                }
                if host_has_backend(site, target_host, "lmstudio") {
                    return (TargetEngine::LmStudio, "lmstudio".to_string());
                }
                return (TargetEngine::Omlx, "omlx".to_string());
            }
            ModelFormat::Safetensors => {
                if host_has_backend(site, target_host, "vllm") {
                    return (TargetEngine::Vllm, "vllm".to_string());
                }
                if host_has_backend(site, target_host, "omlx") {
                    return (TargetEngine::Omlx, "omlx".to_string());
                }
                return (TargetEngine::Vllm, "vllm".to_string());
            }
        }
    }

    let eng = match format {
        ModelFormat::Gguf => TargetEngine::LlamaCpp,
        ModelFormat::Mlx => TargetEngine::Omlx,
        ModelFormat::Safetensors => TargetEngine::Vllm,
        ModelFormat::Ollama => TargetEngine::Ollama,
    };
    (eng, eng.backend_name().to_string())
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
    host_ceiling_gb: Option<f64>,
) -> (u64, f64) {
    if let Some(ctx) = explicit_ctx {
        let mem = estimate_memory_gb(
            resolved.download_bytes,
            ctx,
            resolved.parameters_raw,
            resolved.quant.as_deref(),
        );
        return (ctx, mem);
    }
    let mut ctx = resolved.context.max(1024);
    let mut mem = estimate_memory_gb(
        resolved.download_bytes,
        ctx,
        resolved.parameters_raw,
        resolved.quant.as_deref(),
    );
    if let Some(ceiling) = host_ceiling_gb {
        if mem > ceiling {
            for candidate in [131_072u64, 65_536, 32_768, 16_384, 8_192, 4_096] {
                if candidate < ctx {
                    let candidate_mem = estimate_memory_gb(
                        resolved.download_bytes,
                        candidate,
                        resolved.parameters_raw,
                        resolved.quant.as_deref(),
                    );
                    ctx = candidate;
                    mem = candidate_mem;
                    if mem <= ceiling {
                        break;
                    }
                }
            }
        }
    }
    (ctx, mem)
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
                if let Some(b) = site.host_backend(host, "llama_cpp") {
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
            if site.is_some_and(|s| s.host_backend(host, "ollama").is_some()) {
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
            if site.is_some_and(|s| s.host_backend(host, other.backend_name()).is_some()) {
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
    detect_engine_with_probe(cfg, TargetEngine::LlamaCpp, site, host, &default_which_probe).0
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
    let (target_host, target_host_is_local, host_memory_gb, host_ceiling_gb) = choose_target_host(
        site,
        opts.target_host.as_deref(),
        resolved.estimated_memory_gb,
        opts.engine,
    )?;

    let (engine, backend_key) =
        choose_engine_for_plan(resolved.format, opts.engine, site, &target_host);
    format_engine_compatible(resolved.format, engine)?;

    let (context, estimated_memory_gb) =
        fit_context_to_ceiling(resolved, opts.context, host_ceiling_gb);
    let model_name = opts
        .model_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| resolved.logical_name.clone());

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
        detect_engine_with_probe(cfg, engine, site, &target_host, &probe_bin)
    } else {
        (None, None)
    };

    // Refuse pre-download when the placement provably cannot be applied later.
    // `place_and_apply` only auto-adds a backend for a local llama.cpp/ollama
    // target; every other engine needs its backend to exist in cluster.yaml.
    if let Some(site) = site {
        let backend_present = site.host_backend(&target_host, &backend_key).is_some();
        let auto_added = target_host_is_local
            && matches!(engine, TargetEngine::LlamaCpp | TargetEngine::Ollama);
        if !backend_present && !auto_added {
            bail!(
                "host '{target_host}' has no '{backend_key}' backend in cluster.yaml, so the \
                 placement would fail after downloading; add the backend or pick another \
                 host/engine"
            );
        }
    }

    if let Some(ceiling) = host_ceiling_gb {
        if estimated_memory_gb > ceiling {
            bail!(
                "estimated memory {estimated_memory_gb:.2} GiB exceeds host '{target_host}' \
                 ceiling {ceiling:.1} GiB; lower --context, choose a smaller quant, or pick \
                 another host"
            );
        }
    }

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
    if !target_host_is_local && matches!(resolved.format, ModelFormat::Gguf | ModelFormat::Mlx) {
        warnings.push(format!(
            "target host '{target_host}' appears remote; weights download locally to {}",
            dest_path.display()
        ));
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

/// Build the remote `cuttle model get` argv delivered over ssh: the id plus
/// the engine/quant/name/context/tier flags the user passed, each quoted for
/// the remote shell. Pure seam — no ssh here (see [`run_remote_model_get`]).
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
            .and_then(|s| s.host_backend(&plan.target_host, "ollama"))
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
                .and_then(|s| s.host_backend(&plan.target_host, "ollama"))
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

