# Which clients can use Cuttle skills?

The installer answers three separate questions.

- **Discovery** means the client can find the [Agent Skills](https://agentskills.io/specification) files. Setup, Admin, Benchmark and Troubleshoot require permission to invoke the installed CLI. A remote workspace needs its own installation.
- **Gateway** means Cuttle ships a [configuration adapter](README.md). A user can also configure a compatible client independently. Installing skills leaves the provider and default model unchanged.
- **Managed Swarm** means Cuttle can keep the coordinator on its selected provider while delegating through native workers pinned to a local pool. It requires independent completion, verification, cancellation and recovery. A client having subagents alone is insufficient.

**Pi is the only managed target in this build.** With Pi, Codex and OpenCode on the same machine, the four common skills live once under `~/.agents/skills`. Only the Swarm entry lives under `~/.pi/agent/skills`. Codex and OpenCode can keep using the common skills without advertising an unavailable workflow.

## Choose an installation

```sh
cuttle skills clients
cuttle skills status --json
cuttle skills install --dry-run
cuttle skills install
```

The default includes the shared directory plus the clients detected by their local configuration directories. Nothing queries credentials or contacts a model. A directory is a hint, so use explicit targets for a fresh client or a nonstandard installation.

```sh
cuttle skills install --client codex
cuttle skills install --client pi,opencode,claude --dry-run
cuttle skills install --client shared --include-dream
```

`--client` accepts repeated or comma-separated IDs. Clients sharing one directory see the same common skills. Selecting one cannot hide a shared skill from another reader. On Unix a mixed installation links Claude Code's common entries to the shared originals. A standalone private installation gets its own files. The installer respects `PI_CODING_AGENT_DIR`, `CLAUDE_CONFIG_DIR` and `HERMES_HOME`. It checks `CODEX_HOME` and `XDG_CONFIG_HOME` when finding older copies. Use absolute paths and the same environment as the client.

Use `cuttle skills list` to see every bundled skill. Use `cuttle skills status` to see expected locations and pending actions. The JSON field `current` describes the state **before** applying the plan. Check status again after installation. Refresh running clients and inspect their active skill lists for workspace overrides or duplicates. Installing a skill does not certify gateway or worker readiness.

## Discovery and managed workers

Reviewed 20 December 2026. **Shared** means the local user's `~/.agents/skills`. A version in the last column identifies a real offline discovery check. Other rows rely on upstream documentation or implementation. Configured overrides, disabled skill readers and project precedence can change discovery.

| Client ID and source | Common skills | Gateway | Managed Swarm | Evidence or limitation |
|---|---|---|---|---|
| [`pi`](https://github.com/badlogic/pi-mono/blob/main/packages/coding-agent/docs/skills.md) | Shared | Yes | Managed | Pi 1.10.0. Requires the [worker adapter](pi.md#keep-the-current-coordinator-and-use-local-workers) and [pi-subagents](https://github.com/nicobailon/pi-subagents). |
| [`codex`](https://learn.chatgpt.com/docs/build-skills) | Shared | Yes | Unsupported | CLI 0.179.0. [Custom subagents](https://learn.chatgpt.com/docs/agent-configuration/subagents) inherit the parent's provider. Changing the child model alone cannot enforce the required provider split. |
| [`opencode`](https://opencode.ai/docs/skills/) | Shared | Yes | Experimental | 2.4.2. [Agent model selection](https://opencode.ai/docs/agents/) needs a live strict-pool and lifecycle test. |
| [`claude`](https://code.claude.com/docs/en/skills) | `~/.claude/skills` | Yes | Unsupported | No Cuttle managed adapter for [these subagents](https://code.claude.com/docs/en/sub-agents). |
| [`copilot`](https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-skills) | Shared | — | Experimental | CLI [custom agents](https://docs.github.com/en/copilot/reference/custom-agents-configuration) have an offline worker plan only. |
| [`droid`](https://docs.factory.com/harness/skills) | Shared | — | Experimental | Verify [custom model mapping](https://docs.factory.com/harness/subagents) and fallback before attempting a live worker. |
| [`openclaw`](https://docs.openclaw.ai/tools/skills) | Shared | — | Unverified | 2026.11.2 with default state. Custom state can change discovery. |
| [`cline`](https://docs.cline.bot/customization/skills) | `~/.cline/skills` | — | Unverified | Uses Cline's documented personal directory. |
| [`hermes`](https://hermesagent.com/docs/user-guide/features/skills) | `~/.hermes/skills` | — | Unverified | 0.23.0 with an isolated data directory. Check external skill sources before enabling shared discovery too. |
| [`vscode`](https://code.visualstudio.com/docs/agents/reference/agent-skills-reference) | Shared | — | Unverified | Local agent skills. Other agent hosts can differ. |
| [`gemini`](https://geminicli.com/docs/cli/skills/) | Shared | — | Unverified | Local CLI with skills enabled. |
| [`cursor`](https://cursor.com/docs/context/skills), [`grok`](https://docs.grok.com/build/agents-window/skills) | Shared | — | Unverified | Local discovery does not propagate to hosted agents. |
| [`amp`](https://ampcode.com/docs/customize/skills), [`augment`](https://docs.augmentcode.com/cli/skills) | Shared | — | Unverified | Other private directories may take precedence. |
| [`crush`](https://github.com/charmbracelet/crush/blob/main/internal/config/config.go), [`goose`](https://goose-docs.ai/docs/guides/context-engineering/using-skills/), [`kilo`](https://kilo.ai/docs/customize/skills) | Shared | — | Unverified | Check effective search paths. |
| [`kimi`](https://moonshotai.github.io/kimi-cli/en/customization/skills.html), [`kiro`](https://kiro.dev/docs/skills/) | Shared | — | Unverified | Kimi may prefer `~/.config/agents/skills`. Kiro CLI requires 3.7.1 or later for shared discovery. |
| [`antigravity`](https://antigravity.google/docs/skills/), [`windsurf`](https://docs.devin.ai/desktop/devin-local/customizations) | Shared | — | Unverified | Check local edition and overrides. |
| [`openhands`](https://docs.openhands.dev/overview/skills), [`qwen`](https://github.com/QwenLM/qwen-code/blob/main/docs/users/features/skills.md) | Shared | — | Unverified | Install in the environment running the client. |
| [`roo`](https://roocodeinc.github.io/Roo-Code/features/skills/), [`warp`](https://docs.warp.dev/agents/capabilities/skills/), [`zed`](https://zed.dev/docs/ai/skills) | Shared | — | Unverified | Documented local discovery, including legacy clients. |

A dash under Gateway means there is no bundled gateway installer for that client. Unsupported describes the current Cuttle workflow. Experimental means a [worker plan](swarm-offline.md) exists for offline inspection. Unverified means no managed runtime has been established. Only managed clients receive Swarm. Native subagents may still work independently.

The offline checks used isolated homes, no inference, and the clients' own skill listings. They covered fresh and legacy installs for Pi, Codex and OpenCode, plus fresh default-state OpenClaw and isolated Hermes profiles. Earlier Pi worker trials used pi-subagents 0.90.0. Recheck the installed version, pool enforcement and recovery before relying on a different combination.

## Other clients

The [cross-client directory catalog](https://github.com/vercel-labs/skills/blob/main/docs/agents.md) had 78 IDs at review time. It describes search paths, not a runtime guarantee. The table above covers 28 of those IDs including aliases, plus VS Code. For the other 50 IDs, use the following starting points and verify discovery in the actual client. They have no managed Swarm adapter. Private and project directories in this group are never automatic installation targets.

| Reported path type | Additional IDs | Safe starting point |
|---|---|---|
| Shared | autohand-code, codestudio, command-code, deepagents, dexto, firebender, forgecode, fx, jazz, junie, kimchi, loaf, mcpjam, minimax-code, mistral-vibe, mux, pochi, posit-assistant, qoder, qoder-cn, reasonix, rovodev, sarvam-code, tabnine-cli, zcode, zencoder, zenflow | Use `--client shared` and check that a fresh session sees each common skill once. |
| Other personal directory | adal, aider-desk, astrbot, bob, codearts-agent, codebuddy, codemaker, continue, cortex, inference-sh, kode, lingma, moxby, neovate, ona, terramind, tinycloud, trae, trae-cn, universal | Check the client's documented personal directory. Stage the common set for inspection before importing it. |
| Project only | eve, promptscript, replit | Follow project policy and import the common set deliberately. |

For clients without a verified discovery path, stage the four common skills outside all search paths using `cuttle skills install --client shared --dest "$staging"`. A bare `--dest` exports **all six** for packaging. Never point a full export at a client's skill directory. Use a fresh directory. For a client that only reads conventions, such as [Aider](https://aider.chat/docs/usage/conventions.html), use `cuttle install-prompt --out setup.md` as a manual guide. Skill activation and worker dispatch remain unverified.

## Dream and project lessons

Dream is optional on every client. It needs a session that can run and verify a named local model. A client that cannot do this must skip the review. Installing it does not run it, schedule it or adjust routing.

Run `cuttle swarm history` in the same directory where the work started. The history is local to that installation and scoped to the canonical working directory. It returns up to 50 recent managed runs. Another worktree or even a different subdirectory can have its own history. No history means no run evidence.

A project may keep its own lesson format, use only a private proposal or have no lessons file. Cuttle's contributor wiki belongs to the Cuttle repository. The CLI neither copies it to downstream projects nor expects a clone of Cuttle. Dream does not apply its suggestions automatically.

## Updating and extending support

Preview the default plan first on a mixed installation. The installer recognizes known full skill trees and tracks newly installed contents. Updates back up recognized copies before replacing them. A changed reference or an unrecognized link blocks the plan. Preserve local changes before retrying. See [upgrade steps](../install.md#upgrading-an-installation-with-duplicate-skills).

To support a new client, add its discovery rules in the adapter and tests in `tests/rs_skill_clients.rs`. Keep client names, APIs, settings and private paths out of the shared skills. Check isolated discovery, mixed upgrades, single-instance loading and project overrides. To promote a worker adapter, also demonstrate a pinned local pool, independent completion, verified writes, cancellation, recovery and refusal of remote fallback. Keep an offline plan experimental until that evidence exists.
