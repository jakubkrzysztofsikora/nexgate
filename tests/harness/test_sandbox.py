import pytest

from harness.errors import SandboxError, SandboxUnavailable
from harness.sandbox import SandboxConfig, docker_available, run_script

pytestmark = pytest.mark.skipif(
    not docker_available(SandboxConfig()), reason="docker daemon is not available"
)


def test_python_runs_in_sandbox():
    result = run_script("print(6 * 7)", SandboxConfig(timeout_s=20))
    assert result["exit_code"] == 0
    assert result["stdout"].strip() == "42"
    assert result["timed_out"] is False
    assert result["network"] == "none"


def test_network_is_disabled():
    script = """
import socket
try:
    socket.create_connection(("1.1.1.1", 80), timeout=2)
    print("open")
except OSError:
    print("blocked")
"""
    result = run_script(script, SandboxConfig(timeout_s=20))
    assert result["exit_code"] == 0
    assert result["stdout"].strip() == "blocked"


def test_timeout_kills_the_container():
    result = run_script("import time; time.sleep(30)", SandboxConfig(timeout_s=1))
    assert result["timed_out"] is True
    assert result["exit_code"] is None


def test_unsupported_language_is_refused():
    with pytest.raises(SandboxError, match="unsupported"):
        run_script("console.log(1)", SandboxConfig(), language="javascript")


def test_missing_docker_fails_closed():
    with pytest.raises(SandboxUnavailable):
        run_script("print(1)", SandboxConfig(docker="/nonexistent/docker"))
