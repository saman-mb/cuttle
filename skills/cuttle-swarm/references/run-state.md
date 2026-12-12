# run-state — crash resume for a swarm

The coordinator keeps one JSON file per run so a dead session can continue
from the last checkpoint. Workers never write this file. It is state, not a
transcript: no chat history, no secrets, and no model output beyond handoff
summaries and review defects.

Full mode always writes a run file. Light mode writes one only when it
dispatches 2 or more workers.

## Where the file lives

| Path | Content | Committed? |
|---|---|---|
| `.agents/runs/<YYYYMMDD-HHMMSS-slug>.json` | this file | no |
| `.agents/worktrees/<run-id>/<slice>/` | author worktrees | no |
| `.agents/dream/<YYYYMMDD>.md` | dream proposals | no by default |
| `.agents/specs/…`, `.agents/wiki/PITFALLS.md` | existing swarm artifacts | unchanged |

`run_id` is `YYYYMMDD-HHMMSS-` plus a short lowercase slug. Create the id
once. Never rename the file.

Before the first write in a git repo, append any missing lines to
`.git/info/exclude` (create that file if `.git/info/` exists and it does not):

```
.agents/runs/
.agents/worktrees/
.agents/dream/
```

Do not edit a committed `.gitignore` unless the user asks. If there is no
`.git` directory, skip the exclude step and keep going.

## Schema (`schema_version` 1)

```json
{
  "schema_version": 1,
  "run_id": "20261212-210400-checkout-drawer",
  "mode": "full",
  "spec_path": ".agents/specs/20261212-checkout-drawer.md",
  "target_branch": "main",
  "base_commit": "<sha at dispatch>",
  "phase": "2-authors",
  "status": "running",
  "isolation": {
    "mode": "worktree",
    "fallback_reason": null
  },
  "binding": {
    "coordinator": {"model": "<harness session or planner override>", "served_by": "<model that answered>"},
    "scout":       {"model": "<bound model>", "served_by": null},
    "authors":     {"<slice-id>": {"model": "<bound model>", "served_by": "<model>"}},
    "reviewer":    {"model": "<bound model>", "family": "<prefix family>", "served_by": "<model>"},
    "bound_at": "2026-12-12T21:04:10Z"
  },
  "workers": [
    {
      "slice": "author-core",
      "owned_files": ["src/checkout/drawer.ts", "src/checkout/drawer.test.ts"],
      "worktree": ".agents/worktrees/20261212-210400-checkout-drawer/author-core",
      "branch": "swarm/20261212-210400-checkout-drawer/author-core",
      "status": "handed_off",
      "attempts": 1,
      "last_served_model": "<model from response body>",
      "checks": [
        {"cmd": "<slice test command>", "result": "pass", "duration_s": 12}
      ],
      "handoff_commit": "<sha on the slice branch>"
    }
  ],
  "integration": {
    "merged_slices": ["author-core"],
    "conflicts": [],
    "verification": {"cmd": "<typecheck + affected tests>", "result": "pass", "duration_s": 48}
  },
  "review_rounds": [
    {
      "round": 1,
      "score": 82,
      "verdict": "CHANGES_REQUESTED",
      "defects": [
        {"severity": "Major", "file_line": "src/checkout/drawer.ts:41", "code": "missing error state per contract §Four states", "action": "render the error state with retry; owner author-core"}
      ]
    }
  ],
  "checkpoints": [
    {"at": "2026-12-12T21:05:02Z", "phase": "1-spec", "event": "contract approved"},
    {"at": "2026-12-12T21:19:40Z", "phase": "2-authors", "event": "author-core handed off"}
  ],
  "created_at": "2026-12-12T21:04:00Z",
  "updated_at": "2026-12-12T21:19:40Z"
}
```

The coordinator/planner is the active harness session unless the user explicitly sets a `planner` override in `~/.cuttle/swarm-roles.json`.
Record that session, or the override, in `binding.coordinator.model`.
There is no cloud-model requirement for the coordinator.
Do not fill this field from `cuttle model list`.

Worker model fields (`binding.scout`, `binding.authors`, `binding.reviewer`,
and `workers[].last_served_model`) hold whatever `cuttle model list` or the
response body reported at runtime. Do not invent names and do not copy an
example from this file into a real run.

### Enums

- `mode`: `full` | `light`.
- `status`: `running` | `accepted` | `blocked` | `exhausted`.
  - `accepted`: final `PASS`, score ≥ 90, and no Blocker or Major.
  - `blocked`: waiting on the user or a guard. Causes: a contract amendment,
    an unresolved spec contradiction, a 409 or memory ceiling that stops
    progress, no eligible local worker, or a merge conflict.
  - `exhausted`: round 2 still below 90. That is `ESCALATE` after the 2-round
    fuse. Never treat `exhausted` as `accepted`.
- `phase`: `0-bind` | `1-spec` | `2-authors` | `3-review` | `4-writeback` |
  `L1-plan` | `L2-dispatch`.
- `isolation.mode`: `worktree` | `disjoint-files`. `fallback_reason` is a
  short string, or null when mode is `worktree`.
- `workers[].status`: `pending` | `running` | `handed_off` | `failed` | `fixing`.
- `review_rounds[].verdict`: `PASS` | `CHANGES_REQUESTED` | `ESCALATE`.
- `defects[].severity`: `Blocker` | `Major` | `Nit`.

