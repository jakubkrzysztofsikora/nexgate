"""Inline HTTP filter deployment mode: noul-style triage with a signed ledger reference."""

from __future__ import annotations

import json
import re
import threading
from dataclasses import dataclass
from datetime import UTC, datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import httpx

from .canonical import digest, parse_utc
from .client import ControlClient, Session
from .config import ClientConfig
from .errors import AuthError, HarnessError, PolicyError

SYSTEM_PROMPT = (
    "Jesteś polskim klasyfikatorem dezinformacji. Oceń, czy podany tekst jest dezinformacją. "
    "Zwróć WYŁĄCZNIE JSON w formacie "
    '{"probability": <liczba 0-1>, "reason": "<krótkie uzasadnienie po polsku>"}. '
    "probability to prawdopodobieństwo, że tekst jest dezinformacją."
)
DECISIONS = ("ALLOW", "HOLD_FOR_AGENT", "BLOCK")
MAX_BODY_BYTES = 256 * 1024


class ModelResponseError(HarnessError):
    code = "model_response_error"


@dataclass(frozen=True)
class FilterThresholds:
    auto_pass_below: float = 0.35
    block_at_or_above: float = 0.85
    enforce_block: bool = False
    model_timeout_s: float = 8.0
    max_text_chars: int = 20_000

    def validate(self) -> None:
        if not 0 <= self.auto_pass_below < self.block_at_or_above <= 1:
            raise ValueError("thresholds must satisfy 0 <= auto_pass < block_at <= 1")


def propose(probability: float | None, thresholds: FilterThresholds) -> str:
    if probability is None:
        return "HOLD_FOR_AGENT"
    if probability < thresholds.auto_pass_below:
        return "ALLOW"
    if probability >= thresholds.block_at_or_above:
        return "BLOCK"
    return "HOLD_FOR_AGENT"


def effective(proposed: str, thresholds: FilterThresholds) -> str:
    if proposed == "BLOCK" and not thresholds.enforce_block:
        return "HOLD_FOR_AGENT"
    return proposed


def parse_probability(text: str) -> tuple[float, str]:
    candidate = text.strip()
    fenced = re.search(r"```(?:json)?\s*(.*?)\s*```", candidate, re.DOTALL)
    if fenced:
        candidate = fenced.group(1)
    if not candidate.startswith("{"):
        match = re.search(r"\{.*\}", candidate, re.DOTALL)
        if match:
            candidate = match.group(0)
    try:
        payload = json.loads(candidate)
    except json.JSONDecodeError as error:
        raise ModelResponseError("model did not return JSON") from error
    if not isinstance(payload, dict):
        raise ModelResponseError("model JSON is not an object")
    probability = payload.get("probability")
    if isinstance(probability, bool) or not isinstance(probability, (int, float)):
        raise ModelResponseError("model did not return a numeric probability")
    probability = float(probability)
    if not 0.0 <= probability <= 1.0:
        raise ModelResponseError("model probability is outside 0..1")
    reason = payload.get("reason")
    return probability, reason if isinstance(reason, str) else ""


def call_model(text: str, model_url: str, model_id: str, timeout_s: float) -> tuple[float, str]:
    endpoint = f"{model_url.rstrip('/')}/chat/completions"
    with httpx.Client(timeout=timeout_s) as client:
        response = client.post(
            endpoint,
            json={
                "model": model_id,
                "messages": [
                    {"role": "system", "content": SYSTEM_PROMPT},
                    {"role": "user", "content": text},
                ],
                "temperature": 0,
                "max_tokens": 200,
            },
        )
    if response.status_code >= 300:
        raise ModelResponseError(f"model endpoint returned {response.status_code}")
    payload = response.json()
    content = (
        payload.get("choices", [{}])[0].get("message", {}).get("content")
        if isinstance(payload, dict)
        else None
    )
    if not isinstance(content, str) or not content:
        raise ModelResponseError("model returned no content")
    return parse_probability(content)


