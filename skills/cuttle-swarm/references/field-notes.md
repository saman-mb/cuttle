# field-notes — failure modes already paid for

Lessons from real cuttle swarm runs on this repo. Each line is a mistake the coordinator
had to repair mid-run. Read before slicing; add a line only after a run proves it.

## Isolation

- **Repo rule beats skill default.** When the repo has a "work in a worktree, never in
  place" rule, one shared worktree for the whole run satisfies both the repo rule and
  disjoint file ownership. The skill's "no worktree by default" is for repos without one.
- **The whole wave shares one worktree only for uncompiled/doc-only waves.** For compiled whole-crate repos (Rust, Go, TypeScript monorepos), **one worktree per parallel author is required** — disjoint files still share the build unit, so one worker mid-edit breaks `cargo test` for every sibling and triggers `sleep 120` loops.
- **Never touch another session's worktrees.** Existing `.worktrees/*` from other runs are
  not yours: leave them, name them in the report, do not prune them.

## Briefs and ownership

- **Assign test files explicitly.** A slice that adds tests writes `tests/<name>.rs`; if
  the brief names only `src/`, the author edits outside its list and the handoff fails by
  the skill's own rule. List the source file *and* its test file in OWNED FILES.
- **Private symbols are a slice boundary bug.** When slice B needs a helper private to
  slice A's file, put the one-line visibility change in A's brief, or land it as a
  pre-wave coordinator commit. Two authors on one file is never the fix.
- **Verify owned files and code anchors before dispatch.** Coordinator must `grep`/verify every owned path and referenced symbol exists on HEAD before fanning out; unverified guesses caused 3/6 slices in one wave to stall or roll back.
- **Never bundle two complex issues into one local worker slice.** One coherent surface per slice; bundled multi-issue slices consistently hit 30-min timeouts on 35B models.
- **Background is not context.** Workers cannot see the coordinator's history. Anything a
  worker needs — command syntax, expected markers, file paths — is in the brief as literal
  text.

## Verification

- **Verify the binary, not the source.** A worker can report PASS from a stale release
  binary. Any claim about runtime behaviour names the binary path and version it exercised
  (`cuttle --version`, mtime), or the verdict is unverified.
- **Re-run a reported CLI failure yourself before filing a bug.** At least one "invalid
  syntax" report was the coordinator's brief, not the CLI. Check the exact command, then
  decide whether cuttle is wrong.
- **Close a ticket only after the integrated trunk passes.** Partial work gets a comment
  saying what landed and what remains. Never close on "worker said done".

## Running parallel builds

- Parallel workers in one worktree serialize on `target/`. That is acceptable — the cache
  makes serialization faster than N fresh target dirs. Give each author
  `CARGO_TARGET_DIR=.agents/targets/<slice>` only when serialization actually blocks the
  wave, and never let an author run a full build or the full suite.
- A local worker that base64/sed-reads a file instead of using `read` will not converge.
  Take its partial result, re-dispatch once with literal old/new anchors, and if it fails
  again do the edit yourself and say so.
- **Never retry a blocked supervisor call after a timeout.** If escalating to the coordinator times out (e.g., coordinator hit rate limits), immediately return an `ESCALATE` handoff instead of retrying for another 10 minutes.
- **Cap exploration turns.** Batch reads using file-read/search tools rather than piecemeal shell `sed`/`grep` turns; begin editing within ≤8 exploration turns.
- **Doers never design (`thinking: high` trap).** Running a worker at `thinking: high` with a vague brief (`gh issue view`, "figure out the layout") caused 60–96% thinking-token burn and 30m zero-edit timeouts. Scouts (`thinking: off`) gather facts; Brain writes Execution-Ready Work Orders; Doers run at `thinking: low` with no extra extensions/MCP overhead.
- **Disable prompt-compression middleware on local workers.** Mid-read code block collapsing triggered infinite `sed`/`python3` re-read loops while local KV prefix cache already hits ~87%.
- **No blocking supervisor calls in backlog Doers.** Unreachable supervisors cost 600s timeouts per blocked child; Doers escalate immediately and free their slot.
- **Guard `exclusive_group` and `supports_vision` in `cluster.yaml`.** Prevents mid-stream `llama-swap` SIGTERMs and vision-to-GGUF 500s.
