---
name: cuttle-setup
description: Install and configure a cuttle local LLM cluster on this machine — use when the user wants to set up, initialize, or add machines to a cuttle cluster, or when installing cuttle for the first time.
---

# cuttle setup

You are setting up cuttle — a native control plane that routes, loads, and
evicts models across the user's own inference engines. Your job: a working
cluster with the least destruction to what already exists.

## Non-negotiable rules

- **Use the CLI.** Every step below has a `cuttle` command. If a command
  exists, run it; never hand-edit `cluster.yaml` as the first move.
- **Adopt, never clobber.** `cuttle probe` finds running engines. Connect to
  them. Never reinstall, reconfigure, or kill a running engine.
- **No guesses on user-owned state.** Show the change, get a yes, then apply.
  `cuttle up` validates and backs up before writing.
- **Stop on a refusal.** A 409 (busy, memory ceiling, context too long) is the
  guard working. Report it; do not work around it.
- One command twice must be safe. `cuttle up` adopts running children, and
  `cuttle harness install` is strictly idempotent.

## Walkthrough

Install → `cuttle up --init` → `cuttle join <code>` (optional extra machines)
→ `cuttle harness install` → verify from a worker → done.

1. **Install** (skip what already works). The release bootstrap installer
   selects the platform asset, verifies `SHA256SUMS`, installs the binary and
   litellm, and can join a worker in the same step. Fetch it with your own
   tools, inspect it, then run it — never pipe an unverified remote script
   straight into a shell:
   ```bash
   # download https://github.com/saman-mb/cuttle/releases/latest/download/install.sh
   sh install.sh                     # coordinator: install + litellm + next step
   sh install.sh --code <CODE>       # worker: install + join (agent service automatic)
   ```
   Manual/cargo path (coordinator):
   ```bash
   cargo install cuttle-local-llm --root ~/.local
   uv tool install 'litellm[proxy]'
   ```
   No Rust toolchain? Download the prebuilt release archive from GitHub
   Releases (see `docs/install.md`) and update future releases with
   `cuttle upgrade`. For unreleased commits from git:
   ```bash
   cargo install --git https://github.com/saman-mb/cuttle.git --root ~/.local
   ```
   The binary is `cuttle`; `~/.local/bin` must be on `PATH`.

2. **Engines are the user's choice.** Detect what exists:
   ```bash
   cuttle probe
   ```
   If there are none, offer one and install it:
   ```bash
   cuttle engine install
   ```
   (llama.cpp's `llama-server`; Ollama and LM Studio have their own installers.)
   No local engines wanted? A cloud-only cluster is one command:
   ```bash
   cuttle up --init --cloud
   ```

3. **First run on the coordinator.** One command creates the config, renders,
   starts the stack, and installs the user service:
   ```bash
   cuttle up --init
   ```
   The starter lands in `~/.cuttle/cluster.yaml`, or `./cluster.yaml` inside a
   git worktree so the config stays versioned. `--no-daemon` skips the service.

4. **Add machines (zero-IP enrollment).** On the coordinator:
   ```bash
   cuttle node add
   ```
   This prints a short single-use pairing code (`XXXX-XXXX`, 10-minute TTL) and
   the exact one-liners, including the bootstrap form. On the new machine:
   ```bash
   cuttle join <CODE>
   ```
   `join` enrolls, installs and starts the agent user service, waits until the
   agent answers, and prints `worker ready`. Do **not** run
   `cuttle agent service install` afterward — it is only for `--no-service` or
   recovery. Never report a node as joined unless that `worker ready` line
   appeared; a failed service install means the node is not live.

   `cuttle join` resolves the coordinator automatically: Tailscale peers →
   mDNS (`_cuttle._tcp`) → LAN UDP broadcast → interactive URL prompt (or
   `--coordinator <url>` when discovery cannot cross networks). The single-use
   token still authorizes, and running engines (including non-default ports)
   are probed automatically.

   If a headless Linux box has no user systemd, `join` prints the fix:
   `loginctl enable-linger $USER`, then rerun `cuttle join` (or
   `cuttle agent service install`). On macOS a console login for that user is
   required for the launchd agent.

   If you start an engine on the worker after joining, `cuttle model list` or
   `cuttle node probe` discovers and records it automatically. Verify the
   fleet from the new machine, with no flags and no local cluster file:
   ```bash
   cuttle status
   cuttle top --plain
   ```
   `cuttle top` (interactive) must show the cluster's backends and models —
   zero rows means the node is not wired correctly; fix it before reporting
   success.
   If machines cannot reach each other, diagnose with:
   ```bash
   cuttle netcheck
   ```

5. **Models and tiers (when customizing).** No YAML: author with commands, then
   apply once.
   ```bash
   cuttle host add worker --url http://10.0.0.50:8080 --backend llama_swap --memory-gb 124
   cuttle model add qwen4-35b --host worker --backend llama_swap --model-id qwen4-35b --memory-gb 34 --context 262144 --model-file /models/qwen4-35b.gguf
   cuttle tier add normal qwen4-35b
   cuttle apply
   ```
   Every placement should declare `context` (the engine's real window) and
   `memory_gb` matching the weights. `cuttle model remove <name>` prunes it from
   tiers and fallbacks too. Commands validate before writing and back up first;
   an invalid edit is refused and changes nothing.

6. **Wire coding harnesses.** One command configures every detected harness —
   Claude Code, Codex, OpenCode, and Pi — with no manual URL or key:
   ```bash
   cuttle harness install
   cuttle harness status
   ```
   It detects installed harnesses, merges only the cuttle provider/keys, backs
   up existing configs only when changed, verifies the gateway, and is strictly
   idempotent. Pass a target (`claude`, `codex`, `opencode`, `pi`) to scope to
   one harness, or `--dry-run` to preview. Restart the harness and select model
   `auto` (or `<provider>/auto` depending on harness).

7. **Verify, then report.** No paths, no raw HTTP probes:
   ```bash
   cuttle status
   cuttle doctor
   cuttle route --prompt "refactor this module"
   cuttle top --plain        # from a worker too — must show the fleet
   ```
   `doctor` checks the gateway, every backend, and each declared context
   against what the engine actually runs.

## Finish with

An auditable report: what was detected, adopted, created, and changed — and
the one real `model: "auto"` completion the harness (or `cuttle gateway`)
served, with the `x-served-model` header read back. If something is missing
(engine, key, decision), say so and stop. Do not invent.
