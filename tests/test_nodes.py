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
