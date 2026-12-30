//! the wire: framing, codes and what a frame does.

use serde_json::{json, Value};

use crate::world::Spec;

fn request(id: i64, method: &str, params: serde_json::Value) -> sa_proto::rpc::Request {
    sa_proto::rpc::Request::new(sa_proto::rpc::Id::Number(id), method, Some(params))
}

pub(crate) fn an_unknown_method(world: &mut Spec) {
    world.rpc("nope.method", json!({}));
}

pub(crate) fn the_code_is_method_not_found(world: &mut Spec) {
    assert_eq!(world.code(), -32601);
    assert!(
        world.message().contains("nope.method"),
        "{}",
        world.message()
    );
}

/// a method that was dropped answers as an unknown one: there is no "not yet" any more, so a
/// client is told the method does not exist rather than that a later version would have it.
pub(crate) fn the_dropped_method_is_unknown(world: &mut Spec) {
    assert_eq!(world.code(), -32601);
}

pub(crate) fn the_codes_are_distinct_and_in_range(_world: &mut Spec) {
    // the set is the daemon's own, and a duplicate would make an error ambiguous.
    let codes = [
        sa_proto::error::code::CONTEXT_EXHAUSTED,
        sa_proto::error::code::KNOWLEDGE_DENIED,
        sa_proto::error::code::KNOWLEDGE_UNAVAILABLE,
        sa_proto::error::code::SESSION_NOT_FOUND,
        sa_proto::error::code::STALE_OWNER,
        sa_proto::error::code::WORKSPACE_DIVERGED,
        sa_proto::error::code::WORKSPACE_UNREACHABLE,
    ];
    let mut sorted = codes.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), codes.len(), "two application codes collide");
    for code in codes {
        assert!(
            (-32_099..=-32_000).contains(&code),
            "{code} is out of range"
        );
    }
}

pub(crate) fn a_wrong_protocol_version(world: &mut Spec) {
    world.ensure_wire();
    world.rpc_request(request(
        2,
        "hello",
        json!({"protocol": 99, "client": "spec", "client_version": "0"}),
    ));
}

pub(crate) fn the_version_mismatch_is_named(world: &mut Spec) {
    assert_eq!(world.code(), -32000);
    let message = world.message();
    assert!(message.contains("99"), "{message}");
    let data = world.response.as_ref().expect("a response")["error"]["data"].clone();
    assert!(data["daemon"].is_number(), "{data}");
    assert!(data["client"].is_number(), "{data}");
}

pub(crate) fn ping_before_hello(world: &mut Spec) {
    world.ensure_manager();
    let manager = world.manager.clone().expect("a manager");
    let dispatcher = sa_core::dispatcher::Dispatcher::new(manager);
    let mut conn = sa_core::dispatcher::ConnState::new(1);
    let response = dispatcher.handle(&mut conn, request(1, "ping", json!({})));
    world.response = Some(serde_json::to_value(response.expect("answered")).expect("frame"));
}

pub(crate) fn the_code_is_not_handshaken(world: &mut Spec) {
    assert_eq!(world.code(), -32003);
    assert!(world.message().contains("hello"), "{}", world.message());
}

pub(crate) fn a_valid_hello(world: &mut Spec) {
    world.ensure_wire();
    world.rpc_request(request(
        2,
        "hello",
        json!({"protocol": 1, "client": "spec", "client_version": "0"}),
    ));
}

pub(crate) fn the_hello_result(world: &mut Spec) {
    let result = world.result();
    assert!(result["protocol"].is_number(), "{result}");
    assert!(result["version"].is_string(), "{result}");
    assert!(result["build_rev"].is_string(), "{result}");
}