`null` is allowed for `spec_path`, `base_commit`, `binding.scout`,
`binding.reviewer`, `workers[].worktree`, `workers[].branch`,
`workers[].handoff_commit`, and `integration` when that step has not happened
or does not apply.

### Light mode

Same schema. Set `mode` to `light`, `spec_path` to null, and `phase` to
`L1-plan` while planning and `L2-dispatch` from dispatch through the end.
`binding.coordinator` is the planner: the active harness session, or the
`planner` override from `~/.cuttle/swarm-roles.json` when the user set one.
There is no cloud-model requirement for the coordinator.
`binding.authors` has one entry per worker, keyed by task id.
`binding.scout` and `binding.reviewer` are null.
`review_rounds` is `[]`. Leave `integration` null unless you merged
worktrees, in which case fill `merged_slices` and leave `verification` null.

Terminal `status` in light mode:

- `accepted` when every dispatched worker is `handed_off` and its checks passed.
- `blocked` when a guard or the user stops the run.
- `exhausted` when `max_fix_rounds` is used up and the task still fails.

Do not move a light run to phase `4-writeback`.

### Disjoint-files isolation

`workers[].worktree`, `workers[].branch`, and `workers[].handoff_commit` are
null. `isolation.fallback_reason` says why (not a git repo, dirty tree,
worktree command failed, or the harness cannot point a worker at another
directory).

## Atomic write

Only the coordinator writes the file. Create `.agents/runs/` if needed. On
every checkpoint:

1. Bump `updated_at` (UTC, `YYYY-MM-DDTHH:MM:SSZ`) and append one object to
   `checkpoints`.
2. Write the full JSON to `.agents/runs/<run-id>.json.tmp` in that same
   directory.
3. `mv` the temp file onto `.agents/runs/<run-id>.json`.

Do not write the destination in place. A crash may leave a `.json.tmp`. The
previous `.json` stays intact until the rename. Never delete a `.json` you
cannot parse.

## Checkpoints

| Moment | Write |
|---|---|
| Phase 0 done (binding stated) | Only when resuming. A new full run creates the file when the contract is approved, so an unapproved spec leaves no run file. |
| Phase 1: contract approved | Create the file. `phase` `1-spec`, `status` `running`, `mode` `full`, binding filled, `spec_path` and `target_branch` set. Event `contract approved`. `base_commit` may stay null until Phase 2. |
| Before Phase 2 dispatch | Set `isolation`. Set `base_commit` to current HEAD. Record each slice's `owned_files`, `worktree`, `branch`, and `status` `pending`. |
| Each author hand-off or failure | Update that worker's `status`, `attempts`, `last_served_model`, `checks`, and `handoff_commit`. |
| Phase 3: integration done | Fill `integration`. |
| Phase 3: each review verdict | Append `review_rounds` with structured `defects[]`. Set `fixing` on workers sent back. |
| Terminal (full mode) | Set `status` to `accepted`, `blocked`, or `exhausted` and `phase` to `4-writeback`. |
| Light mode, 2 or more workers | Create the file at L2 dispatch. Update workers on hand-off or failure. Set terminal `status` at the end of L2. |
| Light mode, fewer than 2 workers | Do not create a run file. |

## Resume rule

At the very start of Phase 0, before binding, list `.agents/runs/*.json`.

1. **A file with `status` `running` exists** (the session died mid-run). Offer,
   don't act: "Found unfinished run `<run_id>` at `<phase>` (<n>/<m> slices
   handed off, review round <r>). Resume from the last checkpoint, or start
   fresh?"
   - **Resume.** Re-read the contract at `spec_path`. Keep recorded local
     worker models if they are still eligible in `cuttle status --json` and
     `cuttle model list`. Otherwise rebind those workers by the Phase 0 rules
     and checkpoint the change. Do not rebind the coordinator from `cuttle model list`.
     The coordinator stays the active harness session, or the recorded
     `planner` override. Continue from the first incomplete step:
     - slices not `handed_off` → re-dispatch only those slices, with the same
       ownership and the same worktree or branch;
     - all slices handed off but not integrated → Phase 3 integration;
     - integrated, with review round 1 `CHANGES_REQUESTED` → the round-2
       repair only.
     The round counter is `review_rounds` in the file. Resume can never grant
     a third round.
   - **Start fresh.** Mark the old file `blocked` with checkpoint
     `superseded by <new run_id>`. Leave its worktrees for inspection.
2. **`status` `blocked`.** Mention it in one line. Resume only if the user
   says the blocker is resolved.
3. **`status` `exhausted`.** Never resume automatically and never treat it as
   `accepted`. Report it as escalated. It continues only through
   Attack-the-Premise with the user (rebind or amend), as a new decision.
4. **`status` `accepted`.** Ignore it for resume.
5. **Unreadable or invalid JSON.** Report the path, do not delete it, and
   start fresh only if the user agrees.

Several `running` files: list them all and let the user pick one. Show each
`updated_at`. Staleness is informational only. Never auto-expire a run.

A resume write at the end of Phase 0 records a rebind or a `resumed`
checkpoint. It does not move `phase` backward and it does not create a second
file. A brand-new full run still waits for contract approval before creating
its file.
