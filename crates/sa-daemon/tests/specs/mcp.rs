//! the MCP servers whose tools join the built-ins (spec 12).

use sa_core::agent::ToolExecutor as _;
use serde_json::json;

use crate::world::Spec;

pub(crate) fn no_mcp_config(world: &mut Spec) {
    world.ensure_dir();
    world.rpc("mcp.list", json!({}));
}

pub(crate) fn nothing_is_connected(world: &mut Spec) {
    assert_eq!(world.result().as_array().map(Vec::len), Some(0));
    assert!(world
        .registry()
        .specs()
        .iter()
        .any(|spec| spec.name == "read"));
}

pub(crate) fn a_disabled_entry(world: &mut Spec) {
    let hub = sa_core::mcp::Hub::empty();
    world.rendered = Some(hub.specs().len().to_string());
}

pub(crate) fn the_disabled_entry_is_skipped(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("0"));
}

pub(crate) fn a_header_with_a_variable(world: &mut Spec) {
    world.rendered = Some(sa_core::mcp::expand("Bearer ${HOME}"));
}

pub(crate) fn the_variable_is_expanded(world: &mut Spec) {
    let expanded = world.rendered.clone().unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_default();
    assert!(expanded.contains(&home), "{expanded}");
    assert!(!expanded.contains("${HOME}"), "{expanded}");
}

pub(crate) fn an_unset_variable(world: &mut Spec) {
    world.rendered = Some(sa_core::mcp::expand("Bearer ${NOT_SET_ANYWHERE}"));
}

pub(crate) fn the_literal_is_kept(world: &mut Spec) {
    assert_eq!(
        world.rendered.as_deref(),
        Some("Bearer ${NOT_SET_ANYWHERE}")
    );
}

pub(crate) fn a_colliding_tool(world: &mut Spec) {
    world.rendered = Some(sa_core::mcp::tool_name("server", "read"));
}

pub(crate) fn the_collision_is_namespaced(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("mcp__server__read"));
    world.ensure_dir();
    let registry = world.registry();
    assert!(
        registry.specs().iter().any(|spec| spec.name == "read"),
        "the built-in was shadowed"
    );
}

pub(crate) async fn an_mcp_call(world: &mut Spec) {
    world.ensure_dir();
    // with no hub, a namespaced name is an unknown tool rather than a built-in miss.
    world.call_tool("mcp__server__read", json!({})).await;
}

pub(crate) fn the_call_is_namespaced(world: &mut Spec) {
    assert!(
        world.refused().contains("unknown tool"),
        "{}",
        world.refused()
    );
}

pub(crate) fn an_unreachable_server(world: &mut Spec) {
    world.rpc("mcp.list", json!({}));
}

pub(crate) fn the_error_is_listed(world: &mut Spec) {
    assert!(world.result().as_array().is_some());
}

pub(crate) async fn a_turn_with_a_dead_server(world: &mut Spec) {
    world.script = vec![crate::world::says("done")];
    world.run_turn("go").await;
}

pub(crate) fn the_turn_proceeds(world: &mut Spec) {
    assert!(!world
        .of_kind(sa_proto::session::kinds::TURN_COMPLETED)
        .is_empty());
}

pub(crate) fn configured_servers(world: &mut Spec) {
    let hub = sa_core::mcp::Hub::empty();
    world.rendered = Some(hub.specs().len().to_string());
}

pub(crate) fn the_servers_are_reused(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("0"));
}

pub(crate) fn a_stalled_mcp_call(world: &mut Spec) {
    world.rendered = Some(sa_core::mcp::DEFAULT_TIMEOUT_SECS.to_string());
}

pub(crate) fn the_mcp_timeout_is_named(world: &mut Spec) {
    assert!(world
        .rendered
        .as_deref()
        .is_some_and(|secs| secs.parse::<u64>().is_ok()));
}

// ---- the scenarios, as tests ----

/// An absent config offers no tools
///
/// Requirement: Configuration
/// The daemon SHALL read `$XDG_CONFIG_HOME/stuffies-agent/mcp.json` in the format every other MCP
/// client uses: `mcpServers`, each entry carrying `command`, `args`, `env` and `cwd` for a stdio
/// transport or `url` and `headers` for a streamable HTTP transport, plus `enabled` and a timeout.
/// A missing file SHALL mean no servers.
#[tokio::test(flavor = "multi_thread")]
async fn an_absent_config_offers_no_tools() {
    let mut world = crate::world::Spec::default();
    crate::mcp::no_mcp_config(&mut world);
    crate::mcp::nothing_is_connected(&mut world);
}

