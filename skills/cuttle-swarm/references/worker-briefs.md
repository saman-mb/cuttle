# worker-briefs — the 6-field dispatch contract

Every author child gets exactly this brief. Children cannot see the coordinator's
conversation history; a free-form brief loses boundaries. No exceptions.

## The template

```text
JOB: <one sentence: the exclusive goal of this slice>

INPUT & OWNED FILES:
- Contract: .agents/specs/<slug>.md (read first, it is the acceptance yardstick)
- Must-read: .agents/wiki/PITFALLS.md (if present)
- OWNED FILES (yours alone; no other agent may touch these):
  <explicit list of paths>

REUSE & NEVER:
- Reuse/extend: <existing components, variants, utilities — named>
- NEVER create duplicate components; NEVER leave two parallel APIs for the same thing;
  NEVER run the full test suite or a full build (see DONE WELL).

DONE WELL:
- Core data structures and discriminated unions first.
- All four states handled (empty / loading / error / normal).
- Run ONLY this slice's domain tests with a hard timeout ≤30s,
  e.g. `<test command> <slice path>` with a per-test timeout.
  Style/copy-only tweaks may skip tests — the reviewer gates those.

HANDOFF:
- When done: output a summary of changed files + the local test result, labeled
  "Round 1" or "Round 2". The coordinator relays it to the reviewer.

ESCALATE IF:
- The contract contradicts itself, the architecture sketch cannot hold, or you have
  failed the same review round twice. Then stop blind-patching, output ESCALATE +
  the exact conflict, and let the coordinator arbitrate.
```

## Ownership rules

- The coordinator partitions files BEFORE dispatch; the partitions are disjoint, full stop.
- A file appearing in two briefs is a coordinator bug — fix the partition, don't dispatch.
- Authors may READ any file; they may only WRITE their owned list.

## Sizing

- One slice = one coherent domain module or feature surface. If a slice needs more than
  ~6 owned files, it is two slices.
- Complex cross-module work (data modeling, concurrency, core abstractions) is its own
  slice (`author-core` in the skill's role binding), dispatched to the strongest model.