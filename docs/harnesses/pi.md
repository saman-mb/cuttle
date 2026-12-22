# Pi harness integration

Part of [cuttle harness integrations](README.md) (Claude Code, Codex, OpenCode,
and Pi).

`cuttle harness install pi` wires Pi to the cuttle gateway: a virtual
`cuttle/auto` model whose routing decisions come from the cuttle router
(`model: "auto"`), with session stickiness so tool continuations keep the
same model and prompt cache.

All policy lives in `cluster.yaml`; the extension itself is static.

## Install

```bash
cuttle harness install pi
```

Pass `--site <path>` only if your `cluster.yaml` is outside normal resolution.

Idempotent. It backs up `cuttle-router.ts`, `models.json`, and `settings.json`
before rewriting them (`*.bak-<timestamp>`), and writes:

| Path | Contents |
|---|---|
| `~/.pi/agent/cuttle-router.json` | `router_url`, `default_model`, `context_window` derived from `gateway.port` / `gateway.public_base`, `routing.tiers`, and `routing.policy` |
| `~/.pi/agent/extensions/cuttle-router.ts` | the router extension |
| `~/.pi/agent/models.json` | merges the `gateway` provider (one model entry per `models:` key) |
| `~/.pi/agent/settings.json` | sets the default to `cuttle/auto` (disable with `--no-set-default`) |

Other flags: `--dry-run` (print actions, write nothing), `--pi-agent-dir`
(non-default Pi install). `cuttle harness uninstall pi` restores the latest
backup of `cuttle-router.json` and the extension, or removes them if there is
no backup. It leaves `models.json` and `settings.json` alone — remove the
`gateway` provider or the default there yourself if you want them gone.

Restart Pi or start a new session, then select `cuttle/auto` (or rely on the
default).

## How routing works

1. On each turn the extension posts the conversation to the cuttle router's
   `/route` endpoint.
2. The router classifies the prompt — via the `decisioning:` model when
   configured, otherwise a length + keyword heuristic — picks a tier from
   `routing.tiers`, and preflights its candidates against the controller
   (load, make room, or refuse).
3. The extension sends the turn to the returned model through the gateway.
   If the router is unreachable it falls back to `default_model`.
4. Tool continuations reuse the previous model for session stickiness.

Routing decisions come from the router alone; router health reports
`down (heuristic fallback)` when the `decisioning:` model is unavailable. If
`classifier:` is configured, install also registers that model with Pi's
classifier slot — it has no effect on routing.

## Keep the current coordinator and use local workers

For Pi with the `pi-subagents` extension, enable worker profiles on the
cluster first. Check the extension is installed and enabled in Pi.
Cuttle does not install third-party packages.

[Skill installation](skills.md) keeps the common skills in the shared
directory. Only `cuttle-swarm` belongs in the Pi agent's skills directory.
For a custom Pi home set `PI_CODING_AGENT_DIR` consistently for the installer,
Pi and readiness checks. The one-off `--pi-agent-dir` flag only overrides the
harness command that receives it. Use the default skill installation to migrate
all detected clients together.

```sh
cuttle skills install --dry-run
cuttle skills install
cuttle harness install pi --local-workers --dry-run
cuttle harness install pi --local-workers
cuttle harness status
```

This keeps the current parent provider and model. It sets the user-level
subagent default to `gateway/pool/local-worker` and replaces the shared
model allowlist with the available local worker pools, with strict
enforcement. This affects all Pi subagents using those user settings.
Existing child extension preferences are preserved. The default for a
new installation is an empty list. Check for project-level overrides,
role-specific models and additional restrictions before dispatch.
The parent still sees worker results. Choose a local parent too if the
entire conversation must stay on the machine.

Start a new Pi session in the target project. An ordinary invocation asks
Cuttle to decide whether workers are worth using. Small or unmeasured jobs
stay with the coordinator. With no local measurement file, the adapter
passes a new request directly to the coordinator with a short solo notice
before expanding the installed skill. This shortcut leaves existing queues
and project skill overrides alone.

