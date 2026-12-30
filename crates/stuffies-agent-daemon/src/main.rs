//! the `sa-daemon` binary: the long-lived backend, and nothing else.
//!
//! it is a separate binary from `sa` so that the process a server runs links no terminal
//! crate: no `ratatui`, no image decoder, no syntax highlighter. the client that draws the
//! interface is `sa`, and it is the one allowed to depend on them.
//!
//! this is also what makes the crate-boundary rule enforceable: `ci/check-deps.sh` asks that
//! `sa-daemon` pull no terminal crate, and the package now contains the binary that runs.
#![expect(
    clippy::print_stderr,
    reason = "startup errors go to stderr before logging exists"
)]

use std::process::ExitCode;
use std::sync::Arc;

use sa_core::llm::{OpenAiProvider, Provider};
use stuffies_agent_daemon::{run, Config};

#[tokio::main]
async fn main() -> ExitCode {
    // a service's lifecycle wants to be visible, and it has no screen to protect.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let provider = match provider() {
        Ok(provider) => provider,
        Err(message) => {
            eprintln!("sa-daemon: {message}");
            return ExitCode::FAILURE;
        }
    };

    match run(Config::from_env(), provider, shutdown_signal()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("sa-daemon: {err}");
            ExitCode::FAILURE
        }
    }
}

/// the model provider, built from the environment.
fn provider() -> Result<Arc<dyn Provider>, String> {
    OpenAiProvider::from_env()
        .map(|provider| Arc::new(provider) as Arc<dyn Provider>)
        .map_err(|err| {
            format!("no model credentials ({err}); set OPENAI_API_TOKEN or SA_TOKEN_FILE")
        })
}

/// resolves on ctrl-c or sigterm, which is what a service manager sends.
async fn shutdown_signal() {
    let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    else {
        return;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}
