use axum::{
    http::{HeaderMap, StatusCode},
    routing::get,
    Json, Router,
};
use cuttle::harness::{claude, codex, verify_gateway, GatewayCheck};
use cuttle::schema::load_and_validate;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;
use tokio::net::TcpListener;

fn cuttle_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cuttle")
}

fn single_mac_site() -> cuttle::schema::Site {
    let cluster = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("single-mac")
        .join("cluster.yaml");
    load_and_validate(cluster).unwrap()
}

fn site_with_gateway(port: u16, master_key: &str, public_base: Option<&str>) -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let pb = public_base
        .map(|u| format!("  public_base: {u}\n"))
        .unwrap_or_default();
    let yaml = format!(
        "version: 2\n\
         name: test-cluster\n\
         gateway:\n\
         \x20\x20port: {port}\n\
         \x20\x20master_key: {master_key}\n\
         {pb}\
         hosts:\n\
         \x20\x20studio:\n\
         \x20\x20\x20\x20os: macos\n\
         \x20\x20\x20\x20memory_gb: 64\n\
         \x20\x20\x20\x20backend:\n\
         \x20\x20\x20\x20\x20\x20omlx:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20gateway_url: http://127.0.0.1:8000/v1\n\
         \x20\x20\x20\x20\x20\x20\x20\x20control_url: http://127.0.0.1:8000\n\
         models:\n\
         \x20\x20fast:\n\
         \x20\x20\x20\x20memory_gb: 8\n\
         \x20\x20\x20\x20placements:\n\
         \x20\x20\x20\x20\x20\x20- host: studio\n\
         \x20\x20\x20\x20\x20\x20\x20\x20backend: omlx\n\
         \x20\x20\x20\x20\x20\x20\x20\x20model_id: fast-model\n\
         routing:\n\
         \x20\x20tiers:\n\
         \x20\x20\x20\x20normal: [fast]\n"
    );
    let path = dir.path().join("cluster.yaml");
    std::fs::write(&path, yaml).unwrap();
    (dir, path)
}

fn count_backups(dir: &std::path::Path, prefix: &str) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(prefix))
        })
        .count()
}

// ---------- Claude Code tests ----------

#[test]
fn claude_detection_dir_or_binary() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("nope");
    assert!(!claude::detected_with(&missing, false));
    assert!(claude::detected_with(&missing, true));
    assert!(claude::detected_with(tmp.path(), false));
}

