# Repository Rules

- **Keep all distributed skills harness-agnostic.** This includes every reference, example and install prompt. Describe capabilities, inputs, outcomes and recovery using the Cuttle CLI. Put client names, extension APIs, tool schemas, client-specific commands, settings and installation paths in harness adapters or client documentation only. A new client must be usable without editing a shared skill.
- **Keep Cuttle cluster-agnostic.** Discover topology, roles, engines, models, capacity and routes from configuration, capabilities and live state. Never key behavior on a particular operator's hostname, model inventory, hardware, paths, network addresses or benchmarks. Keep real deployment details in private local configuration. Use synthetic examples and fixtures. Check changes to defaults, UI, tooling and documentation for portability before release.


- **Read `.agents/wiki/PITFALLS.md` before dispatching swarm workers or editing under a worktree** — it lists audited failure patterns for this repo.

- **Trunk-based development on `main`:** `main` is trunk. No long-lived branches, no pull requests — every change lands as a fast-forward merge into `main`.
- **Work in a worktree, never in place:** Create a short-lived worktree and throwaway branch for each task (`git worktree add .worktrees/<slug> -b <type>/<slug> main`), do the work there, and remove it once merged. Keep `.worktrees/` out of git via `.git/info/exclude`, not a committed `.gitignore` entry.
- **Verify in the worktree before merging to trunk:** `cargo test --all-targets && cargo clippy --all-targets -- -D warnings` must pass cleanly before `git merge --ff-only <branch>` into `main`. Then `git worktree remove <path> && git branch -d <branch>`.
- **Keep diffs scoped:** Do not run repo-wide formatters (`cargo fmt` rewrites ~30 files here). Touch only the files the change requires — no drive-by reformatting.
- **Keep trunk clean:** Never commit build artifacts (`target/`), local cluster files, API keys, or temporary scratch files. Leave unrelated in-progress edits in the working tree alone.

## Ticket Definition of Done (DoD)

A ticket (GitHub issue / swarm workorder) is done only when **all** of the following hold:

1. **Acceptance criteria verified:** every `Required` bullet in the workorder is implemented and each named test exists and passes. No `NEVER` (out-of-scope) item was violated.
2. **Gate green:** `cargo test --all-targets && cargo clippy --all-targets -- -D warnings` pass clean in the worktree. For non-code changes (docs/config-only), state explicitly why the gate does not apply.
3. **Merged to trunk:** fast-forward merge into `main` (`git merge --ff-only <branch>`), then `git worktree remove <path> && git branch -d <branch>` in the same sitting.
4. **Issue closed:** the corresponding GitHub issue is closed as part of the merge (reference `Closes #N` in the commit message or close manually immediately after push).
5. **Trunk clean:** no build artifacts, cluster files, API keys, or scratch files committed; no unrelated files touched.
6. **Decide-type tickets:** a `decide:` ticket is done when the decision is written down (issue body or docs/), the chosen option is recorded in the issue, and any follow-up work is captured as new issues — not left implicit.