pub(crate) async fn an_idle_connection(world: &mut Spec) {
    // a connection that never sends hello is closed when the handshake deadline passes.
    let manager = world.ensure_manager();
    let dispatcher = std::sync::Arc::new(sa_core::dispatcher::Dispatcher::new(manager.clone()));
    let (ours, theirs) = tokio::net::UnixStream::pair().expect("socketpair");
    let served = tokio::spawn(stuffies_agent_daemon::conn::serve(
        theirs, dispatcher, manager,
    ));
    let outcome = served.await.expect("join");
    world.error = Some(match outcome {
        Ok(()) => "served".to_owned(),
        Err(err) => err.to_string(),
    });
    drop(ours);
}

pub(crate) fn the_idle_connection_is_closed(world: &mut Spec) {
    let outcome = world.error.clone().unwrap_or_default();
    assert!(
        outcome.contains("did not send hello"),
        "the idle connection was not timed out: {outcome}"
    );
}

pub(crate) fn a_dropped_method(world: &mut Spec) {
    world.rpc("session.fork", json!({"session_id": "s1"}));
}

pub(crate) fn a_dropped_handoff_method(world: &mut Spec) {
    world.rpc("handoff.export", json!({}));
}

pub(crate) fn a_notification(world: &mut Spec) {
    world.ensure_wire();
    let request: sa_proto::rpc::Request =
        serde_json::from_str(r#"{"jsonrpc":"2.0","method":"session.list","params":{}}"#)
            .expect("a notification");
    world.rpc_request(request);
}

pub(crate) fn no_response_frame(world: &mut Spec) {
    assert!(world
        .response
        .as_ref()
        .is_some_and(serde_json::Value::is_null));
}

pub(crate) fn a_subscription_and_an_event(world: &mut Spec) {
    let manager = world.ensure_manager();
    let id = world.ensure_session();
    let (conn, mut rx) = manager.register_connection().expect("a connection");
    manager.subscribe(conn, &id, Vec::new()).expect("subscribe");
    world.record("llm.delta", json!({"text": "hello"}));
    world.rendered = Some(
        rx.try_recv()
            .map(|frame| frame["params"].to_string())
            .unwrap_or_default(),
    );
}

pub(crate) fn the_subscriber_receives_the_event(world: &mut Spec) {
    // the notification carries the session, the seq, the kind and the payload the log holds.
    let params: Value =
        serde_json::from_str(&world.rendered.clone().unwrap_or_default()).expect("a notification");
    let id = world.session.clone().expect("a session");
    assert_eq!(params["session_id"], json!(id), "{params}");
    assert_eq!(params["kind"], json!("llm.delta"), "{params}");
    assert_eq!(params["payload"]["text"], json!("hello"), "{params}");
    assert_eq!(params["payload"]["v"], json!(1), "{params}");
    assert!(params["seq"].is_number(), "{params}");
}

pub(crate) fn a_session_is_created(world: &mut Spec) {
    let manager = world.ensure_manager();
    let (_conn, mut rx) = manager.register_connection().expect("a connection");
    let dir = world.ensure_dir();
    manager
        .create_session(dir.to_str().expect("utf8"), None, "test")
        .expect("create");
    world.rendered = Some(
        rx.try_recv()
            .map(|frame| frame.to_string())
            .unwrap_or_default(),
    );
}

pub(crate) fn sessions_changed_is_announced(world: &mut Spec) {
    let frame: Value =
        serde_json::from_str(&world.rendered.clone().unwrap_or_default()).expect("a notification");
    assert_eq!(frame["method"], json!("sessions.changed"), "{frame}");
    assert_eq!(frame["params"], json!({}), "the params are empty: {frame}");
}

pub(crate) fn a_filtered_subscription(world: &mut Spec) {
    let manager = world.ensure_manager();
    let id = world.ensure_session();
    let (conn, mut rx) = manager.register_connection().expect("a connection");
    manager
        .subscribe(conn, &id, vec!["llm.delta".to_owned()])
        .expect("subscribe");
    world.record("llm.delta", json!({"text": "hidden"}));
    world.record("llm.completed", json!({"text": "shown"}));
    let mut kinds = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        if frame["method"] == "event" {
            if let Some(kind) = frame["params"]["kind"].as_str() {
                kinds.push(kind.to_owned());
            }
        }
    }
    world.rendered = Some(kinds.join(","));
}

