//! the goal loop: a session is nudged until `goal_done`, and stops when it should.

use std::sync::Arc;

use serde_json::json;

use crate::world::{says, Spec};

pub(crate) fn a_restart_with_an_open_goal(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 5)
        .expect("goal");
}

pub(crate) fn the_goal_survives_a_restart(world: &mut Spec) {
    let id = world.session.clone().expect("a session");
    let before = world.ensure_manager().goal_status(&id).expect("status");
    // the daemon is gone and another one opens the same store: nothing the old manager held
    // in memory crosses over, so what the new one reports it read back from the log.
    let manager = world.restart_manager();
    let after = manager.goal_status(&id).expect("status");
    assert_eq!(before.text, "ship the thing");
    assert_eq!(after.text, before.text);
    assert_eq!(after.iterations, before.iterations);
    assert_eq!(after.max_iterations, before.max_iterations);
}

pub(crate) fn two_clients_ask(world: &mut Spec) {
    let id = world.ensure_session();
    let manager = world.ensure_manager();
    manager.set_goal(&id, "ship the thing", 5).expect("goal");
    // two connections over one daemon, as two windows on the same loop.
    let dispatcher = sa_core::dispatcher::Dispatcher::new(Arc::clone(&manager));
    let ask = |number: u64| -> serde_json::Value {
        let mut conn = sa_core::dispatcher::ConnState::new(number);
        let hello = sa_proto::rpc::Request::new(
            sa_proto::rpc::Id::Number(1),
            "hello",
            Some(json!({"protocol": 1, "client": "spec", "client_version": "0"})),
        );
        let _ = dispatcher.handle(&mut conn, hello);
        let request = sa_proto::rpc::Request::new(
            sa_proto::rpc::Id::Number(2),
            "goal.status",
            Some(json!({"session_id": id})),
        );
        let frame = dispatcher.handle(&mut conn, request).expect("a reply");
        let frame = serde_json::to_value(frame).expect("frame");
        frame["result"].clone()
    };
    world.rendered = Some(format!("{}|{}", ask(1), ask(2)));
}

pub(crate) fn both_are_the_same(world: &mut Spec) {
    let rendered = world.rendered.clone().expect("a status step comes first");
    let (one, two) = rendered.split_once('|').expect("one|two");
    assert_eq!(one, two, "the two windows were told different things");
    let status: serde_json::Value = serde_json::from_str(one).expect("json");
    assert_eq!(status["text"], json!("ship the thing"), "{status}");
}

pub(crate) fn a_blank_goal(world: &mut Spec) {
    let id = world.ensure_session();
    world.rpc("goal.set", json!({"session_id": id, "text": "   "}));
}

pub(crate) fn a_goal_with_no_turn(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 5)
        .expect("goal");
}

pub(crate) fn no_turn_runs(world: &mut Spec) {
    assert_eq!(
        world.of_kind(sa_proto::session::kinds::TURN_STARTED).len(),
        0
    );
}

pub(crate) async fn a_cancelled_turn_under_a_goal(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 5)
        .expect("goal");
    world.script = Vec::new();
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    manager.cancel_turn(&id).expect("cancel");
    world.wait_for_idle().await;
}

pub(crate) fn no_nudge_after_a_cancel(world: &mut Spec) {
    assert!(world
        .of_kind(sa_proto::session::kinds::GOAL_NUDGED)
        .is_empty());
    let id = world.session.clone().expect("a session");
    assert!(
        world
            .ensure_manager()
            .goal_status(&id)
            .expect("status")
            .active
    );
}

pub(crate) async fn a_turn_without_goal_done(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 5)
        .expect("goal");
    world.script = vec![says("still going")];
    world.run_turn("go").await;
    // the nudge starts a turn of its own as the first settles, so the chain is only over
    // when that one is too.
    world.wait_for_idle().await;
}

pub(crate) fn the_nudge_is_queued(world: &mut Spec) {
    let nudged = world.of_kind(sa_proto::session::kinds::GOAL_NUDGED);
    assert_eq!(nudged.len(), 1, "{nudged:?}");
    let started = world.of_kind(sa_proto::session::kinds::TURN_STARTED);
    let prompt = started
        .last()
        .and_then(|event| event["prompt"].as_str())
        .unwrap_or_default();
    assert!(prompt.contains("Keep working on the goal"), "{prompt}");
}

pub(crate) async fn the_first_nudge(world: &mut Spec) {
    a_turn_without_goal_done_sync(world).await;
}

async fn a_turn_without_goal_done_sync(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 5)
        .expect("goal");
    world.script = vec![says("still going")];
    futures_block(world, "go").await;
}

