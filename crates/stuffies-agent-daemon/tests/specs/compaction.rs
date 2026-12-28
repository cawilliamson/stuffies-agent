//! compaction: summarising the oldest turns when the view approaches the window.

use serde_json::json;

use crate::world::{model_with, says, Spec};

fn small_model(world: &mut Spec) {
    world.models = vec![model_with("small", Some(4_000), &[])];
}

/// turns of roughly three thousand tokens each, which trips a four thousand token window
/// several times over: each a prompt, a tool call and a large result.
fn many_turns(world: &mut Spec, turns: usize) {
    let id = world.ensure_session();
    for n in 0..turns {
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
    let _ = id;
}

pub(crate) async fn the_context_reaches_the_threshold(world: &mut Spec) {
    small_model(world);
    world.script = vec![says("summary")];
    many_turns(world, 8);
    let id = world.session.clone().expect("a session");
    let manager = world.ensure_manager();
    manager
        .maybe_compact(&id, "small")
        .await
        .expect("compaction");
    world.rendered = Some("compacted".to_owned());
}

pub(crate) fn the_compaction_is_recorded(world: &mut Spec) {
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::COMPACTION_APPLIED)
            .is_empty(),
        "no compaction.applied"
    );
}

pub(crate) async fn the_limit_is_unknown(world: &mut Spec) {
    world.models = vec![model_with("silent", None, &[])];
    world.script = vec![says("summary")];
    many_turns(world, 8);
    let id = world.session.clone().expect("a session");
    let outcome = world
        .ensure_manager()
        .maybe_compact(&id, "silent")
        .await
        .expect("compaction");
    world.rendered = Some(format!("{outcome:?}"));
}

pub(crate) fn nothing_is_compacted(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("None"));
    assert!(world
        .of_kind(sa_proto::session::kinds::COMPACTION_APPLIED)
        .is_empty());
}

pub(crate) async fn a_compaction_runs(world: &mut Spec) {
    small_model(world);
    world.script = vec![says("summary")];
    many_turns(world, 8);
    let id = world.session.clone().expect("a session");
    world
        .ensure_manager()
        .maybe_compact(&id, "small")
        .await
        .expect("compaction");
}

pub(crate) fn the_retained_turns_are_outside(world: &mut Spec) {
    let applied = world
        .of_kind(sa_proto::session::kinds::COMPACTION_APPLIED)
        .into_iter()
        .next()
        .expect("a compaction");
    let to_seq = applied["to_seq"].as_u64().expect("to_seq");
    // the newest messages stay: whatever the keep budget holds survives the folded range, and a
    // tool result never stands alone without the call that asked for it.
    let kept = world
        .events()
        .into_iter()
        .filter(|event| event.seq > to_seq)
        .collect::<Vec<_>>();
    assert!(
        kept.iter()
            .any(|event| event.kind == sa_proto::session::kinds::TOOL_COMPLETED),
        "no tool result survived the fold"
    );
    // a kept tool result's call came before the cut, so the call is kept with it or not at all:
    // the earliest kept tool result must be preceded by its requested call in the kept range.
    let first_completed = kept
        .iter()
        .find(|event| event.kind == sa_proto::session::kinds::TOOL_COMPLETED)
        .expect("a kept tool result");
    let call_id = first_completed.payload["call_id"]
        .as_str()
        .unwrap_or_default();
    assert!(
        kept.iter().any(|event| {
            event.kind == sa_proto::session::kinds::TOOL_REQUESTED
                && event.payload["call_id"].as_str() == Some(call_id)
        }),
        "the fold cut between a tool call and its result"
    );
}

pub(crate) async fn four_or_fewer_turns(world: &mut Spec) {
    small_model(world);
    world.script = vec![says("summary")];
    many_turns(world, 3);
    let id = world.session.clone().expect("a session");
    let outcome = world
        .ensure_manager()
        .maybe_compact(&id, "small")
        .await
        .expect("compaction");
    world.rendered = Some(format!("{outcome:?}"));
}

pub(crate) fn no_compaction_event(world: &mut Spec) {
    assert!(world
        .of_kind(sa_proto::session::kinds::COMPACTION_APPLIED)
        .is_empty());
}

pub(crate) async fn checked_again(world: &mut Spec) {
    small_model(world);
    world.script = vec![says("summary"), says("summary")];
    many_turns(world, 8);
    let id = world.session.clone().expect("a session");
    let manager = world.ensure_manager();
    manager.maybe_compact(&id, "small").await.expect("first");
    let again = manager.maybe_compact(&id, "small").await.expect("second");
    world.rendered = Some(format!("{again:?}"));
}

