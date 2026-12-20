# Offline swarm compatibility

Run `cargo test --test rs_swarm_offline` for adapter contracts and
`cargo test --test rs_harness` for the loopback mock gateway. These tests
do not establish live client compatibility.

See [client compatibility](skills.md) for the skills installed by default.
Generating a worker fragment does not enable a managed queue.

Use `cuttle harness worker-plan CLIENT --pool POOL` to generate a JSON
fragment for the exact pool returned by mode resolution. This reads no
client files, installs nothing and prints no credentials. Keep the parent
model unchanged. Use the existing gateway URL with its v1 suffix and set
authentication through the client separately.

| Client | Where the fragment goes | Live gate |
|---|---|---|
| pi | Supply launch fields to the native subagent tool with a scoped task and cwd. | Verify strict worker scope and fresh context. |
| opencode | Use agent fields for a named subagent with the existing litellm provider. | Check the full pool ID survives provider parsing. |
| copilot | Merge provider and model entries into providers.json, then use agent fields in custom agent frontmatter. | Require the chosen model and verify independent wakeups. |
| droid | Register the custom model first. Verify the mapping and repeat with `--custom-id` from the local catalog to obtain agent fields. | Disable nonlocal fallback mappings and test a missing pin. |

Treat all fragments as experimental. Test two overlapping workers with
independent completion, scratch read and edit checks, every configured worker pool (including manual profiles),
cancellation and an unavailable local pool against a loopback fixture before
a live trial. Refuse deployment on any silent provider substitution. Never
test fallback against a real hosted model.

## Recovery

The coordinator owns dispatch and cancellation. The [recovery table](../../skills/cuttle-swarm/references/recovery.md)
covers stalled, partial, missing and verified results. A deadline alone
cannot distinguish an active worker from a stalled one. Never discard its
worktree or start a second writer before checking termination and the diff.
