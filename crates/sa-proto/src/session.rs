//! session, turn and event wire types.
//!
//! every type here is a wire shape: field names and order are the protocol.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// session lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum SessionState {
    /// accepts turns.
    Active,
    /// a move has asked it to stop at the next turn boundary.
    Quiescing,
    /// being moved to another host.
    Relocating,
    /// moved away; refuses turns until moved back.
    Relocated,
    /// a turn was interrupted and the session is settling.
    Interrupted,
    /// removed; only listed with `include_deleted`.
    Deleted,
}

impl SessionState {
    /// the kebab-case wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Quiescing => "quiescing",
            Self::Relocating => "relocating",
            Self::Relocated => "relocated",
            Self::Interrupted => "interrupted",
            Self::Deleted => "deleted",
        }
    }

    /// parses the wire name, or `None` when unknown.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "active" => Self::Active,
            "quiescing" => Self::Quiescing,
            "relocating" => Self::Relocating,
            "relocated" => Self::Relocated,
            "interrupted" => Self::Interrupted,
            "deleted" => Self::Deleted,
            _ => return None,
        })
    }

    /// whether a turn may start.
    #[must_use]
    pub const fn is_writable(self) -> bool {
        matches!(self, Self::Active)
    }
}

/// an append-only log record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Event {
    /// the session the event belongs to.
    pub session_id: String,
    /// position in the session's log, contiguous from 1.
    pub seq: u64,
    /// the event kind, one of [`kinds`].
    pub kind: String,
    /// unix time in seconds when it was appended.
    pub at: i64,
    /// the event's json payload.
    pub payload: Value,
}

impl Event {
    /// a log record at `seq` for `session_id`.
    #[must_use]
    pub fn new(
        session_id: impl Into<String>,
        seq: u64,
        kind: impl Into<String>,
        at: i64,
        payload: Value,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            seq,
            kind: kind.into(),
            at,
            payload,
        }
    }
}

/// a session as listed to a client.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionSummary {
    /// the session id.
    pub id: String,
    /// the session title.
    pub title: String,
    /// the session's lifecycle state.
    pub state: SessionState,
    /// the directory the session works in, so a client can find the tab for where it is.
    pub cwd: String,
    /// the epoch of the owner that may write to it.
    pub owner_epoch: u64,
    /// the model pinned for this session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// the reasoning effort pinned for this session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// when the session was made. a client orders its tabs by this so they never shuffle.
    pub created_at: i64,
    /// unix time of the last event.
    pub updated_at: i64,
}

impl SessionSummary {
    /// a session summary assembled from its listed fields.
    #[expect(
        clippy::too_many_arguments,
        reason = "the constructor mirrors the wire fields; a builder would only add ceremony"
    )]
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        state: SessionState,
        cwd: impl Into<String>,
        owner_epoch: u64,
        model: Option<String>,
        effort: Option<String>,
        created_at: i64,
        updated_at: i64,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            state,
            cwd: cwd.into(),
            owner_epoch,
            model,
            effort,
            created_at,
            updated_at,
        }
    }
}

/// token figures for a model call or a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Usage {
    /// input tokens the endpoint billed, including cached ones.
    pub prompt_tokens: u64,
    /// output tokens generated.
    pub completion_tokens: u64,
    /// the part of `prompt_tokens` the endpoint served from its own cache. it is billed
    /// differently from the rest, so a total that hides it cannot say what a turn cost.
    #[serde(default)]
    pub cached_tokens: u64,
    /// the cost in millionths of a currency unit, when the endpoint reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_micros: Option<u64>,
}

impl Usage {
    /// token figures for one model call or session.
    #[must_use]
    pub const fn new(
        prompt_tokens: u64,
        completion_tokens: u64,
        cached_tokens: u64,
        cost_micros: Option<u64>,
    ) -> Self {
        Self {
            prompt_tokens,
            completion_tokens,
            cached_tokens,
            cost_micros,
        }
    }
}

/// params of `session.create`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CreateSessionParams {
    /// the directory the session works in.
    pub cwd: String,
    /// an optional title; the daemon names it when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// result of `session.create`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CreateSessionResult {
    /// the new session's id.
    pub session_id: String,
    /// the seq of `session.created`.
    pub seq: u64,
}

impl CreateSessionResult {
    /// the answer to a successful `session.create`.
    #[must_use]
    pub fn new(session_id: impl Into<String>, seq: u64) -> Self {
        Self {
            session_id: session_id.into(),
            seq,
        }
    }
}

/// params of `session.list`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ListSessionsParams {
    /// also list deleted sessions.
    #[serde(default)]
    pub include_deleted: bool,
}

/// params of `session.attach`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AttachParams {
    /// the session to attach to.
    pub session_id: String,
    /// the first seq to return; 0 for everything.
    #[serde(default)]
    pub from_seq: u64,
    /// the most events to return in one page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// result of `session.attach`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AttachResult {
    /// the session's summary.
    pub session: SessionSummary,
    /// the events from `from_seq` onward.
    pub events: Vec<Event>,
    /// whether more events remain.
    pub more: bool,
    /// the seq to pass as `from_seq` when asking again.
    pub next_seq: u64,
}

