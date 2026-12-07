# Pi harness integration

Part of [cuttle harness integrations](README.md) (Claude Code, Codex, OpenCode,
and Pi).

`cuttle harness install pi` wires Pi to the cuttle gateway: a virtual
`cuttle/auto` model whose routing decisions come from the cuttle router
(`model: "auto"`), with session stickiness so tool continuations keep the
same model and prompt cache.

All policy lives in `cluster.yaml`; the extension itself is static.

## Install

```bash
cuttle harness install pi
```

Pass `--site <path>` only if your `cluster.yaml` is outside normal resolution.

Idempotent. It backs up `cuttle-router.ts`, `models.json`, and `settings.json`
before rewriting them (`*.bak-<timestamp>`), and writes:

| Path | Contents |
|---|---|
| `~/.pi/agent/cuttle-router.json` | `router_url`, `default_model`, `context_window` derived from `gateway.port` / `gateway.public_base`, `routing.tiers`, and `routing.policy` |
| `~/.pi/agent/extensions/cuttle-router.ts` | the router extension |
| `~/.pi/agent/models.json` | merges the `gateway` provider (one model entry per `models:` key) |
| `~/.pi/agent/settings.json` | sets the default to `cuttle/auto` (disable with `--no-set-default`) |

Other flags: `--dry-run` (print actions, write nothing), `--pi-agent-dir`
(non-default Pi install). `cuttle harness uninstall pi` restores the latest
backup of `cuttle-router.json` and the extension, or removes them if there is
no backup. It leaves `models.json` and `settings.json` alone — remove the
`gateway` provider or the default there yourself if you want them gone.

Restart Pi or start a new session, then select `cuttle/auto` (or rely on the
default).

## How routing works

1. On each turn the extension posts the conversation to the cuttle router's
   `/route` endpoint.
2. The router classifies the prompt — via the `decisioning:` model when
   configured, otherwise a length + keyword heuristic — picks a tier from
   `routing.tiers`, and preflights its candidates against the controller
   (load, make room, or refuse).
3. The extension sends the turn to the returned model through the gateway.
   If the router is unreachable it falls back to `default_model`.
4. Tool continuations reuse the previous model for session stickiness.

Routing decisions come from the router alone; router health reports
`down (heuristic fallback)` when the `decisioning:` model is unavailable. If
`classifier:` is configured, install also registers that model with Pi's
classifier slot — it has no effect on routing.
