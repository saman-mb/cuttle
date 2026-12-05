"""site.yaml editing: validation, backups, change detection."""
from pathlib import Path

import pytest

from llmcluster.dashboard.config import (
    ConfigError,
    dump_config,
    parse_and_validate,
    read_config,
    structure_changed,
    write_config,
)

ROOT = Path(__file__).resolve().parents[1]
SITE = ROOT / "examples" / "single-mac" / "site.yaml"


def test_read_and_validate_example():
    cfg = read_config(str(SITE))
    assert cfg["data"]["version"] == 1
    assert "yaml" in cfg


def test_invalid_yaml_is_rejected():
    with pytest.raises(ConfigError) as exc:
        parse_and_validate(str(SITE), "version: [unclosed")
    assert "YAML parse error" in str(exc.value)


def test_unknown_model_reference_is_rejected():
    cfg = read_config(str(SITE))
    data = cfg["data"]
    data["routing"]["tiers"]["normal"] = ["does-not-exist"]
    with pytest.raises(ConfigError) as exc:
        parse_and_validate(str(SITE), dump_config(data))
    assert "unknown model" in str(exc.value)


def test_write_keeps_backup(tmp_path):
    target = tmp_path / "site.yaml"
    target.write_text(SITE.read_text())
    backup = write_config(str(target), target.read_text() + "\n# edited\n")
    assert backup and Path(backup).exists()
    assert "# edited" in target.read_text()


def test_structure_changed_detects_models_but_not_tiers(tmp_path):
    old = read_config(str(SITE))["data"]
    new = read_config(str(SITE))["data"]
    new["routing"]["tiers"]["normal"] = []
    assert not structure_changed(old, new)

    new = read_config(str(SITE))["data"]
    new["models"]["extra"] = {"memory_gb": 1, "cloud": True, "cloud_params": {"model": "x", "api_base": "http://x"}}
    assert structure_changed(old, new)
