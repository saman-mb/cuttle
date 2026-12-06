"""Probe output must always be a valid starter site."""
from cuttle.probe import starter_site
from cuttle.schema import Site, validate_site


def _valid(info):
    site = starter_site(info)
    return site, validate_site(Site(path="site.yaml", data=site))


def test_no_backends_still_validates():
    site, errors = _valid({"os": "linux", "chip": "x", "memory_gb": 32, "backends": {}, "models": {}})
    assert errors == []
    assert "replace-me" in site["models"]


def test_ollama_models_are_included_without_model_file():
    site, errors = _valid({
        "os": "linux", "chip": "x", "memory_gb": 32,
        "backends": {"ollama": "http://localhost:11434"},
        "models": {"ollama": [{"id": "llama3.2:latest", "size_gb": 2.0}]},
    })
    assert errors == []
    assert "llama3.2:latest" in site["models"]
    assert site["models"]["llama3.2:latest"]["placements"][0]["backend"] == "ollama"


def test_llama_swap_starter_gets_model_file_placeholder():
    site, errors = _valid({
        "os": "linux", "chip": "x", "memory_gb": 64,
        "backends": {"llama_swap": "http://localhost:8080"},
        "models": {"llama_swap": [{"id": "muse", "size_gb": 17}]},
    })
    assert errors == []
    placement = site["models"]["muse"]["placements"][0]
    assert placement["model_file"].endswith("muse.gguf")


def test_probe_uses_docker_host_for_containers():
    site = starter_site({
        "os": "darwin", "chip": "m", "memory_gb": 64,
        "backends": {"omlx": "http://127.0.0.1:8000"},
        "models": {"omlx": [{"id": "m", "size_gb": 2}]},
    }, docker=True)
    assert site["hosts"]["primary"]["backend"]["omlx"]["control_url"] == "http://host.docker.internal:8000"


def test_probe_native_uses_loopback():
    site = starter_site({
        "os": "darwin", "chip": "m", "memory_gb": 64,
        "backends": {"omlx": "http://127.0.0.1:8000"},
        "models": {"omlx": [{"id": "m", "size_gb": 2}]},
    }, docker=False)
    assert site["hosts"]["primary"]["backend"]["omlx"]["control_url"] == "http://127.0.0.1:8000"


def test_tiers_are_populated_from_model_sizes():
    site, errors = _valid({
        "os": "linux", "chip": "x", "memory_gb": 64,
        "backends": {"generic": "http://localhost:8000"},
        "models": {"generic": [
            {"id": "small", "size_gb": 2},
            {"id": "mid", "size_gb": 10},
            {"id": "big", "size_gb": 40},
        ]},
    })
    assert errors == []
    assert site["routing"]["tiers"]["trivial"] == ["small"]
    assert site["routing"]["tiers"]["heavy"] == ["big"]