import json

import defender_client as client
import pytest


class Clock:
    def __init__(self, value=0.0):
        self.value = value

    def __call__(self):
        return self.value


def test_ledger_reserves_deadline_and_persists(tmp_path):
    ledger = client.BudgetLedger(tmp_path / "ledger.json", budget_seconds=100, clock=Clock())
    token = ledger.reserve_deadline(60, 0)
    assert token["seconds"] == 60
    assert ledger.remaining() == pytest.approx(40)
    ledger.settle(token, 30)
    assert ledger.remaining() == pytest.approx(70)
    again = client.BudgetLedger(tmp_path / "ledger.json", budget_seconds=100, clock=Clock())
    assert again.remaining() == pytest.approx(70)


def test_ledger_grants_partial_deadline_and_refuses_below_floor(tmp_path):
    ledger = client.BudgetLedger(tmp_path / "ledger.json", budget_seconds=100, clock=Clock())
    ledger.reserve_deadline(60, 0)
    token = ledger.reserve_deadline(60, 0)
    assert token["seconds"] == pytest.approx(40)
    with pytest.raises(client.BudgetExceeded):
        ledger.reserve_deadline(60, 60)


def test_ledger_resets_on_utc_date_change(tmp_path):
    clock = Clock(0.0)
    ledger = client.BudgetLedger(tmp_path / "ledger.json", budget_seconds=100, clock=clock)
    ledger.reserve_deadline(90, 0)
    clock.value += 86400
    assert ledger.remaining() == pytest.approx(100)


def test_settlement_after_midnight_cannot_touch_the_new_day(tmp_path):
    clock = Clock(0.0)
    ledger = client.BudgetLedger(tmp_path / "ledger.json", budget_seconds=1000, clock=clock)
    yesterday = ledger.reserve_deadline(500, 0)
    clock.value += 86400
    ledger.reserve_deadline(300, 0)
    ledger.settle(yesterday, 500)
    assert ledger.remaining() == pytest.approx(700)


def test_client_reserves_granted_deadline_and_clamps_timeout(tmp_path):
    calls = []

    def send(**kwargs):
        calls.append(kwargs)
        return "ok", {"total_tokens": 1}

    ledger = client.BudgetLedger(tmp_path / "ledger.json", budget_seconds=1000, clock=Clock())
    gateway = client.DefenderClient(
        base_url="http://gw",
        api_key="k",
        model="m",
        ledger=ledger,
        min_remaining=120,
        timeout=900,
        send=send,
    )
    content, _usage, _elapsed = gateway.complete([{"role": "user", "content": "hi"}])
    assert content == "ok"
    assert calls[0]["timeout"] == 900
    assert ledger.remaining() == pytest.approx(1000, abs=0.2)


def test_client_subsecond_grant_is_passed_as_fractional_timeout(tmp_path):
    calls = []

    def send(**kwargs):
        calls.append(kwargs)
        return "ok", {}

    ledger = client.BudgetLedger(tmp_path / "ledger.json", budget_seconds=0.5, clock=Clock())
    gateway = client.DefenderClient(
        base_url="http://gw",
        api_key="k",
        model="m",
        ledger=ledger,
        min_remaining=0,
        timeout=900,
        send=send,
    )
    gateway.complete([{"role": "user", "content": "hi"}])
    assert calls[0]["timeout"] == pytest.approx(0.5, abs=1e-9)


def test_client_cannot_start_when_remaining_is_below_floor(tmp_path):
    calls = []
    ledger = client.BudgetLedger(tmp_path / "ledger.json", budget_seconds=1000, clock=Clock())
    ledger.reserve_deadline(900, 0)
    gateway = client.DefenderClient(
        base_url="http://gw",
        api_key="k",
        model="m",
        ledger=ledger,
        min_remaining=120,
        timeout=900,
        send=lambda **kwargs: calls.append(kwargs) or ("ok", {}),
    )
    with pytest.raises(client.BudgetExceeded):
        gateway.complete([{"role": "user", "content": "hi"}])
    assert calls == []


def test_failed_call_keeps_the_granted_deadline_charged(tmp_path):
    def send(**kwargs):
        raise RuntimeError("boom")

    ledger = client.BudgetLedger(tmp_path / "ledger.json", budget_seconds=1000, clock=Clock())
    gateway = client.DefenderClient(
        base_url="http://gw",
        api_key="k",
        model="m",
        ledger=ledger,
        min_remaining=0,
        timeout=900,
        send=send,
    )
    with pytest.raises(RuntimeError):
        gateway.complete([{"role": "user", "content": "hi"}])
    assert ledger.remaining() == pytest.approx(100)


class FakeResponse:
    def __init__(self, payload):
        self.payload = payload

    def __enter__(self):
        return self

    def __exit__(self, *args):
        return False

    def read(self):
        return json.dumps(self.payload).encode()


def test_chat_completion_uses_only_inference_endpoint(monkeypatch):
    seen = []

    def fake_urlopen(request, timeout=None):
        seen.append((request.full_url, timeout))
        return FakeResponse({"choices": [{"message": {"content": "patch"}}], "usage": {}})

    monkeypatch.setattr(client.urllib.request, "urlopen", fake_urlopen)
    content, _usage = client.chat_completion(
        base_url="https://gateway.circit.ai/v1",
        api_key="k",
        model="circitron-defender/circitron-defender",
        messages=[{"role": "user", "content": "hi"}],
    )
    assert content == "patch"
    assert seen == [("https://gateway.circit.ai/v1/chat/completions", 900)]
    assert not any("health" in url or "status" in url for url, _ in seen)


