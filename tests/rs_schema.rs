use cuttle::nodes::match_hosts;
use cuttle::schema::{load_and_validate, load_site, validate_site, Site};
use serde_yaml_ng::{Mapping, Value};
use std::path::PathBuf;
use tempfile::TempDir;

const VALID_V2: &str = r#"
version: 2
name: v2-test
decisioning:
  model: GLM-4.7-Flash-4bit
  base_url: http://127.0.0.1:8000/v1
hosts:
  studio:
    os: macos
    memory_gb: 256
    labels: {gpu: apple-m5-ultra, role: heavy}
    backend:
      llama_cpp:
        kind: supervised
        gateway_url: http://127.0.0.1:8010/v1
        command: llama-server --model {model_id} --port {port}
        port: 8010
        readiness_path: /v1/models
models:
  glm-4.7-flash:
    memory_gb: 16.5
    placements:
      - {host: studio, backend: llama_cpp, model_id: glm-4.7-flash.gguf}
routing:
  tiers:
    trivial: [glm-4.7-flash]
    normal: [glm-4.7-flash]
  fallbacks: {}
  policy: {idle_minutes: 15, headroom_gb: 8, default_tier: normal}
"#;

fn write_cluster(dir: &TempDir, body: &str) -> PathBuf {
    let p = dir.path().join("cluster.yaml");
    std::fs::write(&p, body).unwrap();
    p
}

#[test]
fn v2_with_decisioning_and_supervised_backend_validates() {
    let dir = TempDir::new().unwrap();
    let site = load_and_validate(write_cluster(&dir, VALID_V2)).unwrap();
    assert_eq!(site.get("version").and_then(|v| v.as_i64()), Some(2));
    assert_eq!(
        site.get("decisioning")
            .and_then(|d| d.as_mapping())
            .and_then(|m| m.get(Value::from("model")))
            .and_then(|v| v.as_str()),
        Some("GLM-4.7-Flash-4bit")
    );
    let backend = site.host_backend("studio", "llama_cpp").unwrap();
    assert_eq!(
        backend.get(Value::from("kind")).and_then(|v| v.as_str()),
        Some("supervised")
    );
    assert_eq!(
        backend.get(Value::from("port")).and_then(|v| v.as_i64()),
        Some(8010)
    );
}

#[test]
fn decisioning_without_model_is_rejected() {
    let dir = TempDir::new().unwrap();
    let body = VALID_V2.replace("  model: GLM-4.7-Flash-4bit\n", "");
    let err = load_and_validate(write_cluster(&dir, &body)).unwrap_err();
    assert!(err.0.to_lowercase().contains("decisioning"));
}

#[test]
fn decisioning_requires_base_url() {
    let dir = TempDir::new().unwrap();
    let body = VALID_V2.replace("  base_url: http://127.0.0.1:8000/v1\n", "");
    assert!(load_and_validate(write_cluster(&dir, &body)).is_err());
}

#[test]
fn supervised_backend_requires_command_and_port() {
    let dir = TempDir::new().unwrap();
    let body = VALID_V2
        .replace("        command: llama-server --model {model_id} --port {port}\n", "")
        .replace("        port: 8010\n", "");
    let err = load_and_validate(write_cluster(&dir, &body)).unwrap_err();
    assert!(err.0.to_lowercase().contains("command"));
}

#[test]
fn v1_still_validates_for_migration() {
    let dir = TempDir::new().unwrap();
    let body = r#"
version: 1
name: v1-test
hosts:
  studio:
    os: macos
    memory_gb: 256
    backend:
      llama_cpp:
        gateway_url: http://127.0.0.1:8010/v1
models:
  glm-4.7-flash:
    memory_gb: 16.5
    placements:
      - {host: studio, backend: llama_cpp, model_id: glm-4.7-flash.gguf}
routing:
  tiers:
    trivial: [glm-4.7-flash]
    normal: [glm-4.7-flash]
  fallbacks: {}
  policy: {idle_minutes: 15, headroom_gb: 8, default_tier: normal}
"#;
    let site = load_and_validate(write_cluster(&dir, body)).unwrap();
    assert_eq!(site.get("version").and_then(|v| v.as_i64()), Some(1));
}

