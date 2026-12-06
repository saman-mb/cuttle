"""Nodes: label-based placement selection and join tokens."""
import time

import pytest

from cuttle.nodes import issue_join_token, match_hosts, verify_join_token
from cuttle.schema import load_and_validate


CLUSTER = """
version: 2
name: nodes-test
hosts:
  bigbox:
    os: linux
    memory_gb: 128
    labels: {gpu: vulkan, role: heavy}
    backend:
      llama_swap: {gateway_url: "http://10.0.0.9:8080/v1"}
  laptop:
    os: macos
    memory_gb: 32
    labels: {gpu: apple, role: light}
    backend:
      ollama: {gateway_url: "http://127.0.0.1:11434/v1"}
models:
  big-model:
    memory_gb: 60
    placements:
      - select: {gpu: vulkan, memory_gb: ">=96"}
        backend: llama_swap
        model_id: big
  small-model:
    memory_gb: 2
    placements:
      - select: {role: light}
        backend: ollama
        model_id: small
routing:
  tiers: {normal: [small-model], heavy: [big-model]}
  fallbacks: {}
  policy: {default_tier: normal}
"""


@pytest.fixture()
def site(tmp_path):
    path = tmp_path / "cluster.yaml"
    path.write_text(CLUSTER)
    return load_and_validate(str(path))


def test_select_matches_hosts_by_exact_label(site):
    hosts = match_hosts(site, {"gpu": "vulkan"})
    assert hosts == ["bigbox"]


def test_select_supports_numeric_comparisons(site):
    hosts = match_hosts(site, {"memory_gb": ">=96"})
    assert hosts == ["bigbox"]
    hosts = match_hosts(site, {"memory_gb": "<64"})
    assert hosts == ["laptop"]


def test_select_requires_all_labels_to_match(site):
    hosts = match_hosts(site, {"gpu": "vulkan", "role": "light"})
    assert hosts == []


def test_join_token_roundtrip(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    token = issue_join_token()
    assert token.startswith("cuttle-join-")
    assert verify_join_token(token)


def test_join_token_is_single_use(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    token = issue_join_token()
    assert verify_join_token(token)
    assert not verify_join_token(token)  # consumed


def test_join_token_expires(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    token = issue_join_token(ttl_seconds=-1)
    assert not verify_join_token(token)


def test_join_token_rejects_garbage(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    assert not verify_join_token("cuttle-join-forged")


# ── join handshake: config mutation + slice extraction ────────────────


def test_apply_node_writes_into_cluster_yaml(tmp_path):
    from cuttle.nodes import apply_node

    path = tmp_path / "cluster.yaml"
    path.write_text(CLUSTER)
    apply_node(
        str(path),
        name="framework2",
        entry={
            "os": "linux",
            "memory_gb": 64,
            "labels": {"gpu": "vulkan"},
            "backend": {"ollama": {"gateway_url": "http://10.0.0.99:11434/v1"}},
        },
    )
    site = load_and_validate(str(path))
    assert "framework2" in site.hosts
    assert site.hosts["framework2"]["labels"] == {"gpu": "vulkan"}
    # idempotent: applying again does not duplicate or fail
    apply_node(
        str(path),
        name="framework2",
        entry={
            "os": "linux",
            "memory_gb": 64,
            "labels": {"gpu": "vulkan"},
            "backend": {"ollama": {"gateway_url": "http://10.0.0.99:11434/v1"}},
        },
    )
    site = load_and_validate(str(path))
    assert len(site.hosts) == 3


def test_slice_for_node_returns_its_backends(tmp_path):
    from cuttle.nodes import slice_for_node

    path = tmp_path / "cluster.yaml"
    path.write_text(CLUSTER)
    site = load_and_validate(str(path))
    sl = slice_for_node(site, "laptop")
    assert sl["node"] == "laptop"
    assert "ollama" in sl["backends"]
    assert sl["backends"]["ollama"]["gateway_url"].startswith("http://127.0.0.1")
    assert slice_for_node(site, "nonexistent") is None


def test_remove_node_rewrites_config_safely(tmp_path):
    from cuttle.nodes import remove_node

    path = tmp_path / "cluster.yaml"
    path.write_text(CLUSTER)
    # removing the only role:light host would strand small-model → refusal
    with pytest.raises(ValueError) as exc:
        remove_node(str(path), "laptop")
    assert "small-model" in str(exc.value)
    # a node with no dependents removes cleanly
    from cuttle.nodes import apply_node

    apply_node(
        str(path),
        name="spare",
        entry={"os": "linux", "memory_gb": 16, "backend": {"ollama": {"gateway_url": "http://127.0.0.1:11434/v1"}}},
    )
    remove_node(str(path), "spare")
    site = load_and_validate(str(path))
    assert "spare" not in site.hosts


# ── agent server + join handshake ─────────────────────────────────────


def _run(coro):
    import asyncio

    return asyncio.run(coro)


def test_agent_server_gates_every_endpoint_with_token():
    from aiohttp.test_utils import TestClient, TestServer

    from cuttle.agent import make_agent_app

    async def go():
        app = make_agent_app(token="t-123", fingerprint=lambda: {"os": "macos", "memory_gb": 64})
        async with TestClient(TestServer(app)) as client:
            r = await client.get("/fingerprint")
            assert r.status == 401
            r = await client.get("/fingerprint", headers={"X-Cuttle-Token": "wrong"})
            assert r.status == 401
            r = await client.get("/fingerprint", headers={"X-Cuttle-Token": "t-123"})
            assert r.status == 200
            data = await r.json()
            assert data["os"] == "macos"
            r = await client.get("/healthz")  # liveness probe stays open
            assert r.status == 200

    _run(go())


def test_handle_join_verifies_token_and_dials_back(tmp_path, monkeypatch):
    from cuttle.nodes import handle_join, issue_join_token

    monkeypatch.setenv("HOME", str(tmp_path))
    cluster = tmp_path / "cluster.yaml"
    cluster.write_text(CLUSTER)
    token = issue_join_token()

    def dial_ok(url):
        return True

    def dial_fail(url):
        return False

    body = {
        "token": token,
        "name": "newnode",
        "advertise_url": "http://10.0.0.99:8100",
        "entry": {"os": "linux", "memory_gb": 64, "backend": {"ollama": {"gateway_url": "http://127.0.0.1:11434/v1"}}},
    }
    code, payload = handle_join(str(cluster), body, dial_ok)
    assert code == 200, payload
    assert payload["slice"]["node"] == "newnode"
    site = load_and_validate(str(cluster))
    assert "newnode" in site.hosts

    # bad token
    code, payload = handle_join(str(cluster), {**body, "token": "cuttle-join-forged", "name": "x"}, dial_ok)
    assert code == 401

    # dial-back failure → no half-joined node
    code, payload = handle_join(
        str(cluster),
        {
            **body,
            "token": issue_join_token(),
            "name": "halfjoined",
        },
        dial_fail,
    )
    assert code == 503
    assert "cannot reach" in str(payload).lower()
    site = load_and_validate(str(cluster))
    assert "halfjoined" not in site.hosts
