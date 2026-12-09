# Honest apply + placement correctness — design

Date: 2026-12-09
Status: approved (CTO review session; build-now bundle)
Depends on: worker onboarding already on trunk (v0.8.9 / `85c2579`)

## Intent

After worker console/enrollment landed, the remaining build-now gaps are:
cluster edits that claim success must reach LiteLLM; capability `select`
and declared `context` must agree across render/router/controller; sticky
tiers must not outlive config; non-oMLX spread must not invent “idle.”

## Goals

- One commit/refresh path: write → render all → reload router/controller →
  restart LiteLLM when `litellm.yaml` changed.
- TUI author + browser + dashboard use that path; never label reload “apply.”
- `select:` expands to all matching hosts in litellm + controller; router
  `model_hosts` uses the same resolved list for `model@host` pins.
- `context` (and `max_parallel` when present) copied into controller
  placements so oMLX `set_context` runs.
- Sticky store cleared or re-keyed on router `/reload` when tier/criteria hash changes.
- Minimum spread fix: non-oMLX scoring uses real in-flight (adapter activity
  and/or router-visible load), not a 2 TB sentinel that always beats oMLX.

## Non-goals (raised as issues)

Controller auth / bind; LiteLLM bundling; consume proxy / data-plane;
download manager; fail-open default; god-module split; Windows; guided
catalog; harness re-sync; sweep parity; etc.

## Approaches

**A — Extend existing commit + daemon children restart helpers** (chosen).
Reuse `cluster_edit` / render_all / daemon child restart. Smallest blast radius.

**B — Hot-reload LiteLLM without restart.** Rejected for now (uncertain
LiteLLM support); restart child is already `cuttle apply`.

## Design notes

- Prefer a shared `apply_cluster_change(path) -> Result` used by CLI model get
  notes, TUI author/browser, and dashboard.
- Tier-only edits may skip LiteLLM restart if rendered litellm.yaml unchanged
  (byte/hash compare).
- Sticky: on `apply_config`, if hash(tiers+criteria) changed, clear sticky.

## Done when

- Author/browser save → next `auto` sees new model without manual `cuttle apply`.
- Multi-host `select` produces multiple deployments + correct pins.
- Declared context reaches oMLX load path via rendered controller config.
- Sticky does not keep obsolete tiers after reload with membership change.
- Tests + clippy clean; ff to main; live cluster upgraded and exercised.
