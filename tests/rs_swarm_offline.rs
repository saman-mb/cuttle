use serde_json::Value;
use std::process::Command;

fn run(args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .arg("harness")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn recovery_never_duplicates_running_work_or_retries_twice() {
    for (event, attempt, action) in [
        ("progress", "1", "continue"),
        ("stalled", "1", "steer"),
        ("unresponsive", "1", "cancel-and-confirm"),
        ("partial", "1", "resume"),
        ("no-edit", "1", "retry"),
        ("partial", "2", "escalate"),
        ("no-edit", "2", "escalate"),
        ("blocked", "1", "escalate"),
        ("verified", "1", "integrate"),
    ] {
        let result = run(&["recover", event, "--attempt", attempt]);
        assert_eq!(result["action"], action);
    }
}

#[test]
fn adapters_preserve_both_pool_ids_and_never_set_a_parent_model() {
    for client in ["pi", "opencode", "copilot", "droid"] {
        for pool in ["pool/local-worker-speed", "pool/local-worker-intelligence", "pool/local-worker-swarm"] {
            let plan = run(&["worker-plan", client, "--pool", pool]);
            assert_eq!(plan["pool"], pool);
            assert!(plan.get("defaultModel").is_none());
            assert!(!plan["verified"].as_bool().unwrap());
            match client {
                "pi" => assert_eq!(plan["launch"]["model"], format!("gateway/{pool}")),
                "opencode" => assert_eq!(plan["agent"]["model"], format!("litellm/{pool}")),
                "copilot" => {
                    assert_eq!(plan["agent"]["model"], format!("cuttle/{pool}"));
                    assert_eq!(plan["agent"]["model-policy"], "required");
                }
                _ => {
                    assert_eq!(plan["customModel"]["model"], pool);
                    assert!(plan.get("agent").is_none());
                }
            }
        }
    }
}

#[test]
fn unsupported_worker_plans_fail_closed() {
    for args in [
        vec!["pi", "--pool", "auto"],
        vec![
            "droid",
            "--pool",
            "pool/local-worker-speed",
            "--custom-id",
            "inherit",
        ],
        vec![
            "copilot",
            "--pool",
            "pool/local-worker",
            "--custom-id",
            "custom:Other",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_cuttle"))
            .args(["harness", "worker-plan"])
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn droid_requires_explicit_registration_and_recovery_ships() {
    let plan = run(&[
        "worker-plan",
        "droid",
        "--pool",
        "pool/local-worker-speed",
        "--custom-id",
        "custom:Local-0",
    ]);
    assert_eq!(plan["agent"]["model"], "custom:Local-0");
    assert!(cuttle::assets::SkillsAssets::get("cuttle-swarm/references/recovery.md").is_some());
}