impl AttachResult {
    /// the answer to `session.attach`.
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "the wire field is a bool; an enum would only rename it"
    )]
    #[must_use]
    pub const fn new(
        session: SessionSummary,
        events: Vec<Event>,
        more: bool,
        next_seq: u64,
    ) -> Self {
        Self {
            session,
            events,
            more,
            next_seq,
        }
    }
}

/// params of `session.replay`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReplayParams {
    /// the session to replay.
    pub session_id: String,
    /// the first seq to return.
    pub from_seq: u64,
    /// the last seq to return, inclusive; the tail when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_seq: Option<u64>,
    /// the most events to return.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// result of `session.replay`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReplayResult {
    /// the events in the range.
    pub events: Vec<Event>,
    /// whether more events remain.
    pub more: bool,
    /// the seq to continue from.
    pub next_seq: u64,
}

impl ReplayResult {
    /// the answer to `session.replay`.
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "the wire field is a bool; an enum would only rename it"
    )]
    #[must_use]
    pub const fn new(events: Vec<Event>, more: bool, next_seq: u64) -> Self {
        Self {
            events,
            more,
            next_seq,
        }
    }
}

/// an image attached to a turn. `data` is base64, as every openai-compatible endpoint
/// expects it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ImageAttachment {
    /// e.g. `image/png`.
    pub media_type: String,
    /// the base64-encoded bytes.
    pub data: String,
    /// the file name as the operator typed it, so the transcript can label the picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ImageAttachment {
    /// an image attachment carrying base64 `data` with media type `media_type`.
    #[must_use]
    pub fn new(
        media_type: impl Into<String>,
        data: impl Into<String>,
        name: Option<String>,
    ) -> Self {
        Self {
            media_type: media_type.into(),
            data: data.into(),
            name,
        }
    }

    /// the data url the model api takes.
    #[must_use]
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data)
    }
}

/// params of `turn.start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TurnStartParams {
    /// the session to run in.
    pub session_id: String,
    /// the operator's prompt.
    pub prompt: String,
    /// run without holding a client connection open.
    #[serde(default)]
    pub detach: bool,
    /// continue the last assistant message instead of answering a new prompt, so an
    /// interrupted answer is carried on rather than started again.
    #[serde(default)]
    pub continue_final: bool,
    /// images the operator attached to this prompt.
    #[serde(default)]
    pub images: Vec<ImageAttachment>,
}

/// a message handed to a turn that is already running.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SteerParams {
    /// the session that is running a turn.
    pub session_id: String,
    /// the message to hand to the running turn.
    pub prompt: String,
}

/// what the operator has queued for a session that is running a turn.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct QueueState {
    /// delivered between model round-trips.
    pub steering: Vec<String>,
    /// delivered after the running turn finishes, as a new turn.
    pub follow_up: Vec<String>,
}

impl QueueState {
    /// the queued messages for a session.
    #[must_use]
    pub const fn new(steering: Vec<String>, follow_up: Vec<String>) -> Self {
        Self {
            steering,
            follow_up,
        }
    }
}

/// result of `turn.start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TurnStartResult {
    /// the id of the new turn.
    pub turn_id: String,
    /// the seq of `turn.started`.
    pub seq: u64,
}

impl TurnStartResult {
    /// the answer to a successful `turn.start`.
    #[must_use]
    pub fn new(turn_id: impl Into<String>, seq: u64) -> Self {
        Self {
            turn_id: turn_id.into(),
            seq,
        }
    }
}

/// what the daemon is doing in a session right now.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TurnStatus {
    /// the running turn's id, absent when idle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// the turn's state as a word.
    pub state: String,
    /// unix time when it entered that state.
    pub since: i64,
}

impl TurnStatus {
    /// what the daemon is doing in a session right now.
    #[must_use]
    pub fn new(turn_id: Option<String>, state: impl Into<String>, since: i64) -> Self {
        Self {
            turn_id,
            state: state.into(),
            since,
        }
    }
}

/// a session as it moves between daemons: its row, with the working directory given
/// relative to the project root so the receiving host places it under its own.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionMove {
    /// the session id, kept across the move so tabs and transcripts follow it.
    pub id: String,
    /// the session title.
    pub title: String,
    /// the lifecycle state the source holds.
    pub state: SessionState,
    /// the working directory relative to the project root; empty for the root itself.
    pub cwd_rel: String,
    /// the pinned model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// the pinned reasoning effort.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// unix time the session was made.
    pub created_at: i64,
    /// unix time of the last change.
    pub updated_at: i64,
}

impl SessionMove {
    /// a session row described to another daemon.
    #[expect(
        clippy::too_many_arguments,
        reason = "the constructor mirrors the wire fields; a builder would only add ceremony"
    )]
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        state: SessionState,
        cwd_rel: impl Into<String>,
        model: Option<String>,
        effort: Option<String>,
        created_at: i64,
        updated_at: i64,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            state,
            cwd_rel: cwd_rel.into(),
            model,
            effort,
            created_at,
            updated_at,
        }
    }
}

