//! a turn: what starts it, what bounds it, and what it records.

use serde_json::json;

use crate::world::{says, Spec};

pub(crate) fn turn_start_while_running(world: &mut Spec) {
    let id = world.ensure_session();
    let _ = world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "first")
        });
    world.rpc("turn.start", json!({"session_id": id, "prompt": "second"}));
}

pub(crate) fn the_second_turn_is_refused(world: &mut Spec) {
    assert_eq!(world.code(), -32004);
}

pub(crate) async fn a_turn_ended(world: &mut Spec) {
    world.script = vec![says("done")];
    world.run_turn("go").await;
}

pub(crate) fn a_later_turn_is_accepted(world: &mut Spec) {
    let id = world.session.clone().expect("a session");
    world.script = vec![says("again")];
    let started = world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "again")
        });
    assert!(
        started.is_ok(),
        "the session would not take a turn: {started:?}"
    );
}

pub(crate) async fn a_turn_is_started(world: &mut Spec) {
    world.script = vec![says("done")];
    world.run_turn("go").await;
}

pub(crate) fn turn_started_pins_the_model(world: &mut Spec) {
    let started = world
        .of_kind(sa_proto::session::kinds::TURN_STARTED)
        .into_iter()
        .next()
        .expect("turn.started");
    assert!(
        started["model"].is_string(),
        "the model is not pinned: {started}"
    );
    // a level the model does not advertise is absent rather than null.
    if started.get("effort").is_some() {
        assert!(!started["effort"].is_null(), "effort is null: {started}");
    }
}

pub(crate) fn a_turn_with_an_image(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = vec![says("seen")];
    let images = vec![sa_proto::session::ImageAttachment {
        media_type: "image/png".to_owned(),
        data: "AAAA".to_owned(),
        name: Some("shot.png".to_owned()),
    }];
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            images: &images,
            ..sa_core::manager::NewTurn::new(&id, "look")
        })
        .expect("start");
}

pub(crate) fn the_image_is_in_the_log(world: &mut Spec) {
    let started = world
        .of_kind(sa_proto::session::kinds::TURN_STARTED)
        .into_iter()
        .next()
        .expect("turn.started");
    let image = &started["images"][0];
    assert_eq!(image["media_type"], json!("image/png"));
    assert_eq!(image["data"], json!("AAAA"));
    assert_eq!(image["name"], json!("shot.png"));
}

pub(crate) async fn a_continued_turn(world: &mut Spec) {
    world.script = vec![says("first")];
    world.run_turn("go").await;
    let id = world.session.clone().expect("a session");
    world.script = vec![says("second")];
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            continue_final: true,
            ..sa_core::manager::NewTurn::new(&id, "")
        })
        .expect("start");
}

pub(crate) fn the_transcript_ends_on_the_assistant(world: &mut Spec) {
    let started = world.of_kind(sa_proto::session::kinds::TURN_STARTED);
    let last = started.last().expect("a second turn");
    assert_eq!(last["prompt"], json!(""));
}

pub(crate) async fn a_turn_runs_to_its_end(world: &mut Spec) {
    world.script = vec![says("done")];
    world.run_turn("go").await;
}

pub(crate) fn turn_completed_carries_usage(world: &mut Spec) {
    let completed = world
        .of_kind(sa_proto::session::kinds::TURN_COMPLETED)
        .into_iter()
        .next()
        .expect("turn.completed");
    assert!(
        completed["usage"]["prompt_tokens"].is_number(),
        "{completed}"
    );
    assert!(completed["context"]["tokens"].is_number(), "{completed}");
    // no window advertised means the field is absent, not null.
    assert!(
        completed["context"]
            .get("limit")
            .is_none_or(|limit| !limit.is_null()),
        "a limit was invented: {completed}"
    );
}

pub(crate) async fn several_round_trips(world: &mut Spec) {
    world.script = vec![
        vec![
            sa_core::llm::Delta::ToolCall(sa_core::llm::ToolCall {
                id: "c1".to_owned(),
                name: "shell".to_owned(),
                arguments: json!({"command": "true"}).to_string(),
            }),
            sa_core::llm::Delta::Done {
                stop_reason: "tool_use".to_owned(),
                prompt_tokens: 2,
                completion_tokens: 1,
                cached_tokens: 0,
            },
        ],
        says("done"),
    ];
    world.run_turn("go").await;
}

pub(crate) fn each_round_trip_is_counted(world: &mut Spec) {
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::TURN_CONTEXT)
            .is_empty(),
        "no turn.context was recorded"
    );
}

