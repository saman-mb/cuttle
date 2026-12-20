use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

fn run(home: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .args(args)
        .current_dir(home.path())
        .env("HOME", home.path())
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("HERMES_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("CUTTLE_CLUSTER")
        .env_remove("LITELLM_MASTER_KEY")
        .env_remove("MASTER_KEY")
        .env("CUTTLE_NO_AUTO_INSTALL", "1")
        .output()
        .unwrap()
}

fn success(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn fixture(home: &TempDir) -> std::path::PathBuf {
    let path = home.path().join("cluster.yaml");
    fs::copy("examples/ollama-only/cluster.yaml", &path).unwrap();
    path
}

#[test]
fn remember_unconnected_machine_without_needing_a_running_coordinator() {
    let home = TempDir::new().unwrap();
    let cmd = [
        "node",
        "plan",
        "game-pc",
        "--hardware",
        "RTX 4090, 24 GB",
        "--mac",
        "02:00:00:00:00:01",
    ];
    success(run(&home, &cmd));
    success(run(&home, &cmd));
    assert!(!home.path().join(".cuttle/cluster.yaml").exists());
    let list = success(run(&home, &["node", "ls"]));
    assert_eq!(list.matches("game-pc").count(), 1);
    assert!(
        list.contains("RTX 4090") && list.contains("awaiting"),
        "{list}"
    );
    assert!(!run(&home, &["node", "plan", "bad name"]).status.success());
    assert!(!run(&home, &["node", "plan", "bad", "--mac", "bogus"])
        .status
        .success());
    assert!(!run(&home, &["node", "wake", "unknown"]).status.success());
    success(run(&home, &["node", "forget", "game-pc"]));
    assert!(!success(run(&home, &["node", "ls"])).contains("game-pc"));
}

#[test]
fn planned_hardware_never_counts_as_live_capacity_or_gets_a_stale_code() {
    let home = TempDir::new().unwrap();
    let path = fixture(&home);
    let original = fs::read(&path).unwrap();
    success(run(
        &home,
        &["node", "plan", "game-pc", "--hardware", "24 GB VRAM"],
    ));
    let dry = success(run(&home, &["setup", "--dry-run", "--json"]));
    let result: serde_json::Value = serde_json::from_str(&dry).unwrap();
    assert_eq!(result["devices"][0]["state"], "awaiting pairing");
    assert_eq!(result["hosts"], 1);
    assert_eq!(result["ready"], false);
    assert!(!home.path().join(".cuttle/join-tokens.json").exists());
    let first = success(run(&home, &["node", "add", "--name", "game-pc"]));
    let second = success(run(&home, &["node", "add", "--name", "game-pc"]));
    assert!(first.contains("--name game-pc") && first.contains("cuttle join"));
    assert_ne!(first, second);
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn tier_placeholder_is_never_counted_as_a_working_model() {
    let home = TempDir::new().unwrap();
    let path = fixture(&home);
    let orig = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        orig.replace("qwen4-coder", "replace-me")
            .replace("llama3.2", "nomic-embed-text"),
    )
    .unwrap();
    let out = run(
        &home,
        &["setup", "--dry-run", "--json", "--use-case", "coding"],
    );
    let json: serde_json::Value = serde_json::from_str(&success(out)).unwrap();
    assert_eq!(json["ready"], false);
    assert!(json["download"].is_string(), "{json}");
}

#[test]
fn cloud_init_preview_creates_no_files() {
    let home = TempDir::new().unwrap();
    assert!(!run(&home, &["up","--init","--dry-run","--cloud"]).status.success());
    assert!(!home.path().join(".cuttle/cluster.yaml").exists());
}

#[test]
fn locked_plan_updates_keep_recent_recovery_points() {
    let home = TempDir::new().unwrap();
    let path = fixture(&home);
    for n in 0..7 {
        let before = fs::read(&path).unwrap();
        let change =
            cuttle::cluster_edit::set_policy_value(&path, "idle_minutes", (10 + n).into()).unwrap();
        assert_eq!(fs::read(change.backup.unwrap()).unwrap(), before);
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
}

#[test]
fn only_explicit_worker_downloads_are_queued_and_can_be_cancelled() {
    let home = TempDir::new().unwrap();
    let path = fixture(&home);
    let original = fs::read(&path).unwrap();
    for invalid in [
        "../../bad",
        "--flag",
        "two tags",
        "nomic-embed-text",
        "http://server/thing",
    ] {
        assert!(!run(&home, &["node", "plan", "spare", "--ollama", invalid])
            .status
            .success());
    }
    success(run(
        &home,
        &["node", "plan", "spare", "--ollama", "tiny:1b"],
    ));
    let list = success(run(&home, &["node", "ls"]));
    assert!(
        list.contains("tiny:1b") && list.contains("awaiting pairing"),
        "{list}"
    );
    success(run(&home, &["node", "forget", "spare"]));
    assert!(!success(run(&home, &["node", "ls"])).contains("tiny:1b"));
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn verify_requires_real_router_headers_and_generated_text() {
    use std::io::{Read, Write};
    for (header, reply, success) in [
        (
            "x-served-model: test-model\r\nx-cuttle-host: game-pc\r\n",
            "OK",
            true,
        ),
        ("", "OK", false),
        ("x-served-model: test-model\r\n", "", false),
    ] {
        let home = TempDir::new().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let path = fixture(&home);
        let yaml = fs::read_to_string(&path)
            .unwrap()
            .replace("port: 4000", &format!("port: {port}"));
        fs::write(&path, yaml).unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"}") {
                let mut buf = [0u8; 1024];
                let n = conn.read(&mut buf).unwrap();
                assert_ne!(n, 0);
                request.extend_from_slice(&buf[..n]);
            }
            let req = String::from_utf8(request).unwrap();
            assert!(
                req.contains("POST /v1/chat/completions") && req.contains("\"model\":\"auto\"")
            );
            let body = serde_json::json!({"choices":[{"message":{"content":reply}}]}).to_string();
            write!(conn,"HTTP/1.1 200 OK\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
        });
        let out = run(&home, &["verify", "--json"]);
        assert_eq!(out.status.success(), success, "{out:?}");
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["ready"], success);
        if success {
            assert_eq!(value["host"], "game-pc");
        }
        server.join().unwrap();
    }
}

#[test]
fn clean_home_has_a_setup_skill_and_a_matching_install_prompt() {
    let home = TempDir::new().unwrap();
    success(run(&home, &["skills", "install"]));
    let skill =
        fs::read_to_string(home.path().join(".agents/skills/cuttle-setup/SKILL.md")).unwrap();
    for text in [&*skill, cuttle::skills::INSTALL_PROMPT] {
        for phrase in [
            "cuttle setup --dry-run",
            "cuttle node plan",
            "cuttle node add --name",
            "cuttle verify",
            "cuttle connect",
        ] {
            assert!(text.contains(phrase), "missing {phrase}");
        }
    }
}

#[test]
fn connect_preview_does_not_create_client_settings() {
    let home = TempDir::new().unwrap();
    fixture(&home);
    // Simulate an installed client even on builders with no client binary.
    fs::create_dir(home.path().join(".codex")).unwrap();
    success(run(&home, &["connect", "codex", "--dry-run"]));
    assert!(!home.path().join(".codex/config.toml").exists());
}

#[test]
fn starter_ignores_embedding_assets_and_keeps_room_on_small_hosts() {
    use cuttle::probe::*;
    let mut info = ProbeInfo {
        os: "linux".into(),
        chip: "CPU".into(),
        memory_gb: 8.,
        backends: vec![("ollama".into(), "http://127.0.0.1:11434".into())],
        models: Default::default(),
    };
    info.models.insert(
        "ollama".into(),
        ["nomic-embed-text", "huge", "small"]
            .into_iter()
            .map(|name| ProbedModel {
                id: name.into(),
                size_gb: Some(if name == "huge" { 15. } else { 1. }),
            })
            .collect(),
    );
    let raw = starter_site(&info, false);
    assert_eq!(raw["models"].as_object().unwrap().len(), 1);
    assert!(raw["models"]["small"].is_object());
    assert_eq!(raw["routing"]["policy"]["headroom_gb"].as_f64(), Some(2.0));
}

#[test]
fn client_settings_use_the_coordinators_generated_key() {
    let home = TempDir::new().unwrap();
    fixture(&home);
    fs::create_dir_all(home.path().join(".cuttle")).unwrap();
    fs::create_dir_all(home.path().join(".codex")).unwrap();
    fs::write(
        home.path().join(".cuttle/master.key"),
        "sk-issued-for-this-user",
    )
    .unwrap();
    let out = success(run(&home, &["harness", "install", "codex"]));
    assert!(!out.contains("sk-issued-for-this-user"));
    let content = fs::read_to_string(home.path().join(".codex/config.toml")).unwrap();
    assert!(content.contains("sk-issued-for-this-user"));
}

#[test]
fn sleeping_worker_is_not_a_serving_target_even_if_it_already_has_a_model() {
    let home = TempDir::new().unwrap();
    let path = fixture(&home);
    let yaml = fs::read_to_string(&path).unwrap().replace(
        "    os: macos",
        "    agent_url: http://127.0.0.1:1\n    os: macos",
    );
    assert!(yaml.contains("agent_url:"));
    fs::write(&path, &yaml).unwrap();
    let result = run(
        &home,
        &["setup", "--host", "primary", "--dry-run", "--json"],
    );
    let value: serde_json::Value = serde_json::from_str(&success(result)).unwrap();
    assert_eq!(value["waiting"], "unreachable");
    assert_eq!(value["ready"], false);
    assert!(value["download"].is_null());
    assert_eq!(fs::read_to_string(&path).unwrap(), yaml);
}

#[test]
fn setup_defers_a_specific_model_for_a_planned_host() {
    let home = TempDir::new().unwrap();
    let path = fixture(&home);
    let yaml = fs::read(&path).unwrap();
    success(run(&home, &["node", "plan", "spare"]));
    let out = success(run(
        &home,
        &[
            "setup",
            "--host",
            "spare",
            "--model",
            "ollama:tiny:1b",
            "--yes",
        ],
    ));
    assert!(out.contains("Queued") && !out.contains("Verified"), "{out}");
    assert_eq!(fs::read(&path).unwrap(), yaml);
    assert!(success(run(&home, &["node", "ls"])).contains("tiny:1b"));
}

#[test]
fn skill_install_and_prompt_scope_workers_to_the_supported_client() {
    for args in [&["skills", "install"][..], &["install-prompt"][..]] {
        let home = TempDir::new().unwrap();
        let root = home.path();
        for client in [".pi/agent", ".codex", ".config/opencode", ".claude"] {
            fs::create_dir_all(root.join(client).join("skills")).unwrap();
        }
        success(run(&home, args));
        for name in ["cuttle-admin", "cuttle-setup", "cuttle-troubleshoot", "cuttle-benchmark"] {
            let file = format!("skills/{name}/SKILL.md");
            assert!(root.join(".agents").join(&file).is_file());
            assert!(root.join(".claude").join(&file).is_file());
            for client in [".pi/agent", ".codex", ".config/opencode"] {
                assert!(!root.join(client).join(&file).exists(), "{client}/{file}");
            }
        }
        assert!(root.join(".pi/agent/skills/cuttle-swarm/SKILL.md").is_file());
        for dir in [".agents", ".claude", ".config/opencode", ".codex"] {
            assert!(!root.join(dir).join("skills/cuttle-swarm/SKILL.md").exists());
        }
    }
}

#[test]
fn explicit_skill_destination_is_still_exclusive() {
    let home = TempDir::new().unwrap();
    let dest = home.path().join("custom");
    success(run(&home, &["skills", "install", "--dest", dest.to_str().unwrap()]));
    assert!(dest.join("cuttle-swarm/SKILL.md").is_file());
    assert!(!home.path().join(".agents/skills").exists());
}

#[test]
fn swarm_readiness_is_scoped_and_invalidates_on_change_or_failure() {
    let home = TempDir::new().unwrap();
    let site = fixture(&home);
    let settings = home.path().join(".pi/agent/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, "{}").unwrap();
    let invoke = |action: &str, access: &str, pool: &str, token: &str| {
        let mut args = vec!["harness", "readiness", action, "--client", "pi", "--identity",
            "client-1-extension-2", "--pool", pool, "--access", access, "--site", site.to_str().unwrap()];
        if !token.is_empty() {
            args.extend(["--token", token]);
        }
        run(&home, &args)
    };
    let pool = "pool/local-worker-speed";
    let check = |access, pool| -> serde_json::Value {
        serde_json::from_str(&success(invoke("check", access, pool, ""))).unwrap()
    };
    let initial = check("read", pool);
    assert_eq!(initial["cached"], false);
    let token = initial["token"].as_str().unwrap();
    success(invoke("record", "read", pool, token));
    assert_eq!(check("read", pool)["cached"], true);
    assert_eq!(check("write", pool)["cached"], false);
    assert_eq!(check("read", "pool/local-worker-intelligence")["cached"], false);
    let write = check("write", pool);
    success(invoke("record", "write", pool, write["token"].as_str().unwrap()));
    assert_eq!(check("write", pool)["cached"], true);
    fs::write(&settings, r#"{"changed":true}"#).unwrap();
    assert_eq!(check("write", pool)["cached"], false);
    assert!(!invoke("record", "read", pool, token).status.success());
    let changed = check("write", pool);
    success(invoke("record", "write", pool, changed["token"].as_str().unwrap()));
    assert_eq!(check("read", pool)["cached"], true);
    let private = home.path().join(".pi/agent/skills/cuttle-swarm/references/worker-brief.md");
    fs::create_dir_all(private.parent().unwrap()).unwrap();
    fs::write(private, "changed instructions").unwrap();
    assert_eq!(check("read", pool)["cached"], false);
    let revised = check("write", pool);
    success(invoke("record", "write", pool, revised["token"].as_str().unwrap()));
    assert_eq!(check("write", pool)["cached"], true);
    success(invoke("invalidate", "read", pool, ""));
    assert_eq!(check("read", pool)["cached"], false);
    assert_eq!(check("write", pool)["cached"], false);
}
