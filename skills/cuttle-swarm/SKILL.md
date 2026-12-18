---
name: cuttle-swarm
description: Orchestrate parallel local Doer subagents on the live cuttle cluster. Use for "/swarm", "/delegate", "use local workers", or any task that benefits from parallel local execution coordinated by your main model.
---

# cuttle-swarm — Brain + Rolling Local Doers

You (the main session model) are the **Brain**. Local subagents are **Doers**, not thinkers.
You read files, design, slice, review diffs, and merge; local Doers execute scoped edits in parallel.
Follow the repository's `AGENTS.md` and any other active skills for engineering process, specs, git merge rules, and verification.

## Before dispatch

Use the [readiness checklist](references/readiness.md) fast path before dispatch. Resolve the objective once and reuse that result. A valid readiness receipt skips disposable probes. Always check live health and free slots.

Prefer direct native subagent calls. Reuse the current session's successful capability lookup. Discover missing capabilities once through the registered schema. Never guess scripting aliases, parameters or output formats. If validation rejects a call, correct it from the schema before retrying. Check whether a worker already started before repeating a launch.
 Use the client's subagent tool with a fresh context, a concise brief and the provider-qualified worker pool resolved for this swarm. Verify both provider and pool for each worker. If the client cannot enforce both, use a verified asynchronous client adapter or stop and report the limitation. Never inherit the coordinator model or fall back to a remote worker. Give each editing worker its own worktree and only the permissions needed. Keep read-only work read-only and avoid recursive swarms.

## Keep each worker's input small

For high-concurrency Swarm work, locate the relevant paths and symbols once before dispatch. Give each worker a specific target, a check and a stopping condition. For broad audits, divide coverage by path or symbol and assign distinct evidence questions. Start with a small representative batch when scope is unclear. Expand once workers return useful evidence without repeated large reads. Treat slots as a ceiling.

Ask workers to search first and read just the matching lines with nearby context. If an excerpt is incomplete, narrow the search or request the missing range. Never infer a file ends at a cutoff. When workers repeatedly fetch large files, narrow pending assignments and split the remaining coverage. Keep successful results and independent work moving.

## Keep a recoverable queue

When the client provides a session queue, use it as the sole dispatcher for an authorized swarm. Follow the readiness guidance for its schema. Register tasks in dependency order with the resolved local pool, current free slots, exclusive working directories and acceptance checks. The queue issues separate native calls as slots open. Never launch a second copy manually. Otherwise use individual native calls and maintain the same ledger.

When registering a run with `cuttle swarm start --run RUN_ID`, include a short `title` and a one-sentence `objective` for each task in the JSON on stdin. For example, use `"title": "Check imports"` and `"objective": "List unused imports in the parser."` Keep detailed instructions and acceptance checks in `task`. Use `cuttle swarm inspect --run RUN_ID` to check the assignments from the project directory.

On resume, inspect the existing run first. For a session predating the queue, reconcile the original plan, transcripts, active jobs, worktrees, uncommitted changes and landed commits. Register only remaining work after checking ownership. Follow [recovery](references/recovery.md) on each wake. Report isolated failures promptly and continue independent work when permitted. Honor any client stop requirement.

Before ending, account for every planned slice. If work is actionable, continue. Yield for native wakes while workers are running. If stopped or blocked, state what remains and how to resume. Claim completion only after all required checks and integrations pass.

## Core Rules

