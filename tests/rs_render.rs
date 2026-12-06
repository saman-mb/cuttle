use cuttle::render::{
    render_all, render_controller, render_litellm, render_llama_swap, render_opencode, render_pi,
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

    let fallbacks = config["litellm_settings"]["fallbacks"].as_array().unwrap();
    assert!(fallbacks
        .iter()
        .any(|item| *item == serde_json::json!({"qwen4-35b": ["glm-5.3-flash", "cloud-glm-5.3"]})));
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
        for (_, targets) in entry.as_object().unwrap() {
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
