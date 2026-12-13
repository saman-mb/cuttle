# field-notes — failure modes already paid for

Lessons from real cuttle swarm runs on this repo. Each line is a mistake the coordinator
had to repair mid-run. Read before slicing; add a line only after a run proves it.

## Isolation

- **Repo rule beats skill default.** When the repo has a "work in a worktree, never in
  place" rule, one shared worktree for the whole run satisfies both the repo rule and
  disjoint file ownership. The skill's "no worktree by default" is for repos without one.
- **The whole wave shares one worktree.** Per-author worktrees add merge steps and buy
  nothing once ownership is disjoint. Merge is the coordinator's job at the end.
- **Never touch another session's worktrees.** Existing `.worktrees/*` from other runs are
  not yours: leave them, name them in the report, do not prune them.

## Briefs and ownership

- **Assign test files explicitly.** A slice that adds tests writes `tests/<name>.rs`; if
  the brief names only `src/`, the author edits outside its list and the handoff fails by
  the skill's own rule. List the source file *and* its test file in OWNED FILES.
- **Private symbols are a slice boundary bug.** When slice B needs a helper private to
  slice A's file, put the one-line visibility change in A's brief, or land it as a
  pre-wave coordinator commit. Two authors on one file is never the fix.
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
