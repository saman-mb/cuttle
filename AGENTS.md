# Repository Rules

- **Trunk-based development on `main`:** `main` is trunk. No long-lived branches, no pull requests — every change lands as a fast-forward merge into `main`.
- **Work in a worktree, never in place:** Create a short-lived worktree and throwaway branch for each task (`git worktree add .worktrees/<slug> -b <type>/<slug> main`), do the work there, and remove it once merged. Keep `.worktrees/` out of git via `.git/info/exclude`, not a committed `.gitignore` entry.
- **Verify in the worktree before merging to trunk:** `cargo test --all-targets && cargo clippy --all-targets -- -D warnings` must pass cleanly before `git merge --ff-only <branch>` into `main`. Then `git worktree remove <path> && git branch -d <branch>`.
- **Keep diffs scoped:** Do not run repo-wide formatters (`cargo fmt` rewrites ~30 files here). Touch only the files the change requires — no drive-by reformatting.
- **Keep trunk clean:** Never commit build artifacts (`target/`), local cluster files, API keys, or temporary scratch files. Leave unrelated in-progress edits in the working tree alone.
