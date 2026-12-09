# Clean-state worker onboarding — design

Date: 2026-12-09
Status: proposed (awaiting approval)

## Intent

A new cluster should be simple to stand up from clean machines. On the
coordinator that means one bootstrap action; on every worker, one action that
leaves the machine fully enrolled and visible in the cluster. Today a worker
is left half-wired: `cuttle join` stores enrollment but does not install or
start the agent service, and `cuttle top` on that worker ignores the
enrollment and renders an empty, fake cluster instead of the fleet.

The evidence from the current setup: framework had cuttle 0.8.8 installed,
was never enrolled, and `cuttle top` showed `0/0 serving`, `Backends (0)`,
`Models (0)`, `decisioning: heuristic` — with no hint that the machine was not
part of any cluster. The user reasonably read that as a broken product.

This change makes the worker path one command (or one bootstrap line), makes
the console enrollment-aware, and makes the setup skill, install prompt,
install docs and README describe and drive that same flow. The agent-driven
install must do everything a human would: install, join, install the service,
and verify — without a second manual command.

## Goals

- A fresh machine with the `cuttle` binary joins with **one command**
  (`cuttle join <CODE>`) and ends with the agent service installed and running.
- A fresh machine with **no cuttle** can be bootstrapped with one line, and
  that line joins the cluster too.
- `cuttle top` and `cuttle top --plain` on an enrolled worker show the live
  fleet with **no `--coordinator` flag and no local `cluster.yaml`**.
- Starting `cuttle top` where the machine is neither enrolled nor a cluster
  directory fails loudly with the exact next command — never a blank dashboard.
- `cuttle node add` prints the copy-paste worker command, including the
  bootstrap form when cuttle is absent.
- `skills/cuttle-setup/SKILL.md`, `cuttle install-prompt`, `README.md`,
  `docs/install.md`, and `docs/quickstart.md` all describe the same one-command
  flow, and the skill instructs the agent to complete all of it (install,
  join, service, verify) without asking the user to run manual steps.
- Existing behavior on the coordinator is preserved; existing enrolled workers
  start working with the new console without re-joining.

## Non-goals

- Zero-input enrollment (no pairing code) and coordinator-side approval UI.
  The pairing code and its trust model stay.
- Exposing the router (4000) or controller lifecycle endpoints beyond what is
  already reachable. Workers read via the controller only.
