# Pi harness integration

`llmcluster` ships a generic Pi extension that implements Kev-routed auto
selection with controller preflight. All site-specific policy comes from
`site.yaml`; the extension itself is static.

## Install

```bash
llmcluster harness install pi --site site.yaml
```

This is idempotent and backs up existing files. It writes:

| Path | Contents |
|---|---|
| `~/.pi/agent/llmcluster-router.json` | tiers, preflight modes/budgets, classifier |
| `~/.pi/agent/extensions/llmcluster-router.ts` | generic router extension |
| `~/.pi/agent/models.json` | merges the `gateway` models + classifier provider |
| `~/.pi/agent/settings.json` | sets default `llmcluster/auto` (disable with `--no-set-default`) |

Restart Pi or start a new session, then select `llmcluster/auto` (or rely on
the default).

## How routing works

1. Kev (configured under top-level `classifier:` in `site.yaml`) classifies the
   request into a tier defined in `routing.tiers`.
2. The extension walks that tier's chain.
3. For each candidate, it calls the controller with the tier's
   `routing.policy.preflight` mode and `wait_ms`:
   - `ensure` → `POST /ensure?model=…&wait_ms=…`
   - `check` → `POST /ensure?model=…&mode=check`
   - `skip` → dispatch immediately
4. The first candidate that passes is used; failures step to the next
   candidate, then up a tier.
5. Controlled by `routing.policy`:
   - `fail_open: true` — controller down does not block dispatch
   - `downgrade_confidence` — heavy→light hysteresis
   - `default_tier`, `overflow_tier`, `context_window`

Cloud models are normally `skip`; managed-elsewhere backends (llama-swap,
MTPLX) use `check`.

## Example site fragment

```yaml
classifier:
  provider: llama.cpp
  id: ggml-org/Kev-9B-GGUF:Q8_0
  base_url: http://localhost:9931/v1

routing:
  policy:
    preflight:
      trivial: ensure
      normal: ensure
      heavy: skip
    wait_ms:
      trivial: 2000
      normal: 6000
```

## Notes

- The extension registers `llmcluster/auto`; it does not overwrite another
  router extension.
- If the controller is not running, `ensure` calls fail open by default.
- Uninstall: remove the generated files and restore the `.bak-*` copies created
  by the installer.