def test_chat_completion_merges_extra_into_payload(monkeypatch):
    bodies = []

    def fake_urlopen(request, timeout=None):
        bodies.append(json.loads(request.data.decode()))
        return FakeResponse({"choices": [{"message": {"content": "patch"}}], "usage": {}})

    monkeypatch.setattr(client.urllib.request, "urlopen", fake_urlopen)
    client.chat_completion(
        base_url="http://gw/v1",
        api_key="k",
        model="m",
        messages=[{"role": "user", "content": "hi"}],
        extra={"chat_template_kwargs": {"enable_thinking": False}},
    )
    assert bodies[0]["chat_template_kwargs"] == {"enable_thinking": False}


COLD_START = 'HTTP 503: {"ready": false, "stage": "starting", "retry_after_seconds": 2}'


def test_cold_start_retry_waits_for_engine():
    calls = []
    sleeps = []
    clock = AdvancingClock()

    def chat(**kwargs):
        calls.append(kwargs)
        if len(calls) < 3:
            raise RuntimeError(COLD_START)
        return "patch", {"completion_tokens": 1}

    def sleep(seconds):
        sleeps.append(seconds)
        clock.value += seconds

    wrapped = client.cold_start_retry(
        chat, cold_start_timeout=100, sleep=sleep, clock=clock
    )
    assert wrapped() == ("patch", {"completion_tokens": 1})
    assert sleeps == [2.0, 2.0]
    assert wrapped.state["cold_start_s"] == pytest.approx(4.0)


class AdvancingClock:
    def __init__(self, start=0.0):
        self.value = start

    def __call__(self):
        return self.value


def test_retry_clamps_attempt_and_delay_to_partial_grant():
    clock = AdvancingClock()
    timeouts = []

    def chat(**kwargs):
        timeouts.append(kwargs["timeout"])
        if len(timeouts) == 1:
            clock.value += 5
            raise RuntimeError(COLD_START)
        return "patch", {"completion_tokens": 1}

    def sleep(seconds):
        clock.value += seconds

    wrapped = client.cold_start_retry(
        chat, cold_start_timeout=100, sleep=sleep, clock=clock
    )
    assert wrapped(timeout=30) == ("patch", {"completion_tokens": 1})
    assert timeouts == [30, 23]
    assert wrapped.state["cold_start_s"] == pytest.approx(2.0)


def test_retry_delay_larger_than_partial_grant_raises_without_sleeping():
    clock = AdvancingClock()
    sleeps = []

    def sleep(seconds):
        sleeps.append(seconds)
        clock.value += seconds

    wrapped = client.cold_start_retry(
        lambda **kwargs: (_ for _ in ()).throw(RuntimeError(COLD_START)),
        cold_start_timeout=100,
        sleep=sleep,
        clock=clock,
    )
    with pytest.raises(client.ColdStartTimeout):
        wrapped(timeout=1)
    assert sleeps == []


def test_retry_explicit_zero_grant_does_not_fall_back_to_cold_start_timeout():
    calls = []
    wrapped = client.cold_start_retry(
        lambda **kwargs: calls.append(kwargs) or ("patch", {}),
        cold_start_timeout=100,
        sleep=lambda seconds: None,
        clock=lambda: 0.0,
    )
    with pytest.raises(client.ColdStartTimeout):
        wrapped(timeout=0)
    assert calls == []


def test_retry_subsecond_remaining_clamps_attempt_timeout():
    clock = AdvancingClock()
    timeouts = []
    short_cold_start = (
        'HTTP 503: {"ready": false, "stage": "starting", "retry_after_seconds": 0.4}'
    )

    def chat(**kwargs):
        timeouts.append(kwargs["timeout"])
        if len(timeouts) == 1:
            clock.value = 9.0
            raise RuntimeError(short_cold_start)
        return "patch", {}

    def sleep(seconds):
        clock.value += seconds

    wrapped = client.cold_start_retry(
        chat, cold_start_timeout=100, sleep=sleep, clock=clock
    )
    assert wrapped(timeout=10) == ("patch", {})
    assert timeouts[0] == 10
    assert timeouts[1] == pytest.approx(0.6, abs=1e-9)
    assert timeouts[1] <= 0.6 + 1e-9


def test_retry_deadline_is_per_completion_not_construction():
    clock = AdvancingClock()
    calls = []

    def chat(**kwargs):
        calls.append(1)
        if len(calls) == 1:
            raise RuntimeError(COLD_START)
        return "patch", {}

    wrapped = client.cold_start_retry(
        chat,
        cold_start_timeout=10,
        sleep=lambda seconds: setattr(clock, "value", clock.value + seconds),
        clock=clock,
    )
    clock.value = 1000
    assert wrapped(timeout=10) == ("patch", {})
    assert len(calls) == 2


def test_cold_start_retry_is_bounded_and_ignores_other_5xx():
    with pytest.raises(client.ColdStartTimeout):
        client.cold_start_retry(
            lambda **kwargs: (_ for _ in ()).throw(RuntimeError(COLD_START)),
            cold_start_timeout=1,
            sleep=lambda seconds: None,
            clock=lambda: 0.0,
        )()
    with pytest.raises(RuntimeError):
        client.cold_start_retry(
            lambda **kwargs: (_ for _ in ()).throw(RuntimeError("HTTP 500: boom")),
            cold_start_timeout=100,
            sleep=lambda seconds: None,
            clock=lambda: 0.0,
        )()
