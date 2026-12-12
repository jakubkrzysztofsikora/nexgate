import pytest
from helpers import local_http

from harness.egress import EgressConfig, fetch
from harness.errors import EgressError


def loopback_config(**overrides) -> EgressConfig:
    values = {
        "allow": ("127.0.0.1",),
        "allow_loopback": True,
        "allow_http": True,
        "max_bytes": 64 * 1024,
        "timeout_s": 5,
    }
    values.update(overrides)
    return EgressConfig(**values)


def test_loopback_is_blocked_by_default():
    with local_http() as url, pytest.raises(EgressError):
        fetch(url, EgressConfig(allow=("127.0.0.1",)))


def test_loopback_fetch_when_explicitly_enabled():
    with local_http(body=b"<html>hello</html>") as url:
        result = fetch(url, loopback_config())
        assert result["status"] == 200
        assert "hello" in result["body"]
        assert result["bytes"] == len(b"<html>hello</html>")


def test_http_scheme_rejected_by_default():
    with local_http() as url, pytest.raises(EgressError, match="scheme"):
        fetch(url, loopback_config(allow_http=False))


def test_host_must_be_allowlisted():
    with local_http() as url, pytest.raises(EgressError):
        fetch(url, loopback_config(allow=("example.com",)))


def test_private_resolution_is_blocked():
    def resolver(_host, _port):
        return [(2, 1, 6, "", ("10.0.0.5", 443))]

    with pytest.raises(EgressError, match="private address"):
        fetch(
            "https://example.com/",
            EgressConfig(allow=("example.com",)),
            resolver=resolver,
        )


def test_redirect_to_unlisted_host_is_rejected():
    with local_http(status=302, headers={"Location": "https://169.254.169.254/latest"}) as url, \
         pytest.raises(EgressError):
        fetch(url, loopback_config())


def test_response_size_cap():
    with local_http(body=b"x" * 2048) as url, pytest.raises(EgressError, match="exceeds"):
        fetch(url, loopback_config(max_bytes=128))
