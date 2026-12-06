# Installation

From a clean machine to a running cluster. The whole control plane runs
natively under the `cuttled` daemon — no Docker required, no root.

## Paths

- **From source (Rust):**
  ```bash
  cargo install --git https://github.com/saman-mb/cuttle.git --root ~/.local
  uv tool install 'litellm[proxy]'    # add --with 'langfuse>=4.7,<5' if Langfuse callbacks are enabled
  cuttle up --init
  ```
- **Local clone:** `cargo install --path . --root ~/.local --force` (`~/.local/bin` on `PATH`).
- **Cloud-only, zero engines:** start from
  [`examples/cloud-only/cluster.yaml`](../examples/cloud-only/cluster.yaml) —
  two commands to a working endpoint.

## What runs

| Service | Port | Started by |
|---|---|---|
| router | `4000` | `cuttled` (OpenAI-compatible; `model: "auto"`) |
| litellm | `4001` | `cuttled` (supervised subprocess; internal) |
| controller | `8099` | `cuttled` (lifecycle API) |
| dashboard | `8080` | `cuttle dashboard` (optional, on demand) |

Inference engines are **yours**: Ollama, LM Studio, vLLM, oMLX,
llama-swap… `cuttle probe` finds whatever is already running and adopts it.
Engines without an admin API (plain `llama-server`, MTPLX) get a
`kind: supervised` backend entry — cuttle starts and stops the process
itself.

## `cuttle up --init`

1. Probes this machine: hardware, engines on common ports, their models.
2. Writes a starter `cluster.yaml` (localhost URLs — native-first).
3. Validates, renders configs, ensures a master key exists.
4. Starts the three children and waits for their health checks.
5. Prints the endpoint, the key, and `cuttle down` to stop.

Re-running `up` is always safe: running children are adopted, never
duplicated. Commands operate on `./cluster.yaml`, or the cluster recorded
by your last `up` (works from any directory); `--cluster PATH` is explicit.

## The daemon as a service

```bash
cuttle daemon install    # launchd user agent (macOS) / systemd user unit (Linux)
```

Crashed children are respawned; a crashed daemon never touches running
engines (detached processes with pidfiles are re-adopted, not reloaded).
Linux: enable lingering so the service survives logout:
`sudo loginctl enable-linger $USER`.

## Adding a machine

```bash
cuttle node add                          # on the coordinator: prints a token
cuttle agent join http://<coord>:8099 --token <t> --name <node>
cuttle agent run --token <t>             # on the new machine
```

Enrollment verifies the coordinator can dial the agent back; the node then
appears in `cluster.yaml` with capability labels. Backends on that machine
route by URL.

## Day-2

```bash
cuttle status          # children + backend health
cuttle top             # the fleet console (TUI) — cuttle top --plain for text
cuttle doctor cluster.yaml
cuttle route cluster.yaml --prompt "refactor this module"
cuttle down            # stop children; engines keep running by design
```

Supervised engines are never idle-swept (no idle telemetry): unload them
from the TUI/CLI, or `POST /unload-all`.

## Uninstall

```bash
cuttle down
cuttle daemon uninstall
rm -f ~/.local/bin/cuttle
```

Engines, model files, and `cluster.yaml` are yours; cuttle never removes
them.

## Troubleshooting

| Symptom | Fix |
|---|---|
| `port 4000/4001/8099 in use by another process` | Another server owns the port; stop it or set `gateway.port` / `litellm_port` / `controller_port` in `cluster.yaml`. |
| `litellm is not installed` / callback import error | `uv tool install 'litellm[proxy]'` (or `uv tool install --with 'langfuse>=4.7,<5' 'litellm[proxy]'` when Langfuse callbacks are enabled). |
| A supervised engine did not start | Read its log: `~/.cuttle/run/<host>-<backend>.log`. |
| `no cluster.yaml here and none recorded` | Run from your cluster directory, or `cuttle up --init` for a fresh one. |
| Decisioning shows `down (heuristic fallback)` | The configured decisioning model is unreachable; routing still works via the heuristic. |

Docker users: `docker/compose.yml` still packages the same stack; it is
optional, not the default.
