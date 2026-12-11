//! the spec tree, executed (spec 9).
//!
//! every scenario is a `#[tokio::test]` in the module named for the feature it came from, and
//! its doc comment carries the requirement it checks. a scenario is a claim the build makes
//! about the daemon, so a claim the code does not meet is a red build.
//!
//! the allowances below are the test vocabulary's, not the daemon's: a step asserts, so it
//! panics and unwraps, and a helper takes `&mut Spec` whether or not that step mutates it.
#![allow(
    clippy::assert_is_empty,
    clippy::doc_markdown,
    clippy::expect_used,
    clippy::needless_pass_by_ref_mut,
    clippy::needless_pass_by_value,
    clippy::panic,
    clippy::print_stderr,
    clippy::redundant_pub_crate,
    clippy::too_many_lines
)]

mod cli;
mod client_library;
mod common;
mod compaction;
mod daemon_lifecycle;
mod engineering_constraints;
mod goal_mode;
mod hashline;
mod lsp;
mod mcp;
mod model_provider;
mod protocol;
mod session_lifecycle;
mod session_store;
mod terminal_front_end;
mod tools;
mod turns;
mod workspace;
mod world;
