#!/usr/bin/env bash
set -euo pipefail
umask 077

# Transactional, rootless systemd deployment on the machine running the
# explicitly labelled Forgejo deployment runner. No SSH or public bind is used.
archive="${1:-}"
[[ -n "$archive" && -f "$archive" ]] || {
  echo "usage: $0 /absolute/path/to/nexgate-VERSION-linux-ARCH.tar.gz" >&2
  exit 2
}
for tool in curl python3 realpath sha256sum systemctl tar; do
  command -v "$tool" >/dev/null 2>&1 || { echo "$tool is required" >&2; exit 1; }
done

deploy_dir="${NEXGATE_DEPLOY_DIR:-$HOME/.local/share/nexgate}"
config="${NEXGATE_DEPLOY_CONFIG:-$HOME/.config/nexgate/config.toml}"
env_file="${NEXGATE_DEPLOY_ENV_FILE:-}"
service="${NEXGATE_DEPLOY_SERVICE:-nexgate.service}"
health_url="${NEXGATE_DEPLOY_HEALTH_URL:-http://127.0.0.1:4000/healthz}"

[[ "$deploy_dir" == /* && "$config" == /* ]] || {
  echo "deployment and config paths must be absolute" >&2
  exit 1
}
[[ -f "$config" ]] || { echo "operator config is missing" >&2; exit 1; }
[[ "$service" =~ ^[a-zA-Z0-9_.@-]+\.service$ ]] || {
  echo "invalid systemd service name" >&2
  exit 1
}
if [[ -n "$env_file" && ( "$env_file" != /* || ! -f "$env_file" ) ]]; then
  echo "NEXGATE_DEPLOY_ENV_FILE must be an existing absolute path" >&2
  exit 1
fi
# These values are interpolated into systemd directives. Reject whitespace,
# specifier expansion, and control characters rather than escaping ambiguously.
if [[ "$deploy_dir" =~ [[:space:][:cntrl:]] || "$config" =~ [[:space:][:cntrl:]] || "$env_file" =~ [[:space:][:cntrl:]] ]] || \
  [[ "$deploy_dir" == *%* || "$config" == *%* || "$env_file" == *%* ]]; then
  echo "deployment paths must not contain whitespace, control characters, or %" >&2
  exit 1
fi

archive="$(realpath "$archive")"
checksums="$(dirname "$archive")/SHA256SUMS"
[[ -f "$checksums" ]] || { echo "SHA256SUMS is missing beside the artifact" >&2; exit 1; }
archive_name="$(basename "$archive")"
expected="$(awk -v name="$archive_name" '$2 == name {print $1}' "$checksums")"
[[ "$expected" =~ ^[0-9a-fA-F]{64}$ ]] || {
  echo "artifact has no valid checksum entry" >&2
  exit 1
}
printf '%s  %s\n' "$expected" "$archive" | sha256sum -c - >/dev/null

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
python3 - "$archive" <<'PY'
import sys
import tarfile
from pathlib import PurePosixPath

with tarfile.open(sys.argv[1], "r:gz") as archive:
    for member in archive:
        path = PurePosixPath(member.name)
        if path.is_absolute() or ".." in path.parts:
            raise SystemExit("artifact contains an unsafe path")
        if not (member.isdir() or member.isreg()):
            raise SystemExit("artifact links and special files are forbidden")
PY
tar --no-same-owner -xzf "$archive" -C "$work"
[[ -x "$work/nexgate/bin/nexgate" ]] || { echo "artifact binary is missing" >&2; exit 1; }

# Parse the operator's real config with the candidate before stopping the
# current service. This command does not contact providers or print secrets.
"$work/nexgate/bin/nexgate" --config "$config" check

release_id="$(date -u +%Y%m%dT%H%M%SZ)-${GITHUB_SHA:-manual}"
release_id="${release_id//[^a-zA-Z0-9_.-]/}"
release="$deploy_dir/releases/$release_id"
[[ ! -e "$release" ]] || { echo "release directory already exists" >&2; exit 1; }
mkdir -p "$deploy_dir/releases"
cp -a "$work/nexgate" "$release"
chmod 700 "$deploy_dir" "$deploy_dir/releases" "$release"
chmod 600 "$release/BUILD-INFO"
find "$release/share" -type f -exec chmod 600 {} +

unit_dir="$HOME/.config/systemd/user"
unit="$unit_dir/$service"
mkdir -p "$unit_dir"
chmod 700 "$unit_dir"
exec_start="$deploy_dir/current/bin/nexgate --config $config serve"
{
  printf '[Unit]\n'
  printf 'Description=NexGate local-first AI gateway\n'
  printf 'After=network-online.target\n'
  printf 'Wants=network-online.target\n\n'
  printf '[Service]\n'
  printf 'Type=simple\n'
  printf 'WorkingDirectory=%s\n' "$deploy_dir"
  printf 'ExecStart=%s\n' "$exec_start"
  if [[ -n "$env_file" ]]; then
    printf 'EnvironmentFile=%s\n' "$env_file"
  fi
  printf 'Restart=on-failure\nRestartSec=2s\nUMask=0077\n'
  printf 'NoNewPrivileges=true\nPrivateTmp=true\nPrivateDevices=true\n'
  printf 'ProtectSystem=strict\nProtectHome=read-only\n'
  printf 'ProtectKernelTunables=true\nProtectControlGroups=true\n'
  printf 'RestrictSUIDSGID=true\nLockPersonality=true\n'
  printf 'MemoryDenyWriteExecute=true\nCapabilityBoundingSet=\nAmbientCapabilities=\n'
  printf 'RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6\n\n'
  printf '[Install]\nWantedBy=default.target\n'
} > "$work/unit"
chmod 600 "$work/unit"
install -m 600 "$work/unit" "$unit"

current="$deploy_dir/current"
previous=""
if [[ -L "$current" ]]; then
  previous="$(readlink "$current")"
fi
ln -s "$release" "$work/current"
mv -Tf "$work/current" "$current"
systemctl --user daemon-reload
systemctl --user enable "$service" >/dev/null
systemctl --user restart "$service"

healthy=false
for _ in {1..30}; do
  if systemctl --user is-active --quiet "$service" && \
    curl -fs --max-time 2 --connect-timeout 1 -o /dev/null "$health_url"; then
    healthy=true
    break
  fi
  sleep 1
done

if [[ "$healthy" != true ]]; then
  echo "health check failed; restoring the previous release" >&2
  if [[ -n "$previous" && -d "$previous" ]]; then
    ln -s "$previous" "$work/previous"
    mv -Tf "$work/previous" "$current"
    systemctl --user restart "$service"
  else
    rm -f "$current"
    systemctl --user stop "$service"
  fi
  exit 1
fi

printf 'NexGate deployment healthy: %s\n' "$release_id"
