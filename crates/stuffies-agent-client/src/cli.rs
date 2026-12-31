//! command line surface.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "sa",
    // the commit is part of the version: a client and a daemon from different code are
    // different programs, and this is how that is seen at a glance.
    version = sa_proto::BUILD_NAME,
    about = "daemon-first coding agent"
)]
pub struct Cli {
    /// omit to attach to the most recent session.
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// attach to a session interactively
    Attach {
        /// session id; defaults to the most recent session
        #[arg(long)]
        session: Option<String>,
        /// start a fresh session instead of resuming one
        #[arg(long)]
        new: bool,
        /// plain line mode even when stdout is a terminal
        #[arg(long)]
        line: bool,
    },
    /// show the context and skills that would be injected for a directory
    Context {
        /// directory to inspect; defaults to the current one
        #[arg(long)]
        dir: Option<String>,
    },
    /// list the language servers, whether each is installed, and whether it is running
    Lsp,
    /// list the configured mcp servers, their tools and their state
    Mcp,
    /// handshake and ping the daemon
    Ping,
    /// relay the daemon socket over stdin/stdout
    Rpc {
        /// newline-delimited json-rpc on stdin/stdout
        #[arg(long)]
        stdio: bool,
    },
    /// run one prompt to completion and print the answer
    Run {
        /// the prompt
        #[arg(short = 'p', long)]
        prompt: String,
    },
    /// list sessions
    Sessions,
}

/// the managed configuration, or the reason it could not be read.
pub fn config() -> std::result::Result<sa_paths::AppConfig, String> {
    sa_paths::AppConfig::load().map_err(|err| err.to_string())
}

/// the daemon socket from the managed config.
#[must_use]
pub fn socket_path(config: &sa_paths::AppConfig) -> PathBuf {
    config.socket_path()
}

/// the remote daemon's address from the managed config, when one is set.
#[must_use]
pub fn remote_addr(config: &sa_paths::AppConfig) -> Option<String> {
    config
        .client
        .remote
        .clone()
        .filter(|addr| !addr.trim().is_empty())
}

/// the remote daemon's public key as hex from the managed config, which a tcp client pins.
#[must_use]
pub fn daemon_key(config: &sa_paths::AppConfig) -> Option<String> {
    config
        .client
        .daemon_key
        .clone()
        .filter(|key| !key.trim().is_empty())
}
