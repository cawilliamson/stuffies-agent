//! the single implementation of every protocol method.
//!
//! transports are carriers around this type. adding a transport must not add a code path
//! here, and adding a method must not require touching a transport. that is what keeps a unix
//! socket, a stdio proxy, an in-process pair and an HTTP carrier from drifting apart.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use sa_proto::error::{code, RpcError};
use sa_proto::rpc::{
    HelloParams, HelloResult, PingResult, Request, Response, DAEMON_VERSION, PROTOCOL_VERSION,
};
use sa_proto::session::{
    AttachParams, CreateSessionParams, ListSessionsParams, ReplayParams,
    SessionTransferBeginParams, SessionTransferEventsParams, SessionTransferFinishParams,
    SessionTransferListParams, SessionTransferWriteParams, SteerParams, TurnStartParams,
};
use serde_json::{json, Value};

use crate::manager::Manager;
use crate::term;

/// per-connection protocol state.
#[derive(Debug)]
pub struct ConnState {
    conn: u64,
    client: Option<String>,
    handshaken: bool,
}

impl ConnState {
    /// a fresh connection, not yet handshaken.
    #[must_use]
    pub const fn new(conn: u64) -> Self {
        Self {
            conn,
            client: None,
            handshaken: false,
        }
    }

    /// whether `hello` has been accepted on this connection.
    #[must_use]
    pub const fn is_handshaken(&self) -> bool {
        self.handshaken
    }

    /// the connection's id, as the manager registers it.
    #[must_use]
    pub const fn conn(&self) -> u64 {
        self.conn
    }

    /// the client's name from `hello`, or `unknown` before it.
    #[must_use]
    pub fn client(&self) -> &str {
        self.client.as_deref().unwrap_or("unknown")
    }
}

/// unique per process start, even when two daemons start in the same nanosecond.
fn new_instance_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = crate::clock::now_nanos();
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{seq}", std::process::id())
}

/// the one place every protocol method is implemented.
pub struct Dispatcher {
    started: Instant,
    instance_id: String,
    manager: Arc<Manager>,
    /// the shells open on this daemon, one per connection that asked for one.
    terms: Arc<term::Hub>,
}

impl Dispatcher {
    /// a dispatcher over the manager, with uptime starting now.
    #[must_use]
    pub fn new(manager: Arc<Manager>) -> Self {
        Self {
            started: crate::clock::now(),
            instance_id: new_instance_id(),
            terms: Arc::new(term::Hub::new(Arc::clone(&manager))),
            manager,
        }
    }

    /// stops every terminal a connection opened. a shell belongs to the connection that
    /// opened it, so it goes when that connection does.
    pub fn close_terminals(&self, conn: u64) {
        self.terms.close_owned(conn);
    }

