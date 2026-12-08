# grill-spec — fact-first interrogation and contract lock

Purpose: lock a minimal acceptance contract BEFORE any swarm dispatch. The contract is the
single yardstick the reviewer scores against. Never produce a long implementation plan.

## Rule 1 — never ask what the code already knows

Before asking the user anything:

1. Check for an existing knowledge base: `.agents/wiki/INDEX.md`, `PITFALLS.md`, any
   generated component/module index. Read it.
2. Grep/read the codebase for the facts in question (existing components, state library,
   conventions, versions).
3. If a fact is decidable by a probe (run a 10-line script, an EXPLAIN, read the error),
   run the probe. Results speak; the user is not asked.

Only genuinely product/UX decisions go to the user.

## Rule 2 — the decision tree

Work through, in this order, asking the user only about real forks:

1. **What changes, concretely?** Which surfaces, which entry points.
2. **Form factor**: inline vs modal vs drawer vs new page — only if the code doesn't already
   dictate a convention.
3. **Four states**: what happens on empty data, loading, error/timeout, and edge (long
   text, no permission, huge lists)?
4. **Data flow**: optimistic update vs wait-for-response; does it touch existing entries or
   historical data?

Ask at most 1–3 questions per round, each with a `(Recommended)` default. Engineering
internals (file layout, type names) follow existing project convention — decide, don't ask.

## Rule 3 — the contract

Write `.agents/specs/<YYYYMMDD-feature-slug>.md`, 30–60 lines:

```markdown
# <feature> — acceptance contract
Date: <YYYY-MM-DD>

## Goal
<one paragraph: business outcome, not implementation>

## Behavior rules
- <numbered, testable rule>

## Four states
- Empty: <expected>
- Loading: <expected>
- Error: <expected>
- Normal: <expected>

## Reuse
- Extend <existing component/module names> — never new duplicates.

## Out of scope
- <explicit non-goals>
```

The user approves the contract. Then — and only then — the swarm starts (Phase 2 of the
skill). The contract is immutable mid-flight: contradictions escalate to the user for an
amendment, they are not silently resolved by an author.