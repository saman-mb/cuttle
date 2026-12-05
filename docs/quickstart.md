# Quickstart

## Prerequisites

- Python 3.11+
- Docker with Compose v2 (gateway stack; inference stays native)
- At least one inference runtime exposing an OpenAI-compatible API
  (oMLX, llama-swap, Ollama, vLLM, LM Studio, MTPLX)
- Optional: a Kev-9B classifier on `:9931` (without it, auto-routing uses the default tier)

## 1. Install

```bash
git clone https://github.com/saman-mb/local-llm-cluster
cd local-llm-cluster
python3 -m venv .venv && . .venv/bin/activate
pip install -e .
```

## 2. Describe your cluster

Start your inference runtime first, then let `probe` inventory this machine:

```bash
llmcluster probe > site.yaml
$EDITOR site.yaml          # confirm model ids, paths, and memory sizes
llmcluster validate site.yaml
```

`probe` detects oMLX, llama-swap, Ollama, and MTPLX on their default ports and
enumerates the models they expose. If nothing is detected it writes a valid
`replace-me` starter so you can fill it in.

The examples under `examples/` are complete reference sites (including a
two-machine Mac + Strix Halo layout).

## 3. Render and start

```bash
llmcluster render site.yaml --out rendered
cp rendered/litellm.yaml docker/litellm.yaml
cp .env.example .env        # add cloud API keys if you use cloud models

docker compose -f docker/compose.yml up -d --build
llmcluster doctor site.yaml
```

## 4. Open the dashboard

`http://localhost:8080` shows the fleet, loaded models, memory use, routing
tiers, and activity. **Settings** edits `site.yaml` (tiers, policy, or the full
file), validates it, keeps a backup in `backups/`, and reloads the router and
controller. Model/host/placement changes also need:

```bash
docker compose -f docker/compose.yml restart litellm
```

## 5. Point clients at the router

The router listens on `:4000`; LiteLLM is internal on `:4001`. Use `model:
"auto"` for routing:

```bash
curl -s -H "Authorization: Bearer sk-local-gateway" \
  -H "Content-Type: application/json" \
  localhost:4000/v1/chat/completions \
  -d '{"model":"auto","messages":[{"role":"user","content":"Say OK"}]}'
```

Responses carry `x-served-model` so you always know which model answered.

## Troubleshooting

- `llmcluster doctor site.yaml` checks the gateway and every backend.
- Dashboard says **controller offline**: `docker compose -f docker/compose.yml ps` and `logs dashboard`.
- Backends on other machines must use a LAN address, not `localhost`.
- The classifier runs on the host, not in Docker. If router logs show it is
  unreachable, set `CLASSIFIER_URL` for the router (for example
  `http://host.docker.internal:9931/v1`).
- Cloud 401s: put the provider key in `.env` and `docker compose ... up -d`.
- If a model is not loading, check the backend's own logs first; the controller
  only calls its admin API. For engines without one, the generic adapter only
  checks availability.
