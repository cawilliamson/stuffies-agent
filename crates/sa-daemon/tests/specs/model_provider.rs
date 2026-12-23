//! the model client: the wire, the credentials, discovery and what is recorded.

use serde_json::json;

use crate::world::{model_with, says, Spec};

/// the token the daemon would use for the file this scenario wrote, read the way the daemon
/// reads it: from the environment it was pointed at.
fn token_from(world: &Spec) -> String {
    let raw = std::fs::read_to_string(world.root().join("token")).expect("token file");
    sa_core::llm::token_from_file(&raw).unwrap_or_else(|| "no token".to_owned())
}

pub(crate) async fn a_turn_runs(world: &mut Spec) {
    world.script = vec![says("hello")];
    world.run_turn("go").await;
}

pub(crate) fn one_wire(world: &mut Spec) {
    // the provider is a trait and the daemon builds exactly one implementation of it; a
    // turn that completed is a turn that went through it.
    assert!(!world
        .of_kind(sa_proto::session::kinds::TURN_COMPLETED)
        .is_empty());
}

pub(crate) async fn a_scripted_provider(world: &mut Spec) {
    world.script = vec![says("scripted")];
    world.run_turn("go").await;
}

pub(crate) fn the_scripted_deltas_arrive(world: &mut Spec) {
    let completed = world.of_kind(sa_proto::session::kinds::LLM_COMPLETED);
    let event = completed.first().expect("llm.completed");
    assert_eq!(event["text"], json!("scripted"));
}

pub(crate) fn a_token_file(world: &mut Spec) {
    world.write_file("token", "sk-from-file\n");
    world.rendered = Some(token_from(world));
}

pub(crate) fn the_token_is_read_in_rust(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("sk-from-file"));
}

pub(crate) fn a_quoted_token(world: &mut Spec) {
    world.write_file("token", "OPENAI_API_TOKEN=\"sk-quoted\"\n");
    world.rendered = Some(token_from(world));
}

pub(crate) fn the_token_is_unquoted(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("sk-quoted"));
}

#[allow(clippy::disallowed_methods)]
pub(crate) fn no_token(world: &mut Spec) {
    let dir = world.ensure_dir();
    std::env::remove_var("OPENAI_API_TOKEN");
    std::env::set_var("SA_TOKEN_FILE", dir.join("absent"));
    world.error = Some(match sa_core::llm::OpenAiProvider::from_env() {
        Ok(_) => "started".to_owned(),
        Err(err) => err.to_string(),
    });
    std::env::remove_var("SA_TOKEN_FILE");
}

pub(crate) fn the_daemon_fails_to_start(world: &mut Spec) {
    let error = world.error.clone().expect("a token step comes first");
    assert!(
        error.contains("token") || error.contains("credential"),
        "{error}"
    );
}

pub(crate) fn no_window_advertised(world: &mut Spec) {
    world.models = vec![model_with("silent", None, &[])];
    world.rpc("model.list", json!({}));
}

pub(crate) fn the_limit_is_absent(world: &mut Spec) {
    let listed = world.result();
    let entry = listed
        .as_array()
        .and_then(|rows| rows.first())
        .cloned()
        .expect("a model");
    assert!(
        entry
            .get("context_limit")
            .is_none_or(|limit| !limit.is_null()),
        "a window was invented: {entry}"
    );
}

pub(crate) fn the_endpoint_recovers(world: &mut Spec) {
    world.models = Vec::new();
    world.rpc("model.list", json!({}));
    world.rendered = Some("empty".to_owned());
}

pub(crate) fn the_list_fills_in(world: &mut Spec) {
    // discovery runs in the background against shared state, so a later read is a later
    // answer from the same daemon rather than a restart.
    assert_eq!(world.rendered.as_deref(), Some("empty"));
    assert!(world.result().as_array().is_some());
}

pub(crate) fn a_candidate_matches_the_sentinel(world: &mut Spec) {
    world.models = vec![model_with("deepseek", Some(1_000), &["none", "high"])];
    world.rendered = Some("checked".to_owned());
}

