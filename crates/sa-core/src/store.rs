//! sqlite event log, the sole source of truth for live sessions.
//!
//! a daemon with several sessions writing concurrently needs atomic commit and crash safety: an
//! append-only text file needs hand-rolled locking and torn-tail repair, and a `kill -9`
//! mid-tool-call must not require a repair pass.
//!
//! ponytail: one connection behind a mutex. every call is a local write measured in
//! microseconds, and turns are sequential per session. if contention ever shows up, move to
//! a pool keyed by session.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{params, Connection, OptionalExtension};
use sa_proto::session::{Event, SessionState, SessionSummary};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// the columns every session listing selects, in the order `map_session` reads them.
const SESSION_COLUMNS: &str = "SELECT id, title, state, owner_host, owner_epoch, cwd, repo_id, \
     model, effort, created_at, updated_at FROM sessions";

/// payload fields larger than this are spilled to the blob table.
pub const BLOB_THRESHOLD: usize = 64 * 1024;

/// the most bytes one page of events may serialise to.
///
/// a page travels in one frame, and a frame is capped at [`sa_proto::MAX_LINE_LEN`]. bounded
/// by count alone, a page of a long session ran past the cap: the client refused the frame
/// and the tab replayed nothing at all. the envelope's share of the frame is kept back here.
const PAGE_BYTE_BUDGET: usize = sa_proto::MAX_LINE_LEN - 4096;

const SCHEMA_VERSION: i64 = 4;

/// the payload version this build writes, and the newest it can read. every payload carries
/// its own version so a reader can refuse one it does not understand rather than guess at a
/// field that has moved.
pub const PAYLOAD_VERSION: u64 = 1;

/// why a store operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// the database refused the statement.
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// a payload could not be serialised or parsed.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// the store path could not be created or read.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// the connection mutex was poisoned by an earlier panic.
    #[error("store lock poisoned: {0}")]
    Lock(String),
    /// no session with that id.
    #[error("session not found: {0}")]
    SessionNotFound(String),
    /// the stored state word is not one this build knows.
    #[error("unknown session state: {0}")]
    UnknownState(String),
    /// an event was written by a payload version this build cannot read.
    #[error(
        "{kind} event {seq} was written by payload version {version}; this build reads {expected}"
    )]
    PayloadVersion {
        /// the event kind.
        kind: String,
        /// the event's seq.
        seq: u64,
        /// the version it was written with.
        version: u64,
        /// the version this build reads.
        expected: u64,
    },
    /// a blob the payload references is not in the table.
    #[error("blob missing: {0}")]
    MissingBlob(String),
}

/// the sqlite event log and blob table, behind one connection.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

/// the fields needed to create a session row.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NewSession {
    /// the session id.
    pub id: String,
    /// the session title.
    pub title: String,
    /// the directory the session works in.
    pub cwd: String,
    /// the workspace repository's id, when it is a git repository.
    pub repo_id: Option<String>,
    /// the pinned model.
    pub model: Option<String>,
    /// the pinned reasoning effort.
    pub effort: Option<String>,
    /// the host that owns the session.
    pub owner_host: String,
    /// the owner's epoch.
    pub owner_epoch: u64,
}

impl NewSession {
    /// a session row with no repository, model or effort pinned.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        cwd: impl Into<String>,
        owner_host: impl Into<String>,
        owner_epoch: u64,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            cwd: cwd.into(),
            repo_id: None,
            model: None,
            effort: None,
            owner_host: owner_host.into(),
            owner_epoch,
        }
    }

    /// the session with a repository id pinned.
    #[must_use]
    pub fn with_repo_id(mut self, repo_id: impl Into<String>) -> Self {
        self.repo_id = Some(repo_id.into());
        self
    }

    /// the session with a model pinned.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// the session with a reasoning effort pinned.
    #[must_use]
    pub fn with_effort(mut self, effort: impl Into<String>) -> Self {
        self.effort = Some(effort.into());
        self
    }
}

/// a full session row, as the daemon sees it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SessionRow {
    /// the session id.
    pub id: String,
    /// the session title.
    pub title: String,
    /// the lifecycle state.
    pub state: SessionState,
    /// the host that owns the session.
    pub owner_host: String,
    /// the owner's epoch.
    pub owner_epoch: u64,
    /// the working directory.
    pub cwd: String,
    /// the workspace repository's id, when it is a git repository.
    pub repo_id: Option<String>,
    /// the pinned model.
    pub model: Option<String>,
    /// the pinned reasoning effort.
    pub effort: Option<String>,
    /// unix time the session was created.
    pub created_at: i64,
    /// unix time of the last change.
    pub updated_at: i64,
}