#[test]
fn cloud_only_site_is_rejected() {
    let yaml = r#"
version: 1
hosts: {}
models:
  cloud-x:
    cloud: true
    cloud_params:
      model: x
      api_base: https://example.invalid/v1
      api_key_env: X_KEY
routing:
  tiers:
    normal: [cloud-x]
"#;
    let val: Value = serde_yaml_ng::from_str(yaml).unwrap();
    let site = Site::from_value("site.yaml", val).unwrap();
    assert!(!validate_site(&site).is_empty());
}

#[test]
fn all_shipped_examples_validate() {
    let examples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples");
    let mut count = 0;
    for entry in std::fs::read_dir(&examples_dir).unwrap() {
        let path = entry.unwrap().path().join("cluster.yaml");
        if path.exists() {
            let site = load_and_validate(&path)
                .unwrap_or_else(|e| panic!("{} failed: {e}", path.display()));
            assert_eq!(site.get("version").and_then(|v| v.as_i64()), Some(2));
            count += 1;
        }
    }
    assert_eq!(count, 4);
}

#[test]
fn select_matches_hosts_and_numeric_comparisons() {
    let dir = TempDir::new().unwrap();
    let cluster = r#"
version: 2
name: nodes-test
hosts:
  bigbox:
    os: linux
    memory_gb: 128
    labels: {gpu: vulkan, role: heavy}
    backend:
      llama_swap: {gateway_url: "http://10.0.0.9:8080/v1"}
  laptop:
    os: macos
    memory_gb: 32
    labels: {gpu: apple, role: light}
    backend:
      ollama: {gateway_url: "http://127.0.0.1:11434/v1"}
models:
  big-model:
    memory_gb: 60
    placements:
      - select: {gpu: vulkan, memory_gb: ">=96"}
        backend: llama_swap
        model_id: big
  small-model:
    memory_gb: 2
    placements:
      - select: {role: light}
        backend: ollama
        model_id: small
routing:
  tiers: {normal: [small-model], heavy: [big-model]}
  fallbacks: {}
  policy: {default_tier: normal}
"#;
    let site = load_and_validate(write_cluster(&dir, cluster)).unwrap();

    let mut sel1 = Mapping::new();
    sel1.insert(Value::from("gpu"), Value::from("vulkan"));
    assert_eq!(match_hosts(&site, &sel1), vec!["bigbox"]);

    let mut sel2 = Mapping::new();
    sel2.insert(Value::from("memory_gb"), Value::from(">=96"));
    assert_eq!(match_hosts(&site, &sel2), vec!["bigbox"]);

    let mut sel3 = Mapping::new();
    sel3.insert(Value::from("memory_gb"), Value::from("<64"));
    assert_eq!(match_hosts(&site, &sel3), vec!["laptop"]);

    let mut sel4 = Mapping::new();
    sel4.insert(Value::from("gpu"), Value::from("vulkan"));
    sel4.insert(Value::from("role"), Value::from("light"));
    assert!(match_hosts(&site, &sel4).is_empty());

    // Ensure unmatched select fails validation
    let bad_cluster = cluster.replace(">=96", ">=512");
    let bad_site = load_site(write_cluster(&dir, &bad_cluster)).unwrap();
    let errs = validate_site(&bad_site);
    assert!(!errs.is_empty());
}

#[test]
fn unknown_model_in_tiers_and_ceiling_exceeded_fail() {
    let dir = TempDir::new().unwrap();
    let bad = VALID_V2.replace("16.5", "300");
    let errs = validate_site(&load_site(write_cluster(&dir, &bad)).unwrap());
    assert!(errs.iter().any(|e| e.contains("ceiling")));

    let bad2 = VALID_V2.replace("normal: [glm-4.7-flash]", "normal: [missing-model]");
    let errs2 = validate_site(&load_site(write_cluster(&dir, &bad2)).unwrap());
    assert!(errs2.iter().any(|e| e.contains("unknown model")));
}

