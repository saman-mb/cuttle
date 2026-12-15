use cuttle::render::{
    render_all, render_controller, render_litellm, render_llama_swap, render_opencode, render_pi,
    LLAMA_SWAP_ADVISORY,
};
use cuttle::schema::{load_and_validate, load_site, validate_site};
use serde_yaml_ng::Value as YamlValue;
use std::collections::HashSet;
use std::path::PathBuf;
use tempfile::TempDir;

fn example(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join(name)
        .join("cluster.yaml")
}

#[test]
fn memory_fit_is_rejected() {
    let mut site = load_site(example("mac-plus-strix-halo")).unwrap();
    if let Some(root) = site.raw.as_mapping_mut() {
        let models = root
            .get_mut(YamlValue::from("models"))
            .unwrap()
            .as_mapping_mut()
            .unwrap();
        let m = models
            .get_mut(YamlValue::from("glm-5.3-flash"))
            .unwrap()
            .as_mapping_mut()
            .unwrap();
        m.insert(YamlValue::from("memory_gb"), YamlValue::from(999));
    }
    let errs = validate_site(&site);
    assert!(errs.iter().any(|e| e.contains("exceeds host")));
}

#[test]
fn render_litellm_matches_python_contract() {
    let site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    let config = render_litellm(&site).unwrap();
    let model_list = config["model_list"].as_array().unwrap();
    let names: HashSet<&str> = model_list
        .iter()
        .filter_map(|e| e["model_name"].as_str())
        .collect();
    assert!(names.contains("qwen4-35b"));
    assert!(names.contains("inkling-2-mini"));
    assert!(names.contains("cloud-qwen4-max"));

    // Two placements, two distinct deployment names: the first host keeps the
    // plain name, the second is a `model@host` alias the router can pin to.
    let qwen4: Vec<_> = model_list
        .iter()
        .filter(|e| {
            e["model_name"]
                .as_str()
                .is_some_and(|n| n == "qwen4-35b" || n.starts_with("qwen4-35b@"))
        })
        .collect();
    assert_eq!(qwen4.len(), 2);
    assert!(names.contains("qwen4-35b@framework"), "{names:?}");
    assert_eq!(
        model_list
            .iter()
            .filter(|e| e["model_name"].as_str() == Some("qwen4-35b"))
            .count(),
        1
    );

    // #70: fallbacks are derived from the live tiers, not copied from the
    // hand-written routing.fallbacks map. qwen4-35b sits in tier `normal`
    // [qwen4-35b, inkling-2-mini, muse-glimmer], so its chain is the rest of
    // the tier in tier order — the stale hand-written `[glm-5.3-flash,
    // cloud-glm-5.3]` entry is gone.
    let fallbacks = config["litellm_settings"]["fallbacks"].as_array().unwrap();
    assert!(fallbacks
        .iter()
        .any(|item| *item == serde_json::json!({"qwen4-35b": ["inkling-2-mini", "muse-glimmer"]})));
}

#[test]
fn render_llama_swap_matches_python_contract() {
    let site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    let doc = render_llama_swap(&site, "framework").unwrap().unwrap();
    let models = doc["models"].as_object().unwrap();
    assert!(models.contains_key("qwen4-35b"));
    assert!(models.contains_key("inkling-2-mini"));
    assert!(models.contains_key("muse-glimmer"));
    assert!(models["qwen4-35b"]["cmd"]
        .as_str()
        .unwrap()
        .contains("--spec-type draft-mtp"));
    assert!(doc["groups"]["embeddings"]["persistent"].as_bool() == Some(true));
}

// #34/#110: the rendered llama-swap.<host>.yaml must open with the advisory
// header — llm-host owns the live config and this file is never applied over it.
#[test]
fn rendered_llama_swap_yaml_carries_the_advisory_header() {
    let site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    let dir = TempDir::new().unwrap();
    let written = render_all(&site, dir.path()).unwrap();
    let path = dir.path().join("llama-swap.framework.yaml");
    assert!(written.iter().any(|p| p == &path), "{written:?}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.starts_with(LLAMA_SWAP_ADVISORY),
        "llama-swap.yaml must start with the advisory header: {text}"
    );
    assert!(
        text.contains("qwen4-35b"),
        "the config body must follow the header"
    );
}

