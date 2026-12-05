"""Schema v2: cluster.yaml, decisioning block, supervised backends, labels."""
import textwrap

import pytest

from cuttle.schema import SiteError, load_and_validate


def _write(tmp_path, body: str) -> str:
    path = tmp_path / "cluster.yaml"
    path.write_text(textwrap.dedent(body))
    return str(path)


VALID_V2 = """
    version: 2
    name: v2-test
    decisioning:
      model: GLM-4.7-Flash-4bit
      base_url: http://127.0.0.1:8000/v1
    hosts:
      studio:
        os: macos
        memory_gb: 256
        labels: {gpu: apple-m5-ultra, role: heavy}
        backend:
          llama_cpp:
            kind: supervised
            gateway_url: http://127.0.0.1:8010/v1
            command: llama-server --model {model_id} --port {port}
            port: 8010
            readiness_path: /v1/models
    models:
      glm-4.7-flash:
        memory_gb: 16.5
        placements:
          - {host: studio, backend: llama_cpp, model_id: glm-4.7-flash.gguf}
    routing:
      tiers:
        trivial: [glm-4.7-flash]
        normal: [glm-4.7-flash]
      fallbacks: {}
      policy: {idle_minutes: 15, headroom_gb: 8, default_tier: normal}
"""


def test_v2_with_decisioning_and_supervised_backend_validates(tmp_path):
    site = load_and_validate(_write(tmp_path, VALID_V2))
    assert site.data["version"] == 2
    assert site.data["decisioning"]["model"] == "GLM-4.7-Flash-4bit"
    backend = site.data["hosts"]["studio"]["backend"]["llama_cpp"]
    assert backend["kind"] == "supervised"
    assert backend["command"] and backend["port"] == 8010
    assert site.data["hosts"]["studio"]["labels"]["gpu"] == "apple-m5-ultra"


def test_decisioning_without_model_is_rejected(tmp_path):
    body = VALID_V2.replace(
        "      model: GLM-4.7-Flash-4bit\n", ""
    )
    with pytest.raises(SiteError) as exc:
        load_and_validate(_write(tmp_path, body))
    assert "decisioning" in str(exc.value).lower()


def test_decisioning_requires_base_url(tmp_path):
    body = VALID_V2.replace(
        "      base_url: http://127.0.0.1:8000/v1\n", ""
    )
    with pytest.raises(SiteError):
        load_and_validate(_write(tmp_path, body))


def test_supervised_backend_requires_command_and_port(tmp_path):
    body = VALID_V2.replace(
        "            command: llama-server --model {model_id} --port {port}\n", ""
    ).replace("            port: 8010\n", "")
    with pytest.raises(SiteError) as exc:
        load_and_validate(_write(tmp_path, body))
    assert "command" in str(exc.value).lower()


def test_v1_still_validates_for_migration(tmp_path):
    body = textwrap.dedent("""
        version: 1
        name: v1-test
        hosts:
          studio:
            os: macos
            memory_gb: 256
            backend:
              llama_cpp:
                gateway_url: http://127.0.0.1:8010/v1
        models:
          glm-4.7-flash:
            memory_gb: 16.5
            placements:
              - {host: studio, backend: llama_cpp, model_id: glm-4.7-flash.gguf}
        routing:
          tiers:
            trivial: [glm-4.7-flash]
            normal: [glm-4.7-flash]
          fallbacks: {}
          policy: {idle_minutes: 15, headroom_gb: 8, default_tier: normal}
    """)
    site = load_and_validate(_write(tmp_path, body))
    assert site.data["version"] == 1
