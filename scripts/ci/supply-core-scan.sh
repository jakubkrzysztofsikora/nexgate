#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$repo_root"

supply_core="${SUPPLY_CORE_BIN:-supply-core}"
all_actions="${1:-}"
if [[ "${EVENT_NAME:-}" == "pull_request" ]]; then
  echo "pull_request events are forbidden on Tailnet-connected self-hosted runners" >&2
  exit 1
fi
base="${EVENT_BEFORE:-}"
if [[ "${EVENT_NAME:-}" == "workflow_dispatch" || -z "$base" ]]; then
  base="$(git rev-parse HEAD^ 2>/dev/null || true)"
fi
if [[ -z "$base" ]] || ! git cat-file -e "${base}^{commit}" 2>/dev/null; then
  base="$(git rev-list --max-parents=0 HEAD | tail -1)"
fi

[[ -n "${RUNNER_TEMP:-}" ]] || { echo "RUNNER_TEMP is required" >&2; exit 1; }
scope="$RUNNER_TEMP/supply-core-scope"
rm -rf "$scope"
mkdir -p "$scope"

copy_file() {
  local scan_file="$1"
  [[ -f "$scan_file" ]] || return 0
  mkdir -p "$scope/$(dirname "$scan_file")"
  cp -- "$scan_file" "$scope/$scan_file"
}

if [[ "$all_actions" == "--all-actions" ]]; then
  while IFS= read -r scan_file; do
    copy_file "$scan_file"
  done < <(find .github/workflows .forgejo/workflows -maxdepth 1 -type f \( -name '*.yml' -o -name '*.yaml' \) | sort)
fi

while IFS= read -r scan_file; do
  case "$scan_file" in
    .github/workflows/*|.forgejo/workflows/*|Dockerfile*|*/Dockerfile*|compose.yml|*/compose.yml|compose.yaml|*/compose.yaml|docker-compose*.yml|*/docker-compose*.yml|docker-compose*.yaml|*/docker-compose*.yaml)
      copy_file "$scan_file"
      ;;
  esac
done < <(git diff --name-only --diff-filter=ACMR "$base" HEAD)

"$supply_core" scan-actions "$scope" --annotations
"$supply_core" scan-docker "$scope"
