from pathlib import Path

import pytest

from harness.sandbox import SandboxConfig, docker_available, run_script

pytestmark = pytest.mark.skipif(
    not docker_available(SandboxConfig()), reason="docker daemon is not available"
)


def test_script_cannot_write_the_root_filesystem():
    script = """
try:
    open("/escape.txt", "w").write("x")
    print("wrote")
except OSError:
    print("blocked")
"""
    result = run_script(script, SandboxConfig(timeout_s=20))
    assert result["exit_code"] == 0
    assert result["stdout"].strip() == "blocked"


def test_script_cannot_see_host_paths_or_docker_socket():
    script = f"""
import os
print(os.path.exists({str(Path(__file__).resolve())!r}))
print(os.path.exists("/var/run/docker.sock"))
print(os.path.exists("/etc/passwd"))
"""
    result = run_script(script, SandboxConfig(timeout_s=20))
    assert result["exit_code"] == 0
    host_file, docker_socket, passwd = result["stdout"].strip().splitlines()
    assert host_file == "False"
    assert docker_socket == "False"
    assert passwd == "True"


def test_process_limit_is_enforced():
    script = """
import os, time
children = []
try:
    for _ in range(50):
        pid = os.fork()
        if pid == 0:
            time.sleep(2)
            os._exit(0)
        children.append(pid)
    print("unlimited")
except OSError:
    print("limited")
finally:
    for pid in children:
        try:
            os.kill(pid, 9)
        except OSError:
            pass
"""
    result = run_script(script, SandboxConfig(timeout_s=20, pids=16))
    assert result["exit_code"] == 0
    assert result["stdout"].strip() == "limited"
