# ruff: noqa
from __future__ import annotations

import importlib.util
import os
import re
import shutil
import subprocess
from pathlib import Path

import pytest
import yaml


ROOT = Path(__file__).resolve().parents[1]


def test_litellm_image_pins_a2a_capable_versions() -> None:
    dockerfile = (ROOT / "runtime/Dockerfile.litellm").read_text()
    assert "FROM python:3.13-slim-bookworm@sha256:ed86c82274b3c69b52fb5820f358f0bd7df0b603332063cb5c6e32bd220c3e6e" in dockerfile
    assert "ARG LITELLM_VERSION=1.100.1" in dockerfile
    assert '"a2a-sdk==1.1.2"' in dockerfile


def test_mistral_routes_do_not_fabricate_eu_region() -> None:
    catalog = yaml.safe_load((ROOT / "runtime/config/litellm.yaml.tmpl").read_text())
    offenders = []
    for model in catalog["model_list"]:
        params = model.get("litellm_params") or {}
        if not str(params.get("model") or "").startswith("mistral/"):
            continue
        if "region_name" in params:
            offenders.append(model["model_name"])
    assert not offenders, (
        f"mistral routes claim eu via inert region_name: {offenders} — "
        "LiteLLM mistral provider ignores region_name; api.mistral.ai is global; "
        "real EU needs an api_base of api.eu.mistral.ai"
    )


def test_kimi_code_routes_send_honest_identity() -> None:
    catalog = yaml.safe_load((ROOT / "runtime/config/litellm.yaml.tmpl").read_text())
    offenders = []
    for model in catalog["model_list"]:
        params = model.get("litellm_params") or {}
        if params.get("model") != "moonshot/k3":
            continue
        ua = (params.get("extra_headers") or {}).get("User-Agent")
        if ua and "claude-code" in str(ua).lower():
            offenders.append(model["model_name"])
    assert not offenders, f"kimi routes fake a Claude client identity: {offenders}"


def test_nvidia_trial_routes_stay_out_of_tier_and_fallback_routing() -> None:
    catalog = yaml.safe_load((ROOT / "runtime/config/litellm.yaml.tmpl").read_text())
    nvidia = [m["model_name"] for m in catalog["model_list"] if str(m["model_name"]).startswith("nvidia/")]
    assert nvidia, "nvidia trial routes missing — matrix labeling assumes they exist"
    routing_blob = yaml.safe_dump({k: v for k, v in catalog.items() if k != "model_list"})
    leaked = [name for name in nvidia if name in routing_blob]
    assert not leaked, f"nvidia trial routes leaked into tier/fallback routing: {leaked}"


def test_portable_litellm_catalog_preserves_the_migration_surface() -> None:
    catalog_text = (ROOT / "runtime/config/litellm.yaml.tmpl").read_text()
    catalog = yaml.safe_load(catalog_text)
    aliases = {model["model_name"] for model in catalog["model_list"]}
    assert len(aliases) >= 165
    assert {"qwen38-heretic", "minimax-m3-flash", "qwen4-35b", "circitron-defender"} <= aliases
    assert all("model_name" in model and "litellm_params" in model for model in catalog["model_list"])
    # The public catalog ships no deployment URLs.
    assert all(
        not str(model["litellm_params"].get("api_base", "")).startswith(("http://", "https://"))
        for model in catalog["model_list"]
    )
    assert catalog["general_settings"]["database_url"] == "os.environ/DATABASE_URL"


