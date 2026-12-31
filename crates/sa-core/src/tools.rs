//! tool execution.
//!
//! the file, search and shell tools are `rig-tools`' own: their schemas, descriptions,
//! process groups and confinement switches are rig's. every file tool is confined to the
//! session's project, so a path outside it is refused. what is added on top is the
//! sa-specific tools (`goal_done`, `todo`, `lsp`, `web_fetch`, `web_search`) and the connected
//! mcp servers' tools behind their `mcp__` prefix.
//!
//! tools run without asking. the only guard is the project boundary: a session works inside
//! one project directory under the sa dir, and no tool path escapes it.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use rig_core::completion::message::{DocumentSourceKind, MimeType as _, ToolResultContent};
use rig_core::schemars::{self, JsonSchema};
use rig_core::tool::{args_schema, ExitStatus, IntoToolOutput as _, Tool, ToolContext, ToolOutput};
use rig_tools::process::Launcher;
use rig_tools::workspace::{Local, Root};
use rig_tools::{Delete, Edit, List, Live, Read, Search, Seen, Shell, Write};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent::{BoxFuture, ToolExecutor, ToolOutcome};
use crate::llm::{ToolCall, ToolSpec};

/// tool output above this is capped, with `truncated: true` recorded in the event.
pub const MAX_TOOL_OUTPUT: usize = 256 * 1024;

/// the most items a plan may carry, so the rendering stays bounded.
pub const MAX_TODOS: usize = 50;

/// the states a plan item can be in.
const TODO_STATES: [&str; 3] = ["completed", "in_progress", "pending"];

/// why a tool call failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ToolError {
    /// the filesystem refused an operation.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// the arguments did not match the tool's schema.
    #[error("bad arguments: {0}")]
    Args(String),
    /// the tool itself failed.
    #[error("{0}")]
    Tool(String),
    /// no tool with that name exists.
    #[error("unknown tool: {0}")]
    Unknown(String),
}

/// the rig-tools the registry runs, sharing the workspace and what `read` has shown so
/// `edit` can tell whether a file changed since. every path stays inside the workspace.
struct RigTools {
    read: Read,
    write: Write,
    edit: Edit,
    search: Search,
    list: List,
    delete: Delete,
    shell: Shell,
}

impl RigTools {
    /// the rig-tools bound to `workspace`, refusing any path outside it.
    fn new(workspace: &Path, seen: Seen) -> Self {
        let local: Arc<dyn rig_tools::workspace::Workspace> = Arc::new(Local);
        let root = Root {
            workspace: Arc::clone(&local),
            base: Some(workspace.to_path_buf()),
            confine: true,
        };
        Self {
            read: Read {
                root: root.clone(),
                seen: seen.clone(),
            },
            write: Write {
                root: root.clone(),
                seen: seen.clone(),
            },
            edit: Edit {
                root: root.clone(),
                seen,
            },
            search: Search { root: root.clone() },
            list: List { root: root.clone() },
            delete: Delete { root },
            shell: Shell {
                workspace: local,
                launcher: Launcher::default().in_dir(workspace.to_path_buf()),
                live: None,
                filter: None,
                spill: None,
                cut: None,
                confine: true,
            },
        }
    }
}

/// the built-in tools, bound to one workspace.
pub struct ToolRegistry {
    /// the mcp servers this daemon reached, if any. their tools are the model's too.
    mcp: Option<Arc<crate::mcp::Hub>>,
    /// the sa-specific tools, each a rig tool with its own typed arguments.
    todo: TodoTool,
    web_fetch: WebFetchTool,
    web_search: WebSearchTool,
    lsp_tool: LspTool,
    /// the rig-tools, built once and shared by every call.
    rig: RigTools,
    /// environment variables for git commands, derived from the managed keys.
    git_env: Vec<(String, String)>,
    /// the tool list, built on first use.
    specs: OnceLock<Vec<ToolSpec>>,
}

