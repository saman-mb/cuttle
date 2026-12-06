# Quickstart

The full guide is **[install.md](install.md)** — manual install, multiple
machines, day-2 operations, upgrades, uninstall, and troubleshooting.

The shortest path to a working gateway:

```bash
cargo install cuttle-local-llm --root ~/.local   # binary is `cuttle`; ~/.local/bin must be on PATH
uv tool install 'litellm[proxy]'         # the only Python component; cuttled supervises it
cuttle up --init
```

From a clone instead: `git clone https://github.com/saman-mb/cuttle && cd cuttle && cargo install --path . --root ~/.local`.

`cuttle up` prints the gateway URL and the generated master key. Point any
OpenAI-compatible client at `http://localhost:4000/v1` — or watch the fleet
in `cuttle top`.

The web dashboard is optional and not started by `up`: run
`cuttle dashboard` for it on `http://localhost:8080`.
