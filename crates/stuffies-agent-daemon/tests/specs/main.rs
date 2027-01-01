//! the scenario suite, executed.
//!
//! every scenario is a `#[tokio::test]` in the module named for the feature it came from, and
//! its doc comment carries the requirement it checks. a scenario is a claim the build makes
//! about the daemon, so a claim the code does not meet is a red build.
//!
//! the allowances below are the test vocabulary's, not the daemon's: a step asserts, so it
//! panics and unwraps, and a helper takes `&mut Spec` whether or not that step mutates it.
#![expect(
    clippy::assert_is_empty,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    reason = "a scenario step is one claim named by its requirement doc, so bare asserts name the claim by where they fail"
)]
#![expect(
    clippy::doc_markdown,
    reason = "requirement text is quoted verbatim in doc comments"
)]
#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "tests assert by panicking"
)]
#![expect(
    clippy::needless_pass_by_ref_mut,
    reason = "the test vocabulary takes &mut uniformly"
)]
#![expect(
    clippy::needless_pass_by_value,
    reason = "test helper takes owned values for readability"
)]
#![expect(
    clippy::redundant_pub_crate,
    reason = "the scenario modules are crate-private by design"
)]

mod client_library;
mod common;
mod compaction;
mod daemon_lifecycle;
mod engineering_constraints;
mod goal_mode;
mod handover_route;
mod lsp;
mod mcp;
mod model_provider;
mod protocol;
mod remote;
mod session_lifecycle;
mod session_store;
mod terminal;
mod tools;
mod turns;
mod workspace;
mod world;
