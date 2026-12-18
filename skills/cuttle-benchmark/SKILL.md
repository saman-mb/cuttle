---
name: cuttle-benchmark
description: Use when choosing local models, comparing engines or quantizations, sizing parallel workers, evaluating routing, or retesting Speed and Intelligence profiles on a Cuttle cluster.
---

# Benchmark a local cluster

## Discover the constraints

Use cuttle-admin for cluster operations. Start with `cuttle status --json`, `cuttle doctor`, `cuttle model list` and `cuttle top --plain`. Use cuttle-setup for missing machines. Identify the active profile, classifier, eligible placements, engine versions, model precision, effective context per slot, reasoning controls and available memory on each host. Distinguish installed, loadable, serving and routed models.

Ask only about missing preferences that change the experiment. Establish the representative work, acceptable error rate and latency, machines that must stay responsive, and whether downloads or service changes are allowed. Offer a default based on observed hardware and requested priorities. Respect paused transfers. Use existing local models first.

Record baseline state and a restoration plan privately. Check active jobs, memory pressure and swap before every load and between batches. Reserve room for the OS, classifier, concurrent KV caches and other work. Abort on pressure, new user traffic or unexpected eviction. Avoid competing with production. Use isolated capacity tests where possible. Keep host names, credentials, private prompts, machine settings and raw results out of the repository.

## Separate three questions

1. **Can the engine serve the request?** Verify load, health, a visible answer, the actual structured output contract and reasoning controls. Test cold start, warm calls and unload followed by immediate reload in isolation. Record timeouts, transport failures and retries separately. Correlate failure times with gateway, process and unload events. If a process exits, use cuttle-troubleshoot before ranking the affected run. Retain the failed attempt and rerun the whole affected block after recovery.
2. **Can the router choose correctly?** Label representative objectives and worker tasks before testing. Include ambiguous boundaries and short requests that require action. Keep a fresh holdout outside tuning. Compare the same production criteria and schema across candidates. Score profile choice, exact tier, worker role in each profile, invalid outputs, median and p95 latency, and incremental resident memory separately. Label derived scores. Confirm a sample end to end through the live router. Check classifier contention with workers. Prefer a resident candidate when an accuracy gain cannot justify another load.
3. **Can workers do useful work faster?** Compare a short verifiable batch and a harder representative batch with independent answer checks. Keep context, prompt difficulty, total token cap, thinking budget and sampling fixed within each comparison. Check visible output, truncation and correctness. Repeat with actual profile budgets and long contexts before deployment.

## Sweep concurrency

- Start with one host and one model. Try one worker, then double up to the verified engine limit. Include intermediate points around the best result. Distinguish queued clients from active inference slots. To test beyond a configured ceiling, use an isolated engine with a higher slot limit and verify per-slot context and memory again.
- Compare competing models on one host, separate hosts, then combined pools. Keep a fixed total workload and log the actual placement. Include classification and scheduling overhead in a final representative swarm.
- Establish each eligible host's verified throughput on the same workload. For a fixed worker count compare the best feasible single host, an even split and a split weighted by measured throughput. Respect per-host limits and test nearby allocations. Verify actual placement and concurrent activity on each host.
- Ask which concurrency measure matters when the goal is ambiguous. For simultaneous generation, align backend samples in time across hosts. Report peak, time above the requested floor and sampling gaps. Separate configured slots, active workers and queued work. Mark missing telemetry as unverified and repeat before claiming the target was met.
- Separate cold load time from warm performance. Warm every candidate, alternate order, rotate equivalent fresh inputs and run at least three measured rounds per finalist when feasible. Report shorter tests as exploratory. Count correct completions per minute as 60 times correct answers divided by batch wall seconds. Report median across rounds, p95 request latency, errors, memory, swap and aggregate tokens per second. Include retries in elapsed time.
- Select the smallest concurrency near peak useful throughput that satisfies quality, latency and memory constraints. Speed prioritizes completed work. Intelligence prioritizes validated quality, then throughput. Check whether a slower host delays the entire batch. Keep the simpler baseline when differences fall within run variation.

## Evaluate bounded work

Use unseen jobs from the operator's workload and compare against an established baseline. Define independent acceptance checks for each task family. Score first-pass correctness, recoveries after a bounded retry, tool failures, unintended changes, admission failures and verified completions per minute. Check actual concurrency limits and inspect responses to confirm reasoning settings took effect. Keep experimental profiles manual until representative evidence supports promotion.

## Measure work saved

Run matched unseen tasks with the coordinator alone and with workers. Include representative task families, boundary cases and recovery from stale inputs. In negative trials withhold a required resource and check that workers report the blocker promptly. Use isolated working state and a separate holdout. Keep expected results private, reject unrelated changes and verify outcomes independently.

Measure coordinator input, cached input and output separately, including planning, dispatch, review, retries and repairs. Count failed tool calls, context exhaustion and coordinator-supplied solutions even when a later check passes. Compare total coordinator tokens only at equal final quality. A scripted dispatcher can measure worker accuracy and throughput but cannot establish coordinator savings. Record the active decoding budget and observed reasoning separately. Do not promote a profile on throughput or scripted checks alone.

## Hand back a reproducible result

Save a private run manifest with versions, settings, seeds, case labels, placement, per-request timings, errors and scoring rules. Report sample sizes, limits, proposed model and worker counts per host, confidence and rollback. Mark untested configurations explicitly. Restore temporary state, verify cluster health and distinguish proposals from applied changes. After an authorized rollout, verify both profiles, automatic selection and fallback with a real request.