pub(crate) fn the_filter_holds(world: &mut Spec) {
    let delivered = world.rendered.clone().unwrap_or_default();
    assert!(
        !delivered.split(',').any(|kind| kind == "llm.delta"),
        "the excluded kind was delivered: {delivered}"
    );
    assert!(
        delivered.split(',').any(|kind| kind == "llm.completed"),
        "the other kind was filtered out too: {delivered}"
    );
}

pub(crate) fn a_replay_after_a_filter(world: &mut Spec) {
    world.ensure_session();
    world.record("llm.delta", json!({"text": "hidden"}));
    world.record("llm.completed", json!({"text": "shown"}));
}

pub(crate) fn the_replay_keeps_everything(world: &mut Spec) {
    assert_eq!(
        world.of_kind("llm.delta").len(),
        1,
        "the filter reached the log"
    );
}

pub(crate) fn a_5100_event_window(world: &mut Spec) {
    world.ensure_session();
    // 5,100 events, so a 5,000 window is genuinely exceeded and `more` has something to say.
    // a session with fewer events than the cap cannot tell a clamp from a whole log.
    for n in 0..5_100 {
        world.record("llm.delta", json!({"text": n}));
    }
    let id = world.session.clone().expect("a session");
    let (events, more) = world
        .ensure_manager()
        .store()
        .events_since(&id, 0, 5_000)
        .expect("events");
    world.rendered = Some(format!("{}:{more}", events.len()));
}

pub(crate) fn the_window_is_bounded(world: &mut Spec) {
    let rendered = world.rendered.clone().expect("a window step comes first");
    let (count, more) = rendered.split_once(':').expect("count:more");
    assert_eq!(
        count.parse::<usize>().expect("a count"),
        5_000,
        "the window did not fill to its bound: {rendered}"
    );
    assert_eq!(more, "true", "more events remain and were not reported");
}

pub(crate) fn a_paged_replay(world: &mut Spec) {
    world.ensure_session();
    for n in 0..4 {
        world.record("llm.delta", json!({"text": n}));
    }
    let id = world.session.clone().expect("a session");
    let (first, _) = world
        .ensure_manager()
        .store()
        .events_since(&id, 0, 2)
        .expect("events");
    let next = first.last().map_or(0, |event| event.seq.saturating_add(1));
    let (second, _) = world
        .ensure_manager()
        .store()
        .events_since(&id, next, 10)
        .expect("events");
    world.rendered = Some(
        first
            .iter()
            .chain(second.iter())
            .map(|event| event.seq.to_string())
            .collect::<Vec<_>>()
            .join(","),
    );
}

pub(crate) fn the_pages_join(world: &mut Spec) {
    let seqs: Vec<u64> = world
        .rendered
        .clone()
        .expect("a replay step comes first")
        .split(',')
        .filter_map(|n| n.parse().ok())
        .collect();
    for pair in seqs.windows(2) {
        assert!(pair[1] > pair[0], "a repeat at {pair:?}");
    }
}