/// runs a turn to its end, for the scenarios that only need the nudge text.
///
/// the poll this replaced slept on the calling thread, which is the thread the runtime runs
/// the turn on: the scenario was blocking the work it was waiting for.
async fn futures_block(world: &mut Spec, prompt: &str) {
    let id = world.session.clone().expect("a session");
    let manager = world.ensure_manager();
    world.feed_script();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, prompt)
        })
        .expect("start");
    world.wait_for_idle().await;
}

pub(crate) fn the_first_nudge_has_no_count(world: &mut Spec) {
    let started = world.of_kind(sa_proto::session::kinds::TURN_STARTED);
    let prompt = started
        .last()
        .and_then(|event| event["prompt"].as_str())
        .unwrap_or_default();
    assert!(!prompt.contains("Nudge 1 of"), "{prompt}");
}

pub(crate) async fn a_second_nudge(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 5)
        .expect("goal");
    world.script = vec![says("a"), says("b"), says("c")];
    futures_block(world, "go").await;
    // the nudge is what this scenario is about, so that is what it waits for rather than for
    // a quiet session, which is a moment that exists between one turn and the next.
    world.wait_for_prompt("Nudge 2 of").await;
}

pub(crate) fn the_second_nudge_has_a_count(world: &mut Spec) {
    let started = world.of_kind(sa_proto::session::kinds::TURN_STARTED);
    let prompt = started
        .iter()
        .filter_map(|event| event["prompt"].as_str())
        .find(|prompt| prompt.contains("Nudge 2 of"))
        .unwrap_or_else(|| panic!("no second nudge: {started:?}"));
    assert!(
        prompt.contains("change it rather than repeating"),
        "{prompt}"
    );
}

pub(crate) async fn the_last_nudges(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 2)
        .expect("goal");
    world.script = vec![says("a"), says("b"), says("c")];
    futures_block(world, "go").await;
    world.wait_for_prompt("one of the last").await;
}

pub(crate) fn the_nudge_warns(world: &mut Spec) {
    let started = world.of_kind(sa_proto::session::kinds::TURN_STARTED);
    let prompt = started
        .iter()
        .filter_map(|event| event["prompt"].as_str())
        .find(|prompt| prompt.contains("Keep working"))
        .unwrap_or_default();
    assert!(prompt.contains("one of the last"), "{prompt}");
}

pub(crate) async fn the_cap_is_reached(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 1)
        .expect("goal");
    world.script = vec![says("a"), says("b")];
    futures_block(world, "go").await;
    // the nudge starts as its own turn once the first settles; wait for that turn to be
    // recorded before idle, which is a moment that exists between the two.
    world.wait_for_prompt("Keep working").await;
    world.wait_for_idle().await;
    futures_block(world, "again").await;
    world
        .wait_for_event(sa_proto::session::kinds::GOAL_STOPPED)
        .await;
}

pub(crate) fn the_goal_is_exhausted(world: &mut Spec) {
    let stopped = world.of_kind(sa_proto::session::kinds::GOAL_STOPPED);
    let event = stopped.first().expect("goal.stopped");
    assert_eq!(event["reason"], json!("exhausted"));
    let nudges = world.of_kind(sa_proto::session::kinds::GOAL_NUDGED).len();
    assert_eq!(nudges, 1, "the cap did not hold");
}

pub(crate) fn a_goal_after_a_stop(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "first", 5)
        .expect("goal");
    world.ensure_manager().stop_goal(&id, "user").expect("stop");
    world
        .ensure_manager()
        .set_goal(&id, "second", 5)
        .expect("goal");
}

pub(crate) fn the_new_goal_starts_clean(world: &mut Spec) {
    let id = world.session.clone().expect("a session");
    let status = world.ensure_manager().goal_status(&id).expect("status");
    assert_eq!(status.iterations, 0);
    assert_eq!(status.text, "second");
}

pub(crate) fn goal_done_with_a_summary(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 5)
        .expect("goal");
    world.record(
        sa_proto::session::kinds::GOAL_DONE,
        json!({"summary": "shipped"}),
    );
}

pub(crate) fn the_goal_is_done(world: &mut Spec) {
    let id = world.session.clone().expect("a session");
    let status = world.ensure_manager().goal_status(&id).expect("status");
    assert_eq!(status.summary.as_deref(), Some("shipped"));
    assert!(!status.active);
}

pub(crate) fn goal_done_with_a_blocker(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 5)
        .expect("goal");
    world.record(
        sa_proto::session::kinds::GOAL_DONE,
        json!({"summary": "blocked: no token"}),
    );
}

