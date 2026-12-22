# Routing

cuttle routes requests through four fixed tiers. The **names** are the
same for everyone; the **models each tier resolves to** are yours.

## Tiers

| Tier | Use for |
|---|---|
| `trivial` | Simple facts, status checks, single commands, mechanical follow-ups |
| `normal` | Routine code edits, running tests, installs, configuration, debugging |
| `heavy` | Architecture, strategy, research synthesis, deep debugging |
| `extreme` | Hardest problems: novel architecture, long-horizon planning |

## The DX ladder

| Level | You write | What happens |
|---|---|---|
| **0** | No `routing:` section | Auto-derive: sort by memory, bucket into tiers |
| **1** | `tiers: {normal: [qwen4-35b], heavy: [glm-5.3]}` | Names fixed, membership yours |
| **2** | Add `criteria`, `wait_ms`, `overflow` | Only when `route` shows something you don't like |

You never write what the system can derive from your models.

## Derivation rules

| Thing | Derived from | You write only if |
|---|---|---|
| Tier membership | model `memory_gb` | you disagree with the bucketing |
| Criteria prose | model names/sizes in each tier | `route` misroutes |
| Preflight | controller `/ensure`, bounded by the model's `wait_ms` budget (0 skips it) | `wait_ms`, below |
| `wait_ms` | model memory (34 GB→6s, 181 GB→60s) | a model needs more |
| Overflow model | last tier's last model | never |
| LiteLLM fallbacks | tier chain order | never |
| Vision handling | `vision: true` on the model | never |

## Solo models

Any model that needs **>60% of a host's memory ceiling** is automatically
treated as a solo model:

- Loading it requires **zero active requests** on ANY model on that host
- The controller unloads **all** other non-pinned models first
- The router returns `409 busy` if anything is in flight

This is generic — it catches a 181 GB model on a 256 GB Mac, a 40B model
on a 64 GB Mac, or a 100B model on a 128 GB Strix Halo.

## Safety guards

All lifecycle operations check per-model active requests before acting:

