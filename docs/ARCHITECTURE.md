# cuttle — system architecture

Four diagrams, in reading order. Every box runs on your machines; nothing
here is a hosted service.

![overview](assets/architecture/overview.svg)

## 1. The shape of it

One single-binary Rust daemon — `cuttled` — owns a small control plane of three
supervised processes:

- **router `:4000`** — the only thing your clients talk to. OpenAI-compatible,
  streaming, and the home of `model: "auto"`.
- **litellm `:4001`** — the upstream gateway (fallback chains, cloud
  providers). Cuttle runs it as a subprocess so you never configure or
  manage it separately.
- **controller `:8099`** — the lifecycle brain: load, unload, idle sweeps,
  and every safety guard.

Your inference engines were never cuttle's to replace. They keep their own
processes, ports, and model directories; cuttle adopts them. The daemon
crash-model is deliberately boring: children are respawned, engines are
detached processes with pidfiles — a daemon restart *adopts* a running
engine instead of reloading 180 GB of weights.

`cluster.yaml` is the single source of truth. Every interface — TUI, CLI,
dashboard, controller API — writes through the same validate → backup →
reload path.

![auto flow](assets/architecture/auto-flow.svg)

## 2. What `model: "auto"` actually does

Three steps, each honest about failure:

1. **Classify.** A decisioning model — any cheap OpenAI-compatible model you
   point at, local or cloud — answers with JSON: which tier fits this
   prompt? No special model required; if none is configured (or it's down),
   a length + keyword heuristic takes over and the health endpoint says so
   (`down (heuristic fallback)`), instead of pretending.
2. **Pick + preflight.** Walk the tier's model chain, asking the controller
   for each candidate: can you serve this *right now*? The controller makes
   room (evicting idle models), starts supervised engines on demand, or
   refuses — busy is a refusal, never a kill.
3. **Serve.** The request goes to the winner. If a guard refused every
   local candidate, the walk steps up a tier — to cloud if you configured
   it. The client never hangs and never gets a silent substitute: wait
   budgets bound every step, and the response carries
   `x-served-model: <what actually answered>`.

![lifecycle](assets/architecture/lifecycle.svg)

## 3. Why three lifecycle words

Because engines genuinely differ, and cuttle uses each engine's *native*
mechanism instead of forcing one:

- **managed** (oMLX, llama-swap) — the engine exposes an admin API, so
  cuttle drives it directly: load, unload, memory telemetry, idle eviction.
- **self-managed** (Ollama, LM Studio, vLLM) — the engine loads models by
  itself on request. Fighting that would be worse than using it: cuttle
  routes, reads state (`/api/ps`, JIT states), and can ask for an explicit
  unload (`keep_alive=0`, REST unload) — politely.
- **supervised** (llama-server, MTPLX, anything that's just a process) — no
  API at all, so the *process lifecycle becomes the API*: cuttle spawns the
  engine, waits for readiness, stops it on demand (refusing while requests
  are live), and re-adopts it after crashes rather than reloading weights.

This is also why `manual` is gone as a concept: any engine without an API
gets the supervised treatment; anything else was never manual to begin
with.

![nodes](assets/architecture/nodes.svg)

## 4. Machines beyond the first

The same binary runs in two roles. The **coordinator** (the main machine)
runs the control plane; every other machine runs just the **agent** — a
small token-gated service on `:8100` that fingerprints its host and executes
locally. (The agent binds its LAN address by design: the coordinator must be
able to dial it back.)

Enrollment is zero-IP and cannot half-happen: `cuttle node add` prints a short
single-use pairing code; `cuttle join <code>` on the worker discovers the
coordinator via Tailscale peers, mDNS (`_cuttle._tcp`), or LAN UDP broadcast
(falling back to a URL prompt only if needed); the single-use token authorizes
and the coordinator *dials the agent back* before probing the node's engines
(including non-default ports) and writing anything into `cluster.yaml`.
Machines that can't reach each other get a clear error — and `cuttle netcheck`
names the cause with one concrete fix. `cuttle agent service install` keeps the
agent running across logouts, and enrolled workers can run `cuttle status`
directly to see the full fleet without SSH.

Placements stop caring about hostnames: a model can select
`{gpu: vulkan, memory_gb: ">=96"}` and land on whichever machine matches.
Rename a box, swap hardware — the cluster description still holds.

## Invariants (the short list)

- Never unload a model with active requests; never stop a supervised engine
  with live connections (409).
- No silent substitutions — `x-served-model` on every auto-routed response.
- No hangs — every preflight and fallback is bounded by a wait budget.
- Crash-safety by adoption, not reload — engines are detached; cuttled
  restarts re-adopt.
- Loopback by default — the local control plane binds `127.0.0.1` until
  you deliberately expose more; only the node agent binds its LAN address
  (the coordinator must be able to dial it back).
- `cluster.yaml` is the truth — every write validates and backs up first.
