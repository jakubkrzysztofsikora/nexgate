#!/usr/bin/env bash
set -euo pipefail

# Configure an optional Cargo sparse-registry proxy without writing credentials.
# Python/uv proxy URLs are consumed only by the calling workflow step.
proxy_url="${NEXGATE_CARGO_PROXY_URL:-}"
if [[ -z "$proxy_url" ]]; then
  echo "Cargo package proxy: disabled (using the locked default registry)"
  exit 0
fi

[[ -n "${RUNNER_TEMP:-}" ]] || {
  echo "RUNNER_TEMP is required; refusing to modify a developer Cargo config" >&2
  exit 1
}
[[ -n "${GITHUB_ENV:-}" ]] || {
  echo "GITHUB_ENV is required to export the isolated CARGO_HOME" >&2
  exit 1
}

quoted_url="$(python3 - "$proxy_url" "${NEXGATE_PACKAGE_PROXY_ALLOW_HTTP:-false}" <<'PY'
import json
import sys
from urllib.parse import urlsplit

raw, allow_http = sys.argv[1], sys.argv[2].lower() == "true"
if not raw.startswith("sparse+"):
    raise SystemExit("NEXGATE_CARGO_PROXY_URL must start with sparse+")
url = urlsplit(raw.removeprefix("sparse+"))
if url.scheme not in {"https", "http"} or not url.hostname:
    raise SystemExit("Cargo proxy must be an absolute HTTP(S) URL")
if url.username or url.password or url.query or url.fragment:
    raise SystemExit("Cargo proxy URL must not contain credentials, a query, or a fragment")
loopback = url.hostname in {"127.0.0.1", "::1", "localhost"}
if url.scheme != "https" and not loopback and not allow_http:
    raise SystemExit(
        "plain HTTP is allowed only for loopback; set "
        "NEXGATE_PACKAGE_PROXY_ALLOW_HTTP=true only for a private tailnet mirror"
    )
print(json.dumps(raw))
PY
)"

cargo_home="$RUNNER_TEMP/nexgate-cargo-home"
mkdir -p "$cargo_home"
chmod 700 "$cargo_home"
config="$cargo_home/config.toml"
umask 077
cat > "$config" <<EOF
# Generated only for this CI job. The token stays in the process environment.
[source.crates-io]
replace-with = "nexgate"

[source.nexgate]
registry = $quoted_url
EOF

printf 'CARGO_HOME=%s\n' "$cargo_home" >> "$GITHUB_ENV"
echo "Cargo package proxy: enabled; credentials are not written to disk"