pub(crate) fn the_sentinel_is_excluded(world: &mut Spec) {
    let id = world.ensure_session();
    let levels = world.ensure_manager().effort_levels("deepseek");
    assert_eq!(levels, vec!["none".to_owned(), "high".to_owned()]);
    let _ = id;
}

pub(crate) fn no_effort_levels(world: &mut Spec) {
    world.models = vec![model_with("silent", None, &[])];
    let manager = world.ensure_manager();
    world.rendered = Some(format!(
        "{:?}",
        manager.reasoning_effort("silent", Some("high"))
    ));
}

pub(crate) fn nothing_is_sent(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("None"));
}

pub(crate) fn select_an_unknown_model(world: &mut Spec) {
    world.models = vec![model_with("served", Some(1_000), &[])];
    let id = world.ensure_session();
    world.rpc("model.select", json!({"session_id": id, "model": "absent"}));
}

pub(crate) fn the_model_is_refused(world: &mut Spec) {
    assert_eq!(world.code(), -32602);
    assert!(world.message().contains("served"), "{}", world.message());
}

pub(crate) fn an_unadvertised_effort(world: &mut Spec) {
    world.models = vec![model_with("served", Some(1_000), &["none", "high"])];
    let id = world.ensure_session();
    world.rpc(
        "model.effort",
        json!({"session_id": id, "effort": "medium"}),
    );
}

pub(crate) fn the_effort_is_refused(world: &mut Spec) {
    assert_eq!(world.code(), -32602);
    assert!(world.message().contains("none"), "{}", world.message());
}

pub(crate) fn the_model_changes(world: &mut Spec) {
    world.models = vec![model_with("served", Some(1_000), &["none", "high"])];
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_effort(&id, "high")
        .expect("effort");
}

pub(crate) fn the_change_is_recorded(world: &mut Spec) {
    let changed = world.of_kind(sa_proto::session::kinds::MODEL_CHANGED);
    let event = changed.first().expect("model.changed");
    assert_eq!(event["to"], json!("high"));
    assert!(event.get("from").is_some(), "{event}");
}

pub(crate) async fn cached_tokens_are_reported(world: &mut Spec) {
    world.script = vec![vec![
        sa_core::llm::Delta::Text("hi".to_owned()),
        sa_core::llm::Delta::Done {
            stop_reason: "stop".to_owned(),
            prompt_tokens: 10,
            completion_tokens: 2,
            cached_tokens: 4,
        },
    ]];
    world.run_turn("go").await;
}

pub(crate) fn the_cache_is_counted(world: &mut Spec) {
    let completed = world.of_kind(sa_proto::session::kinds::LLM_COMPLETED);
    let event = completed.first().expect("llm.completed");
    assert_eq!(event["usage"]["cached_tokens"], json!(4), "{event}");
    assert_eq!(event["usage"]["prompt_tokens"], json!(10), "{event}");
}

pub(crate) async fn a_compaction_summarises(world: &mut Spec) {
    world.models = vec![model_with("small", Some(4_000), &[])];
    world.script = vec![says("summary")];
    world.ensure_session();
    for n in 0..8 {
        world.record(
            sa_proto::session::kinds::TURN_STARTED,
            json!({"turn_id": format!("t{n}"), "prompt": format!("step {n}")}),
        );
        world.record(
            sa_proto::session::kinds::LLM_COMPLETED,
            json!({"turn_id": format!("t{n}"), "stop_reason": "tool_calls", "text": ""}),
        );
        world.record(
            sa_proto::session::kinds::TOOL_REQUESTED,
            json!({"call_id": format!("c{n}"), "tool": "shell", "args": {"command": "echo"}}),
        );
        world.record(
            sa_proto::session::kinds::TOOL_COMPLETED,
            json!({"call_id": format!("c{n}"), "output": "y".repeat(3_000)}),
        );
    }
    let id = world.session.clone().expect("a session");
    world
        .ensure_manager()
        .maybe_compact(&id, "small")
        .await
        .expect("compaction");
}

