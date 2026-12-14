"""Budget-aware inference client for circitron-defender.

Only POST /chat/completions is ever issued. There is no health, status or
list-models call, so the client cannot wake an idle GPU.

The ledger is a local, conservative approximation of the gateway's 2 h/day
reserve. It charges each reservation before the request and adjusts to elapsed
time afterwards; failed or crashed attempts stay charged.
"""

from __future__ import annotations

import fcntl
import json
import os
import time
import urllib.error
import urllib.request
from pathlib import Path

DEFAULT_BUDGET_SECONDS = 7200.0


class BudgetExceeded(RuntimeError):
    def __init__(self, remaining: float, reserve: float):
        super().__init__(
            f"daily budget exhausted: {remaining:.1f}s remaining, {reserve:.1f}s required"
        )
        self.remaining = remaining
        self.reserve = reserve


def utc_date(clock=time.time) -> str:
    return time.strftime("%Y-%m-%d", time.gmtime(clock()))


class BudgetLedger:
    def __init__(
        self,
        path: Path,
        budget_seconds: float = DEFAULT_BUDGET_SECONDS,
        clock=time.time,
    ):
        self.path = Path(path)
        self.budget = float(budget_seconds)
        self.clock = clock
        self.lock_path = Path(str(self.path) + ".lock")

    def _fresh(self) -> dict:
        return {"date": utc_date(self.clock), "charged_seconds": 0.0}

    def _load(self) -> dict:
        if not self.path.exists():
            return self._fresh()
        try:
            state = json.loads(self.path.read_text(encoding="utf-8"))
        except (json.JSONDecodeError, OSError):
            return self._fresh()
        if state.get("date") != utc_date(self.clock):
            return self._fresh()
        return state

    def _write(self, state: dict) -> None:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        temporary = self.path.with_name(self.path.name + ".tmp")
        temporary.write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
        os.replace(temporary, self.path)

    def _transaction(self, action):
        self.path.parent.mkdir(parents=True, exist_ok=True)
        with open(self.lock_path, "a+", encoding="utf-8") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                state = self._load()
                result = action(state)
                self._write(state)
                return result
            finally:
                fcntl.flock(lock, fcntl.LOCK_UN)

    def reserve_deadline(self, max_seconds: float, floor_seconds: float = 0.0) -> dict:
        """Reserve the exact deadline granted to one request.

        Returns a token carrying the UTC date, so settlement cannot touch a
        later day's charges after a midnight rollover.
        """

        def action(state):
            remaining = self.budget - state["charged_seconds"]
            granted = min(max_seconds, remaining)
            if granted <= 0 or granted < floor_seconds:
                raise BudgetExceeded(max(0.0, remaining), floor_seconds)
            state["charged_seconds"] += granted
            return {"date": state["date"], "seconds": granted}

        return self._transaction(action)

    def settle(self, reservation: dict, actual: float) -> float:
        def action(state):
            if reservation["date"] != state["date"]:
                return state["charged_seconds"]
            state["charged_seconds"] = max(
                0.0,
                state["charged_seconds"] - reservation["seconds"] + max(0.0, actual),
            )
            return state["charged_seconds"]

        return self._transaction(action)

    def remaining(self) -> float:
        return self._transaction(lambda state: max(0.0, self.budget - state["charged_seconds"]))


