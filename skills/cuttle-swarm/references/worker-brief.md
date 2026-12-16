# Worker Brief Template (Doer)

Give every local Doer subagent this exact structure. Workers cannot see your conversation history.

```text
GOAL: <one sentence: exact change to make>

WORKTREE & OWNED FILES:
- WORKTREE: <absolute path to this slice's worktree, or "shared cwd">
- OWNED FILES (edit ONLY these paths):
  - <path/to/file>
  - <path/to/test_file>

INSTRUCTIONS:
- For an implementation task, make the requested edits in the assigned worktree. A plan alone is incomplete. If editing is impossible, return ESCALATE with the precise blocker.
- For long tasks, save each working increment and report the next unfinished item. Keep existing partial changes. Verify the final diff and actual command exit status before claiming success.
- <exact files/symbols/lines to modify and what to implement>
- Reuse existing helpers; do not duplicate logic or touch unrelated files.
- Begin editing promptly; do not run repo-wide surveys or full test suites.
- Never `sleep` or poll waiting on another branch or merge — if a prerequisite is missing or you are blocked, stop immediately and report `ESCALATE: <exact blocker>`.

VERIFY:
- Run ONLY: `<scoped test/check command for this slice>`

HANDOFF & ESCALATE:
- If WORKTREE is a path: commit ONLY your OWNED FILES on your slice branch and report the commit SHA, changed files, and verify output.
- If WORKTREE is "shared cwd": do not commit; report changed files and verify output.
- If blocked by missing context, a contradictory requirement, or repeated test failure, stop immediately and report `ESCALATE: <exact blocker>`.
```
