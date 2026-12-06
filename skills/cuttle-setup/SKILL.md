---
name: cuttle-setup
description: Install and configure a cuttle local LLM cluster on this machine — use when the user wants to set up, initialize, or add machines to a cuttle cluster, or when installing cuttle for the first time.
---

# cuttle setup

You are setting up cuttle — a native control plane that routes, loads, and
evicts models across the user's own inference engines. Your job: get a
working cluster with the least destruction to what already exists.

## Non-negotiable rules

- **Adopt, never clobber.** If engines are already running (Ollama, LM Studio,
  vLLM, oMLX, llama-swap — `cuttle probe` finds them), connect to them. Never
  reinstall, reconfigure, or kill a running engine.
- **No guesses on user-owned state.** Editing cluster.yaml, harness configs,
  or networking → show the change, get a yes, then back up before writing.
- **Every write goes through cuttle.** `cuttle up` validates and backs up
  before applying. Never hand-edit configs you haven't validated
  (`cuttle validate`).
- One command twice must be safe: `up` adopts running children; re-running
  anything must not duplicate or reset.

## Steps

1. **Install** (skip if `cuttle --version` and `litellm --version` work):
   ```bash
   cargo install --git https://github.com/saman-mb/cuttle.git --root ~/.local --force
   uv tool install 'litellm[proxy]'    # add --with 'langfuse>=4.7,<5' if cluster.yaml uses Langfuse callbacks
   ```
   Engines never ship with cuttle. If the user wants an engine they don't
   have, offer: Ollama (its official installer), or plain llama.cpp via
   `cuttle engine install` (fetches the official binary, prints the
   supervised command line).

2. **Detect and start:**
   ```bash
   cuttle probe                 # what hardware + engines exist
   cd <target-dir> && cuttle up --init
   ```
   `--init` writes a starter cluster.yaml from the probe (localhost URLs).
   No engines detected and no cloud key? Say so and stop — do not invent
   models. A cloud-only cluster (zero hosts) is valid.

3. **Review the config with the user** — models, tiers, memory_gb values.
   `memory_gb` must match reality; wrong values break the eviction guards.

4. **Verify, then report:**
   ```bash
   cuttle status                # all children up
   cuttle doctor cluster.yaml   # every backend OK (supervised = "on demand")
   curl -s -H "Authorization: Bearer <key>" localhost:4000/v1/models
   ```
   Finish with a completion through `model: "auto"` and read the
   `x-served-model` header back to the user. Report what was detected,
   adopted, created, and changed — nothing hidden.

5. **Optional:** `cuttle daemon install` (auto-start at login),
   `cuttle harness install pi --site cluster.yaml` (wire harnesses — back up
   first), `cuttle top` (the TUI).

## Adding another machine

On the coordinator: `cuttle node add` prints a single-use token. On the new
machine: `cuttle agent join <url> --token <t> --name <n>`, then
`cuttle agent run --token <t>`. Enrollment verifies the coordinator can dial
the machine back; a failure is a clear message, not a half-joined node.