| Operation | Guard |
|---|---|
| `unload` | Returns 409 if the model has active requests. Fails **closed** (returns 503 if it can't verify) |
| `ensure` (solo) | Returns 409 if ANY model on the host has active requests |
| `ensure` (normal) | Returns 409 if models need to be evicted but any has active requests |
| `sweep` | Skips models with active requests, even if the global count is 0 |

## `model: auto`

Send `model: "auto"` to the gateway and the router:

1. Classifies your prompt via the `decisioning:` model, or a heuristic if none is configured or reachable
2. Calls the controller's preflight (`/ensure`) with the tier's wait budget
3. Walks the tier's chain until a model passes preflight
4. Forwards to LiteLLM with the resolved model name (transparent streaming)
5. Returns the response with an **`x-served-model`** header

Preflight has no mode map. The router resolves a wait budget for the chosen
model — per-model `wait_ms`, then the tier's, then `default` — and calls the
controller's `/ensure` with it; a `0` budget skips the ensure call. The
historical `routing.policy.preflight` key does nothing and is ignored if
present (issue #66).

## `cuttle route`

```bash
cuttle route cluster.yaml --prompt "fix this failing test"
```

Shows where a prompt *would* land — tier, model, preflight, wait, fallbacks —
without dispatching. Doubles as the debugging tool and the docs' live example.

## `POST /route`

The router's decision-only endpoint. Returns `{tier, confidence, model,
preflight, wait_ms, fallbacks}` without forwarding a completion. Used by the
Pi extension for session-aware routing.

## Decision log

Every auto-routed request is logged to JSONL:

```json
{"ts": 1767361234.5, "prompt_hash": "a3f8...", "tier": "normal",
 "model": "qwen4-35b", "preflight": "ensure", "fallbacks": []}
```

Located at `/tmp/cuttle-decisions.jsonl` (override with
`CUTTLE_DECISION_LOG`).

## Pi extension (optional)

The Pi extension adds **session stickiness** — tool continuations stay on the
same model to protect the prompt cache. It calls `POST /route` for fresh user
turns and returns the previous model for continuations.

```bash
cuttle harness install pi --site cluster.yaml
cuttle harness uninstall pi
```

Both paths (gateway `auto` and Pi extension) are independent and optional.

## Local worker profiles

Pool requests use `x-cuttle-session` or `x-session-id` for placement affinity
when supplied. Give each independent worker a distinct session. Otherwise a
valid `metadata.cuttle_worker` UUID separates workers with identical briefs.
The gateway strips this field before inference and uses a digest in memory.
Untagged requests retain the prompt fallback. Affinity is a preference.
Capacity and health can still move a worker between hosts.

With no active mode, legacy routing continues unchanged. Run `cuttle mode list`, `cuttle mode status` and `cuttle mode set speed --dry-run`. Switch with `cuttle mode set speed` or `cuttle mode set intelligence` after active leases and waiters drain. The TUI command palette offers both modes. Switching saves a backup and reloads the router. Models load on demand. Existing requests must finish before switching.

The following optional settings belong under the existing routing mapping. Substitute configured local model and host names.

```yaml
routing:
  active_mode: speed
  modes:
    speed:
      fast: [small]
      routine: [small]
      deep: [large]
      limits: {desktop: 4}
      hosts: {small: [desktop], large: [server]}
      thinking: {fast: 0, routine: 512, deep: 2048}
    intelligence:
      fast: [small]
      routine: [large]
      deep: [large]
```

Omitted lists inherit local-coder, local-fast and local-review membership, falling back to local-coder. Limits cap individual placements without raising engine limits. Send worker requests to `pool/local-worker`. Trivial tasks use fast workers. Normal tasks use routine workers in Speed and deep workers in Intelligence. Other tasks use deep workers. Session affinity, context, health and capacity still govern scheduling. Explicit model requests bypass profile classification.

The existing structured classifier remains the default. For a compatible local model set `decisioning.method` to `decisions` with its model and API base ending in `/v1`. Cuttle submits a choice question to `/decisions`. Invalid answers fall back to heuristics. Use `heuristic` to skip inference.

Run `cuttle bench --mode speed` on an active Speed cluster or `cuttle bench --model small --workers 4` for a local model. The short exact-output test stops at errors or marginal gains of 5% or less. Confirm performance with representative work before adjusting limits. The command does not change engine settings.

## Choosing a profile per swarm

Enable with `cuttle mode set auto`. Run `cuttle mode resolve --context "the overall goal and constraints"` once per swarm. Give every worker the returned pool and use its advertised capacity. Cuttle maps trivial and normal objectives to Speed and harder objectives to Intelligence. Each worker then gets a separate task classification within those host, model and thinking limits. Both profiles share hardware leases. Concurrent swarms do not rewrite the cluster configuration.

For direct API clients using `pool/local-worker`, pass a shared `swarm_context` string in the request body. Cuttle removes it before forwarding. Without that field the router uses the first user turn or the task itself. The resolved pool avoids repeating the profile decision. Manual Speed and Intelligence stay fixed until changed.

Profile capacity counts one model per engine when a swap might be needed.
A coordinator and workers may run on different models on the same backend
when a fresh probe shows both models loaded. An explicit backend
`exclusive_group` always prevents simultaneous use of different models.
Pool limits still account for other active requests on the same host.

Click **Decision engine** in the coordinator TUI, then select a local classifier. The header shows the configured model and the engine used for the last classification, including heuristic fallback. The selector uses local placements by default. To curate choices, configure a top-level `decision_engines` mapping. Each entry uses the same fields as `decisioning`. Only use a native endpoint that supports the decisions API.

```yaml
decision_engines:
  General:
    model: local-chat
    base_url: http://127.0.0.1:8000/v1
  Dedicated:
    model: local-classifier
    base_url: http://127.0.0.1:8001/v1
    method: decisions
```

## Local model names

Use a precision suffix such as `-4bit` or `-8bit` on Cuttle aliases. Give different precisions separate aliases when they should be routed independently. Generated names retain variant information such as the GGUF quant. The console and dashboard display known precision while preserving the engine’s original model ID. For custom aliases, supply `--quant` when adding a model whose ID and file name do not identify its precision. Unknown depth is left unspecified.
