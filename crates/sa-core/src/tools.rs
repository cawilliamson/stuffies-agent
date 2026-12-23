//! tool execution.
//!
//! the file, search and shell tools are `rig-tools`' own: their schemas, descriptions,
//! confinement and process groups are rig's. what is added on top is the sa-specific tools
//! (`goal_done`, `todo`, `lsp`, `web_fetch`, `web_search`) and the connected mcp servers'
//! tools behind their `mcp__` prefix.
//!
//! tools run without asking. the only guard is that a path must resolve inside the
//! workspace. there is no permission system: no autonomy levels, no allowlist, no policy file,
//! no approval prompts. the earlier design had all three and each was removed because it was a
//! second place to state what the checkpoint already protects.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use rig_core::completion::message::{DocumentSourceKind, MimeType as _, ToolResultContent};
use rig_core::tool::{ExitStatus, IntoToolOutput as _, Tool, ToolContext, ToolOutput};
use rig_tools::process::Launcher;
use rig_tools::workspace::Local;
use rig_tools::{Delete, Edit, List, Live, Move, Read, Search, Seen, Shell, Write};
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
pub enum ToolError {
    /// the path resolved outside the workspace.
    #[error("path escapes the workspace: {0}")]
    Escape(String),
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

/// the rig-tools the registry runs, sharing the workspace, its confinement and what `read`
/// has shown so `edit` can tell whether a file changed since.
struct RigTools {
    read: Read,
    write: Write,
    edit: Edit,
    search: Search,
    list: List,
    delete: Delete,
    move_: Move,
    shell: Shell,
}

impl RigTools {
    /// the rig-tools bound to `workspace`, refusing any path outside it.
    fn new(workspace: &Path) -> Self {
        let local: Arc<dyn rig_tools::workspace::Workspace> = Arc::new(Local);
        let base = Some(workspace.to_path_buf());
        let seen = Seen::default();
        Self {
            read: Read {
                workspace: Arc::clone(&local),
                base: base.clone(),
                confine: true,
                seen: seen.clone(),
            },
            write: Write {
                workspace: Arc::clone(&local),
                base: base.clone(),
                confine: true,
                seen: seen.clone(),
            },
            edit: Edit {
                workspace: Arc::clone(&local),
                base: base.clone(),
                confine: true,
                seen,
            },
            search: Search {
                workspace: Arc::clone(&local),
                base: base.clone(),
                confine: true,
            },
            list: List {
                workspace: Arc::clone(&local),
                base: base.clone(),
                confine: true,
            },
            delete: Delete {
                workspace: Arc::clone(&local),
                base: base.clone(),
                confine: true,
            },
            move_: Move {
                workspace: Arc::clone(&local),
                base,
                confine: true,
            },
            shell: Shell {
                workspace: local,
                launcher: Launcher::default().in_dir(workspace.to_path_buf()),
                live: None,
                spill: None,
                cut: None,
                confine: true,
            },
        }
    }
}

/// the built-in tools, bound to one workspace.
pub struct ToolRegistry {
    workspace: PathBuf,
    /// the mcp servers this daemon reached, if any. their tools are the model's too.
    mcp: Option<Arc<crate::mcp::Hub>>,
    /// the language servers this daemon started, if any. they answer about the code.
    lsp: Option<Arc<crate::lsp::Hub>>,
    /// the rig-tools, built once and shared by every call.
    rig: RigTools,
    /// the tool list, built on first use.
    specs: OnceLock<Vec<ToolSpec>>,
}

impl ToolRegistry {
    /// a registry with no mcp or lsp servers attached.
    #[must_use]
    pub fn new(workspace: PathBuf) -> Self {
        let rig = RigTools::new(&workspace);
        Self {
            workspace,
            mcp: None,
            lsp: None,
            rig,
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
        let rig = RigTools::new(&workspace);
        Self {
            workspace,
            mcp: Some(mcp),
            lsp: Some(lsp),
            rig,
            specs: OnceLock::new(),
        }
    }

    /// resolves a caller-supplied path against the workspace and refuses anything outside it.
    fn resolve(&self, raw: &str) -> Result<PathBuf, ToolError> {
        let joined = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            self.workspace.join(raw)
        };
        let normalised = normalise(&joined);
        let root = real(&self.workspace);
        let checked = real(&normalised);
        if !checked.starts_with(&root) {
            return Err(ToolError::Escape(checked.display().to_string()));
        }
        Ok(normalised)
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
            "goal_done" => Self::goal_done(args, Some(sink)).map(text),
            "list" => invoke(&self.rig.list, args.clone()).await,
            "lsp" => self.lsp_call(args).await.map(text),
            "move" => invoke(&self.rig.move_, args.clone()).await,
            "read" => invoke(&self.rig.read, args.clone()).await,
            "search" => invoke(&self.rig.search, args.clone()).await,
            "shell" => invoke(&self.rig.shell, args.clone()).await,
            "todo" => Self::todo(args).map(text),
            "web_fetch" => crate::web::fetch(required(args, "url")?).await.map(text),
            "web_search" => {
                let query = required(args, "query")?;
                crate::web::search(query, crate::web::limit_from(args))
                    .await
                    .map(text)
            }
            "write" => invoke(&self.rig.write, args.clone()).await,
            other => Err(ToolError::Unknown(other.to_owned())),
        }
    }

