#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo_root"

command -v cargo >/dev/null 2>&1 || { echo "cargo is required" >&2; exit 1; }
command -v cargo-audit >/dev/null 2>&1 || {
  echo "cargo-audit is required on the Forgejo runner" >&2
  exit 1
}

cargo fmt --all --check
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
cargo audit --deny warnings
