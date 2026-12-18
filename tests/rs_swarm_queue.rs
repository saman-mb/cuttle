use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
};
fn step(home: &std::path::Path, action: &str, data: Value) -> Result<Value, String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cuttle"))
        .args(["swarm", action, "--run", "abc"])
        .env("HOME", home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(data.to_string().as_bytes());
    let out = child.wait_with_output().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(serde_json::from_slice(&out.stdout).unwrap())
}
#[test]
fn inspect_reports_assignment_and_current_attempt_times_only() {
    let temp = tempfile::tempdir().unwrap();
    let run = |a, d| step(temp.path(), a, d).unwrap();
    let inspect = || run("inspect", json!({}))["tasks"][0].clone();
    run(
        "start",
        json!({"pool":"pool/local-worker","slots":1,"tasks":[
            {"id":"a","title":"Check imports","objective":"Find unused imports.",
             "task":"Read the source tree and list unused imports.","cwd":"."}
        ]}),
    );
    run("claim", json!({"id":"a"}));
    assert!(inspect().get("started_ms").is_none());
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    run("started", json!({"id":"a","worker":"w"}));
    let running = inspect();
    assert_eq!(running["title"], "Check imports");
    assert_eq!(running["objective"], "Find unused imports.");
    let started = running["started_ms"].as_u64().unwrap();
    assert!(started >= before);
    assert!(running.get("ended_ms").is_none());
    let status = run("status", json!({}));
    assert_eq!(
        status["tasks"][0],
        json!({"id":"a","state":"running","worker":"w","attempts":1})
    );

    run("ended", json!({"worker":"w","success":false}));
    let failed = inspect();
    assert_eq!(failed["started_ms"], started);
    assert!(failed["ended_ms"].as_u64().unwrap() >= started);
    run("retry", json!({"id":"a","evidence":"interrupted"}));
    let queued = inspect();
    assert!(queued.get("started_ms").is_none() && queued.get("ended_ms").is_none());
    assert_eq!(queued["title"], running["title"]);
}

#[test]
fn restarted_queue_recovers_one_worker_without_blocking_others() {
    let temp = tempfile::tempdir().unwrap();
    let run = |a, d| step(temp.path(), a, d).unwrap();
    for name in ["a", "b", "c"] {
        std::fs::create_dir(temp.path().join(name)).unwrap();
    }
    let initial = json!({"pool":"pool/local-worker-speed","slots":2,"tasks":[
 {"id":"a","task":"write A","cwd":"a"},{"id":"b","task":"write B","cwd":"b"},{"id":"c","task":"verify","cwd":"c","after":["a"]}]});
    run("start", initial.clone());
    assert!(step(temp.path(), "start", initial).is_err());
    assert!(step(temp.path(), "claim", json!({"id":"c"})).is_err());
    run("claim", json!({"id":"a"}));
    run("started", json!({"id":"a","worker":"1"}));
    assert!(step(temp.path(), "claim", json!({"id":"a"})).is_err());
    assert!(step(temp.path(), "retry", json!({"id":"a"})).is_err());
    let x = run("ended", json!({"worker":"1","success":false}));
    assert_eq!(x["ready"], json!(["b"]));
    assert_eq!(x["complete"], false);
    run("retry", json!({"id":"a","evidence":"partial captured"}));
    run("claim", json!({"id":"a"}));
    run("started", json!({"id":"a","worker":"2"}));
    run("ended", json!({"worker":"1","success":false}));
    assert!(run("inspect", json!({}))["tasks"][0]
        .get("ended_ms")
        .is_none());
    assert!(step(temp.path(), "verify", json!({"id":"a","evidence":"x"})).is_err());
    run("ended", json!({"worker":"2","success":true}));
    let finished = &run("inspect", json!({}))["tasks"][0];
    assert!(finished.get("title").is_none() && finished.get("objective").is_none());
    assert!(finished["ended_ms"].is_u64());
    let x = run(
        "verify",
        json!({"id":"a","evidence":"diff and tests passed"}),
    );
    assert_eq!(x["ready"], json!(["b", "c"]));
    assert_eq!(run("pause", json!({}))["ready"], json!([]));
    assert_eq!(run("resume", json!({}))["ready"], json!(["b", "c"]));
    assert_eq!(run("status", json!({}))["complete"], false);
}

#[test]
fn excludes_alias_writers_and_refuses_untrusted_or_ambiguous_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let run = |a, d| step(temp.path(), a, d);
    let mut spec = json!({"pool":"remote","slots":2,"tasks":[
        {"id":"one","task":"edit","cwd":"."},{"id":"two","task":"edit","cwd":"./."}]});
    assert!(run("start", spec.clone()).is_err());
    spec["pool"] = json!("pool/local-worker");
    run("start", spec).unwrap();
    let launching = run("claim", json!({"id":"one"})).unwrap();
    assert_eq!(launching["ready"], json!([]));
    assert!(run("retry", json!({"id":"one","evidence":"no acknowledgement"})).is_err());
    assert!(run("block", json!({"id":"one","evidence":"unknown owner"})).is_err());
    run("started", json!({"id":"one","worker":"w1"})).unwrap();
    assert!(run("claim", json!({"id":"two"})).is_err());
    run("ended", json!({"worker":"w1","success":true})).unwrap();
    assert!(run("verify", json!({"id":"one","evidence":""})).is_err());
    let result = run("verify", json!({"id":"one","evidence":"test passed"})).unwrap();
    assert_eq!(result["ready"], json!(["two"]));
}
