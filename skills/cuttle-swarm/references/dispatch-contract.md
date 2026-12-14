# dispatch-contract — pi-subagents fanout

One cuttle run lost three of six `subagent` calls before a single worker started. Every
failure was a dispatch-shape error; the cluster served fine. Get the shape right once.

## The shapes

### 1. Event-Driven Async Slots (default for interactive Brain↔Workers)

Launch up to `recommended_workers` **separate** `async: true` `subagent` calls in one
turn. `pi-subagents` natively wakes the Brain the instant *any* worker completes (zero
cron/polling, zero wave barrier). Use the 3 role presets below:

```js
// Scout (read-only recon — fast, bounded by toolBudget, never killed at 5m):
subagent({
  agent: "scout",
  task: "<6-field brief; no cargo test/builds>",
  model: "gateway/pool/local-fast:off",
  async: true,
  cwd: "/abs/repo",
  options: { toolBudget: { soft: 8, hard: 12 }, timeoutMs: 1200000 },
})

// Author / Doer (writer — generous 30m backstop, 2m checkpoint, no hard toolBudget):
subagent({
  agent: "worker",
  task: "<6-field brief or path>",
  model: "gateway/pool/local-coder:low",
  async: true,
  cwd: "/abs/worktree",
  options: { timeoutMs: 1800000, checkpointBeforeDeadlineMs: 120000 },
})

// Reviewer (cross-family gate — bounded by toolBudget):
subagent({
  agent: "reviewer",
  task: "<review brief>",
  model: "gateway/pool/local-review:medium",
  async: true,
  cwd: "/abs/repo",
  options: { toolBudget: { soft: 10, hard: 16 }, timeoutMs: 1200000 },
})
```

### 2. Unattended Headless Batch (`cuttle swarm run`)

For unattended overnight batches, use `cuttle swarm init` + `cuttle swarm run` (Rust
work-stealing runner with AIMD concurrency scaling against `/capacity`, reusable warm
worktrees, and 5m/8-turn zero-edit circuit breaker).

### 3. One-shot parallel wave (tiny batches only)

Reserve `workflow: "parallel"` strictly for small one-shot waves where total tasks ≤
`max_parallel` and no follow-up or backfill work exists (it suppresses Brain wakeups
until every child finishes):

```js
// one-shot wave (pool/local-coder required when pools are configured; Cuttle's deterministic scheduler spreads load across hosts/backends)
subagent({
  workflow: "parallel",
  args: { tasks: [
    { agent: "worker", task: "<6-field brief>", model: "gateway/pool/local-coder", label: "slice-a" },
  ] },
  cwd: "/abs/worktree",
})
```

```js
// script workflow: one ```js workflow fenced block in the reply, then:
subagent({ workflow: true, args: { ... }, cwd })
```

- A `workflow` string **containing `/`** is a script file path. **Any other string** is a
  named resource (`"parallel"`, `"review"`, ...).
- A JSON task list passed as `workflow` is read as a name/path and dies in the parser
  (`Unexpected token 'o', ... is not valid JSON`). Put tasks in `args.tasks`.
- `workflow: "parallel"` without `args.tasks` is a validation failure. `args.tasks` must
  be a non-empty array.
- Legacy top-level `tasks` / `chain` / `parallel` are rejected unless workflow scripts
  are disabled. Do not use them.
- `cwd` goes on the outer request. There is no per-step `cwd`.
- Every task item names `agent` explicitly; `worker` is the packaged implementation agent.

## The 16 KiB ceiling

`args` is capped at 16 KiB of encoded JSON (also 64 items per array, depth 8, 16 fields
per object). Six inline briefs hit it: `workflow args exceed 16384 bytes`, nothing ran.

- Write each brief to `.agents/briefs/<run-id>/<slice>.md` and put only the **path** plus
  the six field headings in `task`.
- Inline briefs are fine for a small wave; the moment a brief carries a contract excerpt,
  file list, or code anchors, write it to a file.
- Inside a script, join long text as an array with `"\n"` instead of one giant literal.

## Read the failure kind before reacting

`workflow.failureKind` is `validation`, `script`, `child`, `return-serialization`,
`timeout`, `detached-child`, or `runtime`.

- `validation` → the host rejected the request before any child ran. Fix the dispatch; do
  not rebind models, do not report a cluster problem.
- `child` → one worker failed. Re-dispatch that slice per the failure-handling rules.
- `runtime` → host/cwd/infrastructure. Report it; do not silently switch execution modes.

## Backlog & Rolling-Pool Execution

For >4 tickets or long-horizon backlogs, prefer `cuttle swarm init` + `cuttle swarm run` (zero wave barriers, zero 64-spawn cap, reusable warm worktrees, and 5m/8-turn zero-edit circuit breaker).

For interactive `pi-subagents` sessions that cannot use `cuttle swarm run`, replace `workflow: "parallel"` wave barriers with a `Promise.race` rolling worker pool in `workflow: true` (chunked under 48 spawns per run) so finished slots immediately claim the next ticket via `cuttle swarm next <run-id> --slot <slot>` and `cuttle swarm complete`.

## Prove the model served

Before every wave (pools configured): snapshot `GET /healthz`, send one tiny probe
task bound to the pool, re-read. Gate passes only if the response carries
`x-cuttle-pool` (pool responses also include `x-served-model`, `x-cuttle-host`,
`x-cuttle-backend`, `x-cuttle-etc-ms`) AND `passthrough` did not increment.
A named model answering the probe is a FAIL — it means dispatch resolved the pool
to a member model and took the explicit path (no ETC spread, affinity-pinned);
rebind with the pool id verbatim and re-probe. Do not fan out on a failed gate.
A result served by a different model than bound is labelled "served by <model>"
and is not counted as local work.