impl SessionRow {
    /// the summary a client lists or attaches with.
    #[must_use]
    pub fn summary(&self) -> SessionSummary {
        SessionSummary::new(
            self.id.clone(),
            self.title.clone(),
            self.state,
            self.cwd.clone(),
            self.owner_epoch,
            self.model.clone(),
            self.effort.clone(),
            self.created_at,
            self.updated_at,
        )
    }
}

/// a turn that never reached a terminal event.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpenTurn {
    /// the session the turn belongs to.
    pub session_id: String,
    /// the turn's id.
    pub turn_id: String,
    /// tool call ids that never got a terminal event.
    pub pending_calls: Vec<String>,
}

/// unix time in seconds.
#[must_use]
pub fn now_seconds() -> i64 {
    crate::clock::now_seconds()
}

impl Store {
    /// opens the database at `path`, creating the parent and the schema.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    /// a store in memory, for tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(conn: Connection) -> Result<Self, StoreError> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrate(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn conn(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.conn
            .lock()
            .map_err(|err| StoreError::Lock(err.to_string()))
    }

    // ---- sessions ----------------------------------------------------

    /// inserts a session row and returns it.
    pub fn create_session(&self, new: &NewSession) -> Result<SessionRow, StoreError> {
        let now = now_seconds();
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO sessions (id, title, state, owner_host, owner_epoch, cwd,
                                   repo_id, model, effort, created_at, updated_at)
             VALUES (?1, ?2, 'active', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            params![
                new.id,
                new.title,
                new.owner_host,
                i64::try_from(new.owner_epoch).unwrap_or(i64::MAX),
                new.cwd,
                new.repo_id,
                new.model,
                new.effort,
                now,
            ],
        )?;
        drop(conn);
        self.get_session(&new.id)?
            .ok_or_else(|| StoreError::SessionNotFound(new.id.clone()))
    }

    /// writes a session row and its log the way another daemon held them: the id, the
    /// timestamps, the model and effort pins and every event's seq and time are kept.
    ///
    /// a row already here under that id is replaced rather than merged: a moved session's
    /// log is the source of truth, so whatever a stale copy held gives way to it.
    pub fn import_session(&self, row: &SessionRow, events: &[Event]) -> Result<(), StoreError> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM events WHERE session_id = ?1", params![row.id])?;
        tx.execute("DELETE FROM sessions WHERE id = ?1", params![row.id])?;
        tx.execute(
            "INSERT INTO sessions (id, title, state, owner_host, owner_epoch, cwd,
                                   repo_id, model, effort, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                row.id,
                row.title,
                row.state.as_str(),
                row.owner_host,
                i64::try_from(row.owner_epoch).unwrap_or(i64::MAX),
                row.cwd,
                row.repo_id,
                row.model,
                row.effort,
                row.created_at,
                row.updated_at,
            ],
        )?;
        for event in events {
            let stored = stored_payload(&tx, &event.payload)?;
            tx.execute(
                "INSERT INTO events (session_id, seq, kind, payload, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    row.id,
                    i64::try_from(event.seq).unwrap_or(i64::MAX),
                    event.kind,
                    stored,
                    event.at,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// appends received events to a session that is being moved, keeping each event's
    /// seq and time: the log is the source's, not one this daemon renumbered.
    pub fn import_events(&self, session_id: &str, events: &[Event]) -> Result<(), StoreError> {
        if events.is_empty() {
            return Ok(());
        }
        if self.get_session(session_id)?.is_none() {
            return Err(StoreError::SessionNotFound(session_id.to_owned()));
        }
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for event in events {
            let stored = stored_payload(&tx, &event.payload)?;
            tx.execute(
                "INSERT INTO events (session_id, seq, kind, payload, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    session_id,
                    i64::try_from(event.seq).unwrap_or(i64::MAX),
                    event.kind,
                    stored,
                    event.at,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// the session row, or `None`.
    pub fn get_session(&self, id: &str) -> Result<Option<SessionRow>, StoreError> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                "SELECT id, title, state, owner_host, owner_epoch, cwd, repo_id,
                        model, effort, created_at, updated_at
                 FROM sessions WHERE id = ?1",
                params![id],
                map_session,
            )
            .optional()?;
        row.transpose()
    }

    /// every live session summary, newest first.
    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let sql = format!("{SESSION_COLUMNS} WHERE state != 'deleted' ORDER BY updated_at DESC");
        self.query_sessions(&sql)
    }

    /// every session summary including deleted ones, newest first.
    pub fn list_sessions_including_deleted(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let sql = format!("{SESSION_COLUMNS} ORDER BY updated_at DESC");
        self.query_sessions(&sql)
    }

    fn query_sessions(&self, sql: &str) -> Result<Vec<SessionSummary>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], map_session)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??.summary());
        }
        Ok(out)
    }

    /// moves one column of a session's row, and names the session that is not there.
    ///
    /// `column` is a literal from this crate, never a caller's string, so it is interpolated
    /// rather than bound; the value is bound.
    fn set_field(&self, id: &str, column: &str, value: &str) -> Result<(), StoreError> {
        let conn = self.conn()?;
        let changed = conn.execute(
            &format!("UPDATE sessions SET {column} = ?2, updated_at = ?3 WHERE id = ?1"),
            params![id, value, now_seconds()],
        )?;
        if changed == 0 {
            return Err(StoreError::SessionNotFound(id.to_owned()));
        }
        Ok(())
    }

    /// updates the session's lifecycle state.
    pub fn set_session_state(&self, id: &str, state: SessionState) -> Result<(), StoreError> {
        self.set_field(id, "state", state.as_str())
    }

    /// updates the session's title.
    pub fn rename_session(&self, id: &str, title: &str) -> Result<(), StoreError> {
        self.set_field(id, "title", title)
    }

    /// updates the pinned reasoning effort.
    pub fn set_session_effort(&self, id: &str, effort: &str) -> Result<(), StoreError> {
        self.set_field(id, "effort", effort)
    }

    /// updates the working directory.
    pub fn set_session_cwd(&self, id: &str, cwd: &str) -> Result<(), StoreError> {
        self.set_field(id, "cwd", cwd)
    }

    /// updates the pinned model.
    pub fn set_session_model(&self, id: &str, model: &str) -> Result<(), StoreError> {
        self.set_field(id, "model", model)
    }

    // ---- events ------------------------------------------------------

    /// appends one event, allocating the next `seq` inside a single immediate transaction.
    pub fn append_event(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<u64, StoreError> {
        self.append_event_stored(session_id, kind, payload)
            .map(|(seq, _)| seq)
    }

    /// the same append, handing back the payload as it was written.
    ///
    /// the payload version is stamped here, the one write path, so no caller can forget it:
    /// it used to be stamped by the daemon, which left every other writer to this table
    /// writing a payload a reader could not version. a caller that pushes the event onward
    /// gets back exactly what the log holds, rather than what it handed in.
    pub fn append_event_stored(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<(u64, Value), StoreError> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM events WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;

        let mut payload = payload.clone();
        if let Value::Object(map) = &mut payload {
            map.entry("v").or_insert(json!(PAYLOAD_VERSION));
        }
        // only a payload with something large in it is copied again to be spilled: the common
        // one is stored exactly as it is handed back.
        let stored = stored_payload(&tx, &payload)?;

        tx.execute(
            "INSERT INTO events (session_id, seq, kind, payload, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id, seq, kind, stored, now_seconds()],
        )?;
        tx.execute(
            "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
            params![session_id, now_seconds()],
        )?;
        tx.commit()?;
        Ok((u64::try_from(seq).unwrap_or(u64::MAX), payload))
    }

    /// events with `seq` greater than `from_seq`, in order.
    pub fn events_since(
        &self,
        session_id: &str,
        from_seq: u64,
        limit: usize,
    ) -> Result<(Vec<Event>, bool), StoreError> {
        self.events_between(session_id, from_seq, None, limit)
    }

    /// the same, bounded above by `to_seq` when the caller asked for a window.
    pub fn events_between(
        &self,
        session_id: &str,
        from_seq: u64,
        to_seq: Option<u64>,
        limit: usize,
    ) -> Result<(Vec<Event>, bool), StoreError> {
        self.events_window(session_id, from_seq, to_seq, limit, Some(PAGE_BYTE_BUDGET))
    }

    /// one ordered read of the log. `budget` caps the serialised bytes of a page that has to
    /// fit one frame; a reader that never puts the events on the wire passes `None`, so a
    /// long session is not cut off at its oldest events.
    fn events_window(
        &self,
        session_id: &str,
        from_seq: u64,
        to_seq: Option<u64>,
        limit: usize,
        budget: Option<usize>,
    ) -> Result<(Vec<Event>, bool), StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT session_id, seq, kind, payload, created_at
             FROM events WHERE session_id = ?1 AND seq > ?2 AND seq <= ?3
             ORDER BY seq ASC LIMIT ?4",
        )?;
        let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let rows = stmt.query_map(
            params![
                session_id,
                i64::try_from(from_seq).unwrap_or(i64::MAX),
                to_seq.map_or(i64::MAX, |to| i64::try_from(to).unwrap_or(i64::MAX)),
                fetch
            ],
            |row| {
                let raw: String = row.get(3)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    raw,
                    row.get::<_, i64>(4)?,
                ))
            },
        )?;

        // a page is bounded by its size as well as by its count: whatever the session holds,
        // the page has to fit the frame it is sent in.
        let mut events: Vec<Event> = Vec::new();
        let mut bytes = 0usize;
        let mut more = false;
        for row in rows {
            let (sid, seq, kind, raw, at) = row?;
            let mut payload: Value = serde_json::from_str(&raw)?;
            check_version(&kind, seq, &payload)?;
            expand(&conn, &mut payload)?;
            let event = Event::new(
                sid,
                u64::try_from(seq).unwrap_or(u64::MAX),
                kind,
                at,
                payload,
            );
            let size = serde_json::to_string(&event)?.len().saturating_add(1);
            // one event is always returned, however large: without it the reader would be
            // handed an empty page with `more` set and never move off the same seq.
            let over_budget = budget
                .is_some_and(|budget| !events.is_empty() && bytes.saturating_add(size) > budget);
            if events.len() >= limit || over_budget {
                more = true;
                break;
            }
            bytes = bytes.saturating_add(size);
            events.push(event);
        }

        Ok((events, more))
    }

    /// the newest seq in the session's log, 0 when empty.
    pub fn last_seq(&self, session_id: &str) -> Result<u64, StoreError> {
        let conn = self.conn()?;
        let seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(seq).unwrap_or(u64::MAX))
    }

    /// the newest `limit` events, in order.
    ///
    /// a window taken from seq 0 is the *oldest* events, which on a long session is the
    /// beginning of a conversation that has long since moved on: the model then answers with
    /// the first few turns and never sees the work it is in the middle of.
    pub fn events_tail(&self, session_id: &str, limit: usize) -> Result<Vec<Event>, StoreError> {
        let last = self.last_seq(session_id)?;
        let span = u64::try_from(limit).unwrap_or(u64::MAX);
        let from = last.saturating_sub(span);
        // no frame budget here: this is a reader's view of the conversation, not a page
        // sent to a client, so it must end on the newest event whatever the log's size.
        self.events_window(session_id, from, None, limit, None)
            .map(|(events, _)| events)
    }

    /// the last event of any of `kinds` for a session.
    pub fn last_event_of_kind(
        &self,
        session_id: &str,
        kinds: &[&str],
    ) -> Result<Option<Event>, StoreError> {
        // no kind is no event: a query built from an empty list is `IN ()`, which sqlite
        // refuses, so the answer is given here rather than as a syntax error.
        if kinds.is_empty() {
            return Ok(None);
        }
        let conn = self.conn()?;
        let placeholders = (0..kinds.len())
            .map(|i| format!("?{}", i.saturating_add(2)))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT session_id, seq, kind, payload, created_at FROM events
             WHERE session_id = ?1 AND kind IN ({placeholders})
             ORDER BY seq DESC LIMIT 1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bound: Vec<&dyn rusqlite::ToSql> = Vec::new();
        bound.push(&session_id);
        for kind in kinds {
            bound.push(kind);
        }
        let row = stmt
            .query_row(bound.as_slice(), |row| {
                let raw: String = row.get(3)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    raw,
                    row.get::<_, i64>(4)?,
                ))
            })
            .optional()?;
        match row {
            None => Ok(None),
            Some((sid, seq, kind, raw, at)) => {
                let mut payload: Value = serde_json::from_str(&raw)?;
                check_version(&kind, seq, &payload)?;
                expand(&conn, &mut payload)?;
                Ok(Some(Event::new(
                    sid,
                    u64::try_from(seq).unwrap_or(u64::MAX),
                    kind,
                    at,
                    payload,
                )))
            }
        }
    }

    /// tool calls with no terminal event, in the given seq range.
    pub fn unmatched_tool_calls(
        &self,
        session_id: &str,
        after_seq: u64,
    ) -> Result<Vec<String>, StoreError> {
        use sa_proto::session::kinds;

        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT kind, payload FROM events
             WHERE session_id = ?1 AND seq > ?2 AND kind IN ('{}', '{}', '{}')
             ORDER BY seq ASC",
            kinds::TOOL_REQUESTED,
            kinds::TOOL_COMPLETED,
            kinds::TOOL_FAILED
        ))?;
        let rows = stmt.query_map(
            params![session_id, i64::try_from(after_seq).unwrap_or(i64::MAX)],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;

        let mut pending: Vec<String> = Vec::new();
        for row in rows {
            let (kind, raw) = row?;
            let payload: Value = serde_json::from_str(&raw)?;
            let call_id = payload
                .get("call_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if kind == kinds::TOOL_REQUESTED {
                pending.push(call_id);
            } else if let Some(pos) = pending.iter().position(|id| id == &call_id) {
                pending.remove(pos);
            }
        }
        Ok(pending)
    }

    /// sessions whose last turn event is a start, not a terminal. the state a
    /// session is in says nothing about whether a turn of it is still open: a daemon that
    /// died mid-turn leaves one behind whatever state the session was last set to, and a
    /// sweep that only looked at active sessions would never clean it up. the one exception
    /// is a session handed to another host: its turn belongs to that host now.
    pub fn open_turns(&self) -> Result<Vec<OpenTurn>, StoreError> {
        use sa_proto::session::kinds;

        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT id FROM sessions WHERE state != 'relocated'")?;
        let ids: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        drop(conn);

        let mut out = Vec::new();
        for id in ids {
            let mut terminals = vec![kinds::TURN_STARTED];
            terminals.extend_from_slice(kinds::TURN_TERMINAL);
            let Some(last) = self.last_event_of_kind(&id, &terminals)? else {
                continue;
            };
            if last.kind != kinds::TURN_STARTED {
                continue;
            }
            let turn_id = last
                .payload
                .get("turn_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let pending = self.unmatched_tool_calls(&id, last.seq)?;
            out.push(OpenTurn {
                session_id: id,
                turn_id,
                pending_calls: pending,
            });
        }
        Ok(out)
    }

    // ---- blobs -------------------------------------------------------

    /// the blob bytes for a hash.
    pub fn get_blob(&self, hash: &str) -> Result<Vec<u8>, StoreError> {
        let conn = self.conn()?;
        let data: Option<Vec<u8>> = conn
            .query_row(
                "SELECT data FROM blobs WHERE hash = ?1",
                params![hash],
                |row| row.get(0),
            )
            .optional()?;
        data.ok_or_else(|| StoreError::MissingBlob(hash.to_owned()))
    }

    /// how many blobs the table holds.
    #[must_use]
    pub fn blob_count(&self) -> usize {
        self.conn()
            .ok()
            .and_then(|conn| {
                conn.query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get::<_, i64>(0))
                    .ok()
            })
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0)
    }
}