    /// seconds since the dispatcher started.
    #[must_use]
    pub fn uptime_seconds(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// handles one request. a frame without an id is a notification: json-rpc says it is
    /// performed and never answered. returning before the dispatch made it a silent no-op,
    /// which is the one failure mode a fire-and-forget caller cannot see.
    pub fn handle(&self, conn: &mut ConnState, req: Request) -> Option<Response> {
        let notification = req.is_notification();
        let response = self.dispatch(conn, req);
        if notification {
            // nobody is waiting for it, so an error is recorded rather than sent.
            if let Some(error) = &response.error {
                tracing::debug!(%error, "notification failed");
            }
            return None;
        }
        Some(response)
    }

    fn dispatch(&self, conn: &mut ConnState, req: Request) -> Response {
        let id = req.id.clone();
        match self.call(conn, req) {
            Ok(result) => Response::ok(id, result),
            Err(error) => Response::err(id, error),
        }
    }

    fn call(&self, conn: &mut ConnState, req: Request) -> Result<Value, RpcError> {
        if !conn.handshaken {
            if req.method != "hello" {
                return Err(RpcError::new(
                    code::HANDSHAKE_REQUIRED,
                    format!("first message must be hello, got {}", req.method),
                ));
            }
            return self.hello(conn, req.params);
        }

        let params = req.params.unwrap_or(Value::Null);
        // alphabetical: this is the protocol surface, and the only way to see whether a
        // method is handled is to read it as a list.
        match req.method.as_str() {
            "checkpoint.list" => self.checkpoint_list(&params),
            "checkpoint.rewind" => self.checkpoint_rewind(&params),
            "events.replay" => self.events_replay(&params),
            "events.subscribe" => self.events_subscribe(conn, &params),
            "events.unsubscribe" => self.events_unsubscribe(&params),
            "goal.set" => self.goal_set(&params),
            "goal.status" => self.goal_status(&params),
            "goal.stop" => self.goal_stop(&params),
            "hello" => self.hello(conn, Some(params)),
            "key.add" => self.key_add(&params),
            "key.delete" => self.key_delete(&params),
            "key.export" => self.key_export(),
            "key.list" => self.key_list(),
            "key.select" => self.key_select(&params),
            "key.sync" => self.key_sync(&params),
            "lsp.list" => self.lsp_list(),
            "mcp.list" => self.mcp_list(),
            "model.effort" => self.model_effort(&params),
            "model.list" => self.model_list(),
            "model.select" => self.model_select(&params),
            "ping" => self.ping(),
            "project.add" => self.project_add(&params),
            "project.clone" => self.project_clone(conn, &params),
            "project.delete" => self.project_delete(&params),
            "project.group.add" => self.project_group_add(&params),
            "project.group.delete" => self.project_group_delete(&params),
            "project.handback" => self.project_handback(conn, &params),
            "project.handover" => self.project_handover(conn, &params),
            "project.list" => self.project_list(),
            "project.transfer.abort" => self.project_transfer_abort(&params),
            "project.transfer.export.abort" => self.project_transfer_export_abort(&params),
            "project.transfer.export.begin" => self.project_transfer_export_begin(&params),
            "project.transfer.export.finish" => self.project_transfer_export_finish(&params),
            "project.transfer.export.manifest" => self.project_transfer_export_manifest(&params),
            "project.transfer.export.read" => self.project_transfer_export_read(&params),
            "project.transfer.export.select" => self.project_transfer_export_select(&params),
            "project.transfer.import.abort" => self.project_transfer_import_abort(&params),
            "project.transfer.import.begin" => self.project_transfer_import_begin(&params),
            "project.transfer.import.finish" => self.project_transfer_import_finish(&params),
            "project.transfer.import.write" => self.project_transfer_import_write(&params),
            "project.update" => self.project_update(conn, &params),
            "provider.activate" => self.provider_activate(&params),
            "provider.delete" => self.provider_delete(&params),
            "provider.list" => self.provider_list(),
            "provider.save" => self.provider_save(&params),
            "provider.verify" => self.provider_verify(conn, &params),
            "session.attach" => self.session_attach(&params),
            "session.create" => self.session_create(conn, &params),
            "session.cwd" => self.session_cwd(&params),
            "session.delete" => self.session_delete(&params),
            "session.list" => self.session_list(&params),
            "session.rename" => self.session_rename(&params),
            "session.restore" => self.session_restore(&params),
            "session.transfer.begin" => self.session_transfer_begin(&params),
            "session.transfer.events" => self.session_transfer_events(&params),
            "session.transfer.finish" => self.session_transfer_finish(&params),
            "session.transfer.list" => self.session_transfer_list(&params),
            "session.transfer.write" => self.session_transfer_write(&params),
            "session.usage" => self.session_usage(&params),
            "term.close" => self.term_close(&params),
            "term.input" => self.term_input(&params),
            "term.open" => self.term_open(conn, &params),
            "term.resize" => self.term_resize(&params),
            "turn.cancel" => self.turn_cancel(&params),
            "turn.dequeue" => self.turn_dequeue(&params),
            "turn.follow_up" => self.turn_follow_up(&params),
            "turn.queue_drop" => self.turn_queue_drop(&params),
            "turn.resume" => self.turn_resume(&params),
            "turn.start" => self.turn_start(conn, &params),
            "turn.status" => self.turn_status(&params),
            "turn.steer" => self.turn_steer(&params),
            other => Err(RpcError::method_not_found(other)),
        }
    }

    fn hello(&self, conn: &mut ConnState, params: Option<Value>) -> Result<Value, RpcError> {
        let params: HelloParams = params
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| RpcError::new(code::INVALID_PARAMS, format!("bad hello params: {e}")))?
            .ok_or_else(|| RpcError::new(code::INVALID_PARAMS, "hello requires params"))?;

        if params.protocol != PROTOCOL_VERSION {
            return Err(RpcError::new(
                code::VERSION_MISMATCH,
                format!(
                    "protocol version mismatch: daemon speaks {}, client speaks {}",
                    PROTOCOL_VERSION, params.protocol
                ),
            )
            .with_data(json!({"daemon": PROTOCOL_VERSION, "client": params.protocol})));
        }

        conn.handshaken = true;
        conn.client = Some(params.client);
        Ok(json!(HelloResult::new(
            PROTOCOL_VERSION,
            DAEMON_VERSION,
            sa_proto::BUILD_REV,
            self.instance_id.clone(),
        )))
    }

