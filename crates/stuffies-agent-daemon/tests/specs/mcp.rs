//! the MCP servers whose tools join the built-ins.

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

pub(crate) async fn a_disabled_entry(world: &mut Spec) {
    let config: sa_core::mcp::Config = serde_json::from_value(json!({
        "mcpServers": {
            "off": {"command": "/definitely/not/a/server", "enabled": false}
        }
    }))
    .expect("config");
    let hub = sa_core::mcp::Hub::connect(&config).await;
    let status = hub.status();
    world.rendered = Some(format!(
        "{}:{}:{}",
        hub.specs().len(),
        status.len(),
        status[0].error.is_none()
    ));
}

pub(crate) fn the_disabled_entry_is_skipped(world: &mut Spec) {
    // a disabled entry is listed without being spawned: spawning that command would fail and
    // leave an error behind.
    assert_eq!(world.rendered.as_deref(), Some("0:1:true"));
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

pub(crate) async fn an_unreachable_server(world: &mut Spec) {
    let config: sa_core::mcp::Config = serde_json::from_value(json!({
        "mcpServers": {
            "broken": {"command": "/definitely/not/a/server"},
            "off": {"command": "/definitely/not/a/server", "enabled": false}
        }
    }))
    .expect("config");
    let hub = sa_core::mcp::Hub::connect(&config).await;
    let status = hub.status();
    let broken = status
        .iter()
        .find(|server| server.name == "broken")
        .expect("the broken server");
    let off = status
        .iter()
        .find(|server| server.name == "off")
        .expect("the disabled server");
    world.rendered = Some(format!(
        "{}|{}|{}",
        hub.specs().len(),
        broken.error.clone().unwrap_or_default(),
        off.error.is_none()
    ));
}

pub(crate) fn the_error_is_listed(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    let mut parts = rendered.splitn(3, '|');
    assert_eq!(parts.next(), Some("0"), "a broken server offered tools");
    let error = parts.next().unwrap_or_default();
    assert!(
        !error.is_empty(),
        "the failure was not recorded: {rendered}"
    );
    assert_eq!(
        parts.next(),
        Some("true"),
        "one server's failure stopped the other: {rendered}"
    );
}

pub(crate) async fn a_turn_with_a_dead_server(world: &mut Spec) {
    // the turn's own registry carries a hub whose only server failed to connect, so a turn
    // that reaches its end did so with a broken server in the tool list.
    let config: sa_core::mcp::Config = serde_json::from_value(json!({
        "mcpServers": {"broken": {"command": "/definitely/not/a/server"}}
    }))
    .expect("config");
    world.mcp = Some(std::sync::Arc::new(
        sa_core::mcp::Hub::connect(&config).await,
    ));
    world.script = vec![
        vec![
            sa_core::test_model::tool_call(
                "c1".to_owned(),
                "shell".to_owned(),
                json!({"command": "true"}).to_string(),
            ),
            sa_core::test_model::done("tool_use".to_owned(), 1, 1, 0),
        ],
        crate::world::says("done"),
    ];
    world.run_turn("go").await;
}

pub(crate) fn the_turn_proceeds(world: &mut Spec) {
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::TURN_COMPLETED)
            .is_empty(),
        "the broken server stopped the turn"
    );
    // and the built-in tools still ran through the same registry.
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::TOOL_COMPLETED)
            .is_empty(),
        "a built-in tool could not run beside the broken server"
    );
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
    crate::mcp::a_disabled_entry(&mut world).await;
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
    crate::mcp::an_unreachable_server(&mut world).await;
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
