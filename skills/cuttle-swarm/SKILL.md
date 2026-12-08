---
name: cuttle-swarm
description: Orchestrate a swarm of coding agents across the live cuttle cluster. Use when the user says "/swarm", "swarm this", "run a swarm", "use the hive", or asks to deliver a multi-file feature via parallel agents on local cluster models. Locks a spec first, fans out author agents bound to distinct cluster models, gates delivery on a cross-family adversarial review, and writes lessons back.
---

# cuttle-swarm — cluster-bound agent swarm delivery

Deliver multi-file features as a heterogeneous swarm: a coordinator (you) never writes
implementation code. Author agents run in parallel, each pinned to a different model from
the live cuttle cluster; a reviewer from a *different model family* gates delivery at 90/100.
The methodology is the Antigravity swarm-delivery pipeline, bound to whatever models the
cluster actually has loaded.

Requires the `pi-subagents` tool (parallel workflow fanout with per-child model routing).
In harnesses without it, follow the same phases manually and say so.

## Non-negotiables

1. **Coordinator never codes.** You slice, dispatch, arbitrate, report. Implementation
   happens only in author children.
2. **Cluster state is the source of truth.** Roles bind to models discovered at runtime.
   Never hardcode model ids into dispatches; never assume a model is loaded.
3. **Never work around a cuttle guard.** A 409 refusal, memory ceiling, or context-window
   error is reported to the user, not retried around.
4. **Two review rounds, then stop.** A third blind repair round is forbidden; escalate.
5. **Disjoint file ownership.** Two authors never own the same file. This is the isolation
   rule that replaces git worktrees.

## Phase 0 — bind roles to the cluster

1. Run `cuttle status --json` and `cuttle model list`. Note which models are loaded and on
   which backend/host each lives.
2. If `~/.cuttle/swarm-roles.json` exists, it wins. Schema (all optional):

   ```json
   {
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
4. State the binding to the user in 2–3 lines before dispatching.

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