pub(crate) fn no_second_call(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("None"));
    assert_eq!(
        world
            .of_kind(sa_proto::session::kinds::COMPACTION_APPLIED)
            .len(),
        1
    );
}

pub(crate) async fn a_second_compaction(world: &mut Spec) {
    small_model(world);
    world.script = vec![says("summary"), says("summary")];
    many_turns(world, 8);
    let id = world.session.clone().expect("a session");
    let manager = world.ensure_manager();
    manager.maybe_compact(&id, "small").await.expect("first");
    many_turns(world, 6);
    manager.maybe_compact(&id, "small").await.expect("second");
}

pub(crate) fn the_second_compaction_continues(world: &mut Spec) {
    let applied = world.of_kind(sa_proto::session::kinds::COMPACTION_APPLIED);
    assert!(!applied.is_empty(), "nothing was compacted");
    // a second pass starts where the first reached rather than at the top again.
    for pair in applied.windows(2) {
        let first_to = pair[0]["to_seq"].as_u64().unwrap_or_default();
        let next_from = pair[1]["from_seq"].as_u64().unwrap_or_default();
        assert!(next_from >= first_to, "the second pass re-summarised");
    }
}

pub(crate) fn the_event_carries_the_summary(world: &mut Spec) {
    let applied = world
        .of_kind(sa_proto::session::kinds::COMPACTION_APPLIED)
        .into_iter()
        .next()
        .expect("a compaction");
    assert!(applied["summary"].is_string(), "{applied}");
    assert!(applied["to_seq"].is_number(), "{applied}");
}

pub(crate) async fn the_summary_is_empty(world: &mut Spec) {
    small_model(world);
    world.script = vec![says("")];
    many_turns(world, 8);
    let id = world.session.clone().expect("a session");
    let before = world.events().len();
    world
        .ensure_manager()
        .maybe_compact(&id, "small")
        .await
        .expect("compaction");
    world.rendered = Some(before.to_string());
}

pub(crate) fn the_log_is_unchanged(world: &mut Spec) {
    assert!(world
        .of_kind(sa_proto::session::kinds::COMPACTION_APPLIED)
        .is_empty());
}

pub(crate) async fn a_compacted_session_is_replayed(world: &mut Spec) {
    small_model(world);
    world.script = vec![says("summary")];
    many_turns(world, 8);
    let id = world.session.clone().expect("a session");
    world
        .ensure_manager()
        .maybe_compact(&id, "small")
        .await
        .expect("compaction");
    world.rendered = Some(world.events().len().to_string());
}

pub(crate) fn the_originals_survive(world: &mut Spec) {
    let applied = world
        .of_kind(sa_proto::session::kinds::COMPACTION_APPLIED)
        .into_iter()
        .next()
        .expect("a compaction");
    let to_seq = applied["to_seq"].as_u64().expect("to_seq");
    let inside: Vec<_> = world
        .events()
        .into_iter()
        .filter(|event| event.seq <= to_seq)
        .collect();
    // the originals are still there, whole: the prompt that opened the first turn and the
    // tool result that was folded away are readable in the log the operator replays.
    assert!(
        inside.iter().any(|event| {
            event.kind == sa_proto::session::kinds::TURN_STARTED
                && event.payload["prompt"] == json!("step 0")
        }),
        "the first turn's prompt was dropped from the log"
    );
    assert!(
        inside.iter().any(|event| {
            event.kind == sa_proto::session::kinds::TOOL_COMPLETED
                && event.payload["output"]
                    .as_str()
                    .is_some_and(|output| output.len() == 3_000)
        }),
        "the summarised tool output was dropped from the log"
    );
}

pub(crate) async fn a_turn_after_compaction(world: &mut Spec) {
    small_model(world);
    world.script = vec![says("summary"), says("after")];
    many_turns(world, 8);
    let id = world.session.clone().expect("a session");
    world
        .ensure_manager()
        .maybe_compact(&id, "small")
        .await
        .expect("compaction");
    world.run_turn("carry on").await;
}

pub(crate) fn the_request_carries_the_summary(world: &mut Spec) {
    // the request the next turn actually sent, not the log: the summary has to reach the
    // model, and the only proof of that is what went on the wire.
    let provider = world.provider.as_ref().expect("a provider");
    let seen = provider.seen_requests();
    let last = seen.last().expect("the turn's request");
    let texts = user_texts(last);
    assert!(
        texts.iter().any(|text| text.contains("summary")),
        "the request did not carry the summary: {texts:?}"
    );
}

