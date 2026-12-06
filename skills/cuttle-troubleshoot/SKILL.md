---
name: cuttle-troubleshoot
description: Diagnose a broken or misbehaving cuttle cluster — use when the gateway errors, models won't load, backends show down, or the user reports the cluster feels broken.
---

# cuttle troubleshooting

Work symptom → cause → fix. Read commands are always safe.

## Quick triage

```bash
cuttle status
cuttle doctor cluster.yaml
curl -s localhost:4000/healthz | jq .   # decisioning: "up" / "down (heuristic fallback)" / "heuristic"
```

## Symptom table

| Symptom | Likely cause | Fix |
|---|---|---|
| `port 4000/4001/8099 in use by another process` | Another server owns the port (a stale child, a foreign app) | `cuttle down` first; if it persists, find the owner (`lsof -nP -iTCP:<port>`) — never kill what you didn't start; change `gateway.port`/`litellm_port`/`controller_port` in cluster.yaml instead |
| `litellm is not installed` / callback import error | Standalone `litellm` binary missing or missing callback extra | `uv tool install 'litellm[proxy]'` (add `--with 'langfuse>=4.7,<5'` if `litellm_settings` uses `langfuse`) |
| `cuttle-litellm down` but `:4001` answers | Stale meta after a manual kill | `cuttle down && cuttle up` — adoption fixes the record |
| 401 from the gateway | Key mismatch (fresh installs generate a random `sk-cuttle-…` key in cluster.yaml) | Read `gateway.master_key` from cluster.yaml; don't hardcode `sk-local-gateway` |
| Supervised engine "failed during startup" | Command/binary/model problem | Read `~/.cuttle/run/<host>-<backend>.log` tail; the error carries it |
| `down (heuristic fallback)` on decisioning | Decisioning model unreachable | Routing still works (heuristic). Check `decisioning.base_url`/model; for cloud check the api_key_env |
| Backend `down` that should be up | Engine not running (or machine off) | For supervised: expected until first request. For others: start the engine, cuttle adopts it |
| `model` memory exceeds host ceiling | `memory_gb` in cluster.yaml is wrong | Fix the value — the refusal at selection time is the guard working |
| Half the fleet missing in `status` | Wrong directory (commands use ./cluster.yaml or the recorded cluster) | Run from the cluster dir, or check `~/.cuttle/cluster-path` |

## Log locations

- Daemon + children: `~/.cuttle/logs/`, `~/.cuttle/run/<child>.log`
- Supervised engines: `~/.cuttle/run/<host>-<backend>.log`
- Router decisions: `/tmp/cuttle-decisions.jsonl` (or `$CUTTLE_DECISION_LOG`)

## Recovery patterns

- **Everything weird at once:** `cuttle down && cuttle up` (seconds; engines
  keep serving — a restart never reloads model weights).
- **Daemon dead, engines alive:** correct state; engines are detached by
  design. `cuttle up` re-adopts them.
- **Service gone after reboot:** `cuttle daemon install` (launchd/systemd;
  Linux needs `loginctl enable-linger`).

## Escalation facts to gather

`cuttle doctor` output, the tail of the relevant log, `cuttle status`, and
the exact command + error. Don't guess past the symptom table — report what
you found instead.
