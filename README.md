<p align="center">
  <img src="docs/assets/readme-header.png" alt="Pixel-art underwater server reef: glowing rock machines on the seabed wired with cyan and magenta light" width="100%">
</p>

<p align="center">
  <img src="docs/assets/logo.png" alt="Pixel-art cuttlefish wearing goggles and holding a wrench" width="112">
</p>

<h1 align="center">Cuttle</h1>

<p align="center">
  <a href="https://github.com/saman-mb/cuttle/actions/workflows/ci.yml"><img src="https://github.com/saman-mb/cuttle/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://crates.io/crates/cuttle-local-llm"><img src="https://img.shields.io/crates/v/cuttle-local-llm.svg" alt="crates.io"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License: Apache 2.0"></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-stable-orange.svg" alt="Rust"></a>
  <img src="https://img.shields.io/badge/status-v0.8.14-orange.svg" alt="Status: v0.8.14">
</p>

<p align="center"><strong>Local LLM orchestrator — serve every model on every machine you own at one address.</strong></p>

cuttle turns the machines in your house into one local LLM serving cluster.
Point it at whatever already runs your models — Ollama, vLLM, llama.cpp,
LM Studio, oMLX, llama-swap, MTPLX, or any OpenAI-compatible URL — on your
Mac, your Linux box, or several of them at once. It loads a model the moment
a request needs it, sweeps it back out when it doesn't, and hands your whole
fleet a single address: `http://localhost:4000/v1`.

Send `model: "auto"` and the right model answers — tiered by how hard your
prompt is, placed on the machine with room to spare, and signed with the
`x-served-model` header so there's never a silent substitute. A TUI
(`cuttle top`) and a headless CLI drive everything; a web dashboard is
optional.

<p align="center">
  <img src="docs/assets/tui-demo-v0.4-metrics.gif" alt="cuttle top Rust TUI: fullscreen metrics cockpit with a live cluster tok/s dial, 5-minute waveform, per-node vitals and live streams, plus backends, models, routing decisions and fuzzy command palette" width="100%">
</p>
<p align="center"><em><code>cuttle top</code> against a live cluster — one dial aggregating every in-flight stream, a 5-minute waveform, per-node vitals, live traffic, and the <code>[m]</code> cockpit alongside the <code>:</code> palette.</em></p>

## Why cuttle

Local models ship in formats that engines don't equally support: MLX builds
for Apple Silicon, GGUF quants for llama.cpp and its derivatives, safetensors
for vLLM. Whichever engine you run, some models aren't published for it — or
the quant you want isn't. So you end up running several.

Each is a separate server with its own port, its own model directory, and its
own memory usage, and none coordinate: nothing tells you which machine has
room, nothing unloads what's idle, every client has to be told which engine
is awake.

cuttle is the coordination layer: it routes each request to an engine that
can serve it, loads models on demand, frees memory when idle, and gives every
client one URL that doesn't change.

## Anatomy

**Full guide with diagrams: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).**

```
cuttled (native user service — launchd / systemd)
 ├─ router        :4000   OpenAI-compatible · model:"auto" · streaming
 ├─ controller    :8099   lifecycle: ensure / unload / idle sweep / guards
 ├─ litellm       :4001   upstream gateway (supervised subprocess)
 └─ engines               your inference servers — supervised where they
                          lack an admin API, adopted if cuttle spawned them

clients: cuttle top (TUI) · cuttle gateway (browser) · cuttle route --json (CLI) · cuttle dashboard (web)
```

One self-contained Rust binary, one daemon, no root.

## Start with one computer

From a checkout, install the current build and start on the machine you use most.

```bash
cargo install --path . --root ~/.local --force
cuttle setup --dry-run
cuttle setup
cuttle connect
```

Setup shows what it found and asks before making changes. It can reuse a
configured chat model or suggest a download based on the workload and machine.
Use `--use-case coding` or `--use-case reasoning` for a new model.
`cuttle verify` sends a real request through `auto` and reports who answered.
`cuttle connect` verifies the gateway before changing detected client settings.

