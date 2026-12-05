# llmcluster

**Site-as-code for heterogeneous home LLM clusters.**

One `site.yaml` describing your hosts, models, placements and routing policy.
`llmcluster` renders the configs for the tools you already run — LiteLLM,
llama-swap, oMLX, MTPLX — and adds what those tools lack: auto-routing with
tier classification, model preflight, idle eviction, and a dashboard.

> Working name. Early v0.1 — the renderer, controller, router, and dashboard
> are functional.

## Why

Home labs increasingly mix an Apple Silicon box (MLX/oMLX), an AMD Strix Halo
box (llama.cpp Vulkan), maybe an NVIDIA card, and a cloud fallback. The big
projects solve pieces: LiteLLM routes, llama-swap swaps on one host, oMLX
manages memory on one host, LocalAI/GPUStack target clusters or NVIDIA.

**Nobody packages the whole concept for a heterogeneous home cluster.**
`llmcluster` is that layer: declarative, runtime-agnostic, Docker-deployable,
with explicit fallbacks and no silent model substitutions.

## What it is not

- Not an inference engine — bring oMLX, llama.cpp, llama-swap, Ollama, vLLM.
- Not a new gateway — the rendered stack uses LiteLLM behind our router.
- Not Kubernetes — one compose file, no control plane.

## Architecture

```
client ──► router :4000 ──► litellm :4001 ──► backends
              │
              ├── model: "auto" → classify (Kev) → preflight → forward
              ├── POST /route → decision only (Pi extension calls this)
              ├── everything else → passthrough to litellm
              └── GET /healthz → counters + latency

controller :8099 ──► oMLX / llama-swap / MTPLX (lifecycle: load/unload/idle)

dashboard :8080 ──► memory map · model actions · route test · activity feed
```

Both paths are independent and optional: use `model: auto` on the gateway
for every OpenAI client, or install the Pi extension for session stickiness,
or both, or neither.

## Quickstart

```bash
git clone https://github.com/saman-mb/local-llm-cluster
cd local-llm-cluster

python3 -m venv .venv && . .venv/bin/activate
pip install -e ".[dev]"

cp examples/single-mac/site.yaml site.yaml
llmcluster validate site.yaml
llmcluster render site.yaml --out rendered
cp rendered/litellm.yaml docker/litellm.yaml

docker compose -f docker/compose.yml up -d --build
```

Then:

```bash
# Dashboard: memory map, kill models, route test
open http://localhost:8080

# Auto-routing for any OpenAI client
curl -s -H "Authorization: Bearer sk-local-gateway" \
  -H "Content-Type: application/json" \
  localhost:4000/v1/chat/completions \
  -d '{"model":"auto","messages":[{"role":"user","content":"Say OK"}]}'

# See where a prompt would land
llmcluster route --site site.yaml --prompt "fix this failing test"

# Optional: Pi extension for session stickiness
llmcluster harness install pi --site site.yaml
```

## Commands

| Command | Purpose |
|---|---|
| `probe` | Detect OS/chip/RAM/backends → starter `site.yaml` |
| `validate <site>` | Schema + memory-ceiling checks |
| `render <site> --out DIR` | Emit LiteLLM/llama-swap/controller/harness configs |
| `doctor <site>` | Check gateway and backend health |
| `controller --site <site>` | Run the lifecycle controller on `:8099` |
| `router --site <site>` | Run the auto-routing proxy on `:4000` |
| `dashboard --site <site>` | Run the cluster dashboard on `:8080` |
| `route --site <site> --prompt "…"` | Show where a prompt would be routed |
| `harness install pi --site <site>` | Install the Pi router extension |

## Routing

Four fixed tiers, same for everyone — **trivial → normal → heavy → extreme**.
Model membership is yours. Everything else derives from your fleet.

| Level | You write | What happens |
|---|---|---|
| 0 | nothing | Auto-derive from model sizes + cloud flags |
| 1 | `tiers: {normal: [qwen4-35b], heavy: [cloud-glm-5.3]}` | Names fixed, membership yours |
| 2 | Add `criteria`, `wait_ms`, `overflow` | Only when `route` shows something you don't like |

Preflight is controller-owned: oMLX models get `ensure` (evict + load),
llama-swap/MTPLX get `check` (read-only), cloud gets `skip`. The router never
configures backend mechanics.

Responses from `model: auto` carry an **`x-served-model`** header — you always
know which model actually served the request. No silent substitutions.

## Repo layout

```
llmcluster/            CLI, schema, renderer, probe, doctor
llmcluster/controller/ lifecycle service + adapters (omlx, llama-swap, mtplx)
llmcluster/router/     auto-routing proxy + classifier + decision log
llmcluster/dashboard/  web dashboard (memory map, actions, activity feed)
llmcluster/harness/    Pi extension installer + templates
examples/              single-mac, mac-plus-strix-halo
docker/                controller/router/dashboard images + compose
docs/                  quickstart, adapter contract, hardware notes, routing
tests/                 schema, golden renders, controller/router unit tests
```

## Status / roadmap

- v0.1: schema + renderer + controller + router + dashboard
- v0.2: planner intelligence, Ollama/vLLM adapters, benchmark catalog
- v0.3: multi-arch images, community example gallery

## License

Apache-2.0.