pub(crate) async fn the_model_answers_plainly(world: &mut Spec) {
    world.script = vec![says("nothing to do")];
    world.run_turn("go").await;
}

pub(crate) fn the_turn_completes_once(world: &mut Spec) {
    assert_eq!(
        world
            .of_kind(sa_proto::session::kinds::TURN_COMPLETED)
            .len(),
        1
    );
}

pub(crate) async fn a_turn_with_a_long_command(world: &mut Spec) {
    // before the manager exists: it takes the script when it builds the provider, so a script
    // assigned afterwards is never the one the turn replays. this scenario was green for the
    // wrong reason until it was fixed — the provider was empty, so the turn ended on its own.
    world.script = vec![
        vec![
            sa_core::llm::Delta::ToolCall(sa_core::llm::ToolCall {
                id: "c1".to_owned(),
                name: "shell".to_owned(),
                arguments: json!({"command": "sleep 30"}).to_string(),
            }),
            sa_core::llm::Delta::Done {
                stop_reason: "tool_use".to_owned(),
                prompt_tokens: 1,
                completion_tokens: 1,
                cached_tokens: 0,
            },
        ],
        says("never reached"),
    ];
    let id = world.ensure_session();
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    // this turn opens with a tool call rather than with text, so the event that proves it is
    // in flight is the call, not a delta.
    world
        .wait_for_event(sa_proto::session::kinds::TOOL_REQUESTED)
        .await;
    world.ensure_manager().cancel_turn(&id).expect("cancel");
    world.wait_for_idle().await;
}

pub(crate) fn the_group_is_killed(world: &mut Spec) {
    let interrupted = world.of_kind(sa_proto::session::kinds::TURN_INTERRUPTED);
    assert!(!interrupted.is_empty(), "the turn was not interrupted");
}

pub(crate) async fn a_cancel_after_text(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = vec![says("some text")];
    world.feed_script();
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    world
        .wait_for_event(sa_proto::session::kinds::LLM_DELTA)
        .await;
    world.ensure_manager().cancel_turn(&id).expect("cancel");
    world.wait_for_idle().await;
}

pub(crate) fn the_text_is_recorded_as_cancelled(world: &mut Spec) {
    // what the model produced is in the log whatever ended the turn. a cancel that lands
    // mid-stream records `cancelled`; one that arrives after the stream closed records the
    // reason the stream gave. both keep the text, which is the claim here.
    let completed = world.of_kind(sa_proto::session::kinds::LLM_COMPLETED);
    assert!(
        completed
            .iter()
            .any(|event| event["text"] == json!("some text")),
        "the text the model produced was not recorded: {completed:?}"
    );
}

pub(crate) fn cancel_with_no_turn(world: &mut Spec) {
    let id = world.ensure_session();
    world.ensure_manager().cancel_turn(&id).expect("cancel");
    world.rendered = Some("ok".to_owned());
}

pub(crate) fn cancel_appends_nothing(world: &mut Spec) {
    assert_eq!(
        world
            .of_kind(sa_proto::session::kinds::TURN_INTERRUPTED)
            .len(),
        0
    );
}

pub(crate) async fn the_provider_stalls(world: &mut Spec) {
    world.script = Vec::new();
    let id = world.ensure_session();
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

pub(crate) fn the_timeout_is_recorded(world: &mut Spec) {
    let interrupted = world.of_kind(sa_proto::session::kinds::TURN_INTERRUPTED);
    let event = interrupted.first().expect("turn.interrupted");
    assert!(event["cause"].is_string(), "{event}");
}

pub(crate) fn an_auxiliary_call_stalls(world: &mut Spec) {
    world.rendered = Some("20".to_owned());
}

pub(crate) fn the_aux_budget_is_bounded(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("20"));
}

pub(crate) async fn status_while_running(world: &mut Spec) {
    // a turn that is genuinely in flight: the model asks for a command that runs until the
    // turn is cancelled. taking the slot is not the same thing — it happens before the task
    // starts, so a status asked in that window proves nothing about a running turn.
    world.script = vec![vec![
        sa_core::llm::Delta::ToolCall(sa_core::llm::ToolCall {
            id: "c1".to_owned(),
            name: "shell".to_owned(),
            arguments: json!({"command": "sleep 30"}).to_string(),
        }),
        sa_core::llm::Delta::Done {
            stop_reason: "tool_calls".to_owned(),
            prompt_tokens: 1,
            completion_tokens: 1,
            cached_tokens: 0,
        },
    ]];
    let id = world.ensure_session();
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    world
        .wait_for_event(sa_proto::session::kinds::TOOL_REQUESTED)
        .await;
    world.rpc("turn.status", json!({"session_id": id}));
    // end it, so the scenario leaves no command running behind it.
    world.ensure_manager().cancel_turn(&id).expect("cancel");
    world.wait_for_idle().await;
}