- Remote authoring from a worker (editing the coordinator's `cluster.yaml`).
- Installing inference engines automatically.
- Installing Litellm on workers.
- Windows support.

## Anti-goals

- A console that renders a fabricated empty cluster when it has no data.
- A `join` that returns success while the node is not live.
- A shell installer without checksum verification, or one that requires root.
- Drift between README, install docs, the setup skill, and the install prompt.

## Constraints

- Rust single binary; no root; launchd/systemd **user** service.
- Skills are embedded at build time from `skills/` (`src/assets.rs`,
  `src/skills.rs`). The setup skill must be updated in the same change.
- Release assets are named `cuttle-<version>-<target>.tar.gz` plus
  `SHA256SUMS`, built by `.github/workflows/release.yml`.
- Commands must be idempotent and safe to re-run.
- Repo rules: work in a worktree, `cargo test --all-targets` and
  `cargo clippy --all-targets -- -D warnings` clean, scoped diffs.

## Approaches considered

**A — Harden the pairing flow (chosen).** Keep `cuttle node add` / `cuttle
join`; make `join` finish the machine (agent service), make the console resolve
the coordinator from enrollment, add a checksum-verified bootstrap that joins,
and align skill/docs/prompt. Small blast radius, preserves the trust model,
uses machinery that already exists (discovery, enrollment, status remote).

**B — Zero-touch enrollment.** A fresh node discovers the coordinator and
requests approval; no code transfer. Best possible UX but needs a new trust
and approval model, replay protection, and a multi-cluster story. Rejected for
this change; revisit if one-command-per-worker is still too much.

**C — Documentation-only bootstrap.** Ship a one-line installer and better
docs without changing `join`/`top`. Rejected: the console would still show a
blank cluster on a worker, which is the failure this change exists to remove.

## Design

### 1. `cuttle join` finishes the machine

In `src/cli.rs` (`cmd_join`), after enrollment is saved successfully:

1. Call `install_agent_service(None, None, None)` (it resolves token/host/port
   from the freshly written `~/.cuttle/agent/node.json`).
2. On success, print:
   ```
   worker ready — agent service installed and running
   see the fleet from this machine:  cuttle top
   ```
3. On failure, keep the enrollment (it is valid), print the error plus
   `run: cuttle agent service install` and exit non-zero — a silent success
   here is what produced the half-wired node.
4. Add `--no-service` to `cuttle join` for callers that only want enrollment;
   the skill/documentation mention it only as an escape hatch.

Discovery, token validation, dial-back probing and slice saving are unchanged.
Re-running `join` remains safe; the service install is idempotent.

### 2. Console resolves enrollment

Add one resolution helper used by both the interactive console and
`--plain` (in `src/tui/app.rs`, or a small module it shares with `status`):

Priority:
1. `--coordinator <url>` — explicit, current behavior.
2. Enrolled worker (`load_enrollment_for_status()`), no local cluster needed:
   - host and controller port from `node.json` `coordinator_url`
     (`join` stores the advertised URL with the controller port);
   - router port is irrelevant in worker mode (the router stays loopback);
   - cluster label becomes `worker <node> → <coordinator host>`.
3. A resolvable local `cluster.yaml` — current local behavior, including ports
   and cluster name.
4. None of the above — return an actionable error **before** entering the
   alternate screen:
   ```
   this machine is not part of a cluster.
   run `cuttle join <code>` with a code from `cuttle node add` on the coordinator,
   or `cuttle up --init` to start a cluster here.
   ```

`print_plain` uses the same resolution. It no longer errors when a coordinator
is explicitly given and no `cluster.yaml` exists; it uses the coordinator URL
and default ports. The empty-fallback path (`PathBuf::from("cluster.yaml")`,
`cluster_name = "cluster"`) is removed.

### 3. Worker console fidelity without new network exposure

The supervisor router binds `127.0.0.1`, so a worker cannot read the
coordinator's `/healthz` or `/telemetry`. Do not expose it. Instead:

- Add `local_only` and `decisioning` (the router-style string: `up` when a
  decision model is configured, else `heuristic`) to the controller `/state`
  payload (`src/controller/runtime.rs`). These are config-derived; no probes.
- In worker mode, the TUI builds its summary from the controller state only:
  backends, models, local-only, decisioning. It does not poll router health.
- Header shows the role explicitly, e.g.
  `cuttle · worker framework → 10.0.0.30:8099 · ready` on the left and the
  usual right-hand counters; the local mode keeps today's header.
- Live traffic / route-test / bench panes display
  `worker view — traffic and routing live on the coordinator` instead of an
  idle-looking empty state. Load, unload, sweep and probe keep working (they
  are controller calls). Authoring keys explain they need the coordinator's
  `cluster.yaml`.
- Action results and errors continue to come from the controller.

This gives child nodes the cluster view the user expects without widening the
attack surface or changing daemon binding.

### 4. Bootstrap installer

Add `scripts/install.sh` (POSIX `sh`, no root, no `jq`):

```
curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh \
  | sh -s -- --code XXXX-XXXX
```

Behavior:
- Detect Darwin/Linux and aarch64/x86_64; map to the existing release asset
  names.
- Download the archive and `SHA256SUMS` from the same release, verify with
  `shasum -a 256` or `sha256sum`, extract, install `cuttle` to
  `~/.local/bin` (overridable with `--dest`), never via `sudo`.
- Print an export line when the destination is not on `PATH`, and call the
  installed binary by absolute path so the rest of the script works
  immediately.
- `--code <CODE>` (or `CUTTLE_CODE` env): after install, run
  `cuttle join <CODE>` — the service install is automatic per section 1.
- No code: treat as the coordinator bootstrap, install Litellm with
  `uv tool install 'litellm[proxy]'` when `uv` is present (skip with
  `--no-litellm`; otherwise print the exact command), then print
  `cuttle up --init` as the next step.
- `--version vX.Y.Z` pins a release; default is `latest`.
- Failures exit non-zero with a single actionable line.

Release workflow: upload `scripts/install.sh` to the release as `install.sh`
so `releases/latest/download/install.sh` is stable. Add `sh -n` (and
`shellcheck` when available) to CI.

### 5. `cuttle node add` output

Keep the pairing code and TTL; print the two worker forms:

```
on the new machine:
  cuttle join XXXX-XXXX
no cuttle yet? one line:
  curl -fsSL https://github.com/saman-mb/cuttle/releases/latest/download/install.sh | sh -s -- --code XXXX-XXXX
the agent service installs automatically; then `cuttle top` shows the fleet.
```

The `--json` payload is unchanged.

### 6. Skill, prompt, README, docs

All five must tell the same story.

**`skills/cuttle-setup/SKILL.md`** (embedded; update the source file):
- Flow: bootstrap install → `cuttle up --init` on the coordinator →
  `cuttle node add` → `cuttle join <code>` on each worker (agent service
  automatic) → `cuttle harness install` → verify with `cuttle top`/`status`
  from a worker.
- State explicitly: never leave a machine joined without its agent service;
  `join` installs it, and `cuttle agent service install` is only for
  `--no-service` or recovery.
- Add the bootstrap one-liner as the first install option.
- Verification includes running `cuttle top` on a worker and seeing the fleet
  (not zero rows) before reporting success.

**`INSTALL_PROMPT`** (`src/skills.rs`):
- Step 1: install the bundled skills (`cuttle skills install`) and read
  `cuttle-setup`.
- Install step offers bootstrap or cargo.
- Worker step becomes `cuttle join` only; say the service is automatic.
- Add "run `cuttle top` on the worker and confirm the fleet is visible" to
  verification.

**README.md**:
- The "Sixty seconds" section drops `cuttle agent service install`.
- Add a short "Let an agent set it up" paragraph before the manual quickstart:
  `cuttle skills install`, then hand the agent `cuttle install-prompt`.
- The "Agent skills" section names the setup skill as the recommended install
  path for agent-driven setups.

**docs/install.md**:
- New "One-line install" section at the top, with the worker and coordinator
  forms, checksum note, and `--version`/`--dest`/`--no-litellm` flags.
- Rewrite "Add another machine" to the one-command flow; remove the second
  manual service command.
- "Agent skills and the install prompt" gains: "the setup skill is the
  supported way to let an agent install, join, and verify the cluster."

**docs/quickstart.md**: same worker flow and bootstrap line; no
`agent service install` in the happy path.

### 7. Tests

- Unit tests for console resolution: explicit coordinator; enrolled worker
  without cluster.yaml; local cluster; nothing → error message.
- Controller `/state` includes `local_only` and `decisioning`.
- TUI summarize uses controller-provided fields in worker mode.
- `print_plain` with a coordinator and no cluster file succeeds.
- `sh -n scripts/install.sh`; a dry-run path that prints actions without
  network if that is cheap.
- `cargo test --all-targets` and `cargo clippy --all-targets -- -D warnings`.
- Manual acceptance on the real cluster:
  1. fresh `~/.cuttle` worker → bootstrap one-liner → `cuttle top` shows the
     fleet;
  2. existing enrolled worker → `cuttle top` works after upgrade, no re-join;
  3. non-enrolled, non-cluster directory → `cuttle top` prints the actionable
     error;
  4. coordinator workflows (`up --init`, `node add`, local `top`) unchanged.

## Decisions from the builder check

1. **`join` success means live.** After the pairing exchange, drop the
   dial-back guard (it owns the agent port), install the service, then poll
   `127.0.0.1:<agent_port>/healthz` for up to 5 seconds. Print `worker ready`
   only when it answers. `install_agent_service` propagates service-manager
   failures instead of warning and returning `Ok(0)`.
2. **Unreachable coordinator is loud.** In worker mode, `/state` is fetched
   before the alternate screen; on failure print `coordinator unreachable at
   <url> — run cuttle netcheck` and exit 1. `--plain` does the same. Local
   behavior (controller down) is unchanged.
3. **Worker action matrix.** Available: load, unload, force-unload, sweep,
   unload-all, probe. Not available: bench, route test, gateway, dashboard,
   local-only toggle, reload, discover, author — each shows `not available
   from a worker (run on the coordinator)`. Live traffic shows the worker
   notice; no 75-second router hangs.
4. **Bootstrap forwards `--coordinator`.** `install.sh` accepts it and passes
   it to `join`; `node add` keeps printing the URL fallback.
5. **URL ports are authoritative.** The console target parser honors an
   explicit port in `--coordinator`/`node.json` URLs and falls back to 8099
   only when absent.
6. **Headless is best-effort with remediation.** Service install failure
   exits non-zero with `loginctl enable-linger $USER` (Linux) or console-login
   guidance (macOS), unless `--no-service`. The skill documents the
   remediation; headless is not a silent unsupported path.

## What is left to the builder

- Exact error/output wording.
- Whether the `worker → coordinator` header uses the node name or the short
  hostname when `node.json` has a custom name (use the enrolled node name).
- Version bump and release timing; not part of the code design.
- Whether the "worker view" notice lives in the live-traffic pane, the
  inspector, or both (live-traffic footer plus palette gate).
