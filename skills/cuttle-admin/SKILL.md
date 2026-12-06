---
name: cuttle-admin
description: Operate a running cuttle cluster — load/unload models, run sweeps, read health, edit tiers or config safely. Use when the user asks to manage, inspect, load, unload, or reconfigure their cuttle cluster or its models.
---

# cuttle administration

The cluster is live. Every action below is safe to run; guards protect you.

## Read first

```bash
cuttle status            # children + backend health, from any directory
cuttle top --plain       # one text snapshot (no TUI)
cuttle doctor cluster.yaml
curl -s localhost:4000/healthz | jq .
curl -s localhost:8099/state | jq .   # loaded models, memory, supervised pids
```

State words are honest: `serving`, `on demand` (supervised, not started —
correct, not an error), `down`, `busy`.

## Actions

```bash
# Load a model on demand (preflight; evicts idle models to make room)
curl -s -X POST "localhost:8099/ensure?model=<name>&wait_ms=60000"

# Unload (refuses with 409 if requests are live — that is the guard working)
curl -s -X POST "localhost:8099/unload?model=<name>"

# Idle sweep (only engines with idle telemetry: oMLX, llama-swap)
curl -s -X POST "localhost:8099/sweep?idle_minutes=15"

# Reload config after an edit (validate first!)
cuttle validate cluster.yaml
curl -s -X POST localhost:8099/reload
```

In the TUI (`cuttle top`): `l` load · `u` unload · `z` undo (5s) · `s` sweep ·
`r` reload · `:` command palette. Mouse works.

## Rules

- **Never work around a 409.** "busy" means live requests; retry later or
  pick another model. Do not pkill engine processes.
- **Supervised engines stay loaded** (no idle telemetry). Unload them
  explicitly when the user wants the RAM; check `cuttle top` first.
- **Config edits:** validate → backup exists → `POST /reload`. If models,
  hosts, or placements changed, LiteLLM must restart: `cuttle down && cuttle up`
  (seconds; engines keep running — nothing reloads weights).
- If a model's memory doesn't fit the host, cuttle refuses at selection time.
  Fix `memory_gb` in cluster.yaml, don't force.

## What you cannot do safely

- Don't edit cluster.yaml while another cuttle command is writing it.
- Don't stop `cuttled` children by pid — `cuttle down` is the only clean path.
- Don't remove a node with `cuttle node remove` while placements target it —
  it refuses; move the placements first.
