#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo_root"

for tool in cargo python3 syft tar sha256sum; do
  command -v "$tool" >/dev/null 2>&1 || { echo "$tool is required" >&2; exit 1; }
done
python3 -c 'import sys, tomllib; sys.exit(sys.version_info < (3, 11))' || {
  echo "Python 3.11+ with tomllib is required" >&2
  exit 1
}

version="$(python3 - <<'PY'
import tomllib
with open("Cargo.toml", "rb") as source:
    print(tomllib.load(source)["package"]["version"])
PY
)"
arch="$(uname -m)"
commit="${GITHUB_SHA:-$(git rev-parse HEAD 2>/dev/null || echo unknown)}"
case "$commit" in
  *[!0-9a-fA-F]*|"") commit="unknown" ;;
esac

cargo build --release --locked
target_dir="${CARGO_TARGET_DIR:-target}"
candidate="$target_dir/release/nexgate"
# Validate the checked-in example without contacting any configured provider.
"$candidate" --config config/nexgate.example.toml check

rm -rf dist
stage="dist/stage/nexgate"
mkdir -p "$stage/bin" "$stage/share/nexgate"
install -m 0755 "$candidate" "$stage/bin/nexgate"
install -m 0644 config/nexgate.example.toml "$stage/share/nexgate/config.example.toml"
install -m 0644 README.md LICENSE "$stage/share/nexgate/"

syft dir:. \
  --source-name nexgate \
  --source-version "$version" \
  --exclude './.git' \
  --exclude './.venv' \
  --exclude './target' \
  --exclude './dist' \
  -o spdx-json > "$stage/share/nexgate/sbom.spdx.json"

cat > "$stage/BUILD-INFO" <<EOF
name=nexgate
version=$version
commit=$commit
arch=$arch
profile=release
locked=true
EOF

archive="nexgate-$version-linux-$arch.tar.gz"
tar --sort=name --mtime="@${SOURCE_DATE_EPOCH:-0}" --owner=0 --group=0 \
  --numeric-owner -czf "dist/$archive" -C dist/stage nexgate
(
  cd dist
  sha256sum "$archive" > SHA256SUMS
)
printf 'artifact=%s\n' "$archive"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
  printf 'artifact=%s\n' "$archive" >> "$GITHUB_OUTPUT"
fi