#[test]
fn render_controller_and_pi_match_python_contract() {
    let site = load_and_validate(example("single-mac")).unwrap();
    let ctl = render_controller(&site).unwrap();
    assert_eq!(ctl["idle_minutes"].as_f64(), Some(15.0));
    assert!(ctl["models"].as_object().unwrap().contains_key("qwen4-35b"));

    let pi = render_pi(&site);
    let gw_models = pi["providers"]["gateway"]["models"].as_array().unwrap();
    assert!(gw_models.iter().any(|m| m["id"].as_str() == Some("qwen4-35b")));
}

#[test]
fn solo_model_gets_no_same_host_local_fallback() {
    let site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    let config = render_litellm(&site).unwrap();
    let fallbacks = config["litellm_settings"]["fallbacks"].as_array().unwrap();
    let entry = fallbacks
        .iter()
        .find(|item| item.get("glm-5.3-flash").is_some())
        .expect("glm-5.3-flash fallback entry");
    let targets: Vec<&str> = entry["glm-5.3-flash"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        !targets.contains(&"qwen4-35b"),
        "a solo model must not fall back to another local model on the same host"
    );
    assert!(targets.contains(&"cloud-glm-5.3"));
}

#[test]
fn context_window_fallbacks_drop_local_targets() {
    let mut site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    let root = site.raw.as_mapping_mut().unwrap();
    let routing = root
        .get_mut(YamlValue::from("routing"))
        .unwrap()
        .as_mapping_mut()
        .unwrap();
    let mut ctx = serde_yaml_ng::Mapping::new();
    ctx.insert(
        YamlValue::from("glm-5.3-flash"),
        serde_yaml_ng::Value::Sequence(vec![
            YamlValue::from("qwen4-35b"),
            YamlValue::from("cloud-glm-5.3"),
        ]),
    );
    routing.insert(
        YamlValue::from("context_window_fallbacks"),
        YamlValue::Mapping(ctx),
    );
    let config = render_litellm(&site).unwrap();
    let ctx_fb = config["litellm_settings"]["context_window_fallbacks"]
        .as_array()
        .unwrap();
    let entry = ctx_fb
        .iter()
        .find(|item| item.get("glm-5.3-flash").is_some())
        .expect("context fallback entry");
    let targets: Vec<&str> = entry["glm-5.3-flash"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        !targets.contains(&"qwen4-35b"),
        "a context overflow must not silently substitute a local model"
    );
    assert!(targets.contains(&"cloud-glm-5.3"));
}

#[test]
fn placement_context_reaches_litellm_model_info() {
    let mut site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    let root = site.raw.as_mapping_mut().unwrap();
    let models = root
        .get_mut(YamlValue::from("models"))
        .unwrap()
        .as_mapping_mut()
        .unwrap();
    let model = models
        .get_mut(YamlValue::from("glm-5.3-flash"))
        .unwrap()
        .as_mapping_mut()
        .unwrap();
    let placements = model
        .get_mut(YamlValue::from("placements"))
        .unwrap()
        .as_sequence_mut()
        .unwrap();
    placements[0]
        .as_mapping_mut()
        .unwrap()
        .insert(YamlValue::from("context"), YamlValue::from(262144u64));

    let config = render_litellm(&site).unwrap();
    let entry = config["model_list"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["model_name"].as_str() == Some("glm-5.3-flash"))
        .expect("glm-5.3-flash deployment");
    assert_eq!(entry["model_info"]["context_window"].as_u64(), Some(262144));
}

