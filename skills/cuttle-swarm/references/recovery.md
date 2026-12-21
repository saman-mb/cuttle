# Recover one worker

Keep the original pool, owned paths, slice base and worktree. Record attempt
one at launch. Charge retries to the slice across supervisor wakeups.

For managed work, use the session queue section below. The queue owns dispatch and recovery. For the manual fallback only, use `cuttle harness recover EVENT --attempt N` for guidance on native worker actions.

- Use `progress` while tools, generation, writes or tests advance. Let the
  worker continue. Check for long-running tests, queueing and prefill before
  treating silence as a stall.
- With repeated observations of no progress, use `stalled` and steer once
  toward a concrete checkpoint. If still unresponsive, use `unresponsive`,
  request cancellation and confirm termination before any replacement.
  If state is uncertain, hold that slice. Never run two writers on it.
- On confirmed termination inspect changes against the original base, new
  files, commits and checks. A timeout can leave complete work. Use
  `verified` only after independently proving the requested outcome.
- Use `partial` for unfinished owned edits. Use `no-edit` when a required
  implementation produced only prose. Retry or resume automatically once
  with a fresh worker in the same worktree. Include what already exists,
  the exact remaining delta and a narrow verification command. Increment
  the attempt before launching. Preserve user changes. For read-only
  tasks verify the requested evidence instead of demanding edits.
- Use `blocked` for ownership conflicts, unavailable local routing or
  explicit escalation. Escalate a second incomplete attempt. Report the
  preserved worktree and blocker. Do not repeat the same failed brief.

Invalidate readiness on a genuine routing or execution failure. If a
shared dependency or local-only policy fails, pause affected dispatches.
Otherwise keep independent work moving. On older binaries follow the
same rules without the decision command.

## Session queue

Use the registered queue actions when available. Inspect the terminal worker's diff, requested outputs and checks independently. Use verify with evidence for accepted work, retry with evidence and a narrower task for one incomplete attempt, or block with the reason. A plan without required edits needs recovery. A live or uncertain writer retains ownership. Reconcile missing launch acknowledgements against native jobs before releasing anything.

For a saved run, use `cuttle swarm status --run RUN_ID` from the original project. The inspect action includes private briefs and paths. Pause stops new dispatch only. After explicit permission to resume, recheck capacity and native jobs and resume through the client adapter. CLI state changes alone never launch workers. Never reset a run to bypass the attempt limit.

When the user explicitly asks to continue in Speed or Intelligence, resolve the requested profile and inspect the saved run before resuming. Wait for active workers to finish and reconcile replacements. Use the queue adapter’s profile change on resume and confirm the returned pool before retrying any failed slices. If the adapter lacks this capability, report that limitation. Preserve verified work and prior attempts. A plain resume keeps the existing profile.

## Launch receipts

If status lists a task under `reconcile`, inspect the recorded attempt and pause dispatch. Confirm the exact attempt against authoritative native job records. When a launch succeeded, pass `{"id":"TASK","attempt_id":"ATTEMPT","worker":"WORKER"}` on standard input to `cuttle swarm started --run RUN_ID`. Only when the launch definitely never happened, pass `{"id":"TASK","attempt_id":"ATTEMPT","evidence":"REASON"}` to `cuttle swarm unclaimed --run RUN_ID`. Replace each placeholder with observed evidence. Missing or truncated status alone proves neither case. Keep ownership and report the blocker when uncertain.

If several file checks fail together, check the reference against the original
request before changing anything. If the reference is wrong, preserve the correct files,
block the affected tasks with evidence and report the invalid check. Do not
undo correct work to retry it, edit queue records or claim acceptance.

For a partial edit, preserve the files. Check the whole working directory against the original baseline. Restore it before retrying. If the automatic snapshot was unavailable, a manual decision requires `scope_reviewed` set to true after that review. Report coordinator repairs with `rescued` set to true. Never use either flag to bypass a failed independent check.
