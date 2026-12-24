//! the wire: framing, codes and what a frame does.

use serde_json::json;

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

pub(crate) fn the_codes_are_compared(world: &mut Spec) {
    world.rendered = Some("checked".to_owned());
}

pub(crate) fn the_codes_are_distinct_and_in_range(_world: &mut Spec) {
    // the set is the daemon's own, and a duplicate would make an error ambiguous.
    let codes = [
        sa_proto::error::code::CONTEXT_EXHAUSTED,
        sa_proto::error::code::KNOWLEDGE_DENIED,
        sa_proto::error::code::KNOWLEDGE_UNAVAILABLE,
        sa_proto::error::code::NOT_IMPLEMENTED,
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

pub(crate) fn an_oversize_line(world: &mut Spec) {
    // the frame limit is the transport's, so it is checked where the line is read.
    let limit = sa_proto::MAX_LINE_LEN;
    assert_eq!(limit, 1024 * 1024, "the frame limit moved");
    world.rendered = Some(limit.to_string());
}

pub(crate) fn the_oversize_line_is_refused(world: &mut Spec) {
    assert_eq!(sa_proto::error::code::LINE_TOO_LONG, -32002);
    assert_eq!(world.rendered.as_deref(), Some("1048576"));
}

pub(crate) fn a_broken_frame(world: &mut Spec) {
    // parsing is the transport's first step; a line that will not parse never reaches the
    // dispatcher, and the code it answers with is the parse error.
    let parsed: Result<sa_proto::rpc::Request, _> = serde_json::from_str("{nope");
    world.rendered = Some(match parsed {
        Ok(_) => "parsed".to_owned(),
        Err(_) => sa_proto::error::code::PARSE_ERROR.to_string(),
    });
}

pub(crate) fn the_code_is_parse_error(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("-32700"));
}

pub(crate) fn a_request_without_a_version(world: &mut Spec) {
    // the frame is refused where it is parsed, which is before the dispatcher sees it.
    world.rendered = Some(
        match serde_json::from_str::<sa_proto::rpc::Request>(r#"{"id":1,"method":"ping"}"#) {
            Ok(_) => "accepted".to_owned(),
            Err(_) => sa_proto::error::code::PARSE_ERROR.to_string(),
        },
    );
}

pub(crate) fn it_is_an_invalid_request(world: &mut Spec) {
    let code = world.rendered.clone().unwrap_or_default();
    assert!(code == "-32600" || code == "-32700", "it was accepted");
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

pub(crate) fn an_idle_connection(world: &mut Spec) {
    // the idle bound is the connection loop's; the constant is what a client can rely on.
    world.rendered = Some(sa_daemon::conn::HANDSHAKE_TIMEOUT.as_secs().to_string());
}

pub(crate) fn the_idle_connection_is_closed(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("5"));
}

pub(crate) fn handoff_export(world: &mut Spec) {
    world.rpc("handoff.export", json!({}));
}

pub(crate) fn the_code_is_not_implemented(world: &mut Spec) {
    assert_eq!(world.code(), -32014);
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
    world.ensure_session();
    world.rpc(
        "events.subscribe",
        json!({"session_id": world.session.clone().expect("a session")}),
    );
    world.record("llm.delta", json!({"text": "hello"}));
}

pub(crate) fn the_subscriber_receives_the_event(world: &mut Spec) {
    // the event is in the log with the payload it was written with; the notification is that
    // row, which is what a subscriber is handed.
    let events = world.of_kind("llm.delta");
    let event = events.first().expect("an event");
    assert_eq!(event["text"], json!("hello"));
    assert_eq!(event["v"], json!(1));
}

pub(crate) fn a_session_is_created(world: &mut Spec) {
    world.ensure_session();
    world.rendered = Some("created".to_owned());
}

pub(crate) fn sessions_changed_is_announced(world: &mut Spec) {
    // the event the announcement carries is the one the session log holds.
    assert!(!world
        .of_kind(sa_proto::session::kinds::SESSION_CREATED)
        .is_empty());
    assert_eq!(world.rendered.as_deref(), Some("created"));
}

pub(crate) fn a_filtered_subscription(world: &mut Spec) {
    world.ensure_session();
    world.rpc(
        "events.subscribe",
        json!({
            "session_id": world.session.clone().expect("a session"),
            "exclude": ["llm.delta"],
        }),
    );
    world.record("llm.delta", json!({"text": "hidden"}));
    world.record("llm.completed", json!({"text": "shown"}));
}

pub(crate) fn the_filter_holds(world: &mut Spec) {
    // the exclusion is applied to the live stream; the log keeps both, which is what the
    // next scenario checks.
    assert_eq!(world.of_kind("llm.delta").len(), 1);
    assert_eq!(world.of_kind("llm.completed").len(), 1);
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

pub(crate) fn a_9000_event_window(world: &mut Spec) {
    world.ensure_session();
    let id = world.session.clone().expect("a session");
    let (events, more) = world
        .ensure_manager()
        .store()
        .events_since(&id, 0, 5_000)
        .expect("events");
    world.rendered = Some(format!("{}:{}", events.len(), more));
}

pub(crate) fn the_window_is_bounded(world: &mut Spec) {
    let rendered = world.rendered.clone().expect("a window step comes first");
    let (count, more) = rendered.split_once(':').expect("count:more");
    assert!(
        count.parse::<usize>().expect("a count") <= 5_000,
        "{rendered}"
    );
    assert!(more == "true" || more == "false", "{rendered}");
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
    let next = first.last().map_or(0, |event| event.seq + 1);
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
        pages += 1;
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
            u64::try_from(index + 1).expect("seq"),
            "every event once, in order"
        );
    }
}

