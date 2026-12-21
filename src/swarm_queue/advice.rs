//! New queues require local evidence of savings. Explicit trials opt out of the value test.
use super::{valid, Queue};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{fs, path::Path};

fn read(path: &Path, max: u64) -> Option<Vec<u8>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    fs::read(path).ok()
}

fn kind(q: &Queue) -> &str {
    let first = q.tasks.first().and_then(|t| t.spec.kind.as_deref());
    if q.tasks.iter().all(|t| t.spec.kind.as_deref() == first) {
        first.unwrap_or("general")
    } else {
        "mixed"
    }
}

pub(super) fn history(dir: &Path, project: &Path) -> Result<Vec<Value>> {
    ensure!(!dir.is_symlink(), "invalid queue directory");
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut files: Vec<_> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json").filter(|s| valid(s))?;
            Some((e.metadata().ok()?.modified().ok()?, id.to_owned(), e.path()))
        })
        .collect();
    files.sort_unstable_by(|a, b| b.cmp(a));
    let mut runs = Vec::new();
    for (time, id, path) in files {
        let Some(q) =
            read(&path, 8 * 1024 * 1024).and_then(|v| serde_json::from_slice::<Queue>(&v).ok())
        else {
            continue;
        };
        if q.project != project || q.tasks.is_empty() {
            continue;
        }
        let mut usage = json!({});
        if let Some(u) = read(&dir.join(format!("{id}.usage.json")), 4096)
            .and_then(|v| serde_json::from_slice::<Value>(&v).ok())
            .filter(|u| u["run"] == id)
        {
            for k in [
                "turns",
                "tokens",
                "priced_turns",
                "estimated_cost",
                "wakes",
                "stops",
                "echo_turns",
                "tool_calls",
                "queue_actions",
                "queue_checks",
            ] {
                if u[k].as_f64().is_some_and(|v| v >= 0.) {
                    usage[k] = u[k].clone();
                }
            }
            if let Some(brain) = u["brain"].as_str().filter(|s| s.len() <= 256) {
                usage["brain"] = json!(brain);
            }
        }
        let mut routes = std::collections::BTreeMap::new();
        for task in &q.tasks {
            if let Some(model) = task.model.as_deref() {
                let row = routes
                    .entry((model, task.spec.kind.as_deref()))
                    .or_insert([0usize; 2]);
                row[0] += 1;
                row[1] += usize::from(task.first_pass());
            }
        }
        let routes:Vec<_>=routes.into_iter().map(|((model,kind),[tasks,first_pass])|
            json!({"model":model,"kind":kind,"tasks":tasks,"first_pass":first_pass})).collect();
        runs.push(json!({
            "run":id,"updated_ms":time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis(),
            "pool":q.pool,"kind":kind(&q),"total":q.tasks.len(),"metrics":q.metrics(),
            "integrated":q.integration.is_some(),"paused":q.paused,"usage":usage,"routes":routes
        }));
        if runs.len() == 50 {
            break;
        }
    }
    Ok(runs)
}

struct Baseline {
    pairs: usize,
    solo: f64,
    delegated: f64,
    usd: bool,
}

// Only the operator's private measurements can authorize a launch. Never read
// prices from the project, a task brief or an assistant-generated tool result.
fn baseline(q: &Queue, input: &Value) -> Option<Baseline> {
    let path = crate::proc::home_dir().join(".cuttle/swarm-baselines.json");
    let rows: Vec<Value> = serde_json::from_slice(&read(&path, 1024 * 1024)?).ok()?;
    let brain = input["brain"].as_str().filter(|s| !s.trim().is_empty())?;
    let project = q.project.to_str()?;
    let mut matches = rows.iter().filter(|r| {
        r["project"] == project && r["pool"] == q.pool && r["brain"] == brain
            && r["thinking"] == input["thinking"] && r["kind"] == kind(q)
            && r["total"] == q.tasks.len()
    });
    let row = matches.next()?;
    let pairs = row["pairs"].as_array()?;
    if matches.next().is_some() || pairs.len() < 3 {
        return None;
    }
    let usd = match row["unit"].as_str()? {
        "usd" => true,
        "uncached_tokens" => false,
        _ => return None,
    };
    // Compare the least expensive solo result with the most expensive swarm.
    // An invalid or rejected pair vetoes the whole sample, never discard it.
    let mut solo = f64::INFINITY;
    let mut delegated = 0_f64;
    for pair in pairs {
        if pair["accepted"] != true {
            return None;
        }
        solo = solo.min(pair["solo"].as_f64().filter(|v| *v > 0.)?);
        delegated = delegated.max(pair["delegated"].as_f64().filter(|v| *v > 0.)?);
    }
    Some(Baseline { pairs: pairs.len(), solo, delegated, usd })
}

