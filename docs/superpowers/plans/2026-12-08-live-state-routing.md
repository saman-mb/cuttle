# Live-state routing — spread load across the cluster

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** make the controller's placement selection route every request to the placement that is currently the best home for the model — spreading load across healthy, non-evicting placements — instead of always serving from whichever placement has the model already loaded.

**Architecture:** the router (`src/router/server.rs`) already picks a tier, calls `/ensure` in `preflight`, and pins the returned host via `pinned_name` (`model@host`). The spread design changes only the controller's `ensure()` in `src/controller/runtime.rs`: replace the Pass 1 ("already loaded → serve from there") and Pass 2 (omlx-memory-scored first-fit) blocks with a single scored pass over all controllable placements. Gateway rendering, router pinning and the TUI stay untouched.

**Tech Stack:** Rust, tokio, axum (mock HTTP servers in tests), serde_json.

**Spec:** `docs/superpowers/specs/2026-12-08-live-state-routing-design.md`

## Global Constraints

- Do not change `check_only` semantics beyond using the same scored winner.
- Do not change the `reason`/`status` JSON shape beyond *adding* a `reason` field.
- Do not change `pinned_name`/gateway rendering — the spread decision already materializes through the host pin.
- Fail-open: total failure keeps today's Pass 3 refusal semantics (409/503/409), not new 500s.
- Keep at most one adapter call per placement per ensure (`models()`; omlx additionally `activity()`).
- Tests are hermetic — mock HTTP servers, no live cluster state. The live cluster check is a manual step in the final task, not a committed test.

## Review Focus

These are the input classes the spec implies but the tests drive most likely:
- A busy omlx placement that would evict (`used + needed > ceiling`) must be excluded even though the model is available there.
- A healthy unloaded llama_swap placement must win over a busy omlx placement even though the model is already loaded there (the core bug the user reported).
- An unreachable placement must never be picked.
- Single-placement fallthroughs: unavailable/unreachable single placement must still yield today's refusal codes.
- `check_only=true` returns the same winner (TUI inspector agreement).

---

### Task 1: Spread-aware tests (failing)

**Files:**
- Modify: `tests/rs_controller.rs`

**Interfaces:**
- Consumes: `Controller::new`, `make_router` tests, `MockEngine` pattern (already in `tests/rs_controller.rs`).
- Produces: nothing new — tests assert today's file compiles and exercises the new score directly.

- [ ] **Step 1: Add a failing test** asserting the core behavior the spec asks for, in `tests/rs_controller.rs`:

```rust
#[tokio::test]
async fn ensure_prefers_idle_placement_over_loaded_busy_omlx() {
    // Mock omlx: 2 backends, 90% used → busy, model loaded there.
    // Mock llama_swap: model available, not loaded → idle.
    // ensure("m", None, false) must return the llama_swap host, not omlx.
}
```

Under the mock engine (`start_mock` helper, same `MockEngine` pattern as the existing `llama_swap_unload_sweep_and_generic_ensure` test):
- The omlx mock serves `GET /admin/api/models` → `{"models": [{"id": "m", "loaded": true, "actual_size": 100GB}]}` and `GET /admin/api/activity` → `{"active_models": {"model_memory_used": 90GB, "model_memory_max": 100GB, "memory_pressure": {"soft_bytes": 95GB}}}`.
- The llama_swap mock serves `GET /running` → `{"running": []}` and `GET /v1/models` → `{"data": [{"id": "m"}]}`.
- Controller config: models `{"m": {"memory_gb": 100, "placements": [{"host": "busy", "backend": "omlx", ...}, {"host": "idle", "backend": "llama_swap", ...}]}}`, idle_minutes 15, headroom_gb 8, wait_ms normal 1000.
- Assert: returned code 200 and `host` == "idle".

- [ ] **Step 2: Run it, expect FAIL** — the current Pass 1 ("already loaded → serve from there") returns busy/omlx.

Run: `cargo test --test rs_controller ensure_prefers_idle_placement_over_loaded_busy_omlx -- --nocapture`
Expected: FAIL with host == "busy" (the current behavior).

- [ ] **Step 3: (no code yet) leave red** until Task 2 lands it.

---

### Task 2: Implement the scored selection in `ensure()`

**Files:**
- Modify: `src/controller/runtime.rs` — `ensure()` in `impl Controller` (the "Pass 1" and "Pass 2" blocks).

**Interfaces:**
- Consumes: `adapter_for(&self, &Value)`, `is_supervised(&Value)`, `cfg.headroom_gb`, `ControllerConfig` (models, placements, wait_ms_default).
- Produces: same `ensure(model, wait_ms, check_only) -> (u16, Value)` signature; status strings preserved; added `"reason"` field with the selection basis (e.g. `spread_best_fit`, `single_placement`).

