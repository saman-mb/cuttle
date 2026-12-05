"""Cloud-only sites validate and render without hosts."""
from llmcluster.render import render_litellm
from llmcluster.schema import Site, validate_site


def _cloud_site():
    return Site(
        path="site.yaml",
        data={
            "version": 1,
            "hosts": {},
            "models": {
                "cloud-x": {
                    "cloud": True,
                    "cloud_params": {
                        "model": "x",
                        "api_base": "https://example.invalid/v1",
                        "api_key_env": "X_KEY",
                    },
                }
            },
            "routing": {"tiers": {"normal": ["cloud-x"]}},
        },
    )


def test_cloud_only_site_validates():
    assert validate_site(_cloud_site()) == []


def test_cloud_only_site_renders_litellm():
    rendered = render_litellm(_cloud_site())
    assert rendered["model_list"][0]["model_name"] == "cloud-x"
