# cuttle — system architecture

Four diagrams, in reading order. Every box runs on your machines; nothing
here is a hosted service.

![overview](assets/architecture/overview-animated.gif)

## 1. The shape of it

One single-binary Rust daemon — `cuttled` — owns a small control plane of three
supervised processes:

- **router (`127.0.0.1:4000`)** — the only address your clients talk to.
  Serves OpenAI (`/v1/chat/completions`, `/v1/responses`) and Anthropic
  (`/v1/messages`) APIs with streaming, `model: "auto"`, concurrency-lease
  scheduling with session-sticky KV affinity and circuit breakers, optional
  `direct_local_proxy` forwarding on eligible local chat/responses requests,
  and a closed-set `/proxy/<host>/<backend>/<tail>` relay to enrolled worker
  agents.
- **LiteLLM (`127.0.0.1:4001`)** — supervised upstream proxy rendered from
  `cluster.yaml` (`litellm.yaml`) with tier-derived fallback chains. Handles
  unscheduled passthrough, Anthropic protocol translation, and non-direct
  inference forwarding.
- **controller (`0.0.0.0:8099`)** — the lifecycle brain: `/ensure` preflight
  with host affinity, guarded `/unload` (`409` on active streams), idle and
  pressure-aware `/sweep`, warm-standby restoration, model downloads
  (`/downloads`), and `/node/join` + `/nodes/probe`. Read-only and loopback
  calls stay open; mutating LAN requests require the gateway master key.

Your inference engines were never cuttle's to replace. They keep their own
processes, ports, and model directories; cuttle adopts them. The daemon
crash-model is deliberately boring: children are respawned, engines are
detached processes with pidfiles — a daemon restart *adopts* a running
engine instead of reloading weights.

`cluster.yaml` is the single source of truth. Every interface — headless CLI,
`cuttle top` TUI, optional web dashboard, and controller API — writes through
the same locked `validate → backup → staged render → reload` path. Rendered
projections (`litellm.yaml`, `controller.json`, and client harness configs)
are published atomically with rollback on write failure, and `cuttle-litellm`
restarts only when `litellm.yaml` actually changed.

![auto flow](assets/architecture/auto-flow.svg)

## 2. What `model: "auto"` actually does

Three steps, each honest about failure:

1. **Classify.** A local classifier estimates request difficulty across the
   conversation context. If the classifier is absent or unavailable, a length
   + keyword heuristic takes over and `/healthz` says so
   (`down (heuristic fallback)`) instead of pretending.
2. **Schedule + preflight.** Filter candidates by context window fit, rank
   eligible placements with concurrency leases, session-sticky KV affinity,
   and circuit-breaker health (excluding wedged placements), and ask the
   controller via `/ensure`: can you serve this *right now*? The controller
   makes room (evicting idle models), starts supervised engines on demand, or
   refuses — busy is a refusal (`409`), never a kill.
3. **Serve.** The request streams to the winner — via LiteLLM (`:4001`) or
   directly to the local engine gateway when `direct_local_proxy` applies —
   under bounded overall and stream-idle timeout budgets. If guards refuse
   every candidate, the router checks other eligible local placements and
   returns an explicit unavailability error if none can serve. Successful
   responses carry `x-served-model: <what actually answered>`.

![lifecycle](assets/architecture/lifecycle.svg)

## 3. Why three lifecycle words

Because engines genuinely differ, and cuttle uses each engine's *native*
mechanism instead of forcing one:

- **managed** (oMLX, llama-swap) — the engine exposes an admin API, so
  cuttle drives it directly: load, unload, memory telemetry, idle eviction,
  and pressure-aware preemption (evicting the largest idle model once memory
  reaches 85% of the engine's soft ceiling, before the engine picks a live
  victim).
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
small token-gated service on `:8100` (`X-Cuttle-Token` on every route) that
exposes `/fingerprint`, `/vitals`, `/models/pull`, `/slice`, `/status`, and
`/proxy/{*rest}` for worker-local engines (stripping `X-Cuttle-Token` before
forwarding to engines).

Enrollment is zero-IP and cannot half-happen: `cuttle node add` prints a short
single-use pairing code; `cuttle join <code>` on the worker discovers the
coordinator via Tailscale peers, mDNS (`_cuttle._tcp`), or LAN UDP broadcast
(falling back to a URL prompt only if needed), installs and starts the agent
user service automatically, and authenticates with the single-use token. The
coordinator *dials the agent back* before probing the worker's engines
(including non-default ports) and writing anything into `cluster.yaml`.
Machines that can't reach each other get a clear error — and `cuttle netcheck`
names the cause with one concrete fix. Enrolled workers can run `cuttle top`
and `cuttle status` directly to inspect the full fleet without SSH.

Placements stop caring about hostnames: a model can select
`{gpu: vulkan, memory_gb: ">=96"}` and land on whichever machine matches.
Rename a box, swap hardware — the cluster description still holds.

## Invariants (the short list)

- Never unload a model with active requests; never stop a supervised engine
  with live connections (`409`).
- No silent substitutions — `x-served-model` on every auto-routed response.
- No hangs — every preflight, busy retry, slot queue, and upstream stream is
  bounded by explicit wait and idle timeout budgets.
- Crash-safety by adoption, not reload — engines are detached; `cuttled`
  restarts re-adopt instead of reloading weights.
- Loopback gateway, gated LAN control — Router (`:4000`) and LiteLLM (`:4001`)
  bind `127.0.0.1` by default; Controller (`:8099`) binds `0.0.0.0` with
  read-only and loopback routes open and LAN mutations gated by the master
  key; Node Agent (`:8100`) binds `0.0.0.0` gated by `X-Cuttle-Token`.
- `cluster.yaml` is the truth — every write validates, backs up, and stages
  rendered files atomically before reload.
