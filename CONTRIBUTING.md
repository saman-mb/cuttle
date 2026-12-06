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

## Code of conduct

Be decent. Harassment or gatekeeping is not welcome.