fn map_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<SessionRow, StoreError>> {
    let state_raw: String = row.get(2)?;
    let Some(state) = SessionState::parse(&state_raw) else {
        return Ok(Err(StoreError::UnknownState(state_raw)));
    };
    Ok(Ok(SessionRow {
        id: row.get(0)?,
        title: row.get(1)?,
        state,
        owner_host: row.get(3)?,
        owner_epoch: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
        cwd: row.get(5)?,
        repo_id: row.get(6)?,
        model: row.get(7)?,
        effort: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    }))
}

/// the payload json as it is stored: version stamped, oversized strings spilled.
fn stored_payload(conn: &Connection, payload: &Value) -> Result<String, StoreError> {
    let mut payload = payload.clone();
    if let Value::Object(map) = &mut payload {
        map.entry("v").or_insert(json!(PAYLOAD_VERSION));
    }
    if needs_spill(&payload) {
        let mut spilled = payload;
        spill(conn, &mut spilled)?;
        return Ok(serde_json::to_string(&spilled)?);
    }
    Ok(serde_json::to_string(&payload)?)
}

/// whether anything in this payload is large enough to move to the blob table.
fn needs_spill(value: &Value) -> bool {
    match value {
        Value::String(text) => text.len() > BLOB_THRESHOLD,
        Value::Array(items) => items.iter().any(needs_spill),
        Value::Object(map) => map.values().any(needs_spill),
        _ => false,
    }
}

