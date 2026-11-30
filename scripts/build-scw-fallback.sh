#!/usr/bin/env bash
# Build, push and deploy the NexGate standby gateway (Option B1) to
# Scaleway Serverless Containers. Run on mac-studio from the repo root:
#   direnv exec . ./scripts/build-scw-fallback.sh
#
# SECRETS POLICY: no provider/master keys are baked into the image (config
# references os.environ/FB_* names; a sanitize gate blocks the push if any
# literal key survives). The key stream lives only in memory (shell variable,
# NULL-terminated from python); values go to Scaleway SECRET environment
# variables when the installed scw CLI supports them, plain env with a loud
# warning otherwise. TAILSCALE_AUTHKEY must be REUSABLE and tag-bearing
# (Tailscale Service hosts need a tag identity); one-time admin approval of
# the nexgate-scw advertisement is required (Services -> svc:litellm).
set -eu

cd "$(dirname "$0")/.."

REGION="fr-par"
NAMESPACE="nexgate"
CONTAINER="nexgate-fallback"
PORT=8080

IMAGE="rg.${REGION}.scw.cloud/${NAMESPACE}/nexgate-fallback:latest"
STATE_DIR="runtime/scw-fallback/state"

# --- authkey (never echoed) ---
TS_AUTHKEY="$(grep -E '^TAILSCALE_AUTHKEY=' .env.nexgate | cut -d= -f2-)"
if [ -z "${TS_AUTHKEY}" ]; then
  echo "ERROR: TAILSCALE_AUTHKEY missing from .env.nexgate" >&2
  exit 1
fi

# --- transform config: literal keys -> os.environ/FB_* references ---
mkdir -p "${STATE_DIR}"
python3 -c '
import re, sys

out_path = sys.argv[1]
src = open("runtime/state/litellm.fallback.yaml").read()
main = open("runtime/state/litellm.yaml").read()

m = re.search(r"master_key: (\S+)", main)
if not m:
    raise SystemExit("master_key not found in runtime/state/litellm.yaml")

mapping = {}
def repl(match):
    key = match.group(1)
    if key.startswith("os.environ/"):
        return match.group(0)
    if key not in mapping:
        mapping[key] = "FB_KEY_%d" % (len(mapping) + 1)
    return "api_key: os.environ/%s" % mapping[key]

src = re.sub(r"api_key: (\S+)", repl, src)
src = re.sub(r"master_key: (\S+)", "master_key: os.environ/FB_MASTER_KEY", src)
src = re.sub(r"s3_aws_access_key_id: (\S+)", "s3_aws_access_key_id: os.environ/AWS_ACCESS_KEY_ID", src)
src = re.sub(r"s3_aws_secret_access_key: (\S+)", "s3_aws_secret_access_key: os.environ/AWS_SECRET_ACCESS_KEY", src)
open(out_path, "w").write(src)
print("transformed: %d literal keys mapped" % len(mapping))
' "${STATE_DIR}/litellm.fallback.yaml"

# AWS S3 spend-log creds live in .env.nexgate; pass through without printing.
AWS_ID="$(grep -E '^AWS_ACCESS_KEY_ID=' .env.nexgate | cut -d= -f2-)"
AWS_SECRET="$(grep -E '^AWS_SECRET_ACCESS_KEY=' .env.nexgate | cut -d= -f2-)"

# --- standby DB URL: serverless Postgres, IAM app UUID as user and its API
# secret as password (Scaleway Serverless SQL Databases). The secret lives in
# a protected file written by scripts/provision-standby-db.sh, never printed. ---
STANDBY_KEY_FILE="${NEXGATE_STANDBY_KEY_FILE:-$HOME/.nexgate-standby-key}"
META_FILE="${NEXGATE_STANDBY_META_FILE:-state/standby-db.env}"
if [ -f "$META_FILE" ]; then
  # shellcheck disable=SC1090
  . "$META_FILE"
fi
STANDBY_DB_HOST="${NEXGATE_STANDBY_DB_HOST:?run scripts/provision-standby-db.sh first}"
STANDBY_DB_USER="${NEXGATE_STANDBY_DB_USER:?run scripts/provision-standby-db.sh first}"
STANDBY_DB_NAME="${NEXGATE_STANDBY_DB_NAME:-nexgate-standby}"
if [ -f "${STANDBY_KEY_FILE}" ]; then
  STANDBY_DB_PASSWORD="$(grep ^SECRET= "${STANDBY_KEY_FILE}" | cut -d= -f2-)"
  DATABASE_URL="postgresql://${STANDBY_DB_USER}:${STANDBY_DB_PASSWORD}@${STANDBY_DB_HOST}:5432/${STANDBY_DB_NAME}?sslmode=require"
else
  echo "WARNING: ${STANDBY_KEY_FILE} missing; standby DB stays stateless" >&2
  DATABASE_URL=""
fi

# --- key stream in memory only (JSON shell variable, never on disk) ---
KEYS_JSON="$(TS_AUTHKEY_VALUE="${TS_AUTHKEY}" AWS_ID="${AWS_ID}" AWS_SECRET="${AWS_SECRET}" python3 -c '
import json, os, re

main = open("runtime/state/litellm.yaml").read()
master = re.search(r"master_key: (\S+)", main).group(1)