#[test]
fn harness_renderers_use_the_declared_context_window() {
    let mut site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    let root = site.raw.as_mapping_mut().unwrap();
    let models = root
        .get_mut(YamlValue::from("models"))
        .unwrap()
        .as_mapping_mut()
        .unwrap();
    let model = models
        .get_mut(YamlValue::from("glm-5.3-flash"))
        .unwrap()
        .as_mapping_mut()
        .unwrap();
    let placements = model
        .get_mut(YamlValue::from("placements"))
        .unwrap()
        .as_sequence_mut()
        .unwrap();
    placements[0]
        .as_mapping_mut()
        .unwrap()
        .insert(YamlValue::from("context"), YamlValue::from(131_072u64));

    let oc = render_opencode(&site);
    let glm = oc["provider"]["litellm"]["models"]["glm-5.3-flash"]["limit"]["context"]
        .as_u64()
        .unwrap();
    assert_eq!(glm, 131_072, "the harness must not be told a bigger window");
    let auto = oc["provider"]["litellm"]["models"]["auto"]["limit"]["context"]
        .as_u64()
        .unwrap();
    assert!(auto > 0);

    let pi = render_pi(&site);
    let glm = pi["providers"]["gateway"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"].as_str() == Some("glm-5.3-flash"))
        .unwrap()["contextWindow"]
        .as_u64()
        .unwrap();
    assert_eq!(glm, 131_072);
}

#[test]
fn render_all_examples_succeeds() {
    let examples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples");
    for entry in std::fs::read_dir(&examples_dir).unwrap() {
        let cluster = entry.unwrap().path().join("cluster.yaml");
        if !cluster.exists() {
            continue;
        }
        let site = load_and_validate(&cluster).unwrap();
        let out = TempDir::new().unwrap();
        let written = render_all(&site, out.path()).unwrap();
        assert!(out.path().join("litellm.yaml").exists());
        assert!(out.path().join("controller.json").exists());
        assert!(written.len() >= 4);
    }
}

#[test]
fn local_only_mode_removes_every_cloud_endpoint() {
    let mut site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    let root = site.raw.as_mapping_mut().unwrap();
    let gateway = root
        .get_mut(YamlValue::from("gateway"))
        .unwrap()
        .as_mapping_mut()
        .unwrap();
    gateway.insert(YamlValue::from("local_only"), YamlValue::Bool(true));

    let config = render_litellm(&site).unwrap();
    let list = config["model_list"].as_array().unwrap();
    let names: Vec<&str> = list.iter().filter_map(|e| e["model_name"].as_str()).collect();
    assert!(
        !names.iter().any(|n| n.starts_with("cloud-")),
        "local-only must not render cloud deployments: {names:?}"
    );
    for entry in list {
        let base = entry["litellm_params"]["api_base"].as_str().unwrap_or("");
        assert!(
            cuttle::render::host_is_local(base),
            "local-only must not ship an off-box api_base: {base}"
        );
    }
    let fallbacks = config["litellm_settings"]["fallbacks"].as_array().cloned().unwrap_or_default();
    for entry in &fallbacks {
        for (source, targets) in entry.as_object().unwrap() {
            assert!(
                !source.starts_with("cloud-"),
                "the router never serves a cloud model under local-only, so it must not carry a derived chain: {source}"
            );
            for t in targets.as_array().unwrap() {
                assert!(
                    !t.as_str().unwrap().starts_with("cloud-"),
                    "local-only must not fall back to the cloud"
                );
            }
        }
    }
}

#[test]
fn local_only_keeps_loopback_callbacks_and_drops_remote_ones() {
    let site = load_and_validate(example("mac-plus-strix-halo")).unwrap();
    assert!(
        cuttle::render::callbacks_allowed_with_host(Some("http://127.0.0.1:3000")),
        "a loopback Langfuse stays"
    );
    assert!(
        !cuttle::render::callbacks_allowed_with_host(Some("https://cloud.langfuse.com")),
        "a hosted Langfuse is stripped"
    );
    assert!(
        !cuttle::render::callbacks_allowed_with_host(None),
        "no LANGFUSE_HOST means litellm would default to the cloud"
    );
    let _ = site;
}

/// Minimal one-host cluster with a gateway `litellm_settings` block, written
/// into a temp dir so a sibling `.env` can supply LANGFUSE_HOST.
fn callbacks_cluster_yaml(litellm_settings: &str, local_only: bool) -> String {
    let local_line = if local_only { "\n  local_only: true" } else { "" };
    format!(
        r#"version: 2
name: callback-test
gateway:
  port: 4000{local_line}
  litellm_settings:
{litellm_settings}hosts:
  alpha:
    os: linux
    memory_gb: 64
    backend:
      omlx:
        gateway_url: "http://10.0.0.1:8000/v1"
        control_url: "http://10.0.0.1:8000"
models:
  alpha-model:
    memory_gb: 8
    placements:
      - host: alpha
        backend: omlx
        model_id: alpha-model
routing:
  tiers: {{normal: [alpha-model]}}
  fallbacks: {{}}
  policy: {{default_tier: normal}}
"#
    )
}

fn render_from_temp_cluster(dir: &TempDir, cluster: &str, langfuse_host: Option<&str>) -> serde_json::Value {
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, cluster).unwrap();
    match langfuse_host {
        Some(host) => std::fs::write(dir.path().join(".env"), format!("LANGFUSE_HOST={host}\n")).unwrap(),
        None => {
            let _ = std::fs::remove_file(dir.path().join(".env"));
        }
    }
    let site = load_and_validate(&path).unwrap();
    render_litellm(&site).unwrap()
}

