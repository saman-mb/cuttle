# Security

## Reporting

Open a private security advisory on GitHub, or email the maintainer listed in
`Cargo.toml`. Do not open a public issue for exploitable problems.

## Design

- The controller binds to `127.0.0.1` by default. It has **no authentication**:
  it is a local control plane. Do not expose it to a LAN or the internet
  without an authenticating reverse proxy.
- Backend admin APIs (oMLX `/admin/api/*`) are also unauthenticated by default
  on loopback. Keep them loopback-only.
- LiteLLM is the only service intended to receive remote traffic; run it
  behind Tailscale or a private network, never a public port.
- The repo never stores API keys. Use `.env` / environment variables.
- Model paths in `cluster.yaml` are operator-controlled. Do not accept
  `cluster.yaml` from untrusted users.

## Known limitations

- The controller does not authenticate callers.
- The controller executes no shell commands today (llama-swap rendering is
  config-only); future process adapters must avoid `shell=True` and validate
  paths.
