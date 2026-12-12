# Deployment runbook (macOS launchd example)

This portable example shows how to supervise a locally built NexGate process
with a per-user launchd agent. Adapt paths, service label, configuration, and
environment variable names to your deployment. Keep the plist and any
environment files outside version control when they contain local settings.

## Configure paths and service identity

Run these commands from the repository root. Set the paths and label for your
installation; the label must match the `Label` value in your launchd plist.

```bash
export NEXGATE_REPO="$PWD"
export NEXGATE_BIN="$NEXGATE_REPO/target/release/nexgate"
export NEXGATE_CONFIG="${NEXGATE_CONFIG:-$HOME/.config/nexgate/config.toml}"
export NEXGATE_LABEL="${NEXGATE_LABEL:?set this to the plist Label value}"
export NEXGATE_PLIST="${NEXGATE_PLIST:-$HOME/Library/LaunchAgents/$NEXGATE_LABEL.plist}"
```

Build the binary and prepare a private config directory:

```bash
cargo build --release
install -d -m 700 "$(dirname "$NEXGATE_CONFIG")"
```

Create a configuration at `$NEXGATE_CONFIG` and set any environment variables
it references in the process environment or in a separately protected
environment file. Do not put credential values in TOML, the plist, or source
control. A launchd job does not automatically inherit variables from an
interactive shell; arrange for its launcher to load a protected environment
file or define the required names in the plist's `EnvironmentVariables`
dictionary.

## launchd operations

The commands below assume a per-user agent plist exists at `$NEXGATE_PLIST`
and declares `Label` equal to `$NEXGATE_LABEL`.

```bash
# Register and start the agent
launchctl bootstrap "gui/$(id -u)" "$NEXGATE_PLIST"

# Stop and unregister it
launchctl bootout "gui/$(id -u)/$NEXGATE_LABEL"

# Restart after replacing the binary or changing configuration
launchctl kickstart -k "gui/$(id -u)/$NEXGATE_LABEL"

# Inspect service state and process information
launchctl print "gui/$(id -u)/$NEXGATE_LABEL"
```

Set `RunAtLoad` and `KeepAlive` in the plist if the service should start at
login and restart after an unexpected exit. Configure `StandardOutPath` and
`StandardErrorPath` there to writable log files. The process must use the
same `--config` path as the operator's status and health checks.

## Upgrade and health checks

Run the repository's focused checks before building if desired, then restart
the service after the release binary has been replaced:

```bash
cargo fmt --all --check
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
cargo build --release --quiet
launchctl kickstart -k "gui/$(id -u)/$NEXGATE_LABEL"
"$NEXGATE_BIN" --config "$NEXGATE_CONFIG" status
```

For a loopback listener on the default port:

```bash
"$NEXGATE_BIN" --config "$NEXGATE_CONFIG" status
curl -sS http://127.0.0.1:4000/healthz
curl -sS http://127.0.0.1:4000/health/readiness
curl -sS http://127.0.0.1:4000/metrics
```

`/health/readiness` reports the status of configured dependencies; inspect its
response when readiness fails. `/metrics` exposes Prometheus metrics and should
remain reachable only on the intended interface.
