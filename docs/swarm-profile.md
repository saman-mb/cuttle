# Swarm profile pilot

Use Swarm for short independent tasks with a cheap, independent way to check the result. Keep design, integration and difficult reviews on an ordinary profile. Auto continues to choose Speed or Intelligence. Swarm requires an explicit selection for each run.

## When to delegate

A skill invocation or profile choice asks for an evaluation. Small jobs,
serial jobs and jobs without independent checks belong with the coordinator.
A managed client can evaluate the proposed batch during start. The CLI
equivalent is `cuttle swarm advise` with the start JSON on standard input.
It performs no inference and reserves no slots. Only `should_delegate: true`
permits an automatic launch. A declined start returns `started: false` and
creates no queue. A running queue can still be inspected, recovered and
resumed. Its tasks are already in progress.

For a deliberate trial, put `force-delegate` first in the skill request.
A direct operator of the low-level CLI can supply the boolean
`force_delegate: true` in the start JSON. This bypasses the cost and
parallelism decision. Workspaces, dependencies, checks, capacity and
existing run ownership still apply. The CLI manages a ledger only.
The installed client launches workers.

### Matched evidence

By default there are no measured savings. To qualify a repeated workload,
compare complete runs with and without workers using identical inputs,
coordinator, thinking level, access, tools and acceptance criteria. Include
planning, probes, verification, retries, repairs and integration. Use at
least three different representative pairs. Mark a pair accepted only if
both sides passed the same independent checks. Keep unsuccessful pairs.

Store reviewed results privately in `~/.cuttle/swarm-baselines.json`, outside
the project. The following synthetic example illustrates the format only.

```json
[{
  "project": "/projects/example",
  "brain": "provider/coordinator",
  "thinking": "high",
  "pool": "pool/local-worker-speed",
  "kind": "edit",
  "total": 6,
  "unit": "usd",
  "pairs": [
    {"solo": 1.00, "delegated": 0.58, "accepted": true},
    {"solo": 0.96, "delegated": 0.61, "accepted": true},
    {"solo": 1.03, "delegated": 0.55, "accepted": true}
  ]
}]
```

Use an absolute, canonical project directory, the actual coordinator and
reasoning setting, resolved pool, task kind and batch size. Use `usd` for
full coordinator charges or `uncached_tokens` for fresh input, cache writes
and output. Token savings alone do not establish billing savings. Use one
record per combination. Never copy example prices or let a worker generate
them. Remove or repeat measurements after changes to the workload, models,
rates, tools or cluster. The file is a private operator input and cannot
prove the samples are representative.

The most expensive delegated run must cost at most 70% of the cheapest
solo run. Missing, ambiguous or rejected evidence keeps the job solo.
Optional CLI `solo_cost` and `delegated_cost` in USD can only tighten a
measured USD comparison. At least two tasks must be independently ready
and each must have a check or review objective. With three or more recent
comparable runs, a first-pass rate below 80% blocks automatic delegation.
Unaccepted runs count against that rate. Known queue costs can raise the
USD estimate, never lower it. These are conservative operating rules,
not guarantees for a different job.

## Configure the pool

Add a sibling of the existing profiles in the cluster file. The names below are synthetic. Replace them with configured local model aliases and hosts. Start with conservative measured limits. A host limit can only lower its placement capacity.

```yaml
routing:
  active_mode: auto
  modes:
    swarm:
      models: [compact-a, compact-b]
      hosts:
        compact-a: [node-a]
        compact-b: [node-b]
      limits:
        node-a: 4
        node-b: 2
```

Only `models` is required. Without a host filter, all local placements of the named models are eligible. Validate the cluster, apply it when idle and sync installed clients. Verify that the serving engines support concurrent generation and that the backend proxy accepts as many requests as advertised. The profile requests zero thinking tokens. Test the actual model and chat template for compliance.

```sh
cuttle validate
cuttle apply
cuttle harness sync
cuttle mode resolve swarm
cuttle mode capacity
```

Resolve checks configuration. Capacity reports the live ceiling of each worker pool. Neither reserves a slot. Check current load before dispatch. A missing or zero-capacity pool is unavailable. Do not add capacities of pools sharing the same hardware. Use `cuttle bench --mode swarm --workers 2` when idle for a small routing smoke test. Use independently verified tasks before increasing concurrency.

## Work contracts

Send an approved queue plan to the client adapter. Each job needs an id, an existing isolated working directory, a narrow brief and a kind. Use `extract` or `audit` with `read_only: true` for inspections. Use `edit` and `test` for scoped writes. The general pools additionally allow `implement` and `review`. Use `after` to require verification of earlier jobs before a dependent job can start.

The following synthetic task checks a known fixture. Its expected value stays in the coordinator queue. Never send the answer in the worker brief.

```json
{
  "pool": "pool/local-worker-swarm",
  "slots": 1,
  "tasks": [{
    "id": "count",
    "cwd": "fixture",
    "task": "Read the fixture and return the integer record count.",
    "kind": "extract",
    "read_only": true,
    "check": {"equals": "17"},
    "escalate_to": "pool/local-worker-intelligence"
  }]
}
```

