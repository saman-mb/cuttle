# Quickstart

The full installation guide is **[install.md](install.md)**. It covers the fast
path, the manual path, cloud-only installs, multiple machines, networking,
upgrades, and troubleshooting.

The shortest path:

```bash
git clone https://github.com/saman-mb/local-llm-cluster
cd local-llm-cluster
python3 -m venv .venv && . .venv/bin/activate
pip install -e .
llmcluster up
```

Then open http://localhost:8080.
