---
name: cuttle-swarm
description: Orchestrate parallel local workers on the live cuttle cluster. Two modes — light ("/delegate", "delegate this", "use local workers", "let the local models do the work") for bounded tasks with a cloud planner and self-checking local workers; full ("/swarm", "swarm this", "run a swarm", "use the hive") for multi-file feature delivery that locks a spec, fans out authors bound to distinct cluster models, and gates on a cross-family adversarial review.
---

# cuttle-swarm — cluster-bound parallel delivery

Deliver work as parallel agents bound to the live cuttle cluster: a coordinator (you) never
writes implementation code. Workers run in parallel, each pinned to a named local model.
Pick the mode first — they share Phase 0 and the guard rules, and differ only in how much
ceremony the work justifies.

| Mode | When | Phases |
|---|---|---|
| **light** (a.k.a. delegate) | bounded, independent tasks; no delivery gate needed | 0 → L1 → L2 |
| **full** (swarm) | multi-file feature, needs spec + review gate | 0 → 1 → 2 → 3 → 4 |

Requires the `pi-subagents` tool (parallel workflow fanout with per-child model routing).
In harnesses without it, follow the same phases manually and say so.

## Non-negotiables

1. **Coordinator never codes.** You slice, dispatch, arbitrate, report. Implementation
   happens only in author children.
2. **Cluster state is the source of truth.** Roles bind to models discovered at runtime.
   Never hardcode model ids into dispatches; never assume a model is loaded.
3. **Workers are named local models, never `auto`,** a tier name, or `cuttle/auto` — `auto`
   can route a hard subtask to the cloud. The coordinator may be a cloud model, a named one.
4. **Never work around a cuttle guard.** A 409 busy, memory ceiling, or context-window
   error is reported to the user, not retried around. Never unload, kill, or restart
   anything to make room.
5. **Two review rounds, then stop.** A third blind repair round is forbidden; escalate.
6. **Disjoint file ownership.** Two authors never own the same file. This is the isolation
   rule that replaces git worktrees.
7. **Check who actually answered.** A local worker can fall back to a cloud model. Report
   any result served by a different model; do not count it as local work.

## Phase 0 — bind roles to the cluster

1. Run `cuttle local`, `cuttle status --json`, and `cuttle model list`. Note which models
   are loaded and on which backend/host each lives.