impl ToolRegistry {
    /// a registry with no mcp or lsp servers attached.
    #[must_use]
    pub fn new(workspace: PathBuf) -> Self {
        let rig = RigTools::new(&workspace, Seen::default());
        let lsp_tool = LspTool {
            hub: None,
            workspace,
        };
        Self {
            mcp: None,
            todo: TodoTool,
            web_fetch: WebFetchTool {
                local: crate::web::LocalNetwork::Denied,
            },
            web_search: WebSearchTool {
                endpoint: sa_paths::WebConfig::default().search_endpoint,
            },
            lsp_tool,
            rig,
            git_env: Vec::new(),
            specs: OnceLock::new(),
        }
    }

    /// a registry that also offers the tools of every connected mcp server and asks the
    /// language servers about a file it has just changed.
    #[must_use]
    pub fn with_hubs(
        workspace: PathBuf,
        mcp: Arc<crate::mcp::Hub>,
        lsp: Arc<crate::lsp::Hub>,
    ) -> Self {
        Self::with_hubs_and_seen(workspace, Seen::default(), mcp, lsp)
    }

    /// [`Self::with_hubs`] carrying the files one session has already read or written, so a
    /// later turn can replace a file this session has already seen.
    #[must_use]
    pub fn with_hubs_and_seen(
        workspace: PathBuf,
        seen: Seen,
        mcp: Arc<crate::mcp::Hub>,
        lsp: Arc<crate::lsp::Hub>,
    ) -> Self {
        let rig = RigTools::new(&workspace, seen);
        let lsp_tool = LspTool {
            hub: Some(lsp),
            workspace,
        };
        Self {
            mcp: Some(mcp),
            todo: TodoTool,
            web_fetch: WebFetchTool {
                local: crate::web::LocalNetwork::Denied,
            },
            web_search: WebSearchTool {
                endpoint: sa_paths::WebConfig::default().search_endpoint,
            },
            lsp_tool,
            rig,
            git_env: Vec::new(),
            specs: OnceLock::new(),
        }
    }

    /// applies the git environment derived from the managed signing/push keys.
    #[must_use]
    pub fn with_git_env(mut self, env: Vec<(String, String)>) -> Self {
        self.git_env = env;
        self
    }

    /// applies the daemon's managed web tool settings.
    #[must_use]
    pub fn with_web(
        mut self,
        search_endpoint: impl Into<String>,
        local: crate::web::LocalNetwork,
    ) -> Self {
        self.web_fetch.local = local;
        self.web_search.endpoint = search_endpoint.into();
        self
    }

    /// checks a call against the tool's own schema before it runs, so a mistake is
    /// answered with the correction rather than a failure the model has to interpret.
    fn checked(&self, call: &ToolCall) -> Result<crate::toolhelp::Checked, ToolError> {
        let specs = self.specs();
        let Some(spec) = specs.iter().find(|spec| spec.name == call.name) else {
            return Err(ToolError::Unknown(crate::toolhelp::unknown_tool(
                &call.name, &specs,
            )));
        };
        crate::toolhelp::check(spec, &call.arguments).map_err(ToolError::Args)
    }

    async fn call(&self, call: &ToolCall) -> Result<ToolOutcome, ToolError> {
        self.run(call, &crate::agent::NoOutput).await
    }

    /// checks the call, runs it, and hands back what it did.
    async fn run(
        &self,
        call: &ToolCall,
        sink: &dyn crate::agent::OutputSink,
    ) -> Result<ToolOutcome, ToolError> {
        let checked = self.checked(call)?;
        let mut outcome = self.dispatch(call, &checked.args, sink).await?;
        if !checked.notes.is_empty() {
            outcome.output = format!("{}\n\n{}", checked.notes.join("\n"), outcome.output);
        }
        Ok(outcome)
    }