@pytest.mark.parametrize(
    ("alias", "base_var", "key_var"),
    [
        ("qwen4-35b", "NEXGATE_QWEN4_MODAL_API_BASE", "NEXGATE_QWEN36_API_KEY"),
        ("circitron-defender", "NEXGATE_DEFENDER_API_BASE", "DEFENDER_API_KEY"),
    ],
)
def test_optional_routes_require_both_settings(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, alias: str, base_var: str, key_var: str,
) -> None:
    spec = importlib.util.spec_from_file_location(
        "render_optional_routes", ROOT / "scripts/render-litellm-config.py"
    )
    render = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(render)
    monkeypatch.setattr(render, "ROOT", tmp_path)
    monkeypatch.setenv("NEXGATE_ENV_FILE", ".env.synthetic")
    config_dir = tmp_path / "runtime/config"
    config_dir.mkdir(parents=True)
    shutil.copyfile(ROOT / "runtime/config/litellm.yaml.tmpl", config_dir / "litellm.yaml.tmpl")

    base = f"https://{alias}.invalid/v1"
    settings = {base_var: base, key_var: "synthetic"}
    for omitted in (None, base_var, key_var):
        (tmp_path / ".env.synthetic").write_text(
            "".join(f"{k}={v}\n" for k, v in settings.items() if k != omitted)
        )
        assert render.main() == 0
        for filename in ("litellm.yaml", "litellm.fallback.yaml"):
            catalog = yaml.safe_load((tmp_path / "runtime/state" / filename).read_text())
            routes = [m["litellm_params"] for m in catalog["model_list"] if m["model_name"] == alias]
            if omitted:
                assert not routes
            else:
                assert [(p["api_base"], p["api_key"]) for p in routes] == [(base, "synthetic")]


def test_runtime_compose_runs_support_services_only() -> None:
    compose = yaml.safe_load((ROOT / "compose.nexgate.yaml").read_text())
    services = compose["services"]
    # The API is the launchd Rust gateway; Compose must never bring LiteLLM back.
    assert "litellm" not in services
    assert set(services) == {
        "db", "db-relay", "gateway-relay", "prometheus", "grafana", "research-agent"
    }
    assert services["prometheus"]["profiles"] == ["observability"]
    assert services["grafana"]["profiles"] == ["observability"]
    for service in ("prometheus", "grafana"):
        assert all(str(port).startswith("127.0.0.1:") for port in services[service]["ports"])
    relay = services["gateway-relay"]
    assert not relay.get("ports"), "the gateway port belongs to the launchd process"
    assert relay["networks"]["default"]["aliases"] == ["litellm"]
    # The host gateway reaches Postgres only through this loopback relay.
    assert services["db-relay"]["ports"] == ["127.0.0.1:15432:5432"]


@pytest.mark.skipif(shutil.which("docker") is None, reason="docker not available")
def test_rendered_compose_has_no_litellm_service(tmp_path: Path) -> None:
    """`docker compose config` ground truth: neither the default set nor any
    profile renders a LiteLLM service or publishes the gateway port."""
    (tmp_path / "empty.env").write_text(
        "POSTGRES_PASSWORD=ci\nRESEARCH_ARCHIVE_ENDPOINT_URL=https://ci.invalid\n"
    )
    base_env = {
        key: value
        for key, value in os.environ.items()
        if key not in ("NEXGATE_BIND_HOST", "NEXGATE_ENV_FILE", "LITELLM_HOST", "LITELLM_PORT", "LITELLM_SCHEME")
    }
    cmd = [
        "docker", "compose", "--env-file", str(tmp_path / "empty.env"),
        "-f", str(ROOT / "compose.nexgate.yaml"), "config",
    ]
    probe = subprocess.run(cmd, capture_output=True, text=True, cwd=ROOT, env=base_env)
    if probe.returncode != 0:
        pytest.skip(f"docker compose unavailable: {probe.stderr.strip()[:120]}")
    for extra in ([], ["--profile", "observability"], ["--profile", "research"]):
        rendered = subprocess.run(
            cmd[:2] + extra + cmd[2:], capture_output=True, text=True, cwd=ROOT, env=base_env,
        )
        assert rendered.returncode == 0, rendered.stderr
        services = yaml.safe_load(rendered.stdout)["services"]
        assert "litellm" not in services
        published = [
            port
            for service in services.values()
            for port in (service.get("ports") or [])
            if str(port.get("target")) == "4000"
        ]
        assert not published, f"gateway port must stay with the launchd process: {published}"


