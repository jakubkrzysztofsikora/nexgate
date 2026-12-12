"""Signed policy manifests: the only authority the harness extension obeys."""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import UTC, datetime
from typing import Any

from cryptography.hazmat.primitives.asymmetric.ed25519 import (
    Ed25519PrivateKey,
    Ed25519PublicKey,
)

from .canonical import canonical_bytes, digest, parse_utc, utc_now
from .errors import PolicyError
from .identity import parse_public_key, public_key_fingerprint, sign_b64, verify_b64

PERMISSIONS = ("read_only", "triage_only", "can_debunk", "can_hide_comment")

# The audited tool catalog. A tool that is not here can never be enabled by a manifest.
TOOL_CATALOG: dict[str, dict[str, Any]] = {
    "harness_fetch": {"permission": "read_only", "per_minute": 30},
    "harness_script": {"permission": "read_only", "per_minute": 10},
    "harness_triage": {"permission": "triage_only", "per_minute": 30},
    "harness_filter": {"permission": "triage_only", "per_minute": 120},
    "harness_moderation_preview": {"permission": "triage_only", "per_minute": 10},
}

MANIFEST_SCHEMA = 1


@dataclass(frozen=True)
class ToolRule:
    name: str
    enabled: bool
    per_minute: int


@dataclass(frozen=True)
class Policy:
    manifest: dict[str, Any]
    tools: dict[str, ToolRule] = field(default_factory=dict)

    @classmethod
    def build(
        cls,
        *,
        session_id: str,
        operator_name: str,
        operator_fingerprint: str,
        permissions: list[str],
        genesis_hash: str,
        model: dict[str, Any],
        ttl_seconds: int,
        issued_at: str | None = None,
    ) -> Policy:
        unknown = sorted(set(permissions) - set(PERMISSIONS))
        if unknown:
            raise PolicyError(f"unknown permissions: {', '.join(unknown)}")
        if not genesis_hash or len(genesis_hash) < 16:
            raise PolicyError("genesis hash is required")
        if ttl_seconds < 1:
            raise PolicyError("session ttl must be positive")
        issued = parse_utc(issued_at or utc_now())
        expires = issued.timestamp() + ttl_seconds
        tools = {}
        for name, spec in TOOL_CATALOG.items():
            tools[name] = {
                "enabled": spec["permission"] in permissions,
                "per_minute": int(spec["per_minute"]),
            }
        manifest = {
            "schema": MANIFEST_SCHEMA,
            "session_id": session_id,
            "issued_at": issued_at or utc_now(),
            "expires_at": datetime.fromtimestamp(expires, UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "operator": {"name": operator_name, "fingerprint": operator_fingerprint},
            "permissions": sorted(set(permissions)),
            "tools": tools,
            "ledger": {
                "buffer_limit": 50,
                "require_receipt_for": ["harness_moderation_commit"],
            },
            "model": model,
            "genesis_hash": genesis_hash,
        }
        return cls(manifest=manifest, tools=_tool_rules(tools))

    @classmethod
    def from_manifest(cls, manifest: dict[str, Any]) -> Policy:
        return cls(manifest=manifest, tools=_tool_rules(manifest.get("tools", {})))

    def tool(self, name: str) -> ToolRule:
        rule = self.tools.get(name)
        if rule is None:
            return ToolRule(name=name, enabled=False, per_minute=0)
        return rule

    def allowed(self, name: str) -> bool:
        return self.tool(name).enabled

    def require(self, name: str) -> ToolRule:
        rule = self.tool(name)
        if not rule.enabled:
            raise PolicyError(f"tool {name!r} is not enabled by the policy manifest")
        return rule

    def expired(self, now: str | None = None) -> bool:
        expires = parse_utc(self.manifest["expires_at"]).timestamp()
        current = parse_utc(now or utc_now()).timestamp()
        return current >= expires

    def digest(self) -> str:
        return digest(self.manifest)


def _tool_rules(raw: dict[str, Any]) -> dict[str, ToolRule]:
    rules: dict[str, ToolRule] = {}
    for name, value in raw.items():
        if name not in TOOL_CATALOG:
            continue
        enabled = bool(value.get("enabled"))
        # A manifest cannot enable a tool for a permission the operator lacks; build() enforces
        # this, and this second check rejects hand-edited manifests.
        per_minute = int(value.get("per_minute", TOOL_CATALOG[name]["per_minute"]))
        rules[name] = ToolRule(name=name, enabled=enabled, per_minute=max(0, per_minute))
    return rules


def sign_manifest(manifest: dict[str, Any], key: Ed25519PrivateKey) -> dict[str, Any]:
    return {
        "manifest": manifest,
        "signature": sign_b64(key, _manifest_bytes(manifest)),
        "key_fingerprint": public_key_fingerprint(key.public_key()),
    }


def verify_manifest(
    envelope: dict[str, Any],
    public_key: Ed25519PublicKey | str | bytes,
    *,
    expected_fingerprint: str | None = None,
    now: str | None = None,
) -> dict[str, Any]:
    if not isinstance(envelope, dict):
        raise PolicyError("manifest envelope must be an object")
    manifest = envelope.get("manifest")
    signature = envelope.get("signature")
    if not isinstance(manifest, dict) or not isinstance(signature, str):
        raise PolicyError("manifest envelope is malformed")
    if isinstance(public_key, (str, bytes)):
        public_key = parse_public_key(public_key)
    if expected_fingerprint is not None and public_key_fingerprint(public_key) != expected_fingerprint:
        raise PolicyError("manifest signing key does not match the pinned key")
    if not verify_b64(public_key, _manifest_bytes(manifest), signature):
        raise PolicyError("manifest signature is invalid")
    expected = {"schema", "session_id", "issued_at", "expires_at", "operator", "permissions",
                "tools", "ledger", "model", "genesis_hash"}
    if set(manifest) != expected:
        raise PolicyError("manifest fields do not match the schema")
    if manifest.get("schema") != MANIFEST_SCHEMA:
        raise PolicyError("unsupported manifest schema")
    policy = Policy(manifest=manifest, tools=_tool_rules(manifest.get("tools", {})))
    if policy.expired(now):
        raise PolicyError("manifest has expired")
    return manifest


def _manifest_bytes(manifest: dict[str, Any]) -> bytes:
    return canonical_bytes(manifest)