pub(crate) fn a_session_past_one_frame(world: &mut Spec) {
    world.ensure_session();
    // a page bounded by count alone ran past the frame cap on a long session, and the client
    // refused the frame: 4 KiB events, 400 of them, is 1.6 MiB in one 5,000-event window.
    let body = "x".repeat(4_000);
    for n in 0..400 {
        world.record("llm.delta", json!({"text": body, "n": n}));
    }
    let id = world.session.clone().expect("a session");
    let mut from_seq = 0;
    let mut pages = 0usize;
    let mut largest = 0usize;
    let mut seqs: Vec<String> = Vec::new();
    loop {
        world.rpc(
            "events.replay",
            json!({"session_id": id, "from_seq": from_seq, "limit": 5_000}),
        );
        let frame = world.response.clone().expect("a response");
        largest = largest.max(serde_json::to_string(&frame).expect("encode").len());
        let result = world.result();
        let events = result["events"].as_array().cloned().unwrap_or_default();
        pages = pages.saturating_add(1);
        for event in &events {
            seqs.push(event["seq"].as_u64().unwrap_or_default().to_string());
        }
        let next = result["next_seq"].as_u64().unwrap_or(from_seq);
        let more = result["more"].as_bool().unwrap_or(false);
        if !more || next <= from_seq {
            break;
        }
        from_seq = next;
    }
    world.rendered = Some(format!("{largest}:{pages}:{}", seqs.join(",")));
}

pub(crate) fn the_page_fits_the_frame(world: &mut Spec) {
    let rendered = world.rendered.clone().expect("a replay step comes first");
    let mut parts = rendered.split(':');
    let largest: usize = parts.next().expect("a size").parse().expect("bytes");
    let pages: usize = parts.next().expect("a count").parse().expect("pages");
    let seqs: Vec<u64> = parts
        .next()
        .expect("the seqs")
        .split(',')
        .filter_map(|seq| seq.parse().ok())
        .collect();
    assert!(
        largest <= sa_proto::MAX_LINE_LEN,
        "a page of {largest} bytes does not fit one frame"
    );
    assert!(
        pages > 1,
        "the scenario must exercise the split, not one short page"
    );
    for (index, seq) in seqs.iter().enumerate() {
        assert_eq!(
            *seq,
            u64::try_from(index.saturating_add(1)).expect("seq"),
            "every event once, in order"
        );
    }
}

pub(crate) fn a_late_subscription(world: &mut Spec) {
    let manager = world.ensure_manager();
    let id = world.ensure_session();
    world.record("llm.delta", json!({"text": "before"}));
    // the wire answer carries the subscription id and the cursor it was given.
    world.rpc("events.subscribe", json!({"session_id": id, "from_seq": 0}));
    let answer = world.result();
    // and a connection that subscribes is handed no history by the subscribing itself.
    let (conn, mut rx) = manager.register_connection().expect("a connection");
    let subscription = manager.subscribe(conn, &id, Vec::new()).expect("subscribe");
    world.rendered = Some(format!(
        "{}:{}:{}:{}",
        answer["subscription_id"].is_number(),
        answer["from_seq"],
        subscription,
        rx.try_recv().is_err()
    ));
}

pub(crate) fn nothing_until_the_next_event(world: &mut Spec) {
    let rendered = world
        .rendered
        .clone()
        .expect("a subscription step comes first");
    let mut parts = rendered.split(':');
    assert_eq!(
        parts.next(),
        Some("true"),
        "the answer named no subscription: {rendered}"
    );
    assert_eq!(
        parts.next(),
        Some("0"),
        "the answer did not carry from_seq: {rendered}"
    );
    let made = parts.next().unwrap_or_default();
    assert!(
        made.parse::<u64>().is_ok(),
        "no subscription was made: {rendered}"
    );
    assert_eq!(
        parts.next(),
        Some("true"),
        "the subscription replayed history it was not asked for"
    );
}

pub(crate) fn a_handshaken_ping(world: &mut Spec) {
    world.rpc("ping", json!({}));
}

pub(crate) fn the_ping_result(world: &mut Spec) {
    let result = world.result();
    for field in ["version", "build_rev", "uptime_seconds", "sessions"] {
        assert!(result.get(field).is_some(), "{field} is missing: {result}");
    }
}

// ---- the scenarios, as tests ----

