use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use nexgate::app::AppState;
use nexgate::config::{default_config_path, Config};
use nexgate::{server, tui};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(stream) => stream,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "nexgate",
    version,
    about = "Local-first AI gateway // OpenAI + Anthropic // ASCII TUI"
)]
struct Cli {
    /// Local TOML configuration. Defaults to ~/.config/nexgate/config.toml.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Clone, Copy, Debug, Subcommand)]
enum Command {
    /// Run the gateway and interactive ASCII control plane.
    Tui,
    /// Run only the HTTP gateway.
    Serve,
    /// Validate local configuration without contacting providers.
    Check,
    /// Probe a running gateway's health endpoints and exit nonzero when unhealthy.
    Status,
    /// Create a private default configuration; never overwrites an existing file.
    Init,
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let path = cli.config.unwrap_or_else(default_config_path);
    let command = cli.command.unwrap_or_else(|| {
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            Command::Tui
        } else {
            Command::Serve
        }
    });
    match command {
        Command::Init => init(&path),
        Command::Check => check(&path),
        Command::Status => status(&path).await,
        Command::Serve => {
            init_tracing();
            let state = Arc::new(AppState::new(Config::load(&path)?, path)?);
            server::serve(state, shutdown_signal()).await
        }
        Command::Tui => run_tui(path).await,
    }
}

fn init(path: &Path) -> Result<()> {
    if path.exists() {
        anyhow::bail!("refusing to overwrite {}", path.display());
    }
    Config::default().save(path)?;
    println!("created {}", path.display());
    println!("add providers with 'nexgate tui' then ':' commands");
    println!("set NEXGATE_TOKEN to at least 16 characters before serving clients");
    Ok(())
}

fn check(path: &Path) -> Result<()> {
    let config = Config::load(path)?;
    let addresses = config
        .listen_addrs()?
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    config.inbound_token()?;
    let auth = "environment token";
    println!("OK   {}", path.display());
    println!("bind {addresses} ({auth})");
    println!(
        "{} providers · {} models · cache {} bytes",
        config.providers.len(),
        config.models.len(),
        config.cache.max_bytes
    );
    Ok(())
}

async fn status(path: &Path) -> Result<()> {
    let config = Config::load(path)?;
    let addrs = config.listen_addrs()?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .connect_timeout(Duration::from_secs(2))
        .build()
        .context("cannot build probe client")?;
    let mut healthz: Option<(u16, String)> = None;
    let mut readiness: Option<(u16, String)> = None;
    let mut metrics: Option<(u16, String)> = None;
    for addr in &addrs {
        let base = format!("http://{addr}");
        if healthz.is_none() {
            healthz = http_probe(&client, &base, "/healthz").await;
        }
        if readiness.is_none() {
            readiness = http_probe(&client, &base, "/health/readiness").await;
        }
        if metrics.is_none() {
            metrics = http_probe(&client, &base, "/metrics").await;
        }
        if healthz.is_some() && readiness.is_some() && metrics.is_some() {
            break;
        }
    }
    println!("healthz    {}", describe(&healthz));
    println!("readiness  {}", describe(&readiness));
    println!("metrics    {}", describe(&metrics));
    match (healthz, readiness) {
        (Some((200, _)), Some((200, _))) => Ok(()),
        _ => anyhow::bail!(
            "gateway unhealthy on {} (tried {})",
            path.display(),
            addrs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

async fn http_probe(client: &reqwest::Client, base: &str, target: &str) -> Option<(u16, String)> {
    let response = client.get(format!("{base}{target}")).send().await.ok()?;
    let code = response.status().as_u16();
    let body = response.text().await.ok()?;
    Some((code, body))
}

fn describe(probe: &Option<(u16, String)>) -> String {
    match probe {
        Some((code, body)) => {
            let trimmed = body.trim();
            let head: String = trimmed.chars().take(120).collect();
            if head.chars().count() < trimmed.chars().count() {
                format!("HTTP {code} {head}… ({} bytes)", body.len())
            } else {
                format!("HTTP {code} {head}")
            }
        }
        None => "unreachable".to_string(),
    }
}

async fn run_tui(path: PathBuf) -> Result<()> {
    let state = Arc::new(AppState::new(Config::load(&path)?, path)?);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let server_state = Arc::clone(&state);
    let server_task = tokio::spawn(async move {
        server::serve(server_state, async move {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
    });
    let signal = Arc::new(AtomicBool::new(false));
    let signal_flag = Arc::clone(&signal);
    let signal_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        signal_flag.store(true, Ordering::Relaxed);
        let _ = signal_tx.send(true);
    });
    let ui_result = tui::Tui::new(state).with_signal(signal).run();
    let _ = shutdown_tx.send(true);
    let server_result = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .context("server did not stop within 5 seconds")?
        .context("server task panicked")?;
    ui_result?;
    server_result
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("nexgate=info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();
}