def test_private_research_service_is_opt_in_and_not_host_exposed() -> None:
    compose = yaml.safe_load((ROOT / "compose.nexgate.yaml").read_text())
    service = compose["services"]["research-agent"]
    assert service["profiles"] == ["research"]
    assert not service.get("ports") or all(
        "0.0.0.0" not in port for port in service["ports"]
    )
    # Reachability: bound to the tailnet host only, never a public interface.
    assert service["ports"] == [
        "${LUSTRO_A2A_BIND_HOST:-100.116.31.6}:${LUSTRO_A2A_PORT:-9105}:9000"
    ]
    assert service["environment"]["A2A_DB_HOST"] == "db"
    assert service["environment"]["A2A_DB_USER"]
    assert service["environment"]["RESEARCH_ARCHIVE_ENDPOINT_URL"]
    assert service["environment"]["LUSTRO_A2A_BEARER_TOKEN"]
    assert service["environment"]["TAVILY_API_KEY"]
    dockerfile = (ROOT / "runtime/Dockerfile.research-agent").read_text()
    assert "FROM python:3.13-slim-bookworm@sha256:ed86c82274b3c69b52fb5820f358f0bd7df0b603332063cb5c6e32bd220c3e6e" in dockerfile
    assert "uv sync --frozen --no-dev" in dockerfile
    assert "research_agent.a2a_service:app_from_env" in dockerfile
    assert "a2a-sdk==1.1.2" in (ROOT / "pyproject.toml").read_text()
    assert (ROOT / "runtime/migrations/001_research_a2a_tasks.sql").exists()


def test_harness_wiring_uses_portable_defaults() -> None:
    harness = (ROOT / "bin/nexgate").read_text()
    assert "127.0.0.1" in harness
    assert "tail5d39b4" not in harness
    assert "bin/nexgate restore" in (ROOT / "docs/HARNESS-INTEGRATION.md").read_text()


def test_subscription_routes_are_explicitly_disabled_in_the_example_overlay() -> None:
    example = (ROOT / ".env.nexgate.example").read_text()
    assert "NEXGATE_ENABLE_SUBSCRIPTION_ROUTES=false" in example


def test_provider_matrix_documents_every_catalog_alias() -> None:
    """The matrix is the operator-facing contract for what each route costs to
    enable; a route missing from it is a route nobody knows how to turn on."""
    catalog = yaml.safe_load((ROOT / "runtime/config/litellm.yaml.tmpl").read_text())
    documented = set(
        re.findall(r"^\| `([^`]+)` \| ", (ROOT / "docs/PROVIDER-MATRIX.md").read_text(), re.M)
    )
    aliases = {model["model_name"] for model in catalog["model_list"]}
    assert aliases == documented, (
        f"undocumented: {sorted(aliases - documented)}; stale: {sorted(documented - aliases)}"
    )


def test_minimax_m3_flash_route_is_env_parametrized() -> None:
    catalog = yaml.safe_load((ROOT / "runtime/config/litellm.yaml.tmpl").read_text())
    routes = [m for m in catalog["model_list"] if m["model_name"] == "minimax-m3-flash"]
    assert len(routes) == 1
    params = routes[0]["litellm_params"]
    assert params["model"] == "openai/MiniMax-M3.1-Flash"
    assert params["api_base"] == "os.environ/NEXGATE_MINIMAX_M3_FLASH_API_BASE"
    assert params["api_key"] == "os.environ/MINIMAX_API_KEY"
    assert routes[0]["model_info"]["context_window"] == 1000000


def test_every_fallback_target_resolves_to_a_defined_model() -> None:
    """A fallback chain naming a model that does not exist is a dead hop: the
    router skips it at the moment the primary is already failing."""
    catalog = yaml.safe_load((ROOT / "runtime/config/litellm.yaml.tmpl").read_text())
    defined = {model["model_name"] for model in catalog["model_list"]}
    router = catalog.get("router_settings", {})

    targets: set[str] = set()
    for key in ("fallbacks", "context_window_fallbacks", "content_policy_fallbacks"):
        for entry in router.get(key) or []:
            for chain in entry.values():
                targets.update(chain or [])
    targets.update(router.get("default_fallbacks") or [])

    assert targets <= defined, f"undefined fallback targets: {sorted(targets - defined)}"
    aliases = router.get("model_group_alias") or {}
    assert set(aliases.values()) <= defined, (
        f"undefined alias targets: {sorted(set(aliases.values()) - defined)}"
    )


