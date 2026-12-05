# Adapter contract

Adapters let the controller manage runtimes with different capabilities.
Every adapter lives in `llmcluster/controller/adapters/` and exposes:

| Function | Required | Purpose |
|---|---|---|
| `models(base_url) -> list[BackendModel]` | yes | Loaded/known models on that backend |
| `activity(base_url) -> BackendActivity` | no | Memory use, max, active requests, pressure |
| `load(base_url, model_id)` | no | Make a model resident |
| `unload(base_url, model_id)` | no | Free a model |
| `SUPPORTS_ENSURE` | yes | `True` only if load/unload are real |

`BackendModel` fields: `id`, `loaded`, `loading`, `size_bytes`, `last_access`,
`pinned`, `is_default`, `raw`.

## Modes

| Mode | Used when | Behaviour |
|---|---|---|
| `ensure` | adapter has `SUPPORTS_ENSURE` | Evict idle non-pinned models if needed, load target, wait up to the tier budget |
| `check` | adapter cannot load/unload | Read-only availability; router falls back if unavailable |
| `skip` | cloud or managed elsewhere | No call |

## Built-in adapters

| Adapter | Ensure | Notes |
|---|---|---|
| `omlx` | ✅ | `/admin/api/models`, `/{id}/load`, `/{id}/unload`, `/activity` |
| `llama_swap` | ❌ | `/running`; llama-swap swaps on the next request |
| `mtplx` | ❌ | `/v1/models`; no admin API, manual start |

## Adding a runtime

1. Create `adapters/<name>.py` implementing `models` (+ `load`/`unload` if the
   runtime exposes them).
2. Register it in `adapters/__init__.py`.
3. Add a backend block to `site.yaml`:

```yaml
backend:
  <name>:
    gateway_url: http://host:port/v1
    control_url: http://host:port
```

4. Add a test with a mocked HTTP server; no GPU required.

Keep adapters small and defensive: a missing endpoint should raise, and the
controller should surface it as `unavailable`, never crash.
