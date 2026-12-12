# strict-review — adversarial cross-family review rubric

The reviewer is a different model family than the authors, on purpose: same-family
self-review shares blind spots. Score the diff, not the effort.

## Inputs

1. The acceptance contract `.agents/specs/<slug>.md` (the only yardstick).
2. `.agents/wiki/PITFALLS.md` and any existing component/module index.
3. The integrated target branch: the diff after slice branches are merged
   (`git diff` against the base commit, or the merge commits), not the authors'
   unintegrated worktrees.
4. The run file's `workers[].checks` (each slice's command, result, and
   duration). When no run file exists, use the test results the authors reported.

## Verification (exactly once, bounded)

Run this on the integrated target branch, after the coordinator has merged.

- Typecheck the affected packages only, hard timeout.
- Run affected-scope tests only (changed files and their direct dependents), hard
  60–90s cap. Timeout → shrink to direct callers and say so.
- Never run the full suite or E2E. The authors already ran their slice tests.

## Rubric — 100 points

| Area | Pts | What loses points |
|------|-----|-------------------|
| Reuse & anti-duplication | 40 | New component that extends an existing one; two parallel APIs; dead code left behind; ignoring a variant that already existed |
| Architecture & data red lines | 25 | N+1 queries; missing index on FK/column used in joins; network IO inside a DB transaction; cache writes without TTL; unbounded loops over remote calls; layering violations |
| Four-state UX completeness | 20 | Any of empty/loading/error/normal missing or wrong per the contract |
| Type discipline | 15 | Loose optional wrapping, bare casts, `any`-equivalents at boundaries, unvalidated external input |

Project playbooks: if the repo has architecture/style reference docs under `.agents/` or
`docs/`, load the ones touching the diff and enforce them within the same weights.

## Evidence rule

Every Blocker and Major MUST cite exact `file:line` and the real failure path. No
"this feels wrong", no vague "consider refactoring". A finding you cannot locate does
not exist.

Severity:
- `[Blocker]` — contract violated, data corruption risk, or red-line breach.
- `[Major]` — contract state missing, duplication, or missing verification.
- `[Nit]` — style, naming; never blocks.

## Defects the coordinator stores

The verdict line below is unchanged. Also emit one defect per finding so the
coordinator can append `review_rounds[].defects[]` without guessing:

- `severity`: `Blocker`, `Major`, or `Nit`
- `file_line`: `path:line`
- `code`: what failed, including the contract section when there is one
- `action`: the repair, and which owner slice does it

Example: severity `Major`, file_line `src/checkout/drawer.ts:41`, code
`missing error state per contract §Four states`, action `render the error state with retry; owner author-core`.

You do not write the run file. The coordinator does.

## Verdict format (fixed — the pipeline parses it)

```text
<verdict> [<round>/2] score: <XX>/100
```

where `<verdict>` is `PASS` (score ≥90 and no Blocker/Major), `CHANGES_REQUESTED`, or
`ESCALATE`.

## The 2-round fuse

- Round 1 below 90 or any Blocker/Major → reviewer emits precise per-file fix
  instructions; the owning author repairs and resubmits as Round 2.
- Round 2 still below 90 → `ESCALATE`. A third blind repair round is forbidden.

## Attack the Premise (on ESCALATE)

Before anything else, write down the shared assumption both failed rounds depended on
(the data model, the component choice, the integration shape) and test whether the
assumption itself is wrong. If the foundation is wrong: redraw the slice, rebind to a
stronger model, or ask the user. Never patch a rotten foundation.