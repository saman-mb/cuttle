# Installation

This guide takes you from a clean machine to a running cluster with a dashboard.
There are two paths:

- **Fast path:** one command, `llmcluster up`.
- **Manual path:** probe, inspect, render, and start each piece yourself.

Both produce the same stack.

## What gets installed

`llmcluster` itself is a Python CLI. The Docker stack it renders has four services:

| Service | Port | Role |
|---|---|---|
| router | `4000` | OpenAI-compatible entry point; `model: "auto"` routing |
| LiteLLM | `4001` | upstream gateway (internal; use the router) |
| controller | `8099` | load/unload/idle eviction; bound to `127.0.0.1` |
| dashboard | `8080` | fleet, models, routing, settings; bound to `127.0.0.1` |

**Inference engines are not bundled yet.** oMLX, llama.cpp/llama-swap, Ollama,
vLLM, LM Studio, and MTPLX run natively so they can use the GPU. Packaging them
into one app is tracked in [#2](https://github.com/saman-mb/local-llm-cluster/issues/2).

## Requirements

- macOS 13+ (Apple Silicon or Intel) or Linux (x86_64/arm64).
  Windows works through WSL2 for now; native support is tracked in
  [#1](https://github.com/saman-mb/local-llm-cluster/issues/1).
- Python 3.11+.
- Docker with Compose v2:
  - macOS/Windows: Docker Desktop.
  - Linux: Docker Engine + the `docker compose` plugin.
- Ports `4000`, `4001`, `8080`, and `8099` free on the host.
- At least one inference backend running, or cloud API credentials.
- Disk: roughly 2–3 GB for images, plus your models.

## Fast path

From the repository root:

```bash
git clone https://github.com/saman-mb/local-llm-cluster
cd local-llm-cluster

python3 -m venv .venv
. .venv/bin/activate
pip install -e .

llmcluster up
```

`up` does the following:

1. If `site.yaml` is missing, probes this machine and the backends already
   running, then writes a starter `site.yaml` with the detected models.
2. Validates the site (schema, hosts, memory ceilings, tier references).
3. Renders `rendered/litellm.yaml`, `rendered/controller.json`, and any
   llama-swap/harness configs.
4. Copies `rendered/litellm.yaml` to `docker/litellm.yaml`.
5. Creates `.env` from `.env.example` if it does not exist.
6. Starts Docker Compose with `--build --wait`, so it blocks until the services
   pass their health checks.
7. Runs `llmcluster doctor` and prints the dashboard and router URLs.

Open **http://localhost:8080**.

Useful flags:

```bash
llmcluster up --dry-run     # probe/render/copy, print the compose command, do not start
llmcluster up --no-build    # use existing images
llmcluster up --no-wait     # do not wait for health checks
llmcluster up --no-doctor   # skip the final health report
```

### If no backend is detected

`up` still writes a valid starter with a `replace-me` model and starts the stack.
You will see:

```
warning: no inference backend detected — edit site.yaml or start one, then rerun
```

Start a backend (for example `ollama serve`), edit `site.yaml`, then run
`llmcluster up` again. The dashboard will show the model and the controller will
manage it once the backend is reachable.

### Review the generated site

`probe` is best-effort. Before relying on it, check:

- `model_id` matches the backend's own model id (oMLX and llama-swap are strict).
- `memory_gb` is realistic; it drives eviction and the memory map.
- `hosts.<host>.backend` URLs use `host.docker.internal` for engines on the
  Docker host. `llmcluster probe --native` writes `127.0.0.1` instead.
- tier membership reflects what you want: trivial / normal / heavy / extreme.

## Prepare a backend

The stack routes to whatever OpenAI-compatible endpoints you declare. Examples:

| Engine | Typical endpoint | Notes |
|---|---|---|
| oMLX | `http://127.0.0.1:8000` | Start the oMLX server; admin API enables load/unload |
| llama-swap | `http://127.0.0.1:8080` | Needs `model_file` per placement; reloads on demand |
| Ollama | `http://127.0.0.1:11434` | `ollama serve`; treated as self-managed |
| vLLM / LM Studio | any OpenAI-compatible port | Add a host/backend manually; probe only scans default ports |
| MTPLX | `http://127.0.0.1:8004` | No admin API; mark the backend `manual: true` |

For engines on the Docker host, the controller and LiteLLM reach them through
`host.docker.internal`. The compose file already adds the Linux host-gateway
mapping.

## Manual path

Use this when you want to see or change each artifact.

### 1. Install the CLI

```bash
git clone https://github.com/saman-mb/local-llm-cluster
cd local-llm-cluster
python3 -m venv .venv
. .venv/bin/activate
pip install -e .
```

### 2. Write `site.yaml`

```bash
llmcluster probe > site.yaml
$EDITOR site.yaml
llmcluster validate site.yaml
```

`probe` detects oMLX, llama-swap, Ollama, and MTPLX on their default ports and
enumerates their models. It writes Docker-reachable URLs
(`host.docker.internal`) for local backends. Use `probe --native` if you run
everything outside Docker.

A minimal local site:

```yaml
version: 1
name: my-cluster

hosts:
  primary:
    os: linux
    memory_gb: 64
    backend:
      ollama:
        gateway_url: http://host.docker.internal:11434/v1
        control_url: http://host.docker.internal:11434

models:
  llama3.2:
    memory_gb: 3
    placements:
      - host: primary
        backend: ollama
        model_id: llama3.2:latest

routing:
  tiers:
    normal: [llama3.2]
  policy:
    idle_minutes: 15
    headroom_gb: 8
    default_tier: normal
```

### 3. Render

```bash
llmcluster render site.yaml --out rendered
cp rendered/litellm.yaml docker/litellm.yaml
```

`docker/litellm.yaml` is generated. Do not hand-edit it; edit `site.yaml` and
re-render.

### 4. Configure secrets

```bash
cp .env.example .env
$EDITOR .env
```

LiteLLM reads `OPENCODE_GO_API_KEY`, `OPENAI_API_KEY`, and any other env var your
cloud models reference. `.env` is gitignored.

### 5. Start

```bash
docker compose -f docker/compose.yml up -d --build --wait
llmcluster doctor site.yaml
```

The first build takes a few minutes. `--wait` returns when the health checks
pass.

### 6. Verify

```bash
llmcluster status
curl -s -H "Authorization: Bearer sk-local-gateway" \
  -H "Content-Type: application/json" \
  localhost:4000/v1/chat/completions \
  -d '{"model":"auto","messages":[{"role":"user","content":"Say OK"}]}'
```

The response includes an `x-served-model` header showing which model answered.

## Cloud-only install

No local engine is required. `hosts: {}` is valid as long as every model is a
cloud model.

```yaml
version: 1
name: cloud-only
hosts: {}

models:
  cloud-gpt:
    cloud: true
    cloud_params:
      model: gpt-4o-mini
      api_base: https://api.openai.com/v1
      api_key_env: OPENAI_API_KEY

routing:
  tiers:
    heavy: [cloud-gpt]
  policy:
    default_tier: heavy
```

Put `OPENAI_API_KEY=...` in `.env`, then `llmcluster up`.

## Multiple machines

Add each machine as a host. Use its LAN address, never `localhost`:

```yaml
hosts:
  studio:
    os: macos
    memory_gb: 256
    backend:
      omlx:
        gateway_url: http://host.docker.internal:8000/v1
        control_url: http://host.docker.internal:8000
  framework:
    os: linux
    gpu: gfx1151
    memory_gb: 124
    ceiling_gb: 110
    backend:
      llama_swap:
        gateway_url: http://10.0.0.50:8080/v1
        control_url: http://10.0.0.50:8080
        launcher: llama-server
```

The controller must be able to reach each `control_url` from its container.
Open the backend port on the remote firewall and keep the machines on the same
LAN or VPN.

## Docker networking rules

- **Engine on the Docker host:** use `host.docker.internal` (the compose file
  maps it to the host gateway on Linux).
- **Engine on another machine:** use its LAN/VPN address.
- **Never use `127.0.0.1` for a backend inside a container** — that points at
  the container itself.
- **Classifier:** if Kev-9B runs on the host, set the router's `CLASSIFIER_URL`
  to `http://host.docker.internal:9931/v1` (macOS/Windows) or the host gateway
  address on Linux.
- The dashboard, router, and controller find each other by Compose service name;
  the provided compose file already wires that.

## Verify the install

| Check | Command | Expected |
|---|---|---|
| Containers | `llmcluster status` | all services `Up`/`healthy` |
| Gateway + backends | `llmcluster doctor site.yaml` | every row `OK` |
| Dashboard | `open http://localhost:8080` | fleet + models rendered |
| Routing decision | `llmcluster route site.yaml --prompt "fix this test"` | tier + model |
| Auto completion | `curl ... model:"auto"` | completion + `x-served-model` |
| Settings | dashboard → Settings | tier matrix + policy load |

## Configure after install

The dashboard's **Settings** view edits `site.yaml`:

- Routing tiers: assign existing models, or **Add model** to detect local models
  and add cloud ones.
- Policy: idle eviction, memory headroom, default tier.
- Advanced: full YAML with validation.
- **Unload all**: evict every model; busy/pinned oMLX models are kept, llama-swap
  models stop immediately.

Every save validates first, writes a timestamped backup to `backups/`, and
reloads the router and controller. Model, host, or placement changes also need
LiteLLM restarted:

```bash
docker compose -f docker/compose.yml restart litellm
```

## Operations

```bash
llmcluster status                                  # container status
docker compose -f docker/compose.yml logs -f       # all logs
docker compose -f docker/compose.yml logs -f dashboard
llmcluster down                                    # stop, keep data
docker compose -f docker/compose.yml down -v       # stop and delete the DB volume
```

### Upgrade

```bash
git pull
. .venv/bin/activate
pip install -e .
llmcluster up            # re-probes only if site.yaml is missing; re-renders and restarts
```

If `site.yaml` exists, `up` uses it. Re-render manually after editing models and
restart LiteLLM as above.

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `docker: command not found` | Install Docker Desktop or Docker Engine + Compose v2. |
| Port already allocated | Change the host side of `4000`, `4001`, `8080`, or `8099` in `docker/compose.yml`, or stop the conflicting service. |
| Dashboard says **controller offline** | `llmcluster status`, then `logs dashboard`. The compose file points the dashboard at `http://llmcluster-controller:8099`; if you changed service names, update it. |
| Router always picks the default tier | Classifier unreachable from inside the router. Set `CLASSIFIER_URL` to `http://host.docker.internal:9931/v1` (or the host gateway address). Without a classifier this is expected. |
| Cloud model returns 401 | Add the key to `.env` (name must match `api_key_env` in `site.yaml`) and `docker compose ... up -d`. |
| Model 404 from the backend | `model_id` in `site.yaml` does not match the backend's id. Fix, `llmcluster render`, copy, restart LiteLLM. |
| Settings save fails | `site.yaml` must be mounted read-write and `backups/` writable; the provided compose file does both. |
| `docker compose up` hangs on health | Check `logs litellm` and `logs router`; LiteLLM may be failing to load `docker/litellm.yaml`. |
| llama-swap model never routes | It must appear in `/v1/models`; the router checks availability there, not `/running`. |
| `llmcluster up` says no backend | Start oMLX/llama-swap/Ollama first, or edit `site.yaml` manually, then rerun. |
| Native dashboard cannot see backends | Its site uses `host.docker.internal`, which is container-only. Use the Docker dashboard, or a `--native` site. |

## Security notes

- The dashboard and controller bind to `127.0.0.1`; they are not exposed to the
  LAN by default.
- The router listens on `4000`; put it behind your own auth/reverse proxy before
  exposing it beyond the host.
- `.env` holds provider keys and is gitignored. Never commit it.
- The dashboard can edit `site.yaml`; keep the port bound to loopback.
- The master key defaults to `sk-local-gateway`. Change `gateway.master_key` and
  `LITELLM_MASTER_KEY` together if you expose the router.

## Uninstall

```bash
llmcluster down
docker compose -f docker/compose.yml down -v   # also deletes the LiteLLM DB
rm -rf .venv rendered backups
```

Remove the cloned repository when done.

## Known gaps

- Inference engines are not bundled yet; one-app install is [#2](https://github.com/saman-mb/local-llm-cluster/issues/2).
- Windows is WSL2-only for now: [#1](https://github.com/saman-mb/local-llm-cluster/issues/1).
- LiteLLM image uses the moving `main-stable` tag; pin it for reproducible installs.
- `probe` scans local default ports only; remote machines and custom ports are
  declared in `site.yaml`.