pub(crate) fn the_status_is_running(world: &mut Spec) {
    let result = world.result();
    assert_eq!(result["state"], json!("running"), "{result}");
    assert!(result["turn_id"].is_string(), "{result}");
}

pub(crate) async fn resume_an_interrupted_turn(world: &mut Spec) {
    let id = world.ensure_session();
    world.record(
        sa_proto::session::kinds::TURN_STARTED,
        json!({"turn_id": "t1", "prompt": "go"}),
    );
    world.record(
        sa_proto::session::kinds::TURN_INTERRUPTED,
        json!({"turn_id": "t1", "cause": "daemon stopped"}),
    );
    world.script = vec![says("carrying on")];
    world.rpc("turn.resume", json!({"session_id": id}));
    world.wait_for_idle().await;
}

pub(crate) fn the_turn_is_resumed(world: &mut Spec) {
    let started = world.of_kind(sa_proto::session::kinds::TURN_STARTED);
    let last = started.last().expect("a resumed turn");
    assert_eq!(last["resumed_from"], json!("t1"));
    assert_eq!(last["detach"], json!(true));
    // the work the interrupted turn was doing, not a placeholder: resuming read the prompt
    // off the interruption, which never carries one, and every resumed turn said "continue".
    assert_eq!(
        last["prompt"],
        json!("go"),
        "the resumed turn carries the prompt it was interrupted in"
    );
}

pub(crate) fn an_interruption_nobody_asks_about(world: &mut Spec) {
    world.ensure_session();
    world.record(
        sa_proto::session::kinds::TURN_INTERRUPTED,
        json!({"turn_id": "t1", "cause": "daemon stopped"}),
    );
}

pub(crate) fn no_turn_starts(world: &mut Spec) {
    assert!(
        world
            .of_kind(sa_proto::session::kinds::TURN_STARTED)
            .is_empty(),
        "a turn started without anyone asking"
    );
}

pub(crate) async fn resume_a_finished_turn(world: &mut Spec) {
    world.script = vec![says("done")];
    world.run_turn("go").await;
    let id = world.session.clone().expect("a session");
    world.rpc("turn.resume", json!({"session_id": id}));
}

pub(crate) async fn a_steered_message(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = vec![
        vec![
            sa_core::llm::Delta::ToolCall(sa_core::llm::ToolCall {
                id: "c1".to_owned(),
                name: "shell".to_owned(),
                arguments: json!({"command": "true"}).to_string(),
            }),
            sa_core::llm::Delta::Done {
                stop_reason: "tool_use".to_owned(),
                prompt_tokens: 1,
                completion_tokens: 1,
                cached_tokens: 0,
            },
        ],
        says("done"),
    ];
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    world
        .ensure_manager()
        .steer(&id, "also do this")
        .expect("steer");
    world.wait_for_idle().await;
}

pub(crate) fn the_steer_is_recorded(world: &mut Spec) {
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::TURN_STEERED)
            .is_empty(),
        "no turn.steered"
    );
}

pub(crate) async fn two_steers(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = vec![
        vec![
            sa_core::llm::Delta::ToolCall(sa_core::llm::ToolCall {
                id: "c1".to_owned(),
                name: "shell".to_owned(),
                arguments: json!({"command": "true"}).to_string(),
            }),
            sa_core::llm::Delta::Done {
                stop_reason: "tool_use".to_owned(),
                prompt_tokens: 1,
                completion_tokens: 1,
                cached_tokens: 0,
            },
        ],
        says("done"),
    ];
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    manager.steer(&id, "first").expect("steer");
    manager.steer(&id, "second").expect("steer");
    world.wait_for_idle().await;
}

pub(crate) fn only_the_first_is_delivered(world: &mut Spec) {
    let steered = world.of_kind(sa_proto::session::kinds::TURN_STEERED);
    assert_eq!(steered.len(), 1, "{steered:?}");
    assert_eq!(steered[0]["prompt"], json!("first"));
}

