# Quickstart

The full guide is **[install.md](install.md)** — prebuilt binaries, manual
install, day-2 operations, upgrades, uninstall, and troubleshooting.

## 1. Install

```bash
cargo install cuttle-local-llm --root ~/.local   # binary is `cuttle`; ~/.local/bin must be on PATH
uv tool install 'litellm[proxy]'                 # the only Python component; cuttled supervises it
```

No Rust toolchain? Download the prebuilt release archive instead — see
[install.md#prebuilt-binary-no-rust-toolchain](install.md#prebuilt-binary-no-rust-toolchain).
From a local clone: `cargo install --path . --root ~/.local --force`.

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
cuttle agent service install
```

`cuttle join` discovers the coordinator automatically — Tailscale peers, then
mDNS (`_cuttle._tcp`), then LAN UDP broadcast, falling back to a URL prompt
(or `--coordinator <url>`) only when discovery cannot reach it. The single-use
token still authorizes enrollment, the coordinator dials the agent back, and
engines on the node (including non-default ports) are probed automatically.
`cuttle agent service install` registers the agent as a launchd/systemd user
service so it restarts at login.

From any enrolled worker, check the whole fleet without SSH:

```bash
cuttle status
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
