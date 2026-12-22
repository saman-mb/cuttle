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
Use a separate working directory for each independent writer. Keep its scope
reserved during review without consuming a worker slot. In the 2026-12-20
live comparison, the same three edits ran together with sibling workspaces
and one at a time with a shared root. The queue must explain idle slots.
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

**[swarm/integration] Exercise manual verification through the end of the run.**
In a 50-file trial every assignment passed review, yet the coordinator
stopped before recording integration. Test the last manual verification as
well as automatic completion. A reminder should fire once if acceptance is
missing and stay silent after acceptance, cancellation or a pause.
Another trial marked six failing files verified and fixed them afterward.
Check the last reviewed target again on acceptance. Require fresh evidence
for a late edit and keep the original handoff for repair accounting.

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
Preserve partial edits and compare worker completion, independent verification
and final acceptance separately. In two 2026-12-20 trials all target and
companion files matched but one task still lacked verification. A late
acceptance after a failed attempt is a recovery even if no human edited it.
In a 2026-12-19 fixture a correct target digest hid an unrelated edit.
In another trial all behavior checks passed despite an unauthorized change
inside the target file. Compare the diff to the original request independently
of the worker brief. The coordinator can introduce an error during planning.

## Cluster & gateway behavior (cuttle as a product)

**[cluster/routing] Keep the original constraints on every attempt.**
Respect cooldowns. A capacity error permits only an eligible alternative
within the remaining deadline, before any output reaches the caller.
Check the actual model, host, engine, reservation and trace on both direct
and proxy paths. Let the scheduler own transport retries.
A 2026-12-19 fixture redirected a rejected job to an excluded host. On
2026-12-20 simultaneous cold admissions queued behind one host despite
spare capacity. Keep cold approval specific to the placement. Check that
an eligible warm peer can still serve the same model when the host fills.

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

**[ci/flaky] macOS CI: python `http.server` + `getfqdn` startup races block
daemon health tests.** Rule: when a daemon/health test fails only on macOS CI,
suspect this first. Evidence: commit `c0c0ad2` (outlast `getfqdn` startup block).

