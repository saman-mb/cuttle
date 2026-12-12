# Download Manager — Design

**Date:** 2026-12-08
**Status:** Draft for approval
**Related:** #47 (remote downloads), #56 (node bootstrap), `src/model_get.rs`, `src/tui/browser.rs`

## Intent

Today a model download exists only inside the process that started it. `cuttle model get` streams progress to stderr; the TUI's `f`/`H` browser streams progress into a modal. Neither knows about the other, nothing can be paused or cancelled, and closing the modal loses all visibility while the transfer keeps running. If the TUI exits, the job is orphaned; if the CLI is detached, the TUI shows nothing.

The fix is to make **downloads a cluster-level concept owned by the controller**, with the TUI, CLI, and dashboard as clients. One registry, one state machine, one set of controls — pause, resume, cancel, retry — that survive any client exiting.

This is also the substrate the remote-placement work (#47 / #56) needs: a job has to exist independently of the terminal that created it before it can be handed to a worker agent.

## Goals

- A job registry that outlives the TUI, the CLI, and a controller restart.
- TUI Downloads panel: live list, per-job progress, pause / resume / cancel / retry.
- `cuttle model get` keeps its current UX but enqueues on the controller instead of downloading in-process.
- Resume after pause, cancel, crash, or reboot using the existing `Range` + `.part` support — no new downloader.
- One active transfer per host by default; queue the rest.
- Fail closed when the target host is remote (until #56 lands).

## Non-goals

- Multi-host parallel transfers, bandwidth throttling, scheduled download windows.
- Torrent or non-HTTP sources.
- Migrating the file layout of `~/.cuttle/models`.
- Remote (agent-mediated) downloads — designed for, shipped in #56.

## Anti-goals

- Blocking the controller's async runtime on disk I/O or hashing.
- Holding the `cluster.yaml` write lock during a transfer.
- Deleting a user's downloaded model when they cancel a job.
- Writing progress to disk on every chunk.

## Constraints (existing code)

- `src/model_get.rs::download_hf_files` already implements `Range` resume, `.part` files, streaming SHA-256, and emits `DownloadProgress` via `mpsc::UnboundedSender`. It must be reused, not rewritten.
- Progress is emitted as `DownloadProgress { downloaded_bytes, total_bytes, bytes_per_sec, status, phase_step }`.
- The controller (`src/controller/server.rs`) is an axum app on port 8099 with no auth — LAN-trusted today.
- The TUI polls cluster state on a 2 s tick (`app.rs:3939`) and telemetry on 250 ms. Downloads ride the 2 s tick; no new event transport needed for v1.
- `execute_install_plan` (`browser.rs:1592`) currently does plan rebuild → download → place → apply → verify inside the TUI process. That sequence becomes a controller job with the same steps.
- There is no cancellation primitive anywhere today; jobs need one.

## Approaches considered

**A. TUI-local job list.** Track the spawned installs in `AppState`, add a tab, abort via `tokio::AbortHandle`. Smallest diff, but state dies with the TUI, the CLI stays invisible, pause is impossible (abort ≠ pause — it drops the connection without a clean `.part` handoff), and it cannot support remote placement later.

**B. Controller-owned registry (chosen).** Jobs live in the controller; TUI/CLI/dashboard are clients over HTTP. Survives client exit and controller restart, gives one ownership point for cancellation, and is the only option that composes with agent-mediated downloads.

**C. Filesystem-derived view.** Scan `~/.cuttle/models` for `.part` files and infer state. No new state to corrupt, but cannot cancel, cannot distinguish paused from stalled, and lies the moment files verify or placement fails.

B was chosen explicitly. A remains a fallback if the controller turns out not to be a safe owner; C is rejected.

## Design

### Ownership

The controller owns `DownloadManager`: a map of `JobId → Job`, plus a queue, plus per-host concurrency slots. Nothing else mutates job state. The TUI and CLI are pure clients; the dashboard mirrors the same endpoints.

### Job model

```
JobId            short uuid (8 chars)
model_name       logical name in cluster.yaml
model_id         HF repo / ollama tag
quant            resolved quant
target_host      cluster host name
engine           resolved engine
source_kind      hf | ollama
files            [{ path, size_bytes, sha256 }]
total_bytes      sum of file sizes
downloaded_bytes
bytes_per_sec    EMA over a ~5 s window
eta_seconds
phase            preparing | queued | downloading | verifying | placing | applying | ready | paused | interrupted | cancelled | failed
status_text      human line (mirrors existing DownloadProgress.status)
dest_dir
error            Option<String>
created_at / updated_at / finished_at
attempts         retry counter
```

`phase` is the durable state; `status_text` is cosmetic.

### State machine

```
queued ──dequeue──▶ downloading ──▶ verifying ──▶ placing ──▶ applying ──▶ ready
   ▲                  │  │             │             │            │
   │                  │  └─pause──────▶ paused ──resume──────────┘
   │                  ├──cancel──────▶ cancelled
   │                  └──error───────▶ failed ──retry──▶ queued
   └──────────────────────────────────────────────────────────────
```

Legal transitions are enforced in one function; illegal transitions return `409` with the current phase. `paused` is only reachable from `downloading`, `verifying`, or `queued` (a queued job pauses without starting).

### Pause, resume, cancel

- **Pause** sets the job's `CancellationToken`, which the download loop observes per chunk. On trigger it stops reading, flushes the current `.part`, and marks `paused`. Partial bytes remain on disk.
- **Resume** re-enters `queued`; dequeue rebuilds the plan from the persisted manifest and calls `download_hf_files`, which resumes each file from `.part` length via `Range`. Files already complete and checksum-valid are skipped by the existing code path.
- **Cancel** stops the same way, deletes `.part` files, and marks `cancelled`. It never deletes already-verified files unless `--purge` is passed; the job keeps the list of files it created so a later prune is possible.
- **Retry** re-queues a `failed` job, keeping the retry counter and the `.part` files (a checksum mismatch deletes only the offending file).

All four are synchronous state transitions in the registry; only the download loop is async. No request blocks on the transfer.

### Controller API

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/downloads` | List all jobs (newest first) |
| `POST` | `/downloads` | Enqueue `{ repo, quant, name, host, engine, context }` |
| `GET` | `/downloads/{id}` | One job |
| `POST` | `/downloads/{id}/pause` | Pause |
| `POST` | `/downloads/{id}/resume` | Resume |
| `POST` | `/downloads/{id}/cancel` | Cancel (`?purge=true` deletes verified files) |
| `POST` | `/downloads/{id}/retry` | Retry failed |

Enqueue validates the plan (`build_install_plan`) before accepting; a plan that cannot fit the host is rejected with `422` and the same message `model get` prints today. Duplicate `(model_id, quant, target_host)` while a job is live returns the existing job id with `200` instead of creating a second job.

### Persistence

`~/.cuttle/downloads.json`, written atomically (temp + rename) on every phase transition, on enqueue/cancel/pause, and at most every 30 s for in-flight progress. Progress counters are advisory: on restart, `.part` sizes are the truth and are reconciled before the first progress emit.

On controller start: load the manifest; any job in `downloading`/`verifying` becomes `interrupted` → automatically `queued` if `downloads.resume_on_boot` (default true), otherwise left `paused` for the user to resume.

### Concurrency and ordering

- Default `downloads.max_concurrent = 1` per host, global queue FIFO.
- Free-space check at enqueue (warn/refuse) and again at dequeue (refuse → `failed` with a clear reason, `.part` kept).
- A job that would exceed the host memory ceiling is rejected at enqueue by the existing preflight, not during the transfer.

### Clients

**TUI.** New `DrawerTab::Downloads` (key `5`; the `d` drawer cycles tabs). Rows: name, phase glyph, `%`, downloaded/total, rate, ETA, target host. Keys: `p` pause, `P` resume, `c` cancel (confirm), `C` cancel+purge (confirm), `r` retry, `Enter` detail, `Esc` close. The browser modal (`f`/`H`) enqueues and then shows the job id with a hint to open the Downloads tab, instead of owning progress. Footer hint updated.

**CLI.** `cuttle model get` POSTs the plan, then polls `GET /downloads/{id}` at 500 ms and renders the same bar it renders today; Ctrl-C stops *watching* and prints the job id + `cuttle downloads attach <id>`. New: `cuttle downloads ls`, `cuttle downloads pause|resume|cancel|retry <id>`, `cuttle downloads attach <id>`. If the controller is unreachable, `model get` falls back to the current in-process path with an explicit warning (this is the only dual code path, and it exits once the controller is guaranteed).

**Dashboard.** `GET /api/downloads` plus the same control endpoints proxied; a Downloads section in the existing UI.

### Remote hosts (deliberate fail-closed)

A job whose `target_host` is not the coordinator fails at enqueue:

> target host 'framework' is remote; weights cannot be downloaded from the coordinator. Run `cuttle model get` on framework, or wait for agent-mediated downloads (#56).

This replaces the current silent "downloads locally, writes a placement that cannot resolve" behaviour. When #56's `POST /models/download` agent endpoint lands, the manager hands the job to the agent instead of failing.

## Edge cases to handle

**Transfer**

1. Disk fills mid-transfer → abort that file, mark `failed`, keep `.part`, report exact shortfall.
2. HF 429 / 5xx → bounded exponential backoff (3 attempts per file), then `failed`; job stays retryable.
3. Checksum mismatch → delete that file's `.part`, one automatic retry, then `failed` naming the file.
4. Server ignores `Range` (fresh 200 instead of 206) → truncate `.part`, restart that file, log once.
5. Zero-byte or unknown-size files → no ETA, no percent for that file; do not divide by zero.
6. Split shards partially present → each shard resumes independently; job completes only when all verify.
7. Cancel during hashing → hash loop checks the token every chunk, aborts cleanly.
8. Pause with <1 s remaining on a file → may complete that file then pause; do not re-download it.
9. Renamed or deleted upstream file between pause and resume → `failed` with the specific shard, not a generic error.

**State**

10. Controller restart mid-transfer → `interrupted` → resume from `.part`; never mark `ready` without verification.
11. Two clients enqueue the same model → dedupe by `(model_id, quant, host)`.
12. Pause on a `queued` job must not start it.
13. Cancel a `ready` job → removes the job record, keeps files (explicit `--purge` otherwise).
14. Retry after a plan changed (host ceiling lowered) → re-run preflight, not the stale plan.
15. Clock skew / DST → durations only; no wall-clock ETAs persisted.
16. Manifest corrupted or partially written → ignore, start empty, log; never crash the controller.

**Placement**

17. Download succeeds, placement fails (engine down, invalid config) → `failed` at `placing`/`applying` with the files left in place and a clear "weights verified, placement failed" message; retry re-runs placement only.
18. Model already on disk and verified → skip transfer, go straight to `placing`.
19. `cluster.yaml` locked by another writer → retry with backoff, then `failed`; never overwrite.
20. Remote target → fail closed (above).

**Resource / runtime**

21. Many queued jobs → bounded queue (e.g. 32) with `429` beyond it.
22. Progress emits must not grow memory: bounded channel, drop intermediate frames if the client is slow.
23. Controller under load → download work runs on `spawn_blocking`-equivalent for hashing only; the HTTP loop stays responsive.
24. TUI restart → registry is untouched; the panel re-reads.
25. CLI attach when the job finishes between polls → render final state once, exit 0.
26. `Ctrl-C` on `model get` must not cancel the job (watching ≠ owning).

**Security**

27. Controller API is unauthenticated on 8099 today; v1 keeps that assumption but the design records it: before cuttle ships outside a trusted LAN, `/downloads` needs the gateway key or a per-node token. Do not add browser-facing write endpoints without it.
28. Path traversal: destination paths come from validated repo paths (`validate_safe_rel_path` exists) — keep using it.

## Acceptance criteria

- [ ] `cuttle model get <repo>` enqueues on the controller and renders progress identical to today.
- [ ] Killing the TUI mid-download leaves the job running; reopening shows live progress.
- [ ] `cuttle downloads pause <id>` then `resume` continues from `.part` without re-downloading completed bytes.
- [ ] Cancel removes `.part` files and leaves verified files untouched.
- [ ] Controller restart mid-download resumes automatically and never reports `ready` without checksum verification.
- [ ] Downloads tab renders all jobs, controls work from the TUI, and the footer documents them.
- [ ] A remote-host job fails immediately with the #56 pointer, and no placement is written.
- [ ] Duplicate enqueue returns the existing job id, no second transfer.
- [ ] Unit tests cover every legal/illegal transition and the restart reconciliation.
- [ ] Integration test drives enqueue → pause → resume → cancel against a local Range-capable HTTP server.

## Left to the builder

- Exact JSON shapes and error codes beyond the table above.
- EMA window formula and ETA smoothing.
- TUI column layout and progress bar styling.
- Whether `/downloads` is served by the controller or by `cuttled` fronting the controller — either is fine as long as it is single-owner.
- Whether `downloads ls` lives under a new top-level `downloads` command or as `model downloads` subcommands.