2. If `~/.cuttle/swarm-roles.json` exists, it wins. Schema (all optional; light mode reads
   only the first five keys):

   ```json
   {
     "planner": "<cloud model id>",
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
   - **coordinator (main agent)** → run on your **strongest planner/orchestrator model** (frontier cloud when `local-only: off`, or your strongest local heavyweight when `local-only: on`). Spec locking and arbitration quality dominate swarm outcome.
   - **solo-model host constraint** → never schedule smaller parallel subagents onto a host actively serving a solo model (>60% host RAM, e.g. a 181 GB model on a 256 GB host) or they will evict each other. Keep parallel local authors/reviewers on non-solo hosts or secondary engines.
   - **families**: infer from model-id prefixes (e.g. `glm-*` → glm family, `qwen*` → qwen,
     `inkling*` → inkling, `muse*` → muse, `bonsai*` → bonsai). Two models share a family when their prefixes match.
   - **scout / wiki** → the smallest/fastest local model (fewest GB in `cuttle model list`, e.g. on an auxiliary engine so it never evicts authors).
   - **author-\<slice\>** → a strong local coder; spread authors across distinct backends/hosts so parallel authors don't stack on one GPU.
   - **author-\<core\>** → the strongest non-solo local coder available (or strongest coder on a dedicated host).
   - **reviewer** → a model from a **different family than the authors**. This is the whole
     point: same-family self-review has blind spots. If a bound local model is currently idle/unloaded and fits within host headroom, load it via `cuttle model load` (or let router auto-ensure load it); never silently review with a same-family model.
4. **Gate the cloud planner on a live WAN probe.** Before binding a cloud planner or
   reviewer, verify the path is healthy: `ping -c 3 <default gateway>` (LAN hop) and
   `ping -c 3 <provider host>` (WAN hop). Both should be well under 100 ms; seconds mean
   the link is degraded, and a 10 s provider connect timeout will then kill the swarm
   mid-run even though every *local* lane is green — LAN peer-to-peer can be healthy while
   the gateway link is not. On a slow or dead probe, bind the coordinator to the strongest
   local model, say why in one line, and stop. Never silently proceed with a cloud brain
   on a dead link.
5. State the binding to the user in 1–3 lines before dispatching.

   Light mode binds `planner` + `workers` (and the numeric caps). Bind workers as
   **local models only**, preferring models already loaded and spreading parallel workers
   across different hosts or engines. **Never a worker:** a cloud model, a solo model
   (needs more than 60% of its host's memory), or any model on a host serving a solo model.
   The planner is the strongest cloud model from `cuttle model list` unless this session
   already runs on a cloud model outside cuttle. **Local-only mode does not block a cloud
   coordinator:** it removes cloud models from the *gateway*, while the coordinator and
   reviewer run on the harness provider (`xai/…`, `opencode-go/…`), which never touches the
   gateway. With local-only on, bind the planner and reviewer to a **provider-qualified**
   model, never a `gateway/cloud-*` name — the gateway rejects it. Only when the harness has
   no cloud provider configured should you offer the strongest local model as planner.
   Defaults: `max_parallel` 2, `max_self_checks` 2, `max_fix_rounds` 2.

## Light path — bounded tasks, no gate

Use when the work splits into independent tasks and nothing needs a delivery gate. No spec
file, no approval step, no reviewer.

**L1 — plan and brief.** Read the request and the files it touches. Split into 1–4
independent tasks; if it will not split, say so and do it directly or with one worker.
Every worker gets the `references/worker-briefs.md` template verbatim, with the contract
line replaced by the concrete inputs it needs (it cannot see your history).

**L2 — dispatch, check, verify.**
- Pin each worker to its named local model:

  | Harness | How |
  |---|---|
  | Pi with `pi-subagents` | per-child `model`: `gateway/<local model name>` |
  | OpenCode | subagent `model`: `litellm/<local model name>` |
  | Claude Code | subagent definition naming the local cuttle model explicitly |
  | No per-subagent model | headless worker or `POST /v1/chat/completions` with `model: "<local model name>"`, all context in the brief |

- Run at most `max_parallel` at once. First use in a harness: send one tiny worker and
  confirm which model served it.
- Named-model responses carry no `x-served-model` header, so read the `model` field in the
  response body (the `model@host` form of the same model is fine). A result served by a
  different model is labelled "served by <model>", not counted as local work.
- Check each report against its brief; send failures back to the same worker with precise
  fixes, at most `max_fix_rounds` times, then finish it yourself or ask the user.
- To stop a local worker falling back to the cloud, tell the user to drop cloud entries from
  that model's `routing.fallbacks` and run `cuttle apply`. Never edit config yourself.

**Report:** under 10 lines — what was done, planner and worker models, who served each
worker, check results, anything refused or escalated.

## Phase 1 — lock the spec (grill-spec)

Follow `references/grill-spec.md`. Never ask the user what code, docs, or a quick probe can
answer. Output is a 30–60 line acceptance contract at `.agents/specs/<YYYYMMDD-feature-slug>.md`.
Present it to the user for approval. No contract, no swarm.

## Phase 2 — fan out authors

Follow `references/worker-briefs.md`: every child gets the 6-field brief verbatim
(JOB / INPUT & OWNED FILES / REUSE & NEVER / DONE WELL / HANDOFF / ESCALATE IF), with its
OWNED FILES disjoint from every other author's. Dispatch all authors in one parallel
workflow. Authors run only their domain's local tests with a hard ≤30s timeout; they never
run full builds or the full suite.

Model loading is the router's job: name the bound model per child and let cuttle's ensure
path load it (respect `wait_ms`). A refusal is reported, not routed around.

## Phase 3 — one bounded integration run + cross-family review

After authors hand off:

1. Merge is the coordinator's job (shared cwd, disjoint files → no conflicts by design).
2. The reviewer child runs **exactly one** integration verification: typecheck plus
   affected-scope tests only, hard 60–90s cap. Never the full suite, never unbounded.
3. The reviewer scores the diff against `references/strict-review.md` with its bound
   cross-family model. Verdict format is fixed:
   `<PASS|CHANGES_REQUESTED|ESCALATE> [round/2] score: XX/100`.
4. Below 90 or any Blocker/Major → reviewer sends precise fixes to the owning author
   (round 2/2). Still below 90 → **ESCALATE**: stop, run Attack-the-Premise (see
   `references/strict-review.md`), rebind to a stronger model or ask the user.

## Phase 4 — write back and report

1. Append root-cause lessons to `.agents/wiki/PITFALLS.md` in the fixed format
   (`- **[domain/topic]** Why: <root cause> | Rule: <never X, always Y>`); overwrite
   same-key entries, hard cap 30 entries, prune when over.
2. Report to the user: verdict, score, which models ran which roles, files changed,
   verification result. Keep it under 15 lines.

## Failure handling

- Author child dies or hangs → collect its partial diff, re-dispatch the slice with the
  same ownership, note the failure in the report.
- All models of a family exhausted/refuse → report; do not downgrade the reviewer to
  same-family without telling the user.
- Spec contradiction discovered mid-flight → authors ESCALATE per their brief; you amend
  the contract with the user before continuing.
- **Light path:** 409 busy or memory ceiling → report it; re-dispatch that one task to
  another eligible local worker once, and say so. Context too long (400) → split the brief
  or pick a worker with a larger context, else report. Worker hangs or dies → keep its
  partial result, re-dispatch once, note it. No eligible local worker → stop and tell the
  user; never send worker tasks to the cloud without asking.