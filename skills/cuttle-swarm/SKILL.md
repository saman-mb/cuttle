---
name: cuttle-swarm
description: Use for an explicitly requested swarm, delegation to local workers, or parallel work that can be split into independent assignments with verifiable results.
---

# Coordinate local workers

Own the original request, design decisions, task boundaries, integration and final acceptance. Follow project instructions. Honor a request to wait, stop, work offline or avoid live testing. Workers must stay local and must never delegate recursively.

## Decide whether to delegate

Keep small or tightly coupled work with the coordinator. Prefer narrow edits and verifiable deliverables. Use read-only workers for scoped evidence when the evidence itself is useful. Retain open-ended diagnosis and uncertain design decisions. Avoid delegating a task when preparing and reviewing it would amount to doing it twice.

For a new batch, use the installed queue's preparation action first if available. Supply a short objective, read or write access and any explicit profile. Reuse the returned pool and slot count. A successful preparation covers the readiness checks. On failure, resolve the blocker before dispatch.

Without that capability, use the [readiness checklist](references/readiness.md) fast path. Resolve the objective once with `cuttle mode resolve --context "$objective"`. Auto selects Speed or Intelligence. Honor explicit choices. Only use the Swarm profile on request, with `cuttle mode resolve swarm` and positive capacity in `cuttle mode capacity`. Check current load. Bind every worker to the exact resolved local pool. Let Cuttle select the eligible placement. Never use individual models, automatic routing aliases or a remote fallback for workers.

When deciding whether to delegate, use `cuttle swarm advise` with the proposed start JSON on standard input. Skip this extra step when the user explicitly requested delegation. This action makes no inference requests and reserves no slots. When grounded estimates exist, include `solo_cost` and `delegated_cost` for the entire job in the same units, including planning, verification, retry and integration. Supply the coordinator identity when known. Missing estimates mean savings are unknown. Follow a coordinator recommendation by default. Respect explicit delegation and profile choices within available capacity and permissions. Do not invent prices or create extra work to fill slots.

## Prepare the batch

- Define a short title, a one-sentence objective, permitted files, exact inputs, a stopping condition and an independent check for each assignment. Use [the brief](references/worker-brief.md). Send only the context needed for this assignment. Locate the target once and request narrow ranges when context is incomplete.
- Use a separate task-owned worktree or equivalent isolated directory per writer. For independent edits in sibling directories, set each `cwd` to its own directory and make the target relative to it. Shared or nested directories serialize writers even with different targets. Preserve pre-existing work and other sessions. Order dependencies after their prerequisites. When a dependency needs merged changes, withhold it until integration.
- Set the pool, slots and ordered tasks in the session queue. Each task needs an ID (`id`), directory (`cwd`) and brief (`task`). Choose a read-only extraction or audit for evidence. A Swarm edit or test requires one relative target and an established contract. Prefer an independently known file digest or exact answer where applicable. Keep expected answers private. For tests and behavior changes use separate scoped checks. Never substitute the worker's own approval for verification.
- Capacity is a ceiling. Respect the smaller of useful independent work, safe workspaces and available pool capacity. Verify actual routing through the readiness receipt or a required fresh probe. Follow the installed adapter's instructions.

## Run and recover

Use a supported session queue as the **sole dispatcher**. Let it handle monitoring, refill and bounded retries. Do not poll, send idle commands or manually replace a managed worker. End the turn while workers progress. The queue will notify you. Avoid wait tools, polling and progress-only replies. Act on exceptions, pending review or the final result. Use `cuttle swarm status --run RUN_ID` for a summary and `cuttle swarm inspect --run RUN_ID` for needed evidence. CLI ledger commands alone do not spawn workers.

When no managed queue exists, use only a verified native delegation method with enforceable local routing and isolated permissions. Track each worker and its attempt, receive completion events and refill eligible independent work. If the client cannot enforce the route or report termination, explain the limitation and retain the work. Never emulate concurrency with shell sessions.

On resume reconcile existing work, receipts, commits and outstanding checks first. Follow [recovery](references/recovery.md). Preserve claims when ownership is uncertain. Pause on shared failure or cancellation. Resume only after the operator's instruction and resolution of the blocker. Do not kill a productive worker because of elapsed time, restart engines or bypass memory and context limits.

## Finish the job

Check delivered work against the baseline, including changed, new and removed files. Apply the independent checks. Review ambiguous results and require appropriate tests or source evidence. Record corrections supplied by the coordinator as rescues. Never accept an incomplete assignment to unblock dependencies.

Integrate verified work under the project's rules. Run the required combined checks and compare the result with the original request, including interactions across assignments. A fully verified queue still needs this step. Only then record `cuttle swarm accept --run RUN_ID` with nonempty evidence in the JSON input, or use the managed equivalent. Report the outcome, tests, interventions and remaining blockers. Keep incomplete work recoverable.
