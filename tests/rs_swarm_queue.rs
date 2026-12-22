use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
};
// Lifecycle fixtures deliberately exercise the queue regardless of projected cost.
fn step(home: &std::path::Path, action: &str, mut data: Value) -> Result<Value, String> {
    if action == "start" {
        data["force_delegate"] = json!(true);
    }
    request(home, action, data)
}
fn request(home: &std::path::Path, action: &str, data: Value) -> Result<Value, String> {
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

#[test]
fn checked_swarm_uses_one_stronger_retry_and_keeps_verifier_private() {
    let tmp = tempfile::tempdir().unwrap();
    let call = |a, v| step(tmp.path(), a, v).unwrap();
    call(
        "start",
        json!({"pool":"pool/local-worker-swarm","slots":1,
        "tasks":[{"id":"a","cwd":".","task":"look up the count","kind":"extract",
        "read_only":true,"check":{"equals":"73"},"escalate_to":"pool/local-worker-intelligence"}]}),
    );
    for (i, worker) in ["first", "second"].into_iter().enumerate() {
        call("claim", json!({"id":"a"}));
        call("started", json!({"id":"a","worker":worker}));
        let state = call(
            "ended",
            json!({"worker":worker,"success":true,"output":if i==0 {"count: 73"}else{"73"}}),
        );
        if i == 0 {
            assert_eq!(state["ready"], json!(["a"]));
            assert_eq!(
                call("inspect", json!({}))["tasks"][0]["pool"],
                "pool/local-worker-intelligence"
            );
            assert!(!state.to_string().contains("count: 73"));
        } else {
            assert_eq!(state["complete"], true);
            assert_eq!(state["metrics"]["retries"], 1);
            assert_eq!(state["metrics"]["verified"], 1);
        }
    }
}

#[test]
fn swarm_rejects_unsafe_contracts_and_never_verifies_a_stale_file() {
    let tmp = tempfile::tempdir().unwrap();
    let start = |extra: Value| {
        let mut spec = json!({"id":"a","task":"edit","kind":"edit","cwd":"."});
        spec.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        step(
            tmp.path(),
            "start",
            json!({"pool":"pool/local-worker-swarm","slots":1,"tasks":[spec]}),
        )
    };
    for bad in [
        json!({"kind":"implement"}),
        json!({"kind":"extract"}),
        json!({"escalate_to":"auto"}),
        json!({"check":{"file":"../outside","sha256":"0".repeat(64)}}),
        json!({"check":{"equals":"DONE"}}),
        json!({"check":{"file":"a","sha256":"xxx"}}),
    ] {
        assert!(start(bad).is_err());
    }
    let f = tmp.path().join("a");
    std::fs::write(&f, "abc").unwrap();
    start(json!({"check":{"file":"a","sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}})).unwrap();
    for w in ["1", "2"] {
        step(tmp.path(), "claim", json!({"id":"a"})).unwrap();
        step(tmp.path(), "started", json!({"id":"a","worker":w})).unwrap();
        if w == "1" {
            std::fs::write(&f, "bad").unwrap();
        } else {
            std::fs::write(&f, "abc").unwrap();
        }
        let q = step(tmp.path(), "ended", json!({"worker":w,"success":true})).unwrap();
        assert_eq!(q["complete"], w == "2");
        if w == "1" {
            assert_eq!(q["ready"], json!([]));
            std::fs::write(&f, "abc").unwrap();
            step(
                tmp.path(),
                "retry",
                json!({"id":"a","evidence":"restored baseline"}),
            )
            .unwrap();
        }
    }
}

#[test]
fn checked_jobs_keep_ownership_and_stop_after_two_attempts() {
    let t = tempfile::tempdir().unwrap();
    std::fs::write(t.path().join("count.txt"), "0").unwrap();
    let run = |a, v| step(t.path(), a, v).unwrap();
    run(
        "start",
        json!({"pool":"pool/local-worker-swarm","slots":2,"tasks":[
        {"id":"a","kind":"extract","read_only":true,"task":"return count","cwd":".","check":{"equals":"77"}},
        {"id":"b","kind":"edit","target":"count.txt","task":"change count","cwd":".","after":["a"]}]}),
    );
    for id in ["first", "second"] {
        run("claim", json!({"id":"a"}));
        run("started", json!({"id":"a","worker":id}));
        assert!(step(t.path(), "claim", json!({"id":"b"})).is_err());
        run("ended", json!({"worker":id,"success":false}));
        run("ended", json!({"worker":id,"success":true,"output":"77"}));
    }
    let q = run("inspect", json!({}));
    assert_eq!(q["tasks"][0]["state"], "failed");
    assert_eq!(q["ready"], json!([]));
    assert!(step(t.path(), "retry", json!({"id":"a","evidence":"retry"})).is_err());
    assert!(step(t.path(), "verify", json!({"id":"a","evidence":"trust me"})).is_err());
}

#[test]
fn swarm_writes_need_one_owned_file_and_report_rescues() {
    let tmp = tempfile::tempdir().unwrap();
    let start = |extra: Value| {
        let mut job = json!({"id":"a","cwd":".","kind":"test","task":"cover a boundary"});
        job.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        step(
            tmp.path(),
            "start",
            json!({"pool":"pool/local-worker-swarm","slots":1,"tasks":[job]}),
        )
    };
    assert!(start(json!({})).is_err());
    for invalid in ["../file", "/file", ".", "", "tests/*.py"] {
        assert!(start(json!({"target":invalid})).is_err());
    }
    start(json!({"target":"test.py"})).unwrap();
    let run = |a, v| step(tmp.path(), a, v).unwrap();
    run("claim", json!({"id":"a"}));
    run("started", json!({"id":"a","worker":"w"}));
    let q = run(
        "ended",
        json!({"worker":"w","success":false,"guard":"tool_loop"}),
    );
    assert_eq!(q["metrics"]["guard_stops"], 1);
    assert_eq!(q["tasks"][0]["state"], "failed");
    assert!(step(
        tmp.path(),
        "verify",
        json!({"id":"a","evidence":"no target yet"})
    )
    .is_err());
    std::fs::write(tmp.path().join("test.py"), "assert True").unwrap();
    let q = run(
        "verify",
        json!({"id":"a","evidence":"coordinator supplied correction","rescued":true}),
    );
    assert_eq!(q["metrics"]["rescued"], 1);
    assert_eq!(q["metrics"]["first_pass"], 0);
    assert_eq!(q["metrics"]["guard_stops"], 1);
}

#[test]
fn bounded_edits_cannot_silently_invent_missing_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let start = |name: &str| {
        step(
            tmp.path(),
            "start",
            json!({
                "pool":"pool/local-worker-swarm","slots":1,
                "tasks":[{"id":"fix","cwd":".","kind":"edit","target":name,"task":"Fix the boundary"}]
            }),
        )
    };
    assert!(start("missing.py").is_err());
    std::fs::create_dir(tmp.path().join("src")).unwrap();
    assert!(start("src").is_err());
    std::fs::write(tmp.path().join("src/code.py"), "pass").unwrap();
    start("src/code.py").unwrap();
}

#[test]
fn reprofile_preserves_results_and_attempts_and_rejects_live_workers() {
    let tmp = tempfile::tempdir().unwrap();
    let run = |action, data| step(tmp.path(), action, data);
    let change = json!({"pool":"pool/local-worker-speed","slots":3});
    run(
        "start",
        json!({"pool":"pool/local-worker-swarm","slots":25,"tasks":[
            {"id":"a","kind":"audit","read_only":true,"cwd":".","task":"check A"},
            {"id":"b","kind":"audit","read_only":true,"cwd":".","task":"check B"}
        ]}),
    )
    .unwrap();
    for id in ["a", "b"] {
        run("claim", json!({"id":id})).unwrap();
        run("started", json!({"id":id,"worker":id})).unwrap();
        assert!(run("reprofile", change.clone()).is_err());
        run("ended", json!({"worker":id,"success":id=="a"})).unwrap();
    }
    run("verify", json!({"id":"a","evidence":"checked"})).unwrap();
    run("pause", json!({})).unwrap();
    let q = run("reprofile", change).unwrap();
    assert_eq!(q["slots"], 3);
    assert_eq!(q["paused"], true);
    assert_eq!(q["tasks"][0]["state"], "verified");
    assert_eq!(q["tasks"][1]["attempts"], 1);
    assert_eq!(q["tasks"][1]["state"], "failed");
    assert!(run("reprofile", json!({"pool":"invalid","slots":4})).is_err());
    run("retry", json!({"id":"b","evidence":"confirmed stopped"})).unwrap();
    assert_eq!(
        run("inspect", json!({})).unwrap()["tasks"][1]["pool"],
        "pool/local-worker-speed"
    );
}

#[test]
fn dispatch_owns_capacity_claims_and_keeps_checks_private() {
    let tmp = tempfile::tempdir().unwrap();
    let run = |a, v| step(tmp.path(), a, v).unwrap();
    let pool = "pool/local-worker-speed";
    run(
        "start",
        json!({"pool":pool,"slots":4,"tasks":[
            {"id":"a","cwd":".","task":"count","read_only":true,"check":{"equals":"secret"}},
            {"id":"b","cwd":".","task":"inspect","read_only":true}
        ]}),
    );
    let limits = json!({"capacity":{(pool):1}});
    let first = run("dispatch", limits.clone());
    assert_eq!(first["launch"]["id"], "a");
    assert_eq!(first["launch"]["pool"], pool);
    assert!(!first.to_string().contains("secret"));
    assert!(run("dispatch", limits.clone())["launch"].is_null());
    run("started", json!({"id":"a","worker":"one"}));
    assert!(run("dispatch", limits.clone())["launch"].is_null());
    run(
        "ended",
        json!({"worker":"one","success":true,"output":"secret"}),
    );
    assert_eq!(run("dispatch", limits)["launch"]["id"], "b");
}

#[test]
fn recovery_is_durable_bounded_and_duplicate_safe() {
    let tmp = tempfile::tempdir().unwrap();
    let run = |a, v| step(tmp.path(), a, v).unwrap();
    let pool = "pool/local-worker-swarm";
    run(
        "start",
        json!({"pool":pool,"slots":1,"tasks":[
            {"id":"a","cwd":".","kind":"audit","task":"check","read_only":true}
        ]}),
    );
    let limits = json!({"capacity":{(pool):1}});
    assert!(run("dispatch", json!({"capacity":{}}))["paused"] == true);
    run("resume", json!({}));
    run("dispatch", limits.clone());
    run("started", json!({"id":"a","worker":"first"}));
    let failed = json!({"worker":"first","success":false,"confirmed":true});
    let retry = run("ended", failed.clone());
    assert_eq!(retry["ready"], json!(["a"]));
    assert!(retry["notice"].is_null());
    assert_eq!(
        run("status", json!({}))["tasks"][0]["previous_worker"],
        "first"
    );
    let second = run("dispatch", limits);
    assert!(second["launch"]["task"]
        .as_str()
        .unwrap()
        .contains("narrow"));
    assert!(step(tmp.path(), "started", json!({"id":"a","worker":"first"})).is_err());
    run("started", json!({"id":"a","worker":"second"}));
    assert!(run("ended", failed)["notice"].is_null());
    let terminal = json!({"worker":"second","success":false,"confirmed":true});
    let q = run("ended", terminal.clone());
    assert_eq!(q["notice"]["kind"], "failed");
    assert_eq!(q["attention"], json!(["a"]));
    assert!(run("ended", terminal)["notice"].is_null());
}

#[test]
fn scope_is_independent_of_the_target_digest_and_partial_writes_need_review() {
    for change in ["extra", "remove", "partial", "ok"] {
        let dir = tempfile::tempdir().unwrap();
        let go = |action, data| step(dir.path(), action, data).unwrap();
        let file = dir.path().join("owned");
        let other = dir.path().join("keep");
        std::fs::write(&file, "initial").unwrap();
        std::fs::write(&other, "preexisting").unwrap();
        go(
            "start",
            json!({"pool":"pool/local-worker-swarm","slots":2,"tasks":[{
                "id":"one","kind":"edit","task":"change owned","cwd":".","check":{"file":"owned",
                    "sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}
            }]}),
        );
        go("claim", json!({"id":"one"}));
        go("started", json!({"id":"one","worker":"worker"}));
        std::fs::write(&file, if change == "partial" { "part" } else { "abc" }).unwrap();
        match change {
            "extra" => std::fs::write(dir.path().join("new"), "oops").unwrap(),
            "remove" => std::fs::remove_file(other).unwrap(),
            _ => {}
        }
        let q = go(
            "ended",
            json!({"worker":"worker","success":change!="partial"}),
        );
        assert_eq!(q["complete"], change == "ok", "{change}");
        assert_eq!(q["ready"], json!([]));
        if change != "ok" {
            assert!(step(dir.path(), "verify", json!({"id":"one","evidence":"ok"})).is_err());
            assert!(step(dir.path(), "retry", json!({"id":"one","evidence":"ok"})).is_err());
        }
    }
}

#[test]
fn unknown_capacity_and_lost_receipts_stay_actionable() {
    let dir = tempfile::tempdir().unwrap();
    let go = |action, data| step(dir.path(), action, data).unwrap();
    let pool = "pool/local-worker-speed";
    let q = go(
        "start",
        json!({"pool":pool,"slots":2,"tasks":[{"id":"one","cwd":".","task":"edit"},
        {"id":"two","cwd":".","task":"edit two"}]}),
    );
    assert_eq!(q["dispatchable"], 1);
    let q = go("dispatch", json!({}));
    assert_eq!(q["capacity_state"], "unknown");
    assert!(q["launch"].is_null());
    go("resume", json!({}));
    let q = go("dispatch", json!({"capacity":{(pool):2}}));
    assert!(q["launch"]["attempt_id"].is_string());
    go("pause", json!({}));
    let q = go("resume", json!({}));
    assert_eq!(q["reconcile"], json!(["one"]));
    assert!(step(
        dir.path(),
        "unclaimed",
        json!({"id":"one","attempt_id":"stale","evidence":"wrong launch"})
    )
    .is_err());
    assert!(step(dir.path(), "dispatch", json!({"live_workers":[null]})).is_err());
    assert!(step(
        dir.path(),
        "retry",
        json!({"id":"one","evidence":"lost receipt"})
    )
    .is_err());
    assert!(step(
        dir.path(),
        "started",
        json!({"id":"one","worker":"late","attempt_id":"stale"})
    )
    .is_err());
}

#[test]
fn advice_is_local_advisory_and_history_distinguishes_integration() {
    let temp = tempfile::tempdir().unwrap();
    let go = |action, data| step(temp.path(), action, data).unwrap();
    let pool = "pool/local-worker-speed";
    calibrate(temp.path(), json!([measurements(temp.path(), &[0.4; 3])]));
    let mut batch = json!({"pool":pool,"slots":3,"brain":"example/a","tasks":[
        {"id":"a","cwd":".","task":"private brief","read_only":true,"kind":"extract","check":{"equals":"exact"}},
        {"id":"b","cwd":".","task":"private brief","read_only":true,"kind":"extract","check":{"equals":"exact"}}],
        "solo_cost":1.0,"delegated_cost":0.8});
    assert_eq!(go("advise", batch.clone())["recommendation"], "coordinator");
    batch["delegated_cost"] = json!(0.4);
    assert_eq!(go("advise", batch.clone())["recommendation"], "delegate");
    go("start", batch);
    assert!(step(temp.path(), "accept", json!({"evidence":"premature"})).is_err());
    for id in ["a", "b"] {
        go("claim", json!({"id":id}));
        go("started", json!({"id":id,"worker":id}));
        go(
            "ended",
            json!({"worker":id,"success":true,"output":"exact"}),
        );
    }
    assert_eq!(go("status", json!({}))["integrated"], false);
    assert_eq!(
        go(
            "accept",
            json!({"evidence":"scope checked and project tests passed"})
        )["integrated"],
        true
    );
    let history = go("history", json!({}));
    assert_eq!(history["runs"][0]["integrated"], true);
    assert!(!history.to_string().contains("private brief"));
    let file = temp.path().join(".cuttle/swarm/abc.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    saved["project"] = json!("another");
    std::fs::write(file, saved.to_string()).unwrap();
    assert_eq!(go("history", json!({}))["runs"], json!([]));
}

#[test]
fn missing_escalation_capacity_does_not_strand_an_independent_task() {
    let dir = tempfile::tempdir().unwrap();
    let go = |action, data| step(dir.path(), action, data).unwrap();
    let pool = "pool/local-worker-speed";
    let capacity = json!({"capacity":{(pool):1}});
    go(
        "start",
        json!({"pool":pool,"slots":1,"tasks":[
            {"id":"a","cwd":".","task":"extract","read_only":true,"check":{"equals":"42"},"escalate_to":"pool/local-worker-intelligence"},
            {"id":"b","cwd":".","task":"read","read_only":true}
        ]}),
    );
    go("dispatch", capacity.clone());
    go("started", json!({"id":"a","worker":"one"}));
    go(
        "ended",
        json!({"worker":"one","success":true,"output":"wrong"}),
    );
    assert_eq!(go("dispatch", capacity)["launch"]["id"], "b");
}

#[test]
fn advice_uses_matching_run_costs_and_keeps_failures_in_the_sample() {
    let dir = tempfile::tempdir().unwrap();
    let go = |action, data| step(dir.path(), action, data).unwrap();
    let mut measured = measurements(dir.path(), &[0.35; 3]);
    measured["kind"] = json!("general");
    calibrate(dir.path(), json!([measured]));
    let batch = json!({"pool":"pool/local-worker-speed","slots":2,"brain":"example/a",
        "solo_cost":1,"delegated_cost":0.35,"tasks":(["a","b"].map(|id|
            json!({"id":id,"cwd":".","task":"read","read_only":true,"check":{"equals":"42"}})))});
    go("start", batch.clone());
    for id in ["a", "b"] {
        go("claim", json!({"id":id}));
        go("started", json!({"id":id,"worker":id}));
        go("ended", json!({"worker":id,"success":true,"output":"42"}));
    }
    go("accept", json!({"evidence":"validated both"}));
    let ledger = dir.path().join(".cuttle/swarm");
    let saved: Value =
        serde_json::from_slice(&std::fs::read(ledger.join("abc.json")).unwrap()).unwrap();
    let save = |integrated: bool, price: f64| {
        for id in ["d", "e", "f"] {
            let mut q = saved.clone();
            if !integrated {
                q["integration"] = Value::Null;
                q["tasks"][0]["state"] = json!("failed");
            }
            std::fs::write(ledger.join(format!("{id}.json")), q.to_string()).unwrap();
            std::fs::write(ledger.join(format!("{id}.usage.json")),json!({"run":id,"brain":"example/a","turns":3,"priced_turns":3,"estimated_cost":price}).to_string()).unwrap();
        }
    };
    save(true, 0.85);
    assert_eq!(go("advise", batch.clone())["recommendation"], "coordinator");
    save(true, 0.35);
    assert_eq!(go("advise", batch.clone())["recommendation"], "delegate");
    save(false, 0.35);
    assert_eq!(go("advise", batch)["recommendation"], "coordinator");
}

fn priced_batch() -> Value {
    json!({"pool":"pool/local-worker-speed","brain":"example/a","slots":2,
        "tasks":(["a","b"].map(|id|json!({"id":id,"cwd":".","task":"read",
            "kind":"extract","read_only":true,"check":{"equals":"42"}})))})
}

fn measurements(home: &std::path::Path, costs: &[f64]) -> Value {
    json!({"project":home.canonicalize().unwrap(),"brain":"example/a","pool":"pool/local-worker-speed",
        "kind":"extract","total":2,"unit":"usd","pairs":costs.iter().map(|cost|
            json!({"solo":1.0,"delegated":cost,"accepted":true})).collect::<Vec<_>>()})
}

fn calibrate(home: &std::path::Path, rows: Value) {
    std::fs::create_dir_all(home.join(".cuttle")).unwrap();
    std::fs::write(home.join(".cuttle/swarm-baselines.json"), rows.to_string()).unwrap();
}

#[test]
fn swarm_start_rechecks_local_evidence_before_creating_a_ledger() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let call = |action, data| request(dir, action, data).unwrap();
    let mut batch = priced_batch();
    batch["solo_cost"] = json!(100);
    batch["delegated_cost"] = json!(0.01);
    batch["should_delegate"] = json!(true);
    batch["force_delegate"] = json!("true");
    let denied = |data| {
        let result = call("start", data);
        assert_eq!(result["started"], false, "{result}");
        assert_eq!(result["should_delegate"], false);
        assert!(!dir.join(".cuttle/swarm").exists());
    };
    denied(batch.clone());
    let good = measurements(dir, &[0.68, 0.69, 0.70]);
    calibrate(dir, json!([good]));
    let advice = call("advise", batch.clone());
    assert_eq!(advice["should_delegate"], true, "{advice}");
    assert_eq!(advice["matched_pairs"], 3);
    for costs in [&[0.1, 0.2][..], &[0.2, 0.1, 0.701], &[0.0, 0.2, 0.3]] {
        calibrate(dir, json!([measurements(dir, costs)]));
        denied(batch.clone());
    }
    let mut rejected = good.clone();
    rejected["pairs"][1]["accepted"] = json!(false);
    calibrate(dir, json!([rejected]));
    denied(batch.clone());
    calibrate(dir, json!([good]));
    for (key, value) in [("brain", json!("other")), ("thinking", json!("high")),
                         ("slots", json!(1)), ("pool", json!("pool/local-worker-intelligence"))] {
        let mut changed = batch.clone();
        changed[key] = value;
        denied(changed);
    }
    let mut serial = batch.clone();
    serial["tasks"][1]["after"] = json!(["a"]);
    denied(serial);
    let mut unchecked = batch.clone();
    unchecked["tasks"][0]["check"] = Value::Null;
    denied(unchecked);
    let mut overlapping = batch.clone();
    let mut writes = good.clone();
    writes["kind"] = json!("edit");
    calibrate(dir, json!([good, writes]));
    std::fs::write(dir.join("a"), "original").unwrap();
    std::fs::write(dir.join("b"), "original").unwrap();
    overlapping["tasks"] = json!(["a","b"].map(|id|json!({"id":id,"cwd":".","task":"write",
        "kind":"edit","target":id,"objective":"test the change"})));
    denied(overlapping);
    let started = call("start", priced_batch());
    assert_eq!(started["dispatchable"], 2);
    assert!(dir.join(".cuttle/swarm/abc.json").is_file());
}

#[test]
fn unavailable_or_ambiguous_baselines_never_authorize_automatic_work() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let go = || request(dir, "advise", priced_batch()).unwrap();
    let good = measurements(dir, &[0.2, 0.3, 0.4]);
    for (k, v) in [("kind",json!("audit")), ("project",json!("/other")), ("total",json!(3)),
                   ("unit",json!("unknown")), ("brain",json!("different"))] {
        let mut wrong = good.clone();
        wrong[k] = v;
        calibrate(dir, json!([wrong]));
        assert_eq!(go()["should_delegate"], false);
    }
    calibrate(dir, json!([good,good]));
    assert_eq!(go()["should_delegate"], false);
    std::fs::write(dir.join(".cuttle/swarm-baselines.json"), "[").unwrap();
    assert_eq!(go()["should_delegate"], false);
    let mut manual = priced_batch();
    manual["force_delegate"] = json!(true);
    assert_eq!(request(dir, "start", manual).unwrap()["dispatchable"], 2);
}

#[test]
fn unit_and_quote_mismatches_cannot_improve_the_measured_savings() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let go = |batch| request(dir, "advise", batch).unwrap();
    let mut estimate = priced_batch();
    estimate["solo_cost"] = json!(1000);
    estimate["delegated_cost"] = json!(0.01);
    let mut sample = measurements(dir, &[0.2, 0.3, 0.8]);
    calibrate(dir, json!([sample]));
    assert_eq!(go(estimate.clone())["should_delegate"], false);
    sample["pairs"][2]["delegated"] = json!(0.7);
    calibrate(dir, json!([sample]));
    estimate["delegated_cost"] = json!(0);
    assert_eq!(go(estimate.clone())["should_delegate"], false);
    sample["unit"] = json!("uncached_tokens");
    for pair in sample["pairs"].as_array_mut().unwrap() {
        pair["solo"] = json!(1000);
        pair["delegated"] = json!(700);
    }
    calibrate(dir, json!([sample]));
    let advice = go(priced_batch());
    assert_eq!(advice["should_delegate"], true);
    assert_eq!(advice["unit"], "uncached_tokens");
    estimate["delegated_cost"] = json!(0.01);
    assert_eq!(go(estimate)["should_delegate"], false);
}

#[test]
fn late_repairs_need_fresh_evidence_and_cannot_keep_first_pass_credit() {
    let tmp = tempfile::tempdir().unwrap();
    let run = |a, d| step(tmp.path(), a, d).unwrap();
    let file = tmp.path().join("item");
    std::fs::write(&file, "initial").unwrap();
    run("start", json!({
        "pool":"pool/local-worker-swarm","slots":1,
        "tasks":[{"id":"edit-a","kind":"edit","cwd":".","target":"item","task":"change item"}]
    }));
    run("claim", json!({"id":"edit-a"}));
    run("started", json!({"id":"edit-a","worker":"one"}));
    std::fs::write(&file, "first version").unwrap();
    run("ended", json!({"worker":"one","success":true}));
    let proof = json!({"id":"edit-a","evidence":"checked initial output"});
    run("verify", proof.clone());
    assert!(step(tmp.path(), "verify", proof).is_err());
    let accept = json!({"evidence":"combined checks passed"});
    for version in ["corrected", "further correction"] {
        std::fs::write(&file, version).unwrap();
        let err = step(tmp.path(), "accept", accept.clone()).unwrap_err();
        assert!(err.contains("edit-a"), "{err}");
        assert_eq!(run("status", json!({}))["integrated"], false);
        let q = run("verify", json!({"results":[{"id":"edit-a","evidence":format!("checked {version}")}]}));
        assert_eq!(q["metrics"]["first_pass"], 0);
        assert_eq!(q["metrics"]["rescued"], 1);
    }
    assert_eq!(run("accept", accept)["integrated"], true);
    std::fs::write(&file, "unrelated later work").unwrap();
    assert!(step(tmp.path(), "verify", json!({"id":"edit-a","evidence":"overwrite"})).is_err());
}

#[test]
fn acceptance_rechecks_automatic_file_verification_and_rejects_missing_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let run = |a, d| step(tmp.path(), a, d).unwrap();
    let file = tmp.path().join("item");
    std::fs::write(&file, "initial").unwrap();
    run("start", json!({
        "pool":"pool/local-worker-swarm","slots":1,
        "tasks":[{"id":"exact","kind":"edit","cwd":".","task":"set item",
        "check":{"file":"item","sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}}]
    }));
    run("claim", json!({"id":"exact"}));
    run("started", json!({"id":"exact","worker":"one"}));
    std::fs::write(&file, "abc").unwrap();
    let q = run("ended", json!({"worker":"one","success":true}));
    assert_eq!(q["metrics"]["verified"], 1);
    std::fs::remove_file(&file).unwrap();
    let accept = json!({"evidence":"integration passed"});
    assert!(step(tmp.path(), "accept", accept.clone()).is_err());
    std::fs::write(&file, "does not match").unwrap();
    assert!(step(tmp.path(), "verify", json!({"id":"exact","evidence":"claim"})).is_err());
    assert!(step(tmp.path(), "accept", accept.clone()).is_err());
    std::fs::write(&file, "abc").unwrap();
    assert_eq!(run("accept", accept)["integrated"], true);
}

#[test]
fn acceptance_uses_the_latest_verified_writer_of_each_target() {
    let tmp = tempfile::tempdir().unwrap();
    let run = |a, d| step(tmp.path(), a, d).unwrap();
    let file = tmp.path().join("item");
    std::fs::write(&file, "initial").unwrap();
    run("start", json!({
        "pool":"pool/local-worker-swarm","slots":1,
        "tasks":(["first","next"].map(|id| json!({"id":id,"kind":"edit","cwd":".","target":"item","task":"update item"})))
    }));
    for id in ["first", "next"] {
        run("claim", json!({"id":id}));
        run("started", json!({"id":id,"worker":id}));
        std::fs::write(&file, id).unwrap();
        if id == "next" {
            let early = json!({"id":"first","evidence":"second worker is still writing"});
            assert!(step(tmp.path(), "verify", early).is_err());
        }
        run("ended", json!({"worker":id,"success":true}));
        run("verify", json!({"id":id,"evidence":"checked changes"}));
    }
    std::fs::write(tmp.path().join("integration-result"), "ok").unwrap();
    let q = run("accept", json!({"evidence":"checked combined output"}));
    assert_eq!(q["integrated"], true);
    assert_eq!(q["metrics"]["first_pass"], 2);
}

#[test]
fn first_pass_credit_requires_an_unchanged_worker_handoff() {
    let tmp = tempfile::tempdir().unwrap();
    let run = |a, d| step(tmp.path(), a, d).unwrap();
    let cases = ["original", "repaired", "declared"];
    for name in cases {
        std::fs::create_dir(tmp.path().join(name)).unwrap();
        std::fs::write(tmp.path().join(name).join("item"), "before").unwrap();
    }
    run("start", json!({
        "pool":"pool/local-worker-swarm","slots":3,
        "tasks":cases.map(|name| json!({"id":name,"kind":"edit","cwd":name,"target":"item","task":"edit item"}))
    }));
    for name in cases {
        run("claim", json!({"id":name}));
        run("started", json!({"id":name,"worker":name}));
        std::fs::write(tmp.path().join(name).join("item"), "worker contribution").unwrap();
        run("ended", json!({"worker":name,"success":true}));
    }
    // The coordinator fixes one result but labels a different one as rescued.
    std::fs::write(tmp.path().join("repaired/item"), "corrected").unwrap();
    run("ended", json!({"worker":"repaired","success":true}));
    for name in cases {
        run("verify", json!({"id":name,"evidence":"independent behavior check","rescued":name=="declared"}));
    }
    let report = run("inspect", json!({}));
    assert_eq!(report["metrics"]["verified"], 3);
    assert_eq!(report["metrics"]["first_pass"], 1);
    assert_eq!(report["metrics"]["rescued"], 2);
    assert_eq!(report["tasks"][0]["rescued"], false);
    assert_eq!(report["tasks"][1]["rescued"], true);
    assert_eq!(report["tasks"][2]["rescued"], true);
    assert!(!report.to_string().contains("worker contribution"));
}

#[test]
fn repeated_briefs_still_validate_individual_targets_and_permissions() {
    let temp = tempfile::tempdir().unwrap();
    for name in ["one", "two"] {
        std::fs::create_dir(temp.path().join(name)).unwrap();
        std::fs::write(temp.path().join(name).join("item"), "initial").unwrap();
    }
    let plan = json!({
        "pool":"pool/local-worker-swarm","slots":2,
        "defaults":{"task":"Read the local instructions and edit item","kind":"edit","target":"item"},
        "tasks":[{"id":"first","cwd":"one"},{"id":"second","cwd":"two","task":"Different brief"}]
    });
    let advised = request(temp.path(), "advise", plan.clone()).unwrap();
    assert_eq!(advised["should_delegate"], false);
    assert!(!temp.path().join(".cuttle/swarm/abc.json").exists());
    for invalid in [
        json!({"id":"all"}),
        json!({"cwd":"."}),
        json!({"task":" "}),
        json!({"kind":"unknown"}),
        json!({"read_only":true}),
        json!({"target":"../item"}),
        json!({"check":{"equals":"fake"}}),
        json!({"force_delegate":true}),
    ] {
        let mut p = plan.clone();
        p["defaults"]
            .as_object_mut()
            .unwrap()
            .extend(invalid.as_object().unwrap().clone());
        assert!(step(temp.path(), "start", p).is_err(), "{invalid}");
    }
    let mut bad = plan.clone();
    bad["tasks"][1]["read_only"] = json!(true);
    assert!(step(temp.path(), "start", bad).is_err());
    step(temp.path(), "start", plan).unwrap();
    let tasks = &step(temp.path(), "inspect", json!({})).unwrap()["tasks"];
    assert_eq!(
        tasks[0]["task"],
        "Read the local instructions and edit item"
    );
    assert_eq!(tasks[1]["task"], "Different brief");
    assert_eq!(tasks[1]["target"], "item");
}

#[test]
fn grouped_verification_requires_individual_proof_and_commits_all_or_none() {
    let temp = tempfile::tempdir().unwrap();
    let run = |a, d| step(temp.path(), a, d).unwrap();
    run(
        "start",
        json!({"pool":"pool/local-worker","slots":2,"tasks":[
            {"id":"one","cwd":".","task":"read A","read_only":true},
            {"id":"two","cwd":".","task":"read B","read_only":true,"check":{"equals":"correct"}}
        ]}),
    );
    for id in ["one", "two"] {
        run("claim", json!({"id":id}));
        run("started", json!({"id":id,"worker":id}));
        run(
            "ended",
            json!({"worker":id,"success":true,"output":"wrong"}),
        );
    }
    let before = run("inspect", json!({}));
    let first = json!({"id":"one","evidence":"Independent read matched A"});
    let second = json!({"id":"two","evidence":"Checked B","output":"correct","rescued":true});
    for bad in [
        json!({"results":[]}),
        json!({"results":[first,first]}),
        json!({"results":[first,{"id":"two","evidence":"missing answer"}]}),
        json!({"results":[first,{"id":"two","evidence":"","output":"correct"}]}),
        json!({"results":[first,{"id":"unknown","evidence":"no task"}]}),
        json!({"results":[first,{"results":[second]}]}),
        json!({"results":[second],"id":"one","evidence":"mixed formats"}),
    ] {
        assert!(step(temp.path(), "verify", bad).is_err());
        assert_eq!(run("inspect", json!({})), before);
    }
    // The failed exact check queued a retry. It cannot be accepted as finished.
    assert_eq!(before["tasks"][1]["state"], "queued");
    assert!(step(temp.path(), "verify", json!({"results":[first,second]})).is_err());
    assert_eq!(run("inspect", json!({})), before);
    run("claim", json!({"id":"two"}));
    run("started", json!({"id":"two","worker":"replacement"}));
    run(
        "ended",
        json!({"worker":"replacement","success":true,"output":"wrong"}),
    );
    assert!(step(
        temp.path(),
        "verify",
        json!({"results":[first,{"id":"two","evidence":"unproven","output":"wrong"}]})
    )
    .is_err());
    assert_eq!(run("status", json!({}))["metrics"]["verified"], 0);
    let report = run("verify", json!({"results":[first,second]}));
    assert_eq!(report["metrics"]["verified"], 2);
    assert_eq!(report["metrics"]["rescued"], 1);
    assert_eq!(report["integrated"], false);
    assert!(step(temp.path(), "verify", json!({"results":[first,second]})).is_err());
}