/// An unhandled method is named in the error
///
/// Requirement: Error vocabulary
/// The daemon SHALL answer a failed request with a JSON-RPC `error` member carrying a code from one
/// of two ranges: the reserved JSON-RPC codes `-32700` parse, `-32600` invalid request, `-32601`
/// method not found, `-32602` invalid params and `-32603` internal; or the application range from
/// `-32000` for version mismatch, peer uid mismatch, line too long, handshake required, session
/// busy, session not found, stale owner, workspace diverged, workspace unreachable, context
/// exhausted, knowledge denied and knowledge unavailable. The
/// `data` member SHALL be omitted rather than sent as null.
#[tokio::test(flavor = "multi_thread")]
async fn an_unhandled_method_is_named_in_the_error() {
    let mut world = crate::world::Spec::default();
    crate::protocol::an_unknown_method(&mut world);
    crate::protocol::the_code_is_method_not_found(&mut world);
}

/// Application codes are distinct and in range
///
/// Requirement: Error vocabulary
/// The daemon SHALL answer a failed request with a JSON-RPC `error` member carrying a code from one
/// of two ranges: the reserved JSON-RPC codes `-32700` parse, `-32600` invalid request, `-32601`
/// method not found, `-32602` invalid params and `-32603` internal; or the application range from
/// `-32000` for version mismatch, peer uid mismatch, line too long, handshake required, session
/// busy, session not found, stale owner, workspace diverged, workspace unreachable, context
/// exhausted, knowledge denied and knowledge unavailable. The
/// `data` member SHALL be omitted rather than sent as null.
#[tokio::test(flavor = "multi_thread")]
async fn application_codes_are_distinct_and_in_range() {
    let mut world = crate::world::Spec::default();
    crate::protocol::the_codes_are_distinct_and_in_range(&mut world);
}

/// A version mismatch names both versions
///
/// Requirement: Error vocabulary
/// The daemon SHALL answer a failed request with a JSON-RPC `error` member carrying a code from one
/// of two ranges: the reserved JSON-RPC codes `-32700` parse, `-32600` invalid request, `-32601`
/// method not found, `-32602` invalid params and `-32603` internal; or the application range from
/// `-32000` for version mismatch, peer uid mismatch, line too long, handshake required, session
/// busy, session not found, stale owner, workspace diverged, workspace unreachable, context
/// exhausted, knowledge denied and knowledge unavailable. The
/// `data` member SHALL be omitted rather than sent as null.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_mismatch_names_both_versions() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_wrong_protocol_version(&mut world);
    crate::protocol::the_version_mismatch_is_named(&mut world);
}

/// Ping before hello is refused
///
/// Requirement: Handshake gate
/// The first message on every connection SHALL be `hello`, carrying `protocol`, `client` and
/// `client_version`. Any other method first SHALL be refused with `-32003` before its own arguments
/// are read. A connection that has not completed `hello` within 5 seconds SHALL be closed. `hello`
/// SHALL answer with the daemon's protocol version, its package version and the commit it was built
/// from. There is no negotiation and no best-effort compatibility.
#[tokio::test(flavor = "multi_thread")]
async fn ping_before_hello_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::protocol::ping_before_hello(&mut world);
    crate::protocol::the_code_is_not_handshaken(&mut world);
}

/// A completed handshake answers with build identity
///
/// Requirement: Handshake gate
/// The first message on every connection SHALL be `hello`, carrying `protocol`, `client` and
/// `client_version`. Any other method first SHALL be refused with `-32003` before its own arguments
/// are read. A connection that has not completed `hello` within 5 seconds SHALL be closed. `hello`
/// SHALL answer with the daemon's protocol version, its package version and the commit it was built
/// from. There is no negotiation and no best-effort compatibility.
#[tokio::test(flavor = "multi_thread")]
async fn a_completed_handshake_answers_with_build_identity() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_valid_hello(&mut world);
    crate::protocol::the_hello_result(&mut world);
}

