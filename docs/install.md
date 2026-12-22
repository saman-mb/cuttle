# Installation

From a clean machine to a running cluster. The whole control plane runs
natively under the `cuttled` daemon — no root.

## Paths

- **One-line bootstrap (no Rust):**
  ```bash
  curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh | sh
  cuttle setup                                     # review, provision, start and verify
  cuttle connect                                   # wire Claude Code, Codex, OpenCode & Pi
  ```
  The installer picks the release asset for this OS/arch, verifies
  `SHA256SUMS`, installs to `~/.local/bin` (`--dest DIR`), and installs
  litellm when `uv` is present (`--no-litellm` to skip). On a worker, pass
  `--code <CODE>` and it installs, joins, and starts the agent in one step.
  See [Prebuilt binary](#prebuilt-binary-no-rust-toolchain) for flags.
- **From crates.io (Rust):**
  ```bash
  cargo install cuttle-local-llm --root ~/.local   # binary is `cuttle`
  cuttle setup                                     # review, provision, start and verify
  cuttle connect                                   # wire Claude Code, Codex, OpenCode & Pi
  ```
- **Unreleased (git):** `cargo install --git https://github.com/saman-mb/cuttle.git --root ~/.local`.
- **Local clone:** `cargo install --path . --root ~/.local --force` (`~/.local/bin` on `PATH`).
- **Let an agent do it:** `cuttle install-prompt` prints the full brief —
  see [Agent skills and the install prompt](#agent-skills-and-the-install-prompt).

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

## Guided setup

Follow the [quickstart](quickstart.md) to preview model choices, record
offline machines and verify a real response. From a checkout use
`cargo install --path . --root ~/.local --force` for unreleased commands.

## `cuttle up --init`

1. Probes this machine: hardware, engines on common ports, their models.
2. Writes a starter `cluster.yaml` (localhost URLs — native-first).
3. Validates, renders configs, ensures a master key exists.
4. Starts the three children and waits for their health checks.
5. Prints the endpoint and commands for connecting clients and stopping services.
6. Installs the `cuttled` user service (launchd/systemd) unless `--no-daemon`.

The starter lands in `~/.cuttle/cluster.yaml` for a machine with no config
repo; inside a git worktree, `up --init` writes `./cluster.yaml` so the
cluster stays versioned. No directory setup is needed. `doctor`, `validate`,
`render`, `route`, `status`, `top` and `gateway` take no path argument —
resolution is `$CUTTLE_CLUSTER` → `./cluster.yaml` → the recorded cluster →
`~/.cuttle/cluster.yaml`.

**Upgrading.** Cuttle serves models on local placements only. `cuttle up` and `cuttle apply` back up mixed configurations, prune hosted routes and restore empty tiers from configured local models. If there are no local models, keep your old file as a backup and run setup with a local engine. Use a local Langfuse endpoint for telemetry.

No engine installed? `up --init` prints the install commands and stops
instead of starting a cluster.

Re-running `up` is always safe: running children are adopted, never
duplicated; `--cluster PATH` is explicit.

## Checking the background service

Run `cuttle netcheck` without a target and `cuttle doctor` on the coordinator.
Both compare successful direct checks with recent controller failures for the
same configured backend. A separate controller failure makes the command fail.
An explicit target checks only the terminal. If the controller is unavailable,
direct checks still work. Use `cuttle status --json` to verify the controller
itself. Failed probes back off for up to a minute. Leave a powered-off worker
enrolled and check `cuttle mode capacity` after it returns.

A placement's `context` is the token limit for one request. With llama-swap,
check `cuttle doctor` again after loading the model. The configured launch
window may be split between parallel slots, including flags inherited from
shared macros. For a cold start, divide the allocation by the slot count and
round down. Prefer measured slot sizes when available. Dynamic settings may
remain unverified until the model is serving.

On macOS, check **System Settings → Privacy & Security → Local Network** for
Cuttle. If already allowed, check the installed binary's signing identity.
A terminal may reach the LAN while the login agent cannot. After active jobs
finish, test an existing login service with `cuttle down` followed by
`cuttle daemon install`. Check status, network access and capacity again.
A normal `cuttle up` can start children from the terminal before the service
adopts them, so a successful foreground test alone is inconclusive.

### macOS builds for maintainers

The executable embeds its local network purpose and the stable identifier
`com.cuttle.cli`. Keep the Mach-O UUID generated by the linker. The metadata
alone does not sign a build. Use a consistent Apple-issued signing identity
for successive builds, as explained in
[Apple TN3179](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy).
For local development, select your Apple Development identity and sign the
finished binary before installation.

```sh
codesign --force --sign "$SIGNING_IDENTITY" --identifier com.cuttle.cli --timestamp=none target/release/cuttle
codesign --verify --strict --verbose target/release/cuttle
codesign -dv --verbose=2 target/release/cuttle
```

Keep private keys outside the repository. For distribution use Developer ID
Application signing before packaging and computing checksums. The current
release workflow does not provide that identity. An ad hoc signature may
require renewed permission after an update. Verify login-service access
after installing a replacement, even if the terminal check succeeds.

## Agent skills and the install prompt

The binary includes six skills. The installer selects a subset based on client capabilities. A source checkout is unnecessary.

| Skill | Purpose | Availability |
|---|---|---|
| `cuttle-setup` | First run, pairing and verification | Common |
| `cuttle-admin` | Status, loads, unloads, sweeps and routing | Common |
| `cuttle-troubleshoot` | Diagnose a failing node, model or gateway | Common |
| `cuttle-benchmark` | Compare models, placements and worker capacity | Common |
| `cuttle-swarm` | Coordinate managed local workers | Pi with its [worker adapter](harnesses/pi.md#keep-the-current-coordinator-and-use-local-workers) |
| `cuttle-dream` | Review this project's runs on a named local model | Optional with `--include-dream` or retained on upgrade |

```bash
cuttle skills list
cuttle skills clients
cuttle skills install --dry-run
cuttle skills install
cuttle skills status
```

The common skills go into `~/.agents/skills` once. Clients with separate discovery rules can get their own entries. The managed worker skill stays in the worker client's private directory. Use `--client` to override detection. See [the compatibility audit](harnesses/skills.md) for supported IDs, paths and examples.

### Upgrading an installation with duplicate skills

Start with the preview above. Recognized older files are backed up under `~/.cuttle/backups/skills/` when replaced or archived. A conflicting local edit, unexpected link or extra file stops installation before any skills change. Compare and preserve customizations outside the discovery locations before retrying. Leave unrelated skills intact.

Refresh the active client and check each skill resolves once. Verify the gateway and worker setup separately. A successful skills install does not configure providers, launch workers or schedule a review.

### Install prompt

`cuttle install-prompt` applies the default skill installation and prints a setup brief. With `--out`, it only writes the brief.

```bash
cuttle install-prompt                 # stdout
cuttle install-prompt --out setup.md  # write it to a file
```

Hand it to a fresh agent session either way:

- Paste the output as the first message.
- Save it with `--out`, then say: "Follow the instructions in setup.md."

The prompt uses the installed setup skill. It covers previews, approval for
downloads, pairing offline machines later, and how to verify an automatic
completion with the name of the model that answered. A checkout is optional.

## The daemon as a service

```bash
cuttle daemon install    # launchd user agent (macOS) / systemd user unit (Linux)
```

Crashed children are respawned; a crashed daemon never touches running
engines (detached processes with pidfiles are re-adopted, not reloaded).
Linux: enable lingering so the service survives logout:
`sudo loginctl enable-linger $USER`.

## Adding a machine

No IP typing required. On the coordinator:

```bash
cuttle node add                 # prints a short pairing code (XXXX-XXXX, 10m single-use)
```

On the worker machine:

```bash
cuttle join <CODE>              # discovers, enrolls, installs+starts the agent service, waits for live
```

`cuttle join` resolves the coordinator automatically in order:

1. Tailscale peers
2. mDNS (`_cuttle._tcp`)
3. LAN UDP broadcast
4. Interactive URL prompt (or pass `--coordinator <url>` directly; `--no-prompt` disables prompting)

It then enrolls, installs the agent user service, and polls the local agent
until it answers, printing `worker ready`. Do not run
`cuttle agent service install` afterward — that command is for `--no-service`
or recovery only. A failed service install keeps the enrollment, prints the
remediation, and exits non-zero:

- **Headless Linux:** `loginctl enable-linger $USER`, then rerun
  `cuttle agent service install`.
- **macOS:** log in on the console for that user (launchd agents need a GUI
  session), then rerun `cuttle agent service install`.
- **Anywhere:** `cuttle agent run` in the foreground works without a service.

No cuttle on the worker yet? One line installs and joins:

```bash
curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh | sh -s -- --code <CODE>
```

Discovery only finds addresses — the single-use pairing code still authorizes
enrollment, and the coordinator still dials the agent back before writing
anything to `cluster.yaml`. After dial-back, the coordinator probes the node's
running engines (including non-default/odd ports) and records discovered
backends automatically. Start a new engine later and `cuttle model list` (or
`cuttle node probe`) picks it up automatically.

Manage the worker agent service anytime:

```bash
cuttle agent service status     # check launchd / systemd unit health (--json supported)
cuttle agent service uninstall  # remove the user service
```

On an enrolled worker, `cuttle status` queries the coordinator via the recorded
URL (no SSH required) and prints the same fleet view, clearly marked with the
coordinator and querying worker node. If two machines cannot reach each other,
run `cuttle netcheck` for a plain-language verdict and one concrete fix.

The agent listens on `0.0.0.0:8100` by design — the coordinator must be able
to reach it. It is token-gated (credentials stay in `~/.cuttle/agent/node.json`
with mode `0600`, never written into service unit files); keep it on your LAN
or tailnet, not the open internet.

## Wiring harnesses

```bash
cuttle harness install          # configures every detected harness (Claude Code, Codex, OpenCode, Pi)
cuttle harness status           # shows detection and configuration state
cuttle harness uninstall        # removes only cuttle entries (backs up first)
```

Pass a target (`claude`, `codex`, `opencode`, `pi`, or `all`) to scope to one
harness, or `--dry-run` to preview without writing. Every integration detects
the harness, merges only the cuttle provider/keys, backs up the existing file
only when changed, verifies the gateway, and is strictly idempotent. Full
reference: [docs/harnesses/](harnesses/README.md).

To keep your existing Pi coordinator and route subagents through local worker pools, see [Pi local workers](harnesses/pi.md#keep-the-current-coordinator-and-use-local-workers).

## Prebuilt binary (no Rust toolchain)

CI attaches a binary and the bootstrap installer to every GitHub release. Use
the one-liner:

```bash
curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh | sh
```

Installer flags:

| Flag | Effect |
|---|---|
| `--code CODE` | install, then `cuttle join CODE` (worker; agent service automatic) |
| `--coordinator URL` | forward an explicit coordinator URL to `join` |
| `--version TAG` | pin a release (default: latest) |
| `--dest DIR` | install directory (default: `~/.local/bin`) |
| `--no-litellm` | coordinator path: skip the `uv` litellm install |

Manual download still works if you prefer to inspect the archive:

| Platform | Archive |
|---|---|
| macOS (Apple silicon) | `cuttle-<version>-aarch64-apple-darwin.tar.gz` |
| Linux x86_64 | `cuttle-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `cuttle-<version>-aarch64-unknown-linux-gnu.tar.gz` |

For example, on macOS arm64 with 0.8.14:

```bash
curl -fsSLO https://github.com/saman-mb/cuttle/releases/download/v0.8.14/cuttle-0.8.14-aarch64-apple-darwin.tar.gz
curl -fsSLO https://github.com/saman-mb/cuttle/releases/download/v0.8.14/SHA256SUMS
grep cuttle-0.8.14-aarch64-apple-darwin.tar.gz SHA256SUMS | shasum -a 256 -c -
tar xzf cuttle-0.8.14-aarch64-apple-darwin.tar.gz
mv cuttle ~/.local/bin/        # or /usr/local/bin
```

Use `sha256sum -c -` instead of `shasum -a 256 -c -` on Linux, and swap the
archive name for your target. The archive contains the single `cuttle`
binary; nothing else is required. Prebuilt installs upgrade with
`cuttle upgrade` below.

## Upgrades

A prebuilt install self-replaces:

```bash
cuttle upgrade                 # latest release; checksum-verified before swapping
cuttle upgrade --check         # is a newer release available?
cuttle upgrade --version 0.8.14 # pin a version
cuttle upgrade --rollback      # restore the previous binary (cuttle.prev)
cuttle apply                   # restart children on the new binary
```

`upgrade` backs up the current binary as `cuttle.prev`, verifies the
downloaded checksum and runs the new binary with `--version` before the
atomic rename. On the coordinator, use `cuttle apply` during an idle window to
activate the new stack.

### Preview a rolling worker upgrade

On the coordinator, preview all configured remote workers or select a subset.

```bash
cuttle upgrade --workers --dry-run
cuttle upgrade --workers --dry-run --host worker-a --host worker-b --json
```

Both flags are required. The preview reads authenticated worker fingerprints
and the router's current capacity. It makes no changes and does not look up
releases. The target is the local coordinator binary's version. An optional
`--version` must match it. Upgrade and apply the coordinator first.

The proposed order lists idle workers first, then the least busy. Slot
counts show the impact of taking **one** worker out while the rest are
available. Pools can share hardware, so don't add their totals together.
A worker that would remove a pool's last slot is blocked. Unknown capacity,
unknown versions, newer workers, missing platform information, unsupported
targets, unreachable agents and enrollment mismatches need manual review.
The command returns a nonzero exit code if any selected worker is unresolved.
A partial order is advisory. Fix blockers and repeat the preview before acting.
Older agents may require a manual first upgrade to report their release target.

The preview cannot drain workers or verify an available release. Before
each upgrade, stop new assignments to that worker, wait for active requests
to finish, recheck remaining capacity and confirm a rollback binary is available.
Restore the previous worker's capacity before moving on.

Upgrade one enrolled worker at a time. Run `cuttle upgrade` on that worker.
An active service pointing at the upgraded binary restarts automatically.
If its health check fails, Cuttle restores the previous binary and retries
the service. A stopped worker stays stopped. Repeating the installer on a
paired worker without a new code delegates to the installed upgrade command.
Older binaries may require a manual service restart on the first upgrade.

Check `cuttle agent service status` on the worker and `cuttle doctor` on the
coordinator before moving to the next machine. A host entry alone does not
confirm enrollment. If no enrollment exists, follow the worker pairing
instructions above. Upgrading a coordinator does not update remote binaries.

A cargo install is left alone: update it the cargo way.

```bash
cargo install cuttle-local-llm --root ~/.local --force   # or --git for unreleased
cuttle down && cuttle up     # children respawn from the new binary
cuttle daemon install        # if you run it as a user service: refresh the unit
```

Engines keep running across the restart — a cuttle upgrade never reloads
model weights.

## Day-2

```bash
cuttle status          # fleet status (works on coordinator and enrolled workers)
cuttle top             # the fleet console (TUI) — cuttle top --plain for text
cuttle doctor          # gateway, backends, declared vs actual context
cuttle netcheck        # plain-language network diagnosis + one fix per verdict
cuttle node probe      # re-probe enrolled nodes for newly started engines
cuttle harness status  # detected and configured coding harnesses
cuttle route --prompt "refactor this module"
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
| Worker or host unreachable / join fails | Run `cuttle netcheck` (or `cuttle netcheck <target>`) for the named network cause and one concrete fix; pass `--coordinator <url>` if discovery cannot cross networks. |
| Engine started on a worker after join is missing | Run `cuttle node probe` or `cuttle model list` — enrolled nodes are re-probed automatically (including odd ports). |
| Decisioning shows `down (heuristic fallback)` | The configured decisioning model is unreachable; routing still works via the heuristic. |

Compose packaging is `docker/compose.yml` (not covered by CI). Render config
first with `cuttle render cluster.yaml --out rendered` (compose mounts
`rendered/litellm.yaml`), then `docker compose -f docker/compose.yml up`.
