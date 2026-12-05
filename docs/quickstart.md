# Quickstart

The full installation guide is **[install.md](install.md)**. It covers the fast
path, the manual path, cloud-only installs, multiple machines, networking,
upgrades, and troubleshooting.

The shortest path:

```bash
git clone https://github.com/saman-mb/cuttle
cd cuttle
python3 -m venv .venv && . .venv/bin/activate
pip install -e .
cuttle up
```

Then open http://localhost:8080.
