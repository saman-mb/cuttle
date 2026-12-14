# dispatch-contract — pi-subagents fanout

One cuttle run lost three of six `subagent` calls before a single worker started. Every
failure was a dispatch-shape error; the cluster served fine. Get the shape right once.

## The shapes

### 1. Event-Driven Async Slots (default for interactive Brain↔Workers)

Launch up to `recommended_workers` **separate** `async: true` `subagent` calls in one
turn. `pi-subagents` natively wakes the Brain the instant *any* worker completes (zero
cron/polling, zero wave barrier), and `timeoutMs` + `checkpointBeforeDeadlineMs`
guarantee stalled workers checkpoint and wake the Brain automatically:

```js
// Issue up to recommended_workers parallel calls in one turn:
subagent({
  agent: "worker",
  task: "<6-field brief or path>",
  model: "gateway/pool/local-coder",
  async: true,
  cwd: "/abs/worktree",
  options: { timeoutMs: 600000, checkpointBeforeDeadlineMs: 60000 },
})
```

### 2. Scripted Rolling Pool (`workflow: true` with `runs.run` + `Promise.race`)

When running a scripted workflow (`workflow: true`, chunked under 48 spawns), use
`runs.run` + `Promise.race` with plain helper functions (no nested `async` arrows) so
finished slots immediately pull the next queued or backfill task. For self-contained
`writer → review` pipelines, `runs.lanes([...])` is also supported:

```js workflow
const maxParallel = Math.max(1, args.maxParallel || 1);
const queue = [...args.tasks];
const pending = [];
const results = [];

function launchNext() {
  if (queue.length === 0) return false;
  const item = queue.shift();
  const key = item.key || ("slice-" + results.length + "-" + pending.length);
  const p = runs.run(key, {
    agent: item.agent || "worker",
    task: item.task,
    model: item.model || "gateway/pool/local-coder",
    label: item.label || key,
  }).then((res) => ({ key, res }));
  pending.push({ key, promise: p });
  return true;
}

while (pending.length < maxParallel && launchNext()) {}
while (pending.length > 0) {
  const done = await Promise.race(pending.map((c) => c.promise));
  const idx = pending.findIndex((c) => c.key === done.key);
  if (idx >= 0) pending.splice(idx, 1);
  results.push(done.res);
  launchNext();
}
return results;
```

### 3. Unattended Backlog (>4 tickets)

Use `cuttle swarm init` + `cuttle swarm run` (Rust work-stealing runner with AIMD
concurrency scaling against `/capacity`, reusable warm worktrees, and 5m/8-turn
zero-edit circuit breaker).

### 4. One-shot parallel wave (tiny batches only)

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