/// params of `session.transfer.list`: the sessions working in a project.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionTransferListParams {
    /// the project whose sessions are asked for.
    pub group: String,
    /// the project name.
    pub name: String,
}

/// params of `session.transfer.events`: one page of a session's log.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionTransferEventsParams {
    /// the session being moved.
    pub session_id: String,
    /// the first seq to return.
    pub from_seq: u64,
    /// the most events to return in one page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// result of `session.transfer.events`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionTransferEventsResult {
    /// the events in the page.
    pub events: Vec<Event>,
    /// whether more events remain.
    pub more: bool,
    /// the seq to pass as `from_seq` when asking again.
    pub next_seq: u64,
}

impl SessionTransferEventsResult {
    /// one page of a session's log on its way to another daemon.
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "the wire field is a bool; an enum would only rename it"
    )]
    #[must_use]
    pub const fn new(events: Vec<Event>, more: bool, next_seq: u64) -> Self {
        Self {
            events,
            more,
            next_seq,
        }
    }
}

/// params of `session.transfer.begin`: the row of a session about to arrive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionTransferBeginParams {
    /// the project the session belongs to on the receiving host.
    pub group: String,
    /// the project name.
    pub name: String,
    /// the session's row.
    pub session: SessionMove,
}

/// params of `session.transfer.events` on the receiving side: one page of the log.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionTransferWriteParams {
    /// the session being received.
    pub session_id: String,
    /// the events, in log order.
    pub events: Vec<Event>,
}

/// params of `session.transfer.finish`: the last page has arrived.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionTransferFinishParams {
    /// the session that finished arriving.
    pub session_id: String,
    /// the state the source held, so the receiver does not invent one.
    pub state: SessionState,
}

/// event kind names, so the daemon and clients cannot drift on spelling.
pub mod kinds {
    /// a recovery point was written before a detached turn.
    pub const CHECKPOINT: &str = "checkpoint";
    /// a compaction replaced part of what the model sees.
    pub const COMPACTION_APPLIED: &str = "compaction.applied";
    /// the context files the session's working directory provides.
    pub const CONTEXT_LOADED: &str = "context.loaded";
    /// an event the daemon could not classify.
    pub const ERROR: &str = "error";
    /// the goal loop: what was asked for, each nudge, and how it ended.
    pub const GOAL_DONE: &str = "goal.done";
    /// the goal loop sent another turn.
    pub const GOAL_NUDGED: &str = "goal.nudged";
    /// a goal was set on the session.
    pub const GOAL_SET: &str = "goal.set";
    /// the goal loop was stopped.
    pub const GOAL_STOPPED: &str = "goal.stopped";
    /// a model round-trip finished.
    pub const LLM_COMPLETED: &str = "llm.completed";
    /// a chunk of streamed assistant text.
    pub const LLM_DELTA: &str = "llm.delta";
    /// a chunk of streamed reasoning.
    pub const LLM_REASONING: &str = "llm.reasoning";
    /// the session's pinned model changed.
    pub const MODEL_CHANGED: &str = "model.changed";
    /// a background knowledge review finished.
    pub const REVIEW_COMPLETED: &str = "review.completed";
    /// a session was created.
    pub const SESSION_CREATED: &str = "session.created";
    /// the working directory changed.
    pub const SESSION_CWD: &str = "session.cwd";
    /// the session title changed.
    pub const SESSION_RENAMED: &str = "session.renamed";
    /// the session changed state.
    pub const SESSION_STATE: &str = "session.state";
    /// a tool call returned its result.
    pub const TOOL_COMPLETED: &str = "tool.completed";
    /// a chunk of a tool's output, as it arrives.
    pub const TOOL_DELTA: &str = "tool.delta";
    /// a tool call failed.
    pub const TOOL_FAILED: &str = "tool.failed";
    /// the model asked for a tool call.
    pub const TOOL_REQUESTED: &str = "tool.requested";
    /// the turn finished normally.
    pub const TURN_COMPLETED: &str = "turn.completed";
    /// the context the model is holding, reported as each round-trip completes.
    pub const TURN_CONTEXT: &str = "turn.context";
    /// the turn was interrupted.
    pub const TURN_INTERRUPTED: &str = "turn.interrupted";
    /// the pending queue changed. carries the complete queue, as pi's `queue_update` does.
    pub const TURN_QUEUED: &str = "turn.queued";
    /// a turn began.
    pub const TURN_STARTED: &str = "turn.started";
    /// a queued message was handed to the turn.
    pub const TURN_STEERED: &str = "turn.steered";

    /// kinds that terminate a turn.
    pub const TURN_TERMINAL: &[&str] = &[TURN_COMPLETED, TURN_INTERRUPTED];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_state_parses_and_only_active_is_writable() {
        for state in [
            SessionState::Active,
            SessionState::Quiescing,
            SessionState::Relocating,
            SessionState::Relocated,
            SessionState::Interrupted,
            SessionState::Deleted,
        ] {
            assert_eq!(SessionState::parse(state.as_str()), Some(state));
        }
        assert!(SessionState::Active.is_writable());
        assert!(!SessionState::Relocated.is_writable());
        assert!(!SessionState::Deleted.is_writable());
    }
}