- An exact answer check compares trimmed output with a nonempty independently known value. A write check takes a relative `file` and a 64-character hexadecimal `sha256` of the expected file contents. The coordinator hashes the file. There is no worker-provided verification command.
- Omit the check for open-ended work. The result waits for independent review. A file digest verifies one file only. Inspect all changes and run the relevant tests before integrating any work. Tool lists do not sandbox the filesystem.
- A terminal check failure gets at most one retry. Supply an available explicit escalation pool for a stronger retry, otherwise the same pool is used. A second failure is retained for review. Lost acknowledgements retain ownership. Pause and reconcile transport failures before resuming. A missed completion recovered from status alone requires manual verification.
- Use `cuttle swarm status --run RUN` for counts and `cuttle swarm inspect --run RUN` for detail. The queue belongs to the originating working directory. Do not expose inspection output publicly.

### Repeated tasks and grouped reviews

Use `defaults` in the input to `cuttle swarm advise` and `cuttle swarm start`
when multiple tasks have the same brief, kind or relative target. Each task
still supplies its own ID and directory. Only `task`, `kind` and `target` can
be shared. Per-task values take precedence. The queue validates each expanded
assignment before dispatch. Keep permissions, checks and dependencies explicit
on each task.

```json
{
  "pool": "pool/local-worker-swarm",
  "slots": 2,
  "defaults": {
    "kind": "edit",
    "target": "report.txt",
    "task": "Correct the date using the local reference file. Preserve all other text."
  },
  "tasks": [
    {"id": "a", "cwd": "part-a", "objective": "Match the first report to its reference."},
    {"id": "b", "cwd": "part-b", "objective": "Match the second report to its reference."}
  ]
}
```

After checking each actual diff, send one object to `cuttle swarm verify --run RUN`
for a single task or supply a `results` array for multiple tasks. A group
requires unique IDs and evidence for **every** item. The usual state, scope
and independent checks still apply. If any item fails, the ledger is unchanged.
Inspect the error and resubmit only outstanding tasks. Integration requires
a separate acceptance check. Keep the work directories until acceptance.
If a reviewed file changes, check the corrected file and submit fresh evidence
for the affected ID before accepting. A changed worker handoff counts as a
rescue. For sequential edits of the same file, the latest review applies.
Older unfinished runs without review fingerprints also require a fresh check.

```json
{
  "results": [
    {"id": "a", "evidence": "First date matches its reference. No other changes."},
    {"id": "b", "evidence": "Corrected the second date and checked the full diff.", "rescued": true}
  ]
}
```

## Reproduce the accuracy gate

```sh
python3 tools/swarm_bench.py ./trial --count 250 --seed 401 --slots 4
```

Use a new directory outside the source checkout. Start an explicit `force-delegate` trial in that directory and pass the contents of `start.json` to its queue. Keep the seed and oracle out of worker context. Emit one JSON line per attempt with `id`, boolean `success` and the exact `output`. Keep failed attempts for first-pass reporting. The scorer uses the last receipt per task and independently checks the file list and bytes without executing generated files.

```sh
python3 tools/swarm_bench.py ./trial --receipts ./receipts.jsonl --seconds 120
```

Supply actual measured wall time. Compare matched seeds and concurrency in alternating order. Keep first attempts and retries separate. These fixtures vary data across five templates. Include unfamiliar repository tasks and judge the full diff before trusting the result on a real project. The pilot targets 98% first-pass validity, 99% after recovery, no stranded jobs or gateway capacity failures and a 25% increase in verified jobs per minute over the established baseline. There is no automatic promotion.

### Measure independent edits

For a Swarm edit or test, send a single relative `target` in the assigned directory.
An independent `check.file` can supply the same path. This identifies ownership.
Use isolated working directories and inspect the complete diff before accepting it.
Mark a retry or verification with `rescued: true` when the coordinator supplies
the solution. For a single-file task, the queue also compares the target
fingerprint at worker completion and manual verification. A changed target
counts as a rescue even if the reviewer omits the flag. This cannot detect a
solution supplied before handoff, so explicit reporting still matters.
A missing handoff on an older pending run cannot earn first-pass credit.
Queue metrics count verified first attempts, rescues and guard stops separately.
Review any partial changes before retrying a guard stop.

```sh
python3 tools/edit_bench.py ./edits --count 100 --slots 8 --seed 731
python3 tools/edit_bench.py ./edits --receipts ./attempts.jsonl --seconds 120
```

Between these commands submit the generated queue as above. Record one JSON line
per attempt in completion order. Include `id`, boolean `success`, optional boolean
`rescued` and numeric counts `errors` and `context_errors`. The scorer checks the final
file set, source dependencies and expected Python syntax without executing generated code.
It counts a first pass only when there is exactly one unassisted attempt.
The fixtures use small parameterized edits. Equivalent implementations with different
syntax can fail this strict check. Review mismatches separately. Follow up with real
repository tests, unavailable tools and missing dependencies before deployment.

Compare coordinator-only and assisted runs using the same tasks and final acceptance
criteria. Count all coordinator tokens through review and repair, separating cache reads
from fresh inputs and outputs. A replay with a scripted coordinator cannot measure
coordinator token savings.
