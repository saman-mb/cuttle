---
name: cuttle-swarm
description: Orchestrate parallel local workers on the live cuttle cluster. Three modes — light ("/delegate", "delegate this", "use local workers", "let the local models do the work"), full ("/swarm", "swarm this", "run a swarm", "use the hive"), and backlog ("cuttle swarm run") — driven by a continuous rolling worker pool where the Brain plans, reviews, merges, and continuously refills cluster capacity without wave barriers.
---

# cuttle-swarm — cluster-bound parallel delivery

Deliver work as parallel agents bound to the live cuttle cluster: a coordinator (you) never
writes implementation code. Workers run in parallel, each pinned to a local pool
(or a named local model when no pool is configured).
Pick the mode first — they share Phase 0 and the guard rules, and differ only in how much
ceremony the work justifies.

| Mode | When | Phases |
|---|---|---|
| **light** (a.k.a. delegate) | bounded, 1–4 independent tasks; no delivery gate | 0 → L1 → L2 |
| **full** (swarm) | single multi-file feature, needs spec + review gate | 0 → 1 → 2 → 3 → 4 |
| **backlog** (work-stealing) | >4 tickets or "finish N tickets until done"; zero wave barriers | 0 → Scout → Brain → `cuttle swarm run` |

Requires the `pi-subagents` tool (parallel workflow fanout with per-child model routing).
In harnesses without it, follow the same phases manually and say so.

The dispatch shape, the 16 KiB `args` ceiling, and the brief/ownership mistakes already
paid for in real runs are in `references/dispatch-contract.md` and
`references/field-notes.md`. Read both before the first dispatch.

## Non-negotiables

1. **Coordinator never codes.** You slice, dispatch, arbitrate, report. Implementation
   happens only in author children.
2. **Cluster state binds the workers.** Scout, authors, and the reviewer bind to models
   discovered at runtime from `cuttle status --json` and `cuttle model list`. Never
   hardcode model ids into dispatches; never assume a worker model is loaded.
3. **Workers use local capability pools, never `auto`,** a tier name, or `cuttle/auto` — `auto`
   can route a hard subtask to the cloud. When capability pools (`pool/local-coder`, `pool/local-fast`) are configured in
   `GET http://127.0.0.1:4000/schedule` or `~/.pi/agent/models.json`, **workers bind the pool**
   (`gateway/pool/local-coder` for authors/implementation, `gateway/pool/local-fast` for scout/fast tasks) —
   a named local model is only for when **no pool is configured**: Cuttle's deterministic physics-ETC lease scheduler (`:4000`) automatically
   spreads concurrent workers across all healthy hosts/backends (`studio/omlx`, `studio/mtplx`, `framework/llama_swap`) with
   per-session KV-cache affinity, so you do not hand-balance models/hosts.
   **Pass the pool id verbatim as the worker's model** (`pool/local-coder`, not a
   resolved member like `qwen4-35b`): a named model takes the explicit-model
   path, which bypasses the lease scheduler entirely (affinity-pinned to one
   host, no ETC spread). **Verify engagement after the first worker call:**
   `GET http://127.0.0.1:4000/healthz` — if `passthrough` incremented for worker
   traffic, the pool was bypassed; rebind and redispatch, do not hand-balance.
   The coordinator is this harness session; the
   user already chose its model, so never rebind it from the cluster and never block
   because Cuttle has no cloud model.
4. **Never work around a cuttle guard.** A 409 busy, memory ceiling, or context-window
   error is reported to the user, not retried around. Never unload, kill, or restart
   anything to make room.
5. **Two review rounds, then stop.** A third blind repair round is forbidden; escalate.
6. **Disjoint file ownership plus one worktree per parallel author where git allows.**
   Two authors never own the same file, so integration does not conflict. Worktrees
   keep parallel edits and test runs off the main working tree. Full mode does this
   whenever the Phase 2 preconditions hold. Light mode does it only when two or more
   workers write files and those preconditions hold.
7. **Check who actually answered.** A local worker can fall back to a cloud model. Report
   any result served by a different model; do not count it as local work.