    async fn dispatch(
        &self,
        call: &ToolCall,
        args: &Value,
        sink: &dyn crate::agent::OutputSink,
    ) -> Result<ToolOutcome, ToolError> {
        // a server tool is namespaced, so it can never collide with a built-in.
        if call.name.starts_with(crate::mcp::TOOL_PREFIX) {
            let Some(hub) = &self.mcp else {
                return Err(ToolError::Unknown(call.name.clone()));
            };
            let output = hub.call(&call.name, args).await.map_err(ToolError::Args)?;
            return Ok(text(output));
        }
        match call.name.as_str() {
            "delete" => invoke(&self.rig.delete, args.clone()).await,
            "edit" => invoke(&self.rig.edit, args.clone()).await,
            "goal_done" => Self::goal_done(args, Some(sink)),
            "list" => invoke(&self.rig.list, args.clone()).await,
            "lsp" => invoke(&self.lsp_tool, args.clone()).await,
            "read" => invoke(&self.rig.read, args.clone()).await,
            "search" => invoke(&self.rig.search, args.clone()).await,
            "shell" => invoke(&self.shell(), args.clone()).await,
            "todo" => invoke(&self.todo, args.clone()).await,
            "web_fetch" => invoke(&self.web_fetch, args.clone()).await,
            "web_search" => invoke(&self.web_search, args.clone()).await,
            "write" => invoke(&self.rig.write, args.clone()).await,
            other => Err(ToolError::Unknown(other.to_owned())),
        }
    }

    /// the shell tool with the managed git environment attached.
    fn shell(&self) -> Shell {
        let mut shell = self.rig.shell.clone();
        shell.launcher.env.extend(
            self.git_env
                .iter()
                .map(|(name, value)| (name.clone().into(), value.clone().into())),
        );
        shell
    }

    /// the shell tool with its live output wired to a channel the blocking command thread
    /// can send on, and the receiving end to forward from.
    fn shell_with_live(&self) -> (Shell, tokio::sync::mpsc::Receiver<String>) {
        // a flood of lines is drained in batches by the receiver: a one-line channel would
        // turn every line into a separate event commit and a slow command into a timeout.
        let (tx, rx) = tokio::sync::mpsc::channel::<String>(1024);
        let mut shell = self.shell();
        shell.live = Some(Live::new(move |text| {
            drop(tx.blocking_send(text.to_owned()));
        }));
        (shell, rx)
    }

    /// marks the active goal done. the whole effect is the event it records: the daemon
    /// reads its own log to decide whether another nudge is owed, so there is no second copy
    /// of "is this finished" that can disagree with the transcript.
    fn goal_done(
        args: &Value,
        sink: Option<&dyn crate::agent::OutputSink>,
    ) -> Result<ToolOutcome, ToolError> {
        let parsed: GoalDoneArgs = serde_json::from_value(args.clone())
            .map_err(|error| ToolError::Args(format!("bad arguments: {error}")))?;
        let summary = parsed.summary.trim();
        if summary.is_empty() {
            return Err(ToolError::Args("summary is empty".to_owned()));
        }
        if let Some(sink) = sink {
            sink.event(
                sa_proto::session::kinds::GOAL_DONE,
                &json!({"summary": summary}),
            );
        }
        Ok(text(format!("goal marked done: {summary}")))
    }

    /// the tool list, built from the rig-tools' own descriptions and schemas plus the
    /// sa-specific tools and any connected mcp server's.
    fn build_specs(&self) -> Vec<ToolSpec> {
        let mut tools = vec![
            spec_of(&self.rig.delete),
            spec_of(&self.rig.edit),
            spec(
                "goal_done",
                GOAL_DONE_DESCRIPTION,
                args_schema::<GoalDoneArgs>(),
            ),
            spec_of(&self.rig.list),
            spec_of(&self.lsp_tool),
            spec_of(&self.rig.read),
            spec_of(&self.rig.search),
            spec_of(&self.rig.shell),
            spec_of(&self.todo),
            spec_of(&self.web_fetch),
            spec_of(&self.web_search),
            spec_of(&self.rig.write),
        ];
        // every connected server's tools, named so they cannot shadow a built-in.
        if let Some(hub) = self.mcp.as_deref() {
            tools.extend(hub.specs());
        }
        tools
    }
}