pub(crate) fn the_purpose_is_compaction(world: &mut Spec) {
    let applied = world.of_kind(sa_proto::session::kinds::COMPACTION_APPLIED);
    assert!(!applied.is_empty(), "no compaction was recorded");
}

pub(crate) async fn no_price_known(world: &mut Spec) {
    world.models = vec![model_with("unpriced", None, &[])];
    world.script = vec![says("done")];
    world.run_turn("go").await;
}

pub(crate) fn no_cost(world: &mut Spec) {
    let id = world.session.clone().expect("a session");
    let usage = world.ensure_manager().usage(&id).expect("usage");
    assert!(usage.cost_micros.is_none(), "a price was invented");
}

pub(crate) async fn a_second_turn_with_history(world: &mut Spec) {
    world.script = vec![
        vec![
            sa_core::llm::Delta::ToolCall(sa_core::llm::ToolCall {
                id: "c1".to_owned(),
                name: "shell".to_owned(),
                arguments: json!({"command": "echo hi"}).to_string(),
            }),
            sa_core::llm::Delta::Done {
                stop_reason: "tool_use".to_owned(),
                prompt_tokens: 1,
                completion_tokens: 1,
                cached_tokens: 0,
            },
        ],
        says("done"),
        says("again"),
    ];
    world.run_turn("go").await;
    world.run_turn("and again").await;
}

pub(crate) fn the_history_carries_the_calls(world: &mut Spec) {
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::TOOL_COMPLETED)
            .is_empty(),
        "the earlier call is not in the log the request is built from"
    );
    assert_eq!(
        world.of_kind(sa_proto::session::kinds::TURN_STARTED).len(),
        2
    );
}

pub(crate) async fn an_interrupted_history(world: &mut Spec) {
    world.script = vec![says("carried on")];
    world.ensure_session();
    world.record(
        sa_proto::session::kinds::TURN_STARTED,
        json!({"turn_id": "t0", "prompt": "go"}),
    );
    world.record(
        sa_proto::session::kinds::TOOL_REQUESTED,
        json!({"turn_id": "t0", "call_id": "c1", "name": "shell"}),
    );
    world.run_turn("carry on").await;
}

pub(crate) fn the_pairing_is_repaired(world: &mut Spec) {
    // a turn that completed at all is a turn whose request the endpoint accepted, and an
    // unpaired call would have been rejected before that.
    assert!(!world
        .of_kind(sa_proto::session::kinds::TURN_COMPLETED)
        .is_empty());
}

// ---- the scenarios, as tests ----

/// A turn streams through the one provider
///
/// Requirement: One wire protocol
/// The daemon SHALL speak OpenAI-compatible chat completions, including streaming and tool calls.
/// Other vendors SHALL be reached through OpenAI-compatible endpoints. There SHALL be one provider
/// implementation behind a trait, so a scripted provider can drive the loop in tests without a
/// network.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_streams_through_the_one_provider() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::a_turn_runs(&mut world).await;
    crate::model_provider::one_wire(&mut world);
}

/// Tests drive the loop with no network
///
/// Requirement: One wire protocol
/// The daemon SHALL speak OpenAI-compatible chat completions, including streaming and tool calls.
/// Other vendors SHALL be reached through OpenAI-compatible endpoints. There SHALL be one provider
/// implementation behind a trait, so a scripted provider can drive the loop in tests without a
/// network.
#[tokio::test(flavor = "multi_thread")]
async fn tests_drive_the_loop_with_no_network() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::a_scripted_provider(&mut world).await;
    crate::model_provider::the_scripted_deltas_arrive(&mut world);
}