8. **Maximize cluster capacity continuously (Brain vs. Workers).**
   - **Never sit at 1 active worker while parallelizable work exists.** Target
     `recommended_workers` from `GET http://127.0.0.1:4000/capacity` continuously — not
     just at wave start.
   - **Zero wave barriers (rolling refill):** Never wait for an entire wave to drain
     before reviewing, merging, or dispatching the next slice. As soon as any worker
     finishes, immediately hand its output to review/merge and backfill the freed slot
     with the next ready slice.
   - **Brain vs. Workers:** The Brain (coordinator) exclusively plans, slices, reviews,
     merges, triages failures, and refills slots *while workers are active*; local
     workers execute scoped slices in parallel.
   - **Tail-drain backfill:** When the critical path narrows below `recommended_workers`,
     backfill idle slots with independent high-value work (unit tests for
     already-merged slices, cross-family reviews of landed commits, docs/changelog
     updates, or pre-scouting the next backlog item) instead of idling at 1/N.
   - **Merge-queue backpressure:** If trunk verification fails on a merged slice, pause
     *merges* (not read-only scouts/reviews) while the Brain fixes or reverts so active
     workers never rebase onto a broken trunk.

## Run state

Full mode always writes a run file. Light mode writes one only when it dispatches
2 or more workers. The file is `.agents/runs/<YYYYMMDD-HHMMSS-slug>.json`
(`schema_version` 1). Only the coordinator writes it. Schema, enums, the atomic
write, checkpoints, and the resume rule are in `references/run-state.md`.

Write atomically: JSON to a temp file in the same directory, then `mv` it over the
run file. Bump `updated_at` and append one `checkpoints` entry on every write. A
crash must not leave half a JSON file.

Before the first write in a git repo, append any missing lines to
`.git/info/exclude` (create it if `.git/info/` exists and the file does not):

```
.agents/runs/
.agents/worktrees/
.agents/dream/
```

Do not edit a committed `.gitignore` unless the user asks. If there is no `.git`
directory, skip the exclude step. The run file is state, not a transcript: no chat
history, no secrets, and no model output beyond handoff summaries and review
defects. Model fields record whatever `cuttle model list` or the response body
reported at runtime.

## Phase 0 — bind roles to the cluster

**Resume check.** Before binding, list `.agents/runs/*.json` and follow the resume
rule in `references/run-state.md`. Do not dispatch until it finishes.

**The coordinator is this harness session,** or the `planner` override the user set in
`~/.cuttle/swarm-roles.json`. The cluster lists workers, not your own model.

- A `running` file means the session died mid-run. Offer, don't act: "Found
  unfinished run `<run_id>` at `<phase>` (<n>/<m> slices handed off, review round
  <r>). Resume from the last checkpoint, or start fresh?" Several `running` files:
  list every `run_id` with its `updated_at` and let the user pick. Never auto-expire
  a run.
  - **Resume:** re-read the contract at `spec_path`. Keep the recorded `binding`
    when those models are still eligible in `cuttle status --json` and
    `cuttle model list`; otherwise rebind by the rules below and checkpoint the
    change. Continue from the first incomplete step. Slices that are not
    `handed_off` are re-dispatched with the same ownership and the same worktree
    or branch. All slices handed off but not integrated → Phase 3 integration.
    Integrated, with review round 1 `CHANGES_REQUESTED` → the round-2 repair only.
    The round count is `review_rounds` in the file. Resume cannot grant a third
    round.
  - **Start fresh:** mark the old file `blocked` with checkpoint
    `superseded by <new run_id>`, and leave its worktrees for inspection.
- `blocked`: mention it in one line. Resume only if the user says the blocker is
  resolved.
- `exhausted`: never resume it and never treat it as `accepted`. Report it as
  escalated. It continues only through Attack-the-Premise with the user (rebind
  or amend), as a new decision.
- `accepted`: ignore it for resume.
- Unreadable or invalid JSON: report the path, do not delete it, and start fresh
  only if the user agrees.

A new full run does not create the run file here. Create it when the contract is
approved (Phase 1). A Phase 0 write happens only when resuming, and only to record
`resumed` or a rebind. Do not move `phase` backward.

