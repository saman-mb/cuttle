# PITFALLS — lessons for agents working on cuttle

Originally distilled 2026-12-14 from an audit of all cuttle-related Langfuse sessions
(~4.6k traces, 2026-10-18 → 2026-12-14), `.agents/runs/*.json` swarm records,
and `git log --since=2026-11-30`. The 2026-12-19 audit added local fixture
observations from revision `2417678`. Recheck these risks on the current
revision before assuming any fix has shipped. Each entry cites its evidence.
Read this before dispatching workers or editing. Keep the live file
at ≤ 30 entries; replace same-key entries, never stack duplicates.

## Tools & editing

**[tools/edit] Never batch overlapping edits, never guess oldText.** Rule:
read the file region immediately before editing; if an edit fails to match,
re-read and re-derive — never re-submit the same oldText.
Evidence: session `01a26459` — 7+ `edit` failures in worktrees `o1`/`m1`
("edits[2] and edits[3] overlap", "Could not find edits[1]", "oldText must match
exactly") before success.

**[tools/bash] Never re-run an identical failing command.** Rule: after a
failure, diagnose with a *different* command (ls the parent dir, check flags)
before retrying anything similar.
Evidence: session `01a228ab` — repeat-guard fired twice ("this exact bash call
has already failed 2/3 times in a row"); the agent was retrying `ls` on a
nonexistent temp dir it had just created and lost.

**[tools/quoting] Never compose multi-line shell with raw backticks or open
heredocs inline.** Rule: write the script to a file in the worktree and execute
it. Inline quoting burned a coordinator session three times ("unexpected EOF
while looking for matching \`").
Evidence: session `01a26459`, Dec 11–13.

**[tools/scratch] Never rely on `/tmp` or macOS `$TMPDIR` across tool calls.** Rule:
scratch files live inside the worktree or a dir you `mkdir` yourself in the same
command. Temporary dirs vanish between calls and `write` can hit EACCES creating
them.
Evidence: session `01a228ab` — EACCES mkdir under `/var/folders/...`, ENOENT on
`/tmp/notes.md`, `tmp.*/convert/` gone between calls.

**[tools/memory] `memory_search` requires `qmd`; check before relying on it.** Rule:
fall back to `read`/`grep` of project files if the tool errors with "requires qmd".
Evidence: session `01a228ab`, 3× failures.

**[tools/supervisor] Never block a worker loop on `contact_supervisor`.** Rule:
treat supervisor timeout as "proceed with best judgment, note it in the
handoff". Evidence: session `01a26459`, 5× "Timed out waiting for supervisor
reply" during swarm wave execution.

## Swarm dispatch & slicing

**[swarm/dispatch] Never hand a worker a slice without verified anchors.** Rule:
the coordinator quotes the exact current file:line text for every edit point at
dispatch time. Workers dispatched without anchors timed out at 30 min with zero
file changes; the same slices succeeded immediately once re-dispatched with
verified anchors.
Evidence: run `20261212-2145-g-wave2` checkpoint 22:30 — "B and C timed out at
30min with zero file changes; re-dispatched once with verified anchors… handed
off green."

**[swarm/slicing] Plan around workspace ownership as well as file ownership.**
Serialize overlapping edits or bundle them. Keep parallel writers in
independent workspaces. Check available workspaces before promising concurrency.
A shared directory can serialize even disjoint targets. Never weaken the
writer exclusion to fill slots.
Evidence from `20261213-0900-o-bundle` and `20261213-1500-p-bundle` shows
file conflicts. The 2026-12-19 queue fixture admitted one of 32 independent
edits in one directory and all 32 in separate directories (`Queue::ready`).

**[swarm/fix-rounds] Reconcile the existing attempt before retrying.**
A lost launch receipt or missing snapshot leaves ownership uncertain. Keep
the claim and surface the task for reconciliation. Confirm the previous
writer stopped and inspect partial changes before any retry. Use the managed
queue's attempt limit. On exhaustion, narrow the work or return a concrete
decision to the coordinator.
Run `20261213-0200-h-bundle` exhausted two rounds. In the 2026-12-19 queue
fixture, resuming after a lost receipt retained a launch without attention,
and a failed checked edit could be requeued over partial changes.

**[swarm/writeback] Fix clippy/warnings inside your own slice before handoff.**
Rule: coordinator may only patch cross-slice gate breaks (e.g. async test lock);
per-slice warnings are the worker's debt. Evidence: run `20261213-0045-g-wave4`
checkpoint 01:30.

**[swarm/coordinator] Count coordinator progress separately from worker activity.**
Changing a no-effect command can avoid identical-call checks. Replay a series
of successful no-op turns alongside a productive worker. Check that stopping
or pausing suppresses automatic follow-ups, that repeated notices coalesce
and that manual resumption still works. A slow worker can be productive.
A 2026-12-19 session repeated changing echo-only turns. A callback fixture
requested continuation after an error with review outstanding.

**[swarm/verification] Verify scope as well as output.**
Compare against a task-owned baseline, including created and deleted paths.
Keep partial edits for inspection. Separate worker completion, independent
verification and integration. In a 2026-12-19 fixture a correct target
digest plus an unrelated edit passed the queue's file check.

## Cluster & gateway behavior (cuttle as a product)

**[cluster/routing] Keep the original constraints on every attempt.**
Respect cooldowns. A capacity error permits only an eligible alternative
within the remaining deadline, before any output reaches the caller.
Check the actual model, host, engine, reservation and trace on both direct
and proxy paths. Let the scheduler own transport retries.
The December 1–12 review found 96 cooldown responses. In a 2026-12-19
fixture a slot rejection redirected work to an excluded host.

**[cluster/models] Never route through a model whose backend needs speculative
decoding without a draft model.** Rule: capability-check the adapter (or the
engine) before binding a worker. Evidence: 60× `Failed to load model
"meta/muse-glimmer". Error: simple speculative decoding requires a draft
model`; fixed product-side by adapter capabilities replacing oMLX
special-casing (#63, commit `d825979`).

**[gateway/auth] Use the credential contract for the destination.**
Treat router, controller, gateway and engine credentials separately. Check
capacity and verification with distinct configured keys and after rotation.
Keep internal credentials out of engine traffic and logs. Test the real
service wiring with known and unknown peer identities.
The initial review counted 611 missing-key errors. In the 2026-12-19
protected-router fixture, capacity and verification both returned 401
even with matching configured key values.

**[context/fit] Bound the worker's input to the bound model.** Rule: summarize
large inputs per run; never re-read whole files into context. Evidence: 80×
`ContextWindowExceededError` in the Dec window, plus worker truncation failures
recorded in run `20261213-0200-h-bundle`.

**[ci/flaky] macOS CI: python `http.server` + `getfqdn` startup races block
daemon health tests.** Rule: when a daemon/health test fails only on macOS CI,
suspect this first. Evidence: commit `c0c0ad2` (outlast `getfqdn` startup block).

**[telemetry/false-signals] Don't trust a single 4xx/health blip as a real
failure.** Rule: correlate across traces before declaring a node down; probe
error causes were being swallowed into false "unreachable" hints. Evidence:
commits `9f039c0` (false 499 telemetry), `9c48e6b` (false unreachable/privacy
hints, Closes #106).

**[cluster/config] Check for stale drafts before committing a change.**
Exercise competing edits, backup failure and a rejected render. A stale
editor must report a conflict. Verify the previous configuration remains
recoverable and healthy services stay up when preparation fails.
In the 2026-12-19 fixtures an old editor draft reverted a newer port and
the dashboard writer reported a backup that did not exist.

**[cluster/activity] Require evidence of idleness before unloading.**
Use a stable host and engine identity. Recheck after endpoint or alias
changes. Exercise busy, idle and unavailable probes with a second sweep.
On 2026-12-19 the fixture issued an unload after an activity probe failed.
Reloading a corrected endpoint also retained its previous failure.

**[router/lifecycle] Check cancellations and incomplete bodies at the transport.**
Disconnect queued clients and assert waiters drain. Keep healthy siblings
accounted for. Test delayed error bodies and mid-response failures against
the overall deadline, and reconcile buffered and streaming usage.
On 2026-12-19 disconnected waiters remained visible after work drained,
and truncated buffered replies were returned as successful.

## Model selection and swarm evaluation

**[swarm/tool-loops] Score the path to a correct result.**
Count failed calls, repeated failures without progress, context exhaustion
and coordinator rescues alongside first-pass and final correctness. Include
missing paths, unavailable tools and stale edit targets in trials. Check that
workers return a blocker before exhausting context, even when they alternate
between two failing calls. A successful retry must leave the first failure visible.
Evidence: the 2026-12-18 pilot had high final accuracy despite many failed
tool calls. In a live run the same patterns exhausted worker contexts.

**[swarm/readiness] Exercise the tools the job actually requires.**
Seed an existing disposable file for an edit probe. Check the exact change,
scope and actual worker route. Probe file creation separately when required.
Test from a clean project, then repeat with a valid receipt. A parent can
spend more turns on readiness than on the whole batch. In the 2026-12-20
trial a worker tried to create a file with an edit-only tool and repeatedly
failed before the coordinator changed roles.

**[swarm/task-fit] Check what the worker must infer before dispatch.**
Keep discovery and test design with the coordinator when the interface is
undecided. Give a worker a known target, a bounded operation and an independent
check. Benchmark both an exact edit and a request to design a test for an
absent module. Verify the coordinator retains or narrows the latter. Score a
supplied patch as transcription and check the intended test failure separately.
Evidence: on 2026-12-18 the test fixture in `tools/swarm_bench.py` supplied
the assertion. Live tasks admitted as `test` required inferring missing APIs.

**[routing/stages] Score the swarm objective and worker tasks separately.**
Resolve the profile once per swarm. Test simple tasks inside complex projects
and short requests that require implementation. Check the actual pool and
host returned by the gateway. Report profile, tier and worker-role errors
separately because multiple tiers can map to the same pool.
Evidence from the 2026-12-16 live trials (#122, implementation 470855e)
showed correct profile choices alongside routine jobs sent to fast workers.

**[routing/benchmark] Freeze the prompt and reserve unseen cases.**
Record the rendered criteria, model revision, precision, decoding settings
and output format for each run. Compare adapters against the same base with
the same prompt. Count invalid answers and heuristic fallbacks. Keep tuning
examples separate from the final evaluation and report warm and cold latency.
In the 2026-12-16 paired evaluation (#122), two extra correct tier choices
in 200 cases came with one more profile error and higher median latency.

**[models/compatibility] Verify the exact inference path before switching.**
Track download, load, valid inference and live routing as separate milestones.
Test the expected response schema and confirm which classifier handled the
request. Keep a working fallback until the replacement passes. Check resident
memory with the classifier, cache and OS reserves included before a load.
Match the coordinator evaluator against the real controller snapshot.
Test resident reuse, cold admission and uncertain activity. The 2026-12-19
fixture requested a cold evaluator on a busy engine when identity lookup
failed.
In the 2026-12-16 compatibility trials (#122), a loaded classifier refused
all 40 native decisions despite working with its dedicated readout.

**[swarm/capacity] Measure correct completions per minute under shared load.**
Compare fixed batches on each host, mixed models on one host and split work
across hosts. Check output validity, per-slot context, tail latency, memory
pressure and swap before raising limits. Repeat at several concurrency levels.
Report the tested range. An abbreviated passing probe only establishes a
lower bound. Check the same explicit pool under each default profile.
A two-worker smoke test on 2026-12-19 passed every sample but reported
failure against eight advertised slots. Changing the default also changed
the explicit pool's capacity in a separate fixture.
In the 2026-12-16 trials (#122), mixing models on one device reduced throughput
while splitting a structured extraction batch across hosts cut elapsed time.

**[routing/context] Compare the per-request window with a live slot.**
A launch context can be shared across several workers. The engine may round
the per-slot allocation. Prefer live slot sizes, use the launch flags as an
estimate and check both sides of the admission boundary. On 2026-12-20 a
profile advertised the entire allocation to each worker. Short edit trials
passed without exercising that limit.

**[routing/cold-start] Check simultaneous admissions before and after warmup.**
A burst can preview one cold slot many times while the engine loads.
Keep cold approval specific to the model and placement. Test that qualified,
already-loaded peers can still serve the same model while the first host
is full. Track first and last token overlap separately from active leases.
The 2026-12-20 cold burst queued behind a single host despite spare capacity.

**[swarm/accounting] Reconcile the entire parent session.**
Include preparation, continuations, recovery and acceptance. A single trace
can omit later notifications. Compare a prepared workload separately from
a request that requires the coordinator to plan it. In the 2026-12-20 trial
the first trace excluded most of the coordinator's estimated cost.

**[models/precision] Keep precision visible and engine IDs stable.**
Check the weight metadata for each placement before grouping models under
one alias. Give independently routed precisions separate aliases and update
tier, fallback, profile and pool references together. Recheck explicit calls.
The 2026-12-16 inventory found two different precisions behind one logical
name (e782c32). Higher precision did not consistently improve routing.

- **[skills/discovery] Install once and verify the source.** A client may
  search both its private skills folder and `~/.agents/skills`. Mirroring
  Cuttle into both caused six Pi collision warnings and let stale private
  copies shadow upgrades. Use the shared directory by default for installs,
  upgrades and install prompts. Reserve `--dest` for an explicit destination.
  Compare entire trees before moving old copies outside discovery, preserve
  custom files, then check the resolved paths and startup warnings in a fresh
  client. A count of six commands alone can hide six skipped duplicates.
  Check the installed bridge, worker definitions and guards from an unrelated
  project. Compare status, dry-run and actual repair. A 2026-12-19 fixture
  still reported a configured client after its swarm bridge was removed.