/// #39: litellm only emits ERROR observations for failed calls when
/// failure_callback is registered. A site that declares only
/// success_callback: [langfuse] must still render failure_callback, so the
/// 2026-12-07-style engine-down 500s reach Langfuse.
#[test]
fn langfuse_site_gains_failure_callback_beside_success() {
    let dir = TempDir::new().unwrap();
    let cfg = render_from_temp_cluster(
        &dir,
        &callbacks_cluster_yaml("    success_callback:\n    - langfuse\n", false),
        // Off-box host is fine when the site is not local-only: the strip
        // gate is the local-only promise, not callback presence.
        Some("https://cloud.langfuse.com"),
    );
    let ls = &cfg["litellm_settings"];
    assert!(
        ls["success_callback"].as_array().unwrap()
            .iter().any(|v| v.as_str() == Some("langfuse")),
        "{ls}"
    );
    let failure = ls["failure_callback"]
        .as_array()
        .unwrap_or_else(|| panic!("failure_callback must be registered for failed calls: {ls}"));
    assert!(failure.iter().any(|v| v.as_str() == Some("langfuse")), "{ls}");
}

/// #39 privacy gate unchanged: local-only with a hosted (or absent)
/// LANGFUSE_HOST strips BOTH callbacks even when the site declares them.
#[test]
fn local_only_strips_both_declared_callbacks_for_remote_host() {
    let dir = TempDir::new().unwrap();
    let cfg = render_from_temp_cluster(
        &dir,
        &callbacks_cluster_yaml(
            "    success_callback:\n    - langfuse\n    failure_callback:\n    - langfuse\n",
            true,
        ),
        Some("https://cloud.langfuse.com"),
    );
    let ls = &cfg["litellm_settings"];
    assert!(ls.get("success_callback").is_none(), "{}", ls);
    assert!(ls.get("failure_callback").is_none(), "{}", ls);
}

/// The LANGFUSE_HOST override (sibling .env, loopback) keeps both callbacks
/// under local-only: a failed call stays visible without breaking the
/// local-only promise.
#[test]
fn local_only_loopback_env_keeps_both_callbacks() {
    let dir = TempDir::new().unwrap();
    let cfg = render_from_temp_cluster(
        &dir,
        &callbacks_cluster_yaml("    success_callback:\n    - langfuse\n", true),
        Some("http://127.0.0.1:3000"),
    );
    let ls = &cfg["litellm_settings"];
    assert!(
        ls["success_callback"].as_array().unwrap()
            .iter().any(|v| v.as_str() == Some("langfuse")),
        "{ls}"
    );
    assert!(
        ls["failure_callback"].as_array().unwrap()
            .iter().any(|v| v.as_str() == Some("langfuse")),
        "{ls}"
    );
}