1. Run `cuttle local`, `cuttle status --json`, and `cuttle model list`. These bind the
   workers only. Note which models are loaded and on which backend/host each lives.
   When pools are configured, fire `POST http://127.0.0.1:4000/pools/local-coder/warm`
   asynchronously right away so cold remote backends warm in parallel while you plan
   and slice.
2. If `~/.cuttle/swarm-roles.json` exists, it wins. Schema (all optional; light mode reads
   only the first five keys):

   ```json
   {
     "planner": "<optional harness override>",
     "workers": ["<local model id>", "..."],
     "max_parallel": 2,
     "max_self_checks": 2,
     "max_fix_rounds": 2,
     "scout": "<model-id>",
     "authorSlice": "<model-id>",
     "authorCore": "<model-id>",
     "reviewer": "<model-id>",
     "families": {"<family-prefix>": ["<model-id>", "..."]}
   }
   ```

3. Otherwise bind by these rules, in order:
   - **coordinator / planner** → this harness session, or the `planner` override, recorded
     above. Never replace it with a model from the cluster.
   - **solo-model host constraint** → never schedule smaller parallel subagents onto a host actively serving a solo model (>60% host RAM, e.g. a 181 GB model on a 256 GB host) or they will evict each other. Keep parallel local authors/reviewers on non-solo hosts or secondary engines.
   - **families**: infer from model-id prefixes (e.g. `glm-*` → glm family, `qwen*` → qwen,
     `inkling*` → inkling, `muse*` → muse, `bonsai*` → bonsai). Two models share a family when their prefixes match.
   - **scout / wiki** → `gateway/pool/local-fast` when pools are configured; otherwise the smallest/fastest local model (fewest GB in `cuttle model list`, e.g. on an auxiliary engine so it never evicts authors).
   - **author-\<slice\>** → `gateway/pool/local-coder` when pools are configured (the scheduler spreads authors across hosts/backends — do not hand-pick a named model per author, that bypasses it). No pool configured → a strong local coder, spread across distinct backends/hosts so parallel authors don't stack on one GPU.
   - **author-\<core\>** → `gateway/pool/local-coder` when pools are configured; otherwise the strongest non-solo local coder available (or strongest coder on a dedicated host).
   - **reviewer** → a model from a **different family than the authors**. This is the whole
     point: same-family self-review has blind spots. If a bound local model is currently idle/unloaded and fits within host headroom, load it via `cuttle model load` (or let router auto-ensure load it); never silently review with a same-family model.
4. **Gate a cloud-bound reviewer on a live WAN probe.** The coordinator never comes from
   the gateway, but the reviewer can be bound to a `gateway/cloud-*` model. Before that,
   verify the path is healthy: `ping -c 3 <default gateway>` (LAN hop) and
   `ping -c 3 <provider host>` (WAN hop). Both should be well under 100 ms; seconds mean
   the link is degraded, and a 10 s provider connect timeout will then kill the run
   mid-review even though every *local* lane is green — LAN peer-to-peer can be healthy
   while the gateway link is not. On a slow or dead probe, bind the reviewer to a
   cross-family local model, say why in one line, and continue. Never silently review
   through a dead link.