**Another computer still in the cupboard?** Save it now with
`cuttle node plan game-pc`. When it's on the home network, run
`cuttle node add --name game-pc` and follow the printed instructions on
that machine. Then preview `cuttle setup --host game-pc --dry-run` on the
coordinator. [The walkthrough](docs/quickstart.md) covers queued downloads,
reconnecting and optional Wake-on-LAN.

For agent-guided setup, run `cuttle skills install` and give your agent the
output of `cuttle install-prompt`.

Full walkthrough: [docs/quickstart.md](docs/quickstart.md) and
[docs/harnesses/](docs/harnesses/README.md).

Pre-release / unreleased: `cargo install --git https://github.com/saman-mb/cuttle.git --root ~/.local`.
No Rust toolchain? Download a prebuilt release archive — see [docs/install.md#prebuilt-binary-no-rust-toolchain](docs/install.md#prebuilt-binary-no-rust-toolchain).

Cuttle serves models on your own machines. Register a local engine before starting.

Building from a local clone: `cargo install --path . --root ~/.local --force`.

Open the gateway web UI anytime in your default browser with `cuttle gateway` (or `cuttle gateway --print` for URLs).

## Agent skills

cuttle ships five skills — embedded in the binary — that teach a coding
agent to install, run, and repair the cluster:

| Skill | Covers |
|---|---|
| `cuttle-setup` | install, first run, adding machines |
| `cuttle-admin` | day-2 operations: loads, unloads, sweeps, routing checks |
| `cuttle-troubleshoot` | diagnosis and recovery |
| `cuttle-swarm` | parallel local workers: light delegate pass, or multi-file feature delivery with spec lock and cross-family review |
| `cuttle-dream` | local consolidation of recent swarm runs into PITFALLS and skill proposals; a draft pull request is opt-in |

```bash
cuttle skills list                              # what ships
cuttle skills install                  # shared user skills in ~/.agents/skills
cuttle skills install --dest <dir>     # alternative for clients without shared discovery
cuttle install-prompt                           # the canonical setup prompt
```

The setup skill is the supported way to let an agent install, join, and verify
the cluster end to end — including the one-line worker bootstrap. The skills
encode the ownership rules — adopt, never clobber; every config write
validates and backs up first; a 409 is reported, never worked around.
`cuttle install-prompt` prints the brief that points an agent at the skills
and makes it verify the result with a real `model: "auto"` completion. Details:
[docs/install.md#agent-skills-and-the-install-prompt](docs/install.md#agent-skills-and-the-install-prompt).

## Supported engines

Three lifecycle words, decided by what the engine itself can do — cuttle
uses each engine's native mechanism, never forces its own:

- **managed** — the engine has an admin API; cuttle calls it to load, unload, and read memory.
- **self-managed** — the engine loads models on request by itself; cuttle routes, reads state, and can ask it to unload.
- **supervised** — the engine has no API at all; cuttle owns its *process*: starts it, health-waits, stops it (guarded), and re-adopts it after crashes instead of reloading weights.

| Engine | Lifecycle | Notes |
|---|---|---|
| oMLX | managed | full admin API: load, unload, memory map, idle telemetry |
| llama-swap | managed | swaps models itself; cuttle sweeps it |
| Ollama | self-managed | `/api/ps` residency, explicit unload via `keep_alive=0` |
| LM Studio | self-managed | JIT loads; TTL; explicit REST unload |
| vLLM | self-managed | serves what it was launched with |
| llama.cpp, MTPLX, any process | **supervised** | cuttle spawns/stops the engine process — engines without admin APIs get full lifecycle for the first time |
| anything OpenAI-compatible | generic | health-checked, routed; unknown names never fail validation |

Engine binaries are never bundled or forced: cuttle detects what's running
(`cuttle probe`) and adopts it. It only fetches llama.cpp release binaries
for supervised engines that ask for them.

## Safety

- Never unloads a model with active requests; never stops a supervised engine with live connections (409).
- Automatic routing selects an available local model. If no suitable placement is available, the request returns an error. Check `x-served-model` for the selected deployment.
- Solo models (>60% of a host's memory) require the whole machine — cuttle evicts everything else first, or refuses.
- Every auto-routed response carries `x-served-model`.
- A crashed daemon never orphans an engine: processes are detached with pidfiles and re-adopted, never reloaded.
- The router binds loopback; nothing is reachable from your network unless you expose it.

## The cluster file

`cluster.yaml` is the single source of truth — every UI writes through
validate → backup → reload.

```yaml
version: 2
hosts:
  node-a:
    os: macos
    memory_gb: 256
    backend:
      omlx: {gateway_url: "http://127.0.0.1:8000/v1"}
models:
  qwen4-35b:
    memory_gb: 34
    placements:
      - {host: node-a, backend: omlx, model_id: Qwen4-35B-A3B-oQ4e-mtp}
routing:
  tiers: {trivial: [glm-4.7-flash], normal: [qwen4-35b]}
```

Placements target a host by name or by capability labels
(`select: {gpu: vulkan, memory_gb: ">=96"}`) — clusters survive renames and
move between machines. Shipped examples: [`ollama-only`](examples/ollama-only/cluster.yaml),
[`vllm-only`](examples/vllm-only/cluster.yaml).

## Nodes

```bash
cuttle node add                 # on the coordinator: prints a short pairing code (XXXX-XXXX)
# on the other machine (no IP needed):
cuttle join <CODE>              # discovers via Tailscale -> mDNS -> UDP broadcast -> URL prompt
cuttle top                      # the full fleet, from this worker, no flags
cuttle status                   # same fleet as text (no SSH)
```

`join` installs and starts the agent user service, waits until it answers, and
prints `worker ready` — no separate service command. A failed service install
exits non-zero with the fix (`loginctl enable-linger $USER` on headless Linux,
a console login on macOS).

Discovery only finds addresses — the single-use token still authorizes and the
coordinator still dials the agent back before writing anything to
`cluster.yaml`. Engines on the worker (including non-default ports, and engines
started after joining) are probed automatically and appear in
`cuttle model list` (or trigger on demand with `cuttle node probe`). When two
machines cannot reach each other, `cuttle netcheck` names the exact network
cause and one concrete fix. Each node carries capability labels so placements
can select by capability instead of host name. Backends on other machines route
by URL today; the agent data-plane proxy is on the roadmap.

## TUI Guide (`cuttle top`)

**Colony** opens with `cuttle top --swarm` or `s` in the console. Bioluminescence opens by default on supported colour terminals. `Tab` cycles through Bioluminescence, Neural and Control. Press `D` to cycle through Halftone, ASCII and Bioluminescence. Press `H` to toggle the full run list, with running workers first and verified history last. Compact terminals use the list. Select an assignment with the arrows, press `Enter` to inspect it, then use `←` or `→` to compare workers and `↑` or `↓` to scroll. `Esc` closes the inspector first. `Space` freezes only the display.

The Halftone, ASCII and Bioluminescence maps show workers orbiting the cuttlefish in tilted rings. Larger swarms spread across multiple rings, with nearer workers appearing brighter. The centre label follows the model reported by the active coordinator. All maps remove verified workers and keep their results in Control.

Bioluminescence adds faint contours that bend around workers. Cyan pulses carry assignments outwards and amber double pulses show steering. Mint pulses indicate returning results and red pulses indicate failures. Each batch creates a ripple at the hub and returning signals create ripples at their workers. The cuttlefish changes colour and tempo with the swarm state.

In Bioluminescence, the cuttlefish looks toward failures, reviews and steering requests. Its eyes lead each turn and a wave of colour crosses its mantle. It occasionally checks the far side of the swarm before facing forward again.

A violet band rises during prefill. Green waves roll across streaming workers at a speed driven by their token rate. Each label shows the phase or measured tok/s when live telemetry matches the worker ID. The header keeps cluster throughput visible in Focus mode. Unlinked running workers breathe cyan, review shows an amber rim and failures pulse red. Workers enter orbit on launch. When a task is verified, its sphere shrinks and arcs back into the brain with a mint trail. A worker stays visible until its last animated signal arrives. The other workers keep their places in orbit. One gold wave marks the transition to a fully verified run. Pauses, failures and browsing history do not trigger it.

Colony follows recent local swarm queues. Use `[` or `]` to pin a run and `A` to follow automatically. The Brain and its context come from the reporting session. The cluster strip includes all traffic, even when a request cannot be attributed to a worker. With no recent queue, Colony shows the cluster. Set `CUTTLE_NO_MOTION=1` to disable animation.


`cuttle top` is a full cluster editor and live cockpit. Every config edit happens in an in-memory draft and stays reversible until you preview and apply it:

- **Safe Draft Workflow:** Press `a` (Author modal on **Tiers**) or `D` (Author modal on **Discovered**). Stage edits across all 8 panes (`Tab` / `Shift+Tab`: **Discovered → Tiers → Policy → Ghosts → Pools → Decisioning → Hosts → PolicyEditor**; `[` / `]` cycles the active model). Press `p` for a YAML diff preview, then `Enter` or `y` to Save & Apply (`r` resets the draft; `Esc` backs out or closes).

| Task | Keys |
|---|---|
| Add an existing (discovered) model | `D` → select → `Enter`/`Space` → `p` → `y` |
| Download a new Hugging Face model | `f` or `H` (HF browser) → search/select → download |
| Delete a declared model (auto-prunes tiers/pools/fallbacks) | `a` → `[`/`]` to model → `x` (or `d` from **Discovered**) → `p` → `y` |
| Prune ghost models (deleted from disk) | `a` → `Tab` to **Ghosts** → `x` or `Enter`/`Space` → `p` → `y` |
| Prune one host placement | `a` (**Tiers**) → `[`/`]` to model → `←`/`→` to host → `w` → `p` → `y` |
| Edit tiers & priority | `a` (**Tiers**) → `1`/`2`/`3` or `Space` to toggle tier; `m` cycles members, `K`/`J` reorders, `R` removes → `p` → `y` |
| Manage pools | `a` → `Tab` to **Pools** → `n` new pool, `D` delete pool, `Space`/`Enter` toggle active model, `R` remove member → `p` → `y` |
| Configure decisioning / router | `a` → `Tab` to **Decisioning** → `Enter`/`Space` to edit `model`/`base_url`, `C` clears to heuristic-only → `p` → `y` |
| Edit hosts & backends | `a` → `Tab` to **Hosts** → `n` add host, `D` delete host (placement-guarded), `b` add backend, `→`/`←` drill Hosts → Backends → Fields, `Enter`/`e` edit field/RAM, `l` edit ceiling, `x` delete backend, `o`/`O` generate `node probe`/`node remove` commands → `p` → `y` |
| Edit routing policy | `a` → `Tab` to **PolicyEditor** → `←`/`→` switch Knobs / WarmStandby / WaitMs, `Enter`/`Space` edit/toggle, `n` add `wait_ms` row, `x` remove row → `p` → `y` |
| Sync harness & view gateway key | `A` (Admin screen) → `↑`/`↓` pick harness (Pi, OpenCode, Claude, Codex), `s` sync, `v` reveal/hide gateway master key, `Esc` exit |

**Main-screen shortcuts:** `l` load · `u`/`U` unload · `z` undo · `s` sweep · `m` metrics · `p` probe · `r` reload · `b` bench · `t` route test · mode selection in the command palette · `:` palette · `?` help.

## Where it's going

- Agent data-plane proxy for loopback-only engines on remote nodes.
- Windows native service install.
- A shared model catalog with RAM-fit estimates in the TUI.

## Status

Cuttle is a single self-contained Rust binary (`ratatui` + `tachyonfx` TUI,
`axum` control plane, `cuttled` supervisor). Published on crates.io as
[`cuttle-local-llm`](https://crates.io/crates/cuttle-local-llm)
(`cargo install cuttle-local-llm`), with prebuilt GitHub release binaries and
`cuttle upgrade`. See the installation guide at
[docs/install.md](docs/install.md).

## License

Apache-2.0.