- [ ] **Step 1: Remove the Pass 1 block** ("already loaded somewhere — serve from there") entirely.
- [ ] **Step 2: Replace the Pass 2 block** with a single scored loop over `controllable` placements (non-manual), in configured order:
  - omlx placement: query `models()` (target lookup, loaded flag, size_bytes) + `activity()` (used_bytes, ceiling = soft_bytes > 0 ? soft_bytes : max_bytes). Skip if unreachable/missing target. Exclude eviction risk: `used + needed > ceiling` where `needed = target.size_bytes + headroom_gb GiB`. Score = ceiling − used (larger = better). If `ceiling == 0` (no limits reported): score 0 in the loop; if it wins (nothing else is a candidate), fall through to `ensure_omlx(p, ...)` directly.
  - Other placements: one `available()` call per placement (target present → candidate, else skip; the winner's `loaded` flag is resolved via `models()` only at emit time for status/reason). Score = `IDLE_UNOBSERVABLE_SCORE` (2 TB, `2_000_000_000_000.0` bytes — deliberately above any realistic omlx headroom), so an idle placement always wins. Loaded vs idle is not distinguished at scoring time.
  - Track `(score, index)`; after the loop, winner = max score, ties broken by configured order.
- [ ] **Step 3: Emit the winner** (replacing the Pass 2 return):
  - omlx winner → `ensure_omlx(p, model_id, wait, cfg.headroom_gb).await` (unchanged — it performs the load and returns the same JSON; 200/202).
  - other winner → return `(200, {model, backend, host, status: loaded|available, reason: "spread_best_fit"})`.
  - Special case: winner `status == "loaded"` → `"reason": "loaded_best_fit"` (same status string as today); otherwise `"spread_best_fit"`.
- [ ] **Step 4: Leave the Pass 3 fallback and `check_only` path structurally unchanged** — `check_only` now uses the same scoring winner (small refactor: fall back to winner when `check_only == true`, so the TUI and CLI agree).

- [ ] **Step 5: Run the full suite + clippy**

Run: `cargo test --test rs_controller -- --nocapture && cargo clippy --all-targets -- -D warnings`
Expected: all `rs_controller` tests green, clippy clean.

- [ ] **Step 6: Commit** `feat(routing): spread requests across healthy placements`

---

### Task 3: Hermetic capstone — eviction exclusion + check_only agreement + single-placement fallback

**Files:**
- Modify: `tests/rs_controller.rs` — one test each, using the same mock pattern.

- [ ] **Step 1: Write the three tests** (they must fail only on the new behavior; the pre-existing slow-placement tests keep passing):
  - `ensure_excludes_omlx_placement_that_would_evict`: busy omlx that can't fit (`used + needed > ceiling`) — winner is a healthy llama_swap placement; busy omlx is skipped explicitly.
  - `ensure_check_only_returns_same_winner`: check_only with the same fixture as Task 1 returns the same host.
  - `ensure_single_placement_unavailable_still_409`: one placement whose available() misses the model → 409 (documents untouched Pass 3).
- [ ] **Step 2: Run, watch them fail (first run may be green for the already-present tests — that's expected for the 409 case; the eviction case should fail on current code), fix only if the task's own behavior is broken.**
- [ ] **Step 3: Full suite**

Run: `cargo test --all-targets`
Expected: green.

- [ ] **Step 4: Commit** `test(routing): spread/eviction/check-only coverage`

---

### Task 4: Live verification — both machines carry traffic

**Files:**
- None (manual verification against the live cluster — do NOT commit anything).

- [ ] **Step 1: Build** `cargo build` and confirm `cuttle` works.
- [ ] **Step 2: Run `cuttle route "..."`** against the live cluster (the same prompt shape the screenshot uses, e.g. a coding-tier prompt that hits `qwen4-35b`). Verify the output names `framework` as the host while studio is loaded (the screenshot's "sort of" bug).
- [ ] **Step 3: Open the live dashboard** (`cuttle top --plain` or a short termlens capture) — verify both `framework` and `studio` are shown with traffic now (or the TUI's live traffic showing both hosts). Report the observations back.
- [ ] **Step 4: If anything misbehaves, stop and report to the user instead of shipping.**

---

### Task 5: Release — bump, tag, publish, install

**Files:**
- Modify: `Cargo.toml` version 0.6.0 → 0.7.0 (version)
- Modify: `Cargo.lock` (version)

- [ ] **Step 1: `cargo test --all-targets` and `cargo clippy --all-targets -- -D warnings` — final green before tagging.**
- [ ] **Step 2: Commit** `chore(release): 0.7.0 — spread routing across the cluster`
- [ ] **Step 3: Tag `v0.7.0` and push `main` + tag.**
- [ ] **Step 4: Publish.** Check the existing release workflow (`.github/workflows/release.yml`) before publishing — the repo publishes via `workflow_dispatch` on a tag; follow that (or `cargo publish` if the user prefers a direct publish, per their explicit authorization). Never publish with an unverified, untested tree.
- [ ] **Step 5: Update the install.** After publish, run the release binary (not `--path`/`--git` — the real release) via `cuttle upgrade`/reinstall; verify `cuttle --version` reports `0.7.0` and `cuttle top --plain` works against the live cluster.
- [ ] **Step 6: Report the outcome to the user (commits, tag, published version, install verification).**