pub(super) fn advise(q: &Queue, input: &Value, history: &[Value]) -> Result<Value> {
    let amount = |k: &str| -> Result<Option<f64>> {
        let Some(n) = input.get(k) else {
            return Ok(None);
        };
        Ok(Some(
            n.as_f64()
                .filter(|v| *v >= 0.)
                .ok_or_else(|| anyhow::anyhow!("invalid {k}"))?,
        ))
    };
    let measured = baseline(q, input);
    let solo_quote = amount("solo_cost")?;
    let worker_quote = amount("delegated_cost")?;
    let width = q.ready().len();
    let comparable: Vec<_> = history
        .iter()
        .filter(|r| {
            r["pool"] == q.pool
                && r["kind"] == kind(q)
                && r["total"] == q.tasks.len()
                && input["brain"].as_str().is_some()
                && r["usage"]["brain"] == input["brain"]
        })
        .collect();
    let observed: Vec<_> = comparable
        .iter()
        .filter(|r| r["integrated"] == true)
        .filter_map(|r| {
            let u = &r["usage"];
            if u["turns"].as_u64()? == 0 || u["priced_turns"] != u["turns"] {
                return None;
            }
            u["estimated_cost"].as_f64().filter(|v| *v > 0.)
        })
        .collect();
    // The ledger records only active queue turns, priced in USD. This can
    // raise the cost floor, never qualify work or mix token and dollar units.
    let historical = (observed.len() >= 3 && measured.as_ref().is_some_and(|b| b.usd))
        .then(|| observed.iter().sum::<f64>() / observed.len() as f64);
    let cost = measured.as_ref().and_then(|b| {
        let mut solo = b.solo;
        let mut delegated = b.delegated.max(historical.unwrap_or_default());
        match (solo_quote, worker_quote) {
            (None, None) => (),
            (Some(a), Some(d)) if b.usd && a > 0. && d > 0. => {
                solo = solo.min(a);
                delegated = delegated.max(d);
            }
            _ => return None,
        }
        Some((solo, delegated))
    });
    let savings = cost.map(|(a, b)| 1. - b / a).filter(|v| v.is_finite());
    // Include partial/abandoned runs. Count a first pass only with final
    // acceptance, so a cheap unfinished run cannot improve the recommendation.
    let first_pass: u64 = comparable
        .iter()
        .filter(|r| r["integrated"] == true)
        .map(|r| r["metrics"]["first_pass"].as_u64().unwrap_or_default())
        .sum();
    let total = comparable.len() * q.tasks.len();
    let quality_risk = comparable.len() >= 3 && first_pass * 5 < total as u64 * 4;
    let (recommendation, reason) = if width < 2 {
        (
            "coordinator",
            "Insufficient independent work or isolated workspaces",
        )
    } else if q.tasks.iter().any(|t| {
        t.spec.check.is_none() && t.spec.objective.as_deref().unwrap_or("").trim().is_empty()
    }) {
        (
            "coordinator",
            "Define an independent check or review objective first",
        )
    } else if quality_risk {
        ("coordinator","Under 80% of comparable tasks passed first try in accepted runs. Narrow the tasks first")
    } else if cost.is_some_and(|(a, b)| b <= a * 0.70) {
        ("delegate", "Matched measurements meet the 30% savings margin")
    } else if savings.is_some() {
        (
            "coordinator",
            "Insufficient projected savings after overhead",
        )
    } else {
        ("unpriced", "Missing reliable matched costs. Complete the work directly without probes or workers")
    };
    Ok(
        json!({"recommendation":recommendation,"should_delegate":recommendation=="delegate",
        "started":false,"matched_pairs":measured.as_ref().map_or(0, |b| b.pairs),
        "unit":measured.as_ref().map(|b| if b.usd {"usd"} else {"uncached_tokens"}),
        "reason":reason,"safe_width":width,"kind":kind(q),
        "comparable_runs":comparable.len(),"estimated_savings_fraction":savings,"historical_cost_floor":historical}),
    )
}