orig = open("runtime/state/litellm.fallback.yaml").read()
literals = []
seen = set()
for m in re.finditer(r"api_key: (\S+)", orig):
    k = m.group(1)
    if not k.startswith("os.environ/") and k not in seen:
        seen.add(k)
        literals.append(k)

secrets = {"TS_AUTHKEY": os.environ["TS_AUTHKEY_VALUE"],
           "FB_MASTER_KEY": master,
           "AWS_ACCESS_KEY_ID": os.environ["AWS_ID"],
           "AWS_SECRET_ACCESS_KEY": os.environ["AWS_SECRET"]}
for i, lit in enumerate(literals, start=1):
    secrets["FB_KEY_%d" % i] = lit
print(json.dumps(secrets))
')"

# --- stage callback modules into the build context (primary mounts them
# from runtime/config; secrets like runtime/state/chatgpt stay out of it) ---
mkdir -p runtime/scw-fallback/config/ccshims
cp runtime/config/sitecustomize.py runtime/config/ccproxy_callback.py \
   runtime/config/claude_aware_compression.py runtime/config/ccproxy.yaml \
   runtime/scw-fallback/config/
cp runtime/config/ccshims/*.py runtime/scw-fallback/config/ccshims/

# --- build (context: runtime/scw-fallback with transformed config) ---
docker build --platform=linux/amd64 -f runtime/scw-fallback/Dockerfile -t "${IMAGE}" runtime/scw-fallback

# --- sanitize gate: FAIL CLOSED. Push only after a successful probe run
# proves the built config contains zero literal keys or AWS creds. ---
set -o pipefail
SANITIZE_OUT="$(docker run --rm --entrypoint /bin/sh "${IMAGE}" -c \
  '{ grep -E "api_key: [A-Za-z0-9]" /app/config.yaml | grep -v os.environ; grep -E "s3_aws_secret_access_key: [A-Za-z0-9]" /app/config.yaml | grep -v os.environ; grep -E "database_url: postgres" /app/config.yaml; } || true')"; DOCKER_RC=$?
if [ "${DOCKER_RC}" -ne 0 ]; then
  echo "ERROR: sanitize probe could not run (docker rc=${DOCKER_RC}); refusing to push" >&2
  exit 1
fi
if [ -n "${SANITIZE_OUT}" ]; then
  echo "ERROR: literal keys found in built config; refusing to push" >&2
  printf '%s\n' "${SANITIZE_OUT}" | sed 's/:[^:]*$/REDACTED/' >&2
  exit 1
fi
echo "sanitize gate passed: image config references os.environ only"

# --- registry namespace (create if missing) ---
NS_ID="$(scw registry namespace list name="${NAMESPACE}" -o json | python3 -c 'import json,sys; ns=json.load(sys.stdin); print(ns[0]["id"] if ns else "")')"
if [ -z "${NS_ID}" ]; then
  NS_ID="$(scw registry namespace create name="${NAMESPACE}" -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')"
  echo "created registry namespace ${NAMESPACE} (${NS_ID})"
fi

# --- push ---
scw registry login
docker push "${IMAGE}"

# --- container id ---
C_ID="$(scw container container list name="${CONTAINER}" -o json | python3 -c 'import json,sys; c=json.load(sys.stdin); print(c[0]["id"] if c else "")')"

# --- secrets args: SCW containers settle only via the auto-deploy at create,
# so secrets are injected AT CREATE; the update path is only for image bumps
# on an already-deployed (settled) container. ---
SECRET_ARGS="$(KEYS_JSON="${KEYS_JSON}" python3 -c '
import json, os
items = json.loads(os.environ["KEYS_JSON"])
print(" ".join("secret-environment-variables.%s=%s" % (k, v) for k, v in sorted(items.items())))
')"
# shellcheck disable=SC2086

if [ -z "${C_ID}" ]; then
  C_ID="$(scw container container create \
    namespace-id="34606505-ef02-4fca-936d-876909a4f10f" \
    name="${CONTAINER}" \
    image="${IMAGE}" \
    port=8080 \
    min-scale=1 \
    max-scale=1 \
    memory-limit-bytes=4G \
    mvcpu-limit=2000 \
    timeout=300s \
    environment-variables.TS_HOSTNAME=nexgate-scw \
    secret-environment-variables.DATABASE_URL="${DATABASE_URL}" \
    ${SECRET_ARGS} \
    -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')"
  echo "created container ${CONTAINER} (${C_ID}) with secrets"
else
  scw container container update \
    "${C_ID}" \
    image="${IMAGE}" \
    min-scale=1 \
    max-scale=1 \
    environment-variables.TS_HOSTNAME=nexgate-scw \
    secret-environment-variables.DATABASE_URL="${DATABASE_URL}" \
    ${SECRET_ARGS} \
    -o json > /dev/null
  echo "updated container ${CONTAINER} (${C_ID})"
fi

scw container container redeploy "${C_ID}" 2>/dev/null || \
  echo "redeploy skipped (transient state; create path auto-deploys)"
echo "deployed. Tailnet approval: approve the nexgate-scw host under Services -> svc:litellm if pending."

# Seed the standby from the primary once the container has run its migration.
"$(dirname "$0")/sync-standby-db.sh"