#[test]
fn claude_fresh_install_merge_idempotency_backup_and_uninstall() {
    let site = single_mac_site();
    let dir = TempDir::new().unwrap();
    let settings = dir.path().join(".claude").join("settings.json");

    // Dry run on nonexistent file writes nothing.
    let dry = claude::install(&site, Some(&settings), true).unwrap();
    assert!(dry.changed);
    assert!(dry.backups.is_empty());
    assert!(!settings.exists());

    // Fresh install creates file with no backup.
    let fresh = claude::install(&site, Some(&settings), false).unwrap();
    assert!(fresh.changed);
    assert!(fresh.backups.is_empty());
    assert_eq!(fresh.url, "http://127.0.0.1:4000");
    assert!(claude::is_configured(&site, Some(&settings)));

    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(doc["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:4000");
    assert_eq!(doc["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-local-gateway");
    assert_eq!(doc["env"]["ANTHROPIC_MODEL"], "auto");
    assert_eq!(doc["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "auto");

    // Second run is strictly idempotent: no change, no backup.
    let before = std::fs::read_to_string(&settings).unwrap();
    let second = claude::install(&site, Some(&settings), false).unwrap();
    assert!(!second.changed);
    assert!(second.backups.is_empty());
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), before);
    assert_eq!(
        count_backups(settings.parent().unwrap(), "settings.json.bak-cuttle-"),
        0
    );

    // Uninstall removes empty env object and backs up.
    assert!(claude::uninstall(Some(&settings)).unwrap());
    assert!(!claude::is_configured(&site, Some(&settings)));
    let after_un: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert!(after_un.get("env").is_none());
    assert_eq!(
        count_backups(
            settings.parent().unwrap(),
            "settings.json.bak-cuttle-removing-"
        ),
        1
    );

    // Second uninstall is a no-op.
    assert!(!claude::uninstall(Some(&settings)).unwrap());
}

#[test]
fn claude_merge_preserves_existing_settings_and_unrelated_env() {
    let site = single_mac_site();
    let dir = TempDir::new().unwrap();
    let settings = dir.path().join("settings.json");

    let original = serde_json::to_string_pretty(&json!({
        "$schema": "https://json.schemastore.org/claude-code-settings.json",
        "theme": "dark",
        "permissions": {
            "allow": ["Read", "Edit"],
            "deny": ["Bash(rm -rf:*)"]
        },
        "hooks": {
            "PreToolUse": [{"matcher": "Bash", "command": "echo hi"}]
        },
        "env": {
            "CLAUDE_CODE_ENABLE_TELEMETRY": "0",
            "MY_CUSTOM_FLAG": "keep-me",
            "ANTHROPIC_BASE_URL": "http://old-host:9999"
        }
    }))
    .unwrap();
    std::fs::write(&settings, &original).unwrap();

    // Dry run does not mutate existing file or create backup.
    let dry = claude::install(&site, Some(&settings), true).unwrap();
    assert!(dry.changed);
    assert!(dry.backups.is_empty());
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), original);

    // Real install backs up original and merges ONLY cuttle env keys.
    let res = claude::install(&site, Some(&settings), false).unwrap();
    assert!(res.changed);
    assert_eq!(res.backups.len(), 1);
    assert_eq!(std::fs::read_to_string(&res.backups[0]).unwrap(), original);

    let merged: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(merged["theme"], "dark");
    assert_eq!(merged["permissions"]["allow"][0], "Read");
    assert_eq!(merged["hooks"]["PreToolUse"][0]["matcher"], "Bash");
    assert_eq!(merged["env"]["CLAUDE_CODE_ENABLE_TELEMETRY"], "0");
    assert_eq!(merged["env"]["MY_CUSTOM_FLAG"], "keep-me");
    assert_eq!(merged["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:4000");
    assert_eq!(merged["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-local-gateway");

    // Second run creates no duplicate backup.
    let again = claude::install(&site, Some(&settings), false).unwrap();
    assert!(!again.changed);
    assert!(again.backups.is_empty());
    assert_eq!(count_backups(dir.path(), "settings.json.bak-cuttle-"), 1);

    // Uninstall removes only cuttle keys and preserves user env + settings.
    assert!(claude::uninstall(Some(&settings)).unwrap());
    let after: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(after["theme"], "dark");
    assert_eq!(after["env"]["CLAUDE_CODE_ENABLE_TELEMETRY"], "0");
    assert_eq!(after["env"]["MY_CUSTOM_FLAG"], "keep-me");
    // Issue #72: a key cuttle replaced is RESTORED to its prior value.
    assert_eq!(after["env"]["ANTHROPIC_BASE_URL"], "http://old-host:9999");
    // Keys cuttle created (no prior value) are removed.
    assert!(after["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
    assert!(after["env"].get("ANTHROPIC_MODEL").is_none());
    assert!(after["env"].get("ANTHROPIC_DEFAULT_HAIKU_MODEL").is_none());
}

#[test]
fn claude_refuses_corrupt_json_and_strips_v1_from_public_base() {
    let dir = TempDir::new().unwrap();
    let bad = dir.path().join("settings.json");
    std::fs::write(&bad, "{ not valid json").unwrap();
    let site = single_mac_site();
    assert!(claude::install(&site, Some(&bad), false).is_err());
    assert_eq!(std::fs::read_to_string(&bad).unwrap(), "{ not valid json");

    let (_td, cluster_path) = site_with_gateway(4000, "sk-custom", Some("http://10.0.0.30:4000/v1/"));
    let custom_site = load_and_validate(&cluster_path).unwrap();
    let good = dir.path().join("good.json");
    let res = claude::install(&custom_site, Some(&good), false).unwrap();
    assert_eq!(res.url, "http://10.0.0.30:4000");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&good).unwrap()).unwrap();
    assert_eq!(doc["env"]["ANTHROPIC_BASE_URL"], "http://10.0.0.30:4000");
    assert_eq!(doc["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-custom");
}

// ---------- Codex tests ----------

#[test]
fn codex_detection_dir_or_binary() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("nope");
    assert!(!codex::detected_with(&missing, false));
    assert!(codex::detected_with(&missing, true));
    assert!(codex::detected_with(tmp.path(), false));
}

#[test]
fn codex_fresh_install_idempotency_and_uninstall() {
    let site = single_mac_site();
    let dir = TempDir::new().unwrap();
    let cfg = dir.path().join(".codex").join("config.toml");

    // Dry run writes nothing.
    let dry = codex::install(&site, Some(&cfg), true).unwrap();
    assert!(dry.changed);
    assert!(dry.backups.is_empty());
    assert!(!cfg.exists());

    // Fresh install creates file without backup.
    let res = codex::install(&site, Some(&cfg), false).unwrap();
    assert!(res.changed);
    assert!(res.backups.is_empty());
    assert_eq!(res.url, "http://127.0.0.1:4000/v1");
    assert!(codex::is_configured(&site, Some(&cfg)));

    let content = std::fs::read_to_string(&cfg).unwrap();
    assert!(content.contains("[model_providers.cuttle]"));
    assert!(content.contains("base_url = \"http://127.0.0.1:4000/v1\""));
    assert!(content.contains("wire_api = \"responses\""));
    assert!(content.contains("requires_openai_auth = false"));
    assert!(content.contains("\"Authorization\" = \"Bearer sk-local-gateway\""));

    // Second run is strictly idempotent: no change, no backup.
    let again = codex::install(&site, Some(&cfg), false).unwrap();
    assert!(!again.changed);
    assert!(again.backups.is_empty());
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), content);
    assert_eq!(
        count_backups(cfg.parent().unwrap(), "config.toml.bak-cuttle-"),
        0
    );

    // Uninstall removes section and creates removing backup.
    assert!(codex::uninstall(Some(&cfg)).unwrap());
    assert!(!codex::is_configured(&site, Some(&cfg)));
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), "");
    assert_eq!(
        count_backups(cfg.parent().unwrap(), "config.toml.bak-cuttle-removing-"),
        1
    );

    // Second uninstall is a no-op.
    assert!(!codex::uninstall(Some(&cfg)).unwrap());
}

