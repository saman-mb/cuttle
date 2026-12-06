# Repository Rules

- **Trunk-based development on `main`:** Commit and work directly on `main`. Do not create feature branches or git worktrees unless the user explicitly asks for one.
- **Verification before commit:** Run `cargo test --all-targets && cargo clippy --all-targets -- -D warnings` cleanly before committing or pushing.
- **Keep trunk clean:** Never commit build artifacts (`target/`), local cluster files, API keys, or temporary scratch files.
