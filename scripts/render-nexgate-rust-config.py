#!/usr/bin/env python3
"""Render the Rust gateway config and environment from the LiteLLM catalog.

The LiteLLM catalog (runtime/state/litellm.yaml) stays the single routing source.
This script translates every deployment it can serve into the Rust gateway's
config.toml plus an env file holding the provider credentials.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shlex
import sys
import urllib.parse
from pathlib import Path

import yaml

MISTRAL_BASE = "https://api.mistral.ai/v1"
ANTHROPIC_BASE = "https://api.anthropic.com"
CHATGPT_BASE = "https://chatgpt.com/backend-api/codex"
TIERS = ("SIMPLE", "MEDIUM", "COMPLEX", "REASONING")
DEFAULT_BOUNDARIES = {
    "simple_medium": 0.15,
    "medium_complex": 0.35,
    "complex_reasoning": 0.60,
}


def q(value: str) -> str:
    return json.dumps(value, ensure_ascii=True)


def write_private(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    # O_NOFOLLOW keeps a symlink at the output path from redirecting the secret.
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    # O_CREAT's mode only applies to a new file; a pre-existing loose file
    # would keep its mode without this.
    os.fchmod(fd, 0o600)
    with os.fdopen(fd, "w") as stream:
        stream.write(text)


def normalize_base(base: str | None) -> str:
    return (base or "").strip().rstrip("/").replace("host.docker.internal", "127.0.0.1")


class Render:
    def __init__(self, catalog: dict, prices: dict, chatgpt_auth: str) -> None:
        self.catalog = catalog
        self.prices = prices
        self.chatgpt_auth = chatgpt_auth
        self.providers: dict[str, dict] = {}
        self.env: dict[str, str] = {}
        self.models: dict[str, dict] = {}
        self.aliases: dict[str, str] = {}
        self.pricing: dict[str, dict] = {}
        self.warnings: list[str] = []
        # Identifier slots keep env-var names derived from non-secret inputs
        # only; the secret itself never reaches a digest that lands on disk.
        self.group_slots: dict[tuple, int] = {}
        self.header_slots: dict[tuple, int] = {}

    def provider(self, protocol: str, base: str, key: str | None, headers: dict) -> str:
        group = (protocol, base)
        slot = self.group_slots.get(group, 0)
        self.group_slots[group] = slot + 1
        digest = hashlib.sha1(f"{protocol}|{base}|{slot}".encode()).hexdigest()[:12]
        provider_id = f"p_{digest}"
        entry = {
            "protocol": protocol,
            "base_url": base,
            "api_key_env": "",
            "header_env": {},
            "auth_file": None,
        }
        if protocol == "chatgpt":
            provider_id = f"cg_{digest}"
            entry["auth_file"] = self.chatgpt_auth
        elif key:
            name = f"NEXGATE_RUST_KEY_{digest.upper()}"
            self.env[name] = key
            entry["api_key_env"] = name
        for header, value in headers.items():
            if not isinstance(value, str) or not value:
                continue
            header_slot = self.header_slots.setdefault(
                (protocol, base, key, header, value), len(self.header_slots)
            )
            header_digest = hashlib.sha1(
                f"{protocol}|{base}|{header}|{header_slot}".encode()
            ).hexdigest()[:12]
            header_name = f"NEXGATE_RUST_HDR_{header_digest.upper()}"
            self.env[header_name] = value
            entry["header_env"][header] = header_name
        self.providers.setdefault(provider_id, entry)
        return provider_id

    def price_for(self, raw_model: str, litellm_params: dict) -> dict | None:
        if raw_model in self.prices:
            return self.prices[raw_model]
        explicit = (
            litellm_params.get("input_cost_per_token"),
            litellm_params.get("output_cost_per_token"),
        )
        if explicit[0] is not None or explicit[1] is not None:
            return {"input": float(explicit[0] or 0.0), "output": float(explicit[1] or 0.0)}
        return None

    def add_target(self, name: str, protocol: str, provider_id: str, bare_model: str, price: dict | None) -> None:
        model = self.models.setdefault(
            name,
            {
                "protocol": protocol,
                "targets": [],
                "fallback_statuses": [404],
                "info": {},
                "router": None,
            },
        )
        if model["protocol"] != protocol:
            self.warnings.append(
                f"model {name} mixes protocols {model['protocol']} and {protocol}; keeping {model['protocol']}"
            )
            return
        target = f"{provider_id}/{bare_model}"
        if target not in model["targets"]:
            model["targets"].append(target)
        if price and (price["input"] or price["output"]):
            self.pricing[f"{protocol}/{bare_model}"] = price

    def info_for(self, deployment: dict) -> dict:
        params = deployment.get("litellm_params") or {}
        model_info = deployment.get("model_info") or {}
        info: dict = {"mode": model_info.get("mode", "chat")}
        max_input = model_info.get("max_input_tokens") or model_info.get("context_window")
        max_output = model_info.get("max_output_tokens") or params.get("max_tokens")
        if isinstance(max_input, (int, float)) and not isinstance(max_input, bool):
            info["max_input_tokens"] = int(max_input)
        if isinstance(max_output, (int, float)) and not isinstance(max_output, bool):
            info["max_output_tokens"] = int(max_output)
        info["supports_vision"] = bool(model_info.get("supports_vision", False))
        info["supports_reasoning"] = bool(model_info.get("supports_reasoning", False))
        info["supports_function_calling"] = bool(
            model_info.get("supports_function_calling", False)
        )
        return info

    def router_for(self, name: str, params: dict) -> dict:
        config = params.get("complexity_router_config") or {}
        tiers: dict[str, list[str]] = {}
        effort: dict[str, str] = {}
        for tier, value in (config.get("tiers") or {}).items():
            if tier not in TIERS:
                self.warnings.append(f"router {name}: unknown tier {tier} dropped")
                continue
            entries = value if isinstance(value, list) else [value]
            models: list[str] = []
            for entry in entries:
                if isinstance(entry, str):
                    candidate = entry
                elif isinstance(entry, dict):
                    candidate = entry.get("model_name")
                    params_override = entry.get("litellm_params") or {}
                    if candidate and params_override.get("reasoning_effort"):
                        effort[candidate] = params_override["reasoning_effort"]
                else:
                    candidate = None
                if candidate:
                    models.append(candidate)
            tiers[tier] = models
        rules = [
            {"keywords": list(rule.get("keywords") or []), "tier": rule.get("tier")}
            for rule in (config.get("keyword_tier_rules") or [])
        ]
        router = {
            "tiers": tiers,
            "default_model": params.get("complexity_router_default_model"),
            "keyword_rules": [rule for rule in rules if rule["tier"] in TIERS and rule["keywords"]],
            "custom_technical_keywords": list(config.get("custom_technical_keywords") or []),
            "reasoning_effort": effort,
            "boundaries": {**DEFAULT_BOUNDARIES, **(config.get("tier_boundaries") or {})},
            "session_affinity_ttl_secs": (
                int(config.get("session_affinity_ttl_seconds", 3600))
                if config.get("session_affinity")
                else None
            ),
        }
        return router

    def build(self) -> None:
        for deployment in self.catalog.get("model_list") or []:
            name = deployment.get("model_name")
            params = deployment.get("litellm_params") or {}
            raw = params.get("model") or ""
            prefix, _, bare = raw.partition("/")
            if not name or not bare:
                self.warnings.append(f"skipped deployment without model name: {raw!r}")
                continue
            headers = params.get("extra_headers") or params.get("headers") or {}
            key = params.get("api_key")
            base = normalize_base(params.get("api_base"))
            if prefix == "auto_router":
                self.models[name] = {
                    "protocol": "openai",
                    "targets": [],
                    "fallback_statuses": [],
                    "info": {"mode": "chat"},
                    "router": self.router_for(name, params),
                }
                continue
            if prefix == "chatgpt":
                provider_id = self.provider("chatgpt", CHATGPT_BASE, None, {})
                protocol = "chatgpt"
            elif prefix == "anthropic":
                provider_id = self.provider("anthropic", base or ANTHROPIC_BASE, key, headers)
                protocol = "anthropic"
            elif prefix in ("openai", "moonshot"):
                if not base:
                    self.warnings.append(f"model {name}: {prefix} deployment without api_base dropped")
                    continue
                provider_id = self.provider("openai", base, key, headers)
                protocol = "openai"
            elif prefix == "mistral":
                provider_id = self.provider("openai", base or MISTRAL_BASE, key, headers)
                protocol = "openai"
            else:
                self.warnings.append(f"model {name}: unsupported provider prefix {prefix!r} dropped")
                continue
            if protocol != "chatgpt" and not key:
                self.warnings.append(f"model {name}: deployment without api_key dropped")
                continue
            self.add_target(name, protocol, provider_id, bare, self.price_for(raw, params))
            if not self.models[name]["info"]:
                self.models[name]["info"] = self.info_for(deployment)

        known = set(self.models) | set(self.aliases)
        for name, model in self.models.items():
            router = model["router"]
            if not router:
                continue
            for tier, candidates in router["tiers"].items():
                kept = [candidate for candidate in candidates if candidate in known]
                if len(kept) != len(candidates):
                    dropped = sorted(set(candidates) - set(kept))
                    self.warnings.append(f"router {name}: tier {tier} dropped unknown models {dropped}")
                router["tiers"][tier] = kept
            router["tiers"] = {tier: models for tier, models in router["tiers"].items() if models}
            router["reasoning_effort"] = {
                candidate: effort
                for candidate, effort in router["reasoning_effort"].items()
                if candidate in known
            }
            if router["default_model"] and router["default_model"] not in known:
                self.warnings.append(
                    f"router {name}: default_model {router['default_model']} is unknown; dropped"
                )
                router["default_model"] = None

        group_aliases = (self.catalog.get("router_settings") or {}).get("model_group_alias") or {}
        for alias, target in group_aliases.items():
            if alias in self.models:
                continue
            resolved = target
            seen = set()
            while resolved in group_aliases and resolved not in self.models and resolved not in seen:
                seen.add(resolved)
                resolved = group_aliases[resolved]
            if resolved not in self.models:
                self.warnings.append(f"alias {alias}: target {target} does not resolve; dropped")
                continue
            self.aliases[alias] = resolved

    def toml(self, host: str, extra_hosts: list[str], port: int) -> str:
        lines = [
            "# Generated from runtime/state/litellm.yaml for the Rust gateway.",
            "# Secrets live only in the process environment or the auth file; this file holds names.",
            "",
            "[server]",
            f"host = {q(host)}",
            "extra_hosts = [" + ", ".join(q(entry) for entry in extra_hosts) + "]",
            f"port = {port}",
            'token_env = "LITELLM_MASTER_KEY"',
            "max_body_bytes = 67108864",
            "max_response_bytes = 268435456",
            "request_timeout_secs = 1800",
            "stream_timeout_secs = 1800",
            "connect_timeout_secs = 30",
            "max_concurrent_requests = 256",
            "",
            "[cache]",
            "enabled = false",
            "max_bytes = 1048576",
            "max_entry_bytes = 262144",
            "ttl_secs = 60",
            "",
            "[auth]",
            'database_url_env = "NEXGATE_DATABASE_URL"',
            "key_cache_ttl_secs = 5",
            "",
        ]
        for provider_id, entry in self.providers.items():
            lines += [
                f"[providers.{provider_id}]",
                "enabled = true",
                f"protocol = {q(entry['protocol'])}",
                f"base_url = {q(entry['base_url'])}",
            ]
            if entry["api_key_env"]:
                lines.append(f"api_key_env = {q(entry['api_key_env'])}")
            if entry["auth_file"]:
                lines.append(f"auth_file = {q(entry['auth_file'])}")
            if entry["header_env"]:
                pairs = ", ".join(
                    f"{q(header)} = {q(env_name)}"
                    for header, env_name in sorted(entry["header_env"].items())
                )
                lines.append(f"header_env = {{ {pairs} }}")
            lines.append("")
        for name, model in self.models.items():
            lines += [
                f"[models.{q(name)}]",
                "enabled = true",
                f"protocol = {q(model['protocol'])}",
                'strategy = "priority"',
                "cache = false",
                "targets = [" + ", ".join(q(target) for target in model["targets"]) + "]",
                "fallback_statuses = ["
                + ", ".join(str(status) for status in model["fallback_statuses"])
                + "]",
                "",
            ]
            info = model["info"]
            lines.append(f"[models.{q(name)}.info]")
            for key, value in info.items():
                if isinstance(value, bool):
                    lines.append(f"{key} = {'true' if value else 'false'}")
                elif isinstance(value, int):
                    lines.append(f"{key} = {value}")
                else:
                    lines.append(f"{key} = {q(str(value))}")
            lines.append("")
            router = model["router"]
            if router:
                lines.append(f"[models.{q(name)}.complexity_router]")
                if router["default_model"]:
                    lines.append(f"default_model = {q(router['default_model'])}")
                if router["custom_technical_keywords"]:
                    lines.append(
                        "custom_technical_keywords = ["
                        + ", ".join(q(word) for word in router["custom_technical_keywords"])
                        + "]"
                    )
                if router["session_affinity_ttl_secs"]:
                    lines.append(
                        f"session_affinity_ttl_secs = {router['session_affinity_ttl_secs']}"
                    )
                lines.append("")
                if router["tiers"]:
                    lines.append(f"[models.{q(name)}.complexity_router.tiers]")
                    for tier, candidates in router["tiers"].items():
                        lines.append(f"{tier} = [" + ", ".join(q(c) for c in candidates) + "]")
                    lines.append("")
                for candidate, effort in sorted(router["reasoning_effort"].items()):
                    lines.append(
                        f"[models.{q(name)}.complexity_router.reasoning_effort]"
                    )
                    lines.append(f"{q(candidate)} = {q(effort)}")
                    lines.append("")
                for index, rule in enumerate(router["keyword_rules"]):
                    lines.append(f"[[models.{q(name)}.complexity_router.keyword_rules]]")
                    lines.append(
                        "keywords = [" + ", ".join(q(word) for word in rule["keywords"]) + "]"
                    )
                    lines.append(f"tier = {q(rule['tier'])}")
                    lines.append("")
                lines.append(f"[models.{q(name)}.complexity_router.boundaries]")
                for key, value in router["boundaries"].items():
                    lines.append(f"{key} = {value}")
                lines.append("")
        if self.aliases:
            lines.append("[aliases]")
            for alias, target in sorted(self.aliases.items()):
                lines.append(f"{q(alias)} = {q(target)}")
            lines.append("")
        for key, price in sorted(self.pricing.items()):
            lines += [
                f"[pricing.{q(key)}]",
                f"input_cost_per_token = {price['input']!r}",
                f"output_cost_per_token = {price['output']!r}",
                "",
            ]
        return "\n".join(lines)

    def env_file(self, master_key: str | None, database_url: str | None) -> str:
        lines = ["#!/usr/bin/env bash", "# Generated by render-nexgate-rust-config.py", "set -euo pipefail"]
        if master_key:
            lines.append(f"export LITELLM_MASTER_KEY={shlex.quote(master_key)}")
        if database_url:
            lines.append(f"export NEXGATE_DATABASE_URL={shlex.quote(database_url)}")
        for name, value in sorted(self.env.items()):
            lines.append(f"export {name}={shlex.quote(value)}")
        return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--litellm", required=True, type=Path)
    parser.add_argument("--prices", type=Path)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--env-out", required=True, type=Path)
    parser.add_argument("--dotenv", type=Path)
    parser.add_argument("--chatgpt-auth", required=True)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--extra-host", action="append", default=[])
    parser.add_argument("--port", type=int, default=4000)
    args = parser.parse_args()

    catalog = yaml.safe_load(args.litellm.read_text())
    prices = json.loads(args.prices.read_text()) if args.prices and args.prices.exists() else {}
    render = Render(catalog, prices, args.chatgpt_auth)
    render.build()

    master_key = (catalog.get("general_settings") or {}).get("master_key")
    database_url = None
    if args.dotenv and args.dotenv.exists():
        password = None
        for line in args.dotenv.read_text().splitlines():
            if line.startswith("POSTGRES_PASSWORD="):
                password = line.split("=", 1)[1].strip().strip('"').strip("'")
        if password:
            database_url = (
                "postgresql://nexgate:"
                + urllib.parse.quote(password, safe="")
                + "@127.0.0.1:15432/nexgate"
            )

    write_private(args.out, render.toml(args.host, args.extra_host, args.port))
    write_private(args.env_out, render.env_file(master_key, database_url))

    print(
        f"models={len(render.models)} aliases={len(render.aliases)} "
        f"providers={len(render.providers)} pricing={len(render.pricing)} "
        f"env={len(render.env)}"
    )
    for warning in render.warnings:
        print(f"warning: {warning}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
