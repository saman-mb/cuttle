# Quickstart

The full installation guide is **[install.md](install.md)**. It covers the fast
path, the manual path, cloud-only installs, multiple machines, networking,
upgrades, and troubleshooting.

The shortest path:

```bash
git clone https://github.com/saman-mb/cuttle
cd cuttle
cargo install --path . --root ~/.local
uv tool install 'litellm[proxy]'   # add --with 'langfuse>=4.7,<5' if Langfuse callbacks are enabled
cuttle up --init
```

Then open http://localhost:8080.
