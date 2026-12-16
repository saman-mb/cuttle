---
name: cuttle-admin
description: Operate a running cuttle cluster — load/unload models, run sweeps, read health, edit tiers or config safely. Use when the user asks to manage, inspect, load, unload, or reconfigure their cuttle cluster or its models.
---

# cuttle administration

The cluster is live. Every action below is safe to run; guards protect you.
Use the CLI — never hit the controller with ad-hoc HTTP requests, never
hand-edit config as a first move.

## Read first

```bash
cuttle status            # hosts, children, and backend health (works on coordinator or enrolled workers)
cuttle status --json     # the same, machine-readable, for your decisions
cuttle doctor            # gateway, backends, declared vs actual context
cuttle top --plain       # one text snapshot
cuttle model list        # models, placements, memory, context (re-probes enrolled nodes)
cuttle route --prompt "refactor this module"
```

On an enrolled worker (with `~/.cuttle/agent/node.json`), `cuttle status`
fetches the coordinator's fleet view automatically without SSH and marks the
origin coordinator and worker node (pass `--remote` or `--coordinator <url>`
to force remote status).

State words are honest: `serving`, `on demand` (supervised, not started —
correct, not an error), `down`, `busy`.

## Actions

```bash
# Load a model on demand (preflight; evicts idle models to make room)
cuttle model load <name> --wait-ms 60000

# Unload (refuses while requests are live — that is the guard working)
cuttle model unload <name>

# Idle sweep (only engines with idle telemetry: oMLX, llama-swap)
cuttle sweep --idle-minutes 15

# Re-probe enrolled worker nodes for newly started engines (including odd ports)
cuttle node probe

# Reload controller and router config after a change
cuttle validate
cuttle reload
```

## Nodes, agents, and harnesses

```bash
# Add a new machine (prints short pairing code; run `cuttle join <CODE>` on the worker)
cuttle node plan game-pc
cuttle node ls
# When the worker is powered on and connected
cuttle node add --name game-pc
# After join, preview the hardware-based recommendation
cuttle setup --host game-pc --dry-run
cuttle verify --json
cuttle node ls

# Manage a worker node's background agent service (launchd / systemd user unit)
cuttle agent service status
cuttle agent service install
cuttle agent service uninstall

# Check or refresh coding harness integrations (Claude Code, Codex, OpenCode, Pi)
cuttle harness status
cuttle harness install
cuttle harness uninstall

# Check network reachability across configured hosts or to the coordinator
cuttle netcheck
```

## Authoring (no YAML)

```bash
# A machine and its engine URL (the /v1 is added if you paste a bare URL)
cuttle host add worker --url http://10.0.0.50:8080 --backend llama_swap --memory-gb 124

# A model, or another placement for an existing model
cuttle model add qwen4-35b --host worker --backend llama_swap --model-id qwen4-35b \
  --memory-gb 34 --context 262144 --model-file /models/qwen4-35b.gguf

cuttle tier add normal qwen4-35b
cuttle model remove old-model          # also prunes tiers and fallbacks

# Model, placement, host, or fallback changes need a render + restart:
cuttle apply
```

Authoring commands validate the result, back up `cluster.yaml`, and write
atomically. A refused edit changes nothing, so report the error instead of
routing around it. `cuttle reload` is only enough for tier/route tweaks that
do not change the rendered litellm config; `cuttle apply` is the safe default.

In the TUI (`cuttle top`): `l` load · `u` unload · `z` undo (5s) · `s` sweep ·
`r` reload · `:` command palette. Mouse works.

## Local inference

Use `cuttle doctor` to check cluster engines and the decision endpoint. Every served model requires a local placement.


## Maintenance

```bash
cuttle upgrade             # latest release: checksum-verified, then swapped in
cuttle upgrade --check     # is a newer release available?
cuttle upgrade --version 0.6.0
cuttle upgrade --rollback  # restore cuttle.prev from the last upgrade
cuttle apply               # restart the children on the new binary
```

`upgrade` refuses to touch a cargo install — update those with
`cargo install cuttle-local-llm --force`. A running stack keeps the old code
until `cuttle apply`.

## Rules

- **Never work around a 409.** "busy" means live requests; retry later or
  pick another model. Do not pkill engine processes.
- **Supervised engines stay loaded** (no idle telemetry). Unload them
  explicitly when the user wants the RAM; check `cuttle status` first.
- **Config changes:** use the authoring commands above, then `cuttle apply`
  (re-renders and restarts children; engines keep running, no weights
  reloaded). `cuttle reload` alone is enough only when the rendered litellm
  config is unchanged.
- **Context is a first-class check.** If `doctor` says an engine runs a
  smaller window than declared, fix the declaration (or raise the engine's
  setting) before sending long prompts; otherwise the router refuses them.
- If a model does not fit the host, cuttle refuses at selection time. Fix
  `memory_gb` in the placement, don't force.

## What you cannot do safely

- Don't edit `cluster.yaml` while another cuttle command is writing it.
- Don't stop `cuttled` children by pid — `cuttle down` is the only clean path.
- Don't remove a node (`cuttle node remove <name>`) while placements target
  it — it refuses; move the placements first.
- Don't disable fallbacks or raise retries to "make it work" — that is the
  model-swap storm cuttle is designed to prevent.

## Worker modes

Use `cuttle mode status`, `cuttle mode list` and `cuttle mode set speed --dry-run` or `cuttle mode set intelligence --dry-run`. Confirm active work drains, review eligibility and apply the selected mode. Check `cuttle top --plain`. Use `cuttle bench --mode speed` for the active profile or `cuttle bench --model NAME --workers N` for an isolated local model. Compare repeats with representative tasks and monitor memory, swap and errors. Apply only sustainable limits. Check speculative decoding support before comparing identical workloads with it on and off. Restore the original settings after testing.

## Automatic profile selection

Offer `cuttle mode set auto --dry-run` after checking both profiles. With Auto active, run `cuttle mode resolve --context "<swarm objective and constraints>"` once and use the returned pool and its capacity for that swarm. Cuttle classifies each worker task separately. Keep manual Speed and Intelligence available. Click Decision engine in the coordinator TUI to select a local classifier. Check for heuristic fallback after a test request.

## Client and worker readiness

When installing, upgrading, auditing or diagnosing a client or worker, follow the [shared readiness checklist](../cuttle-swarm/references/readiness.md). Verify skill discovery, enrollment, provider selection and a real client request before declaring a harness ready. Preserve local customizations.
