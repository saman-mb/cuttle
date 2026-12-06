# Adapter contract

Adapters let the controller manage runtimes with different capabilities.
Every adapter lives in `src/controller/adapters/` and implements the async
`BackendAdapter` trait:

| Method / constant | Required | Purpose |
|---|---|---|
| `models(&self, base_url) -> Result<Vec<BackendModel>>` | yes | Loaded/known models on that backend |
| `activity(&self, base_url) -> Result<BackendActivity>` | default empty | Memory use, max, active requests, pressure |
| `load(&self, base_url, model_id)` | optional | Make a model resident |
| `unload(&self, base_url, model_id)` | optional | Free a model |
| `supports_ensure(&self) -> bool` | yes | `true` only if load/unload are real |

`BackendModel` fields: `id`, `loaded`, `loading`, `size_bytes`, `last_access`,
`pinned`, `is_default`, `raw`.

## Modes

| Mode | Used when | Behaviour |
|---|---|---|
| `ensure` | adapter reports `supports_ensure() == true` | Evict idle non-pinned models if needed, load target, wait up to the tier budget |
| `check` | adapter cannot load/unload | Read-only availability; router falls back if unavailable |
| `skip` | cloud or managed elsewhere | No call |

## Built-in adapters

| Adapter | Ensure | Notes |
|---|---|---|
| `omlx` | ✅ | `/admin/api/models`, `/{id}/load`, `/{id}/unload`, `/activity` |
| `llama_swap` | ❌ | `/running`; llama-swap swaps on the next request |
| `ollama` | ✅ (unload only) | `/api/ps`, `keep_alive=0` explicit unload |
| `lmstudio` | ✅ | `/api/v1/models`, `/load`, `/unload` |
| `vllm` | ❌ | `/v1/models` read-only check |
| `mtplx` | ✅ (supervised) | `/v1/models` + supervised process lifecycle |
| `supervised` | ✅ | Generic supervised subprocess health-wait & signal stop |
| `generic` | ❌ | OpenAI-compatible `/v1/models` read-only check |

## Adding a runtime

1. Create `src/controller/adapters/<name>.rs` implementing `BackendAdapter`.
2. Register it in `src/controller/adapters/mod.rs`.
3. Add a backend block to `cluster.yaml`:

```yaml
backends:
  <name>:
    kind: <kind>
    gateway_url: http://host:port/v1
    control_url: http://host:port
```

4. Add a test in `tests/rs_adapters.rs` with a mocked HTTP server; no GPU required.

Keep adapters small and defensive: a missing endpoint should return an error,
and the controller should surface it as `unavailable`, never panic.
