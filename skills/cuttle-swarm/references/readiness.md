# Check a swarm installation

Run the full audit after installation, an upgrade, a harness change or a failed dispatch. For an unchanged installation before a swarm, confirm current health, the selected pool and available capacity. Reuse a recent successful smoke test only for the same client, gateway, binary and skill versions.

## Establish what is installed

1. Identify the actual client executable, version, user, active configuration, workspace overrides and skill directories. Respect custom client homes. Check `cuttle --version`, `cuttle harness status` and `cuttle skills list`. A provider entry does not prove that a client can reach it.
2. Compare the installed skills with a temporary reference outside discovery paths using `cuttle skills install --dest "$reference"`. Include scripts and references. Prefer a single shared installation in `~/.agents/skills`. Check each client's effective skill paths for collisions, broken links, disabled entries and local changes. Never mirror skills into every detected client directory. For clients that read the shared location, preserve edits and move approved redundant copies outside all discovery paths. Verify each name loads once from the intended location in a fresh session. Keep unrelated skills intact. Never print prompts or secrets.
3. Compare the provider URL, protocol and availability of its configured authentication with the active gateway. Preview changes with `cuttle harness sync --dry-run`. Use a targeted harness install for a missing provider. Keep the coordinator's default provider unchanged. After a skill or provider update, check discovery in a fresh client session. If an active session has cached old instructions, reopen it and verify the skill again.

## Check the cluster

Run `cuttle validate`, `cuttle doctor`, `cuttle status --json`, `cuttle model list` and `cuttle top --plain`. For each expected online worker, confirm enrollment and version agreement. Check `cuttle agent service status` on that worker. Check that each reported engine is reachable and that a managed child has not also been registered independently. Treat planned offline hosts separately. Verify that the decision model is served locally on the coordinator and check for heuristic fallback. Report missing dependencies before changing the cluster.

## Exercise the real client

Use synthetic input in an isolated scratch directory. Skip a busy cluster and report the test as pending. Respect memory limits. Resolve a simple and a demanding objective with `cuttle mode resolve --context "$objective"`. Manual mode may return the same pool twice. Check the exact pool in live capacity output. Verify independent requests for each configured profile without switching the global mode.

Use the same subagent path and request protocol as real work. Verify the provider-qualified pool is registered in the current project. Check user and project settings, role overrides and fallback rules. Keep the coordinator independent. Set a strict worker allowlist covering only the local pools. Check a disallowed local ID is rejected before inference. Do not test with a remote ID.

Create a disposable directory with a file named `probe.txt` containing a new unpredictable value. Launch one fresh read-only worker with the selected pool. Ask it to read the file with a tool and return only the value. Keep the answer out of the prompt. If a client lacks per-worker selection, consult its integration guide and verify any alternative with the same probe.

Confirm the tool ran, the exact value came back and gateway activity matches the selected pool. A process exit alone is insufficient. For a writing workflow, also test creating and verifying one disposable file inside an isolated writable worktree. Never grant wider permissions just to pass the probe. For other clients use their equivalent per-run provider and model controls. Do not count a native subagent as local unless its provider and pool are verifiable. Distinguish missing client binaries, unsupported request fields, timeouts and incorrect answers.

## Record outcomes

Report each client as verified, configured only, failed or unavailable. Record the Cuttle and client versions, resolved profile, actual worker role and host when observable, latency, retries, task checks and failure category in a private local report. Omit prompts and secrets. Recheck failed steps after fixes. Use cuttle-benchmark for held-out evaluation and compare results before changing routing criteria. A smoke test cannot certify a target accuracy.