const GOAL_DONE_DESCRIPTION: &str = "Signal that the active goal is genuinely achieved, or \
 that impossibility is confirmed. Give an honest one-line summary: exploratory progress \
 (\"investigated\", \"explored as far as possible\") is not completion. A blocker is a result \
 too, so say exactly what blocks it.";

/// arguments of `goal_done`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GoalDoneArgs {
    /// one honest line saying what was achieved or what blocks it.
    summary: String,
}

/// renders the plan the model is working to. nothing is stored: the model sends the whole
/// list each time and the transcript is where it lives, so a restart or a second client
/// costs nothing.
#[derive(Debug, Clone, Default)]
struct TodoTool;

/// arguments of `todo`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TodoArgs {
    /// the whole plan, replacing the previous one.
    items: Vec<TodoItem>,
}

/// one item of a plan.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TodoItem {
    /// what the step is.
    content: String,
    /// one of `completed`, `in_progress` or `pending`.
    status: String,
}

impl Tool for TodoTool {
    const NAME: &'static str = "todo";
    type Args = TodoArgs;
    type Output = String;
    type Error = ToolError;

    fn description(&self) -> String {
        format!(
            "Record the plan for a multi-step task and get it back as a checklist. Send the \
             whole list every time: it replaces the previous one. `items` is a list of \
             `{{content, status}}` where status is one of: `completed`, `in_progress`, \
             `pending`. Keep at most one item `in_progress`. At most {MAX_TODOS} items."
        )
    }

    fn parameters(&self) -> Value {
        args_schema::<TodoArgs>()
    }

    async fn call(&self, _context: &mut ToolContext, args: TodoArgs) -> Result<String, ToolError> {
        std::future::ready(()).await;
        if args.items.len() > MAX_TODOS {
            return Err(ToolError::Args(format!(
                "at most {MAX_TODOS} items, got {}",
                args.items.len()
            )));
        }
        if args.items.is_empty() {
            return Ok("no items".to_owned());
        }
        let mut out = String::new();
        let mut done = 0usize;
        for (index, item) in args.items.iter().enumerate() {
            let content = item.content.trim();
            if content.is_empty() {
                return Err(ToolError::Args(format!("item {index} has no content")));
            }
            let mark = match item.status.as_str() {
                "completed" => {
                    done = done.saturating_add(1);
                    "[x]"
                }
                "in_progress" => "[~]",
                "pending" => "[ ]",
                other => {
                    return Err(ToolError::Args(format!(
                        "item {index}: status {other:?} is not one of {}",
                        TODO_STATES.join(", ")
                    )))
                }
            };
            writeln!(out, "{}. {mark} {content}", index.saturating_add(1)).unwrap_or(());
        }
        write!(out, "{done}/{} done", args.items.len()).unwrap_or(());
        Ok(out)
    }
}

/// fetches a web page as readable markdown.
#[derive(Debug, Clone, Default)]
struct WebFetchTool {
    local: crate::web::LocalNetwork,
}

/// arguments of `web_fetch`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WebFetchArgs {
    /// the http or https url to fetch.
    url: String,
}

impl Tool for WebFetchTool {
    const NAME: &'static str = "web_fetch";
    type Args = WebFetchArgs;
    type Output = String;
    type Error = ToolError;

    fn description(&self) -> String {
        "Fetch a web page through an emulated browser and return it as readable markdown. \
         Only http and https are fetched; the page is capped at 4 MiB and marked when cut."
            .to_owned()
    }

    fn parameters(&self) -> Value {
        args_schema::<WebFetchArgs>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: WebFetchArgs,
    ) -> Result<String, ToolError> {
        crate::web::fetch_with(&args.url, self.local).await
    }
}

/// searches the web and returns a numbered list of results.
#[derive(Debug, Clone)]
struct WebSearchTool {
    endpoint: String,
}