5. State the binding to the user in 1–3 lines before dispatching.

   Light mode binds `planner` + `workers` (and the numeric caps). Bind workers as
   **local models only** — the bound pool when pools are configured (non-negotiable 3);
   otherwise models already loaded, spread across different hosts or engines. **Never a worker:** a cloud model, a solo model
   (needs more than 60% of its host's memory), or any model on a host serving a solo model.
   The planner is this session; there is no cloud-model requirement and no reason to
   block when Cuttle has none. **Local-only mode does not block a provider-bound
   reviewer:** it removes cloud models from the *gateway*, while a reviewer on the harness
   provider (`xai/…`, `opencode-go/…`) never touches the gateway. With local-only on, bind
   such a reviewer to a **provider-qualified** model, never a `gateway/cloud-*` name — the
   gateway rejects it.
   Defaults: `max_parallel` = `pools.local-coder.recommended_workers` from `GET http://127.0.0.1:4000/capacity` (oversubscribed ~1.5x–2x over `hardware_slots` backed by Cuttle's work-conserving KV-warm priority queue, floor `hardware_slots`, never capped at a flat 6), `max_self_checks` 2, `max_fix_rounds` 2.

## Backlog path — continuous work-stealing (Scout → Brain → Doer)

Use **backlog** mode whenever the goal has >4 tickets or asks to work through a backlog until done:
1. **Pre-warm & probe:** Warm `pool/local-coder` via `POST http://127.0.0.1:4000/pools/local-coder/warm` and inspect `GET http://127.0.0.1:4000/capacity`. Verify `x-cuttle-pool`, `x-cuttle-direct: true`, and `/healthz` `pool_routed` increment (`passthrough` does not).
2. **Scout (`pool/local-fast`, `thinking: off`):** Fan out parallel read-only scouts to gather `gh issue view`, file line counts, structs/derives, symbol maps, and test commands into `.agents/swarm/<run-id>/facts/<ticket>.md`.
3. **Brain (Coordinator):** Read the compact Scout facts and write **Execution-Ready Work Orders** (verified paths, exact signatures or line-range split maps, exact `<30s` `verify_cmd`, disjoint `owned_files`, `depends_on`) plus a DAG JSON file. Never punt `gh issue view` or open-ended design questions to Doers.
4. **Doer (`cuttle swarm run`):** Initialize and run the deterministic Rust work-stealing engine:
   - `cuttle swarm init --run-id <run-id> --tickets <dag.json>` (lints work orders and rejects vague briefs)
   - `cuttle swarm run <run-id>` (headless `pi -p -ne --no-mcp --thinking low`, reusable warm worktrees with per-slot `CARGO_TARGET_DIR`, AIMD concurrency scaling against `/capacity`, 5m/8-turn zero-edit circuit breaker, automatic multi-turn straggler migration, pipelined fast-forward merge).
   - Monitor or resume with `cuttle swarm status <run-id>`, `cuttle swarm resume <run-id>`, and `cuttle swarm clean <run-id>`.

## Light path — bounded tasks, no gate

Use when the work splits into independent tasks and nothing needs a delivery gate. No spec
file, no approval step, no reviewer.

**L1 — plan and brief.** Read the request and the files it touches. Split into as many
independent tasks as the file boundaries allow, up to `max_parallel` — and fill the
slots: if the natural slices number fewer than `max_parallel`, split finer
(per-module, per-test-group, docs/changelog, verification-only tasks) and/or add
scout/research workers until the wave reaches `max_parallel` or the remaining work
genuinely cannot parallelize. State `<slices>/<max_parallel>` in the binding
statement; any under-fill gets a one-line reason there, not silence afterwards.
A truly indivisible task may still run solo — say so explicitly.
Every worker gets the `references/worker-briefs.md` template verbatim, with the contract
line replaced by the concrete inputs it needs (it cannot see your history).

**L2 — dispatch, check, verify.**
- Pin each worker to `gateway/pool/local-coder` (required when pools are configured;
  a named local model only when no pool is configured):

  | Harness | How |
  |---|---|
  | Pi with `pi-subagents` | per-child `model`: `gateway/pool/local-coder` (or `gateway/<local model name>`) |
  | OpenCode | subagent `model`: `litellm/pool/local-coder` (or `litellm/<local model name>`) |
  | Claude Code | subagent definition naming the local cuttle pool or model explicitly |
  | No per-subagent model | headless worker or `POST /v1/chat/completions` with `model: "pool/local-coder"`, all context in the brief |

- **Role-specific dispatch profiles (never kill productive writers at 5m):**
  - **Scouts (read-only):** `agent: "scout"`, `model: "gateway/pool/local-fast:off"`, `options: { toolBudget: { soft: 8, hard: 12 }, timeoutMs: 1200000 }`. Forbid `cargo test` / builds inside scouts; batch reads and write facts cleanly.
  - **Authors / Doers (writers):** `agent: "worker"`, `model: "gateway/pool/local-coder:low"`, `worktree: true` (when git allows) + disjoint `owned_files`, `options: { timeoutMs: 1800000, checkpointBeforeDeadlineMs: 120000 }` (never a tight 5m kill; never a hard `toolBudget` on writers).
  - **Reviewers (optional cross-family gate):** `agent: "reviewer"`, `model: "gateway/pool/local-review:medium"`, `options: { toolBudget: { soft: 10, hard: 16 }, timeoutMs: 1200000 }`.
- Run up to `max_parallel` concurrently via **event-driven individual `async: true`
  slot launches** (up to `recommended_workers` separate `subagent` calls in one turn) —
  never bundle a full batch inside one `workflow: "parallel"` call, which suppresses
  Brain wakeups until the slowest straggler finishes. No cron or polling is needed:
  `pi-subagents` natively wakes the Brain the instant *any* individual async worker
  completes. On each wakeup, immediately review/merge the finished slice and dispatch
  the next queued or backfill slice into the freed slot. (For unattended overnight
  batches, use `cuttle swarm run`.)
  Agents are turn-bound (generate → tool → generate), so wall-clock cluster throughput
  scales with active worker count, not per-call speed.
- **Pool-engagement gate (pools configured):** snapshot
  `GET http://127.0.0.1:4000/healthz`, verify on the first worker response(s) that
  `x-cuttle-pool` is present AND `passthrough` did not increment (without serially
  stalling the entire cluster behind a single slow probe on warm pools). Either
  failing means workers are on the explicit-model path (named model, affinity-pinned,
  no ETC spread): rebind the dispatch to the pool id verbatim and re-probe.
  (A named model serving a probe is a FAIL under this gate, not a pass — do not
  accept `model@host` in the body as evidence of correct routing.)
- A result served by a different model than bound is labelled "served by <model>",
  not counted as local work (non-negotiable 7).
- Check each report against its brief; send failures back to the same worker with precise
  fixes, at most `max_fix_rounds` times, then finish it yourself or ask the user.
- To stop a local worker falling back to the cloud, tell the user to drop cloud entries from
  that model's `routing.fallbacks` and run `cuttle apply`. Never edit config yourself.

**Report:** under 10 lines — what was done, planner and worker models, who served each
worker, check results, anything refused or escalated. Plus one utilization line from
the router (`GET http://127.0.0.1:4000/telemetry`): per-node request counts from
`recent_requests` and peak `active_count` observed. A healthy host with zero served
requests must be explained in that line (pool bypass? affinity? no demand?).

**Run state and worktrees (light mode).**

- Write a run file only when you dispatch 2 or more workers. Follow
  `references/run-state.md`. Create it at L2 (`mode` `light`, `phase`
  `L2-dispatch`, `spec_path` null). Update each worker on hand-off or failure.
  Set the terminal `status` when L2 ends. One worker, or none: do not create a
  run file.
- Do not create worktrees by default. Create them when 2 or more workers
  write files and the Phase 2 preconditions hold — **mandatory** for compiled whole-crate repos (e.g., Rust) where disjoint files still share a build unit. Otherwise they share the cwd.
  Owned files stay disjoint whenever more than one worker writes.
- When you do use worktrees, follow the Phase 2 create rules and the Phase 3
  merge rules, then the Phase 4 cleanup rules for that terminal status. Do not
  set `phase` to `4-writeback` in light mode. Light mode still has no review gate.

## Phase 1 — lock the spec (grill-spec)

Follow `references/grill-spec.md`. Never ask the user what code, docs, or a quick probe can
answer. Output is a 30–60 line acceptance contract at `.agents/specs/<YYYYMMDD-feature-slug>.md`.
Present it to the user for approval. No contract, no swarm.

At the start of this phase, append any missing `.git/info/exclude` lines (see Run
state). Do not edit a committed `.gitignore` unless the user asks.

When the user approves the contract, create the run file if this is not a resume
of one that already exists. Set `phase` to `1-spec`, `status` to `running`,
`mode` to `full`, `spec_path` to the contract, `target_branch` to the branch you
will integrate onto, and `binding` from Phase 0. Checkpoint event:
`contract approved`. An unapproved spec leaves no run file. Leave `base_commit`
null until Phase 2.

## Phase 2 — fan out authors

Follow `references/worker-briefs.md`: every child gets the 6-field brief verbatim
(JOB / INPUT & OWNED FILES / REUSE & NEVER / DONE WELL / HANDOFF / ESCALATE IF), with its
OWNED FILES disjoint from every other author's. The INPUT block includes a
`WORKTREE:` line. Dispatch authors via **event-driven individual `async: true` slot
launches** (up to `recommended_workers` separate `subagent` calls in one turn, with
`timeoutMs` + `checkpointBeforeDeadlineMs`, never bundled in `workflow: "parallel"`),
or `cuttle swarm run` for >4 tickets, so each completion wakes the Brain immediately
without cron/polling and freed slots pull the next ready or backfill slice. If the
spec's slices number fewer than `max_parallel`, split slices finer along the spec's own surfaces (module/test-group boundaries) and/or add
scout/verification/test-backfill authors to fill the slots — state
`<slices>/<max_parallel>` in the binding statement, with a one-line reason for any
under-fill. Verify the L2 pool-engagement gate on the first response(s). Authors run
only their domain's local tests with a hard ≤30s timeout; they never run full builds or
the full suite.

**Worktrees.** Before dispatch, set `base_commit` to the current HEAD sha and
confirm `target_branch`. Create one worktree per parallel author when all of
these hold:

- `git rev-parse --is-inside-work-tree` succeeds.
- `git status --porcelain` shows no modified or staged tracked files. Untracked
  files are fine.
- `git worktree` is available.

For each slice:

```bash
git worktree add .agents/worktrees/<run-id>/<slice> -b swarm/<run-id>/<slice> <base_commit>
```

Set `isolation.mode` to `worktree` and `isolation.fallback_reason` to null.
Record each slice's `owned_files`, `worktree`, `branch`, and `status` `pending`
in the run file before dispatch.

Each author gets its absolute worktree path on the `WORKTREE:` line. It edits
only its owned files there, runs only that slice's tests, and on handoff commits
those owned files on its slice branch. The main working tree and the target
branch stay unmodified while authors run. On each handoff or failure, update
that worker's `status`, `attempts`, `last_served_model`, `checks`, and
`handoff_commit`. A write outside the owned list is a failed handoff: set
`status` to `failed` and do not integrate that slice.

**Fallback.** If this is not a git repo, the tree is dirty, worktree creation
fails, or the harness cannot point a worker at another directory, use the
shared cwd and disjoint file ownership. Set `isolation.mode` to `disjoint-files`
and `isolation.fallback_reason` to a short reason. Say that in one line on the
binding statement and again in the final report. Never stash, reset, or discard
the user's uncommitted changes to get a clean tree. In this mode the `WORKTREE:`
line is `shared cwd` and authors do not commit.

Model loading is the router's job: name the bound pool per child (verbatim pool id,
non-negotiable 3) and let cuttle's ensure path load it (respect `wait_ms`). A refusal
is reported, not routed around.

## Phase 3 — pipelined integration + cross-family review

Pipeline each slice as soon as its author hands off — do not idle the cluster waiting
for the slowest straggler before starting integration and review:

1. **Integrate.** When `isolation.mode` is `worktree` and every slice is
   `handed_off`, merge from the main working tree on `target_branch`. Check that
   branch out only when the tree is still clean and the checkout discards
   nothing. Merge each slice branch with `git merge --no-ff`: `author-core`
   first when that slice exists, then the rest in run-file order. Disjoint
   ownership means there should be no conflicts. A conflict is an ownership bug
   or a stray edit: `git merge --abort`, set `status` to `blocked`, keep the
   worktrees, and report. Do not continue to review.
   When `isolation.mode` is `disjoint-files`, the edits are already in the shared
   tree. Do not invent branches.
   Fill `integration.merged_slices` and `integration.conflicts`.
2. The reviewer child runs **exactly one** integration verification on the
   integrated target branch: typecheck plus affected-scope tests only, hard
   60–90s cap. Never the full suite, never unbounded. It reads `workers[].checks`
   from the run file (see `references/strict-review.md`). Record the command,
   result, and duration on `integration.verification`.
3. The reviewer scores the diff against `references/strict-review.md` with its bound
   cross-family model. Verdict format is fixed:
   `<PASS|CHANGES_REQUESTED|ESCALATE> [round/2] score: XX/100`.
   Emit each defect so it maps to `{severity, file_line, code, action}`. Append
   the round, score, verdict, and defects to `review_rounds`.
4. Below 90 or any Blocker/Major → reviewer sends precise fixes to the owning author
   (round 2/2). Set those workers to `fixing`. In worktree mode the author repairs
   in its own worktree, commits on its slice branch, and you merge that branch
   again. Still below 90 → **ESCALATE**: set `status` to `exhausted`, stop, run
   Attack-the-Premise (see `references/strict-review.md`), rebind to a stronger
   model or ask the user. The round counter is the length of `review_rounds`.
   Never a third round, including after a crash resume.

## Phase 4 — write back and report

1. If a run file exists, set `phase` to `4-writeback` and `status` to the
   terminal value, then write the checkpoint (verify every open run file in `.agents/runs/` for this run is closed out before reporting):
   - `accepted` — final `PASS`, score ≥ 90, and no Blocker or Major.
   - `blocked` — waiting on the user or a guard. Causes: a contract amendment,
     an unresolved spec contradiction, a 409 or memory ceiling that stops
     progress, no eligible local worker, or a merge conflict.
   - `exhausted` — round 2 still below 90. This is ESCALATE after the 2-round
     fuse. Never report `exhausted` as `accepted`.
   Do this even when you stop early, as long as the file already exists. If the
   contract was never approved, there is no run file to update.
2. Clean up worktrees only when `isolation.mode` is `worktree`:
   - `accepted`: `git worktree remove <path>` for each slice, then
     `git branch -d swarm/<run-id>/<slice>` for branches that are merged, then
     `git worktree prune`. If remove or delete refuses, stop that slice's
     cleanup and report the path. Never pass `--force`. Never delete a branch
     that is not merged unless the user says yes.
   - `blocked` or `exhausted`: keep the worktrees and branches. List their paths
     in the report.
3. Append root-cause lessons to `.agents/wiki/PITFALLS.md` in the fixed format
   (`- **[domain/topic]** Why: <root cause> | Rule: <never X, always Y>`); overwrite
   same-key entries, hard cap 30 entries, prune when over.
4. Report to the user: verdict, score, which models ran which roles, who served
   each result, files changed, verification result, isolation mode and any
   fallback reason, preserved worktree paths when you kept them, and a
   utilization line from the router (`GET /telemetry`): per-node request counts
   (`recent_requests`) + peak `active_count`. Healthy host at zero requests =
   explain it. Keep it under 15 lines.

## Failure handling

- Author child dies or hangs → collect its partial diff, re-dispatch the slice with the
  same ownership, note the failure in the report. When a run file exists, set that
  worker's `status` to `failed` and increment `attempts` before the re-dispatch.
- Full mode: a 409 or memory ceiling that stops progress sets `status` to
  `blocked` when a run file exists, then finishes through Phase 4 (`phase`
  `4-writeback`, worktrees kept). Do not retry around the guard.
- All models of a family exhausted/refuse → report; do not downgrade the reviewer to
  same-family without telling the user.
- Spec contradiction discovered mid-flight → authors ESCALATE per their brief; you amend
  the contract with the user before continuing.
- **Light path:** 409 busy or memory ceiling → report it; re-dispatch that one task to
  another eligible local worker once, and say so. If that re-dispatch also fails, or
  no eligible local worker remains, set `status` to `blocked` when a run file exists,
  and stop. Context too long (400) → split the brief or pick a worker with a larger
  context, else report. Worker hangs or dies → keep its partial result, re-dispatch
  once, note it. If `max_fix_rounds` is used up and the task still fails, set
  `status` to `exhausted` when a run file exists. Never send worker tasks to the
  cloud without asking.