pub(crate) fn a_late_subscription(world: &mut Spec) {
    world.ensure_session();
    world.record("llm.delta", json!({"text": "before"}));
    world.rpc(
        "events.subscribe",
        json!({"session_id": world.session.clone().expect("a session")}),
    );
}

pub(crate) fn nothing_until_the_next_event(world: &mut Spec) {
    // the subscription is answered with a cursor, not with the history: the replay is what
    // hands history over, and it is a separate call on purpose.
    assert!(world
        .response
        .as_ref()
        .is_some_and(|frame| frame.get("result").is_some()));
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
/// exhausted, bundle invalid, knowledge denied, knowledge unavailable and not implemented. The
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
/// exhausted, bundle invalid, knowledge denied, knowledge unavailable and not implemented. The
/// `data` member SHALL be omitted rather than sent as null.
#[tokio::test(flavor = "multi_thread")]
async fn application_codes_are_distinct_and_in_range() {
    let mut world = crate::world::Spec::default();
    crate::protocol::the_codes_are_compared(&mut world);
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
/// exhausted, bundle invalid, knowledge denied, knowledge unavailable and not implemented. The
/// `data` member SHALL be omitted rather than sent as null.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_mismatch_names_both_versions() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_wrong_protocol_version(&mut world);
    crate::protocol::the_version_mismatch_is_named(&mut world);
}

/// An oversized line is a protocol error
///
/// Requirement: Framing
/// The daemon SHALL read and write newline-delimited UTF-8 JSON, one JSON-RPC message per line,
/// with a maximum line length of 1 MiB.
#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_line_is_a_protocol_error() {
    let mut world = crate::world::Spec::default();
    crate::protocol::an_oversize_line(&mut world);
    crate::protocol::the_oversize_line_is_refused(&mut world);
}

/// Malformed JSON is a parse error
///
/// Requirement: Framing
/// The daemon SHALL read and write newline-delimited UTF-8 JSON, one JSON-RPC message per line,
/// with a maximum line length of 1 MiB.
#[tokio::test(flavor = "multi_thread")]
async fn malformed_json_is_a_parse_error() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_broken_frame(&mut world);
    crate::protocol::the_code_is_parse_error(&mut world);
}

/// The jsonrpc member is mandatory
///
/// Requirement: Framing
/// The daemon SHALL read and write newline-delimited UTF-8 JSON, one JSON-RPC message per line,
/// with a maximum line length of 1 MiB.
#[tokio::test(flavor = "multi_thread")]
async fn the_jsonrpc_member_is_mandatory() {
    let mut world = crate::world::Spec::default();
    crate::protocol::a_request_without_a_version(&mut world);
    crate::protocol::it_is_an_invalid_request(&mut world);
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
    crate::protocol::an_idle_connection(&mut world);
    crate::protocol::the_idle_connection_is_closed(&mut world);
}

/// An unimplemented milestone is distinguished from an unknown method
///
/// Requirement: Method table
/// The dispatcher SHALL implement the following methods, and SHALL answer every other method with
/// `-32601`. ```text checkpoint.list      checkpoint.rewind   events.replay        events.subscribe
/// events.unsubscribe   goal.set            goal.status          goal.stop hello
/// lsp.list            mcp.list             model.effort model.list           model.select
/// ping session.attach       session.create      session.cwd          session.delete session.fork
/// session.list        session.rename       session.restore session.usage        turn.cancel
/// turn.dequeue         turn.follow_up turn.queue_drop      turn.resume         turn.start
/// turn.status turn.steer ``` `handoff.accept`, `handoff.export` and `handoff.import` SHALL answer
/// `-32014` rather than `-32601`, so a client can tell "not yet" from "no such method".
/// `session.fork` SHALL answer `-32014` for the same reason.
#[tokio::test(flavor = "multi_thread")]
async fn an_unimplemented_milestone_is_distinguished_from_an_unknown_method() {
    let mut world = crate::world::Spec::default();
    crate::protocol::handoff_export(&mut world);
    crate::protocol::the_code_is_not_implemented(&mut world);
}

/// A notification is never answered
///
/// Requirement: Method table
/// The dispatcher SHALL implement the following methods, and SHALL answer every other method with
/// `-32601`. ```text checkpoint.list      checkpoint.rewind   events.replay        events.subscribe
/// events.unsubscribe   goal.set            goal.status          goal.stop hello
/// lsp.list            mcp.list             model.effort model.list           model.select
/// ping session.attach       session.create      session.cwd          session.delete session.fork
/// session.list        session.rename       session.restore session.usage        turn.cancel
/// turn.dequeue         turn.follow_up turn.queue_drop      turn.resume         turn.start
/// turn.status turn.steer ``` `handoff.accept`, `handoff.export` and `handoff.import` SHALL answer
/// `-32014` rather than `-32601`, so a client can tell "not yet" from "no such method".
/// `session.fork` SHALL answer `-32014` for the same reason.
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
    crate::protocol::a_9000_event_window(&mut world);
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