**[telemetry/false-signals] Don't trust a single 4xx/health blip as a real
failure.** Rule: correlate across traces before declaring a node down; probe
error causes were being swallowed into false "unreachable" hints. Evidence:
commits `9f039c0` (false 499 telemetry), `9c48e6b` (false unreachable/privacy
hints, Closes #106). Compare `cuttle netcheck` without a target against the
controller probe and pool capacity after a clean service-manager start.
Terminal-launched children can mask login-service permission failures.
On 2026-12-21 the terminal reached a peer that the restarted controller
could only reach after signing the same build with a stable identity.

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
Check for unchanged reads after a successful edit, including cycles across
tools. Changing results can be progress. On 2026-12-20 a looping worker had
already made the correct edit. Only recover it with independent proof of
the intended change and scope. A stop alone proves neither.

**[swarm/verification] Check the reference before retrying a batch.**
On 2026-12-21 a coordinator simulated six edits incorrectly, then rejected
six correct results. Use a file digest only from an independent, trusted
reference. Otherwise review the changes and test behavior. Preserve correct
work when a shared check fails and keep the failure visible.

**[swarm/readiness] Exercise the tools the job actually requires.**
Seed an existing disposable file for an edit probe. Check the exact change,
scope and actual worker route. Probe file creation separately when required.
Test from a clean project, then repeat with a valid receipt. A parent can
spend more turns on readiness than on the whole batch. In the 2026-12-20
trial a worker tried to create a file with an edit-only tool and repeatedly
failed before the coordinator changed roles. On 2026-12-21 a worker returned
the right challenge value plus a client-generated report. Disable extra
reports for exact probes and keep the challenge check strict. Avoid generic
completion markers in the exact-answer worker's own instructions too.

**[swarm/task-fit] Check what the worker must infer before dispatch.**
Keep discovery and test design with the coordinator when the interface is
undecided. Give a worker a known target, a bounded operation and an independent
check. Benchmark both an exact edit and a request to design a test for an
absent module. Verify the coordinator retains or narrows the latter. Score a
supplied patch as transcription and check the intended test failure separately.
Evidence: on 2026-12-18 the test fixture in `tools/swarm_bench.py` supplied
the assertion. Live tasks admitted as `test` required inferring missing APIs.

**[routing/benchmark] Evaluate both routing stages on held-out cases.**
Freeze prompts, settings and model revisions. Resolve the profile once per
swarm. Score worker tier, role, actual pool and host separately. Include
ambiguous cases, simple tasks inside complex projects, invalid answers and
heuristic fallbacks. Compare warm and cold latency against the same baseline.
On 2026-12-16 (#122), two more correct tier choices in 200 cases came with
one more profile error and higher median latency. Different worker tiers
could also share a pool and conceal an incorrect choice (470855e).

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

**[swarm/capacity] Measure useful throughput and actual overlap.**
Run fixed batches across hosts separately and together. Distinguish workers,
requests, simultaneous generation and verified completions per minute. Check
tail latency, pressure and swap at each width. On 2026-12-20 a short batch
filled all worker slots but only a fraction streamed together. Long outputs
exercised simultaneous generation. Neither trial substitutes for the other.
Check the explicit pool under each default. On 2026-12-19 a small smoke
test overstated coverage and changing defaults changed the explicit limit.

**[routing/affinity] Repeated instructions can hide separate sessions.**
Workers editing different directories can have identical first messages.
In a 50-task trial the fallback prompt key was the same for every worker.
Check that two tagged workers get separate placement histories, a follow-up
reuses its own history and explicit session headers still take precedence.
Count actual placements per turn when measuring cache reuse.

**[routing/context] Compare the per-request window with a live slot.**
A launch context can be shared across several workers. The engine may round
the per-slot allocation. Prefer live slot sizes, use the launch flags as an
estimate and check both sides of the admission boundary. Repeat after idle
unload, a fresh start and a settings change. On 2026-12-20 a profile offered
the full allocation to each worker. An unload erased a smaller measurement.
On 2026-12-21 the parallel flag came from a shared launch macro. Test
nested macros, overrides and an unresolved value before trusting a cold check.
Bound worker inputs and summarize large files. In run
`20261213-0200-h-bundle`, repeated reads exhausted the available context.

**[swarm/accounting] Reconcile the entire parent session.**
Include preparation, continuations, recovery and acceptance. A single trace
can omit later notifications. Compare a prepared workload separately from
a request that requires the coordinator to plan it. Give both runs the same
starting files, acceptance checks, model, reasoning settings and tool access.
Include unsuccessful attempts. Only compare savings for equivalent accepted
work. In the 2026-12-20 trials the first trace missed later turns and a
prepared batch skipped the cost of splitting the job. A retest with a
different coordinator established recovery only. In the next day's matched
short-edit trial, every delegated profile used more coordinator tokens than
solo. Compare complete sessions even when every output is correct.
Test a negative decision before readiness and again at launch. A profile
choice alone must never authorize even a disposable worker. In the same
trial, leaving a supervisor tool after a successful edit led a worker to
call it repeatedly. End one-file edits with a text-only turn.

**[swarm/accounting] Check the worker's file at handoff.**
A 50-assignment run reported the right number of repairs but attached one
to the wrong task. Compare each handed-off target with the file at review.
Keep declared rescues too, since the coordinator can supply a solution
before handoff. Treat a missing fingerprint as unknown quality. A repeated
completion must never replace the original handoff. Compare runs using
independent checks on the initial files as well as the integrated result.

**[swarm/coordination] Measure the work orders and review messages too.**
During a 50-task run, repeating each brief exhausted a single response
before dispatch. Use shared fields for repeated work. A group review
must retain per-task evidence and reject duplicate IDs without partially
updating the ledger. Exercise both review paths and compare complete
sessions, including the initial prompt, verification and repairs.
In the 2026-12-22 matched trials on `9d9030b`, even a perfect worker
handoff cost more coordinator tokens than solving the batch directly.
Give both sides the same checker and scripting tools. Count failed starts
and redundant inspections. A CLI ledger alone cannot launch workers.
When timing a session, discard any idle time before the final handoff
and wait for the coordinator to finish its review and accept integration.

**[models/precision] Keep precision visible and engine IDs stable.**
Check the weight metadata for each placement before grouping models under
one alias. Give independently routed precisions separate aliases and update
tier, fallback, profile and pool references together. Recheck explicit calls.
The 2026-12-16 inventory found two different precisions behind one logical
name (e782c32). Higher precision did not consistently improve routing.

**[skills/discovery] Verify what each client actually loads.**
Compare whole trees before archiving known duplicates. Preserve custom files.
Keep common skills shared and managed worker instructions private to a supported
client. Mirrored installs caused six Pi collision warnings even when six names
appeared. On 2026-12-20 the shared worker skill appeared in three clients
with only one compatible adapter. A development build listed zero skills
when the source checkout was unavailable. Check fresh and upgraded homes
without checkout access, including references and startup warnings.
Test provider configuration and worker readiness separately. A 2026-12-19
fixture still reported a configured client after its swarm bridge was removed.
Keep project lessons separate from the distributed skill.