#[test]
fn multi_host_model_gets_a_pinnable_alias_per_host() {
    // Two placements for one model must not collapse into two deployments with
    // the same name: litellm's least-busy would pick either one, ignoring the
    // controller's memory-aware host choice. The first host keeps the plain
    // name; later hosts get `model@host` so the router can pin.
    let mut site = load_site(example("single-mac")).unwrap();
    if let Some(root) = site.raw.as_mapping_mut() {
        // Add a second host with an omlx backend.
        let hosts = root
            .get_mut(YamlValue::from("hosts"))
            .unwrap()
            .as_mapping_mut()
            .unwrap();
        hosts.insert(
            YamlValue::from("second"),
            serde_yaml_ng::from_str(
                "os: linux\nmemory_gb: 64\nbackend:\n  omlx:\n    gateway_url: http://10.0.0.51:8000/v1\n    control_url: http://10.0.0.51:8000\n",
            )
            .unwrap(),
        );
        // Give an existing model a second placement.
        let models = root
            .get_mut(YamlValue::from("models"))
            .unwrap()
            .as_mapping_mut()
            .unwrap();
        let m = models
            .get_mut(YamlValue::from("qwen4-35b"))
            .unwrap()
            .as_mapping_mut()
            .unwrap();
        m.insert(
            YamlValue::from("placements"),
            serde_yaml_ng::from_str(
                "- host: studio\n  backend: omlx\n  model_id: Qwen4-35B-A3B-oQ4e-mtp\n- host: second\n  backend: omlx\n  model_id: Qwen4-35B-A3B-oQ4e-mtp\n",
            )
            .unwrap(),
        );
    }
    let cfg = render_litellm(&site).unwrap();
    let names: Vec<&str> = cfg["model_list"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["model_name"].as_str())
        .collect();
    assert!(names.contains(&"qwen4-35b"), "{names:?}");
    assert!(
        names.contains(&"qwen4-35b@second"),
        "later hosts need a distinct deployment name: {names:?}"
    );
    // Single-placement models are untouched: no aliases at all.
    assert_eq!(
        names.iter().filter(|n| n.starts_with("glm-4.7-flash")).count(),
        1,
        "{names:?}"
    );
}

