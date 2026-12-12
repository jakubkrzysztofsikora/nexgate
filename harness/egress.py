"""Controlled web fetch with allowlists, SSRF guards and DNS pinning."""

from __future__ import annotations

import http.client
import ipaddress
import socket
import ssl
from collections.abc import Callable
from dataclasses import dataclass
from urllib.parse import urljoin, urlsplit

from .canonical import sha256_hex
from .errors import EgressError

USER_AGENT = "BielikHarness/1.0 (controlled egress)"
REDIRECT_STATUSES = {301, 302, 303, 307, 308}


@dataclass(frozen=True)
class EgressConfig:
    allow: tuple[str, ...] = ()
    deny: tuple[str, ...] = ()
    allow_http: bool = False
    allow_loopback: bool = False
    max_bytes: int = 512 * 1024
    timeout_s: int = 10
    max_redirects: int = 3

    @classmethod
    def from_dict(cls, data: dict | None) -> EgressConfig:
        data = data or {}
        return cls(
            allow=tuple(str(item).lower().strip(".") for item in data.get("allow", [])),
            deny=tuple(str(item).lower().strip(".") for item in data.get("deny", [])),
            allow_http=bool(data.get("allow_http", False)),
            allow_loopback=bool(data.get("allow_loopback", False)),
            max_bytes=int(data.get("max_bytes", 512 * 1024)),
            timeout_s=int(data.get("timeout_s", 10)),
            max_redirects=int(data.get("max_redirects", 3)),
        )


def fetch(
    url: str,
    config: EgressConfig,
    *,
    resolver: Callable[[str, int], list[tuple]] | None = None,
) -> dict:
    current = url
    for _ in range(config.max_redirects + 1):
        parsed = _parse(current, config)
        host, port, path = parsed
        addresses = _resolve(host, port, config, resolver)
        result = _request(current, host, port, path, addresses, config)
        location = result["headers"].get("location")
        if result["status"] in REDIRECT_STATUSES and location:
            current = urljoin(current, location)
            continue
        return result
    raise EgressError("too many redirects")


def _parse(url: str, config: EgressConfig) -> tuple[str, int, str]:
    if not isinstance(url, str) or len(url) > 4096:
        raise EgressError("invalid URL")
    parts = urlsplit(url)
    scheme = parts.scheme.lower()
    if scheme not in ({"https"} if not config.allow_http else {"https", "http"}):
        raise EgressError(f"scheme not allowed: {scheme or '(none)'}")
    if parts.username or parts.password:
        raise EgressError("credentials in URLs are not allowed")
    host = (parts.hostname or "").rstrip(".").lower()
    if not host or not host.isascii():
        raise EgressError("host is missing or not ASCII")
    if not _host_allowed(host, config):
        raise EgressError(f"host is not allowlisted: {host}")
    try:
        port = parts.port or (443 if scheme == "https" else 80)
    except ValueError as error:
        raise EgressError("invalid port") from error
    if not 1 <= port <= 65535:
        raise EgressError("invalid port")
    path = parts.path or "/"
    if parts.query:
        path = f"{path}?{parts.query}"
    return host, port, path


def _host_allowed(host: str, config: EgressConfig) -> bool:
    if _matches(host, config.deny):
        return False
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        address = None
    if address is not None:
        if not (config.allow_loopback and address.is_loopback):
            return False
        return host in config.allow
    return _matches(host, config.allow)


def _matches(host: str, rules: tuple[str, ...]) -> bool:
    return any(host == rule or host.endswith("." + rule) for rule in rules)


def _resolve(
    host: str,
    port: int,
    config: EgressConfig,
    resolver: Callable[[str, int], list[tuple]] | None,
) -> list[str]:
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        address = None
    if address is not None:
        addresses = [host]
    else:
        try:
            if resolver is None:
                infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
            else:
                infos = resolver(host, port)
        except OSError as error:
            raise EgressError(f"DNS resolution failed for {host}") from error
        addresses = []
        for info in infos:
            candidate = info[4][0]
            if isinstance(candidate, str) and candidate not in addresses:
                addresses.append(candidate)
    if not addresses:
        raise EgressError(f"no addresses for {host}")
    for candidate in addresses:
        try:
            parsed = ipaddress.ip_address(candidate)
        except ValueError as error:
            raise EgressError(f"invalid resolved address for {host}") from error
        permitted = parsed.is_loopback if config.allow_loopback else False
        if parsed.is_loopback and not config.allow_loopback:
            raise EgressError(f"private address blocked for {host}")
        if not permitted and not parsed.is_global:
            raise EgressError(f"private address blocked for {host}")
        if parsed.is_multicast or parsed.is_unspecified or parsed.is_link_local:
            raise EgressError(f"reserved address blocked for {host}")
    return addresses


def _request(url: str, host: str, port: int, path: str, addresses: list[str], config: EgressConfig) -> dict:
    scheme = urlsplit(url).scheme.lower()
    sock = None
    error: Exception | None = None
    for address in addresses:
        try:
            sock = socket.create_connection((address, port), timeout=config.timeout_s)
            break
        except OSError as current:
            error = current
    if sock is None:
        raise EgressError(f"connection failed: {error}")
    sock.settimeout(config.timeout_s)
    try:
        if scheme == "https":
            context = ssl.create_default_context()
            sock = context.wrap_socket(sock, server_hostname=host)
        host_header = host if port in (80, 443) else f"{host}:{port}"
        request = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host_header}\r\n"
            f"User-Agent: {USER_AGENT}\r\n"
            "Accept: text/html,application/xhtml+xml,application/json,text/plain;q=0.9,*/*;q=0.1\r\n"
            "Accept-Encoding: identity\r\n"
            "Connection: close\r\n\r\n"
        )
        sock.sendall(request.encode("ascii"))
        response = http.client.HTTPResponse(sock)
        response.begin()
        headers = {key.lower(): value for key, value in response.getheaders()}
        raw = _read_capped(response, config.max_bytes)
        body = raw.decode("utf-8", "replace")
        return {
            "status": response.status,
            "url": url,
            "headers": {
                key: headers[key]
                for key in ("content-type", "content-length", "location", "etag", "last-modified")
                if key in headers
            },
            "body": body,
            "body_sha256": sha256_hex(raw),
            "bytes": len(raw),
        }
    except ssl.SSLError as error:
        raise EgressError(f"TLS verification failed for {host}: {error}") from error
    except OSError as error:
        raise EgressError(f"request failed for {host}: {error}") from error
    finally:
        try:
            sock.close()
        except OSError:
            pass


def _read_capped(response, limit: int) -> bytes:
    chunks: list[bytes] = []
    total = 0
    while True:
        chunk = response.read(min(65536, limit + 1 - total))
        if not chunk:
            break
        chunks.append(chunk)
        total += len(chunk)
        if total > limit:
            raise EgressError(f"response exceeds {limit} bytes")
    return b"".join(chunks)
