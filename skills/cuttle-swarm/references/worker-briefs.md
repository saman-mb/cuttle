# worker-briefs — the 6-field dispatch contract

Every author child gets exactly this brief. Children cannot see the coordinator's
conversation history; a free-form brief loses boundaries. No exceptions.

## The template

```text
JOB: <one sentence: the exclusive goal of this slice>

INPUT & OWNED FILES:
- Contract: .agents/specs/<slug>.md (read first, it is the acceptance yardstick)
- Must-read: .agents/wiki/PITFALLS.md (if present)
- WORKTREE: <absolute path of this slice's worktree, or shared cwd>
- OWNED FILES (yours alone; no other agent may touch these):
  <explicit list of paths>

REUSE & NEVER:
- Reuse/extend: <existing components, variants, utilities — named>
- NEVER create duplicate components; NEVER leave two parallel APIs for the same thing;
  NEVER run the full test suite or a full build (see DONE WELL).
- Use `read`/`grep` tools (batched) instead of piecemeal `bash` `sed`/`grep`; start editing within ≤8 exploration turns.

DONE WELL:
- Core data structures and discriminated unions first.
- All four states handled (empty / loading / error / normal).
- Run ONLY this slice's domain tests with a hard timeout ≤30s,
  e.g. `<test command> <slice path>` with a per-test timeout.
  Style/copy-only tweaks may skip tests — the reviewer gates those.

HANDOFF:
- Do all edits and the slice's domain tests inside WORKTREE.
- When WORKTREE is an absolute path: commit only your OWNED FILES on the slice
  branch (`git add` each owned path, then `git commit`). Do not commit any other
  path. Do not modify the main working tree or the target branch. Then report
  changed files, the local test result, and the commit sha, labeled "Round 1"
  or "Round 2".
- When WORKTREE is "shared cwd": do not commit. Report changed files and the
  local test result, labeled "Round 1" or "Round 2".
- If you changed a file outside OWNED FILES, report that path and stop. The
  handoff has failed.
- The coordinator relays the handoff to the reviewer.

ESCALATE IF:
- The contract contradicts itself, the architecture sketch cannot hold, or you have
  failed the same review round twice. Then stop blind-patching, output ESCALATE +
  the exact conflict, and let the coordinator arbitrate.
- Escalating to the coordinator times out once: do NOT retry — output ESCALATE with the exact blocker and stop immediately.
```

## Ownership rules

- The coordinator partitions files BEFORE dispatch; the partitions are disjoint, full stop.
- A file appearing in two briefs is a coordinator bug — fix the partition, don't dispatch.
- Authors may READ any file; they may only WRITE their owned list.
- When WORKTREE is an absolute path, those writes happen only inside that
  worktree, and the handoff commit contains only the owned paths. The
  coordinator treats any other change as a failed handoff.
- When WORKTREE is `shared cwd`, authors do not commit. The coordinator
  integrates the shared tree.

## Sizing & Execution-Ready Work Orders

- One slice = one coherent domain module or feature surface. If a slice needs more than ~6 owned files, it is two slices.
- Complex cross-module work (data modeling, concurrency, core abstractions) is its own slice (`author-core` in the skill's role binding), dispatched to the strongest model.
- **Execution-Ready Work Order rule:** Every Doer brief MUST carry verified file paths, exact symbol names or line-range split maps, and an exact `<30s` `verify_cmd`. Never instruct a Doer to run `gh issue view`, "survey the repo", or resolve open design questions — `cuttle swarm init` rejects those briefs.