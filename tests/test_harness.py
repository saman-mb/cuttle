import json
from pathlib import Path

from llmcluster.harness import install_pi, uninstall_pi, pi_config
from llmcluster.schema import load_and_validate

ROOT = Path(__file__).resolve().parents[1]


def _site():
    return load_and_validate(str(ROOT / "examples" / "single-mac" / "site.yaml"))


def test_pi_config_is_thin():
    """The Pi config should only contain router_url, default_model, context_window."""
    cfg = pi_config(_site())
    assert "router_url" in cfg
    assert "default_model" in cfg
    assert cfg["default_model"] in ("glm-4.7-flash", "qwen4-35b")
    # Thin client: no tiers, no preflight, no wait_ms, no criteria
    assert "tiers" not in cfg
    assert "preflight" not in cfg
    assert "wait_ms" not in cfg


def test_install_pi(tmp_path: Path):
    (tmp_path / "models.json").write_text(
        json.dumps({"providers": {"other": {"models": []}}}), encoding="utf-8"
    )
    result = install_pi(_site(), pi_agent_dir=tmp_path)
    assert (tmp_path / "llmcluster-router.json").exists()
    assert (tmp_path / "extensions" / "llmcluster-router.ts").exists()
    assert result["virtual_model"] == "llmcluster/auto"

    # Config is thin
    config = json.loads((tmp_path / "llmcluster-router.json").read_text(encoding="utf-8"))
    assert "router_url" in config
    assert "tiers" not in config

    # Models registry has gateway + classifier
    models = json.loads((tmp_path / "models.json").read_text(encoding="utf-8"))
    providers = models["providers"]
    assert "other" in providers
    assert any(m["id"] == "qwen4-35b" for m in providers["gateway"]["models"])
    assert any(
        m.get("type") == "classifier" for m in providers["llama.cpp"]["models"]
    )

    # Settings default
    settings = json.loads((tmp_path / "settings.json").read_text(encoding="utf-8"))
    assert settings["defaultProvider"] == "llmcluster"
    assert settings["defaultModel"] == "auto"


def test_install_pi_dry_run(tmp_path: Path):
    result = install_pi(_site(), pi_agent_dir=tmp_path, dry_run=True)
    assert result["dry_run"] is True
    assert not (tmp_path / "llmcluster-router.json").exists()


def test_uninstall_pi(tmp_path: Path):
    install_pi(_site(), pi_agent_dir=tmp_path)
    assert (tmp_path / "llmcluster-router.json").exists()

    result = uninstall_pi(pi_agent_dir=tmp_path)
    assert result["actions"], "uninstall should report actions"
    # After uninstall, files should be gone (no backup existed on first install)
    assert not (tmp_path / "llmcluster-router.json").exists()
    assert not (tmp_path / "extensions" / "llmcluster-router.ts").exists()


def test_uninstall_with_backup(tmp_path: Path):
    # First install creates the files
    install_pi(_site(), pi_agent_dir=tmp_path, set_default=False)
    # Second install creates a backup
    install_pi(_site(), pi_agent_dir=tmp_path, set_default=False)
    # Uninstall should restore the backup
    result = uninstall_pi(pi_agent_dir=tmp_path)
    assert result["actions"], "should have actions"
    assert any("restored" in a or "removed" in a for a in result["actions"])
