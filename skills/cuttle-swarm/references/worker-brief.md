# Worker briefs

Workers start without the coordinator's conversation. Give each worker only
the objective, its permitted scope, the relevant inputs and a stopping rule.
Choose a brief that fits the worker's actual capabilities.

## One-file edits

Quote the applicable edit and preservation constraints from the original
request. Keep sensitive information and expected answers private.
Name the file relative to the assigned directory. Identify the exact section
or function and any similar text that must stay unchanged. Keep checks with
the coordinator. When no authoritative reference file exists, review the
actual diff and run a scoped behavior check. Never predict a file digest.

> In `settings.ini`, change `limit` from 3 to 5 in the `[preview]` section.
> Leave `[export]` and every other byte unchanged. Match the section header
> and setting together. Apply one edit and stop. Reply DONE or give the
> specific blocker if the match is missing or ambiguous.

The coordinator checks the resulting bytes, scope and behavior against the
original request. A brief may itself contain a mistake. Avoid asking
an editor to run commands, reread the result, reproduce the file, commit or
review its own work. Assign multi-step tasks to a worker equipped for them.

## Read-only evidence

Name the source, range and exact question. Specify a short answer format and
what to report if evidence is missing. Keep expected answers private.
Do not request edits or commands outside the worker's permissions.

## Implementation and tests

- Name the assigned workspace and allowed files. Give the interface,
  constraints, expected behavior and relevant examples.
- Ask for actual changes and a short handoff with any remaining blockers.
  Use existing helpers and avoid unrelated changes.
- Assign a scoped check only if the worker can run it. Otherwise the
  coordinator runs it. Follow project rules for integration and commits.
- Stop on a missing prerequisite or repeated failure. Preserve partial work
  and explain what remains. Do not wait for other workers or delegate again.
