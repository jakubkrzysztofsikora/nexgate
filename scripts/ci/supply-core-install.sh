#!/usr/bin/env bash
set -euo pipefail

[[ -n "${RUNNER_TEMP:-}" && -n "${GITHUB_OUTPUT:-}" ]] || {
  echo "RUNNER_TEMP and GITHUB_OUTPUT are required" >&2
  exit 1
}

bin="${SUPPLY_CORE_BIN:-}"
if [[ -n "$bin" ]]; then
  [[ -x "$bin" ]] || { echo "SUPPLY_CORE_BIN is not executable" >&2; exit 1; }
elif command -v supply-core >/dev/null 2>&1; then
  bin="$(command -v supply-core)"
else
  url="${SUPPLY_CORE_DOWNLOAD_URL:-}"
  expected="${SUPPLY_CORE_SHA256:-}"
  [[ -n "$url" && "$expected" =~ ^[0-9a-fA-F]{64}$ ]] || {
    echo "Install supply-core on the runner, or set both SUPPLY_CORE_DOWNLOAD_URL and SUPPLY_CORE_SHA256" >&2
    exit 1
  }
  bin="$RUNNER_TEMP/supply-core"
  curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 \
    --retry 2 --retry-delay 2 --retry-connrefused \
    --connect-timeout 5 --max-time 90 "$url" -o "$bin"
  actual="$(sha256sum "$bin" | awk '{print $1}')"
  [[ "$actual" == "${expected,,}" ]] || {
    echo "supply-core checksum mismatch" >&2
    exit 1
  }
  chmod 700 "$bin"
fi

"$bin" --version
printf 'bin=%s\n' "$bin" >> "$GITHUB_OUTPUT"