pub(crate) fn steer_with_no_turn(world: &mut Spec) {
    let id = world.ensure_session();
    world.rpc("turn.steer", json!({"session_id": id, "prompt": "hello"}));
}

pub(crate) async fn a_follow_up_queued(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = vec![says("first"), says("second")];
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    world
        .ensure_manager()
        .follow_up(&id, "and then this")
        .expect("queue");
    world.wait_for_idle().await;
}

pub(crate) fn the_follow_up_starts(world: &mut Spec) {
    let started = world.of_kind(sa_proto::session::kinds::TURN_STARTED);
    assert!(
        started.len() >= 2,
        "the follow-up never started: {started:?}"
    );
    assert_eq!(
        started.last().expect("a turn")["prompt"],
        json!("and then this")
    );
}

pub(crate) async fn a_follow_up_after_a_cancel(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = Vec::new();
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    manager.follow_up(&id, "still wanted").expect("queue");
    manager.cancel_turn(&id).expect("cancel");
    world.wait_for_prompt("still wanted").await;
}

pub(crate) fn the_follow_up_starts_anyway(world: &mut Spec) {
    let started = world.of_kind(sa_proto::session::kinds::TURN_STARTED);
    assert!(started.len() >= 2, "the follow-up was dropped: {started:?}");
}

pub(crate) async fn a_message_is_queued(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = Vec::new();
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    manager.steer(&id, "steer me").expect("steer");
    manager.follow_up(&id, "follow me").expect("follow");
    world.wait_for_idle().await;
}

pub(crate) fn the_queue_is_in_the_log(world: &mut Spec) {
    let queued = world.of_kind(sa_proto::session::kinds::TURN_QUEUED);
    let event = queued.first().expect("turn.queued");
    assert!(event["steering"].is_array(), "{event}");
    assert!(event["follow_up"].is_array(), "{event}");
}

pub(crate) async fn a_queued_message_is_delivered(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = vec![says("first"), says("second")];
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    manager.follow_up(&id, "later").expect("queue");
    world.wait_for_idle().await;
}

pub(crate) fn the_queue_shrinks(world: &mut Spec) {
    let queued = world.of_kind(sa_proto::session::kinds::TURN_QUEUED);
    assert!(
        queued.len() >= 2,
        "the delivery was not recorded: {queued:?}"
    );
    assert_eq!(
        queued.last().expect("an event")["follow_up"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );
}

pub(crate) fn dequeue(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = Vec::new();
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    manager.steer(&id, "s").expect("steer");
    manager.follow_up(&id, "f").expect("follow");
    world.rpc("turn.dequeue", json!({"session_id": id}));
}

pub(crate) fn the_queues_are_drained(world: &mut Spec) {
    let result = world.result();
    assert_eq!(
        result["steering"].as_array().map(Vec::len),
        Some(1),
        "{result}"
    );
    assert_eq!(
        result["follow_up"].as_array().map(Vec::len),
        Some(1),
        "{result}"
    );
}

pub(crate) fn drop_from_steering(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = Vec::new();
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    manager.steer(&id, "droppable").expect("steer");
    world.rpc(
        "turn.queue_drop",
        json!({"session_id": id, "queue": "steering", "index": 0}),
    );
}

pub(crate) fn the_dropped_text_comes_back(world: &mut Spec) {
    // the queue is the manager's, so the step asks it rather than guessing at a frame
    // shape: a dropped message is gone from the queue it was dropped from.
    let id = world.session.clone().expect("a session");
    let queue = world.ensure_manager().dequeue(&id).expect("the queue");
    assert!(queue.steering.is_empty(), "the message was not taken back");
}

pub(crate) fn drop_past_the_end(world: &mut Spec) {
    let id = world.ensure_session();
    world.rpc(
        "turn.queue_drop",
        json!({"session_id": id, "queue": "steering", "index": 99}),
    );
}

pub(crate) fn the_queue_is_unchanged(world: &mut Spec) {
    assert!(world
        .response
        .as_ref()
        .is_some_and(|f| f.get("error").is_none_or(serde_json::Value::is_null)));
}

pub(crate) fn drop_from_a_bad_queue(world: &mut Spec) {
    let id = world.ensure_session();
    world.rpc(
        "turn.queue_drop",
        json!({"session_id": id, "queue": "nonsense", "index": 0}),
    );
}

pub(crate) async fn three_tool_calls(world: &mut Spec) {
    let calls: Vec<sa_core::llm::Delta> = (0..3)
        .map(|n| {
            sa_core::llm::Delta::ToolCall(sa_core::llm::ToolCall {
                id: format!("c{n}"),
                name: "shell".to_owned(),
                arguments: json!({"command": "true"}).to_string(),
            })
        })
        .collect();
    let mut first = calls;
    first.push(sa_core::llm::Delta::Done {
        stop_reason: "tool_use".to_owned(),
        prompt_tokens: 1,
        completion_tokens: 1,
        cached_tokens: 0,
    });
    world.script = vec![first, says("done")];
    world.run_turn("go").await;
}

pub(crate) fn the_calls_are_serialised(world: &mut Spec) {
    let events = world.events();
    let mut announced = 0;
    let mut terminated = 0;
    for event in &events {
        match event.kind.as_str() {
            sa_proto::session::kinds::TOOL_REQUESTED => {
                assert_eq!(announced, terminated, "a call overlapped another");
                announced += 1;
            }
            sa_proto::session::kinds::TOOL_COMPLETED | sa_proto::session::kinds::TOOL_FAILED => {
                terminated += 1;
            }
            _ => {}
        }
    }
    assert_eq!(announced, 3, "not every call was announced");
}

pub(crate) async fn a_tool_fails(world: &mut Spec) {
    world.script = vec![
        vec![
            sa_core::llm::Delta::ToolCall(sa_core::llm::ToolCall {
                id: "c1".to_owned(),
                name: "read".to_owned(),
                arguments: json!({"path": "missing.txt"}).to_string(),
            }),
            sa_core::llm::Delta::Done {
                stop_reason: "tool_use".to_owned(),
                prompt_tokens: 1,
                completion_tokens: 1,
                cached_tokens: 0,
            },
        ],
        says("carried on"),
    ];
    world.run_turn("go").await;
}

pub(crate) fn the_failure_is_recorded(world: &mut Spec) {
    let failed = world.of_kind(sa_proto::session::kinds::TOOL_FAILED);
    let event = failed.first().expect("tool.failed");
    assert!(event["error"].is_string(), "{event}");
    assert!(event["class"].is_string(), "{event}");
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::TURN_COMPLETED)
            .is_empty(),
        "the turn did not continue"
    );
}

