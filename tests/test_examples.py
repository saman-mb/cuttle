"""Every shipped example cluster validates and renders."""
from pathlib import Path

import pytest

from cuttle.render import render_all
from cuttle.schema import SiteError, load_and_validate

ROOT = Path(__file__).resolve().parents[1]
EXAMPLES = ROOT / "examples"


@pytest.fixture(params=sorted(EXAMPLES.glob("*/cluster.yaml")), ids=lambda p: p.parent.name)
def cluster_path(request) -> Path:
    return request.param


def test_example_validates(cluster_path):
    site = load_and_validate(str(cluster_path))
    assert site.data["version"] == 2


def test_example_renders(cluster_path, tmp_path):
    site = load_and_validate(str(cluster_path))
    written = render_all(site, str(tmp_path))
    assert (tmp_path / "litellm.yaml").exists()
    assert (tmp_path / "controller.json").exists()
    assert len(written) >= 4


def test_no_stray_site_yaml_names_left():
    assert not list(EXAMPLES.glob("*/site.yaml"))