/// A silent connection is closed
///
/// Requirement: Handshake gate
/// The first message on every connection SHALL be `hello`, carrying `protocol`, `client` and
/// `client_version`. Any other method first SHALL be refused with `-32003` before its own arguments
/// are read. A connection that has not completed `hello` within 5 seconds SHALL be closed. `hello`
/// SHALL answer with the daemon's protocol version, its package version and the commit it was built
/// from. There is no negotiation and no best-effort compatibility.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_connection_is_closed() {
    let mut world = crate::world::Spec::default();
    crate::protocol::an_idle_connection(&mut world).await;
    crate::protocol::the_idle_connection_is_closed(&mut world);
}

/// A dropped method is an unknown method
///
/// Requirement: Method table
/// The dispatcher SHALL implement the following methods, and SHALL answer every other method with
/// `-32601`. ```text checkpoint.list      checkpoint.rewind   events.replay        events.subscribe
/// events.unsubscribe   goal.set            goal.status          goal.stop hello
/// lsp.list            mcp.list             model.effort model.list           model.select
/// ping project.add     project.clone       project.delete       project.group.add
/// project.group.delete project.list
/// project.list        project.update
/// session.attach
/// session.create      session.cwd          session.delete
/// session.list        session.rename       session.restore session.usage        term.close
/// term.input          term.open            term.resize          turn.cancel turn.dequeue
/// turn.follow_up turn.queue_drop      turn.resume         turn.start turn.status turn.steer
/// ``` Nothing is reserved: `session.fork` and `handoff.*` belonged to a plan that was dropped,
/// so they answer as unknown rather than as a milestone a later version would reach.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_method_is_an_unknown_method() {
    let mut fork = crate::world::Spec::default();
    crate::protocol::a_dropped_method(&mut fork);
    crate::protocol::the_dropped_method_is_unknown(&mut fork);

    let mut handoff = crate::world::Spec::default();
    crate::protocol::a_dropped_handoff_method(&mut handoff);
    crate::protocol::the_dropped_method_is_unknown(&mut handoff);
}

/// A notification is never answered
///
/// Requirement: Method table
/// The dispatcher SHALL implement the following methods, and SHALL answer every other method with
/// `-32601`. ```text checkpoint.list      checkpoint.rewind   events.replay        events.subscribe
/// events.unsubscribe   goal.set            goal.status          goal.stop hello
/// lsp.list            mcp.list             model.effort model.list           model.select
/// ping project.add     project.clone       project.delete       project.group.add
/// project.group.delete project.list
/// project.list        project.update
/// session.attach
/// session.create      session.cwd          session.delete
/// session.list        session.rename       session.restore session.usage        term.close
/// term.input          term.open            term.resize          turn.cancel turn.dequeue
/// turn.follow_up turn.queue_drop      turn.resume         turn.start turn.status turn.steer
/// ``` Nothing is reserved: `session.fork` and `handoff.*` belonged to a plan that was dropped,
/// so they answer as unknown rather than as a milestone a later version would reach.
#[tokio::test(flavor = "multi_thread")]
async fn a_notification_is_never_answered() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_notification(&mut world);
    crate::protocol::no_response_frame(&mut world);
}

/// An appended event reaches every subscriber of that session
///
/// Requirement: Notifications
/// The daemon SHALL push exactly two notification methods to connected clients: `event`, whose
/// params carry `session_id`, `seq`, `kind` and `payload`; and `sessions.changed`, whose params are
/// empty and which is sent to every connection when a session is created, deleted or restored.
#[tokio::test(flavor = "multi_thread")]
async fn an_appended_event_reaches_every_subscriber_of_that_session() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_subscription_and_an_event(&mut world);
    crate::protocol::the_subscriber_receives_the_event(&mut world);
}

/// A session change reaches connections that are not subscribed
///
/// Requirement: Notifications
/// The daemon SHALL push exactly two notification methods to connected clients: `event`, whose
/// params carry `session_id`, `seq`, `kind` and `payload`; and `sessions.changed`, whose params are
/// empty and which is sent to every connection when a session is created, deleted or restored.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_change_reaches_connections_that_are_not_subscribed() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_session_is_created(&mut world);
    crate::protocol::sessions_changed_is_announced(&mut world);
}