pub(crate) fn the_blocker_is_the_summary(world: &mut Spec) {
    let id = world.session.clone().expect("a session");
    let status = world.ensure_manager().goal_status(&id).expect("status");
    assert_eq!(status.summary.as_deref(), Some("blocked: no token"));
    assert!(!status.active);
}

pub(crate) async fn goal_done_with_no_summary(world: &mut Spec) {
    world.ensure_session();
    world
        .call_tool("goal_done", json!({"summary": "   "}))
        .await;
}

pub(crate) fn the_empty_summary_is_refused(world: &mut Spec) {
    assert!(world.refused().contains("empty"), "{}", world.refused());
    assert!(world
        .of_kind(sa_proto::session::kinds::GOAL_DONE)
        .is_empty());
}

pub(crate) fn goal_stop(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 5)
        .expect("goal");
    world.ensure_manager().stop_goal(&id, "user").expect("stop");
}

pub(crate) fn the_goal_is_stopped(world: &mut Spec) {
    let stopped = world.of_kind(sa_proto::session::kinds::GOAL_STOPPED);
    assert_eq!(stopped[0]["reason"], json!("user"));
    let id = world.session.clone().expect("a session");
    assert!(
        !world
            .ensure_manager()
            .goal_status(&id)
            .expect("status")
            .active
    );
}

pub(crate) fn status_of_an_open_goal(world: &mut Spec) {
    let id = world.ensure_session();
    world
        .ensure_manager()
        .set_goal(&id, "ship the thing", 5)
        .expect("goal");
    world.rpc("goal.status", json!({"session_id": id}));
}

pub(crate) fn the_status_carries_the_goal(world: &mut Spec) {
    let result = world.result();
    assert_eq!(result["text"], json!("ship the thing"), "{result}");
    assert_eq!(result["iterations"], json!(0), "{result}");
    assert_eq!(result["max_iterations"], json!(5), "{result}");
}

// ---- the scenarios, as tests ----

/// A restarted daemon resumes the loop
///
/// Requirement: Goal state lives in the log
/// `goal.set`, `goal.nudged`, `goal.done` and `goal.stopped` SHALL record everything the loop
/// knows. Its state SHALL be derived by reading the last of each, and nothing about a goal SHALL be
/// held beside the log or written into the workspace.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_daemon_resumes_the_loop() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::a_restart_with_an_open_goal(&mut world);
    crate::goal_mode::the_goal_survives_a_restart(&mut world);
}

/// A second client sees the same loop
///
/// Requirement: Goal state lives in the log
/// `goal.set`, `goal.nudged`, `goal.done` and `goal.stopped` SHALL record everything the loop
/// knows. Its state SHALL be derived by reading the last of each, and nothing about a goal SHALL be
/// held beside the log or written into the workspace.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_client_sees_the_same_loop() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::two_clients_ask(&mut world);
    crate::goal_mode::both_are_the_same(&mut world);
}

/// An empty goal is refused
///
/// Requirement: Setting a goal
/// `goal.set` SHALL accept the goal text and an optional nudge cap, default 20, and SHALL record
/// them. Empty text SHALL be refused with `-32602`. Setting a goal SHALL NOT itself start a turn.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_goal_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::a_blank_goal(&mut world);
    crate::common::it_is_refused_as_invalid(&mut world);
}

/// A goal does not start work
///
/// Requirement: Setting a goal
/// `goal.set` SHALL accept the goal text and an optional nudge cap, default 20, and SHALL record
/// them. Empty text SHALL be refused with `-32602`. Setting a goal SHALL NOT itself start a turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_goal_does_not_start_work() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::a_goal_with_no_turn(&mut world);
    crate::goal_mode::no_turn_runs(&mut world);
}

/// A cancelled turn spends no nudge
///
/// Requirement: Nudges follow a finished turn only
/// A nudge SHALL be queued only after a turn that ran to its own end. A cancel, a timeout, a failed
/// checkpoint or an endpoint error SHALL leave the goal open without spending a nudge.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_turn_spends_no_nudge() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::a_cancelled_turn_under_a_goal(&mut world).await;
    crate::goal_mode::no_nudge_after_a_cancel(&mut world);
}

/// A completed turn earns a nudge
///
/// Requirement: Nudges follow a finished turn only
/// A nudge SHALL be queued only after a turn that ran to its own end. A cancel, a timeout, a failed
/// checkpoint or an endpoint error SHALL leave the goal open without spending a nudge.
#[tokio::test(flavor = "multi_thread")]
async fn a_completed_turn_earns_a_nudge() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::a_turn_without_goal_done(&mut world).await;
    crate::goal_mode::the_nudge_is_queued(&mut world);
}

