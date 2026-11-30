#!/usr/bin/env bash
# Standby gateway entrypoint for Scaleway Serverless Containers (Option B1).
# The platform health check requires port $PORT to accept connections within
# ~60-90s of boot, but tailscale join takes 75-120s. LiteLLM therefore starts
# FIRST (binding the port), and the tailnet join/serve runs in the background;
# the svc advertisement lands once joined.
set -eu

PORT="${PORT:-8080}"
LITELLM_HOST_BIND="0.0.0.0"
TS_STATE="/var/lib/tailscale"
export PATH="/usr/local/bin:/usr/bin:/bin:${PATH}"

mkdir -p "${TS_STATE}"

term() {
  kill %1 %2 %3 2>/dev/null || true
  wait
}
trap term TERM INT

# --- LiteLLM first: bind the health-check port immediately ---
while true; do
  litellm --config /app/config.yaml --host "${LITELLM_HOST_BIND}" --port "${PORT}" &
  LIT_PID=$!
  wait "${LIT_PID}"
  code=$?
  echo "litellm exited ${code}; restarting in 5s" >&2
  sleep 5
done &
supervise_pid=$!

# --- tailnet join + svc advertisement in background ---
(
  tailscaled --tun=userspace-networking --statedir="${TS_STATE}" &
  TS_PID=$!

  for _ in $(seq 1 30); do
    tailscale status >/dev/null 2>&1 && break
    sleep 1
  done

  tailscale up \
    --authkey="${TS_AUTHKEY:?TS_AUTHKEY required}" \
    --hostname="${TS_HOSTNAME:-nexgate-scw}" \
    --accept-dns=false

  # Admin approval (or an autoApprovers ACL entry) is required before traffic
  # moves here; pending advertisement is not fatal.
  tailscale serve --service=svc:litellm --https=443 "http://127.0.0.1:${PORT}"
  tailscale serve --service=svc:litellm --http=80 "http://127.0.0.1:${PORT}"
  tailscale serve advertise svc:litellm || true

  wait "${TS_PID}"
) &
join_pid=$!

wait
