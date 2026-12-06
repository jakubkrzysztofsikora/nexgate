use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use nexgate::app::AppState;
use nexgate::config::{default_config_path, Config};
use nexgate::{server, tui};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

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
        Command::Serve => {
            init_tracing();
            let state = Arc::new(AppState::new(Config::load(&path)?, path)?);
            server::serve(state, async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await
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
    let address = config.listen_addr()?;
    let auth = if config.inbound_token()?.is_some() {
        "environment token"
    } else {
        "loopback-only, no token"
    };
    println!("OK   {}", path.display());
    println!("bind {address} ({auth})");
    println!(
        "{} providers · {} models · cache {} bytes",
        config.providers.len(),
        config.models.len(),
        config.cache.max_bytes
    );
    Ok(())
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
    let ui_result = tui::Tui::new(state).run();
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