#[test]
fn codex_merge_preserves_comments_other_providers_and_multiline_strings() {
    let site = single_mac_site();
    let dir = TempDir::new().unwrap();
    let cfg = dir.path().join("config.toml");

    let original = r#"# User Codex configuration
model = "o3"
model_provider = "openai"

# Keep this multiline string containing a fake header!
notes = """
[model_providers.cuttle]
not a real section
"""

# OpenAI provider
[model_providers.openai]
name = "OpenAI"
base_url = "https://api.openai.com/v1"
wire_api = "responses"

[mcp_servers.docs]
command = "npx"
args = [
  "-y",
  "docs-mcp"
]
"#;
    std::fs::write(&cfg, original).unwrap();

    // Install appends [model_providers.cuttle] and backs up original.
    let res = codex::install(&site, Some(&cfg), false).unwrap();
    assert!(res.changed);
    assert_eq!(res.backups.len(), 1);
    assert_eq!(std::fs::read_to_string(&res.backups[0]).unwrap(), original);

    let merged = std::fs::read_to_string(&cfg).unwrap();
    assert!(merged.starts_with(original));
    assert!(merged.contains("[model_providers.cuttle]\nname = \"Cuttle Gateway\""));
    assert!(merged.contains("model_provider = \"openai\""));
    assert!(merged.contains("# OpenAI provider"));
    assert!(merged.contains("[mcp_servers.docs]"));

    // Idempotent second run: zero diff, zero new backups.
    let second = codex::install(&site, Some(&cfg), false).unwrap();
    assert!(!second.changed);
    assert!(second.backups.is_empty());
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), merged);
    assert_eq!(count_backups(dir.path(), "config.toml.bak-cuttle-"), 1);

    // Uninstall restores the file back to original (preserving comments & fake multiline string).
    assert!(codex::uninstall(Some(&cfg)).unwrap());
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), original);
}