/// arguments of `web_search`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WebSearchArgs {
    /// what to search for.
    query: String,
    /// how many results, five by default.
    limit: Option<u64>,
}

impl Tool for WebSearchTool {
    const NAME: &'static str = "web_search";
    type Args = WebSearchArgs;
    type Output = String;
    type Error = ToolError;

    fn description(&self) -> String {
        "Search the web and return a numbered list of results. Five by default.".to_owned()
    }

    fn parameters(&self) -> Value {
        args_schema::<WebSearchArgs>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: WebSearchArgs,
    ) -> Result<String, ToolError> {
        crate::web::search_with(
            &self.endpoint,
            &args.query,
            crate::web::limit_from(args.limit),
        )
        .await
    }
}

/// the queries an editor makes: what a symbol is, where it is defined, who uses it, and what
/// the file's declarations are.
#[derive(Clone)]
struct LspTool {
    hub: Option<Arc<crate::lsp::Hub>>,
    workspace: PathBuf,
}

/// arguments of `lsp`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LspArgs {
    /// `diagnostics`, `definition`, `references`, `hover`, `symbols`, `rename` or `status`.
    action: String,
    /// the file to ask about, required except for `status`.
    path: Option<String>,
    /// the 0-based line, default the start of the file.
    line: Option<u32>,
    /// the 0-based character, default the start of the line.
    character: Option<u32>,
    /// the replacement name for `rename`.
    new_name: Option<String>,
}

impl Tool for LspTool {
    const NAME: &'static str = "lsp";
    type Args = LspArgs;
    type Output = String;
    type Error = ToolError;

    fn description(&self) -> String {
        "Ask the project's language server about the code, the way an editor does. `action` is \
         one of: `diagnostics` (what is wrong with a file), `definition`, `references`, \
         `hover`, `symbols` (the declarations a file makes), `rename` (applies the rename \
         across the project and reports the diff), or `status` (which servers are configured, \
         installed and running). `line` and `character` are 0-based and default to the start \
         of the file. `new_name` is the replacement for `rename`. `path` is required except \
         for `status`."
            .to_owned()
    }

    fn parameters(&self) -> Value {
        args_schema::<LspArgs>()
    }

    async fn call(&self, _context: &mut ToolContext, args: LspArgs) -> Result<String, ToolError> {
        let hub = self
            .hub
            .as_ref()
            .ok_or_else(|| ToolError::Unknown("lsp".to_owned()))?;
        if args.action == "status" {
            let mut out = String::new();
            for server in hub.status() {
                let state = if server.running {
                    "running"
                } else if server.installed {
                    "installed"
                } else {
                    "missing"
                };
                let version = server
                    .version
                    .map_or_else(String::new, |version| format!(" ({version})"));
                writeln!(out, "{}: {state}{version}", server.name).unwrap_or(());
            }
            return Ok(out);
        }
        let raw = args
            .path
            .as_deref()
            .ok_or_else(|| ToolError::Args("missing argument: path".to_owned()))?;
        let path = resolve_path(&self.workspace, raw)?;
        let line = args.line.unwrap_or(0);
        let character = args.character.unwrap_or(0);
        let answer = match args.action.as_str() {
            "definition" => {
                hub.definition(&path, &self.workspace, line, character)
                    .await
            }
            "diagnostics" => hub
                .diagnostics(&path, &self.workspace, crate::lsp::REQUEST_TIMEOUT)
                .await
                .map(|found| {
                    if found.is_empty() {
                        format!("{raw}: no findings")
                    } else {
                        crate::lsp::render(&found)
                    }
                }),
            "hover" => hub.hover(&path, &self.workspace, line, character).await,
            "references" => {
                hub.references(&path, &self.workspace, line, character)
                    .await
            }
            "rename" => {
                let new_name = args
                    .new_name
                    .as_deref()
                    .ok_or_else(|| ToolError::Args("missing argument: new_name".to_owned()))?;
                hub.rename(&path, &self.workspace, line, character, new_name)
                    .await
            }
            "symbols" => hub.symbols(&path, &self.workspace).await,
            other => return Err(ToolError::Args(format!("unknown lsp action: {other}"))),
        };
        answer.map_err(|error| ToolError::Args(error.to_string()))
    }
}