#[test]
fn gateway_local_only_must_be_a_boolean() {
    let mut site = load_site(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/single-mac/cluster.yaml"),
    )
    .unwrap();
    let root = site.raw.as_mapping_mut().unwrap();
    let gateway = root
        .get_mut(Value::from("gateway"))
        .unwrap()
        .as_mapping_mut()
        .unwrap();
    gateway.insert(Value::from("local_only"), Value::from("yes"));
    let errs = validate_site(&site);
    assert!(
        errs.iter().any(|e| e.contains("gateway.local_only")),
        "expected a local_only type error, got {errs:?}"
    );
    {
        let root = site.raw.as_mapping_mut().unwrap();
        let gateway = root
            .get_mut(Value::from("gateway"))
            .unwrap()
            .as_mapping_mut()
            .unwrap();
        gateway.insert(Value::from("local_only"), Value::Bool(true));
    }
    let errs = validate_site(&site);
    assert!(errs.is_empty(), "{errs:?}");
}

// ---- gateway master key resolution (issue #22) ----

use cuttle::schema::{
    generate_master_key, master_key_file_path, resolve_master_key, write_master_key_file,
    MasterKeySource, MASTER_KEY_ENV,
};
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Mutex;

/// Env + HOME are process-global; serialize the tests that mutate them.
static KEY_ENV_LOCK: Mutex<()> = Mutex::new(());

/// Points HOME at a temp dir and clears CUTTLE_MASTER_KEY; restores on drop.
struct KeyEnvGuard {
    home: TempDir,
    saved_home: Option<OsString>,
    saved_key: Option<OsString>,
}

impl KeyEnvGuard {
    fn new() -> Self {
        let home = TempDir::new().unwrap();
        let saved_home = std::env::var_os("HOME");
        let saved_key = std::env::var_os(MASTER_KEY_ENV);
        std::env::set_var("HOME", home.path());
        std::env::remove_var(MASTER_KEY_ENV);
        Self {
            home,
            saved_home,
            saved_key,
        }
    }

    fn set_env_key(&self, key: &str) {
        std::env::set_var(MASTER_KEY_ENV, key);
    }
}

impl Drop for KeyEnvGuard {
    fn drop(&mut self) {
        match self.saved_home.take() {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
        match self.saved_key.take() {
            Some(k) => std::env::set_var(MASTER_KEY_ENV, k),
            None => std::env::remove_var(MASTER_KEY_ENV),
        }
    }
}

fn yaml_key_cluster(dir: &TempDir, key: &str) -> PathBuf {
    let p = dir.path().join("cluster.yaml");
    std::fs::write(
        &p,
        format!("version: 2\ngateway:\n  master_key: {key}\n"),
    )
    .unwrap();
    p
}

fn seed_key_file(home: &Path, key: &str) {
    let dir = home.join(".cuttle");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("master.key"), key).unwrap();
}

#[test]
fn resolve_master_key_prefers_env_over_file_and_yaml() {
    let _lock = KEY_ENV_LOCK.lock().unwrap();
    let g = KeyEnvGuard::new();
    seed_key_file(g.home.path(), "sk-cuttle-file");
    let yaml = yaml_key_cluster(&g.home, "sk-cuttle-yaml");
    g.set_env_key("sk-cuttle-env");
    let r = resolve_master_key(Some(&yaml)).unwrap();
    assert_eq!(r.key, "sk-cuttle-env");
    assert_eq!(r.source, MasterKeySource::Env);
}

#[test]
fn resolve_master_key_prefers_file_over_legacy_yaml() {
    let _lock = KEY_ENV_LOCK.lock().unwrap();
    let g = KeyEnvGuard::new();
    seed_key_file(g.home.path(), "sk-cuttle-file");
    let yaml = yaml_key_cluster(&g.home, "sk-cuttle-yaml");
    let r = resolve_master_key(Some(&yaml)).unwrap();
    assert_eq!(r.key, "sk-cuttle-file");
    assert_eq!(r.source, MasterKeySource::File);
}

#[test]
fn resolve_master_key_falls_back_to_legacy_yaml_key() {
    let _lock = KEY_ENV_LOCK.lock().unwrap();
    let g = KeyEnvGuard::new();
    let yaml = yaml_key_cluster(&g.home, "sk-cuttle-yaml");
    let r = resolve_master_key(Some(&yaml)).unwrap();
    assert_eq!(r.key, "sk-cuttle-yaml");
    assert_eq!(r.source, MasterKeySource::ClusterYaml);
}