/// the text of every user message in a recorded request.
fn user_texts(request: &sa_core::rig_core::completion::CompletionRequest) -> Vec<String> {
    use sa_core::rig_core::completion::{message::UserContent, Message};
    request
        .chat_history
        .iter()
        .flat_map(|message| match &**message {
            Message::User { content } => content
                .iter()
                .filter_map(|part| match part {
                    UserContent::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect()
}

pub(crate) async fn a_died_summarisation(world: &mut Spec) {
    small_model(world);
    // a provider with no script never answers, so the call is abandoned.
    world.script = Vec::new();
    many_turns(world, 8);
    let id = world.session.clone().expect("a session");
    let manager = world.ensure_manager();
    let _ = manager.maybe_compact(&id, "small").await;
    world.rendered = Some("survived".to_owned());
}

pub(crate) fn no_partial_compaction(world: &mut Spec) {
    assert_eq!(
        world
            .of_kind(sa_proto::session::kinds::COMPACTION_APPLIED)
            .len(),
        0
    );
    assert_eq!(world.rendered.as_deref(), Some("survived"));
}

pub(crate) async fn one_turn_too_large(world: &mut Spec) {
    world.models = vec![model_with("small", Some(100), &[])];
    world.script = vec![says("summary")];
    world.ensure_session();
    world.record(
        sa_proto::session::kinds::TURN_STARTED,
        json!({"turn_id": "t1", "prompt": "x".repeat(4_000)}),
    );
    let id = world.session.clone().expect("a session");
    world.error = Some(
        match world.ensure_manager().maybe_compact(&id, "small").await {
            Ok(_) => "compacted".to_owned(),
            Err(err) => err.to_string(),
        },
    );
}

pub(crate) fn the_window_is_exhausted(world: &mut Spec) {
    let error = world.error.clone().expect("a compaction step comes first");
    assert!(error.contains("-32009"), "{error}");
    assert!(error.contains("one turn"), "{error}");
}

// ---- the scenarios, as tests ----

/// A long session is compacted before it overflows
///
/// Requirement: Compaction is automatic before a turn
/// The daemon SHALL check the session's context usage before a turn starts and SHALL compact when
/// the view comes within a reserve of the model's advertised input limit (16 384 tokens by
/// default, at most a quarter of the limit). When the endpoint advertises no limit, compaction
/// SHALL NOT fire on a guess.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_session_is_compacted_before_it_overflows() {
    let mut world = crate::world::Spec::default();
    crate::compaction::the_context_reaches_the_threshold(&mut world).await;
    crate::compaction::the_compaction_is_recorded(&mut world);
}

/// No advertised limit means no compaction
///
/// Requirement: Compaction is automatic before a turn
/// The daemon SHALL check the session's context usage before a turn starts and SHALL compact when
/// the view comes within a reserve of the model's advertised input limit (16 384 tokens by
/// default, at most a quarter of the limit). When the endpoint advertises no limit, compaction
/// SHALL NOT fire on a guess.
#[tokio::test(flavor = "multi_thread")]
async fn no_advertised_limit_means_no_compaction() {
    let mut world = crate::world::Spec::default();
    crate::compaction::the_limit_is_unknown(&mut world).await;
    crate::compaction::nothing_is_compacted(&mut world);
}

/// The recent turns stay verbatim
///
/// Requirement: What is retained
/// A compaction SHALL retain the newest messages that fit a keep budget verbatim (20 000 tokens by
/// default, at most a quarter of the model's input limit) and SHALL summarise only messages before
/// them. It SHALL never cut between a tool call and its result. It SHALL fold only messages the
/// previous compaction did not already cover, and SHALL NOT summarise the same range twice. It
/// SHALL track the files its tools read and changed across compactions.
#[tokio::test(flavor = "multi_thread")]
async fn the_recent_turns_stay_verbatim() {
    let mut world = crate::world::Spec::default();
    crate::compaction::a_compaction_runs(&mut world).await;
    crate::compaction::the_retained_turns_are_outside(&mut world);
}

/// A short session is left alone
///
/// Requirement: What is retained
/// A compaction SHALL retain the newest messages that fit a keep budget verbatim (20 000 tokens by
/// default, at most a quarter of the model's input limit) and SHALL summarise only messages before
/// them. It SHALL never cut between a tool call and its result. It SHALL fold only messages the
/// previous compaction did not already cover, and SHALL NOT summarise the same range twice. It
/// SHALL track the files its tools read and changed across compactions.
#[tokio::test(flavor = "multi_thread")]
async fn a_short_session_is_left_alone() {
    let mut world = crate::world::Spec::default();
    crate::compaction::four_or_fewer_turns(&mut world).await;
    crate::compaction::no_compaction_event(&mut world);
}

/// A compaction is not repeated
///
/// Requirement: What is retained
/// A compaction SHALL retain the newest messages that fit a keep budget verbatim (20 000 tokens by
/// default, at most a quarter of the model's input limit) and SHALL summarise only messages before
/// them. It SHALL never cut between a tool call and its result. It SHALL fold only messages the
/// previous compaction did not already cover, and SHALL NOT summarise the same range twice. It
/// SHALL track the files its tools read and changed across compactions.
#[tokio::test(flavor = "multi_thread")]
async fn a_compaction_is_not_repeated() {
    let mut world = crate::world::Spec::default();
    crate::compaction::checked_again(&mut world).await;
    crate::compaction::no_second_call(&mut world);
}

/// The folded range advances
///
/// Requirement: What is retained
/// A compaction SHALL retain the newest messages that fit a keep budget verbatim (20 000 tokens by
/// default, at most a quarter of the model's input limit) and SHALL summarise only messages before
/// them. It SHALL never cut between a tool call and its result. It SHALL fold only messages the
/// previous compaction did not already cover, and SHALL NOT summarise the same range twice. It
/// SHALL track the files its tools read and changed across compactions.
#[tokio::test(flavor = "multi_thread")]
async fn the_folded_range_advances() {
    let mut world = crate::world::Spec::default();
    crate::compaction::a_second_compaction(&mut world).await;
    crate::compaction::the_second_compaction_continues(&mut world);
}

/// The summary is an event
///
/// Requirement: The summarisation is recorded
/// `compaction.applied` SHALL carry `from_seq`, `to_seq`, the summary, the token counts before and
/// after, `trigger: auto`, and the summarisation's own usage. Summarisation SHALL be a normal model
/// call whose cost is recorded separately from turn cost.
#[tokio::test(flavor = "multi_thread")]
async fn the_summary_is_an_event() {
    let mut world = crate::world::Spec::default();
    crate::compaction::a_compaction_runs(&mut world).await;
    crate::compaction::the_event_carries_the_summary(&mut world);
}

/// An empty summary changes nothing
///
/// Requirement: The summarisation is recorded
/// `compaction.applied` SHALL carry `from_seq`, `to_seq`, the summary, the token counts before and
/// after, `trigger: auto`, and the summarisation's own usage. Summarisation SHALL be a normal model
/// call whose cost is recorded separately from turn cost.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_summary_changes_nothing() {
    let mut world = crate::world::Spec::default();
    crate::compaction::the_summary_is_empty(&mut world).await;
    crate::compaction::the_log_is_unchanged(&mut world);
}

/// A user still sees the whole session
///
/// Requirement: The log keeps everything
/// Compaction SHALL change only what the model sees. Every original event SHALL remain in the log,
/// and a replay or a re-attach SHALL show the full transcript.
#[tokio::test(flavor = "multi_thread")]
async fn a_user_still_sees_the_whole_session() {
    let mut world = crate::world::Spec::default();
    crate::compaction::a_compacted_session_is_replayed(&mut world).await;
    crate::compaction::the_originals_survive(&mut world);
}

/// The model sees the summary and what followed
///
/// Requirement: The log keeps everything
/// Compaction SHALL change only what the model sees. Every original event SHALL remain in the log,
/// and a replay or a re-attach SHALL show the full transcript.
#[tokio::test(flavor = "multi_thread")]
async fn the_model_sees_the_summary_and_what_followed() {
    let mut world = crate::world::Spec::default();
    crate::compaction::a_turn_after_compaction(&mut world).await;
    crate::compaction::the_request_carries_the_summary(&mut world);
}

/// A crash during compaction loses nothing
///
/// Requirement: Compaction is crash-safe
/// Compaction SHALL be a normal event append, so a crash during one leaves a consistent log and the
/// next call retries.
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_during_compaction_loses_nothing() {
    let mut world = crate::world::Spec::default();
    crate::compaction::a_died_summarisation(&mut world).await;
    crate::compaction::no_partial_compaction(&mut world);
}

/// The turn that cannot fit is named
///
/// Requirement: An oversized single turn fails honestly
/// When one turn's own events exceed the context limit, compaction cannot help: the turn SHALL fail
/// with `context_exhausted` naming the turn.
#[tokio::test(flavor = "multi_thread")]
async fn the_turn_that_cannot_fit_is_named() {
    let mut world = crate::world::Spec::default();
    crate::compaction::one_turn_too_large(&mut world).await;
    crate::compaction::the_window_is_exhausted(&mut world);
}
