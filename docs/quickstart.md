# Quickstart

The full guide is **[install.md](install.md)** — prebuilt binaries, manual
install, day-2 operations, upgrades, uninstall, and troubleshooting.

## 1. Install

```bash
cargo install cuttle-local-llm --root ~/.local   # binary is `cuttle`; ~/.local/bin must be on PATH
```

LiteLLM runs automatically on first `cuttle up` (`uv tool install 'litellm[proxy]'` is executed for you; set `CUTTLE_NO_AUTO_INSTALL=1` to require it installed up front instead).

No Rust toolchain? Use the checksum-verified bootstrap — it installs the
binary (and litellm when `uv` is present) in one line:

```bash
curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh | sh
```

From a local clone: `cargo install --path . --root ~/.local --force`.

Prefer an agent? `cuttle skills install`, then `cuttle install-prompt` — the
`cuttle-setup` skill drives install, first run, joining, and verification.

## 2. Start the coordinator

Use a build with `cuttle setup --help`. For changes newer than the latest
release, install from the checkout using the command above. Have `uv` or
LiteLLM available on this machine. A first download needs internet access
and may take a while.

```bash
cuttle setup --dry-run --use-case coding --later game-pc
cuttle setup --use-case coding --later game-pc
cuttle verify
```

Omit `--later` for a single machine. Repeat it for additional computers.
The preview leaves files and services alone. Use `--dry-run --json` for
automation. Review the plan before approving it interactively or with
`--yes`. Use `--no-daemon` to skip the coordinator login service.

Cuttle reuses a configured chat model first. For a new model it considers
usable memory, including dedicated GPU memory where known, and offers a
starter model for general use, coding or reasoning. The installer checks fit
and may reduce context or select a smaller quantization. These are estimates.
Use `--model ollama:qwen2.5:7b` with a running Ollama engine or supply a
Hugging Face repository for GGUF. On a fresh machine with no engine the
default is llama.cpp.
configuration.

## 3. Add a computer whenever it's ready

On the coordinator, you can save a description before turning it on.

```bash
cuttle node plan game-pc --hardware "Linux PC, 24 GB GPU"
cuttle node ls
```

A description never adds active capacity or issues a pairing code. For
Wake-on-LAN, first enable it on the computer and keep its network adapter
connected. Save the adapter's MAC with `cuttle node plan game-pc --mac MAC`.
`cuttle node wake game-pc` sends a local broadcast. Check that the machine
actually starts.

1. Power it on. Connect both computers by Ethernet or home Wi-Fi. Avoid a
   guest network that isolates devices. Start Ollama on the worker if you
   want Cuttle to pull models there.
2. Run `cuttle node add --name game-pc` on the coordinator. Use the fresh
   one-time code within ten minutes. On the worker run the printed command,
   or `cuttle join CODE --name game-pc` with the matching build. Join starts
   the agent. Check `cuttle top --plain` on the worker.
3. If discovery fails, use the printed `--coordinator` address on a reachable
   private network. Run `cuttle netcheck` for diagnostics. Issue another
   code if needed. Keep codes and keys private.
4. Back on the coordinator, run the following commands. Probe again if
   you start another engine or change its port.

```bash
cuttle node probe
cuttle setup --host game-pc --dry-run
cuttle setup --host game-pc
cuttle verify --json
```

For a known model, you can instead queue a pull before pairing or while
the worker is off. On an initialized coordinator run
`cuttle node plan game-pc --ollama qwen2.5:7b`. This approves the transfer.
The running controller retries after enrollment and reconnection, with
delays up to five minutes. Check `cuttle node ls` for pending work.
`cuttle node forget game-pc` removes the plan. It leaves any enrollment
and transfers already in progress alone.

Managed worker downloads require Ollama. For other engines install the
model on the worker, then register it with `cuttle model add` on the
coordinator. A worker's agent can be online while its engine is down.
`cuttle verify` reports the model and host that actually answered through
automatic routing, which can be a different machine.

Use `cuttle verify --host game-pc --json` to prove that a particular machine
generated text. This selects a small scheduled chat model and may load it.
It requires direct engine forwarding, matching model and host headers and
nonempty output. A missing, offline or manual-only placement fails the check.
Use `cuttle verify --all --json` to check all configured hosts in order.
It returns one result per host and exits unsuccessfully if any check fails.

If a worker sleeps, new requests can use remaining eligible placements.
Existing streams may fail. A host that changes network address may need
to pair again.

## 4. Connect clients on the coordinator

```bash
cuttle connect --dry-run
cuttle connect
```

Use a client name such as `cuttle connect codex` to select just one.
Restart the client and choose `auto`. See the
[client guides](harnesses/README.md) for details. The default gateway
is local to the coordinator. Joining a worker does not expose that gateway
or distribute its key.

If setup stalls, run `cuttle status` and `cuttle doctor`. Check free space,
model access and engine availability before retrying the same command.
