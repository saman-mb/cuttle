# Dispatch Contract & Harness Adapters

Cuttle's gateway exposes bare pool model IDs (`pool/local-fast`, `pool/local-coder`, `pool/local-review`) over OpenAI-compatible HTTP. **Core swarm orchestration is harness-agnostic:** use your active harness's native parallel subagent/background-task mechanism (or `cuttle swarm run` for backlog batches) and translate only the dispatch syntax below.

## Role & Budget Contract

| Role | Pool Model ID | Thinking | Budget / Guardrails |
|---|---|---|---|
| **Scout** | `pool/local-fast` | `off` | Read-only. ~20–25 tool calls, `max_tokens: 4096`. Gather facts only; never edit. |
| **Doer (Author)** | `pool/local-coder` | `low` | Disjoint owned files + worktree. `toolBudget: 40`, `max_tokens: 8192`. No extra MCP/extension overhead. |
| **Reviewer** | `pool/local-review` | `low` | Read-only. ~20 tool calls, `max_tokens: 4096`. Returns `APPROVE` or `REQUEST_CHANGES`. |

**Concurrency:** Keep `max_in_flight = total_active_slots` (read from `cuttle top --plain`, never hardcoded).

---

## Per-Harness Adapters

### 1. Pi (`pi-subagents`)
- **Model prefix:** `cuttle/pool/local-fast`, `cuttle/pool/local-coder`, `cuttle/pool/local-review` (if configured under the `cuttle` provider in `~/.pi/agent/models.json`).
- **Fan-out:** `subagent({ tasks: [...], maxConcurrency: <total_active_slots>, clarify: false, artifacts: false })`
  - Scout: `{ agent: "scout", model: "cuttle/pool/local-fast", thinking: "off", toolBudget: 25, checkpointBeforeDeadlineMs: 90000, task: "..." }`
  - Doer: `{ agent: "worker", model: "cuttle/pool/local-coder", thinking: "low", toolBudget: 40, checkpointBeforeDeadlineMs: 120000, task: "..." }`
  - Reviewer: `{ agent: "reviewer", model: "cuttle/pool/local-review", thinking: "low", toolBudget: 20, task: "..." }`
- **CLI worker flags:** `pi -p -ne --no-mcp --thinking low` (or `--thinking off` for scouts); disable `pi-headroom` on local workers.

### 2. OpenCode
- **Model prefix:** `cuttle/pool/local-fast`, `cuttle/pool/local-coder`, `cuttle/pool/local-review` (via `cuttle harness install opencode`).
- **Fan-out:** Launch parallel background tasks / subagents using OpenCode's native task tool, passing the bare or `cuttle/`-prefixed pool model ID and role prompt.

### 3. Grok CLI
- **Model:** `pool/local-fast`, `pool/local-coder`, `pool/local-review` pointed at Cuttle's gateway base URL (`http://127.0.0.1:8787/v1`).
- **Fan-out:** Spawn parallel worker processes or subagents using Grok CLI's native non-interactive/task mode with the corresponding pool model ID.

### 4. Claude Code / Codex / OpenAI-Compatible Harnesses
- **Model:** `pool/local-fast`, `pool/local-coder`, `pool/local-review` (configured via `cuttle harness install <target>`).
- **Fan-out:** Use the harness's native parallel subagent/task tool (`Agent` / background tasks) with `model` set to the pool ID, or run `cuttle swarm run` for unattended backlog batches.

---

## Live `/healthz` Proof Gate

A successful swarm run leaves observable proof in the gateway's `/healthz` snapshot:
- `pool_routed` incremented (`after.pool_routed > before.pool_routed`).
- `passthrough` stayed flat or negligible (`after.passthrough == before.passthrough`).
- `in_flight` returned to `0` when the swarm finishes.
