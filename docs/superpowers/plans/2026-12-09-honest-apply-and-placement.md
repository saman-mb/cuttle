# Honest apply + placement Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make cluster saves actually refresh LiteLLM, and make `select`/context/pin/sticky/spread agree so auto placement is honest.

**Architecture:** Shared apply helper after `cluster_edit` writes; extend `resolve_placement_hosts` + router `model_hosts` + controller placement fields; sticky clear on config hash change; replace 2 TB idle sentinel with load-aware scoring for non-oMLX.

**Tech Stack:** Rust, existing axum controller/router, daemon child restart, existing tests under `tests/`.

**Spec:** `docs/superpowers/specs/2026-12-09-honest-apply-and-placement-design.md`

## Global Constraints

- Work in git worktree off `main`; scoped diffs only (no `cargo fmt` repo-wide).
- `cargo test --all-targets && cargo clippy --all-targets -- -D warnings` before merge.
- Trunk-based: ff-only merge to `main`, then push.
- Do not implement deferred issues (auth, data-plane, download manager, Windows).
- Keep Windows flock stubs as-is.
- Grok models only for subagents.

## Review Focus

- Author save with LiteLLM down must surface failure, not silent success.
- `select` with zero matching hosts still yields empty placements (no panic).
- Sticky clear must not break same-config reload (hash unchanged → keep sticky).
- Spread change must not prefer unreachable backends over healthy oMLX.
- Context field missing stays optional (no force 0).

---

### Task 1: Shared honest apply helper

**Files:**
- Modify: `src/cluster_edit.rs` or new `src/apply.rs` + `src/lib.rs`
- Modify: `src/tui/author.rs` (`reload_cluster_services` / save path)
- Modify: `src/tui/browser.rs` (place/apply path)
- Modify: `src/cli.rs` (model get note / any save that only reloads)
- Modify: `src/dashboard/server.rs` if it save+reloads
- Test: `tests/rs_edit.rs` or new `tests/rs_apply.rs`

**Interfaces:**
- Produces: `pub async fn apply_rendered_cluster(cluster_path: &Path) -> Result<ApplyReport>` where `ApplyReport { controller_reloaded, router_reloaded, litellm_restarted, litellm_changed }`
- Behavior: `render_all` → compare previous/new `litellm.yaml` → POST controller+router `/reload` → if litellm changed and child owned, restart litellm (or full apply children) without inventing new daemon APIs if `Daemon` already can restart one child

- [ ] **Step 1: Write failing test** that a helper reports `litellm_changed` when model_list would change (temp site → render twice with an extra model).
- [ ] **Step 2: Implement `apply_rendered_cluster` and wire TUI author + browser to call it instead of reload-only.**
- [ ] **Step 3: Wire dashboard save if it currently reload-only.**
- [ ] **Step 4: Update CLI model-get success path to call apply (or invoke the helper) so the “run cuttle apply” note becomes unnecessary when apply succeeds.**
- [ ] **Step 5: Run targeted tests; commit.**

### Task 2: `select` all hosts + router pin map + controller context

**Files:**
- Modify: `src/render.rs` (`resolve_placement_hosts` remove `.take(1)`)
- Modify: `src/render.rs` `render_controller` — copy `context` and `max_parallel` onto placements
- Modify: `src/router/config.rs` — build `model_hosts` via same host resolution as render (not literal `host:` only)
- Test: `tests/rs_render.rs`, `tests/rs_schema.rs` or router tests

- [ ] **Step 1: Failing tests** — select matching two hosts → two litellm deployments + two model_hosts; controller JSON includes context.
- [ ] **Step 2: Implement resolution shared by render_litellm, render_controller, routing_config.**
- [ ] **Step 3: Run tests; commit.**

### Task 3: Sticky re-key on reload

**Files:**
- Modify: `src/router/server.rs` (`apply_config`, StickyTiers)
- Test: `tests/rs_router.rs`

- [ ] **Step 1: Failing test** — after apply_config with changed tiers, sticky get returns none for prior key.
- [ ] **Step 2: Hash tier_order+tiers+criteria in RouterConfig; clear sticky when hash changes in apply_config.**
- [ ] **Step 3: Run tests; commit.**

### Task 4: Minimum viable spread fix for non-oMLX

**Files:**
- Modify: `src/controller/runtime.rs` (`score_placements`, constants)
- Test: `tests/rs_controller.rs`

- [ ] **Step 1: Failing test** — busy unobservable (active_requests>0) loses to idle oMLX with positive headroom; idle unobservable can still beat busy oMLX.
- [ ] **Step 2: Replace pure 2TB base with score that subtracts load penalties first; optionally lower idle sentinel so oMLX headroom can compete when both idle — document chosen formula in comment.**
- [ ] **Step 3: Run controller tests; commit.**

### Task 5: Verify + docs touch

- [ ] **Step 1:** `cargo test --all-targets && cargo clippy --all-targets -- -D warnings`
- [ ] **Step 2:** Brief note in `docs/install.md` or routing that TUI save restarts LiteLLM when needed; bump patch version if release convention requires.
- [ ] **Step 3:** Final commit if docs/version needed.