    /// the shell tool with its live output wired to a channel the blocking command thread
    /// can send on, and the receiving end to forward from.
    fn shell_with_live(&self) -> (Shell, tokio::sync::mpsc::Receiver<String>) {
        let (tx, rx) = tokio::sync::mpsc::channel::<String>(64);
        let mut shell = self.rig.shell.clone();
        shell.live = Some(Live::new(move |text| {
            let _ = tx.blocking_send(text.to_owned());
        }));
        (shell, rx)
    }

    /// the queries an editor makes: what a symbol is, where it is defined, who uses it, and
    /// what the file's declarations are.
    async fn lsp_call(&self, args: &Value) -> Result<String, ToolError> {
        let hub = self
            .lsp
            .as_ref()
            .ok_or_else(|| ToolError::Unknown("lsp".to_owned()))?;
        let action = required(args, "action")?;
        if action == "status" {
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
                let _ = writeln!(out, "{}: {state}{version}", server.name);
            }
            return Ok(out);
        }
        let raw = required(args, "path")?;
        let path = self.resolve(raw)?;
        let line = args
            .get("line")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let character = args
            .get("character")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let answer = match action {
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
                hub.rename(
                    &path,
                    &self.workspace,
                    line,
                    character,
                    required(args, "new_name")?,
                )
                .await
            }
            "symbols" => hub.symbols(&path, &self.workspace).await,
            other => return Err(ToolError::Args(format!("unknown lsp action: {other}"))),
        };
        answer.map_err(|error| ToolError::Args(error.to_string()))
    }

    /// marks the active goal done. the whole effect is the event it records: the daemon
    /// reads its own log to decide whether another nudge is owed, so there is no second copy
    /// of "is this finished" that can disagree with the transcript.
    fn goal_done(
        args: &Value,
        sink: Option<&dyn crate::agent::OutputSink>,
    ) -> Result<String, ToolError> {
        let summary = required(args, "summary")?.trim();
        if summary.is_empty() {
            return Err(ToolError::Args("summary is empty".to_owned()));
        }
        if let Some(sink) = sink {
            sink.event(
                sa_proto::session::kinds::GOAL_DONE,
                &json!({"summary": summary}),
            );
        }
        Ok(format!("goal marked done: {summary}"))
    }

    /// renders the plan the model is working to. nothing is stored: the model sends the
    /// whole list each time and the transcript is where it lives, so a restart or a second
    /// client costs nothing and there is no second copy of the truth.
    fn todo(args: &Value) -> Result<String, ToolError> {
        let items = args
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| ToolError::Args("missing argument: items".to_owned()))?;
        if items.len() > MAX_TODOS {
            return Err(ToolError::Args(format!(
                "at most {MAX_TODOS} items, got {}",
                items.len()
            )));
        }
        if items.is_empty() {
            return Ok("no items".to_owned());
        }
        let mut out = String::new();
        let mut done = 0usize;
        for (index, item) in items.iter().enumerate() {
            let content = item
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|content| !content.is_empty())
                .ok_or_else(|| ToolError::Args(format!("item {index} has no content")))?;
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError::Args(format!("item {index} has no status")))?;
            let mark = match status {
                "completed" => {
                    done += 1;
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
            let _ = writeln!(out, "{}. {mark} {content}", index + 1);
        }
        let _ = write!(out, "{done}/{} done", items.len());
        Ok(out)
    }

    /// the tool list, built from the rig-tools' own descriptions and schemas plus the
    /// sa-specific tools and any connected mcp server's.
    fn build_specs(&self) -> Vec<ToolSpec> {
        let mut tools = vec![
            spec_of(&self.rig.delete),
            spec_of(&self.rig.edit),
            spec(
                "goal_done",
                "Signal that the active goal is genuinely achieved, or that impossibility is \
                 confirmed. Give an honest one-line summary: exploratory progress (\"investigated\", \
                 \"explored as far as possible\") is not completion. A blocker is a result too, so \
                 say exactly what blocks it.",
                json!({"type": "object", "properties": {"summary": {"type": "string"}}, "required": ["summary"]}),
            ),
            spec_of(&self.rig.list),
            spec(
                "lsp",
                "Ask the project's language server about the code, the way an editor does. \
                 `action` is one of: `diagnostics` (what is wrong with a file), `definition`, \
                 `references`, `hover`, `symbols` (the declarations a file makes), `rename` \
                 (applies the rename across the project and reports the diff), or `status` \
                 (which servers are configured, installed and running). `line` and `character` \
                 are 0-based and default to the start of the file. `new_name` is the \
                 replacement for `rename`. `path` is required except for `status`.",
                json!({"type": "object", "properties": {"action": {"type": "string"}, "path": {"type": "string"}, "line": {"type": "integer"}, "character": {"type": "integer"}, "new_name": {"type": "string"}}, "required": ["action"]}),
            ),
            spec_of(&self.rig.move_),
            spec_of(&self.rig.read),
            spec_of(&self.rig.search),
            spec_of(&self.rig.shell),
            spec(
                "todo",
                &format!(
                    "Record the plan for a multi-step task and get it back as a checklist. Send \
                     the whole list every time: it replaces the previous one. `items` is a list \
                     of `{{content, status}}` where status is one of: `completed`, \
                     `in_progress`, `pending`. Keep at most one item `in_progress`. At most \
                     {MAX_TODOS} items."
                ),
                json!({"type": "object", "properties": {"items": {"type": "array", "items": {"type": "object", "properties": {"content": {"type": "string"}, "status": {"type": "string"}}, "required": ["content", "status"]}}}, "required": ["items"]}),
            ),
            spec(
                "web_fetch",
                "Fetch a web page through an emulated browser and return it as readable \
                 markdown. Only http and https are fetched; the page is capped at 4 MiB and \
                 marked when cut.",
                json!({"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]}),
            ),
            spec(
                "web_search",
                "Search the web and return a numbered list of results. Five by default.",
                json!({"type": "object", "properties": {"query": {"type": "string"}, "limit": {"type": "integer"}}, "required": ["query"]}),
            ),
            spec_of(&self.rig.write),
        ];
        // every connected server's tools, named so they cannot shadow a built-in.
        if let Some(hub) = self.mcp.as_deref() {
            tools.extend(hub.specs());
        }
        tools
    }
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
                    images.push(sa_proto::session::ImageAttachment {
                        media_type: media_type.to_mime_type().to_owned(),
                        data,
                        name: None,
                    });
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
                        Some(chunk) = live.recv() => sink.output(&call_id, &chunk),
                    }
                };
                while let Ok(chunk) = live.try_recv() {
                    sink.output(&call_id, &chunk);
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

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::Args(format!("missing argument: {key}")))
}

/// lexical normalisation: resolve `.` and `..` without touching the filesystem.
fn normalise(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// the path a symlink chain actually names.
fn real(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&existing) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => return normalise(path),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_collapses_dot_segments() {
        assert_eq!(normalise(Path::new("/a/b/../c")), Path::new("/a/c"));
    }
}
