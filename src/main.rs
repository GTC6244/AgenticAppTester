use std::path::PathBuf;
use std::sync::Arc;

use agentic_app_tester::config::Config;
use agentic_app_tester::engine::Engine;
use agentic_app_tester::runner::SystemRunner;
use clap::Parser;
use tracing_subscriber::EnvFilter;

/// MCP server (stdio) for native on-device app automation.
#[derive(Debug, Parser)]
#[command(name = "agentic-app-tester", version, about)]
struct Cli {
    /// Config file (TOML). Default: $AAT_CONFIG, else ~/.config/agentic-app-tester/config.toml.
    #[arg(long)]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Logs go to stderr; stdout is the MCP channel. rmcp is held at `warn` so
    // request payloads (which may contain a PIN) are never logged.
    let filter = EnvFilter::try_from_env("AAT_LOG")
        .unwrap_or_else(|_| EnvFilter::new("info"))
        .add_directive("rmcp=warn".parse()?);
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let cli = Cli::parse();
    let cfg = Config::load(cli.config.as_deref())?;
    let engine = Arc::new(Engine::new(cfg, Arc::new(SystemRunner::default())));
    let reaped = engine.reap_stale().await;
    if !reaped.is_empty() {
        tracing::info!(
            ?reaped,
            "cleaned up stale leases from dead server processes"
        );
    }
    agentic_app_tester::mcp::serve(engine).await
}
