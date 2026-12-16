# Recover one worker

Keep the original pool, owned paths, slice base and worktree. Record attempt
one at launch. Charge retries to the slice across supervisor wakeups.

Use `cuttle harness recover EVENT --attempt N` for each decision. The command
returns an action. The coordinator performs it through the native worker tool.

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
