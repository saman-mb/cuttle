# Harness integrations

For instructions on installing skills, see [client compatibility](skills.md). Skills, gateway adapters and managed workers have separate requirements.

`cuttle harness install` wires your coding harnesses to the cuttle gateway in
one command — no manual URLs, no copied API keys, no hand-edited config files.

Every harness integration follows the same rules:

1. **Detect** what is installed on this machine.
2. **Merge only** the cuttle provider/keys — every other setting, provider,
   hook, and comment stays untouched.
3. **Back up** before mutating (only when a change is actually written).
4. **Verify** the gateway responds on `/v1/models` with the configured key.
5. **Idempotent** — running `cuttle harness install` twice is a clean no-op
   and creates no duplicate backups.

## Supported harnesses

| Target | Harness | Detection | Config file touched | What cuttle merges |
|---|---|---|---|---|
| `claude` (alias `claude-code`) | Claude Code | `claude` on `PATH` or `~/.claude/` | `~/.claude/settings.json` | `env.ANTHROPIC_BASE_URL` (`http://127.0.0.1:<port>`), `env.ANTHROPIC_AUTH_TOKEN`, `env.ANTHROPIC_MODEL` (`auto`), `env.ANTHROPIC_DEFAULT_HAIKU_MODEL` |
| `codex` | Codex | `codex` on `PATH` or `~/.codex/` | `~/.codex/config.toml` | `[model_providers.cuttle]` (`base_url = "http://127.0.0.1:<port>/v1"`, `wire_api = "responses"`, `requires_openai_auth = false`, `http_headers` with Bearer token) |
| `opencode` | OpenCode | `~/.config/opencode/opencode.json` | `~/.config/opencode/opencode.json` | `provider.litellm` pointing at `http://localhost:<port>/v1` (`model: "auto"`) |
| `pi` | Pi | `~/.pi/agent`, `PI_CODING_AGENT_DIR` or `--pi-agent-dir` | `~/.pi/agent/{cuttle-router.json,extensions/cuttle-router.ts,models.json,settings.json}` | Virtual `cuttle/auto` model + router extension ([details](pi.md)) |

Cuttle's router serves `model: "auto"` across OpenAI Chat Completions
(`/v1/chat/completions`), OpenAI Responses (`/v1/responses`), and Anthropic
Messages (`/v1/messages`).

## Commands

```bash
cuttle harness install              # configure every detected harness
cuttle harness install claude       # configure one target: claude | codex | opencode | pi | all
cuttle harness install --dry-run    # preview actions without writing anything
cuttle harness status               # show detection and configuration state for all four
cuttle harness uninstall            # remove cuttle entries from all harnesses (or pass a target)
```

Useful path/behavior overrides:

- `--site <path>` — explicit `cluster.yaml` (normally resolved automatically)
- `--claude-settings <path>` — non-default Claude Code `settings.json`
- `--codex-config <path>` — non-default Codex `config.toml`
- `--pi-agent-dir <path>` — non-default Pi agent directory
- `--no-set-default` — do not set `cuttle/auto` as Pi's default model

## Gateway master key

The key harnesses authenticate with is resolved in this order (first non-blank
source wins):

1. `CUTTLE_MASTER_KEY` environment variable
2. `~/.cuttle/master.key` (mode `0600`, the canonical file location)
3. `gateway.master_key` in `cluster.yaml` (legacy — still supported so
   existing clusters keep authenticating, but prefer the file or env var so
   secrets stay out of backed-up YAML)

Generate or replace the key with:

```bash
cuttle key rotate   # writes a fresh key to ~/.cuttle/master.key (0600)
```

`cuttle key rotate` never prints the key material. After rotating, run
`cuttle apply` and re-run `cuttle harness install` so the gateway and every
harness pick up the new key.

## Backups and uninstall

Before modifying an existing file, cuttle copies it beside the original
(`settings.json.bak-cuttle-<stamp>`, `config.toml.bak-cuttle-<stamp>`,
`opencode.json.bak-cuttle-<stamp>`, or Pi's `*.bak-<timestamp>`). Re-running
`install` when already configured makes no writes and creates no extra backup.

`cuttle harness uninstall [target]` backs up before removing only the
cuttle-owned keys/section (or restores Pi's extension/router config), leaving
all other user settings intact.

After installing, restart the harness (or start a new session) so it picks up
the updated provider, then send a prompt with `model: "auto"` (or `cuttle/auto`
in Pi).

## Swarm probe reuse

The swarm skill uses `cuttle harness readiness check` before launching disposable
workers. The coordinator must still check live health, capacity and routing on
every run. A receipt represents the coordinator's report of successful tool
probes. It neither starts a client nor certifies its availability.

Run from the same project root. Supply the lowercase client name, a nonsecret
client and extension version identifier, the resolved local pool, and read or
write access. A check returns JSON with a cache decision and a token. After
verifying a read probe and any required write probe, use `record` with the same
arguments and token. Use `invalidate` after a routing or execution failure.
See the [worker readiness checklist](../../skills/cuttle-swarm/references/readiness.md)
for the commands.

Receipts under `~/.cuttle/readiness` expire after 24 hours. Write verification
covers read access. Changing project root, pool, cluster configuration, binary,
client identity or tracked skill files forces a new check. Include custom
configuration revisions in the identity when using alternate discovery paths
or additional client overrides. Skip reuse if these cannot be determined.
Receipts contain a fingerprint, timestamp and access level. They contain no
prompts, raw client settings or credentials.

See [offline swarm compatibility](swarm-offline.md) for experimental worker
configuration fragments, acceptance checks and recovery.