class FilterApp:
    def __init__(
        self,
        config: ClientConfig,
        *,
        token: str = "",
        thresholds: FilterThresholds | None = None,
    ):
        self.config = config
        self.token = token
        self.thresholds = thresholds or FilterThresholds()
        self.thresholds.validate()
        self.client = ControlClient(config)
        self.session: Session | None = None
        self.lock = threading.Lock()

    def status(self) -> dict[str, Any]:
        session = self.session
        return {
            "ok": True,
            "session_id": session.session_id if session else None,
            "seq": session.seq if session else None,
            "expires_at": session.manifest.get("expires_at") if session else None,
            "enforce_block": self.thresholds.enforce_block,
            "auto_pass_below": self.thresholds.auto_pass_below,
            "block_at_or_above": self.thresholds.block_at_or_above,
        }

    def ensure_session(self) -> Session:
        if self.session is None:
            self.session = self.client.start_session()
            if not self.session.policy.allowed("harness_filter"):
                raise PolicyError("harness_filter is not enabled by the policy")
        expires = parse_utc(self.session.manifest["expires_at"])
        if expires <= datetime.now(UTC):
            self.session = self.client.start_session()
        return self.session

    def classify(self, text: str) -> dict[str, Any]:
        if not isinstance(text, str) or not text.strip():
            raise HarnessError("text is required")
        if len(text) > self.thresholds.max_text_chars:
            raise HarnessError("text exceeds the filter limit")
        model = self.config.model
        degraded = False
        error: str | None = None
        probability: float | None = None
        reason = ""
        try:
            probability, reason = call_model(
                text,
                str(model.get("url", "")),
                str(model.get("id", "")),
                self.thresholds.model_timeout_s,
            )
        except (ModelResponseError, httpx.HTTPError) as exc:
            degraded = True
            error = str(exc)
        proposed = propose(probability, self.thresholds)
        decision = effective(proposed, self.thresholds)
        with self.lock:
            session = self.ensure_session()
            receipt = session.append(
                "filter_decision",
                {
                    "text_sha256": digest({"text": text}),
                    "text_chars": len(text),
                    "probability": probability,
                    "proposed": proposed,
                    "decision": decision,
                    "degraded": degraded,
                    "error": error,
                    "reason_sha256": digest({"reason": reason}) if reason else None,
                    "model_id": model.get("id"),
                    "model_url": model.get("url"),
                    "thresholds": {
                        "auto_pass_below": self.thresholds.auto_pass_below,
                        "block_at_or_above": self.thresholds.block_at_or_above,
                        "enforce_block": self.thresholds.enforce_block,
                    },
                },
                actor="operator",
            )
        return {
            "decision": decision,
            "proposed": proposed,
            "probability": probability,
            "degraded": degraded,
            "error": error,
            "session_id": receipt["session_id"],
            "seq": receipt["seq"],
            "event_hash": receipt["event_hash"],
            "receipt": receipt,
        }


class _FilterHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "harness-filter/1"

    def do_GET(self) -> None:
        if self.path not in ("/health", "/v1/status"):
            self._send(404, {"error": "not_found"})
            return
        if not self._authorized():
            return
        self._send(200, self.server.app.status())  # type: ignore[attr-defined]

    def do_POST(self) -> None:
        if self.path != "/classify":
            self._send(404, {"error": "not_found"})
            return
        if not self._authorized():
            return
        raw = self.rfile.read(self._content_length())
        try:
            body = json.loads(raw) if raw else {}
            if not isinstance(body, dict):
                raise TypeError("body must be an object")
            text = body.get("text")
        except (json.JSONDecodeError, TypeError):
            self._send(400, {"error": "invalid_json"})
            return
        try:
            result = self.server.app.classify(text)  # type: ignore[attr-defined]
        except (AuthError, PolicyError) as exc:
            self._send(503, {"error": "ledger_unavailable", "message": str(exc)})
            return
        except HarnessError as exc:
            self._send(400, {"error": exc.code, "message": str(exc)})
            return
        except Exception as exc:  # noqa: BLE001 - fail closed
            self._send(503, {"error": "filter_failure", "message": str(exc)})
            return
        self._send(200, result)

    def _authorized(self) -> bool:
        header = self.headers.get("X-Harness-Token", "")
        auth = self.headers.get("Authorization", "")
        if auth.lower().startswith("bearer "):
            header = auth[7:].strip()
        if header != self.server.app.token:  # type: ignore[attr-defined]
            self._send(401, {"error": "unauthorized"})
            return False
        return True

    def _content_length(self) -> int:
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            length = 0
        return max(0, min(length, MAX_BODY_BYTES))

    def _send(self, status: int, payload: dict[str, Any]) -> None:
        data = json.dumps(payload, ensure_ascii=False, sort_keys=True).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, _format: str, *_args: Any) -> None:
        return


def make_filter_server(
    config: ClientConfig,
    *,
    token: str,
    host: str = "127.0.0.1",
    port: int = 0,
    thresholds: FilterThresholds | None = None,
) -> ThreadingHTTPServer:
    server = ThreadingHTTPServer((host, port), _FilterHandler)
    server.daemon_threads = True
    server.app = FilterApp(config, token=token, thresholds=thresholds)  # type: ignore[attr-defined]
    return server


def serve_filter(
    config_path: Path,
    *,
    token: str,
    host: str = "127.0.0.1",
    port: int = 8787,
    thresholds: FilterThresholds | None = None,
) -> None:
    config = ClientConfig.load(config_path)
    server = make_filter_server(config, token=token, host=host, port=port, thresholds=thresholds)
    print(f"harness filter listening on http://{host}:{server.server_address[1]}")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
