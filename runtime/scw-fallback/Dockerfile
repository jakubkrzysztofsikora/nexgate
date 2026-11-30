FROM python:3.13-slim-bookworm@sha256:ed86c82274b3c69b52fb5820f358f0bd7df0b603332063cb5c6e32bd220c3e6e

ARG TAILSCALE_VERSION=stable
ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl gnupg tini jq ripgrep git build-essential openssl libffi-dev && \
    rm -rf /var/lib/apt/lists/*

# Tailscale official repo (v1.86+ required for `tailscale serve --service`)
RUN curl -fsSL https://pkgs.tailscale.com/stable/debian/bookworm.noarmor.gpg \
      | tee /usr/share/keyrings/tailscale-archive-keyring.gpg >/dev/null && \
    echo "deb [signed-by=/usr/share/keyrings/tailscale-archive-keyring.gpg] https://pkgs.tailscale.com/stable/debian bookworm main" \
      > /etc/apt/sources.list.d/tailscale.list && \
    apt-get update && apt-get install -y --no-install-recommends tailscale && \
    rm -rf /var/lib/apt/lists/*

# Mirror the primary (Dockerfile.litellm) runtime surface: same litellm pin,
# claude-ccproxy (provides the ccproxy_callback/ccshims imports), a2a-sdk,
# prisma, and the fastapi downgrade pin. fastapi pinned LAST: >=0.141 removed
# the private get_flat_dependant that litellm 1.95+ proxy still imports.
RUN pip install --no-cache-dir uv && \
    uv pip install --system "litellm[proxy]==1.100.1" "a2a-sdk==1.1.2" "claude-ccproxy==1.2.0" prisma opentelemetry-api opentelemetry-sdk tenacity && \
    uv pip install --system "fastapi==0.139.0" && \
    mkdir -p /app && ln -s /usr/local/lib/python3.13/site-packages/ccproxy /app/ccproxy && \
    prisma generate --schema /usr/local/lib/python3.13/site-packages/litellm/proxy/schema.prisma

ENV USE_PRISMA_MIGRATE=True \
    LITELLM_MIGRATION_DIR=/app/migrations \
    PRISMA_BINARY_CACHE_DIR=/tmp/prisma \
    PYTHONPATH=/app
RUN mkdir -p /app/migrations /tmp/prisma && chmod -R 777 /app/migrations /tmp/prisma

# Callback modules mounted from runtime/config on the primary; baked here.
COPY config/sitecustomize.py config/ccproxy_callback.py config/claude_aware_compression.py /app/
COPY config/ccproxy.yaml /app/
COPY config/ccshims/ /app/ccshims/

COPY entrypoint.sh /app/entrypoint.sh
COPY state/litellm.fallback.yaml /app/config.yaml
RUN chmod +x /app/entrypoint.sh

WORKDIR /app
# tini reaps litellm children across restarts (no docker --init on Serverless)
ENTRYPOINT ["/usr/bin/tini", "--", "/app/entrypoint.sh"]
