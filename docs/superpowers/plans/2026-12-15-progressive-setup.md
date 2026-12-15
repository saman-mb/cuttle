# Progressive home cluster setup

**Goal**  Start with one machine. Remember computers that are switched off, enrol them later and verify a real response before claiming readiness.

**Architecture**  Keep the Rust CLI and worker agent. Store future machines separately from active inference hosts. Derive their current status from enrolment and live checks. Use one model installer and let clients exercise the same router as normal requests.

**Scope**  Work from the approved progressive setup flow. Keep current clusters usable during an outage. Preserve explicit configuration, prompt before downloads, provide a read-only preview and never infer connectivity from a hardware description.

## Verification and implementation

- [x] In `tests/rs_progressive_setup.rs`, exercise offline planning, fresh pairing instructions, recovery, client setup and a gateway completion. Implement the commands under `src/cli` and bind them in `src/cli/mod.rs`.
- [x] Test discrete, unified and CPU-only host profiles and incompatible candidates. Use the same host facts in `src/fit`, join and the model installer.
- [x] Verify that an enrolled worker downloads locally, publishes a working placement to the coordinator and preserves operator choices. Cover failed transfers with mock services.
- [x] Exercise offline and returning engines against the router and controller. Exclude unavailable placements and allow recovered capacity back into the schedule.
- [x] Test CLI help and setup instructions against the binary, update quickstart and bundled skills, run the all-target test and Clippy gates in the worktree, then fast-forward main.

## Review focus

First run with no engine, no suitable chat model, an offline worker, changed addresses, failed or interrupted downloads, and a gateway returning an error must each have an actionable next step. A repeated setup must preserve unrelated settings and avoid unnecessary downloads.