1. **Brain plans & reviews; Doers execute.** Never push open-ended design, repo surveys, or issue-tracker lookups onto local workers. Write execution-ready briefs with exact file paths, symbols, and scoped test commands. If verification fails or a bug surfaces, take at most 2 quick inspection turns to identify the root cause, then dispatch a Doer subagent to fix it — never disappear into multi-turn hand-debugging while queued work waits.
2. **Use native async subagents when they support explicit local routing, or the verified CLI method above.** Make N separate asynchronous dispatches in one turn (one call per worker) — never bundle multiple workers as a list/array inside a single batch or parallel-workflow call, which suppresses per-worker wakeups until the slowest worker finishes, and never use bash `sleep` polling loops.
3. **Bind workers to Cuttle's local pool — never `auto`.**
   - Discover live cluster state first via `cuttle status --json`, `cuttle model list`, and `cuttle top --plain`.
   - For automatic selection run `cuttle mode resolve --context "<overall objective, constraints and risks>"` once per swarm. Pass its exact pool name to every worker and use only that pool’s live hardware_slots. Keep the selection for follow-ups. Never pick individual models or change the global mode to route a job. On older clusters use pool/local-worker when profiles are enabled or pool/local-coder otherwise.
   - Only when the user explicitly requests the experimental Swarm profile for narrow, independent jobs, run `cuttle mode resolve swarm` instead. Check `cuttle mode capacity` for positive capacity and use the returned pool. If missing or unavailable, explain the limitation. Never silently change profiles.
   - For a Swarm edit or test, supply one relative `target` file under its working directory unless `check.file` already names it. Confirm the relevant interface, source path and required tools exist. Give the worker a short title, a precise outcome and a way to verify it. Let it derive the change. Keep unresolved design and multi-file work with the coordinator. A task labelled "test" still needs an existing contract.
   - On repeated tool failures or low remaining context, inspect the partial change and return the blocker to the coordinator. Keep independent work moving. Retry once only after correcting the blocker. Mark `rescued: true` on retry or verification when the coordinator supplies the solution. Count this separately from autonomous work. Never treat a process exit or a missing dependency as proof of correctness.
   - For bounded work specify one task kind. Use `extract` or `audit` for read-only tasks, `edit` for a small change, or `test` to write tests. Use a general profile for open-ended work. Supply an exact expected answer or target file digest only when known independently. Check the entire change before integration. A successful worker exit alone is insufficient.
   - When an independent check and a stronger local pool are configured, allow the queue to retry a terminal failure once. Inspect the existing assignment before manual recovery. Never duplicate a live writer.
   - Never bind workers to `auto`, and never hardcode host names, model names, or slot counts.
   - Let Cuttle set reasoning effort and thinking budgets from the active mode and task. Describe the actual requirements in each brief.
4. **Target `hardware_slots` with continuous rolling refill (refill first, review second).**
   - Target the live `hardware_slots` count from the cluster's capacity (never 2× oversubscription, never a hardcoded cap).
   - On **every** single subagent completion, dispatch the next independent queued slice into the freed slot FIRST (if one exists) BEFORE running tests or reviewing/merging the finished slice, keeping the cluster continuously saturated.
5. **Disjoint ownership, dependencies & worktrees.**
   - Two concurrent writers must never own the same file. List exact `OWNED FILES` (including test files) in every brief.
   - Never dispatch a dependent slice before its prerequisite is merged.
   - In a clean git repo, give each concurrent writer its own isolated git worktree (`git worktree add`). Never touch pre-existing worktrees from other sessions.
   - If a repo cannot use worktrees (dirty tree or non-git), fall back to shared cwd with strictly disjoint `OWNED FILES`.
6. **Active supervision (check, steer, unblock).**
   - While Doers are in flight, periodically check active workers (~every 2–3 minutes via your harness's native status/inspect tool + non-blocking timer if supported, and on every completion wakeup — never a blocking bash `sleep` loop).
   - Track actual progress per worker using changed files, tool calls, test output and streaming activity. Elapsed time alone never means stalled. Keep productive workers running. Check the client deadline before launch and choose a sufficient budget where supported. Prefer independently verifiable slices and incremental checkpoints.
7. **Respect Cuttle guards.** Never bypass 409 busy, memory ceiling, or context-window errors by killing, unloading, or restarting backends. Report blockers cleanly.

## Workflow

1. **Discover capacity:** Run `cuttle status --json` and `cuttle model list` (plus `cuttle top --plain` for live slot counts). Note `hardware_slots` and healthy hosts.
2. **Read & slice (Brain):** Read the target files directly (only use read-only local subagents if surveying an unusually large unfamiliar codebase would bloat your context). Split work into disjoint slices up to `hardware_slots`, ordered by dependencies (never dispatch a dependent slice until its prerequisite is merged).
3. **Dispatch rolling Doers:** Fill up to `hardware_slots` using [references/worker-brief.md](references/worker-brief.md) verbatim. Launch individual async subagents so each completion wakes you immediately.
4. **Refill, review & integrate on every completion:**
   - First, if an independent queued slice is waiting, dispatch it into the freed slot immediately.
   - Before accepting a result, inspect the actual diff including new files and commits against the slice base. Confirm ownership and the required deliverables, then independently verify the scoped checks. Only integrate verified work under the repo rules. Preserve incomplete worktrees.
   - Apply [worker recovery](references/recovery.md) independently on timeout, stall, partial work or missing edits. Keep healthy work running and refill independent slots. Pause all dispatch only for a shared blocker or an explicit stop.
5. **Final report:** Summarize what landed, verification results, any failed/escalated slices, and which cluster hosts served the work.
