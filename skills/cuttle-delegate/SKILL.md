---
name: cuttle-delegate
description: Delegate bounded tasks from a cloud planner to local cuttle worker models, each with a self-check loop. Use when the user says "/delegate", "delegate this", "use local workers", "let the local models do the work", or asks for a cloud planner with local models doing the work on a multi-step task.
---

# cuttle-delegate — cloud planner, local workers

You are the planner. You split the work, write short briefs, and check results.
Local models on the cuttle cluster do the work. Each worker checks its own output
before it reports back.

For gated multi-file feature delivery with a locked spec and cross-family review,
use `cuttle-swarm` instead.

## Rules

1. **Workers are pinned to named local models.** Never send a worker `auto`,
   `cuttle/auto`, or a tier name. `auto` can route a hard subtask to the cloud.
2. **The planner is a named cloud model** when it runs through cuttle, never `auto`.
   If this session already runs on a cloud model outside cuttle, this session is
   the planner.
3. **Check who actually answered.** A local worker can fall back to a cloud model.
   Report any result served by a different model; do not count it as local work.
4. **Never work around a cuttle guard.** A 409 busy, memory ceiling, or context
   refusal is reported, not retried around. Never unload, kill, or restart anything
   to make room.
5. **Keep it light.** No spec file, no approval gate, no separate reviewer.

## Step 0 — bind roles

```bash
cuttle local             # is local-only mode on?
cuttle status --json     # hosts, loaded models, solo state
cuttle model list        # model names, placements, memory, context
```

If `~/.cuttle/delegate-roles.json` exists, it wins. All keys are optional:

```json
{
  "planner": "<cloud model name>",
  "workers": ["<local model name>", "..."],
  "max_parallel": 2,
  "max_self_checks": 2,
  "max_fix_rounds": 2
}
```

Otherwise bind as follows:

- **Planner** → the strongest cloud model from `cuttle model list`, unless this
  session already runs on a cloud model outside cuttle.
- **Local-only mode on, or no cloud model configured** → tell the user and offer
  the strongest local model as planner. Do not switch silently.
- **Workers** → local models only. Prefer capable models that are already loaded;
  spread parallel workers across different hosts or engines when you can.
- **Never a worker:** a cloud model, a solo model (needs more than 60% of its
  host's memory), or any model on a host that is serving a solo model.

Defaults: `max_parallel` 2, `max_self_checks` 2, `max_fix_rounds` 2.

Tell the user the binding in 1–2 lines before dispatching.

## Step 1 — plan

Read the request and the relevant files. Split the work into 1–4 independent
tasks. Ask the user only about real product decisions, not things the files
already answer. If the task is too small to split, say so and do it directly or
with one worker.

## Step 2 — brief each worker

Every worker gets this brief, filled in:

```text
GOAL: <one sentence>

INPUTS:
- <files, snippets, or facts the worker needs; it cannot see the planner's history>

MAY WRITE:
- <files this worker may change; no other worker writes these>

DONE WHEN:
- <check 1, concrete and testable>
- <check 2>

SELF-CHECK:
- Before reporting, check your output against every DONE WHEN item using the
  cheapest real check (scoped test, typecheck, or re-reading your diff).
- If a check fails, fix it and check again, at most <max_self_checks> times.
- Do not run the full test suite or a full build.

REPORT:
- Files changed, one line per DONE WHEN item (pass/fail + evidence), and anything
  you could not finish.
```

Keep each brief short. If a task needs a long brief, split it.

## Step 3 — dispatch

Pin each worker to its named local model:

| Harness | How |
|---|---|
| Pi with `pi-subagents` | per-child `model`: `gateway/<local model name>` |
| OpenCode | subagent `model`: `litellm/<local model name>` |
| Claude Code | subagent definition with an explicit model naming the local cuttle model |
| No per-subagent model | headless worker or direct `POST /v1/chat/completions` with `model: "<local model name>"`; only for self-contained tasks, with all context in the brief |

**Claude Code caveat:** `cuttle harness install claude` sets
`ANTHROPIC_DEFAULT_HAIKU_MODEL=auto`, so subagents on the Haiku slot are
auto-routed and may land on the cloud. Always name the worker model explicitly.
If Claude Code runs on its own cloud provider, its subagents cannot reach local
models; use the direct-call fallback.

Run workers in parallel up to `max_parallel`. The first time you use a harness,
send one tiny worker and confirm which model served it.

## Step 4 — check who served each worker

Named-model responses have no `x-served-model` header, so check the `model`
field in the response body, or the model the harness reports for the subagent.
The `model@host` form of the same model is fine.

- Served by a different model → mark the result "served by <model>" and tell the
  user.
- If the harness does not show the serving model, say "serving model unknown".
- To prevent cloud fallback for local workers, suggest the user remove cloud
  entries from those models' `routing.fallbacks` (authoring commands, then
  `cuttle apply`). Never edit config yourself. `cuttle local on` also removes
  cloud fallbacks but disables the cloud planner too.

## Step 5 — verify and fix

Check each report against its brief and look at the combined result. Send failed
items back to the same worker with precise fixes, at most `max_fix_rounds`
times. After that, finish the item yourself or ask the user.

## Step 6 — report

Under 10 lines: what was done, planner and worker models, which model served
each worker, check results, and anything refused or escalated.

If `.agents/wiki/PITFALLS.md` already exists, you may append one lesson in its
existing format. Never create it.

## Failures

- **409 busy or memory ceiling** → report it. You may re-dispatch that one task
  to another eligible local worker once, and say so.
- **Context too long (400)** → split the brief or choose a local worker with a
  larger context; otherwise report it.
- **Worker hangs or dies** → keep its partial result, re-dispatch once to the
  same or another eligible local worker, note it in the report.
- **No eligible local worker** → stop and tell the user. Do not send worker
  tasks to the cloud without asking.
