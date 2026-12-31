//! sessions, event log, llm client, tools, policy.
//!
//! must not depend on a terminal crate and must never write to stdout.

/// the message model the transcript is built in, re-exported so nothing has to depend on
/// rig directly to read one.
pub use rig_core;

pub mod agent;
pub mod clock;
pub mod dispatcher;
pub mod keys;
pub mod llm;
pub mod lsp;
pub mod manager;
pub mod mcp;
pub mod odb;
pub mod peer;
pub mod project;
pub mod providers;
pub mod store;
pub mod term;
pub mod test_model;
pub use sa_proto::tokens;
pub mod toolhelp;
pub mod tools;
pub mod transfer;
pub mod web;
pub mod workspace;
