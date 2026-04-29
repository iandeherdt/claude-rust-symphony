//! Symphony CLI entrypoint (§17.7).
//!
//! Usage: `symphony [path-to-WORKFLOW.md]`. Defaults to `./WORKFLOW.md`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use symphony::agent::codex::CodexAgentRunner;
use symphony::config::RuntimeConfig;
use symphony::logging;
use symphony::orchestrator::Orchestrator;
use symphony::tracker::linear::LinearClient;
use symphony::watch::spawn_watcher;
use tracing::{error, info};

#[derive(Debug, clap::Parser)]
#[command(version, about = "Symphony — orchestrate coding agents from an issue tracker.")]
struct Args {
    /// Path to WORKFLOW.md. Defaults to ./WORKFLOW.md.
    workflow: Option<PathBuf>,
}

fn main() -> ExitCode {
    use clap::Parser;
    let args = Args::parse();
    let path = args.workflow.unwrap_or_else(|| PathBuf::from("WORKFLOW.md"));

    logging::init();

    if let Err(e) = std::fs::metadata(&path) {
        eprintln!("error: cannot read workflow file {}: {}", path.display(), e);
        return ExitCode::from(2);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: build tokio runtime: {}", e);
            return ExitCode::from(1);
        }
    };

    runtime.block_on(async move {
        match run(path).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                error!(error = %e, "fatal");
                ExitCode::from(1)
            }
        }
    })
}

async fn run(path: PathBuf) -> anyhow::Result<()> {
    let (wf, cfg) = RuntimeConfig::load_from(&path)?;
    cfg.validate_for_dispatch()?;

    let tracker = Arc::new(LinearClient::new(&cfg.tracker)?);
    let agent = Arc::new(CodexAgentRunner::new());

    let orch = Orchestrator::new(cfg, wf.prompt_template, tracker, agent);
    let cmd_tx = orch.handle();
    spawn_watcher(path, cmd_tx.clone());

    // Forward Ctrl-C → graceful shutdown.
    let shutdown_tx = cmd_tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("ctrl-c received");
            let _ = shutdown_tx.send(symphony::orchestrator::Command::Shutdown);
        }
    });

    orch.run().await;
    Ok(())
}
