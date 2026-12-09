# Worker Onboarding Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make a clean machine join a cuttle cluster in one command, make `cuttle top` show the fleet from an enrolled worker, and align the bootstrap, skill, prompt, and docs.

**Architecture:** `cuttle join` finishes enrollment by installing and liveness-checking the agent service; the console resolves the coordinator from enrollment; the controller `/state` carries `local_only` and `decisioning` so workers render fleet truth without router access; a checksum-verified shell installer provides the one-line bootstrap.

**Tech Stack:** Rust (clap, serde_json, rust-embed), POSIX sh, GitHub Actions.

**Spec:** `docs/superpowers/specs/2026-12-09-worker-onboarding-design.md`

## Global Constraints

- No root; launchd/systemd **user** service.
- Skills are embedded at build time from `skills/`; update the source file.
- Release assets: `cuttle-<version>-<target>.tar.gz` + `SHA256SUMS`; add `install.sh`.
- Every command idempotent; config writes validate and back up first.
- `cargo test --all-targets` and `cargo clippy --all-targets -- -D warnings` clean.
- Worktree: `.worktrees/worker-onboarding`, branch `feat/worker-onboarding`.

## Review Focus

- A worker whose coordinator is unreachable must not render an empty cluster; it must abort with the coordinator URL and a next step.
- Non-default controller ports in `--coordinator` URLs must be honored.
- `join` must not report success before the agent answers `/healthz`.
- Headless Linux (`systemctl --user` unavailable) must get the linger/login remediation, not a silent success.
- Bootstrap over SSH must still work when the service manager cannot start the agent.

---

### Task 1: Console target resolution and worker mode

**Files:**
- Modify: `src/tui/app.rs`, `src/tui/state.rs`
- Test: `src/tui/app.rs` (inline tests)

**Interfaces:**
- Produces: `pub struct ConsoleTarget { host: String, controller_port: u16, router_port: u16, cluster_path: Option<PathBuf>, cluster_name: String, worker: bool, coordinator_label: Option<String> }`
- Produces: `pub fn resolve_console_target(coordinator: Option<&str>) -> Result<ConsoleTarget, String>`
- Produces: `pub fn resolve_console_target_with(coordinator: Option<&str>, cluster: Option<PathBuf>, enrollment: Option<NodeEnrollment>) -> Result<ConsoleTarget, String>` (pure, testable)
- Produces: `pub fn parse_coordinator_endpoint(url: &str) -> (String, Option<u16>)`

- [ ] **Step 1: Write failing tests** for: explicit URL port honored; enrolled worker without cluster file; local cluster preserved; neither → actionable error.
- [ ] **Step 2: Run `cargo test --lib tui::app::tests::console` → FAIL.**
- [ ] **Step 3: Implement the resolver.** Priority: explicit coordinator → enrollment → local cluster → error. Worker label `worker <node> → <host>:<port>`. Remove the `PathBuf::from("cluster.yaml")` fallback.
- [ ] **Step 4: Wire `run_top_with_options` and `print_plain`.** Resolve before the alternate screen; preflight `/state` for worker mode; on failure print `coordinator unreachable at <url> — check cuttle netcheck` and return 1. Worker mode skips router `/healthz`.
- [ ] **Step 5: Worker action matrix.** Keep load/unload/force-unload/sweep/unload-all/probe. For bench, route test, gateway, dashboard, local toggle, reload, discover, author: show `not available from a worker (run on the coordinator)`. Add the worker notice to live traffic and footer.
- [ ] **Step 6: Header** shows `worker <node> → <host>:<port>` when worker; unchanged locally.
- [ ] **Step 7: `cargo test`; commit.**

### Task 2: Controller state fleet truth

**Files:**
- Modify: `src/controller/runtime.rs`, `src/tui/state.rs`

- [ ] **Step 1: Add `local_only` and `decisioning` to the `/state` JSON** (`up` when `decisioning.model` and `base_url` are non-empty, else `heuristic`).
- [ ] **Step 2: `summarize`** prefers controller `local_only`/`decisioning` when router health is absent.
- [ ] **Step 3: Test** the summarize fallback; `cargo test`; commit.

### Task 3: `join` finishes the machine

**Files:**
- Modify: `src/cli.rs`, `src/agent.rs`

**Interfaces:**
- `Join { ..., no_service: bool }`
- `install_agent_service_with_ctl` returns `Err` when the service manager start fails (macOS bootstrap; Linux `systemctl --user enable --now`), with remediation text.

- [ ] **Step 1: Harden service install** to propagate failures; message includes `loginctl enable-linger $USER` (Linux) or console-login hint (macOS).
- [ ] **Step 2: `cmd_join`: drop the dial-back guard after enrollment, install the service unless `--no-service`, poll `http://127.0.0.1:<agent_port>/healthz` for up to 5s.**
- [ ] **Step 3: On success print `worker ready — agent service installed and running` + `see the fleet: cuttle top`. On failure keep enrollment, print enrollment saved + recovery, exit 1.**
- [ ] **Step 4: `node add` output adds the bootstrap line and says the service installs automatically.**
- [ ] **Step 5: `cargo test`; commit.**

### Task 4: Bootstrap installer and release wiring

**Files:**
- Create: `scripts/install.sh`
- Modify: `.github/workflows/release.yml`, `.github/workflows/ci.yml`

- [ ] **Step 1: Write the POSIX installer**: OS/arch → asset, checksum verify, install to `~/.local/bin` (`--dest`), `--version`, `--code`/`CUTTLE_CODE`, `--coordinator`, `--no-litellm`; worker path joins; coordinator path installs litellm via `uv` and prints `up --init`; PATH hint; absolute binary path.
- [ ] **Step 2: Upload `scripts/install.sh` as a release asset** in the checksums job; add `sh -n` + shellcheck to CI.
- [ ] **Step 3: `sh -n` passes; commit.**

### Task 5: Skill, prompt, docs

**Files:**
- Modify: `skills/cuttle-setup/SKILL.md`, `src/skills.rs`, `README.md`, `docs/install.md`, `docs/quickstart.md`

- [ ] **Step 1: Skill** walks install → coordinator → `join` (service automatic) → harness → verify from a worker with `cuttle top`; add bootstrap line; state that a joined node is never left without the agent.
- [ ] **Step 2: `INSTALL_PROMPT`** adds `cuttle skills install` + read the setup skill, bootstrap option, join-only worker step, and worker `top` verification.
- [ ] **Step 3: README/install/quickstart** put the agent-driven path first, drop the manual service command, document the bootstrap and flags.
- [ ] **Step 4: commit.**

### Task 6: Release and live acceptance

- [ ] **Step 1:** bump `Cargo.toml` to `0.8.9`, `cargo test --all-targets`, `cargo clippy --all-targets -- -D warnings`.
- [ ] **Step 2:** merge `feat/worker-onboarding` into `main` (ff), push, tag `v0.8.9`, publish the GitHub release; wait for the release workflow and verify assets include `install.sh`.
- [ ] **Step 3:** upgrade framework with `cuttle upgrade`; enroll it from studio (`node add` + `join`); verify from a config-less dir: `cuttle top --plain` shows the fleet; `cuttle top` interactive renders models.
- [ ] **Step 4:** verify the loud failure with a temp `HOME` (no enrollment, no cluster) and the bootstrap installer into a temp `--dest` (checksum + binary).
- [ ] **Step 5:** verify local `cuttle top` on studio is unchanged; report.