/// replaces oversized strings with blob references.
fn spill(conn: &Connection, value: &mut Value) -> Result<(), StoreError> {
    match value {
        Value::String(text) if text.len() > BLOB_THRESHOLD => {
            let mut hasher = Sha256::new();
            hasher.update(text.as_bytes());
            let hash = hex(&hasher.finalize());
            conn.execute(
                "INSERT OR IGNORE INTO blobs (hash, bytes, data) VALUES (?1, ?2, ?3)",
                params![
                    hash,
                    i64::try_from(text.len()).unwrap_or(i64::MAX),
                    text.as_bytes()
                ],
            )?;
            *value = json!({"$blob": hash, "bytes": text.len()});
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                spill(conn, item)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (_, item) in map.iter_mut() {
                spill(conn, item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// refuses a payload written by a newer version than this build reads. every payload says
/// which version wrote it, so a field that moved is a gap rather than a wrong answer.
fn check_version(kind: &str, seq: i64, payload: &Value) -> Result<(), StoreError> {
    if let Some(version) = payload.get("v").and_then(Value::as_u64) {
        if version > PAYLOAD_VERSION {
            return Err(StoreError::PayloadVersion {
                kind: kind.to_owned(),
                seq: u64::try_from(seq).unwrap_or(u64::MAX),
                version,
                expected: PAYLOAD_VERSION,
            });
        }
    }
    Ok(())
}

/// re-inlines blob references on read.
fn expand(conn: &Connection, value: &mut Value) -> Result<(), StoreError> {
    match value {
        Value::Object(map) => {
            if map.len() == 2 {
                if let (Some(Value::String(hash)), Some(_)) =
                    (map.get("$blob").cloned().as_ref(), map.get("bytes"))
                {
                    let hash = hash.clone();
                    let data: Option<Vec<u8>> = conn
                        .query_row(
                            "SELECT data FROM blobs WHERE hash = ?1",
                            params![hash],
                            |row| row.get(0),
                        )
                        .optional()?;
                    let bytes = data.ok_or(StoreError::MissingBlob(hash))?;
                    *value = Value::String(String::from_utf8_lossy(&bytes).into_owned());
                    return Ok(());
                }
            }
            for (_, item) in map.iter_mut() {
                expand(conn, item)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                expand(conn, item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        write!(out, "{byte:02x}").unwrap_or(());
    }
    out
}

fn migrate(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS events (
             id INTEGER PRIMARY KEY,
             session_id TEXT NOT NULL,
             seq INTEGER NOT NULL,
             kind TEXT NOT NULL,
             payload TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             UNIQUE(session_id, seq)
         );
         CREATE TABLE IF NOT EXISTS sessions (
             id TEXT PRIMARY KEY,
             title TEXT NOT NULL,
             state TEXT NOT NULL,
             owner_host TEXT NOT NULL,
             owner_epoch INTEGER NOT NULL,
             cwd TEXT NOT NULL,
             repo_id TEXT,
             model TEXT,
             effort TEXT,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS blobs (
             hash TEXT PRIMARY KEY,
             bytes INTEGER NOT NULL,
             data BLOB NOT NULL
         );
         CREATE TABLE IF NOT EXISTS web_sessions (
             id TEXT PRIMARY KEY,
             created_at INTEGER NOT NULL,
             expires_at INTEGER NOT NULL,
             peer TEXT
         );
         CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);
         INSERT INTO schema_version (version)
             SELECT {SCHEMA_VERSION} WHERE NOT EXISTS (SELECT 1 FROM schema_version);"
    ))?;
    let mut version: i64 =
        conn.query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
            row.get(0)
        })?;

    // one step per version bump: each brings the schema the database was left at up to this
    // one, so a state directory survives an upgrade instead of being thrown away.
    if version < SCHEMA_VERSION {
        // 4: fork is gone, so the column it filled has nothing left to say.
        conn.execute_batch(
            "ALTER TABLE sessions DROP COLUMN parent_id;
             UPDATE schema_version SET version = 4;",
        )?;
        version = 4;
    }

    // a database from a newer build is refused rather than guessed at.
    if version != SCHEMA_VERSION {
        return Err(StoreError::UnknownState(format!(
            "schema version {version}, expected {SCHEMA_VERSION}"
        )));
    }
    Ok(())
}