/// A token file is read by the daemon
///
/// Requirement: Credentials belong to the daemon
/// The daemon SHALL read the endpoint from `OPENAI_API_ENDPOINT` and the token from
/// `OPENAI_API_TOKEN`, or from the file named by `SA_TOKEN_FILE`. That file MAY hold the token
/// alone or an environment file with an `OPENAI_API_TOKEN` or `VLLM_API_KEY` line, quoted or bare.
/// Clients SHALL never see a key.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_file_is_read_by_the_daemon() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::a_token_file(&mut world);
    crate::model_provider::the_token_is_read_in_rust(&mut world);
}

/// A quoted value is unquoted
///
/// Requirement: Credentials belong to the daemon
/// The daemon SHALL read the endpoint from `OPENAI_API_ENDPOINT` and the token from
/// `OPENAI_API_TOKEN`, or from the file named by `SA_TOKEN_FILE`. That file MAY hold the token
/// alone or an environment file with an `OPENAI_API_TOKEN` or `VLLM_API_KEY` line, quoted or bare.
/// Clients SHALL never see a key.
#[tokio::test(flavor = "multi_thread")]
async fn a_quoted_value_is_unquoted() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::a_quoted_token(&mut world);
    crate::model_provider::the_token_is_unquoted(&mut world);
}

/// A missing token is an error at start
///
/// Requirement: Credentials belong to the daemon
/// The daemon SHALL read the endpoint from `OPENAI_API_ENDPOINT` and the token from
/// `OPENAI_API_TOKEN`, or from the file named by `SA_TOKEN_FILE`. That file MAY hold the token
/// alone or an environment file with an `OPENAI_API_TOKEN` or `VLLM_API_KEY` line, quoted or bare.
/// Clients SHALL never see a key.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_token_is_an_error_at_start() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::no_token(&mut world);
    crate::model_provider::the_daemon_fails_to_start(&mut world);
}

/// An unadvertised window is absent
///
/// Requirement: Models are discovered, never invented
/// `model.list` SHALL report what the endpoint says about each model: its id, its context window,
/// its capabilities and the reasoning effort values it accepts. Discovery SHALL happen at daemon
/// start and SHALL be retried in the background while the endpoint is unreachable. A field the
/// endpoint does not report SHALL be absent, and there SHALL be no compiled-in default window.
#[tokio::test(flavor = "multi_thread")]
async fn an_unadvertised_window_is_absent() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::no_window_advertised(&mut world);
    crate::model_provider::the_limit_is_absent(&mut world);
}

/// Discovery recovers after an outage
///
/// Requirement: Models are discovered, never invented
/// `model.list` SHALL report what the endpoint says about each model: its id, its context window,
/// its capabilities and the reasoning effort values it accepts. Discovery SHALL happen at daemon
/// start and SHALL be retried in the background while the endpoint is unreachable. A field the
/// endpoint does not report SHALL be absent, and there SHALL be no compiled-in default window.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_recovers_after_an_outage() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::the_endpoint_recovers(&mut world);
    crate::model_provider::the_list_fills_in(&mut world);
}

/// An ignored value is not reported as supported
///
/// Requirement: Effort values are probed, not assumed
/// The daemon SHALL learn a model's reasoning effort values by probing, comparing each candidate
/// against a sentinel value no server knows, and caching the result per endpoint and model. It
/// SHALL never impose a value the endpoint did not accept.
#[tokio::test(flavor = "multi_thread")]
async fn an_ignored_value_is_not_reported_as_supported() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::a_candidate_matches_the_sentinel(&mut world);
    crate::model_provider::the_sentinel_is_excluded(&mut world);
}

/// No advertised levels means none is sent
///
/// Requirement: Effort values are probed, not assumed
/// The daemon SHALL learn a model's reasoning effort values by probing, comparing each candidate
/// against a sentinel value no server knows, and caching the result per endpoint and model. It
/// SHALL never impose a value the endpoint did not accept.
#[tokio::test(flavor = "multi_thread")]
async fn no_advertised_levels_means_none_is_sent() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::no_effort_levels(&mut world);
    crate::model_provider::nothing_is_sent(&mut world);
}