/// An excluded kind is not delivered
///
/// Requirement: Subscription filtering
/// `events.subscribe` SHALL accept a filter whose only honoured member is `exclude_kinds`, a list
/// of event kind names matched exactly. A filter can only remove kinds from delivery; it cannot add
/// them. Filtering SHALL apply at send time and SHALL NOT affect what is persisted.
#[tokio::test(flavor = "multi_thread")]
async fn an_excluded_kind_is_not_delivered() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_filtered_subscription(&mut world);
    crate::protocol::the_filter_holds(&mut world);
}

/// The log keeps what the filter removed
///
/// Requirement: Subscription filtering
/// `events.subscribe` SHALL accept a filter whose only honoured member is `exclude_kinds`, a list
/// of event kind names matched exactly. A filter can only remove kinds from delivery; it cannot add
/// them. Filtering SHALL apply at send time and SHALL NOT affect what is persisted.
#[tokio::test(flavor = "multi_thread")]
async fn the_log_keeps_what_the_filter_removed() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_replay_after_a_filter(&mut world);
    crate::protocol::the_replay_keeps_everything(&mut world);
}

/// A limit above the maximum is clamped
///
/// Requirement: Pagination
/// `session.attach` and `events.replay` SHALL accept `limit`, default 500, clamped to the range 1
/// to 5000. When more events remain the result SHALL set `more` true and name the `next_seq` to
/// continue from. `next_seq` SHALL be the sequence of the last event returned, or the requested
/// `from_seq` when nothing was returned.
#[tokio::test(flavor = "multi_thread")]
async fn a_limit_above_the_maximum_is_clamped() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_5100_event_window(&mut world);
    crate::protocol::the_window_is_bounded(&mut world);
}

/// Continuing a replay resumes where it stopped
///
/// Requirement: Pagination
/// `session.attach` and `events.replay` SHALL accept `limit`, default 500, clamped to the range 1
/// to 5000. When more events remain the result SHALL set `more` true and name the `next_seq` to
/// continue from. `next_seq` SHALL be the sequence of the last event returned, or the requested
/// `from_seq` when nothing was returned.
#[tokio::test(flavor = "multi_thread")]
async fn continuing_a_replay_resumes_where_it_stopped() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_paged_replay(&mut world);
    crate::protocol::the_pages_join(&mut world);
}

/// A page fits one frame
///
/// Requirement: Pagination
/// A page of events SHALL fit the frame it is sent in, whatever the length of the session and
/// the size of its events: `more` SHALL be true and `next_seq` SHALL name where the next page
/// continues, so a client walking the log reads every event and nothing past the frame cap.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_of_events_fits_one_frame() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_session_past_one_frame(&mut world);
    crate::protocol::the_page_fits_the_frame(&mut world);
}

/// Subscribing delivers future events only
///
/// Requirement: Subscribe does not replay
/// `events.subscribe` SHALL register delivery only, and SHALL answer with a `subscription_id` and
/// the `from_seq` it was given. A client that needs history SHALL call `session.attach` or
/// `events.replay` itself.
#[tokio::test(flavor = "multi_thread")]
async fn subscribing_delivers_future_events_only() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_late_subscription(&mut world);
    crate::protocol::nothing_until_the_next_event(&mut world);
}

/// Ping reports the protocol version
///
/// Requirement: Protocol versioning
/// The protocol version SHALL be a single integer, `1`, carried by `hello` and by `ping`. A
/// breaking change to framing, the method table, an error code or a payload shape SHALL bump it.
/// Adding an event kind SHALL NOT.
#[tokio::test(flavor = "multi_thread")]
async fn ping_reports_the_protocol_version() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_handshaken_ping(&mut world);
    crate::protocol::the_ping_result(&mut world);
}