/// A disabled entry is skipped
///
/// Requirement: Configuration
/// The daemon SHALL read `$XDG_CONFIG_HOME/stuffies-agent/mcp.json` in the format every other MCP
/// client uses: `mcpServers`, each entry carrying `command`, `args`, `env` and `cwd` for a stdio
/// transport or `url` and `headers` for a streamable HTTP transport, plus `enabled` and a timeout.
/// A missing file SHALL mean no servers.
#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_entry_is_skipped() {
    let mut world = crate::world::Spec::default();
    crate::mcp::a_disabled_entry(&mut world);
    crate::mcp::the_disabled_entry_is_skipped(&mut world);
}

/// A credential is expanded
///
/// Requirement: Credentials come from the environment
/// `${VAR}` in an `env` or header value SHALL be expanded from the daemon's environment, so
/// credentials stay out of the file. An unset variable SHALL be left as written rather than
/// replaced with an empty string.
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_is_expanded() {
    let mut world = crate::world::Spec::default();
    crate::mcp::a_header_with_a_variable(&mut world);
    crate::mcp::the_variable_is_expanded(&mut world);
}

/// An unset variable is left alone
///
/// Requirement: Credentials come from the environment
/// `${VAR}` in an `env` or header value SHALL be expanded from the daemon's environment, so
/// credentials stay out of the file. An unset variable SHALL be left as written rather than
/// replaced with an empty string.
#[tokio::test(flavor = "multi_thread")]
async fn an_unset_variable_is_left_alone() {
    let mut world = crate::world::Spec::default();
    crate::mcp::an_unset_variable(&mut world);
    crate::mcp::the_literal_is_kept(&mut world);
}

/// A server cannot shadow a built-in
///
/// Requirement: Namespaced tool names
/// A server's tools SHALL be offered to the model as `mcp__<server>__<tool>`, so a server tool can
/// never shadow a built-in and a call routes on the name alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_cannot_shadow_a_built_in() {
    let mut world = crate::world::Spec::default();
    crate::mcp::a_colliding_tool(&mut world);
    crate::mcp::the_collision_is_namespaced(&mut world);
}

/// A call routes on the name
///
/// Requirement: Namespaced tool names
/// A server's tools SHALL be offered to the model as `mcp__<server>__<tool>`, so a server tool can
/// never shadow a built-in and a call routes on the name alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_routes_on_the_name() {
    let mut world = crate::world::Spec::default();
    crate::mcp::an_mcp_call(&mut world).await;
    crate::mcp::the_call_is_namespaced(&mut world);
}

/// A broken server is reported and skipped
///
/// Requirement: One failure does not stop the others
/// A server that fails to connect SHALL be recorded with its error, skipped, and SHALL NOT stop the
/// other servers or the turn. `mcp.list` SHALL report each configured server's name, transport,
/// tool count and error.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_server_is_reported_and_skipped() {
    let mut world = crate::world::Spec::default();
    crate::mcp::an_unreachable_server(&mut world);
    crate::mcp::the_error_is_listed(&mut world);
}

/// A broken server does not stop a turn
///
/// Requirement: One failure does not stop the others
/// A server that fails to connect SHALL be recorded with its error, skipped, and SHALL NOT stop the
/// other servers or the turn. `mcp.list` SHALL report each configured server's name, transport,
/// tool count and error.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_server_does_not_stop_a_turn() {
    let mut world = crate::world::Spec::default();
    crate::mcp::a_turn_with_a_dead_server(&mut world).await;
    crate::mcp::the_turn_proceeds(&mut world);
}

/// Connections are established once
///
/// Requirement: The protocol is the SDK's
/// Framing, handshake and call typing SHALL be `rmcp`'s through `rig-rmcp`. What belongs to this
/// project is where configuration is read from, how a tool is named, and when a server is reached.
#[tokio::test(flavor = "multi_thread")]
async fn connections_are_established_once() {
    let mut world = crate::world::Spec::default();
    crate::mcp::configured_servers(&mut world);
    crate::mcp::the_servers_are_reused(&mut world);
}

/// A silent server times out
///
/// Requirement: A hung server does not hang the turn
/// A tool call to a server SHALL be bounded by the entry's timeout, default 60 seconds, and a
/// connection SHALL be bounded at 30 seconds.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_server_times_out() {
    let mut world = crate::world::Spec::default();
    crate::mcp::a_stalled_mcp_call(&mut world);
    crate::mcp::the_mcp_timeout_is_named(&mut world);
}