/// Capability `select` must expand to every matching host that has the named
/// backend — not just the first — in declaration order, and those hosts must
/// agree across litellm, controller, and the router's pin map.
#[test]
fn select_expands_to_all_matching_hosts_with_context() {
    use cuttle::router::routing_config;

    let dir = TempDir::new().unwrap();
    // `zeta` before `alpha` so declaration order is not alphabetical. `mid`
    // matches the select but has no omlx backend and must be skipped.
    let cluster = r#"
version: 2
name: select-all-hosts
hosts:
  zeta:
    os: linux
    memory_gb: 128
    labels: {gpu: vulkan, role: heavy}
    backend:
      omlx:
        gateway_url: "http://10.0.0.1:8000/v1"
        control_url: "http://10.0.0.1:8000"
        max_parallel: 2
  mid:
    os: linux
    memory_gb: 64
    labels: {gpu: vulkan, role: heavy}
    backend:
      llama_swap:
        gateway_url: "http://10.0.0.3:8080/v1"
        control_url: "http://10.0.0.3:8080"
        launcher: llama-server
  alpha:
    os: linux
    memory_gb: 96
    labels: {gpu: vulkan, role: heavy}
    backend:
      omlx:
        gateway_url: "http://10.0.0.2:8000/v1"
        control_url: "http://10.0.0.2:8000"
        max_parallel: 2
  quiet:
    os: linux
    memory_gb: 64
    labels: {gpu: none}
    backend:
      omlx:
        gateway_url: "http://10.0.0.9:8000/v1"
        control_url: "http://10.0.0.9:8000"
models:
  shared-model:
    memory_gb: 40
    context: 131072
    max_parallel: 9
    placements:
      - select: {gpu: vulkan}
        backend: omlx
        model_id: Shared-40B
        context: 262144
        max_parallel: 3
  from-model:
    memory_gb: 8
    context: 65536
    max_parallel: 4
    placements:
      - host: zeta
        backend: omlx
        model_id: from-model
  from-backend:
    memory_gb: 8
    placements:
      - host: zeta
        backend: omlx
        model_id: from-backend
  bare:
    memory_gb: 1
    placements:
      - host: quiet
        backend: omlx
        model_id: bare
routing:
  tiers: {normal: [shared-model]}
  fallbacks: {}
  policy: {default_tier: normal}
"#;
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, cluster).unwrap();
    let site = load_and_validate(&path).unwrap();

    let litellm = render_litellm(&site).unwrap();
    let model_list = litellm["model_list"].as_array().unwrap();
    let shared: Vec<&serde_json::Value> = model_list
        .iter()
        .filter(|e| {
            e["model_name"]
                .as_str()
                .is_some_and(|n| n == "shared-model" || n.starts_with("shared-model@"))
        })
        .collect();
    let shared_names: Vec<&str> = shared
        .iter()
        .filter_map(|e| e["model_name"].as_str())
        .collect();
    // First resolved host keeps the plain name; later hosts are model@host,
    // in the same order the pin map records.
    assert_eq!(
        shared_names,
        vec!["shared-model", "shared-model@alpha"],
        "select must yield one deployment per matching backend host, in map order: {shared_names:?}"
    );
    assert_eq!(
        shared[0]["litellm_params"]["api_base"].as_str(),
        Some("http://10.0.0.1:8000/v1")
    );
    assert_eq!(
        shared[1]["litellm_params"]["api_base"].as_str(),
        Some("http://10.0.0.2:8000/v1")
    );
    for entry in &shared {
        assert_eq!(entry["model_info"]["context_window"].as_u64(), Some(262144));
    }

    let router = routing_config(&site);
    let host_names: Vec<&str> = router["model_hosts"]["shared-model"]
        .as_array()
        .expect("model_hosts must list select-resolved hosts")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        host_names,
        vec!["zeta", "alpha"],
        "pin map must follow select resolution order, not alphabetical or literal-host-only: {host_names:?}"
    );
    assert_eq!(
        router["model_nodes"]["shared-model"].as_str(),
        Some("zeta"),
        "model_nodes is the first pin-map host"
    );

    let ctl = render_controller(&site).unwrap();
    let placements = ctl["models"]["shared-model"]["placements"]
        .as_array()
        .expect("controller placements");
    let ctl_hosts: Vec<&str> = placements
        .iter()
        .filter_map(|p| p["host"].as_str())
        .collect();
    assert_eq!(ctl_hosts, vec!["zeta", "alpha"], "{placements:?}");
    for p in placements {
        assert_eq!(
            p["context"].as_u64(),
            Some(262144),
            "placement context overrides the model: {p}"
        );
        assert_eq!(
            p["max_parallel"].as_u64(),
            Some(3),
            "placement max_parallel overrides model and backend: {p}"
        );
        assert_eq!(p["backend"].as_str(), Some("omlx"));
    }

    let from_model = &ctl["models"]["from-model"]["placements"][0];
    assert_eq!(
        from_model["context"].as_u64(),
        Some(65536),
        "model context must reach the controller when the placement omits it: {from_model}"
    );
    assert_eq!(
        from_model["max_parallel"].as_u64(),
        Some(4),
        "model max_parallel must beat the backend default: {from_model}"
    );

    let from_backend = &ctl["models"]["from-backend"]["placements"][0];
    assert!(from_backend.get("context").is_none(), "{from_backend}");
    assert_eq!(
        from_backend["max_parallel"].as_u64(),
        Some(2),
        "backend max_parallel is the last fallback: {from_backend}"
    );

    let bare = &ctl["models"]["bare"]["placements"][0];
    assert!(bare.get("context").is_none(), "missing context stays omitted: {bare}");
    assert!(
        bare.get("max_parallel").is_none(),
        "missing max_parallel stays omitted: {bare}"
    );
}