/// resolves a caller-supplied path against `workspace` and refuses anything outside it.
/// rig's own resolution, so the lsp tool names a file the way every other tool does.
fn resolve_path(workspace: &Path, raw: &str) -> Result<PathBuf, ToolError> {
    let local: &dyn rig_tools::workspace::Workspace = &Local;
    local
        .place(Some(workspace), true, raw)
        .map_err(|error| ToolError::Args(error.to_string()))
}

/// runs one rig tool with the arguments a call carried, converting rig's output into the
/// shape the event log records.
async fn invoke<T>(tool: &T, args: Value) -> Result<ToolOutcome, ToolError>
where
    T: Tool,
    T::Error: std::fmt::Display,
{
    let parsed: T::Args = serde_json::from_value(args)
        .map_err(|error| ToolError::Args(format!("bad arguments: {error}")))?;
    let mut context = ToolContext::new();
    let output = tool
        .call(&mut context, parsed)
        .await
        .map_err(|error| ToolError::Tool(error.to_string()))?;
    let output = output
        .into_tool_output()
        .map_err(|error| ToolError::Tool(error.to_string()))?;
    let exit_code = context
        .result::<ExitStatus>()
        .ok()
        .flatten()
        .and_then(|status| status.code());
    Ok(convert(output, exit_code))
}

/// converts rig's canonical tool output into the outcome the event log records.
fn convert(output: ToolOutput, exit_code: Option<i32>) -> ToolOutcome {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in output.into_content() {
        match block {
            ToolResultContent::Text(content) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&content.text);
            }
            ToolResultContent::Json { value } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&value.to_string());
            }
            ToolResultContent::Image(image) => {
                if let (DocumentSourceKind::Base64(data), Some(media_type)) =
                    (image.data, image.media_type)
                {
                    images.push(sa_proto::session::ImageAttachment::new(
                        media_type.to_mime_type(),
                        data,
                        None,
                    ));
                }
            }
        }
    }
    ToolOutcome {
        output: text,
        exit_code,
        images,
    }
}

/// a rig tool's spec, from its own name, description and schema.
fn spec_of<T: Tool>(tool: &T) -> ToolSpec {
    ToolSpec {
        name: T::NAME.to_owned(),
        description: tool.description(),
        parameters: tool.parameters(),
    }
}

/// a registry that takes the workspace gate around the calls that can change the tree.
///
/// the gate covers one mutating call, never a whole turn: two sessions in one repository
/// stream from the model at the same time and queue behind each other's writes, not behind
/// each other's thinking.
pub struct GatedTools {
    inner: ToolRegistry,
    gate: Arc<crate::workspace::Gate>,
    workspace: PathBuf,
    /// how long one call may run before it is stopped.
    deadline: std::time::Duration,
}

impl GatedTools {
    /// wraps `inner` so its writes to `workspace` hold `gate`, and no call runs past
    /// `deadline`.
    #[must_use]
    pub const fn new(
        inner: ToolRegistry,
        gate: Arc<crate::workspace::Gate>,
        workspace: PathBuf,
        deadline: std::time::Duration,
    ) -> Self {
        Self {
            inner,
            gate,
            workspace,
            deadline,
        }
    }