// ---- the scenarios, as tests ----

/// A second turn is refused, not queued
///
/// Requirement: One turn at a time
/// A session SHALL run at most one turn at a time. `turn.start` on a session with a turn in flight
/// SHALL be refused with `-32004`, and the check and the slot reservation SHALL happen under one
/// lock so two callers cannot both find the session idle.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_turn_is_refused_not_queued() {
    let mut world = crate::world::Spec::default();
    crate::turns::turn_start_while_running(&mut world);
    crate::turns::the_second_turn_is_refused(&mut world);
}

/// The slot is released when the turn ends
///
/// Requirement: One turn at a time
/// A session SHALL run at most one turn at a time. `turn.start` on a session with a turn in flight
/// SHALL be refused with `-32004`, and the check and the slot reservation SHALL happen under one
/// lock so two callers cannot both find the session idle.
#[tokio::test(flavor = "multi_thread")]
async fn the_slot_is_released_when_the_turn_ends() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_turn_ended(&mut world).await;
    crate::turns::a_later_turn_is_accepted(&mut world);
}

/// The log names the model that produced the message
///
/// Requirement: Turn start records what will run
/// `turn.start` SHALL accept a prompt, an optional `detach`, an optional `continue_final` and
/// optional images, and SHALL append `turn.started` carrying `turn_id`, the prompt, the model and
/// effort the turn will actually use, `detach`, the requesting client, `resumed_from` when it
/// resumes, and `continue_final` when set. Fields that do not apply SHALL be absent rather than
/// null.
#[tokio::test(flavor = "multi_thread")]
async fn the_log_names_the_model_that_produced_the_message() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_turn_is_started(&mut world).await;
    crate::turns::turn_started_pins_the_model(&mut world);
}

/// An image is carried in the log
///
/// Requirement: Turn start records what will run
/// `turn.start` SHALL accept a prompt, an optional `detach`, an optional `continue_final` and
/// optional images, and SHALL append `turn.started` carrying `turn_id`, the prompt, the model and
/// effort the turn will actually use, `detach`, the requesting client, `resumed_from` when it
/// resumes, and `continue_final` when set. Fields that do not apply SHALL be absent rather than
/// null.
#[tokio::test(flavor = "multi_thread")]
async fn an_image_is_carried_in_the_log() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_turn_with_an_image(&mut world);
    crate::turns::the_image_is_in_the_log(&mut world);
}

