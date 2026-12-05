<p align="center">
  <img src="docs/assets/readme-header.png" alt="Pixel-art observatory and home lab at night, with servers connected to the stars" width="100%">
</p>

<p align="center">
  <img src="docs/assets/logo.png" alt="llmcluster logo" width="112">
</p>

<h1 align="center">llmcluster</h1>

<p align="center">
  <a href="https://github.com/saman-mb/local-llm-cluster/actions/workflows/ci.yml"><img src="https://github.com/saman-mb/local-llm-cluster/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License: Apache 2.0"></a>
  <a href="https://www.python.org/"><img src="https://img.shields.io/badge/python-3.11%2B-3776AB.svg" alt="Python 3.11+"></a>
  <img src="https://img.shields.io/badge/status-v0.1-orange.svg" alt="Status: v0.1">
</p>

<p align="center"><strong>Site-as-code for heterogeneous home LLM clusters.</strong></p>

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

## Requirements

- Python 3.11+
- Docker with Compose v2 (Docker Desktop on macOS/Windows; Docker Engine + the compose plugin on Linux)
- At least one inference backend, running and reachable from Docker: oMLX, llama.cpp / llama-swap, Ollama, vLLM, LM Studio, or MTPLX. A cloud-only site works too.
- Optional: a Kev-9B classifier on `:9931`. Without it, auto-routing falls back to the default tier.

## Quickstart

**Full guide: [docs/install.md](docs/install.md)** — prerequisites, manual path,
cloud-only, multiple machines, networking, troubleshooting, upgrades.

```bash
git clone https://github.com/saman-mb/local-llm-cluster
cd local-llm-cluster

python3 -m venv .venv && . .venv/bin/activate
pip install -e .

llmcluster up
```

`up` is the one-command path: it detects this machine and its running backends,
writes `site.yaml`, renders the stack, copies the LiteLLM config, creates
`.env`, starts Docker Compose with health checks, then runs `doctor` and prints
the dashboard URL.

If `site.yaml` already exists, `up` uses it. Editing models or placements later
still needs LiteLLM restarted (the dashboard Settings view warns you):

```bash
docker compose -f docker/compose.yml restart litellm
```

### Manual path

If you want each step separately:

```bash
llmcluster probe > site.yaml      # inspect/edit the generated file
llmcluster validate site.yaml
llmcluster render site.yaml --out rendered
cp rendered/litellm.yaml docker/litellm.yaml
cp .env.example .env              # add cloud API keys if needed
docker compose -f docker/compose.yml up -d --build
llmcluster doctor site.yaml
open http://localhost:8080
```

Then:

```bash
# Auto-routing for any OpenAI client
curl -s -H "Authorization: Bearer sk-local-gateway" \
  -H "Content-Type: application/json" \
  localhost:4000/v1/chat/completions \
  -d '{"model":"auto","messages":[{"role":"user","content":"Say OK"}]}'

# See where a prompt would land
llmcluster route site.yaml --prompt "fix this failing test"

# Optional: Pi extension for session stickiness
llmcluster harness install pi --site site.yaml
```

## Editing configuration

The dashboard's **Settings** view edits `site.yaml` in place:

- **Routing tiers** — which models belong to trivial / normal / heavy / extreme.
- **Policy** — idle eviction minutes, memory headroom, default tier.
- **Advanced** — the full `site.yaml`, with validation and timestamped backups.

Saves are validated first, written with a backup in `backups/`, then the router and controller reload automatically. Model, host, or placement changes need LiteLLM restarted as well:

```bash
docker compose -f docker/compose.yml restart litellm
```

The dashboard is bound to `127.0.0.1` and writes only `site.yaml`.

## Commands

| Command | Purpose |
|---|---|
| `probe` | Detect OS/chip/RAM/backends → starter `site.yaml` |
| `up` | Probe, render, and start the whole stack |
| `down` | Stop the stack |
| `status` | Show stack container status |
| `validate <site>` | Schema + memory-ceiling checks |
| `render <site> --out DIR` | Emit LiteLLM/llama-swap/controller/harness configs |
| `doctor <site>` | Check gateway and backend health |
| `controller --site <site>` | Run the lifecycle controller on `:8099` |
| `router <site>` | Run the auto-routing proxy on `:4000` |
| `dashboard --site <site>` | Run the cluster dashboard on `:8080` |
| `route <site> --prompt "…"` | Show where a prompt would be routed |
| `harness install pi --site <site>` | Install the Pi router extension |

## Troubleshooting

| Symptom | Fix |
|---|---|
| Dashboard says **controller offline** | `docker compose -f docker/compose.yml ps` and `logs dashboard`. The compose file already points the dashboard at `http://llmcluster-controller:8099`. |
| Dashboard is empty / no machines | The controller cannot reach a backend. Backends on the same machine must be reachable as `host.docker.internal`, not `localhost`, from containers. |
| Router always picks the default tier | The classifier is not reachable from inside the router container. Set `CLASSIFIER_URL` for the router, e.g. `CLASSIFIER_URL=http://host.docker.internal:9931/v1` on macOS/Windows. Without a classifier this is expected and harmless. |
| Cloud models return 401 | Put the provider key in `.env` (see `.env.example`) and restart: `docker compose -f docker/compose.yml up -d`. |
| `docker compose` says port is already allocated | Change the host side of `4000`, `4001`, `8080`, or `8099` in `docker/compose.yml`. |
| Settings save fails | The dashboard needs `site.yaml` mounted read-write and a writable backups directory; the provided compose file mounts both. |
| Model loads but requests 404 | The `model_id` in `site.yaml` must match the backend's own model id. Fix it, then `llmcluster render` and restart LiteLLM. |

## Upgrading

```bash
git pull
. .venv/bin/activate && pip install -e .
llmcluster render site.yaml --out rendered
cp rendered/litellm.yaml docker/litellm.yaml
docker compose -f docker/compose.yml up -d --build
```

Stop with `docker compose -f docker/compose.yml down`. Add `-v` only if you also want to delete the LiteLLM Postgres volume.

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
docs/                  installation, adapter contract, hardware notes, routing
tests/                 schema, golden renders, controller/router unit tests
```

## Status / roadmap

- v0.1: schema + renderer + controller + router + dashboard
- v0.2: deeper Ollama/vLLM lifecycle (keep_alive, load/unload), planner intelligence, benchmark catalog
- v0.3: multi-arch images, community example gallery

## License

Apache-2.0.
