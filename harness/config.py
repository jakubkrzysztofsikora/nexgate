"""Server and client configuration."""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import urlsplit

from .egress import EgressConfig
from .errors import ConfigError
from .sandbox import SandboxConfig

ALL_PERMISSIONS = ["read_only", "triage_only", "can_debunk", "can_hide_comment"]


@dataclass(frozen=True)
class Operator:
    name: str
    permissions: tuple[str, ...]


@dataclass(frozen=True)
class TlsPaths:
    ca: Path
    cert: Path
    key: Path


@dataclass
class ServerConfig:
    path: Path
    host: str
    port: int
    tls: TlsPaths
    ledger_path: Path
    signing_key: Path
    operators: dict[str, Operator]
    session_ttl_s: int
    sandbox: SandboxConfig
    egress: EgressConfig
    max_body_bytes: int = 2 * 1024 * 1024

    @classmethod
    def load(cls, path: Path) -> ServerConfig:
        path = Path(path).resolve()
        try:
            data = json.loads(path.read_text())
        except (OSError, json.JSONDecodeError) as error:
            raise ConfigError(f"cannot read server config: {error}") from error
        root = path.parent
        control = data.get("control", {})
        tls = control.get("tls", {})
        operators = {}
        for fingerprint, entry in data.get("operators", {}).items():
            permissions = tuple(entry.get("permissions", []))
            operators[fingerprint.lower()] = Operator(entry.get("name", "operator"), permissions)
        if not operators:
            raise ConfigError("server config has no operators")
        try:
            return cls(
                path=path,
                host=str(control.get("host", "127.0.0.1")),
                port=int(control.get("port", 9443)),
                tls=TlsPaths(
                    ca=(root / tls["ca"]).resolve(),
                    cert=(root / tls["cert"]).resolve(),
                    key=(root / tls["key"]).resolve(),
                ),
                ledger_path=(root / data["ledger"]["path"]).resolve(),
                signing_key=(root / data["ledger"]["signing_key"]).resolve(),
                operators=operators,
                session_ttl_s=int(data.get("session_ttl_s", 3600)),
                sandbox=SandboxConfig.from_dict(data.get("sandbox")),
                egress=EgressConfig.from_dict(data.get("egress")),
                max_body_bytes=int(data.get("max_body_bytes", 2 * 1024 * 1024)),
            )
        except (KeyError, TypeError, ValueError) as error:
            raise ConfigError(f"invalid server config: {error}") from error

    def operator(self, fingerprint: str) -> Operator | None:
        return self.operators.get(fingerprint.lower())


@dataclass
class ClientConfig:
    path: Path
    control_url: str
    ca: Path
    cert: Path
    key: Path
    signing_key: Path
    control_public_key: Path
    model: dict = field(default_factory=dict)

    @classmethod
    def load(cls, path: Path) -> ClientConfig:
        path = Path(path).resolve()
        try:
            data = json.loads(path.read_text())
        except (OSError, json.JSONDecodeError) as error:
            raise ConfigError(f"cannot read client config: {error}") from error
        root = path.parent
        try:
            config = cls(
                path=path,
                control_url=str(data["control_url"]),
                ca=(root / data["ca"]).resolve(),
                cert=(root / data["cert"]).resolve(),
                key=(root / data["key"]).resolve(),
                signing_key=(root / data["signing_key"]).resolve(),
                control_public_key=(root / data["control_public_key"]).resolve(),
                model=dict(data.get("model", {})),
            )
        except (KeyError, TypeError, ValueError) as error:
            raise ConfigError(f"invalid client config: {error}") from error
        parsed = urlsplit(config.control_url)
        if parsed.scheme != "https" or not parsed.hostname:
            raise ConfigError("control_url must be an https URL")
        return config