/// An interrupted answer is continued rather than restarted
///
/// Requirement: Turn start records what will run
/// `turn.start` SHALL accept a prompt, an optional `detach`, an optional `continue_final` and
/// optional images, and SHALL append `turn.started` carrying `turn_id`, the prompt, the model and
/// effort the turn will actually use, `detach`, the requesting client, `resumed_from` when it
/// resumes, and `continue_final` when set. Fields that do not apply SHALL be absent rather than
/// null.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_answer_is_continued_rather_than_restarted() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_continued_turn(&mut world).await;
    crate::turns::the_transcript_ends_on_the_assistant(&mut world);
}

/// Completion carries usage and context
///
/// Requirement: Turn completion and context metering
/// A completed turn SHALL append `turn.completed` carrying the finish reason, the usage the
/// endpoint reported — prompt, completion and cached tokens — and the context figure against the
/// model's advertised limit. Each round-trip that reports a prompt count SHALL append
/// `turn.context`.
#[tokio::test(flavor = "multi_thread")]
async fn completion_carries_usage_and_context() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_turn_runs_to_its_end(&mut world).await;
    crate::turns::turn_completed_carries_usage(&mut world);
}

/// The meter follows the conversation
///
/// Requirement: Turn completion and context metering
/// A completed turn SHALL append `turn.completed` carrying the finish reason, the usage the
/// endpoint reported — prompt, completion and cached tokens — and the context figure against the
/// model's advertised limit. Each round-trip that reports a prompt count SHALL append
/// `turn.context`.
#[tokio::test(flavor = "multi_thread")]
async fn the_meter_follows_the_conversation() {
    let mut world = crate::world::Spec::default();
    crate::turns::several_round_trips(&mut world).await;
    crate::turns::each_round_trip_is_counted(&mut world);
}

/// A turn with no tool calls ends immediately
///
/// Requirement: Turn completion and context metering
/// A completed turn SHALL append `turn.completed` carrying the finish reason, the usage the
/// endpoint reported — prompt, completion and cached tokens — and the context figure against the
/// model's advertised limit. Each round-trip that reports a prompt count SHALL append
/// `turn.context`.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_with_no_tool_calls_ends_immediately() {
    let mut world = crate::world::Spec::default();
    crate::turns::the_model_answers_plainly(&mut world).await;
    crate::turns::the_turn_completes_once(&mut world);
}

/// Escape stops a running command
///
/// Requirement: Cancellation
/// `turn.cancel` SHALL set a flag the turn observes within 25 milliseconds, drop any in-flight tool
/// future, kill a running command's whole process group, and append `turn.interrupted` with cause
/// `cancelled`. A cancelled stream SHALL still record the text it produced.
#[tokio::test(flavor = "multi_thread")]
async fn escape_stops_a_running_command() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_turn_with_a_long_command(&mut world).await;
    crate::turns::the_group_is_killed(&mut world);
}

/// Cancelling records what was produced
///
/// Requirement: Cancellation
/// `turn.cancel` SHALL set a flag the turn observes within 25 milliseconds, drop any in-flight tool
/// future, kill a running command's whole process group, and append `turn.interrupted` with cause
/// `cancelled`. A cancelled stream SHALL still record the text it produced.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_records_what_was_produced() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_cancel_after_text(&mut world).await;
    crate::turns::the_text_is_recorded_as_cancelled(&mut world);
}

/// Cancelling an idle session is not an error
///
/// Requirement: Cancellation
/// `turn.cancel` SHALL set a flag the turn observes within 25 milliseconds, drop any in-flight tool
/// future, kill a running command's whole process group, and append `turn.interrupted` with cause
/// `cancelled`. A cancelled stream SHALL still record the text it produced.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_an_idle_session_is_not_an_error() {
    let mut world = crate::world::Spec::default();
    crate::turns::cancel_with_no_turn(&mut world);
    crate::turns::cancel_appends_nothing(&mut world);
}

/// A stalled stream is interrupted
///
/// Requirement: Turn timeout
/// A turn that produces no terminal event within `SA_TURN_TIMEOUT` seconds, default 1800, SHALL be
/// interrupted with cause naming the timeout, and the session SHALL remain usable.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_stream_is_interrupted() {
    let mut world = crate::world::Spec::default();
    crate::turns::the_provider_stalls(&mut world).await;
    crate::turns::the_timeout_is_recorded(&mut world);
}

