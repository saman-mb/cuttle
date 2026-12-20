---
name: cuttle-dream
description: >-
  Consolidate recent swarm runs into PITFALLS and skill proposals on one
  named local model. Use for "/dream", "dream on yesterday", "consolidate
  swarm lessons", or a scheduled nightly pass. Writes a local proposal
  file. A draft pull request is opt-in.
---

# cuttle-dream — local consolidation of swarm lessons

Read recent swarm runs and recent commits, then propose PITFALLS updates and
skill tweaks. Dreaming does not deliver features and does not change the
cluster. The default result is a local proposal file. A draft pull request
happens only when it is explicitly enabled.

## When to run

- **Manual:** `/dream`, "dream on yesterday", or "consolidate swarm lessons".
- **Scheduled (opt-in):** nightly at 03:00 local time. Nothing here is
  installed by this skill or by the cuttle binary. Templates and the headless
  invocation are in `references/schedule.md`. A scheduled run is invoked as
  `/dream --scheduled`.

## Hard rules

1. **The dreamer is a named local model.** Never `auto`, a tier name,
   or an external provider. Dreaming is local-only, whatever provider
   the coordinator session uses.
2. **Never work around a guard.** A 409, a memory ceiling, or no eligible
   local model is a skip, not a retry. Never unload, kill, or restart
   anything. Never wait in a loop.
3. **Never commit to `main`, and never merge.**
4. **Never rewrite skill files.** Skill tweaks stay suggestions.
5. **Never delete** run files, worktrees, or wiki content.
6. **Never touch** `cluster.yaml` or files under `~/.cuttle`, except to read
   `~/.cuttle/dream-roles.json`.
7. **Check who actually answered.** Named-model responses carry no
   `x-served-model` header. Read the `model` field in the response body. If a
   different local model served it, label the proposal `served by <model>`.
   If that model is not a local model in `cuttle model list`, discard the
   proposal and log it.

## Who runs it

This session may be a coordinator. The dream still runs on the bound
local model.

- If this session is already that named local model, do the work here.
- Otherwise dispatch one child the way `cuttle-swarm` pins a worker: the
  child model is the bound local name, and the brief holds every input,
  because the child cannot see your history.
- If the harness cannot pin that named local model, stop and say so. Do not
  dream on `auto` or on a external provider.

## Bind the dreamer

1. Run `cuttle status --json`, and `cuttle model list`.
2. If `~/.cuttle/dream-roles.json` exists, read it. Every key is optional:

   ```json
   {
     "dreamer": "<local model id>",
     "lookback_hours": 48,
     "output": "proposal"
   }
   ```

   - `dreamer`: use it when `cuttle model list` shows it as a named local
     model, it is not solo, and it is not on a host that is serving a solo
     model. A solo model needs more than 60% of its host's memory. If the
     value is `auto`, a tier, a external provider, missing from the list, or
     ineligible, do not substitute a different model. Skip, and say why.
   - `lookback_hours`: default 48. Clamp a value outside 24–72 into that
     range and say so.
   - `output`: `proposal` (default) or `draft-pr`.
   - Unreadable JSON: report the path. Do not delete or rewrite the file.
     Do not take a dreamer from it. Use the discovery rule below and
     `output` `proposal`.
3. If `dreamer` is absent, pick the strongest local coder or reasoning model
   from `cuttle model list` that is not solo and not on a host serving a solo
   model. Prefer one that is already loaded. Do not pick a scout-sized model
   while a stronger eligible coder or reasoning model is loaded.
4. Do not call `cuttle model load` to push another model out. If serving the
   chosen model returns a 409 or a memory ceiling, skip.

## Busy cluster, and a unexpected response

On a 409, a memory ceiling, or no eligible local model, append one line to
`.agents/dream/skipped.log` and write no proposal file:

```text
<timestamp> skipped: <reason>
```

`<timestamp>` is UTC, `YYYY-MM-DDTHH:MM:SSZ`. Stop. A headless run exits 0.
The next night can try again. Do not unload, kill, restart, or poll.

If an unexpected model served the response, append one line and do not write a
proposal file:

```text
<timestamp> discarded: served by <model>
```

Make sure the exclude lines below exist before the first write to
`.agents/dream/`, including a skip line.

## Where files go

On the first dream run in a git repo, append any missing lines to
`.git/info/exclude`. Create that file if `.git/info/` exists and it does not:

```
.agents/runs/
.agents/worktrees/
.agents/dream/
```

Do not edit a committed `.gitignore` unless the user asks. If there is no
`.git` directory, skip this step.

## Inputs (read-only)

Use the lookback window from now.