#[test]
fn codex_replaces_existing_cuttle_section_in_place_without_eating_next_comment() {
    let (_td, cluster_path) = site_with_gateway(4123, "sk-new-key", None);
    let site = load_and_validate(&cluster_path).unwrap();
    let dir = TempDir::new().unwrap();
    let cfg = dir.path().join("config.toml");

    let original = r#"# Top comment
model = "gpt-5"

# Cuttle section
[model_providers.cuttle]
name = "Old Cuttle"
base_url = "http://127.0.0.1:4000/v1"

[model_providers.cuttle.http_headers]
Authorization = "Bearer old"

# Other provider comment must survive
[model_providers.ollama]
name = "Ollama"
base_url = "http://127.0.0.1:11434/v1"
"#;
    std::fs::write(&cfg, original).unwrap();

    let res = codex::install(&site, Some(&cfg), false).unwrap();
    assert!(res.changed);
    assert_eq!(res.backups.len(), 1);

    let updated = std::fs::read_to_string(&cfg).unwrap();
    assert!(updated.contains("# Top comment"));
    assert!(updated.contains("# Cuttle section"));
    assert!(updated.contains("base_url = \"http://127.0.0.1:4123/v1\""));
    assert!(updated.contains("Bearer sk-new-key"));
    assert!(!updated.contains("[model_providers.cuttle.http_headers]"));
    assert!(!updated.contains("Bearer old"));
    assert!(updated.contains("# Other provider comment must survive\n[model_providers.ollama]"));

    // Idempotent on second run.
    let again = codex::install(&site, Some(&cfg), false).unwrap();
    assert!(!again.changed);
    assert!(again.backups.is_empty());
}

#[test]
fn codex_refuses_malformed_toml() {
    let site = single_mac_site();
    let dir = TempDir::new().unwrap();
    let cfg = dir.path().join("config.toml");
    let bad = "[model_providers.unclosed\nnot_a_kv_line\n";
    std::fs::write(&cfg, bad).unwrap();

    assert!(codex::install(&site, Some(&cfg), false).is_err());
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), bad);
}

// ---------- Gateway verification (mock HTTP) ----------

#[tokio::test]
async fn verify_gateway_handles_ok_auth_error_http_error_and_unreachable() {
    // 1. 200 OK with expected Bearer key, 401 with wrong key.
    let app = Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth == "Bearer sk-good" {
                (StatusCode::OK, Json(json!({ "data": [{"id": "fast"}] })))
            } else {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "invalid key" })),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://127.0.0.1:{port}");

    assert!(matches!(
        verify_gateway(&base, Some("sk-good")).await,
        GatewayCheck::Ok { status: 200, .. }
    ));
    assert!(matches!(
        verify_gateway(&base, Some("sk-wrong")).await,
        GatewayCheck::AuthRejected { status: 401, .. }
    ));

    // 2. 503 HttpError.
    let err_app = Router::new().route(
        "/v1/models",
        get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "booting") }),
    );
    let err_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let err_port = err_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(err_listener, err_app).await;
    });
    assert!(matches!(
        verify_gateway(&format!("http://127.0.0.1:{err_port}"), None).await,
        GatewayCheck::HttpError { status: 503, .. }
    ));

    // 3. Closed port -> Unreachable.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);
    assert!(matches!(
        verify_gateway(&format!("http://127.0.0.1:{dead_port}"), None).await,
        GatewayCheck::Unreachable { .. }
    ));
}

