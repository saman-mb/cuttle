# Live-state routing design — spread load across the cluster

Date: 2026-12-08
Status: approved in conversation ("always try to spread the load as much as possible")

## Intent

Every request `cuttle` routes through the auto-router should land on the
placement that, **right now**, makes the healthiest use of the cluster —
not on whichever placement happens to already have the model loaded. The
current policy ("already loaded → serve from there, even if another host is
idle") keeps both `qwen4-35b` sessions pinned to the studio machine while
`framework` sits at 0% GPU with the same model available. This is the bug
the TUI shows live: `studio/omlx` serving 2 streams at 94% GPU,
`framework/llama_swap` idle with the model available.

Goal: maximize cluster-wide token throughput by spreading sessions across
hosts.

Non-goals: no session stickiness per conversation (that's issue #40), no
eviction/tidy pass, no changes to the router's tier classification or to
`pinned_name`'s host-pin mechanism, no per-placement measured
throughput (that's #19, still open).

## Where the decision lives

The controller's `ensure()` (`src/controller/runtime.rs`) is where "which host serves this model" is decided for the auto path: the router calls
`/ensure?model=…` in its `preflight`, and the returned host is rewritten
into the model name (`model@host`) so LiteLLM routes the request to the
selected deployment. The spread design changes **only** the placement
selection inside `ensure`. The router, gateway rendering and pinning
stay untouched.

## The algorithm (replaces Pass 1 + Pass 2)

For the requested model, over controllable (non-manual) placements in
configured order:

1. **Exclude** placements that are unreachable or do not list the model
   (adapter `available()` errors or lacks the id).
2. For **omlx** placements additionally exclude those that cannot fit
   the model without evicting anything: `used_bytes + needed > ceiling`
   (ceiling = soft_bytes or max_bytes), and score them by
   `ceiling - used_bytes` — the remaining headroom (larger = better).
3. For all **other** (unobservable) backends: do **not** score on a fake
   headroom. Prefer placements that do not already serve the model (spread);
   a loaded placement scores low. Exactly:
   - loaded here (model reports `loaded`): score = 0
   - not loaded (available but not resident): score = 1_000_000_000
   Ties break by configured order. Unreachable/eviction-risk placements
   stay out.
4. Return the highest-scoring placement (`status`: `loaded`/`loading`/
   `available`) with the same JSON shape as today plus a `reason` field
   naming the selection (e.g. `spread_best_fit`).
5. Pass 3 (the fallback to the first controllable placement, then
   `409` when nothing is available) is **unchanged** — failures keep the
   existing refusal semantics. `check_only` mode uses the same scored
   selection.

The current "already loaded anywhere → return it" short-circuit (Pass 1)
is **removed**. A loaded omlx placement still wins when it has the most
remaining headroom — it comes out of the same formula, not from a veto.

## Why this shape

- Spread is judged by live headroom, not by configured preference. Studio
  at 14 GB headroom loses to an idle framework (1e9). Busy-but-healthy
  studio still wins when it's genuinely the roomiest host.
- Both omlx and unobservable backends participate; unobservable backends
  get the honest coarse score instead of a fabricated number. The
  coarse/unobservable path (1e9) means an idle llama_swap placement always
  wins a head-to-head — that's the directive (spread as much as possible),
  and it's documented as a heuristic, not a measurement.
- The eviction-risk check (omlx) still guards serving models on the busy
  host.
- `wait_ms` budgets stay — the per-placement work is one cheap adapter
  call per placement (`available()`; omlx also `activity()`), and the
  10-second-or-less pattern in the router is preserved.
- Sessions that are already in flight are not moved. New requests spread.
  `check_only` returns the same winner so the TUI inspector and the CLI
  agree.

## Rollout / risks

- The zero-churn Pass 1 is deliberately removed; this is a behavior
  change. Rollback is per-placement config (`manual: true`) or reverting
  the ensure algorithm.
- Cold-start latency on an idle host is real (llama_swap lazily loads).
  Accepted: the first request that spreads pays it, the user's stated goal
  is max throughput, and the fallback never refuses.
- Unobservable backends (llama_swap, generic) carry no headroom
  measurement. Stated loudly in the doc and in the `reason` field values.
- One call per placement on the preflight path (llama_swap + omlx = one
  extra request each). Bounded by the existing `preflight` timeouts.

## Verification

- Hermetic tests against mock backends: spread past a busy omlx
  placement; eviction-risk exclusion; already-loaded omlx still wins on
  headroom; `check_only` uses the same winner; single-placement fallback;
  eviction + unavailable → existing 409.
- Live checks (manual, not committed): `cuttle route` against the real
  cluster for a prompt that hits `qwen4-35b` → proves the router picks
  `framework` while studio is loaded; watch the live TUI for both hosts
  showing traffic. That's the definition of "the smart routing fully
  utilises both my machines."