- Use `cuttle swarm history` in this project for recent managed runs. Filter by `updated_ms`. Compare first-pass verification, rescues, retries, unresolved tasks, coordinator usage and integration. Missing telemetry is unknown. Avoid inferring actual provider charges from token counts. Deduplicate by run before combining with older records.
- For older records, use `.agents/runs/*.json` whose `updated_at` falls in the window. Use review
  `defects[]`, runs whose `status` is `exhausted` or `blocked`, worker
  failures, a `last_served_model` that differs from the bound model, and
  `isolation.fallback_reason`.
- `git log --since=<lookback>` on the current branch, and the diff of each
  of those commits. Include merge commits of accepted swarm slices.
- `.agents/wiki/PITFALLS.md`, `.agents/wiki/INDEX.md`, and skills or
  playbooks under `.agents/` or `docs/`, when those files exist.

Stay inside the dreamer's context length from `cuttle model list`. If the
input is larger than that, summarize one run at a time on this same local
model, then propose from the summaries. Do not switch models to fit the input.

## Output

Produce two sections.

1. **Proposed `PITFALLS.md` entries**, in the existing format:

   `- **[domain/topic]** Why: <root cause> | Rule: <never X, always Y>`

   - Dedupe on the `[domain/topic]` key against the current file. A matching
     key is a replacement, not a second entry.
   - The live file has a hard cap of 30 entries. If the proposed adds would
     pass that cap, name the lowest-value current entries to prune so the
     result fits. Do not prune the live file in the main checkout.
   - Every proposal cites evidence: a run id or a commit sha. No evidence,
     no proposal.

2. **Skill-tweak suggestions.** Concrete, minimal diffs or instructions for
   repo skills or swarm references. Each one carries its evidence and the
   expected effect. These are suggestions only. Do not apply them.

Write `.agents/dream/<YYYYMMDD>.md`, using the local date. If that file
already exists, write `.agents/dream/<YYYYMMDD>-2.md`. If that exists too,
increment the suffix. Never overwrite a proposal.

If a different local model served the response, the first line of the file
is `Served by: <model>`.

```markdown
# Dream <YYYYMMDD>

Dreamer: <bound model>
Served by: <model, or same>
Lookback: <hours>h
Runs: <run ids, or none>
Commits: <shas, or none>

## Proposed PITFALLS.md entries

### Add
- **[domain/topic]** Why: <root cause> | Rule: <never X, always Y>
  Evidence: run <id> | commit <sha>

### Replace
- **[domain/topic]** Why: <root cause> | Rule: <never X, always Y>
  Evidence: run <id> | commit <sha>

### Prune
- **[domain/topic]** — lowest value because <reason>
  Evidence: run <id> | commit <sha>

## Skill-tweak suggestions

- File: <path>
  Change: <minimal diff or instruction>
  Evidence: run <id> | commit <sha>
  Expected effect: <one sentence>
```

If the window has no runs and no commits, write the file with those sections
empty and with zero counts. Do not invent lessons.

## Draft pull request (opt-in)

Open a draft pull request only when `output` is `draft-pr`, or when the user
asked for one in this chat. A run invoked as `/dream --scheduled` must not
open a draft pull request unless `output` is `draft-pr`. Asking in chat does
not apply to a scheduled run.

Still write the local proposal file.

- Create branch `dream/<YYYYMMDD>` from the current branch, in a new worktree
  at `.agents/worktrees/dream-<YYYYMMDD>`. If that branch name is taken, use
  the next free `dream/<YYYYMMDD>-N`. Never force-push, and never check that
  branch out over the user's dirty tree.
- Confirm the worktree is on the `dream/…` branch before any commit. If you
  are on `main`, or on any other branch, stop. Do not commit there.
- On the dream branch, apply only the proposed `PITFALLS.md` changes: adds,
  same-key replacements, and the cap prunes you proposed. Commit those.
- Put skill tweaks in the pull request body. If you also write a patch file,
  put it under `.agents/dream/` and do not commit it and do not apply it.
- Push the dream branch and run `gh pr create --draft`.
- If `gh` is missing, unauthenticated, or the push fails, keep the proposal
  file, commit nothing on `main`, and report the error.
- Do not remove the worktree, the branch, run files, or wiki content.

The only branch a dream run may commit on is the `dream/…` branch it just
created.

## Report

Keep the final message under 10 lines. Include the model you bound and who
served the response, the inputs you covered, how many PITFALLS additions,
replacements, and prunes you proposed, how many skill suggestions, and where
the proposal went (path, and the draft pull request URL when you opened one).

A skip or a discard is one line: the reason, and that nothing else changed.

## Profile feedback

When measurements are available, separate mode, model, engine and concurrency. Compare completed correct tasks per minute, retries and memory pressure. Propose a repeatable validation run before any change. Keep private machine data local and never auto-apply a profile change.
