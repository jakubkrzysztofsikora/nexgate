#!/usr/bin/env bash
# Sync the NexGate standby Serverless SQL Database from the primary (macstudio)
# LiteLLM database. Revocation-safe and atomic: the whole sync runs in one
# transaction with ON_ERROR_STOP, so a failed COPY leaves the previous keys
# intact and exits nonzero.
#
# Only the COPY block is extracted: pg_dump emits session-level SET/set_config
# (notably search_path) that Scaleway shares across pooled clients, which makes
# unqualified lookups fail intermittently. All names are schema-qualified.
set -euo pipefail

PRIMARY_CONTAINER="${NEXGATE_PRIMARY_DB_CONTAINER:-nexgate-db-1}"
PRIMARY_DB="${NEXGATE_PRIMARY_DB:-nexgate}"
PRIMARY_USER="${NEXGATE_PRIMARY_DB_USER:-nexgate}"
STANDBY_KEY_FILE="${NEXGATE_STANDBY_KEY_FILE:-$HOME/.nexgate-standby-key}"
# Connection metadata is written by scripts/provision-standby-db.sh.
META_FILE="${NEXGATE_STANDBY_META_FILE:-state/standby-db.env}"
if [ -f "$META_FILE" ]; then
  # shellcheck disable=SC1090
  . "$META_FILE"
fi
STANDBY_HOST="${NEXGATE_STANDBY_DB_HOST:?run scripts/provision-standby-db.sh first}"
STANDBY_USER="${NEXGATE_STANDBY_DB_USER:?run scripts/provision-standby-db.sh first}"
STANDBY_DB="${NEXGATE_STANDBY_DB_NAME:-nexgate-standby}"

[ -f "$STANDBY_KEY_FILE" ] || { echo "missing $STANDBY_KEY_FILE" >&2; exit 1; }
STANDBY_PASSWORD="$(grep ^SECRET= "$STANDBY_KEY_FILE" | cut -d= -f2-)"

# The token table only exists after the container has run its migration. A
# query failure (unreachable destination, auth) is fatal; only a confirmed NULL
# result means "not migrated yet".
TABLE_STATE="$(PGHOST="$STANDBY_HOST" PGUSER="$STANDBY_USER" PGPASSWORD="$STANDBY_PASSWORD" PGSSLMODE=require PGPORT=5432 PGDATABASE="$STANDBY_DB" psql -t -A -c "SELECT coalesce(to_regclass(\$\$public.\"LiteLLM_VerificationToken\"\$\$)::text, \$\$MISSING\$\$);" 2>&1)" || { echo "standby query failed: $TABLE_STATE" >&2; exit 1; }
if [ "$TABLE_STATE" = "MISSING" ]; then
  echo "token table not present yet; run the container migration first" >&2
  exit 0
fi

TMP="$(mktemp)"
DATA="$(mktemp)"
trap 'rm -f "$TMP" "$DATA"' EXIT

docker exec "$PRIMARY_CONTAINER" pg_dump -U "$PRIMARY_USER" -d "$PRIMARY_DB" --data-only --table="\"LiteLLM_VerificationToken\"" > "$TMP"

awk '
  /^COPY public\."LiteLLM_VerificationToken"/ { inblock=1 }
  inblock { print }
  inblock && /^\\\.$/ { exit }
' "$TMP" > "$DATA"

grep -q "^COPY public.\"LiteLLM_VerificationToken\"" "$DATA" || { echo "COPY header missing" >&2; exit 1; }
grep -q "^\\\\\.$" "$DATA" || { echo "COPY terminator missing" >&2; exit 1; }

{
  echo "BEGIN;"
  echo "DROP TABLE IF EXISTS public._sync_staging;"
  echo "CREATE TABLE public._sync_staging (LIKE public.\"LiteLLM_VerificationToken\" INCLUDING DEFAULTS);"
  sed "s/COPY public\\.\"LiteLLM_VerificationToken\"/COPY public._sync_staging/" "$DATA"
  echo "DELETE FROM public.\"LiteLLM_VerificationToken\" t WHERE NOT EXISTS (SELECT 1 FROM public._sync_staging s WHERE s.token = t.token);"
  echo "INSERT INTO public.\"LiteLLM_VerificationToken\" SELECT * FROM public._sync_staging ON CONFLICT (token) DO UPDATE SET key_name = EXCLUDED.key_name, key_alias = EXCLUDED.key_alias, spend = EXCLUDED.spend, models = EXCLUDED.models, max_budget = EXCLUDED.max_budget, blocked = EXCLUDED.blocked, expires = EXCLUDED.expires, updated_at = EXCLUDED.updated_at;"
  echo "DROP TABLE public._sync_staging;"
  echo "COMMIT;"
} | PGHOST="$STANDBY_HOST" PGUSER="$STANDBY_USER" PGPASSWORD="$STANDBY_PASSWORD" PGSSLMODE=require PGPORT=5432 PGDATABASE="$STANDBY_DB" psql -v ON_ERROR_STOP=1 -q

echo "synced LiteLLM_VerificationToken to $STANDBY_DB"
