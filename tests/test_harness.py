import json
from pathlib import Path

from llmcluster.harness import install_pi, router_config
from llmcluster.schema import load_and_validate

ROOT = Path(__file__).resolve().parents[1]


def _site():
    return load_and_validate(str(ROOT / "examples" / "single-mac" / "site.yaml"))


def test_router_config_is_site_driven():
    cfg = router_config(_site())
    assert cfg["tier_order"] == ["trivial", "normal", "heavy"]
    assert cfg["tiers"]["trivial"][0] == {"provider": "gateway", "id": "glm-4.7-flash"}
    assert cfg["classifier"]["id"] == "ggml-org/Kev-9B-GGUF:Q8_0"
    assert cfg["preflight"]["normal"] == "ensure"
    assert cfg["wait_ms"]["normal"] == 6000


def test_install_pi(tmp_path: Path):
    (tmp_path / "models.json").write_text(
        json.dumps({"providers": {"other": {"models": []}}}), encoding="utf-8"
    )
    result = install_pi(_site(), pi_agent_dir=tmp_path)
    assert (tmp_path / "llmcluster-router.json").exists()
    assert (tmp_path / "extensions" / "llmcluster-router.ts").exists()
    assert result["virtual_model"] == "llmcluster/auto"

    models = json.loads((tmp_path / "models.json").read_text(encoding="utf-8"))
    providers = models["providers"]
    assert "other" in providers
    assert any(m["id"] == "qwen4-35b" for m in providers["gateway"]["models"])
    assert any(
        m.get("type") == "classifier" for m in providers["llama.cpp"]["models"]
    )

    settings = json.loads((tmp_path / "settings.json").read_text(encoding="utf-8"))
    assert settings["defaultProvider"] == "llmcluster"
    assert settings["defaultModel"] == "auto"


def test_install_pi_dry_run(tmp_path: Path):
    result = install_pi(_site(), pi_agent_dir=tmp_path, dry_run=True)
    assert result["dry_run"] is True
    assert not (tmp_path / "llmcluster-router.json").exists()


def test_install_pi_backs_up_existing(tmp_path: Path):
    install_pi(_site(), pi_agent_dir=tmp_path)
    result = install_pi(_site(), pi_agent_dir=tmp_path, set_default=False)
    assert result["backups"], "second install should back up existing files"