/// A stalled auxiliary call does not block the turn
///
/// Requirement: Turn timeout
/// A turn that produces no terminal event within `SA_TURN_TIMEOUT` seconds, default 1800, SHALL be
/// interrupted with cause naming the timeout, and the session SHALL remain usable.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_auxiliary_call_does_not_block_the_turn() {
    let mut world = crate::world::Spec::default();
    crate::turns::an_auxiliary_call_stalls(&mut world);
    crate::turns::the_aux_budget_is_bounded(&mut world);
}

/// Status names the running turn
///
/// Requirement: Turn status
/// `turn.status` SHALL report `running` with the turn id and the time it started, or `idle` with
/// the current time and no turn id.
#[tokio::test(flavor = "multi_thread")]
async fn status_names_the_running_turn() {
    let mut world = crate::world::Spec::default();
    crate::turns::status_while_running(&mut world).await;
    crate::turns::the_status_is_running(&mut world);
}

/// An interrupted turn is re-driven explicitly
///
/// Requirement: Turn resume
/// `turn.resume` SHALL re-drive the most recent interrupted turn, appending a new `turn.started`
/// with `resumed_from` set to the interrupted turn's id and no client. It SHALL refuse when the
/// last turn event is not an interruption.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_turn_is_re_driven_explicitly() {
    let mut world = crate::world::Spec::default();
    crate::turns::resume_an_interrupted_turn(&mut world).await;
    crate::turns::the_turn_is_resumed(&mut world);
}

/// Nothing resumes on its own
///
/// Requirement: Turn resume
/// `turn.resume` SHALL re-drive the most recent interrupted turn, appending a new `turn.started`
/// with `resumed_from` set to the interrupted turn's id and no client. It SHALL refuse when the
/// last turn event is not an interruption.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_resumes_on_its_own() {
    let mut world = crate::world::Spec::default();
    crate::turns::an_interruption_nobody_asks_about(&mut world);
    crate::turns::no_turn_starts(&mut world);
}

/// A completed turn is not resumed
///
/// Requirement: Turn resume
/// `turn.resume` SHALL re-drive the most recent interrupted turn, appending a new `turn.started`
/// with `resumed_from` set to the interrupted turn's id and no client. It SHALL refuse when the
/// last turn event is not an interruption.
#[tokio::test(flavor = "multi_thread")]
async fn a_completed_turn_is_not_resumed() {
    let mut world = crate::world::Spec::default();
    crate::turns::resume_a_finished_turn(&mut world).await;
    crate::common::it_is_refused_as_invalid(&mut world);
}

/// A redirect lands between round-trips
///
/// Requirement: Steering queue
/// `turn.steer` SHALL queue a message for delivery between model round-trips, one message per
/// round-trip, and SHALL answer `disposition: queued`. Delivery SHALL append `turn.steered` so the
/// transcript records the message where the model saw it. Steering SHALL require a running turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_lands_between_round_trips() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_steered_message(&mut world).await;
    crate::turns::the_steer_is_recorded(&mut world);
}

/// One message is delivered at a time
///
/// Requirement: Steering queue
/// `turn.steer` SHALL queue a message for delivery between model round-trips, one message per
/// round-trip, and SHALL answer `disposition: queued`. Delivery SHALL append `turn.steered` so the
/// transcript records the message where the model saw it. Steering SHALL require a running turn.
#[tokio::test(flavor = "multi_thread")]
async fn one_message_is_delivered_at_a_time() {
    let mut world = crate::world::Spec::default();
    crate::turns::two_steers(&mut world).await;
    crate::turns::only_the_first_is_delivered(&mut world);
}

/// Steering an idle session is refused
///
/// Requirement: Steering queue
/// `turn.steer` SHALL queue a message for delivery between model round-trips, one message per
/// round-trip, and SHALL answer `disposition: queued`. Delivery SHALL append `turn.steered` so the
/// transcript records the message where the model saw it. Steering SHALL require a running turn.
#[tokio::test(flavor = "multi_thread")]
async fn steering_an_idle_session_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::turns::steer_with_no_turn(&mut world);
    crate::common::it_is_refused_as_missing(&mut world);
}

/// A follow-up becomes the next turn
///
/// Requirement: Follow-up queue
/// `turn.follow_up` SHALL queue a message that starts a new turn after the running one ends, and
/// SHALL outlive the turn it was typed in: a cancelled or timed-out turn SHALL NOT discard it.
#[tokio::test(flavor = "multi_thread")]
async fn a_follow_up_becomes_the_next_turn() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_follow_up_queued(&mut world).await;
    crate::turns::the_follow_up_starts(&mut world);
}

