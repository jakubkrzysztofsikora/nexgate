"""Fail-closed agent harness: signed policy, hash-chained ledger, sandboxed tools."""

from __future__ import annotations

from .canonical import canonical_bytes, digest, dumps, sha256_hex, utc_now
from .config import ClientConfig, ServerConfig
from .control import ControlApp, make_server, serve
from .egress import EgressConfig, fetch
from .errors import (
    AuthError,
    ConfigError,
    EgressError,
    HarnessError,
    LedgerError,
    PolicyError,
    RateLimited,
    SandboxError,
    SandboxUnavailable,
)
from .identity import (
    generate_signing_key,
    load_public_key,
    load_signing_key,
    public_key_fingerprint,
    public_key_pem,
    sign_b64,
    verify_b64,
)
from .ledger import Ledger
from .pki import (
    cert_fingerprint,
    client_context,
    file_fingerprint,
    init_pki,
    server_context,
)
from .policy import PERMISSIONS, TOOL_CATALOG, Policy, sign_manifest, verify_manifest
from .runtime import init_runtime
from .sandbox import SandboxConfig, run_script

__all__ = [
    "PERMISSIONS",
    "TOOL_CATALOG",
    "AuthError",
    "ClientConfig",
    "ConfigError",
    "ControlApp",
    "EgressConfig",
    "EgressError",
    "HarnessError",
    "Ledger",
    "LedgerError",
    "Policy",
    "PolicyError",
    "RateLimited",
    "SandboxConfig",
    "SandboxError",
    "SandboxUnavailable",
    "ServerConfig",
    "canonical_bytes",
    "cert_fingerprint",
    "client_context",
    "digest",
    "dumps",
    "fetch",
    "file_fingerprint",
    "generate_signing_key",
    "init_pki",
    "init_runtime",
    "load_public_key",
    "load_signing_key",
    "make_server",
    "public_key_fingerprint",
    "public_key_pem",
    "run_script",
    "serve",
    "server_context",
    "sha256_hex",
    "sign_b64",
    "sign_manifest",
    "utc_now",
    "verify_b64",
    "verify_manifest",
]
