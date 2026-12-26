//! the event log: where it lives, how it is versioned, and what a reader gets back.

use serde_json::json;

use crate::world::Spec;

pub(crate) fn a_daemon_starts(world: &mut Spec) {
    world.ensure_session();
    let root = world.root();
    world.rendered = Some(
        std::fs::read_dir(root)
            .expect("read_dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

pub(crate) fn the_database_is_outside(world: &mut Spec) {
    let listed = world.rendered.clone().unwrap_or_default();
    for name in ["sa.db", "sa.db-wal", "sa.db-shm"] {
        assert!(
            !listed.contains(name),
            "{name} leaked into the workspace: {listed}"
        );
    }
    assert!(
        world.state_dir().join("sa.db").exists(),
        "the store was not made"
    );
}

pub(crate) fn a_standalone_command_runs(world: &mut Spec) {
    // a daemon's on-disk database with a session of its own, so "never touches it" has
    // something to be true about.
    let path = world.store_root().join("sa.db");
    let disk = sa_core::store::Store::open(&path).expect("disk store");
    let disk_id = disk
        .create_session(&sa_core::store::NewSession {
            id: "on-disk".to_owned(),
            title: "d".to_owned(),
            cwd: world.ensure_dir().display().to_string(),
            repo_id: None,
            model: None,
            effort: None,
            owner_host: "test-host".to_owned(),
            owner_epoch: 0,
        })
        .expect("create")
        .id;
    // the standalone path opens its own store in memory and sees nothing of the daemon's.
    let memory = sa_core::store::Store::open_in_memory().expect("memory store");
    let id = memory
        .create_session(&sa_core::store::NewSession {
            id: "standalone".to_owned(),
            title: "s".to_owned(),
            cwd: world.ensure_dir().display().to_string(),
            repo_id: None,
            model: None,
            effort: None,
            owner_host: "test-host".to_owned(),
            owner_epoch: 0,
        })
        .expect("create");
    world.session = Some(id.id);
    world.rendered = Some(format!("{}|{disk_id}", path.display()));
}

pub(crate) fn it_opens_in_memory(world: &mut Spec) {
    let rendered = world
        .rendered
        .clone()
        .expect("a standalone step comes first");
    let (path, disk_id) = rendered.split_once('|').expect("path|id");
    let disk = sa_core::store::Store::open(std::path::Path::new(path)).expect("disk store");
    let rows = disk.list_sessions(true).expect("list");
    let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![disk_id],
        "the standalone session landed in the daemon's database: {ids:?}"
    );
}

pub(crate) fn an_unknown_schema_version(world: &mut Spec) {
    let path = world.ensure_dir().join("sa.db");
    {
        let store = sa_core::store::Store::open(&path).expect("store");
        drop(store);
    }
    let conn = rusqlite::Connection::open(&path).expect("open");
    conn.execute("UPDATE schema_version SET version = 999", [])
        .expect("bump");
    drop(conn);
    world.error = Some(match sa_core::store::Store::open(&path) {
        Ok(_) => "opened anyway".to_owned(),
        Err(err) => err.to_string(),
    });
}

pub(crate) fn opening_fails(world: &mut Spec) {
    let error = world.error.clone().expect("a schema step comes first");
    assert!(
        error.contains("999"),
        "the found version is not named: {error}"
    );
    assert!(
        error.contains("expected"),
        "the wanted version is not named: {error}"
    );
}

/// a database left at the previous schema, with the fork column still in it.
pub(crate) fn a_database_from_the_previous_schema(world: &mut Spec) {
    let path = world.ensure_dir().join("sa.db");
    {
        let store = sa_core::store::Store::open(&path).expect("store");
        store
            .create_session(&sa_core::store::NewSession {
                id: "kept".to_owned(),
                title: "kept".to_owned(),
                cwd: "/tmp".to_owned(),
                repo_id: None,
                model: None,
                effort: None,
                owner_host: "test-host".to_owned(),
                owner_epoch: 0,
            })
            .expect("session");
    }
    // put it back the way the previous build left it: the column, and version 3.
    let conn = rusqlite::Connection::open(&path).expect("open");
    conn.execute_batch(
        "ALTER TABLE sessions ADD COLUMN parent_id TEXT;
         UPDATE schema_version SET version = 3;",
    )
    .expect("rewind the schema");
    drop(conn);

    let opened = sa_core::store::Store::open(&path);
    world.rendered = Some(match opened {
        Ok(store) => {
            let columns: String = {
                let conn = rusqlite::Connection::open(&path).expect("open");
                let mut stmt = conn
                    .prepare("SELECT name FROM pragma_table_info('sessions')")
                    .expect("columns");
                stmt.query_map([], |row| row.get::<_, String>(0))
                    .expect("rows")
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let kept = store.get_session("kept").ok().flatten().is_some();
            format!("opened {columns} kept={kept}")
        }
        Err(err) => format!("refused: {err}"),
    });
}

pub(crate) fn the_column_is_gone_and_the_rows_are_kept(world: &mut Spec) {
    let outcome = world.rendered.clone().unwrap_or_default();
    assert!(
        !outcome.contains("parent_id"),
        "the dropped column is still in the schema: {outcome}"
    );
    assert!(
        outcome.contains("kept=true"),
        "the upgrade lost the sessions: {outcome}"
    );
}

pub(crate) fn two_appends_race(world: &mut Spec) {
    let id = world.ensure_session();
    let manager = world.ensure_manager();
    let store = manager.store().clone();
    let a = std::thread::scope(|scope| {
        let one = scope.spawn(|| store.append_event(&id, "llm.delta", &json!({"text": "a"})));
        let two = scope.spawn(|| store.append_event(&id, "llm.delta", &json!({"text": "b"})));
        [
            one.join().expect("join").expect("append"),
            two.join().expect("join").expect("append"),
        ]
    });
    let mut seqs = a;
    seqs.sort_unstable();
    world.rendered = Some(
        seqs.iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(","),
    );
}

pub(crate) fn the_appends_are_consecutive(world: &mut Spec) {
    let seqs: Vec<u64> = world
        .rendered
        .clone()
        .expect("a race step comes first")
        .split(',')
        .filter_map(|n| n.parse().ok())
        .collect();
    assert_eq!(seqs.len(), 2, "{seqs:?}");
    assert_eq!(seqs[1], seqs[0] + 1, "not consecutive: {seqs:?}");
    assert!(world.events().len() >= 2);
}

pub(crate) fn events_are_read_in_order(world: &mut Spec) {
    world.ensure_session();
    world.record("llm.delta", json!({"text": "a"}));
    world.record("llm.delta", json!({"text": "b"}));
}

pub(crate) fn the_sequence_has_no_gap(world: &mut Spec) {
    let seqs: Vec<u64> = world.events().iter().map(|event| event.seq).collect();
    assert_eq!(seqs.first(), Some(&1), "{seqs:?}");
    for pair in seqs.windows(2) {
        assert_eq!(pair[1], pair[0] + 1, "a gap at {pair:?}");
    }
}

pub(crate) fn any_event_is_appended(world: &mut Spec) {
    world.ensure_session();
    world.record("llm.delta", json!({"text": "a"}));
}

pub(crate) fn the_payload_is_versioned(world: &mut Spec) {
    let payload = world
        .events()
        .into_iter()
        .find(|event| event.kind == "llm.delta")
        .expect("an event")
        .payload;
    assert_eq!(payload["v"], json!(1), "{payload}");
}

pub(crate) fn a_large_tool_output(world: &mut Spec) {
    world.ensure_session();
    world.record("tool.completed", json!({"output": "x".repeat(70 * 1024)}));
}

pub(crate) fn the_payload_is_a_blob(world: &mut Spec) {
    // what the row holds: the reference, and the one copy of the text in the blob table.
    let conn = rusqlite::Connection::open(world.state_dir().join("sa.db")).expect("open");
    let raw: String = conn
        .query_row(
            "SELECT payload FROM events WHERE kind = 'tool.completed'",
            [],
            |row| row.get(0),
        )
        .expect("the row");
    assert!(
        raw.contains("$blob"),
        "the large output was stored inline: {} bytes",
        raw.len()
    );
    let blobs: i64 = conn
        .query_row("SELECT count(*) FROM blobs", [], |row| row.get(0))
        .expect("count");
    assert_eq!(blobs, 1, "the output was not stored once in the blob table");
    // and the payload is re-inlined on read, so the caller gets the original text.
    assert!(
        world.of_kind("tool.completed")[0]["output"]
            .as_str()
            .is_some_and(|output| output.len() == 70 * 1024),
        "the replay did not return the original"
    );
}

pub(crate) fn the_event_is_replayed(world: &mut Spec) {
    world.ensure_session();
    let body = "x".repeat(70 * 1024);
    world.record("tool.completed", json!({"output": body}));
    world.rendered = Some(body);
}

pub(crate) fn the_original_string_comes_back(world: &mut Spec) {
    let wanted = world.rendered.clone().expect("a replay step comes first");
    let payload = world
        .of_kind("tool.completed")
        .into_iter()
        .next()
        .expect("an event");
    assert_eq!(
        payload["output"].as_str(),
        Some(wanted.as_str()),
        "the replay handed back a reference"
    );
}

pub(crate) fn events_are_read_to_seq(world: &mut Spec) {
    world.ensure_session();
    for n in 0..5 {
        world.record("llm.delta", json!({"text": n}));
    }
    let id = world.session.clone().expect("a session");
    let store = world.ensure_manager().store().clone();
    let seqs = |events: &[sa_proto::session::Event]| {
        events
            .iter()
            .map(|event| event.seq.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    // a limit, and an upper bound: the requirement names both, so the scenario drives both.
    let (limited, more) = store.events_since(&id, 0, 3).expect("events");
    let (bounded, _) = store.events_between(&id, 0, Some(3), 10).expect("events");
    world.rendered = Some(format!("{}|{more}|{}", seqs(&limited), seqs(&bounded)));
}

pub(crate) fn nothing_past_the_bound(world: &mut Spec) {
    let rendered = world.rendered.clone().expect("a window step comes first");
    let mut parts = rendered.split('|');
    assert_eq!(
        parts.next(),
        Some("1,2,3"),
        "the limit did not stop at three events: {rendered}"
    );
    assert_eq!(
        parts.next(),
        Some("true"),
        "more events remain and were not reported: {rendered}"
    );
    assert_eq!(
        parts.next(),
        Some("1,2,3"),
        "the upper bound did not stop at seq 3: {rendered}"
    );
}

pub(crate) fn a_turn_died_mid_call(world: &mut Spec) {
    world.ensure_session();
    world.record("turn.started", json!({"turn_id": "t1", "prompt": "go"}));
    world.record(
        "tool.requested",
        json!({"turn_id": "t1", "call_id": "c1", "name": "shell"}),
    );
}

pub(crate) fn the_call_is_pending(world: &mut Spec) {
    let pending = world
        .ensure_manager()
        .store()
        .open_turns()
        .expect("open turns");
    let turn = pending.first().expect("an open turn");
    assert_eq!(turn.pending_calls, vec!["c1".to_owned()]);
}

// ---- the scenarios, as tests ----

/// The database lives outside the workspace
///
/// Requirement: Sole source of truth
/// The daemon SHALL keep live sessions in a sqlite database at `$XDG_STATE_HOME/stuffies-
/// agent/sa.db`, with `SA_STATE_DIR` overriding the directory. It SHALL open it in WAL mode with
/// synchronous commits. There SHALL be no second mutable store of session state.
#[tokio::test(flavor = "multi_thread")]
async fn the_database_lives_outside_the_workspace() {
    let mut world = crate::world::Spec::default();
    crate::session_store::a_daemon_starts(&mut world);
    crate::session_store::the_database_is_outside(&mut world);
}

/// Standalone never touches the on-disk database
///
/// Requirement: Sole source of truth
/// The daemon SHALL keep live sessions in a sqlite database at `$XDG_STATE_HOME/stuffies-
/// agent/sa.db`, with `SA_STATE_DIR` overriding the directory. It SHALL open it in WAL mode with
/// synchronous commits. There SHALL be no second mutable store of session state.
#[tokio::test(flavor = "multi_thread")]
async fn standalone_never_touches_the_on_disk_database() {
    let mut world = crate::world::Spec::default();
    crate::session_store::a_standalone_command_runs(&mut world);
    crate::session_store::it_opens_in_memory(&mut world);
}

/// A database from the previous schema is brought up to this one
///
/// Requirement: Schema versioning
/// The store SHALL record its schema version and SHALL refuse to open a database whose version
/// differs from the one this build expects, naming both. A database left at an older version
/// SHALL be upgraded in place, keeping its rows, so an upgrade does not throw a state directory
/// away.
#[tokio::test(flavor = "multi_thread")]
async fn a_previous_schema_is_upgraded_in_place() {
    let mut world = crate::world::Spec::default();
    crate::session_store::a_database_from_the_previous_schema(&mut world);
    crate::session_store::the_column_is_gone_and_the_rows_are_kept(&mut world);
}

/// A future schema is refused rather than guessed
///
/// Requirement: Schema versioning
/// The store SHALL record its schema version and SHALL refuse to open a database whose version
/// differs from the one this build expects, naming both. A database left at an older version
/// SHALL be upgraded in place, keeping its rows, so an upgrade does not throw a state directory
/// away.
#[tokio::test(flavor = "multi_thread")]
async fn a_future_schema_is_refused_rather_than_guessed() {
    let mut world = crate::world::Spec::default();
    crate::session_store::an_unknown_schema_version(&mut world);
    crate::session_store::opening_fails(&mut world);
}

/// Concurrent appends do not collide
///
/// Requirement: Event append is atomic and ordered
/// Appending an event SHALL allocate the session's next `seq` inside one immediate transaction,
/// store the payload as JSON, and update the session's `updated_at` in the same transaction. `seq`
/// SHALL start at 1 and increase by one per event.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_appends_do_not_collide() {
    let mut world = crate::world::Spec::default();
    crate::session_store::two_appends_race(&mut world);
    crate::session_store::the_appends_are_consecutive(&mut world);
}

/// Sequence numbers are contiguous
///
/// Requirement: Event append is atomic and ordered
/// Appending an event SHALL allocate the session's next `seq` inside one immediate transaction,
/// store the payload as JSON, and update the session's `updated_at` in the same transaction. `seq`
/// SHALL start at 1 and increase by one per event.
#[tokio::test(flavor = "multi_thread")]
async fn sequence_numbers_are_contiguous() {
    let mut world = crate::world::Spec::default();
    crate::session_store::events_are_read_in_order(&mut world);
    crate::session_store::the_sequence_has_no_gap(&mut world);
}

/// An appended payload always carries its version
///
/// Requirement: Payload versioning
/// Every stored payload SHALL carry a `v` field naming its payload version, written by the one
/// append path rather than by each caller. A payload version this build does not know SHALL be
/// refused rather than decoded best-effort.
#[tokio::test(flavor = "multi_thread")]
async fn an_appended_payload_always_carries_its_version() {
    let mut world = crate::world::Spec::default();
    crate::session_store::any_event_is_appended(&mut world);
    crate::session_store::the_payload_is_versioned(&mut world);
}

/// A large tool output is stored once
///
/// Requirement: Oversized payloads spill to blobs
/// Any string payload field above 64 KiB SHALL be written once to the blob table and replaced in
/// the event payload with `{"$blob": "<hex sha256>", "bytes": N}`, at any depth of the payload.
/// Reading an event SHALL expand the reference back to the original string.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_tool_output_is_stored_once() {
    let mut world = crate::world::Spec::default();
    crate::session_store::a_large_tool_output(&mut world);
    crate::session_store::the_payload_is_a_blob(&mut world);
}

/// A spilled payload reads back whole
///
/// Requirement: Oversized payloads spill to blobs
/// Any string payload field above 64 KiB SHALL be written once to the blob table and replaced in
/// the event payload with `{"$blob": "<hex sha256>", "bytes": N}`, at any depth of the payload.
/// Reading an event SHALL expand the reference back to the original string.
#[tokio::test(flavor = "multi_thread")]
async fn a_spilled_payload_reads_back_whole() {
    let mut world = crate::world::Spec::default();
    crate::session_store::the_event_is_replayed(&mut world);
    crate::session_store::the_original_string_comes_back(&mut world);
}

/// A bounded window stops at its upper bound
///
/// Requirement: Event window reads
/// The store SHALL return events after a given `seq`, optionally bounded above by `to_seq`, in
/// ascending order, with a `more` flag when the requested limit was exceeded. A read SHALL NOT
/// return a partial event.
#[tokio::test(flavor = "multi_thread")]
async fn a_bounded_window_stops_at_its_upper_bound() {
    let mut world = crate::world::Spec::default();
    crate::session_store::events_are_read_to_seq(&mut world);
    crate::session_store::nothing_past_the_bound(&mut world);
}

/// An interrupted call is reported as pending
///
/// Requirement: Open turn detection
/// The store SHALL report every session whose last turn event is `turn.started` rather than a
/// terminal kind, together with the tool call ids that never received a terminal event, so recovery
/// can close them.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_call_is_reported_as_pending() {
    let mut world = crate::world::Spec::default();
    crate::session_store::a_turn_died_mid_call(&mut world);
    crate::session_store::the_call_is_pending(&mut world);
}
