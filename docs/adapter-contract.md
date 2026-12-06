# Adapter contract

Adapters let the controller manage runtimes with different capabilities.
Every adapter lives in `src/controller/adapters/` and implements the async
`Adapter` trait:

| Method / type | Required | Purpose |
|---|---|---|
| `backend_name(&self) -> &'static str` | yes | Identifier used in errors and capabilities |
| `capabilities(&self) -> Capabilities` | yes | `{supports_ensure, supports_unload, supervise}` |
| `models(&self, client, base) -> Result<Vec<BackendModel>>` | yes | Loaded/known models on that backend |
| `available(&self, client, base) -> Result<Vec<String>>` | default | Model ids (defaults to `models().map(id)`) |
| `activity(&self, client, base) -> Result<BackendActivity>` | default empty | Memory use, max, active requests, pressure |
| `load(&self, client, base, model_id)` | optional | Make a model resident |
| `unload(&self, client, base, model_id)` | optional | Free a model |

`BackendModel` fields: `id`, `loaded`, `loading`, `size_bytes`,
`last_access`, `pinned`, `is_default`, `raw`.

`BackendActivity` fields: `used_bytes`, `max_bytes`, `active_requests`,
`pressure`, `raw`.

## Modes

| Mode | Used when | Behaviour |
|---|---|---|
| `ensure` | `capabilities().supports_ensure` | Evict idle non-pinned models if needed, load target, wait up to the tier budget |
| `check` | adapter cannot load/unload | Read-only availability; router falls back if unavailable |
| `skip` | cloud or managed elsewhere | No call |

## Built-in adapters

| Adapter | Ensure | Notes |
|---|---|---|
| `omlx` | ✅ | `/admin/api/models`, `/{id}/load`, `/{id}/unload`, `/activity` |
| `llama_swap` | ❌ | `/running`; llama-swap swaps on the next request |
| `ollama` | ❌ | `/api/ps`; explicit unload via `keep_alive=0` |
| `lmstudio` | ❌ | `/api/v1/models`; explicit unload via REST |
| `vllm` | ❌ | `/v1/models` read-only check |
| `mtplx` | ❌ | `/v1/models` read-only; pair with `kind: supervised` for process lifecycle |
| `supervised` | ✅ | Generic supervised subprocess health-wait & signal stop |
| `generic` | ❌ | OpenAI-compatible `/v1/models` read-only check |

## Adding a runtime

1. Create `src/controller/adapters/<name>.rs` implementing `Adapter`.
2. Register it in `src/controller/adapters/mod.rs` (`adapter_for`).
3. Add a backend block to `cluster.yaml`:

```yaml
hosts:
  <host>:
    backend:
      <name>:
        kind: <kind>          # e.g. supervised
        gateway_url: http://host:port/v1
        control_url: http://host:port
```

4. Add a test in `tests/rs_adapters.rs` with a mocked HTTP server; no GPU
   required.

Keep adapters small and defensive: a missing endpoint should return an error,
and the controller should surface it as `unavailable`, never panic.
