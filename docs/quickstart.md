# Quickstart

## Prerequisites

- Python 3.11+
- Docker (for the controller; inference stays native)
- At least one inference runtime exposing an OpenAI-compatible API
  (oMLX, llama-swap, Ollama, vLLM, LM Studio)
- Optional: LiteLLM for the gateway (the rendered config is included)

## 1. Install

```bash
git clone https://github.com/saman-mb/local-llm-cluster
cd local-llm-cluster
python3 -m venv .venv && . .venv/bin/activate
pip install -e ".[dev]"
```

## 2. Describe your cluster

```bash
cp examples/single-mac/site.yaml site.yaml
# or: cp examples/mac-plus-strix-halo/site.yaml site.yaml
$EDITOR site.yaml
llmcluster validate site.yaml
```

`probe` can generate a starter:

```bash
llmcluster probe > site.yaml
```

## 3. Render

```bash
llmcluster render site.yaml --out rendered
```

Edit the rendered files if your paths/ports differ, then feed them to the
tools:

- `rendered/litellm.yaml` → LiteLLM `--config`
- `rendered/llama-swap.<host>.yaml` → llama-swap on that host
- `rendered/controller.json` → controller (if not using `--site`)

## 4. Run the controller

```bash
docker compose -f docker/compose.yml up -d --build
curl -s localhost:8099/state | jq .
```

The controller listens on `127.0.0.1:8099` only. It reaches the local host via
`host.docker.internal` and other hosts via their LAN addresses.

## 5. Point clients at the gateway

LiteLLM listens on `:4000` with the site's master key. Use any OpenAI client:

```bash
curl -s -H "Authorization: Bearer sk-local-gateway" \
  -H "Content-Type: application/json" \
  localhost:4000/v1/chat/completions \
  -d '{"model":"qwen4-35b","messages":[{"role":"user","content":"Say OK"}]}'
```

## Troubleshooting

- `doctor` checks the gateway and every backend reachability.
- If a backend is on another machine and unreachable from Docker, use its LAN
  IP or an SSH tunnel; on macOS, launchd jobs may be blocked by Local Network
  privacy (Docker Desktop is not).
- If a model is not loading, check the backend's own logs first; the controller
  only calls its admin API.
