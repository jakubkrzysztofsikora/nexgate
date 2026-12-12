# Forgejo Actions: local CI and Tailnet deployment

The Forgejo pipelines are designed for a private Forgejo instance and runners
connected over a Tailnet. They do not contain Tailnet hostnames, local operator
paths, registry credentials, or provider keys.

## Pipelines

### `local-ci`

Runs on pushes to `main` and `rust-local-first`, or by manual dispatch.

- Rust formatting, locked tests, Clippy with warnings denied, and `cargo audit`.
- Legacy locked Python/uv dependency resolution and source compilation through
  the optional package feed (the legacy pytest baseline is not a Rust deploy gate).
- Tracked-tree and reachable-history secret scanning with Gitleaks.
- `supply-core scan-actions` and `scan-docker` on the changed pinning scope.
- A locked release build, source SBOM, SHA-256 checksum, and a seven-day
  unpublished Forgejo artifact.

There is deliberately no `pull_request` trigger. A self-hosted runner with
Tailnet access must not execute untrusted fork code or expose CI credentials to
it. Restrict push permission and protect both trusted branches.

### `deploy-local-tailnet`

Manual only. Enter `deploy-nexgate` and optionally a full 40-character commit
SHA. The job checks out and verifies that exact commit, repeats the Rust and
supply-chain gates, builds one candidate archive, and installs that same
archive on the deployment runner.

Deployment is local and rootless: no SSH, public bind, GitHub/Forgejo release,
tag, or repository visibility change. The installer:

1. verifies the archive checksum and paths;
2. validates the existing operator config with the candidate binary;
3. creates a new release directory and atomically switches `current`;
4. installs and restarts a systemd user service;
5. rolls back to the previous release if the health check fails.

The default health URL is `http://127.0.0.1:4000/healthz`. Health checks
intentionally do not follow redirects. The `local-tailnet` environment name is
metadata, not a security boundary: enforcement comes from manual confirmation,
protected branches, and the dedicated deployment runner label. Environment
protection rules vary by Forgejo version and must not replace those controls.

## Runner setup

Use two explicit labels so a CI job cannot accidentally deploy:

- `nexgate-ci` for validation and build jobs;
- `nexgate-deploy` only on the machine allowed to replace the local service.

The labels can be changed with repository variables. The deployment runner must
be the target machine. Do not register a shared or publicly reachable runner
with the deployment label.

Install stable Rust with `rustfmt` and Clippy, `cargo-audit`, Gitleaks, Syft,
Python 3.12, uv, and Docker on the CI runner. The deployment runner needs the
Rust build tools, audit/scanning tools, curl, and systemd user services. Enable
lingering for the service account if the gateway must run without an interactive
login.

Prepare the real NexGate config and provider environment outside the checkout.
The config must already pass:

```bash
nexgate --config /absolute/operator/path/config.toml check
```

If the service needs provider keys or an inbound token, put them in a separate
rootless-service environment file owned by the service account with mode `0600`.
Do not place that file in the repository or pass provider keys as Forgejo
workflow secrets. NexGate reads provider credentials from its service
environment at runtime.

When exposing the loopback service with Tailscale Serve, also configure a strong
`NEXGATE_TOKEN` and restrictive tailnet ACLs. Tailnet reachability is not a
replacement for gateway authentication.

## Forgejo variables and secrets

`deploy/forgejo-settings.example.toml` lists every supported setting. Copy values
into **Settings → Actions → Variables/Secrets**; the example file is not read by
the pipelines.

| Setting | Kind | Required | Purpose |
|---|---|---:|---|
| `NEXGATE_CI_RUNNER_LABEL` | variable | no | CI label, default `nexgate-ci` |
| `NEXGATE_DEPLOY_RUNNER_LABEL` | variable | no | deployment label, default `nexgate-deploy` |
| `NEXGATE_DEPLOY_CONFIG` | variable | deploy | Existing absolute operator config path |
| `NEXGATE_DEPLOY_DIR` | variable | no | Absolute release root; defaults under the service account home |
| `NEXGATE_DEPLOY_ENV_FILE` | variable | no | Existing absolute systemd `EnvironmentFile` path |
| `NEXGATE_DEPLOY_SERVICE` | variable | no | User unit name, default `nexgate.service` |
| `NEXGATE_DEPLOY_HEALTH_URL` | variable | no | Local health URL, default loopback port 4000 |
| `NEXGATE_CARGO_PROXY_URL` | variable | no | Cargo sparse mirror, including the `sparse+` prefix |
| `NEXGATE_CARGO_PROXY_TOKEN` | secret | no | Token expected by that Cargo registry |
| `NEXGATE_PYPI_INDEX_URL` | secret | no | Simple-index URL used by uv and pip |
| `NEXGATE_PACKAGE_HTTP_PROXY` / `NEXGATE_PACKAGE_HTTPS_PROXY` | secret | no | Optional egress proxy URLs |
| `NEXGATE_PACKAGE_NO_PROXY` | variable | no | Proxy bypass list; include Forgejo and other required Tailnet services |
| `NEXGATE_PACKAGE_PROXY_ALLOW_HTTP` | variable | no | `true` permits non-loopback plain HTTP only for a private tailnet mirror |
| `SUPPLY_CORE_BIN` | variable | no | Preinstalled executable path on the runner |
| `SUPPLY_CORE_DOWNLOAD_URL` | variable | no | HTTPS download used when no binary is installed |
| `SUPPLY_CORE_SHA256` | variable | with URL | Expected SHA-256 of that exact binary |

If neither a preinstalled `supply-core` nor a download URL is configured, the
supply-core job fails closed. Downloads have no unverified `latest` fallback.

The default `NO_PROXY` includes loopback. When an egress proxy is configured,
add the local Forgejo hostname and other necessary Tailnet services to the
bypass list. Otherwise checkout or supply-core download traffic may be sent to
the package proxy.

## Package-feed proxy behavior

Cargo source replacement is generated in an isolated job-local `CARGO_HOME`.
The registry token remains in `CARGO_REGISTRIES_NEXGATE_TOKEN`; it is never
written to the generated TOML. The proxy must provide both the sparse index and
crate downloads required by `Cargo.lock`.

The optional PyPI index URL is exported only for the locked `uv sync` step, as
both `UV_INDEX_URL` and `PIP_INDEX_URL`. Store it as a secret if it contains
basic-auth credentials. Proxy URLs are never printed by repository scripts.

Forgejo's built-in Cargo and PyPI package registries can host packages, but this
integration does **not** assume that they provide a pull-through cache of
crates.io or PyPI. Point these settings at an actual mirror/cache with the
required protocol behavior, or leave them empty to use the default upstreams.

## Rollback and evidence

A failed health check automatically restores the previous `current` target and
restarts it. Earlier release directories are retained for manual inspection;
the pipeline does not delete them. CI artifacts contain only the binary archive
and checksum. The SBOM is inside the archive. No artifact is published as a
release.

For normal development, the same Rust checks are available locally through:

```bash
bash scripts/ci/verify-rust.sh
bash scripts/ci/build-release.sh
```

The second command requires Syft and writes only to the ignored `dist/` tree.