#[test]
fn resolve_master_key_legacy_yaml_still_works_end_to_end_on_example_cluster() {
    let _lock = KEY_ENV_LOCK.lock().unwrap();
    let _g = KeyEnvGuard::new();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/single-mac/cluster.yaml");
    if !example.exists() {
        return;
    }
    let r = resolve_master_key(Some(&example)).unwrap();
    assert!(!r.key.is_empty());
    assert_eq!(r.source, MasterKeySource::ClusterYaml);
}

#[test]
fn resolve_master_key_missing_everywhere_errors_with_guidance() {
    let _lock = KEY_ENV_LOCK.lock().unwrap();
    let _g = KeyEnvGuard::new();
    let err = resolve_master_key(None).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains(MASTER_KEY_ENV), "names the env var: {msg}");
    assert!(msg.contains("key rotate"), "names the rotate command: {msg}");
    assert!(msg.contains("gateway.master_key"), "names the yaml fallback: {msg}");
}

#[test]
fn resolve_master_key_treats_blank_values_as_missing() {
    let _lock = KEY_ENV_LOCK.lock().unwrap();
    let g = KeyEnvGuard::new();
    seed_key_file(g.home.path(), "  \n");
    let yaml = yaml_key_cluster(&g.home, "");
    g.set_env_key("");
    assert!(resolve_master_key(Some(&yaml)).is_err());
}

#[test]
fn generate_master_key_has_cuttle_prefix_and_is_unique() {
    let a = generate_master_key();
    let b = generate_master_key();
    assert!(a.starts_with("sk-cuttle-"), "{a}");
    assert!(a.len() > "sk-cuttle-".len() + 8, "{a}");
    assert_ne!(a, b);
}

#[test]
fn master_key_file_path_lives_under_cuttle_home_dir() {
    let _lock = KEY_ENV_LOCK.lock().unwrap();
    let g = KeyEnvGuard::new();
    let p = master_key_file_path();
    assert_eq!(
        p,
        g.home.path().join(".cuttle").join("master.key")
    );
}

#[cfg(unix)]
#[test]
fn write_master_key_file_writes_key_with_0600_mode() {
    let _lock = KEY_ENV_LOCK.lock().unwrap();
    let _g = KeyEnvGuard::new();
    let path = master_key_file_path();
    write_master_key_file(&path, "sk-cuttle-fresh").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "sk-cuttle-fresh");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // re-rotate over an existing file keeps 0600
    write_master_key_file(&path, "sk-cuttle-fresh-2").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "sk-cuttle-fresh-2");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn migrated_mixed_cluster_keeps_local_choices_and_has_a_backup() {
    let dir=TempDir::new().unwrap();
    let path=dir.path().join("cluster.yaml");
    let mut yaml:Value=serde_yaml_ng::from_str(VALID_V2).unwrap();
    yaml["models"]["remote"]=serde_yaml_ng::from_str("cloud: true\ncloud_params: {model: paid}").unwrap();
    yaml["routing"]["tiers"]["extreme"]=serde_yaml_ng::from_str("[remote]").unwrap();
    yaml["gateway"]["local_only"]=false.into();
    yaml["routing"]["pools"]["fast"]["models"]=serde_yaml_ng::from_str("[remote]").unwrap();
    let original=serde_yaml_ng::to_string(&yaml).unwrap();
    std::fs::write(&path,&original).unwrap();
    cuttle::migration::migrate_local(&path).unwrap();
    let site=load_and_validate(&path).unwrap();
    assert_eq!(site.raw["routing"]["tiers"]["extreme"][0],"glm-4.7-flash");
    assert_eq!(site.raw["routing"]["pools"]["fast"]["models"][0],"glm-4.7-flash");
    assert!(site.raw["models"].get("remote").is_none());
    assert!(std::fs::read_dir(dir.path()).unwrap().flatten().any(|f|std::fs::read_to_string(f.path()).unwrap_or_default()==original));
    cuttle::migration::migrate_local(&path).unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().flatten().filter(|f|f.file_name().to_string_lossy().contains(".bak.")).count(),1);
}
#[test]
fn hosted_inference_endpoints_are_invalid() {
    for local in ["http://127.0.0.1:8010/v1","http://127.0.0.1:8000/v1"] {
        let text=VALID_V2.replace(local,"https://provider.example/v1");
        let site=Site::from_value("test",serde_yaml_ng::from_str(&text).unwrap()).unwrap();
        assert!(!validate_site(&site).is_empty());
    }
}