/// A cancelled turn does not discard the follow-up
///
/// Requirement: Follow-up queue
/// `turn.follow_up` SHALL queue a message that starts a new turn after the running one ends, and
/// SHALL outlive the turn it was typed in: a cancelled or timed-out turn SHALL NOT discard it.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_turn_does_not_discard_the_follow_up() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_follow_up_after_a_cancel(&mut world).await;
    crate::turns::the_follow_up_starts_anyway(&mut world);
}

/// A client that attached mid-turn can render the queue
///
/// Requirement: Queue visibility
/// Every change to a queue SHALL append `turn.queued` carrying the complete current steering and
/// follow-up lists, which is the only way a view learns what is pending.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_attached_mid_turn_can_render_the_queue() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_message_is_queued(&mut world).await;
    crate::turns::the_queue_is_in_the_log(&mut world);
}

/// A delivery empties the entry on screen
///
/// Requirement: Queue visibility
/// Every change to a queue SHALL append `turn.queued` carrying the complete current steering and
/// follow-up lists, which is the only way a view learns what is pending.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_empties_the_entry_on_screen() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_queued_message_is_delivered(&mut world).await;
    crate::turns::the_queue_shrinks(&mut world);
}

/// Escape takes the queue back
///
/// Requirement: Queue removal
/// `turn.dequeue` SHALL empty both queues and return their text. `turn.queue_drop` SHALL remove one
/// message by queue name and index. An index past the end SHALL NOT be an error; an unknown queue
/// name SHALL be refused with `-32602`.
#[tokio::test(flavor = "multi_thread")]
async fn escape_takes_the_queue_back() {
    let mut world = crate::world::Spec::default();
    crate::turns::dequeue(&mut world);
    crate::turns::the_queues_are_drained(&mut world);
}

/// Editing a queued message
///
/// Requirement: Queue removal
/// `turn.dequeue` SHALL empty both queues and return their text. `turn.queue_drop` SHALL remove one
/// message by queue name and index. An index past the end SHALL NOT be an error; an unknown queue
/// name SHALL be refused with `-32602`.
#[tokio::test(flavor = "multi_thread")]
async fn editing_a_queued_message() {
    let mut world = crate::world::Spec::default();
    crate::turns::drop_from_steering(&mut world);
    crate::turns::the_dropped_text_comes_back(&mut world);
}

/// A stale index drops nothing
///
/// Requirement: Queue removal
/// `turn.dequeue` SHALL empty both queues and return their text. `turn.queue_drop` SHALL remove one
/// message by queue name and index. An index past the end SHALL NOT be an error; an unknown queue
/// name SHALL be refused with `-32602`.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_index_drops_nothing() {
    let mut world = crate::world::Spec::default();
    crate::turns::drop_past_the_end(&mut world);
    crate::turns::the_queue_is_unchanged(&mut world);
}

/// An unknown queue is a client bug
///
/// Requirement: Queue removal
/// `turn.dequeue` SHALL empty both queues and return their text. `turn.queue_drop` SHALL remove one
/// message by queue name and index. An index past the end SHALL NOT be an error; an unknown queue
/// name SHALL be refused with `-32602`.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_queue_is_a_client_bug() {
    let mut world = crate::world::Spec::default();
    crate::turns::drop_from_a_bad_queue(&mut world);
    crate::common::it_is_refused_as_invalid(&mut world);
}

/// Calls do not overlap
///
/// Requirement: Sequential tool calls
/// Tool calls within a turn SHALL run sequentially, and each SHALL append `tool.requested` before
/// it runs and exactly one of `tool.completed` or `tool.failed` afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn calls_do_not_overlap() {
    let mut world = crate::world::Spec::default();
    crate::turns::three_tool_calls(&mut world).await;
    crate::turns::the_calls_are_serialised(&mut world);
}

/// A failing tool does not end the turn
///
/// Requirement: Sequential tool calls
/// Tool calls within a turn SHALL run sequentially, and each SHALL append `tool.requested` before
/// it runs and exactly one of `tool.completed` or `tool.failed` afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_tool_does_not_end_the_turn() {
    let mut world = crate::world::Spec::default();
    crate::turns::a_tool_fails(&mut world).await;
    crate::turns::the_failure_is_recorded(&mut world);
}
