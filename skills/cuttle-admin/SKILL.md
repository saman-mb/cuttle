---
name: cuttle-admin
description: Operate a running cuttle cluster — load/unload models, run sweeps, read health, edit tiers or config safely. Use when the user asks to manage, inspect, load, unload, or reconfigure their cuttle cluster or its models.
---

# cuttle administration

The cluster is live. Every action below is safe to run; guards protect you.
Use the CLI — never curl the controller, never hand-edit config as a first move.

## Read first

```bash
cuttle status            # children + backend health
cuttle status --json     # the same, machine-readable, for your decisions
cuttle doctor            # gateway, backends, declared vs actual context
cuttle top --plain       # one text snapshot
cuttle model list        # models, placements, memory, context
cuttle route --prompt "refactor this module"
```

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

# Reload controller and router config after a validated change
cuttle validate
cuttle reload
```

In the TUI (`cuttle top`): `l` load · `u` unload · `z` undo (5s) · `s` sweep ·
`r` reload · `:` command palette. Mouse works.

## Rules

- **Never work around a 409.** "busy" means live requests; retry later or
  pick another model. Do not pkill engine processes.
- **Supervised engines stay loaded** (no idle telemetry). Unload them
  explicitly when the user wants the RAM; check `cuttle status` first.
- **Config changes:** `cuttle validate` → `cuttle reload`. If hosts, models,
  or placements changed, `cuttle up` re-renders and restarts children
  (seconds; engines keep running — nothing reloads weights).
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