    /// takes the gate when the call can change the tree, and runs it.
    ///
    /// a call that outlives its deadline is stopped and the timeout handed back as the
    /// call's error, which the model sees as the result: a hung command costs one round
    /// trip, not the rest of the turn.
    async fn gated(
        &self,
        call: &ToolCall,
        sink: &dyn crate::agent::OutputSink,
    ) -> Result<ToolOutcome, String> {
        let _held = if writes(&call.name, &call.arguments) {
            match self.gate.acquire(&self.workspace).await {
                Ok(guard) => Some(guard),
                // a workspace whose lock file cannot be made is one we cannot serialise in;
                // refusing the call would be worse than two writes racing.
                Err(err) => {
                    tracing::warn!(%err, "running without the workspace gate");
                    None
                }
            }
        } else {
            None
        };
        tokio::time::timeout(
            self.deadline,
            self.inner.execute_streaming(call.clone(), sink),
        )
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "timed out after {}s and stopped",
                self.deadline.as_secs()
            ))
        })
    }
}

/// whether a call can change the working tree.
///
/// a read, a search, a web fetch or a todo cannot, so each runs alongside a write in the same
/// repository. a language server writes only when it renames, and a server's tool is code we
/// do not own, so both count as writing unless they say otherwise.
fn writes(name: &str, arguments: &str) -> bool {
    match name {
        "delete" | "edit" | "shell" | "write" => true,
        "lsp" => serde_json::from_str::<Value>(arguments)
            .ok()
            .and_then(|args| {
                args.get("action")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .is_none_or(|action| action == "rename"),
        other => other.starts_with(crate::mcp::TOOL_PREFIX),
    }
}

impl ToolExecutor for GatedTools {
    fn specs(&self) -> Vec<ToolSpec> {
        self.inner.specs()
    }

    fn execute(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolOutcome, String>> {
        Box::pin(async move { self.gated(&call, &crate::agent::NoOutput).await })
    }

    fn execute_streaming<'a>(
        &'a self,
        call: ToolCall,
        sink: &'a dyn crate::agent::OutputSink,
    ) -> BoxFuture<'a, Result<ToolOutcome, String>> {
        Box::pin(async move { self.gated(&call, sink).await })
    }
}

impl ToolExecutor for ToolRegistry {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.get_or_init(|| self.build_specs()).clone()
    }

    fn execute(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolOutcome, String>> {
        Box::pin(async move { self.call(&call).await.map_err(|e| e.to_string()) })
    }

    fn execute_streaming<'a>(
        &'a self,
        call: ToolCall,
        sink: &'a dyn crate::agent::OutputSink,
    ) -> BoxFuture<'a, Result<ToolOutcome, String>> {
        Box::pin(async move {
            if call.name == "shell" {
                let checked = self.checked(&call).map_err(|e| e.to_string())?;
                let (shell, mut live) = self.shell_with_live();
                let call_id = call.id.clone();
                let running = invoke(&shell, checked.args.clone());
                tokio::pin!(running);
                let result = loop {
                    tokio::select! {
                        result = &mut running => break result,
                        Some(chunk) = live.recv() => {
                            // drain whatever else arrived while the last batch was committed
                            // so a flooding command costs a commit per batch, not per line.
                            let mut batch = chunk;
                            while let Ok(more) = live.try_recv() {
                                batch.push_str(&more);
                            }
                            sink.output(&call_id, &batch);
                        }
                    }
                };
                let mut rest = String::new();
                while let Ok(chunk) = live.try_recv() {
                    rest.push_str(&chunk);
                }
                if !rest.is_empty() {
                    sink.output(&call_id, &rest);
                }
                let mut outcome = result.map_err(|e| e.to_string())?;
                if !checked.notes.is_empty() {
                    outcome.output = format!("{}\n\n{}", checked.notes.join("\n"), outcome.output);
                }
                return Ok(outcome);
            }
            self.run(&call, sink).await.map_err(|e| e.to_string())
        })
    }
}

const fn text(output: String) -> ToolOutcome {
    ToolOutcome {
        output,
        exit_code: None,
        images: Vec::new(),
    }
}

fn spec(name: &str, description: &str, parameters: Value) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: description.to_owned(),
        parameters,
    }
}

/// the change an edit made, as a unified diff with the context that shows it in place.
#[must_use]
pub fn diff(before: &str, after: &str, path: &str) -> String {
    similar::TextDiff::from_lines(before, after)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string()
}
