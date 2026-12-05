# llmcluster

**Site-as-code for heterogeneous home LLM clusters.**

One `site.yaml` describing your hosts, models, placements and routing policy.
`llmcluster` renders the configs for the tools you already run — LiteLLM,
llama-swap, oMLX, MTPLX — and adds the lifecycle controller those tools lack:
model preflight, idle eviction, and memory-aware placement across machines.

> Working name. Early v0.1 — the renderer and controller are functional; the
> planner and more adapters are next.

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
- Not a new gateway — the rendered stack uses LiteLLM.
- Not Kubernetes — one compose file, no control plane.

## Quickstart (single Mac with oMLX)

```bash
git clone https://github.com/saman-mb/local-llm-cluster
cd local-llm-cluster

python3 -m venv .venv && . .venv/bin/activate
pip install -e ".[dev]"

cp examples/single-mac/site.yaml site.yaml
llmcluster validate site.yaml
llmcluster render site.yaml --out rendered
```

Rendered artifacts:

```
rendered/litellm.yaml            # gateway + fallbacks
rendered/controller.json         # lifecycle controller config
rendered/harness-opencode.json   # optional client snippet
rendered/harness-pi.json         # optional client snippet
```

Run the lifecycle controller in Docker:

```bash
docker compose -f docker/compose.yml up -d --build
curl -s localhost:8099/state | jq .
```

Start your inference runtimes (oMLX/LM Studio/llama-swap) and point LiteLLM at
`rendered/litellm.yaml`, or add the rendered controller to your existing
compose stack.

## Commands

| Command | Purpose |
|---|---|
| `llmcluster probe` | Detect OS/chip/RAM/backends → starter `site.yaml` |
| `llmcluster validate <site>` | Schema + memory-ceiling checks |
| `llmcluster render <site> --out DIR` | Emit LiteLLM/llama-swap/controller/harness configs |
| `llmcluster doctor <site>` | Check gateway and backend health |
| `llmcluster controller --site <site>` | Run the lifecycle controller on `:8099` |
| `llmcluster harness install pi --site <site>` | Install the generic Pi router extension + model registry entries |

Controller endpoints: `GET /state`, `POST /ensure?model=…&wait_ms=…`,
`POST /unload?model=…`, `POST /sweep?idle_minutes=…`, `GET /healthz`.

## How it works

```mermaid
graph LR
  S[site.yaml] --> V[validate]
  V --> R[render]
  R --> L[LiteLLM config]
  R --> W[llama-swap config]
  R --> O[oMLX settings / MTPLX commands]
  R --> H[harness snippets]
  L --> G[gateway :4000]
  C[controller :8099] --> O
  C --> W
  H --> G
```

- **Placements** bind a model to a host + backend + native model id.
- **Tiers** (`trivial`/`normal`/`heavy`/`extreme`) and fallbacks are site data,
  rendered into LiteLLM and into optional harness snippets.
- **Preflight** (`ensure`/`check`/`skip`) and idle eviction live in the
  controller, with per-tier wait budgets.
- **Guards:** never unload active, pinned or default models; headroom is
  configurable; a per-model lock prevents concurrent eviction races.

## Repo layout

```
llmcluster/            CLI, schema, renderer, probe, doctor
llmcluster/controller/ lifecycle service + adapters (omlx, llama-swap, mtplx)
examples/              single-mac, mac-plus-strix-halo
docker/                controller image + compose
docs/                  quickstart, adapter contract, hardware notes
tests/                 schema, golden renders, controller unit tests
```

## Status / roadmap

- v0.1: schema + renderer + controller (oMLX ensure, llama-swap/MTPLX check)
- v0.2: planner intelligence, Ollama/vLLM adapters, benchmark catalog
- v0.3: multi-arch images, community example gallery

## License

Apache-2.0.
