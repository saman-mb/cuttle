# Contributing

Thanks for helping. This project is early; small, focused PRs are best.

## Dev setup

```bash
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
cargo install --path . --root ~/.local --force
```

## Adding an adapter

See `docs/adapter-contract.md`. An adapter is a module in
`src/controller/adapters/` implementing `BackendAdapter` (`models()` and, if
supported, `activity()`, `load()`, `unload()`). Add a mock-HTTP test; no GPU
required.

## Changing the schema

1. Update validation and types in `src/schema.rs`.
2. Update `examples/*/cluster.yaml`.
3. Add/extend tests in `tests/rs_render.rs` and `tests/rs_schema.rs`.
4. Update `docs/install.md` if user-visible.

Schema changes are versioned: bump `version` only for breaking changes.

## Pull requests

- Include tests for behaviour changes.
- Keep `src/` and `examples/` free of personal hostnames, paths, and API keys.
- One logical change per PR.
- Run `cargo test --all-targets && cargo clippy --all-targets -- -D warnings` before submitting.

## Releasing

Only code that changes the published crate needs a release. Docs, README,
CI, or internal changes ship without one — the crates.io copy is updated on
the next version that does.

1. Bump `version` in `Cargo.toml` and land it on `main`.
2. Tag it: `git tag -a vX.Y.Z -m "cuttle-local-llm vX.Y.Z" && git push origin vX.Y.Z`.
   The tag push runs tests only; it does **not** publish.
3. Publish deliberately: `gh workflow run ci.yml --ref vX.Y.Z`, then watch it.
   The job refuses to run from anything but a tag that matches the manifest
   version, and the `test` job (including `cargo publish --dry-run`) must pass
   first.

## Changing the CLI

The agent skills (`skills/*/SKILL.md`) and `INSTALL_PROMPT` in `src/skills.rs`
are the contract an agent follows. When you add, rename, or remove a command:

1. Land the command.
2. Update the skills and the prompt to use it. Never teach a shell bypass:
   no `curl` against the controller, no `mkdir` for setup, no explicit
   `cluster.yaml` argument on commands that resolve it themselves.
3. Run `cargo test --test rs_skills`. It fails on unknown commands, `curl`,
   `mkdir`, or explicit cluster paths in the contract.

## Code of conduct

Be decent. Harassment or gatekeeping is not welcome.
