# Contributing

Thanks for helping. This project is early; small, focused PRs are best.

## Dev setup

```bash
python3 -m venv .venv && . .venv/bin/activate
pip install -e ".[dev]"
pytest
```

## Adding an adapter

See `docs/adapter-contract.md`. An adapter is a module in
`llmcluster/controller/adapters/` with `models()` and, if supported,
`activity()`, `load()`, `unload()`. Add a mock-HTTP test; no GPU required.

## Changing the schema

1. Update `SCHEMA` in `llmcluster/schema.py`.
2. Update `examples/*/site.yaml`.
3. Add/extend tests in `tests/test_render.py`.
4. Update `docs/quickstart.md` if user-visible.

Schema changes are versioned: bump `version` only for breaking changes.

## Pull requests

- Include tests for behaviour changes.
- Keep `core/` free of personal hostnames, paths, and API keys.
- One logical change per PR.
- Run `pytest` before submitting.

## Code of conduct

Be decent. Harassment or gatekeeping is not welcome.