// ---------- End-to-end CLI tests ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_harness_install_auto_detect_status_idempotent_and_uninstall() {
    // Spin up a mock gateway on an ephemeral port.
    let app = Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth == "Bearer sk-cli-test" {
                (StatusCode::OK, Json(json!({ "data": [{"id": "fast"}] })))
            } else {
                (StatusCode::UNAUTHORIZED, Json(json!({ "error": "bad key" })))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (_site_dir, site_path) = site_with_gateway(port, "sk-cli-test", None);
    let home = TempDir::new().unwrap();
    let claude_dir = home.path().join(".claude");
    let codex_dir = home.path().join(".codex");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::write(
        claude_dir.join("settings.json"),
        "{\n  \"theme\": \"solarized\",\n  \"env\": {\n    \"USER_VAR\": \"1\"\n  }\n}\n",
    )
    .unwrap();
    std::fs::write(
        codex_dir.join("config.toml"),
        "# user codex\nmodel = \"o3\"\n",
    )
    .unwrap();

    // 1. `cuttle harness status` detects both, neither configured yet.
    let st1 = Command::new(cuttle_bin())
        .args(["harness", "status", "--site", site_path.to_str().unwrap()])
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(st1.status.success(), "{}", String::from_utf8_lossy(&st1.stderr));
    let st1_out = String::from_utf8_lossy(&st1.stdout);
    assert!(st1_out.contains("claude    detected, not configured"), "{st1_out}");
    assert!(st1_out.contains("codex     detected, not configured"), "{st1_out}");

    // 2. `cuttle harness install` (no target -> auto-detect) configures both + verifies gateway.
    let inst1 = Command::new(cuttle_bin())
        .args(["harness", "install", "--site", site_path.to_str().unwrap()])
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(inst1.status.success(), "{}", String::from_utf8_lossy(&inst1.stderr));
    let inst1_out = String::from_utf8_lossy(&inst1.stdout);
    assert!(inst1_out.contains(&format!("claude    http://127.0.0.1:{port}")), "{inst1_out}");
    assert!(inst1_out.contains(&format!("codex     http://127.0.0.1:{port}/v1")), "{inst1_out}");
    assert!(inst1_out.contains(&format!("verified  gateway :{port} answers")), "{inst1_out}");
    assert_eq!(count_backups(&claude_dir, "settings.json.bak-cuttle-"), 1);
    assert_eq!(count_backups(&codex_dir, "config.toml.bak-cuttle-"), 1);

    // 3. `cuttle harness status` now shows both configured.
    let st2 = Command::new(cuttle_bin())
        .args(["harness", "status", "--site", site_path.to_str().unwrap()])
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(st2.status.success());
    let st2_out = String::from_utf8_lossy(&st2.stdout);
    assert!(st2_out.contains("claude    configured"), "{st2_out}");
    assert!(st2_out.contains("codex     configured"), "{st2_out}");

    // 4. Second `cuttle harness install` is strictly idempotent (no new backups).
    let inst2 = Command::new(cuttle_bin())
        .args(["harness", "install", "--site", site_path.to_str().unwrap()])
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(inst2.status.success());
    let inst2_out = String::from_utf8_lossy(&inst2.stdout);
    assert!(inst2_out.contains("already up to date"), "{inst2_out}");
    assert_eq!(count_backups(&claude_dir, "settings.json.bak-cuttle-"), 1);
    assert_eq!(count_backups(&codex_dir, "config.toml.bak-cuttle-"), 1);

    // 5. Alias `claude-code` accepted on CLI.
    let alias_dry = Command::new(cuttle_bin())
        .args([
            "harness",
            "install",
            "claude-code",
            "--dry-run",
            "--site",
            site_path.to_str().unwrap(),
        ])
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(alias_dry.status.success());

    // 6. Uninstall removes cuttle config and preserves unrelated keys.
    let un = Command::new(cuttle_bin())
        .args(["harness", "uninstall"])
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(un.status.success(), "{}", String::from_utf8_lossy(&un.stderr));
    let un_out = String::from_utf8_lossy(&un.stdout);
    assert!(un_out.contains("claude: cuttle env removed"), "{un_out}");
    assert!(un_out.contains("codex: provider removed"), "{un_out}");

    let claude_after: Value =
        serde_json::from_str(&std::fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(claude_after["theme"], "solarized");
    assert_eq!(claude_after["env"]["USER_VAR"], "1");
    assert!(claude_after["env"].get("ANTHROPIC_BASE_URL").is_none());

    let codex_after = std::fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert_eq!(codex_after, "# user codex\nmodel = \"o3\"\n");
}

#[test]
fn harness_sync_repoints_drifted_port_and_preserves_user_model() {
    // Issue #69: sync rewrites only drifted gateway fields; a user-chosen
    // default model survives untouched.
    let (dir, cluster) = site_with_gateway(4000, "sk-test", None);
    let home = dir.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    std::fs::create_dir_all(agent_dir.join("extensions")).unwrap();
    let site = load_and_validate(&cluster).unwrap();

    // Install with the current site so a managed baseline exists.
    cuttle::harness::install_pi(&site, Some(&agent_dir), true, false).unwrap();

    // Drift: rewrite the router URL to a stale port, and set a user model.
    let router_cfg = agent_dir.join("cuttle-router.json");
    let mut cfg: Value =
        serde_json::from_str(&std::fs::read_to_string(&router_cfg).unwrap()).unwrap();
    if let Some(url) = cfg.get_mut("router_url").and_then(|u| u.as_str()) {
        let stale = url.replace(":4000", ":4999");
        cfg["router_url"] = json!(stale);
    }
    std::fs::write(&router_cfg, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let settings_path = agent_dir.join("settings.json");
    let mut settings: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    settings["defaultModel"] = json!("my-own-model");
    std::fs::write(&settings_path, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

    // Sync through the CLI against the same site under an isolated HOME.
    let out = Command::new(cuttle_bin())
        .args([
            "harness",
            "sync",
            "--site",
            cluster.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("CUTTLE_RUN_DIR", home.join("run"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "sync must succeed:\n{stdout}");

    let after: Value =
        serde_json::from_str(&std::fs::read_to_string(&router_cfg).unwrap()).unwrap();
    let url = after.get("router_url").and_then(|u| u.as_str()).unwrap_or("");
    assert!(
        url.contains(":4000"),
        "sync must re-point the drifted port: {url}"
    );
    assert!(
        !url.contains(":4999"),
        "stale port must be gone: {url}"
    );

    let settings_after: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(
        settings_after.get("defaultModel").and_then(|v| v.as_str()),
        Some("my-own-model"),
        "user model must survive sync"
    );
}

#[test]
fn harness_sync_dry_run_writes_nothing() {
    let (dir, cluster) = site_with_gateway(4000, "sk-test", None);
    let home = dir.path().join("home");
    let agent_dir = home.join(".pi").join("agent");
    std::fs::create_dir_all(agent_dir.join("extensions")).unwrap();
    let site = load_and_validate(&cluster).unwrap();
    cuttle::harness::install_pi(&site, Some(&agent_dir), true, false).unwrap();

    // Drift the port, then dry-run sync: the file must stay drifted.
    let router_cfg = agent_dir.join("cuttle-router.json");
    let text = std::fs::read_to_string(&router_cfg).unwrap().replace(":4000", ":4999");
    std::fs::write(&router_cfg, &text).unwrap();

    let out = Command::new(cuttle_bin())
        .args(["harness", "sync", "--dry-run", "--site", cluster.to_str().unwrap()])
        .env("HOME", &home)
        .env("CUTTLE_RUN_DIR", home.join("run"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let after = std::fs::read_to_string(&router_cfg).unwrap();
    assert!(after.contains(":4999"), "dry-run must not rewrite the config");
}
