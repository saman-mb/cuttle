# Plan: `cuttle-swarm` skill + issue #40 (sticky session tier routing)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship a `cuttle-swarm` agent skill that orchestrates AGY-style agent swarms across the
models actually loaded in the local cuttle cluster, and fix cuttle issue #40 so auto-routing
classifies the whole conversation (sticky tier) instead of only the last prompt.

**Architecture:** Part A (issue #40) is Rust router work in `src/router/server.rs`: the auto
path builds a bounded transcript from `messages`, keeps a sticky per-conversation tier map, and
applies agentic/context floors before classification. Part B is a skill under `skills/cuttle-swarm/`
(auto-embedded by `rust_embed`, listed by `skill_names()`); role→model binding happens at runtime
from the live cluster, never hardcoded. The two parts are independent and shippable separately.

**Tech Stack:** Rust (axum, tokio, serde_json) for Part A; Markdown + existing `rust_embed`
skill packaging for Part B; `pi-subagents` (external, not modified) as the swarm executor.

**Spec:**
- Issue #40: https://github.com/saman-mb/cuttle/issues/40 (body is the design; copied below).
- Swarm methodology: https://github.com/MICAHFANG/agy-swarm-forge (MIT), read in full 2026-12-07;
  port of its `grill-spec` / `swarm-delivery` / `strict-review` skills.
- Supersedes `~/dev/samans-useful-skills-library/docs/superpowers/plans/2026-12-07-swarm-delivery-skill.md`
  (that plan targets the skills library; this one ships inside cuttle and binds to cluster models).

## Global Constraints

- **Prerequisite:** `integrate/0.7-swarm` has unmerged paths (`src/agent.rs`, `src/cli.rs`,
  `src/nodes.rs`, `src/render.rs`, `src/schema.rs`, `src/controller/runtime.rs`). Resolve the
  merge (owner's call) or execute from a worktree off a clean ref before Task 2. Do not build on
  a conflicted tree.
- No hardcoded model ids anywhere in shipped skill content — roles bind from live cluster state
  (standing repo rule).
- Never work around a cuttle guard (409 busy, memory ceiling). The swarm skill reports refusals.
- Part A: existing `cargo test` stays green; every behavior in the issue's Acceptance list gets a test.
- Decision log format stays one line per route; reason is an appended tag, never a new call site.

## Issue #40 spec (verbatim acceptance, from the issue body)

- Eval case (#20): first turn 'refactor the controller and add tests' → heavy; interrupt;
  'continue' → heavy (sticky).
- 'continue' with no prior turn in this conversation → classified normally.
- A tools-bearing request never routes below normal.
- Restarting the router forgets state (first request reclassifies) — documented.
- Decision log names the reason for every route.

Design (from issue): bounded transcript classification (system + first user + last assistant +
last user, ~2k tokens); sticky tier keyed by hash(system + first user), in-memory, TTL 60 min
refreshed on use, monotonic upward within TTL; stub last-message detection ('continue', 'go on',
'proceed', 'yes', 'ok', 'do it', 'next') reuses the stored tier; agentic floor (`tools` non-empty
or any `tool_calls` in history → ≥ normal, configurable `routing.agentic_floor`); context floor
(~24k tokens → ≥ normal); `x-cuttle-tier` request header honored; decision log records
`tier=heavy (sticky, first set 12:03)` / `(tools floor)` / `(classified)`.

## Review Focus

- Sticky map growth under many conversations → bounded entry count with LRU eviction (issue
  says TTL only; unbounded memory is the likely-bite failure). Pinned in Task 3.
- Transcript with multimodal content parts (images) → classify on text parts only, never panic.
  Pinned in Task 2.
- `x-cuttle-tier` naming a tier that no longer exists in config → ignored, classified normally.
  Pinned in Task 4.
- Sticky tier whose models are all evicted → falls through to existing `pick_model_fit_with_host`
  behavior (no new failure mode). Covered by existing tests; verify in Task 3.
- `cuttle skills install` historically copies only `SKILL.md` — a skill with `references/`
  would install half-installed. Pinned in Task 6.

---

## Part A — issue #40: sticky session tier routing (Rust)

### Task 1: Bounded transcript classifier input

**Files:**
- Modify: `src/router/server.rs` (`classify`, `classify_structured`, `extract_last_user` near :934,
  call sites in `handle_model_request` near :1237)
- Test: `src/router/server.rs` inline `#[cfg(test)]` module (follow existing test location in the crate)

**Interfaces:**
- Consumes: existing `RouterService::classify(&self, prompt: &str) -> (String, f64)`.
- Produces: `pub fn build_classify_context(messages: &[Value]) -> String` — concatenates
  system prompt (truncated), first user turn, last assistant turn, last user turn, capped at
  ~2k tokens (~8k chars); text-only from content parts; empty string when no messages.
  `classify` keeps its signature and now receives this context string.

- [ ] **Step 1: failing tests** — `build_classify_context` with: (a) full conversation returns
  first-user + last-assistant + last-user text in order, system truncated; (b) multimodal
  content arrays yield only text parts; (c) empty/messages-less input returns "". Run
  `cargo test build_classify_context` → FAIL (fn missing).
- [ ] **Step 2: implement `build_classify_context`**; switch `handle_model_request` auto path to
  `let prompt = build_classify_context(msgs)` when messages are present, falling back to
  `extract_last_user` only for prompt-only callers. Keep `classify_structured` snippet cap as-is
  (it already truncates to 1600 chars — raise to fit the 2k-token transcript).
- [ ] **Step 3: `cargo test` green.** Commit: `feat(router): classify on bounded transcript, not last prompt (#40)`

### Task 2: Sticky tier store

**Files:**
- Modify: `src/router/server.rs` (new `StickyTiers` struct in `AppState`/`RouterService`), config for TTL if desired (default 60 min constant is fine)

**Interfaces:**
- Consumes: Task 1's transcript.
- Produces: `StickyTiers { get(&self, key: &str) -> Option<(String, Instant)>, set(&self, key: &str, tier: String), key_for(messages: &[Value]) -> String }`
  — in-memory `Mutex<HashMap<String, (String, Instant)>>`, entries older than 60 min from last
  use are dropped on access, max 1024 entries with LRU eviction. `key_for` = hex sha256 (first
  16 bytes) of system prompt + first user message text (from Task 1's extraction of those parts).

- [ ] **Step 1: failing tests** — set/get roundtrip; TTL expiry (inject an old timestamp); stub
  detection helper `pub fn is_stub_message(s: &str) -> bool` true for
  `continue|go on|proceed|yes|ok|do it|next` (case-insensitive, trimmed, single word or exact
  phrase), false otherwise; LRU eviction at capacity. Run `cargo test sticky` → FAIL.
- [ ] **Step 2: implement** store + helpers; wire into `handle_model_request` auto path:
  compute key; if last user turn `is_stub_message` and key present → reuse tier with reason
  `sticky`; else classify and `set` the key. Within TTL the stored tier is raised but never
  lowered when a reclassify yields a lower tier (monotonic upward).
- [ ] **Step 3: acceptance test from the issue** — sequence through the router's classify entry:
  heavy prompt → tier heavy; then stub 'continue' with same key → heavy with sticky reason.
  `cargo test` green. Commit: `feat(router): sticky session tier with TTL and monotonic upgrade (#40)`

### Task 3: Floors and explicit tier header

**Files:**
- Modify: `src/router/server.rs` (auto path in `handle_model_request`), `src/router/config.rs`
  (parse optional `routing.agentic_floor`, `routing.context_floor_tokens`, `routing.tier_header`)

**Interfaces:**
- Consumes: Tasks 1–2 outputs, existing `tier_order: Vec<String>` for tier comparison.
- Produces: `fn apply_floors(cfg: &RouterConfig, need_tokens: usize, has_tools: bool, tier: String) -> (String, Option<&'static str>)`
  returning the floored tier and a reason tag (`Some("tools floor")` / `Some("context floor")` /
  `None`). `has_tools` = body `tools` array non-empty OR any message with `tool_calls`.
  Header honored before everything: request header named by `routing.tier_header`
  (default `x-cuttle-tier`), value must match a configured tier else ignored.

- [ ] **Step 1: failing tests** — tools request with heuristic 'trivial' → normal; 30k-token
  transcript → ≥ normal; header `x-cuttle-tier: heavy` → heavy regardless; header naming an
  unknown tier → ignored; floor never lowers a sticky tier. Run → FAIL.
- [ ] **Step 2: implement; order of precedence:** header > sticky > classified, then floors
  applied to whatever tier results (floors only raise). Config keys optional; defaults:
  agentic floor `normal`, context floor `24000` tokens.
- [ ] **Step 3: `cargo test` green** including all five issue acceptance bullets as named tests.
  Commit: `feat(router): agentic + context floors and explicit tier header (#40)`

### Task 4: Decision-log reasons

**Files:**
- Modify: `src/router/server.rs` (`log_decision` at :769, call site at :1243)

**Interfaces:**
- Consumes: reason tag threaded from Tasks 2–3.
- Produces: `log_decision(..., reason: Option<&str>)` appends ` (reason)` to the logged tier,
  e.g. `tier=heavy (sticky, first set 12:03)`, `tier=normal (tools floor)`,
  `tier=heavy (classified)`. Sticky reason includes the first-set time HH:MM.

- [ ] **Step 1: failing test** — logged line contains the reason tag for sticky/floors/classified paths.
- [ ] **Step 2: implement; every auto-route call site passes its reason** (no call may log without one).
- [ ] **Step 3: `cargo test` green; `cuttle route --prompt "continue"` smoke check against a
  restarted router shows `(classified)`.** Commit: `feat(router): decision log names the routing reason (#40)`

---

## Part B — `cuttle-swarm` skill

### Task 5: Skill content

**Files:**
- Create: `skills/cuttle-swarm/SKILL.md`
- Create: `skills/cuttle-swarm/references/grill-spec.md`
- Create: `skills/cuttle-swarm/references/strict-review.md`
- Create: `skills/cuttle-swarm/references/worker-briefs.md`

**Interfaces:**
- Consumes: live cluster via `cuttle model list`, `cuttle status --json`, gateway
  `GET /v1/models`; `pi-subagents` tool (`workflow: "parallel"`, per-child `model`).
- Produces: skill dir auto-listed by `skill_names()` (rust_embed globs `skills/`), installed by
  `cuttle skills install`.

- [ ] **Step 1: SKILL.md** — frontmatter `name: cuttle-swarm`, pushy description (trigger on
  "/swarm", "swarm this", "run a swarm", multi-file feature delivery, "use the cluster models").
  Body: 4-phase pipeline (grill-spec contract lock → parallel author fanout → single bounded
  integration run + cross-family strict review @90/100 with 2-round fuse + Attack-the-Premise →
  PITFALLS/wiki writeback + merge report); coordinator rules (never writes implementation code);
  **cluster binding section**: run `cuttle model list` + `cuttle status --json` at swarm start,
  bind roles — `scout`/`wiki` → smallest loaded model; `author-<slice>`/`author-<core>` →
  strongest available local coder(s), spread across distinct backends/hosts when several exist
  (load-balance, never stack two authors on one GPU); `reviewer` → a model from a **different
  family** than the authors (family inferred from model id prefixes: glm/qwen/inkling/muse/…),
  cloud fallback only if no local cross-family model is loaded, offered not forced. Optional
  override file `~/.cuttle/swarm-roles.json` (`{"scout": "...", "reviewer": "...", "families": {"glm": [...]}}`)
  — when present it wins. Pre-dispatch preflight: models are on-demand; the gateway's
  `guard_explicit`/ensure path already loads named models with `wait_ms`, so the skill names
  models and lets the router load them; 409/context refusals are reported, never worked around.
  Requires `pi-subagents`; other harnesses get the manual-checklist note. ≤500 lines.
- [ ] **Step 2: references** — port from agy-swarm-forge (MIT), harness-neutral wording, English:
  `grill-spec.md` (fact-first interrogation, 30–60-line acceptance contract, four-state UX),
  `worker-briefs.md` (6-field JOB/INPUT & OWNED FILES/REUSE & NEVER/DONE WELL/HANDOFF/ESCALATE IF
  template, disjoint file ownership, ≤30s local-test rule), `strict-review.md` (100-pt rubric,
  `[Blocker]/[Major]/[Nit]` with exact file:line, verdict
  `<PASS|CHANGES_REQUESTED|ESCALATE> [round/2] score: XX/100`, 2-round fuse, Attack-the-Premise).
- [ ] **Step 3: verify** — no literal model ids in any file
  (`grep -rniE "qwen|glm|inkling|muse|gpt|claude|gemini" skills/cuttle-swarm/` returns only
  family-pattern examples in the override schema, which the check lists explicitly); SKILL.md
  frontmatter parses (`name` + `description` present).
- [ ] **Step 4: commit** — `feat(skills): cuttle-swarm — cluster-bound agent swarm orchestration`

### Task 6: Recursive skill install + embed test

**Files:**
- Modify: `src/skills.rs` (`install_skills` at :67 — walk the embedded dir recursively, not just `SKILL.md`), `src/assets.rs` test module

**Interfaces:**
- Consumes: `SkillsAssets::iter()` (already yields every embedded file).
- Produces: `install_skills(dest)` writes the full skill tree (`SKILL.md` + `references/*`) preserving relative paths; return value unchanged (`Vec<String>` of skill names).

- [ ] **Step 1: failing test** — in `src/assets.rs`/`skills.rs` tests: after building a fake
  asset list is impractical, so instead test at the fs level: create temp dir, run
  `install_skills`, assert `skills/cuttle-swarm/references/strict-review.md` exists on disk
  (requires Task 5 committed). Also assert `SkillsAssets::get("cuttle-swarm/SKILL.md").is_some()`
  next to the existing `cuttle-setup` assertion. Run `cargo test skills` → FAIL.
- [ ] **Step 2: implement recursive copy** from embedded assets; keep tilde expansion and
  overwrite behavior.
- [ ] **Step 3: `cargo test` green; `cuttle skills list` shows `cuttle-swarm`;
  `cuttle skills install --dest /tmp/skilltest` produces the references file.** Commit:
  `feat(skills): install full skill trees, not just SKILL.md`

---

## Execution order

1. Prerequisite: clean tree (merge resolution or worktree) — **owner decision**.
2. Part A Tasks 1→4 (independent of Part B; shippable alone; closes #40).
3. Part B Tasks 5→6 (needs Task 6's test to reference the committed skill dir).

## Self-review

- Spec coverage: all five issue-#40 acceptance bullets are named tests in Tasks 1–4; AGY
  methodology fidelity items (contract, briefs, rubric, fuse, wiki writeback, cross-family
  review, cluster efficiency) map to Task 5; embed/install plumbing to Task 6.
- Consistency: `build_classify_context`, `StickyTiers`, `is_stub_message`, `apply_floors`,
  `log_decision` signatures pinned once each; reason tag is one `Option<&str>` threaded through.
- Proportion: bodies omitted where signatures/tests determine the code; the skill content task
  points at the AGY source files instead of transcribing them.