/// #70 fixture: two tiered models on separate hosts plus a `stray` model that
/// exists but belongs to no tier. Hand-written fallbacks name `stray` for a
/// tiered source — stale, because the tiers no longer cover it.
fn stale_fallback_cluster_yaml(fallbacks_block: &str) -> String {
    format!(
        r#"version: 2
name: derive-fallbacks
hosts:
  alpha:
    os: linux
    memory_gb: 64
    backend:
      omlx:
        gateway_url: "http://10.0.0.1:8000/v1"
        control_url: "http://10.0.0.1:8000"
  beta:
    os: linux
    memory_gb: 64
    backend:
      omlx:
        gateway_url: "http://10.0.0.2:8000/v1"
        control_url: "http://10.0.0.2:8000"
models:
  tiered-a:
    memory_gb: 8
    placements:
      - host: alpha
        backend: omlx
        model_id: tiered-a
  tiered-b:
    memory_gb: 8
    placements:
      - host: beta
        backend: omlx
        model_id: tiered-b
  stray:
    memory_gb: 8
    placements:
      - host: alpha
        backend: omlx
        model_id: stray
routing:
  tiers: {{normal: [tiered-a, tiered-b]}}
{fallbacks_block}  policy: {{default_tier: normal}}
"#
    )
}

fn rendered_fallbacks(config: &serde_json::Value) -> Vec<(String, Vec<String>)> {
    config["litellm_settings"]["fallbacks"]
        .as_array()
        .unwrap_or_else(|| panic!("litellm_settings.fallbacks missing: {config}"))
        .iter()
        .map(|entry| {
            let (source, targets) = entry.as_object().unwrap().iter().next().unwrap();
            (
                source.clone(),
                targets
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect(),
            )
        })
        .collect()
}

/// #70: hand-written `routing.fallbacks` naming a model no longer in the tiers
/// must be replaced by the chain derived from the live tiers — the stale entry
/// is dropped, and a hand-written entry for a model the tiers do not cover is
/// kept.
#[test]
fn stale_handwritten_fallbacks_are_replaced_by_derived_tier_chain() {
    let dir = TempDir::new().unwrap();
    let cluster = stale_fallback_cluster_yaml(
        "  fallbacks:\n    tiered-a: [stray]\n    tiered-b: [tiered-a]\n    stray: [tiered-b]\n",
    );
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, cluster).unwrap();
    let site = load_and_validate(&path).unwrap();
    let config = render_litellm(&site).unwrap();
    let chains = rendered_fallbacks(&config);

    // Derived from tiers, in tier-member order minus self: exactly what
    // `cuttle route --json` reports for the `normal` tier.
    assert!(
        chains.contains(&(String::from("tiered-a"), vec![String::from("tiered-b")])),
        "stale hand-written target must be replaced by the derived chain: {chains:?}"
    );
    assert!(
        chains.contains(&(String::from("tiered-b"), vec![String::from("tiered-a")])),
        "{chains:?}"
    );
    // The stale entry named `stray`, a model the tiers no longer cover: it is
    // gone from tiered-a's chain, so the mismatch cannot persist silently.
    let tiered_a = chains
        .iter()
        .find(|(s, _)| s == "tiered-a")
        .expect("tiered-a entry");
    assert!(
        !tiered_a.1.iter().any(|t| t == "stray"),
        "a stale hand-written fallback must not survive: {tiered_a:?}"
    );
    // Hand-written entries survive only for sources no tier covers.
    assert!(
        chains.contains(&(String::from("stray"), vec![String::from("tiered-b")])),
        "an uncovered source keeps its hand-written entry: {chains:?}"
    );
}

/// No hand-written fallbacks: the renderer keeps today's output — no derived
/// chains appear out of nowhere.
#[test]
fn site_without_handwritten_fallbacks_renders_no_fallbacks() {
    let dir = TempDir::new().unwrap();
    let cluster = stale_fallback_cluster_yaml("");
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, cluster).unwrap();
    let site = load_and_validate(&path).unwrap();
    let config = render_litellm(&site).unwrap();
    assert!(
        config["litellm_settings"].get("fallbacks").is_none(),
        "a site that declares no fallbacks must render none: {config}"
    );
}