To run a deliberate trial, put `force-delegate`
first after the skill name in a fresh, idle prompt.

```text
/skill:cuttle-swarm Update the examples in each package and check them.
/skill:cuttle-swarm force-delegate Use the Swarm profile to update the examples in each package and check them.
```

The override applies only to that request. It bypasses the value decision
and keeps routing, capacity, readiness, scope and acceptance checks. A
profile choice alone never forces dispatch. Do not send the override as a
tool parameter or quote it inside a task. Read the
[measurement requirements](../swarm-profile.md#when-to-delegate) before
enabling automatic launches.

Status checks user settings and registered model cards only. Verify a
fresh worker can return the contents of a disposable file using a tool.
Confirm the provider and pool in its result and local execution in
`cuttle top --plain`. Try a local model ID outside the allowlist and
confirm a scope error before inference. Repeat after project overrides,
profile changes or extension updates. Reapply the opt-in command after
changing available pools. Uninstall restores the prior subagent object
only if it still matches what Cuttle wrote.

### Worker discovery and readiness

For a new batch, `cuttle_swarm` action `start` checks value, readiness and
dispatch in one call. Supply the objective and tasks and optionally a
profile. `advise` evaluates a proposed batch without launching workers.
`prepare` accepts the same batch and stops after readiness. In an explicit
trial it also accepts just the objective, access and optional profile.
On a negative decision, finish directly and skip all worker calls.

The adapter derives the coordinator, thinking level and required access
from the session and tasks. It checks live capacity and reuses a scoped
readiness receipt. On a miss it calls native workers with fresh context in
temporary directories. A reader must return a hidden value. For write access
an editor must change an existing file exactly. The adapter checks the
selected pool and discards the fixtures. If you need new files, verify a
creation-capable worker separately.

For manual checks use `--client pi` with the active Pi and pi-subagents versions in the
[readiness identity](README.md#swarm-probe-reuse). The adapter also tracks
the installed extension manifest, user and project settings, models, worker
and reviewer definitions, and routing configuration. After updating, start a
fresh session so the loaded tools match the installation.

The managed queue owns local worker launches, including probes. Native
status and discovery remain available. Do not launch separate replacements.

## Recovering a swarm

Installing with `--local-workers` adds a queue adapter named `cuttle_swarm`. It uses the existing pi-subagents v1 event bus. Reload extensions and skills in an idle session before using it. Use one queue per session. The parent retains its provider. Each independent native child receives fresh context and a gateway-qualified local pool. Check the project's model scope, permissions and runtime timeout before dispatch. The adapter never changes runtime deadlines.

Use `start` with existing directories for independent writers. For example,

```json
{"objective":"Correct the two package examples","profile":"speed","tasks":[
  {"id":"first","kind":"edit","title":"First example","objective":"Example parses","cwd":"./first","target":"example.json","task":"Remove the trailing comma after the last field."},
  {"id":"second","kind":"edit","title":"Second example","objective":"Example parses","cwd":"./second","target":"example.json","task":"Quote the first object key."}
]}
```

These tiny edits are normally cheaper to do directly. Use the explicit
trial prefix to test the worker path. Inspect the diffs and parse both
files independently before verification.

Each task has an exclusive working directory unless all overlapping jobs are read-only. A successful child moves to review. Use `verify`, `retry` or `block` with data containing its id and evidence. A retry can supply a revised task. Review the native worker output and actual changes before deciding. A single continuation per actionable revision reminds the parent about unfinished work. Runtime safety rules still apply. Escape pauses new dispatch. Use native controls to stop running jobs.

From the original project use `cuttle swarm status --run SESSION_ID` or `inspect` to review the private ledger under `~/.cuttle/swarm`. On reload inspect live jobs before explicitly calling the tool's `resume`. A missing worker in a snapshot cannot prove termination. If a launch acknowledgement was lost, use CLI action `started` with JSON input containing id and worker to attach the confirmed native ID. Only after confirming no launch, use `unclaimed` with id and evidence. For a missed terminal event, `ended` takes worker and boolean success. CLI mutations update the ledger only. Never manually relaunch an ambiguous writer.

### Following a live swarm

Use `cuttle top --swarm` to follow the queue. Keep the optional `title` and `objective` short and safe to display. The full worker instructions belong in `task`.

On start or resume, Pi reports the selected coordinator provider and model, follows model changes and includes context usage when available. The adapter refreshes the private `~/.cuttle/swarm/SESSION_ID.live.json` file on native job changes and every 2.5 seconds while the queue is incomplete. Pi session shutdown removes the file. A crash can leave an old report, which the live view treats as stale after a minute.

For local workers, the installer enables `intercomBridge.resultDelivery` in the pi-subagents configuration unless you have already set it. The bridge acknowledges results only for jobs owned by the current Cuttle queue and records a receipt in the session log. Other jobs use native delivery. Explicitly disabling result delivery keeps native completion prompts.

While the coordinator is busy, Cuttle checks the queue at the end of the turn before requesting more work. Pending supervisor questions still reach the coordinator. Duplicate and answered requests are filtered from the model input while their records stay in the session log. Reload the extension in an idle session. Messages already queued by a previous version may still arrive.

Worker activity comes from native status snapshots for jobs in this queue. The file can include the step model, known tool names, turn and tool counts, timestamps and recent activity. It excludes prompts, tool arguments, free-form progress and output. Native snapshots do not identify the serving node or context usage by worker ID.

Cuttle chooses the next eligible task and reserves its slot in one operation. The adapter supplies the current capacity, launches the selected native worker and returns its ID. Cuttle retains both attempt IDs across reloads. If a launch acknowledgement is lost, dispatch pauses until ownership is resolved.

The adapter checks for missed terminal events every two minutes. Silence alone never triggers a prompt or a replacement. The queue handles confirmed failures and decides when to request review. A cancelled worker pauses dispatch even when discovered during resume. Inspect the queue before resuming again.

To exercise recovery without a cluster, build the debug CLI and run `node --experimental-strip-types --test tools/test_pi_swarm.mjs` with a recent Node.js version supporting mock timers.

After dispatch, end the turn. Independent reviews are grouped until the
batch drains. Failed jobs and reviews that unblock dependencies can wake
the coordinator earlier. `inspect` returns unresolved tasks and short,
untrusted worker previews. Use `data.id` to inspect an individual completed
task. After reload, use native artifacts for missing or truncated output.

`complete: true` means the individual assignments passed review. When
`integrated` is still false, check the combined result against the original
request and record the evidence with `cuttle_swarm` action `accept`.
If the coordinator misses that step after the last verification, it gets
one reminder before settling. Cuttle never supplies acceptance evidence.

For cost comparisons, sum all parent turns, including planning and final
acceptance, across every continuation. Cross-check any tracing integration
against the session totals. A single trace may exclude later notifications.
The private usage file covers the active queue only.

## Bounded local workers

Use `cuttle harness install pi --local-workers` with the existing pi-subagents runtime. Reload the client after installation or changes. The adapter uses native child sessions and configures local worker pools. It installs six named agent definitions in the agent directory. Re-running the installer checks the managed files. Sync refreshes previously opted-in workers and refuses to overwrite a customized definition. Project-local overrides can still affect tool availability.

For the optional [Swarm profile](../swarm-profile.md), pass the approved task plan to `cuttle_swarm` with action `start`. Use `kind` to select a scoped worker. Extraction workers only need read access. Editors get read and edit. Test authors can also write files. Implementation and review are available on general profiles. No model identifiers belong in the task text. The parent checks exact contracts independently and can escalate terminal mismatches. Leave open-ended results in review until their changes pass the project checks. An extension that adds tools or supervisor instructions can change model behavior, so repeat the readiness checks after modifying client settings.