    // uniform with every other dispatch arm: the caller expects a Result.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "uniform with every other dispatch arm: callers expect a Result"
    )]
    fn ping(&self) -> Result<Value, RpcError> {
        Ok(json!(PingResult::new(
            DAEMON_VERSION,
            self.uptime_seconds(),
            self.manager.list_sessions().map_or(0, |s| s.len() as u64),
            sa_proto::BUILD_REV,
        )))
    }

    fn session_create(&self, conn: &ConnState, params: &Value) -> Result<Value, RpcError> {
        let params: CreateSessionParams = parse(params)?;
        let result = self
            .manager
            .create_session(&params.cwd, params.title, conn.client())
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(result))
    }

    fn session_list(&self, params: &Value) -> Result<Value, RpcError> {
        let params: ListSessionsParams = if params.is_null() {
            ListSessionsParams::default()
        } else {
            parse(params)?
        };
        let sessions = if params.include_deleted {
            self.manager.list_sessions_including_deleted()
        } else {
            self.manager.list_sessions()
        }
        .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(sessions))
    }

    /// history for one session. sessions are not owned by a connection: any number of
    /// clients may hold the same one, which is what lets several windows show it at once.
    fn session_attach(&self, params: &Value) -> Result<Value, RpcError> {
        let params: AttachParams = parse(params)?;
        let limit = params.limit.unwrap_or(500).clamp(1, 5000);
        let result = self
            .manager
            .attach(&params.session_id, params.from_seq, limit)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(result))
    }

    fn session_rename(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let title = string_field(params, "title")?;
        self.manager
            .rename_session(&session_id, &title)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    fn session_cwd(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let cwd = string_field(params, "cwd")?;
        let cwd = self
            .manager
            .set_cwd(&session_id, &cwd)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"cwd": cwd}))
    }

    fn session_delete(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        self.manager
            .delete_session(&session_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    /// the sessions working in a project, described for the daemon carrying it away.
    fn session_transfer_list(&self, params: &Value) -> Result<Value, RpcError> {
        let params: SessionTransferListParams = parse(params)?;
        let sessions = self
            .manager
            .export_project_sessions(&params.group, &params.name)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"sessions": sessions}))
    }

    /// one page of a session's log on its way to another daemon.
    fn session_transfer_events(&self, params: &Value) -> Result<Value, RpcError> {
        let params: SessionTransferEventsParams = parse(params)?;
        let page = self
            .manager
            .transfer_session_events(
                &params.session_id,
                params.from_seq,
                params.limit.unwrap_or(500).clamp(1, 5000),
            )
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(page))
    }

    /// receives a session's row before its log.
    fn session_transfer_begin(&self, params: &Value) -> Result<Value, RpcError> {
        let params: SessionTransferBeginParams = parse(params)?;
        self.manager
            .transfer_session_begin(&params.group, &params.name, &params.session)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    /// appends one page of a received log.
    fn session_transfer_write(&self, params: &Value) -> Result<Value, RpcError> {
        let params: SessionTransferWriteParams = parse(params)?;
        self.manager
            .transfer_session_write(&params.session_id, &params.events)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    /// the whole log has arrived: the session is live here.
    fn session_transfer_finish(&self, params: &Value) -> Result<Value, RpcError> {
        let params: SessionTransferFinishParams = parse(params)?;
        self.manager
            .transfer_session_finish(&params.session_id, params.state)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"session_id": params.session_id}))
    }

    fn session_usage(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let usage = self
            .manager
            .usage(&session_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(usage))
    }

    fn checkpoint_list(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let entries = self
            .manager
            .checkpoints(&session_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(entries
            .into_iter()
            .map(|entry| json!({
                "id": entry.id,
                "session_id": entry.session_id,
                "seq": entry.seq,
                "at": entry.at,
            }))
            .collect::<Vec<_>>()))
    }

    fn checkpoint_rewind(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let checkpoint = string_field(params, "id")?;
        let files = self
            .manager
            .rewind(&session_id, &checkpoint)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"id": checkpoint, "files": files}))
    }

    fn session_restore(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        self.manager
            .restore_session(&session_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    fn turn_start(&self, conn: &ConnState, params: &Value) -> Result<Value, RpcError> {
        let params: TurnStartParams = parse(params)?;
        let result = self
            .manager
            .start_turn(&crate::manager::NewTurn {
                session_id: &params.session_id,
                prompt: &params.prompt,
                images: &params.images,
                detach: params.detach,
                client: Some(conn.client()),
                resumed_from: None,
                continue_final: params.continue_final,
            })
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(result))
    }

    fn turn_steer(&self, params: &Value) -> Result<Value, RpcError> {
        let params: SteerParams = parse(params)?;
        self.manager
            .steer(&params.session_id, &params.prompt)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"disposition": "queued"}))
    }

    /// a message for after the running turn, rather than inside it.
    fn turn_follow_up(&self, params: &Value) -> Result<Value, RpcError> {
        let params: SteerParams = parse(params)?;
        self.manager
            .follow_up(&params.session_id, &params.prompt)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"disposition": "queued"}))
    }

    /// takes one queued message back out, for editing or discarding.
    fn turn_queue_drop(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let queue = string_field(params, "queue")?;
        let index = params
            .get("index")
            .and_then(Value::as_u64)
            .map_or(0, |index| usize::try_from(index).unwrap_or(0));
        let state = self
            .manager
            .drop_queued(&session_id, &queue, index)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(state))
    }

    /// takes back everything queued so a client can restore it to the editor.
    fn turn_dequeue(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let queue = self
            .manager
            .dequeue(&session_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(queue))
    }

    /// opens a shell on the daemon's host behind a pty. output is pushed to this
    /// connection as `term.output`; no other client sees it and nothing is persisted.
    fn term_open(&self, conn: &ConnState, params: &Value) -> Result<Value, RpcError> {
        let (cols, rows) = term::size(params);
        let cwd = params.get("cwd").and_then(Value::as_str);
        if let Some(cwd) = cwd {
            if let Some((key, reason)) = self.manager.project_lock_for_cwd(cwd) {
                return Err(RpcError::new(
                    code::INVALID_PARAMS,
                    format!("project {key} is locked: {reason}"),
                ));
            }
        }
        let id = self
            .terms
            .open(conn.conn(), cwd, cols, rows)
            .map_err(term::TermError::into_rpc)?;
        Ok(json!({"term_id": id}))
    }

    fn term_input(&self, params: &Value) -> Result<Value, RpcError> {
        let id = term::term_id(params)?;
        let data = params
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(code::INVALID_PARAMS, "data required"))?;
        let bytes = term::decode(data)?;
        self.terms
            .input(&id, &bytes)
            .map_err(term::TermError::into_rpc)?;
        Ok(json!({}))
    }

    fn term_resize(&self, params: &Value) -> Result<Value, RpcError> {
        let id = term::term_id(params)?;
        let (cols, rows) = term::size(params);
        self.terms
            .resize(&id, cols, rows)
            .map_err(term::TermError::into_rpc)?;
        Ok(json!({}))
    }

    fn term_close(&self, params: &Value) -> Result<Value, RpcError> {
        let id = term::term_id(params)?;
        self.terms.close(&id).map_err(term::TermError::into_rpc)?;
        Ok(json!({}))
    }

    fn turn_cancel(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        self.manager
            .cancel_turn(&session_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    fn turn_status(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        Ok(json!(self.manager.turn_status(&session_id)))
    }

    fn turn_resume(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let result = self
            .manager
            .resume_turn(&session_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(result))
    }

    fn events_replay(&self, params: &Value) -> Result<Value, RpcError> {
        let params: ReplayParams = parse(params)?;
        let limit = params.limit.unwrap_or(500).clamp(1, 5000);
        let result = self
            .manager
            .replay(&params.session_id, params.from_seq, params.to_seq, limit)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(result))
    }

    fn events_subscribe(&self, conn: &ConnState, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let from_seq = params.get("from_seq").and_then(Value::as_u64).unwrap_or(0);
        let exclude = params
            .get("filter")
            .and_then(|f| f.get("exclude_kinds"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let subscription_id = self
            .manager
            .subscribe(conn.conn(), &session_id, exclude)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"subscription_id": subscription_id, "from_seq": from_seq}))
    }

    fn events_unsubscribe(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .get("subscription_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| RpcError::new(code::INVALID_PARAMS, "subscription_id required"))?;
        self.manager.unsubscribe(id);
        Ok(json!({}))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "uniform with every other dispatch arm: callers expect a Result"
    )]
    fn model_list(&self) -> Result<Value, RpcError> {
        let models = self.manager.models();
        Ok(json!(models
            .into_iter()
            .map(|model| {
                let id = model.id;
                let context_limit = model.context_limit;
                let effort_levels = model.effort_levels;
                let mut entry = json!({
                    "id": id,
                    "capabilities": ["tools", "streaming"],
                    // the endpoint's own values, in its own order. empty means none.
                    "effort_levels": effort_levels,
                });
                // absent when the endpoint did not say, so a client shows no guess.
                if let Some(limit) = context_limit {
                    if let Some(object) = entry.as_object_mut() {
                        object.insert("context_limit".to_owned(), json!(limit));
                    }
                }
                entry
            })
            .collect::<Vec<_>>()))
    }

    /// sets the goal a session keeps working toward, and hands back the loop's state.
    fn goal_set(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let text = string_field(params, "text")?;
        let max = params
            .get("max_iterations")
            .and_then(Value::as_u64)
            .map_or(Manager::GOAL_MAX_NUDGES, |asked| {
                u32::try_from(asked).unwrap_or(u32::MAX)
            });
        let status = self
            .manager
            .set_goal(&session_id, &text, max)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(status))
    }

    fn goal_status(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let status = self
            .manager
            .goal_status(&session_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(status))
    }

    fn goal_stop(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let status = self
            .manager
            .stop_goal(&session_id, "user")
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(status))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "uniform with every other dispatch arm: callers expect a Result"
    )]
    fn project_list(&self) -> Result<Value, RpcError> {
        let projects: Vec<Value> = self
            .manager
            .list_projects()
            .into_iter()
            .map(|project| {
                let (files, folders) = crate::project::count_entries(&project.path);
                let lock_reason = self
                    .manager
                    .project_lock_reason(&project.group, &project.name);
                json!({
                    "group": project.group,
                    "name": project.name,
                    "path": project.path.display().to_string(),
                    "key": project.key(),
                    "files": files,
                    "folders": folders,
                    "locked": lock_reason.is_some(),
                    "lock_reason": lock_reason,
                })
            })
            .collect();
        Ok(json!({
            "projects": projects,
            "groups": self.manager.project_groups(),
        }))
    }

    fn project_update(&self, conn: &ConnState, params: &Value) -> Result<Value, RpcError> {
        let group = string_field(params, "group")?;
        let name = string_field(params, "name")?;
        let job_id = self
            .manager
            .start_update(conn.conn(), &group, &name)
            .map_err(|err| RpcError::new(code::INVALID_PARAMS, err.to_string()))?;
        Ok(json!({"job_id": job_id}))
    }

    fn key_error(err: crate::keys::KeyError) -> RpcError {
        match err {
            crate::keys::KeyError::Invalid(message) => RpcError::new(code::INVALID_PARAMS, message),
            other => RpcError::new(code::INTERNAL_ERROR, other.to_string()),
        }
    }

    fn key_list(&self) -> Result<Value, RpcError> {
        let keys = self.manager.key_list().map_err(Self::key_error)?;
        Ok(json!({"keys": keys}))
    }

    fn key_export(&self) -> Result<Value, RpcError> {
        let snapshot = self.manager.key_export().map_err(Self::key_error)?;
        serde_json::to_value(snapshot)
            .map_err(|err| RpcError::new(code::INTERNAL_ERROR, format!("bad keys: {err}")))
    }

    fn key_add(&self, params: &Value) -> Result<Value, RpcError> {
        let name = string_field(params, "name")?;
        let kind =
            crate::keys::KeyKind::parse(&string_field(params, "kind")?).map_err(Self::key_error)?;
        let private_key = params
            .get("private_key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let entry = crate::keys::KeyEntry {
            name,
            kind,
            private_key,
            fingerprint: String::new(),
        };
        let keys = self.manager.key_add(entry).map_err(Self::key_error)?;
        Ok(json!({"keys": keys}))
    }

    fn key_delete(&self, params: &Value) -> Result<Value, RpcError> {
        let name = string_field(params, "name")?;
        let keys = self.manager.key_delete(&name).map_err(Self::key_error)?;
        Ok(json!({"keys": keys}))
    }

    fn key_select(&self, params: &Value) -> Result<Value, RpcError> {
        let scope = string_field(params, "scope")?;
        let names = params
            .get("keys")
            .and_then(Value::as_array)
            .map(|keys| {
                keys.iter()
                    .filter_map(|key| key.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let keys = self
            .manager
            .key_select(&scope, names)
            .map_err(Self::key_error)?;
        Ok(json!({"keys": keys}))
    }

    fn key_sync(&self, params: &Value) -> Result<Value, RpcError> {
        let snapshot: crate::keys::KeysConfig = serde_json::from_value(params.clone())
            .map_err(|err| RpcError::new(code::INVALID_PARAMS, format!("bad keys: {err}")))?;
        let keys = self.manager.key_sync(snapshot).map_err(Self::key_error)?;
        Ok(json!({"keys": keys}))
    }

    fn provider_error(err: crate::providers::ProviderError) -> RpcError {
        match err {
            crate::providers::ProviderError::Invalid(message) => {
                RpcError::new(code::INVALID_PARAMS, message)
            }
            other => RpcError::new(code::INTERNAL_ERROR, other.to_string()),
        }
    }

    fn provider_list(&self) -> Result<Value, RpcError> {
        let list = self.manager.provider_list().map_err(Self::provider_error)?;
        Ok(json!(list))
    }

    fn provider_save(&self, params: &Value) -> Result<Value, RpcError> {
        let profile: sa_paths::ProviderProfile = serde_json::from_value(
            params
                .get("profile")
                .cloned()
                .unwrap_or_else(|| params.clone()),
        )
        .map_err(|err| {
            RpcError::new(code::INVALID_PARAMS, format!("bad provider profile: {err}"))
        })?;
        let list = self
            .manager
            .save_provider(profile)
            .map_err(Self::provider_error)?;
        Ok(json!(list))
    }

    fn provider_delete(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .get("id")
            .or_else(|| params.get("name"))
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(code::INVALID_PARAMS, "provider id required"))?;
        let list = self
            .manager
            .delete_provider(id)
            .map_err(Self::provider_error)?;
        Ok(json!(list))
    }

    fn provider_activate(&self, params: &Value) -> Result<Value, RpcError> {
        let id = params
            .get("id")
            .or_else(|| params.get("name"))
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(code::INVALID_PARAMS, "provider id required"))?;
        let list = self
            .manager
            .activate_provider(id)
            .map_err(Self::provider_error)?;
        Ok(json!(list))
    }

    fn provider_verify(&self, conn: &ConnState, params: &Value) -> Result<Value, RpcError> {
        let profile: sa_paths::ProviderProfile = serde_json::from_value(
            params
                .get("profile")
                .cloned()
                .unwrap_or_else(|| params.clone()),
        )
        .map_err(|err| {
            RpcError::new(code::INVALID_PARAMS, format!("bad provider profile: {err}"))
        })?;
        let job_id = self
            .manager
            .start_verify_provider(conn.conn(), profile)
            .map_err(Self::provider_error)?;
        Ok(json!({"job_id": job_id}))
    }

    fn project_handover(&self, conn: &ConnState, params: &Value) -> Result<Value, RpcError> {
        let group = string_field(params, "group")?;
        let name = string_field(params, "name")?;
        let job_id = self
            .manager
            .start_handover(conn.conn(), &group, &name)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"job_id": job_id}))
    }

    fn project_handback(&self, conn: &ConnState, params: &Value) -> Result<Value, RpcError> {
        let group = string_field(params, "group")?;
        let name = string_field(params, "name")?;
        let job_id = self
            .manager
            .start_handback(conn.conn(), &group, &name)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"job_id": job_id}))
    }

    fn project_transfer_import_begin(&self, params: &Value) -> Result<Value, RpcError> {
        let group = string_field(params, "group")?;
        let name = string_field(params, "name")?;
        let transfer_id = self
            .manager
            .transfer_import_begin(&group, &name)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"transfer_id": transfer_id}))
    }

    fn project_transfer_import_write(&self, params: &Value) -> Result<Value, RpcError> {
        let transfer_id = string_field(params, "transfer_id")?;
        let data = string_field(params, "data")?;
        let received = self
            .manager
            .transfer_import_write(&transfer_id, &data)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"received": received}))
    }

    fn project_transfer_import_finish(&self, params: &Value) -> Result<Value, RpcError> {
        let transfer_id = string_field(params, "transfer_id")?;
        self.manager
            .transfer_import_finish(&transfer_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    fn project_transfer_import_abort(&self, params: &Value) -> Result<Value, RpcError> {
        let transfer_id = string_field(params, "transfer_id")?;
        self.manager
            .transfer_import_abort(&transfer_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    fn project_transfer_abort(&self, params: &Value) -> Result<Value, RpcError> {
        let group = string_field(params, "group")?;
        let name = string_field(params, "name")?;
        self.manager
            .transfer_abort_project(&group, &name)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    fn project_transfer_export_begin(&self, params: &Value) -> Result<Value, RpcError> {
        let group = string_field(params, "group")?;
        let name = string_field(params, "name")?;
        let info = self
            .manager
            .transfer_export_begin(&group, &name)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!(info))
    }

    fn project_transfer_export_manifest(&self, params: &Value) -> Result<Value, RpcError> {
        let transfer_id = string_field(params, "transfer_id")?;
        let offset = params
            .get("offset")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(0);
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(200);
        let (entries, total) = self
            .manager
            .transfer_export_manifest(&transfer_id, offset, limit)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"entries": entries, "total": total}))
    }

    fn project_transfer_export_select(&self, params: &Value) -> Result<Value, RpcError> {
        let transfer_id = string_field(params, "transfer_id")?;
        let paths: Vec<String> = params
            .get("paths")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|err| RpcError::new(code::INVALID_PARAMS, format!("bad paths: {err}")))?
            .unwrap_or_default();
        let bytes = self
            .manager
            .transfer_export_select(&transfer_id, &paths)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"bytes": bytes}))
    }

    fn project_transfer_export_read(&self, params: &Value) -> Result<Value, RpcError> {
        let transfer_id = string_field(params, "transfer_id")?;
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0);
        let data = self
            .manager
            .transfer_export_read(&transfer_id, offset)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"data": data}))
    }

    fn project_transfer_export_finish(&self, params: &Value) -> Result<Value, RpcError> {
        let transfer_id = string_field(params, "transfer_id")?;
        self.manager
            .transfer_export_finish(&transfer_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    fn project_transfer_export_abort(&self, params: &Value) -> Result<Value, RpcError> {
        let transfer_id = string_field(params, "transfer_id")?;
        self.manager
            .transfer_export_abort(&transfer_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({}))
    }

    fn project_admin_guard(&self) -> Result<(), RpcError> {
        if self.manager.handover_only() {
            return Err(RpcError::new(
                code::INVALID_PARAMS,
                "this node is a handover target; manage projects locally and hand them over"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    fn project_group_delete(&self, params: &Value) -> Result<Value, RpcError> {
        self.project_admin_guard()?;
        let group = string_field(params, "group")?;
        self.manager
            .delete_group(&group)
            .map_err(|err| RpcError::new(code::INVALID_PARAMS, err.to_string()))?;
        Ok(json!({"deleted": group}))
    }

    fn project_group_add(&self, params: &Value) -> Result<Value, RpcError> {
        self.project_admin_guard()?;
        let group = string_field(params, "group")?;
        self.manager
            .add_group(&group)
            .map_err(|err| RpcError::new(code::INVALID_PARAMS, err.to_string()))?;
        Ok(json!({"group": group}))
    }

    fn project_delete(&self, params: &Value) -> Result<Value, RpcError> {
        self.project_admin_guard()?;
        let group = string_field(params, "group")?;
        let name = string_field(params, "name")?;
        self.manager
            .delete_project(&group, &name)
            .map_err(|err| RpcError::new(code::INVALID_PARAMS, err.to_string()))?;
        Ok(json!({"deleted": format!("{group}/{name}")}))
    }

    fn project_clone(&self, conn: &ConnState, params: &Value) -> Result<Value, RpcError> {
        self.project_admin_guard()?;
        let group = string_field(params, "group")?;
        let name = string_field(params, "name")?;
        let url = string_field(params, "url")?;
        if url.trim().is_empty() {
            return Err(RpcError::new(
                code::INVALID_PARAMS,
                "url required".to_owned(),
            ));
        }
        let job_id = self.manager.start_clone(conn.conn(), &group, &name, &url);
        Ok(json!({"job_id": job_id}))
    }

    fn project_add(&self, params: &Value) -> Result<Value, RpcError> {
        self.project_admin_guard()?;
        let group = string_field(params, "group")?;
        let name = string_field(params, "name")?;
        let url = params.get("url").and_then(Value::as_str);
        let project = self
            .manager
            .add_project(&group, &name, url)
            .map_err(|err| RpcError::new(code::INVALID_PARAMS, err.to_string()))?;
        Ok(json!({
            "group": project.group,
            "name": project.name,
            "path": project.path.display().to_string(),
            "key": project.key(),
        }))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "uniform with every other dispatch arm: callers expect a Result"
    )]
    fn lsp_list(&self) -> Result<Value, RpcError> {
        Ok(json!({
            "servers": self
                .manager
                .lsp_status()
                .into_iter()
                .map(|server| json!({
                    "name": server.name,
                    "installed": server.installed,
                    "running": server.running,
                    "version": server.version,
                }))
                .collect::<Vec<_>>(),
            // where a server was looked for, so a machine where one is installed but not
            // found says why instead of only saying it is missing.
            "search_path": crate::lsp::search_paths()
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>(),
        }))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "uniform with every other dispatch arm: callers expect a Result"
    )]
    fn mcp_list(&self) -> Result<Value, RpcError> {
        Ok(json!(self
            .manager
            .mcp_status()
            .into_iter()
            .map(|server| json!({
                "name": server.name,
                "transport": server.transport,
                "tools": server.tools,
                "error": server.error,
            }))
            .collect::<Vec<_>>()))
    }

    fn model_effort(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let effort = string_field(params, "effort")?;
        let model = self
            .manager
            .session_model(&session_id)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        let levels = self.manager.effort_levels(&model);
        // an endpoint that advertises nothing cannot be second-guessed, so anything goes;
        // one that does advertises is obeyed.
        if !levels.is_empty() && !levels.contains(&effort) {
            return Err(RpcError::new(
                code::INVALID_PARAMS,
                format!("{model} accepts {}: not {effort}", levels.join(", ")),
            ));
        }
        self.manager
            .set_effort(&session_id, &effort)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"effort": effort}))
    }

    fn model_select(&self, params: &Value) -> Result<Value, RpcError> {
        let session_id = string_field(params, "session_id")?;
        let model = string_field(params, "model")?;
        // a model the endpoint does not serve is a typo, not a wish: say so rather than
        // storing a name no turn can use.
        let served = self.manager.models();
        if !served.is_empty() && !served.iter().any(|known| known.id == model) {
            return Err(RpcError::new(
                code::INVALID_PARAMS,
                format!(
                    "{model} is not served; the endpoint offers {}",
                    served
                        .iter()
                        .map(|known| known.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
        self.manager
            .set_model(&session_id, &model)
            .map_err(crate::manager::ManagerError::into_rpc)?;
        Ok(json!({"model": model}))
    }
}

fn parse<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, RpcError> {
    serde_json::from_value(params.clone())
        .map_err(|e| RpcError::new(code::INVALID_PARAMS, format!("bad params: {e}")))
}

fn string_field(params: &Value, key: &str) -> Result<String, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| RpcError::new(code::INVALID_PARAMS, format!("{key} required")))
}
