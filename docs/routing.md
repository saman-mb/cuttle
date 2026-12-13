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
| **1** | `tiers: {normal: [qwen4-35b], heavy: [cloud-glm-5.3]}` | Names fixed, membership yours |
| **2** | Add `criteria`, `wait_ms`, `overflow` | Only when `route` shows something you don't like |

You never write what the system can derive from your models.

## Derivation rules

| Thing | Derived from | You write only if |
|---|---|---|
| Tier membership | model `memory_gb` + cloud flag | you disagree with the bucketing |
| Criteria prose | model names/sizes in each tier | `route` misroutes |
| Preflight | controller `/ensure`, bounded by the model's `wait_ms` budget (0 skips it) | `wait_ms`, below |
| `wait_ms` | model memory (34 GB→6s, 181 GB→60s, cloud→0) | a model needs more |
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