/// The first nudge is plain
///
/// Requirement: Nudge text names the failure mode
/// The first nudge SHALL state the goal and that exploratory progress is not completion. Later
/// nudges SHALL carry the iteration count and the cap, SHALL say that an approach that already
/// failed must change, and SHALL warn when only a few nudges remain. A blocker SHALL be presented
/// as a valid outcome when named.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_nudge_is_plain() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::the_first_nudge(&mut world).await;
    crate::goal_mode::the_first_nudge_has_no_count(&mut world);
}

/// A repeated approach is called out
///
/// Requirement: Nudge text names the failure mode
/// The first nudge SHALL state the goal and that exploratory progress is not completion. Later
/// nudges SHALL carry the iteration count and the cap, SHALL say that an approach that already
/// failed must change, and SHALL warn when only a few nudges remain. A blocker SHALL be presented
/// as a valid outcome when named.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_approach_is_called_out() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::a_second_nudge(&mut world).await;
    crate::goal_mode::the_second_nudge_has_a_count(&mut world);
}

/// The end is signposted
///
/// Requirement: Nudge text names the failure mode
/// The first nudge SHALL state the goal and that exploratory progress is not completion. Later
/// nudges SHALL carry the iteration count and the cap, SHALL say that an approach that already
/// failed must change, and SHALL warn when only a few nudges remain. A blocker SHALL be presented
/// as a valid outcome when named.
#[tokio::test(flavor = "multi_thread")]
async fn the_end_is_signposted() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::the_last_nudges(&mut world).await;
    crate::goal_mode::the_nudge_warns(&mut world);
}

/// An exhausted loop stops rather than circling
///
/// Requirement: The loop is capped
/// When the nudge count reaches the cap the loop SHALL append `goal.stopped` with reason
/// `exhausted` and SHALL queue no further nudge.
#[tokio::test(flavor = "multi_thread")]
async fn an_exhausted_loop_stops_rather_than_circling() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::the_cap_is_reached(&mut world).await;
    crate::goal_mode::the_goal_is_exhausted(&mut world);
}

/// A second goal inherits nothing
///
/// Requirement: A new goal starts at zero
/// A nudge count SHALL belong to the goal it was spent on. A goal set after an earlier one ended
/// SHALL start with no nudges spent, and events from the earlier goal SHALL NOT count toward it.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_goal_inherits_nothing() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::a_goal_after_a_stop(&mut world);
    crate::goal_mode::the_new_goal_starts_clean(&mut world);
}

/// The summary becomes the reported result
///
/// Requirement: Completion signal
/// `goal_done {summary}` SHALL append `goal.done` with the summary and end the loop. It SHALL be
/// the only thing that ends a loop early. An empty summary SHALL be an argument error.
#[tokio::test(flavor = "multi_thread")]
async fn the_summary_becomes_the_reported_result() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::goal_done_with_a_summary(&mut world);
    crate::goal_mode::the_goal_is_done(&mut world);
}

/// A blocker is a result
///
/// Requirement: Completion signal
/// `goal_done {summary}` SHALL append `goal.done` with the summary and end the loop. It SHALL be
/// the only thing that ends a loop early. An empty summary SHALL be an argument error.
#[tokio::test(flavor = "multi_thread")]
async fn a_blocker_is_a_result() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::goal_done_with_a_blocker(&mut world);
    crate::goal_mode::the_blocker_is_the_summary(&mut world);
}

/// An empty summary is refused
///
/// Requirement: Completion signal
/// `goal_done {summary}` SHALL append `goal.done` with the summary and end the loop. It SHALL be
/// the only thing that ends a loop early. An empty summary SHALL be an argument error.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_summary_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::goal_done_with_no_summary(&mut world).await;
    crate::goal_mode::the_empty_summary_is_refused(&mut world);
}

/// A user stop is recorded as such
///
/// Requirement: Stopping a goal
/// `goal.stop` SHALL close the loop and append `goal.stopped` with the reason, so the log says who
/// ended it. `goal.status` SHALL report the text, the nudges spent, the cap and the result.
#[tokio::test(flavor = "multi_thread")]
async fn a_user_stop_is_recorded_as_such() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::goal_stop(&mut world);
    crate::goal_mode::the_goal_is_stopped(&mut world);
}

/// Status reports the whole loop
///
/// Requirement: Stopping a goal
/// `goal.stop` SHALL close the loop and append `goal.stopped` with the reason, so the log says who
/// ended it. `goal.status` SHALL report the text, the nudges spent, the cap and the result.
#[tokio::test(flavor = "multi_thread")]
async fn status_reports_the_whole_loop() {
    let mut world = crate::world::Spec::default();
    crate::goal_mode::status_of_an_open_goal(&mut world);
    crate::goal_mode::the_status_carries_the_goal(&mut world);
}
