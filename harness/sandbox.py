"""Fail-closed Docker sandbox for helper scripts."""

from __future__ import annotations

import shutil
import subprocess
import uuid
from dataclasses import dataclass
from pathlib import Path

from .canonical import sha256_hex
from .errors import SandboxError, SandboxUnavailable

LANGUAGES = {"python": ("python", "-I", "-")}


@dataclass(frozen=True)
class SandboxConfig:
    docker: str = "docker"
    image: str = "python:3.12-slim"
    timeout_s: int = 30
    memory: str = "256m"
    cpus: str = "0.5"
    pids: int = 64
    tmpfs_mb: int = 16
    max_script_bytes: int = 256 * 1024
    max_output_bytes: int = 64 * 1024

    @classmethod
    def from_dict(cls, data: dict | None) -> SandboxConfig:
        data = data or {}
        return cls(
            docker=str(data.get("docker", "docker")),
            image=str(data.get("image", "python:3.12-slim")),
            timeout_s=int(data.get("timeout_s", 30)),
            memory=str(data.get("memory", "256m")),
            cpus=str(data.get("cpus", "0.5")),
            pids=int(data.get("pids", 64)),
            tmpfs_mb=int(data.get("tmpfs_mb", 16)),
            max_script_bytes=int(data.get("max_script_bytes", 256 * 1024)),
            max_output_bytes=int(data.get("max_output_bytes", 64 * 1024)),
        )


def docker_available(config: SandboxConfig) -> bool:
    binary = shutil.which(config.docker)
    if binary is None:
        return False
    try:
        result = subprocess.run(
            [binary, "info", "--format", "{{.ServerVersion}}"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return False
    return result.returncode == 0


def run_script(script: str, config: SandboxConfig, *, language: str = "python") -> dict:
    if language not in LANGUAGES:
        raise SandboxError(f"unsupported sandbox language: {language}")
    encoded = script.encode("utf-8")
    if len(encoded) > config.max_script_bytes:
        raise SandboxError("script exceeds the sandbox size limit")
    binary = shutil.which(config.docker)
    if binary is None:
        raise SandboxUnavailable(f"docker binary not found: {config.docker}")
    if not docker_available(config):
        raise SandboxUnavailable("docker daemon is not reachable; refusing to run unsandboxed")

    name = f"harness-{uuid.uuid4().hex[:12]}"
    command = [
        binary,
        "run",
        "--rm",
        "-i",
        "--name",
        name,
        "--network",
        "none",
        "--read-only",
        "--tmpfs",
        f"/tmp:rw,noexec,nosuid,size={config.tmpfs_mb}m",
        "--user",
        "65534:65534",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        str(config.pids),
        "--memory",
        config.memory,
        "--memory-swap",
        config.memory,
        "--cpus",
        config.cpus,
        "--workdir",
        "/tmp",
        config.image,
        *LANGUAGES[language],
    ]
    try:
        process = subprocess.Popen(
            command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
    except OSError as error:
        raise SandboxUnavailable(f"failed to start docker: {error}") from error

    timed_out = False
    try:
        stdout, stderr = process.communicate(encoded, timeout=config.timeout_s)
    except subprocess.TimeoutExpired:
        timed_out = True
        subprocess.run([binary, "kill", name], capture_output=True, timeout=10, check=False)
        process.kill()
        stdout, stderr = process.communicate()
    finally:
        if timed_out:
            subprocess.run([binary, "rm", "-f", name], capture_output=True, timeout=10, check=False)

    stdout_text = stdout[: config.max_output_bytes].decode("utf-8", "replace")
    stderr_text = stderr[: config.max_output_bytes].decode("utf-8", "replace")
    return {
        "exit_code": None if timed_out else process.returncode,
        "timed_out": timed_out,
        "stdout": stdout_text,
        "stderr": stderr_text,
        "stdout_sha256": sha256_hex(stdout),
        "stderr_sha256": sha256_hex(stderr),
        "script_sha256": sha256_hex(encoded),
        "truncated": len(stdout) > config.max_output_bytes or len(stderr) > config.max_output_bytes,
        "image": config.image,
        "network": "none",
    }


def run_file(path: Path, config: SandboxConfig, *, language: str = "python") -> dict:
    if path.stat().st_size > config.max_script_bytes:
        raise SandboxError("script exceeds the sandbox size limit")
    return run_script(path.read_text(encoding="utf-8"), config, language=language)