/// The rendered litellm.yaml must say where its fallbacks came from: a comment
/// naming the tier derivation (#70), not the stale hand-written map.
#[test]
fn rendered_litellm_yaml_names_the_derived_fallbacks() {
    let dir = TempDir::new().unwrap();
    let cluster = stale_fallback_cluster_yaml(
        "  fallbacks:\n    tiered-a: [stray]\n    tiered-b: [tiered-a]\n    stray: [tiered-b]\n",
    );
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, cluster).unwrap();
    let site = load_and_validate(&path).unwrap();
    let written = render_all(&site, dir.path()).unwrap();
    let text = std::fs::read_to_string(dir.path().join("litellm.yaml")).unwrap();
    assert!(written.iter().any(|p| p.ends_with("litellm.yaml")));
    assert!(
        text.contains("derived from routing.tiers"),
        "litellm.yaml must name the derivation: {text}"
    );
    assert!(
        text.contains("#   derived: tiered-a -> [tiered-b]"),
        "the comment must name each derived chain: {text}"
    );
    assert!(
        text.contains("#   kept: stray -> [tiered-b]"),
        "retained hand-written entries must be marked as kept: {text}"
    );
}

#[test]
fn select_with_zero_matches_yields_empty_placements() {
    use cuttle::router::routing_config;

    let dir = TempDir::new().unwrap();
    // Validation rejects unmatched select, so build the Site without validate.
    let cluster = r#"
version: 2
name: select-none
hosts:
  only:
    os: linux
    memory_gb: 32
    labels: {role: light}
    backend:
      ollama: {gateway_url: "http://127.0.0.1:11434/v1"}
models:
  nowhere:
    memory_gb: 2
    placements:
      - select: {role: heavy}
        backend: ollama
        model_id: nowhere
routing:
  tiers: {normal: [nowhere]}
  fallbacks: {}
  policy: {default_tier: normal}
"#;
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, cluster).unwrap();
    let site = load_site(&path).unwrap();

    let litellm = render_litellm(&site).unwrap();
    let names: Vec<&str> = litellm["model_list"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["model_name"].as_str())
        .collect();
    assert!(
        !names.iter().any(|n| n.starts_with("nowhere")),
        "zero matches must not invent deployments: {names:?}"
    );

    let router = routing_config(&site);
    assert!(
        router["model_hosts"].get("nowhere").is_none(),
        "pin map must omit models with no resolved hosts"
    );

    let ctl = render_controller(&site).unwrap();
    let placements = ctl["models"]["nowhere"]["placements"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        placements.is_empty(),
        "controller placements stay empty on unmatched select: {placements:?}"
    );
}

#[test]
fn multi_tier_model_derives_fallbacks_from_primary_tier_and_excludes_cloud_for_local() {
    let dir = TempDir::new().unwrap();
    let cluster = r#"version: 2
name: primary-tier-fallbacks
hosts:
  alpha:
    os: linux
    memory_gb: 64
    backend:
      omlx:
        gateway_url: "http://10.0.0.1:8000/v1"
        control_url: "http://10.0.0.1:8000"
models:
  bonsai:
    memory_gb: 8
    placements:
      - host: alpha
        backend: omlx
        model_id: bonsai
  cloud-free:
    cloud: true
    cloud_params:
      model: free
      api_base: https://example.com/v1
      api_key_env: FREE_KEY
  qwen:
    memory_gb: 32
    thinking_budget: 4096
    placements:
      - host: alpha
        backend: omlx
        model_id: qwen
  inkling:
    memory_gb: 20
    placements:
      - host: alpha
        backend: omlx
        model_id: inkling
routing:
  tiers:
    trivial: [bonsai, cloud-free, qwen]
    normal: [qwen, inkling]
  fallbacks:
    qwen: [inkling]
  policy: {default_tier: normal}
"#;
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, cluster).unwrap();
    let site = load_and_validate(&path).unwrap();
    let config = render_litellm(&site).unwrap();
    let chains = rendered_fallbacks(&config);

    let qwen_chain = chains
        .iter()
        .find(|(s, _)| s == "qwen")
        .map(|(_, t)| t.clone())
        .unwrap();
    assert_eq!(qwen_chain, vec!["inkling".to_string()]);

    let bonsai_chain = chains
        .iter()
        .find(|(s, _)| s == "bonsai")
        .map(|(_, t)| t.clone())
        .unwrap();
    assert_eq!(bonsai_chain, vec!["qwen".to_string()]);

    let ctl = render_controller(&site).unwrap();
    assert_eq!(
        ctl["models"]["qwen"]["placements"][0]["thinking_budget"],
        serde_json::json!(4096)
    );
}