def chat_completion(
    *,
    base_url: str,
    api_key: str,
    model: str,
    messages: list[dict],
    timeout: float = 900,
    max_tokens: int | None = None,
    extra: dict | None = None,
) -> tuple[str, dict]:
    payload: dict = {"model": model, "messages": messages, "temperature": 0}
    if max_tokens:
        payload["max_tokens"] = max_tokens
    if extra:
        payload.update(extra)
    request = urllib.request.Request(
        base_url.rstrip("/") + "/chat/completions",
        data=json.dumps(payload).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {api_key}",
            "User-Agent": "defender-eval/0.1",
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            data = json.load(response)
    except urllib.error.HTTPError as error:
        body = error.read(300).decode("utf-8", "replace")
        raise RuntimeError(f"HTTP {error.code}: {body}") from error
    content = data["choices"][0]["message"]["content"] or ""
    return content, data.get("usage") or {}


class ColdStartTimeout(RuntimeError):
    pass


def _cold_start_delay(error: RuntimeError) -> float | None:
    text = str(error)
    if "HTTP 503" not in text or '"ready": false' not in text:
        return None
    body = text.split(":", 1)[1].strip()
    try:
        payload = json.loads(body)
    except json.JSONDecodeError:
        return None
    if payload.get("stage") not in {"starting", "loading_model"}:
        return None
    return float(payload.get("retry_after_seconds") or 30.0)


def cold_start_retry(chat, *, cold_start_timeout: float, sleep=time.sleep, clock=time.monotonic):
    """Wrap a chat callable to wait out the app's scale-from-zero status.

    The app returns 503 with `ready: false` and a retry hint while the engine
    starts. That is a documented availability state, not a model response. Each
    call's `timeout` kwarg is its total budget: waits and every attempt are
    clamped to what remains of it, so a retry cannot exceed a reserved grant.
    The wait is also bounded by `cold_start_timeout`.
    """
    state = {"cold_start_s": 0.0}

    def wrapped(**kwargs):
        started = clock()
        grant = kwargs.get("timeout")
        total = float(cold_start_timeout) if grant is None else float(grant)
        deadline = started + total
        wait_deadline = started + float(cold_start_timeout)
        while True:
            remaining = deadline - clock()
            if remaining <= 0:
                raise ColdStartTimeout(
                    f"no request time left after {state['cold_start_s']:.1f}s cold start"
                )
            attempt = dict(kwargs)
            # Keep integer-second timeouts but never exceed a sub-second remainder.
            attempt["timeout"] = max(1, int(remaining)) if remaining >= 1 else remaining
            try:
                return chat(**attempt)
            except RuntimeError as error:
                delay = _cold_start_delay(error)
                if delay is None:
                    raise
                now = clock()
                if now + delay >= deadline or now + delay >= wait_deadline:
                    raise ColdStartTimeout(
                        f"engine not ready after {state['cold_start_s']:.1f}s cold start"
                    ) from error
                wait_started = clock()
                sleep(delay)
                state["cold_start_s"] += clock() - wait_started

    wrapped.state = state
    return wrapped


class DefenderClient:
    def __init__(
        self,
        *,
        base_url: str,
        api_key: str,
        model: str,
        ledger: BudgetLedger,
        min_remaining: float = 120.0,
        timeout: int = 900,
        max_tokens: int | None = None,
        send=chat_completion,
        cold_start_timeout: float = 0.0,
        extra: dict | None = None,
    ):
        self.cold_start_timeout = float(cold_start_timeout)
        if self.cold_start_timeout > 0:
            send = cold_start_retry(send, cold_start_timeout=self.cold_start_timeout)
            self.cold_start_state = send.state
        else:
            self.cold_start_state = None
        self.base_url = base_url
        self.api_key = api_key
        self.model = model
        self.ledger = ledger
        self.min_remaining = float(min_remaining)
        self.timeout = timeout
        self.max_tokens = max_tokens
        self.extra = extra
        self.send = send

    def complete(self, messages: list[dict]) -> tuple[str, dict, float]:
        reservation = self.ledger.reserve_deadline(self.timeout, self.min_remaining)
        granted = float(reservation["seconds"])
        started = time.monotonic()
        content, usage = self.send(
            base_url=self.base_url,
            api_key=self.api_key,
            model=self.model,
            messages=messages,
            timeout=int(granted) if granted >= 1 else granted,
            max_tokens=self.max_tokens,
            extra=self.extra,
        )
        elapsed = time.monotonic() - started
        self.ledger.settle(reservation, elapsed)
        return content, usage, elapsed
