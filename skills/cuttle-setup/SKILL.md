---
name: cuttle-setup
description: Use when installing Cuttle, starting a home LLM cluster, connecting coding clients, choosing a model or adding computers that may be switched off or disconnected.
---

# Start a home cluster

Use the Cuttle CLI. Keep the user's engines, configuration and files intact.
Keep pairing codes and keys private. Never include them in a summary.
Check `cuttle status` first. On an enrolled worker, use `cuttle top --plain`
to check the coordinator and continue setup on that coordinator.

## First machine

1. If needed, install the binary with `cargo install cuttle-local-llm --root ~/.local`
   or use the published installer. Check `cuttle --version`. Install the bundled
   instructions with `cuttle skills install`.
2. Run `cuttle setup --dry-run --json`. For coding or reasoning, add
   `--use-case coding` or `--use-case reasoning`. Keep a suitable configured
   chat model. A recommendation is a starting point based on reported capacity.
   Use `--model ID` for an explicit model. If memory is unknown, investigate
   before installing. Avoid counting a future computer's RAM.
3. Explain the destination, proposed download, missing dependencies, routing tier
   and login service. After approval run `cuttle setup --yes` with the same
   options, dropping preview flags. Use `--no-daemon` to skip login installation.
   If a download stops, correct the cause and repeat the same request. Stop
   on busy or memory refusals. Never force an unload or change the ceiling.
4. Check `cuttle verify --json` and `cuttle status`. Report the model and host
   that answered. An online agent alone proves only reachability. If verification
   fails use `cuttle doctor` and the cuttle-troubleshoot skill.
5. Offer `cuttle connect --dry-run`. With approval run `cuttle connect` on
   the coordinator or choose a specific client listed by the command help.
   Test a short prompt in that client when available.

## Add another machine at any time

- If it is off or has no network, record it with
  `cuttle node plan game-pc --hardware "Linux, 24 GB GPU"`. During initial
  setup, `--later game-pc` also works. Continue with available computers.
  No code is needed yet. Use `cuttle node ls` to see progress.
- Ask the owner to turn it on and connect both machines to the same private
  home network over Wi-Fi or Ethernet. Avoid isolated guest networks. A
  reachable private network also works with an explicit coordinator address.
  Only offer `cuttle node wake game-pc` for a connected machine with
  Wake-on-LAN already enabled and its MAC saved with `--mac`.
- When ready run `cuttle node add --name game-pc` on the coordinator.
  Use the printed installation command or `cuttle join CODE --name game-pc`
  on the worker. Join installs the agent service. If discovery fails, use the
  printed `--coordinator` address and `cuttle netcheck`. For an expired code
  issue a new one. If enrollment was saved but service startup failed,
  follow the reported service recovery instructions.
- Start Ollama on the worker for managed pulls. Run `cuttle node probe`
  on the coordinator after engine changes. Preview
  `cuttle setup --dry-run --host game-pc` and obtain approval for the model
  before `cuttle setup --host game-pc --yes`. Other engines may require
  manual installation on the worker and registration with `cuttle model add`.
- Only with explicit approval of a specific Ollama tag, queue a download
  with `cuttle node plan game-pc --ollama TAG`. The running coordinator
  retries after pairing or reconnection. Cancel pending work with
  `cuttle node forget game-pc`. Existing enrollment and running transfers remain.
- Check `cuttle node ls` and `cuttle top --plain`. Run
  `cuttle verify --host NAME --json` for the added machine. Only report it
  ready if the result confirms that host and a successful completion.
  Automatic routing may use another machine. A fleet check with
  `cuttle verify --all --json` can load a model on each configured host.

## Design a cluster together

Run `cuttle setup --dry-run --json` first. Inspect inventory, devices, worker_candidates, `cuttle node ls` and existing placements. Only include local or enrolled machines. Explain how to pair other machines the user wants included. Treat unreachability as unknown capacity.

Ask only what discovery did not answer. Establish the user's workloads, quality and latency goals, memory to reserve for other applications, intermittent machines, download budget and privacy constraints. Offer Speed, Intelligence or both. Compare installed models first. Check current release dates and engine support before suggesting alternatives. Distinguish measured throughput from estimates. Remaining memory before cache still needs runtime, context and OS reserves.

Recommend fast, routine and deep candidates and explain the compromises. Use host lists for placement constraints. Preview routing.modes as described in docs/routing.md. Offer an optional local decision model, check the endpoint with labelled examples and compare accuracy and latency against heuristics. Obtain approval for downloads and setup changes. Never assume a classifier is installed. Verify each host and test the actual worker pool after setup.

## Automatic profile selection

Offer `cuttle mode set auto --dry-run` after checking both profiles. With Auto active, run `cuttle mode resolve --context "<swarm objective and constraints>"` once and use the returned pool and its capacity for that swarm. Cuttle classifies each worker task separately. Keep manual Speed and Intelligence available. Click Decision engine in the coordinator TUI to select a local classifier. Check for heuristic fallback after a test request.

## Client and worker readiness

When installing, upgrading, auditing or diagnosing a client or worker, follow the [shared readiness checklist](references/readiness.md). Verify skill discovery, enrollment, provider selection and a real client request before declaring a harness ready. Preserve local customizations.