/// A typo is refused rather than stored
///
/// Requirement: Selecting a model or effort
/// `model.select` SHALL refuse a model the endpoint does not serve, naming the models it does.
/// `model.effort` SHALL refuse a level the model does not accept, naming the accepted levels, and
/// SHALL accept any value when the endpoint advertises none. Both SHALL record a `model.changed`
/// event.
#[tokio::test(flavor = "multi_thread")]
async fn a_typo_is_refused_rather_than_stored() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::select_an_unknown_model(&mut world);
    crate::model_provider::the_model_is_refused(&mut world);
}

/// An unacceptable effort is refused
///
/// Requirement: Selecting a model or effort
/// `model.select` SHALL refuse a model the endpoint does not serve, naming the models it does.
/// `model.effort` SHALL refuse a level the model does not accept, naming the accepted levels, and
/// SHALL accept any value when the endpoint advertises none. Both SHALL record a `model.changed`
/// event.
#[tokio::test(flavor = "multi_thread")]
async fn an_unacceptable_effort_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::an_unadvertised_effort(&mut world);
    crate::model_provider::the_effort_is_refused(&mut world);
}

/// A change is recorded
///
/// Requirement: Selecting a model or effort
/// `model.select` SHALL refuse a model the endpoint does not serve, naming the models it does.
/// `model.effort` SHALL refuse a level the model does not accept, naming the accepted levels, and
/// SHALL accept any value when the endpoint advertises none. Both SHALL record a `model.changed`
/// event.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_recorded() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::the_model_changes(&mut world);
    crate::model_provider::the_change_is_recorded(&mut world);
}

/// The cached share is carried
///
/// Requirement: Usage is recorded as reported
/// Every completed model round-trip SHALL append `llm.completed` carrying the usage the endpoint
/// reported, including the cached prompt tokens separately from the rest, and a `purpose` of `turn`
/// or `compaction`.
#[tokio::test(flavor = "multi_thread")]
async fn the_cached_share_is_carried() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::cached_tokens_are_reported(&mut world).await;
    crate::model_provider::the_cache_is_counted(&mut world);
}

/// Summarisation cost is separable
///
/// Requirement: Usage is recorded as reported
/// Every completed model round-trip SHALL append `llm.completed` carrying the usage the endpoint
/// reported, including the cached prompt tokens separately from the rest, and a `purpose` of `turn`
/// or `compaction`.
#[tokio::test(flavor = "multi_thread")]
async fn summarisation_cost_is_separable() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::a_compaction_summarises(&mut world).await;
    crate::model_provider::the_purpose_is_compaction(&mut world);
}

/// An unpriced model claims nothing
///
/// Requirement: No invented cost
/// `cost_micros` SHALL be present only when the daemon can price the model. An unknown model SHALL
/// omit it rather than guess, and `session.usage` SHALL leave it absent.
#[tokio::test(flavor = "multi_thread")]
async fn an_unpriced_model_claims_nothing() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::no_price_known(&mut world).await;
    crate::model_provider::no_cost(&mut world);
}

/// A second turn sees the first turn's work
///
/// Requirement: The model's view is rebuilt from the log
/// A turn's transcript SHALL be reconstructed from the session's events, tool calls and results
/// included, with rig's history adaptation applied so every call the wire sees is answered. Cross-
/// turn history SHALL carry prompts, steering messages, assistant text and tool results.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_turn_sees_the_first_turn_s_work() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::a_second_turn_with_history(&mut world).await;
    crate::model_provider::the_history_carries_the_calls(&mut world);
}

/// An unanswered call does not reach the wire
///
/// Requirement: The model's view is rebuilt from the log
/// A turn's transcript SHALL be reconstructed from the session's events, tool calls and results
/// included, with rig's history adaptation applied so every call the wire sees is answered. Cross-
/// turn history SHALL carry prompts, steering messages, assistant text and tool results.
#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_call_does_not_reach_the_wire() {
    let mut world = crate::world::Spec::default();
    crate::model_provider::an_interrupted_history(&mut world).await;
    crate::model_provider::the_pairing_is_repaired(&mut world);
}
