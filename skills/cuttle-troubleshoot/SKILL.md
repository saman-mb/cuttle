---
name: cuttle-troubleshoot
description: Diagnose and recover a cuttle cluster — a child is down, a port is taken, routing falls back, a model will not load, or an enrollment fails. Use when the user reports that cuttle is broken, slow, or not routing.
---

# cuttle troubleshooting

Diagnose with the CLI, change nothing until you know the cause.

## Evidence first

```bash
cuttle status --json     # hosts, children, ports, controller state (works from coordinator or worker)
cuttle doctor            # gateway, every backend, declared vs actual context
cuttle netcheck          # plain-language network diagnosis + one concrete fix per failure
cuttle model list        # what is configured, where it should run (re-probes enrolled nodes)
cuttle top --plain       # loaded models, memory, supervised pids
```

Logs live in `~/.cuttle/logs/` and `~/.cuttle/run/<child>.log`. Read them;
never restart blindly.

## Planned and returning computers

Use `cuttle node ls`. Awaiting pairing means the computer has no active
enrollment. Power it on, connect it to the home network and run
`cuttle node add --name NAME` for a fresh code. If an agent is unreachable,
check the worker's power, network and agent service before pairing again.
A queued pull needs a running coordinator and a reachable Ollama worker.
Run `cuttle node probe` after engine changes. Use `cuttle verify --json`
to identify who actually served an automatic request. For a specific
worker run `cuttle verify --host NAME --json` and check the host and
readiness result. A fallback reply cannot verify that worker.

If a paired computer is intentionally offline, leave it paired. Check
`cuttle mode capacity` for the remaining slots. When it returns, allow up
to a minute for the next controller probe. Compare `cuttle netcheck --json`
without a target, `cuttle doctor` and `cuttle status --json` on the
coordinator. A direct connection or an online agent alone cannot establish
that the controller can reach the engine.

If the terminal connects but the controller probe still fails, check the
background service's network permissions and executable identity, especially
after an upgrade. Follow the reported remedy. Preserve enrollment and let
active work finish before restarting any service. For an existing coordinator
login service, `cuttle down` followed by `cuttle daemon install` tests a
service startup. Recheck the controller's backend error, host health and
`cuttle mode capacity`. An unavailable controller or missing probe leaves
service access unverified.

## Symptoms → action

- **`cuttle up` says no inference engine detected.** Install one
  (`cuttle engine install` for llama.cpp, the vendor installer for Ollama or
  LM Studio). Register an engine and model before starting.
- **Port 4000 / 4001 / 8099 in use.** Another server owns it. Change
  `gateway.port`, `litellm_port` or `controller_port`, then `cuttle up`.
  Do not kill the other process.
- **A backend is unreachable.** Start that engine, or run `cuttle netcheck` to
  see whether the failure is a missing route, different subnet / AP isolation,
  a firewall refusing the port, Tailscale down, or DNS. Supervised backends
  show `on demand` and start on first use — that is correct, not an error.
- **Engine started on a worker after join is missing.** Run `cuttle node probe`
  or `cuttle model list` — enrolled nodes are re-probed automatically
  (including non-default/odd ports). Ensure the worker agent is running via
  `cuttle agent service status`.
- **`doctor` reports an engine context smaller than declared.** Compare the
  per-slot context of the loaded model with its placement. Check for a shared
  allocation, parallel slots and inherited launch flags. A cold model leaves
  its actual limit unverified. Set a conservative per-request limit or, if
  memory allows, resize the engine when idle. Validate the change and repeat
  `cuttle doctor` with the model serving. Recheck the client's advertised limit.
- **`409 busy`.** Live requests hold the model or the memory. Retry later, or
  route to another model. Report it — do not work around it.
- **A model will not fit.** The placement's `memory_gb` exceeds the host's
  ceiling. Correct `memory_gb` or choose another host; do not force.
- **A config change had no effect.** `cuttle reload` reloads the controller and
  router only. Model, placement, host, or fallback changes live in the rendered
  litellm config, so they need `cuttle apply` (re-render + restart children).
- **`cuttle down` seems to do nothing.** It stops the supervisor first now;
  if children reappear, check that no old `cuttle daemon run` is still alive.
  Never kill children by pid.
- **Routing keeps switching models.** Check that a solo model's fallbacks are
  across available placements and check that `num_retries` is low enough
  raised. A cold load plus a retry is a swap storm.
- **Enrollment fails (`cuttle join`).** First run `cuttle netcheck` (or
  `cuttle netcheck <coordinator-host>`) — it names the exact cause (no default
  route, different subnet / AP isolation, firewall refusing port, Tailscale
  down, or DNS) with one concrete fix. The pairing code is single-use and
  expires in 10 minutes: issue a fresh one with `cuttle node add`, then run
  `cuttle join <CODE>` (pass `--coordinator <url>` only if discovery cannot
  cross networks). `join` installs and starts the agent service itself and
  prints `worker ready`; check it with `cuttle agent service status`, and
  rerun `cuttle agent service install` only if the service was skipped or
  removed.
- **Worker `cuttle status` cannot reach the coordinator.** Run `cuttle netcheck`
  on the worker (it reads the enrolled coordinator URL from
  `~/.cuttle/agent/node.json`) and check `cuttle agent service status`.
- **Harness cannot reach the gateway or key is rejected.** Run
  `cuttle harness status`, verify the gateway is up (`cuttle status`), and
  re-run `cuttle harness install` (idempotent; merges only cuttle keys and
  verifies the gateway for installed clients).
- **The gateway does not answer.** `cuttle status`; if children are down,
  `cuttle up`. If it is up but slow, check `cuttle top --plain` for a backend
  stuck loading.
- **A decisioning model is down.** Routing still works on the heuristic; no
  action required unless the user wants classifier accuracy back.

## Recovery

```bash
cuttle down                   # stop children; engines keep running by design
cuttle up                     # adopt or restart; re-renders config
cuttle daemon install         # refresh the coordinator user service after a binary upgrade
cuttle agent service install  # refresh the worker agent user service after a binary upgrade
```

Never delete `cluster.yaml` to "reset" — it is the user's cluster. Back it up
first. Never remove model files or engine configs.

## Worker routing

Check `cuttle mode status`, `cuttle status --json` and `cuttle top --plain`. For missing slots inspect the active profile's hosts, pool membership, memory, context and backend health. Let requests drain before a mode switch. If classification falls back, check the configured endpoint supports the selected method and returns a known tier. Never evict active models to load a classifier.

## Client and worker readiness

When installing, upgrading, auditing or diagnosing a client or worker, follow the [shared readiness checklist](../cuttle-setup/references/readiness.md). Verify skill discovery, enrollment, provider selection and a real client request before declaring a harness ready. Preserve local customizations.
