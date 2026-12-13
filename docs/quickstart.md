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

```bash
cuttle up --init
```

`cuttle up --init` probes running engines, writes a starter `cluster.yaml`,
starts the stack, installs the `cuttled` user service, and prints the gateway
URL (`http://localhost:4000/v1`) and generated master key. No local engines
yet? Run `cuttle up --init --cloud` for a cloud-only starter.

## 3. Add another machine (optional)

On the coordinator:

```bash
cuttle node add
```

This prints a short single-use pairing code (`XXXX-XXXX`, 10-minute TTL). On
the worker machine (no IP needed):

```bash
cuttle join <CODE>
```

`cuttle join` discovers the coordinator automatically — Tailscale peers, then
mDNS (`_cuttle._tcp`), then LAN UDP broadcast, falling back to a URL prompt
(or `--coordinator <url>`) only when discovery cannot reach it. It enrolls,
installs and starts the agent user service, waits for the agent to answer, and
prints `worker ready` — you do not run `cuttle agent service install`
afterward. Engines on the node (including non-default ports) are probed
automatically.

No cuttle on the worker yet? One line installs and joins:

```bash
curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh | sh -s -- --code <CODE>
```

From any enrolled worker, check the whole fleet without SSH:

```bash
cuttle status
cuttle top
```

If two machines cannot reach each other, run `cuttle netcheck` for a
plain-language diagnosis and a single concrete fix.

## 4. Wire your coding harnesses

```bash
cuttle harness install
```

One idempotent command detects **Claude Code**, **Codex**, **OpenCode**, and
**Pi**, backs up existing configs, merges only the cuttle provider, and
verifies the gateway. Restart your harness and select `auto` (or `cuttle/auto`
in Pi). Details: [docs/harnesses/](harnesses/README.md).

## Done

- Point any OpenAI-compatible (`/v1`) or Anthropic-compatible (`/v1/messages`)
  client at `http://localhost:4000` with `model: "auto"`.
- Watch the live fleet in `cuttle top`, or open the optional web dashboard on
  `http://localhost:8080` with `cuttle dashboard`.