def test_local_bielik_hook_is_inert_until_the_operator_opts_in(tmp_path: Path) -> None:
    """An operator who never set NEXGATE_BIELIK_API_BASE must not have weights
    downloaded or a llama-server started on their behalf by `make up`."""
    fakebin = tmp_path / "bin"
    fakebin.mkdir()
    for tool in ("hf", "tmux", "llama-server"):
        stub = fakebin / tool
        stub.write_text(f'#!/usr/bin/env bash\necho "INVOKED {tool} $*"\nexit 0\n')
        stub.chmod(0o755)

    env_file = tmp_path / "env"
    env_file.write_text("NEXGATE_BIELIK_API_BASE=https://replace-with-your-endpoint\n")

    result = subprocess.run(
        ["bash", str(ROOT / "scripts/local-bielik.sh")],
        env={
            "PATH": f"{fakebin}:/usr/bin:/bin",
            "HOME": str(tmp_path),
            "NEXGATE_ENV_FILE": str(env_file),
            "NEXGATE_LOCAL_STATE_DIR": str(tmp_path / "state"),
            "NEXGATE_LOCAL_LOG_DIR": str(tmp_path / "logs"),
            "NEXGATE_CHATGPT_STATE_DIR": str(tmp_path / "chatgpt"),
        },
        capture_output=True,
        text=True,
    )

    assert result.returncode == 0, result.stderr
    assert "INVOKED" not in result.stdout
    assert "skipping local server" in result.stdout


def test_render_prunes_fallback_hops_for_unconfigured_models() -> None:
    """Only model_list is filtered by configuration, so chains written for the
    full catalog must be pruned to what this deployment actually rendered."""
    spec = importlib.util.spec_from_file_location(
        "render_for_prune_test", ROOT / "scripts/render-litellm-config.py"
    )
    render = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(render)

    catalog = {
        "router_settings": {
            "default_fallbacks": ["kept", "dropped"],
            "model_group_alias": {"alias": "kept"},
            "fallbacks": [
                {"kept": ["dropped", "kept", "alias"]},
                {"dropped": ["kept"]},
                {"*": ["dropped"]},
            ],
        }
    }
    render.prune_chains(catalog, {"kept"})
    router = catalog["router_settings"]

    assert router["default_fallbacks"] == ["kept"]

    assert router["fallbacks"] == [{"kept": ["kept", "alias"]}, {"*": []}]


def test_render_prunes_complexity_router_tiers_for_unconfigured_models() -> None:
    """Tier lists and the default model point at group names; if those groups
    are absent from `model_list` the complexity router fails every call.
    Unconfigured entries must be dropped (or replaced) before the catalog
    reaches the proxy.
    """
    spec = importlib.util.spec_from_file_location(
        "render_for_complexity_prune_test", ROOT / "scripts/render-litellm-config.py"
    )
    render = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(render)
    catalog = {

        "model_list": [
            {
                "model_name": "general",
                "litellm_params": {
                    "model": "auto_router/complexity_router",
                    "complexity_router_config": {
                        "tiers": {
                            "SIMPLE": ["bielik", "nvidia/gpt-oss-20b"],
                            "MEDIUM": ["kept", "dropped"],
                            "COMPLEX": ["dropped"],
                        },
                        "tier_model_configs": {
                            "MEDIUM": [
                                {"model_name": "kept", "litellm_params": {"reasoning_effort": "medium"}},
                                {"model_name": "dropped", "litellm_params": {}},
                            ]
                        },
                        "complexity_router_default_model": "dropped",
                    },
                    "complexity_router_default_model": "dropped",
                },
            }
        ]
    }
    render.prune_chains(catalog, {"kept"})
    tiers = catalog["model_list"][0]["litellm_params"]["complexity_router_config"]["tiers"]
    assert tiers == {"MEDIUM": ["kept"]}
    cfg = catalog["model_list"][0]["litellm_params"]["complexity_router_config"]["tier_model_configs"]
    assert cfg == {"MEDIUM": [{"model_name": "kept", "litellm_params": {"reasoning_effort": "medium"}}]}
    assert catalog["model_list"][0]["litellm_params"]["complexity_router_default_model"] == "kept"
    assert (
        catalog["model_list"][0]["litellm_params"]["complexity_router_config"][
            "complexity_router_default_model"
        ]
        == "kept"
    )
