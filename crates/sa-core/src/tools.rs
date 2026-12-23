//! tool execution.
//!
//! tools run without asking. the only guard is that a path must resolve inside the
//! workspace. there is no permission system: no autonomy levels, no allowlist, no policy file,
//! no approval prompts. the earlier design had all three and each was removed because it was a
//! second place to state what the checkpoint already protects.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use base64::Engine as _;
use command_group::AsyncCommandGroup;
use rig_core::completion::message::{ImageMediaType, MimeType};

use crate::agent::{BoxFuture, ToolExecutor, ToolOutcome};
use crate::llm::{ToolCall, ToolSpec};

/// tool output above this is capped, with `truncated: true` recorded in the event.
pub const MAX_TOOL_OUTPUT: usize = 256 * 1024;

/// default command timeout.
pub const COMMAND_TIMEOUT_SECS: u64 = 600;

/// how many lines a read returns when the caller does not say.
pub const READ_LINES: usize = 2000;

/// the most lines a read returns however many are asked for.
pub const MAX_READ_LINES: usize = 5000;

/// the most bytes one read returns, so a file of enormous lines cannot flood the context.
pub const MAX_READ_BYTES: usize = 50 * 1024;

/// how many lines a search walks before it gives up.
pub const MAX_WALKED: usize = 5000;

/// how many matches a search returns.
pub const MAX_MATCHES: usize = 500;

/// the most lines of context a search shows around a match.
pub const MAX_CONTEXT: usize = 20;

/// how many names a directory listing shows, so one huge directory cannot flood the context.
const MAX_LISTED: usize = 500;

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
    /// no tool with that name exists.
    #[error("unknown tool: {0}")]
    Unknown(String),
}

/// the built-in tools, bound to one workspace.
pub struct ToolRegistry {
    workspace: PathBuf,
    /// how long a command may run. the constant is the daemon's answer; a test that has to
    /// see the timeout happen asks for a shorter one rather than waiting it out.
    command_timeout: std::time::Duration,
    /// the mcp servers this daemon reached, if any. their tools are the model's too.
    mcp: Option<std::sync::Arc<crate::mcp::Hub>>,
    /// the language servers this daemon started, if any. they answer about the code.
    lsp: Option<std::sync::Arc<crate::lsp::Hub>>,
    /// the tool list, built on first use.
    ///
    /// every tool call checks itself against this list and every round-trip sends it, and
    /// rebuilding eleven schemas — each with a `format!` description and a `json!` parameter
    /// block — for a value that cannot change after construction was the waste. the mcp hub is
    /// fixed by the time a registry is built, so the first answer is the answer.
    specs: std::sync::OnceLock<Vec<ToolSpec>>,
}

impl ToolRegistry {
    /// a registry with no mcp or lsp servers attached.
    #[must_use]
    pub const fn new(workspace: PathBuf) -> Self {
        Self {
            workspace,
            command_timeout: std::time::Duration::from_secs(COMMAND_TIMEOUT_SECS),
            mcp: None,
            lsp: None,
            specs: std::sync::OnceLock::new(),
        }
    }

    /// a registry that also offers the tools of every connected mcp server and asks the
    /// language servers about a file it has just changed.
    #[must_use]
    pub const fn with_hubs(
        workspace: PathBuf,
        mcp: std::sync::Arc<crate::mcp::Hub>,
        lsp: std::sync::Arc<crate::lsp::Hub>,
    ) -> Self {
        Self {
            workspace,
            command_timeout: std::time::Duration::from_secs(COMMAND_TIMEOUT_SECS),
            mcp: Some(mcp),
            lsp: Some(lsp),
            specs: std::sync::OnceLock::new(),
        }
    }

    /// a registry whose commands are given a shorter budget, so a test can watch the timeout
    /// happen rather than wait ten minutes for it.
    #[must_use]
    pub const fn with_command_timeout(mut self, budget: std::time::Duration) -> Self {
        self.command_timeout = budget;
        self
    }

    /// resolves a caller-supplied path against the workspace and refuses anything outside it.
    ///
    /// the check is made against the filesystem, not the text: a link inside the workspace
    /// that points out of it is an escape, and a lexical check cannot see one. the path that
    /// comes back is the lexical one, so a caller that writes sees the name it asked for.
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
    ///
    /// one path for every caller: with no sink a tool's live output goes nowhere, which is
    /// what a caller that only wants the result asked for. the checking and the notes were
    /// written twice, so a tool added to one of them was missing from the other.
    async fn run(
        &self,
        call: &ToolCall,
        sink: &dyn crate::agent::OutputSink,
    ) -> Result<ToolOutcome, ToolError> {
        let checked = self.checked(call)?;
        let mut outcome = self.dispatch(call, &checked.args, sink).await?;
        // a correction that was applied is said out loud, so the next call is right first
        // time rather than right because it was guessed again.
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
            // only a tool that runs a process has anything to say before it finishes.
            "bash" => self.bash_streaming(args, &call.id, sink).await,
            "edit" => self.edit(args).await.map(text),
            "find" => self.find(args).await.map(text),
            // a tool whose effect is an event rather than output writes it to the sink, which
            // is the log the turn is recording into.
            "goal_done" => Self::goal_done(args, Some(sink)).map(text),
            "grep" => self.grep(args).await.map(text),
            "lsp" => self.lsp_call(args).await.map(text),
            "read" => self.read(args).await,
            "todo" => Self::todo(args).map(text),
            "web_fetch" => crate::web::fetch(required(args, "url")?).await.map(text),
            "web_search" => {
                let query = required(args, "query")?;
                crate::web::search(query, crate::web::limit_from(args))
                    .await
                    .map(text)
            }
            "write" => self.write(args).await.map(text),
            other => Err(ToolError::Unknown(other.to_owned())),
        }
    }

    async fn read(&self, args: &Value) -> Result<ToolOutcome, ToolError> {
        let raw = required(args, "path")?;
        // the range is part of the path, the way an editor writes it, so a caller that has a
        // line in hand does not have to translate it into two more arguments.
        let (named, selector) = split_selector(raw);
        let path = self.resolve(named)?;
        if tokio::fs::metadata(&path)
            .await
            .is_ok_and(|meta| meta.is_dir())
        {
            return self.list_dir(&path, named).await.map(text);
        }
        let content = tokio::fs::read(&path).await?;
        // a picture is not text, so it is handed to the model as itself and the model looks
        // at it. the bytes are what makes it readable: decoding them to text here is what
        // made a screenshot a utf-8 error.
        if let Some(media_type) = ImageMediaType::sniff(&content) {
            let size = content.len();
            return Ok(ToolOutcome {
                output: format!(
                    "image: {raw} ({}, {})",
                    media_type.to_mime_type(),
                    bytes(size)
                ),
                exit_code: None,
                // carried as the log's own shape, so the picture survives in the history the
                // next turn is built from: a view that forgets what it looked at asks to see
                // it again.
                images: vec![sa_proto::session::ImageAttachment {
                    media_type: media_type.to_mime_type().to_owned(),
                    data: base64::engine::general_purpose::STANDARD.encode(&content),
                    name: Some(named.to_owned()),
                }],
            });
        }
        let body = String::from_utf8(content)
            .map_err(|_| ToolError::Args(format!("{raw}: neither text nor an image")))?;
        // the hashed form is what makes a line addressable; the raw text is one flag away.
        let mut hashed = args
            .get("hashline")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let mut offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(1)
            .max(1);
        let mut limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(READ_LINES)
            .clamp(1, MAX_READ_LINES);
        if let Some(selector) = selector {
            match range(selector, body.lines().count()) {
                // `:raw` is the same text without the addressing prefix.
                None if selector == "raw" => hashed = false,
                Some((start, count)) => {
                    offset = start;
                    limit = count.clamp(1, MAX_READ_LINES);
                }
                None => {
                    return Err(ToolError::Args(format!(
                        "{raw}: `:{selector}` is not a range; write `:50`, `:50-80`, `:50-`, \
                         `:-60` or `:raw`"
                    )))
                }
            }
        }
        let windowed = window(&body, offset, limit, hashed);
        Ok(text(windowed))
    }

    /// what a directory holds, so a caller that named one is told rather than refused.
    async fn list_dir(&self, path: &Path, named: &str) -> Result<String, ToolError> {
        let mut entries = tokio::fs::read_dir(path).await?;
        let mut listed = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let dir = entry.file_type().await.is_ok_and(|kind| kind.is_dir());
            listed.push(if dir { format!("{name}/") } else { name });
            if listed.len() >= MAX_LISTED {
                break;
            }
        }
        listed.sort();
        Ok(format!("{named}/\n{}", listed.join("\n")))
    }

    async fn write(&self, args: &Value) -> Result<String, ToolError> {
        let raw = required(args, "path")?;
        let path = self.resolve(raw)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // what the file held, so replacing it is a change that can be read rather than a
        // claim that something was written.
        let before = tokio::fs::read_to_string(&path).await.ok();
        let body = required(args, "content")?;
        write_atomic(&path, body).await?;
        let change = before.map_or_else(String::new, |before| {
            format!("\n\n{}", diff(&before, body, raw))
        });
        let findings = self.findings(&path).await;
        Ok(format!(
            "wrote {} bytes to {raw}{change}{findings}",
            body.len()
        ))
    }

    async fn edit(&self, args: &Value) -> Result<String, ToolError> {
        let raw = required(args, "path")?;
        let path = self.resolve(raw)?;
        let body = tokio::fs::read_to_string(&path).await?;
        // one tool, three ways to address a line. the mode makes the intent explicit, so a
        // call that mixes shapes is a mistake rather than a guess about which one it meant.
        let (edited, changed) = match pick_mode(args, raw)? {
            Mode::Hash(items) => {
                let edits = parse_hashline_edits(items)?;
                let applied = crate::hashline::apply(&body, &edits).map_err(|failure| {
                    // a refusal carries the lines to retry with, so the model does not have to
                    // guess what the file holds now.
                    ToolError::Args(format!(
                        "{raw}: {}",
                        crate::hashline::guidance(&body, &failure)
                    ))
                })?;
                (applied.source, applied.changed)
            }
            Mode::Line(items) => {
                let edits = by_line(&body, items)?;
                let applied = crate::hashline::apply(&body, &edits).map_err(|failure| {
                    ToolError::Args(format!(
                        "{raw}: {}",
                        crate::hashline::guidance(&body, &failure)
                    ))
                })?;
                (applied.source, applied.changed)
            }
            Mode::String => {
                let old = required(args, "old")?;
                let new = required(args, "new")?;
                // a model that copied the hashed line back still matches the file: the prefix
                // is addressing, not content.
                let old = crate::hashline::strip_hashed(old);
                let count = body.matches(old.as_str()).count();
                if count != 1 {
                    return Err(ToolError::Args(format!(
                        "{raw}: expected exactly one match, found {count}{}",
                        nearby(&body, &old)
                    )));
                }
                (body.replacen(old.as_str(), new, 1), Vec::new())
            }
        };
        write_atomic(&path, &edited).await?;
        // the change itself, in place: a model that has just edited a file should see what
        // it did rather than a byte count it has to take on trust.
        let change = diff(&body, &edited, raw);
        // and the hashes of what it wrote, so the next edit needs no read.
        let fresh = changed.first().map_or_else(String::new, |line| {
            format!(
                "\n\nhashes as written — reuse them for the next edit:\n{}",
                crate::hashline::window(&edited, *line, 2)
            )
        });
        let findings = self.findings(&path).await;
        Ok(format!("edited {raw}\n\n{change}{fresh}{findings}"))
    }

    /// what the language server says about a file that has just been written.
    ///
    /// bounded by a deadline: a file that is changed before a server has indexed it is
    /// still a file that was changed, and an edit must not wait on an indexer to say so.
    async fn findings(&self, path: &Path) -> String {
        let Some(hub) = &self.lsp else {
            return String::new();
        };
        match tokio::time::timeout(
            crate::lsp::EDIT_BUDGET,
            hub.diagnostics(path, &self.workspace, crate::lsp::EDIT_BUDGET),
        )
        .await
        {
            Ok(Ok(findings)) if !findings.is_empty() => {
                format!("\n\n{}", crate::lsp::render(&findings))
            }
            _ => String::new(),
        }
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

    async fn find(&self, args: &Value) -> Result<String, ToolError> {
        let pattern = required(args, "pattern")?.to_owned();
        let root = self.workspace.clone();
        let (matches, truncated) = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for entry in walk(&root).filter_map(Result::ok).take(MAX_WALKED) {
                if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.contains(&pattern) {
                    let path = entry.path();
                    out.push(
                        path.strip_prefix(root.as_path())
                            .unwrap_or(path)
                            .display()
                            .to_string(),
                    );
                    if out.len() >= MAX_MATCHES {
                        break;
                    }
                }
            }
            let cut = out.len() >= MAX_MATCHES;
            out.sort();
            (out, cut)
        })
        .await
        .map_err(|e| ToolError::Args(e.to_string()))?;
        let mut rendered = matches.join("\n");
        if truncated {
            let _ = write!(
                rendered,
                "\n\n… stopped at {MAX_MATCHES}; narrow with a longer pattern"
            );
        }
        Ok(rendered)
    }

    async fn grep(&self, args: &Value) -> Result<String, ToolError> {
        let pattern = required(args, "pattern")?.to_owned();
        // the scope is a path, and the globs narrow it: the same tool answers "where is this
        // string" and "where in this subsystem" without a second walk.
        let scope = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let root = self.resolve(scope)?;
        let ignore_case = args
            .get("ignore_case")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let context = args
            .get("context")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0)
            .min(MAX_CONTEXT);
        let files_only = args
            .get("files_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let regex = regex::RegexBuilder::new(&pattern)
            .case_insensitive(ignore_case)
            // anchors are per line, and a pattern with a literal newline crosses them.
            .multi_line(true)
            .build()
            .map_err(|e| ToolError::Args(format!("bad regex: {e}")))?;
        let overrides = self.overrides(args)?;
        let searched = root.clone();
        // the paths a result names are the ones a caller can act on, so they are relative to
        // the workspace and not to the scope that was searched: a hit under `src` reported as
        // `tools.rs` is a path that resolves to nothing.
        let workspace = self.workspace.clone();
        let (hits, truncated) = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            let mut walker = ignore::WalkBuilder::new(&searched);
            walker
                .hidden(false)
                .filter_entry(|entry| entry.file_name() != ".git");
            if let Some(overrides) = overrides {
                walker.overrides(overrides);
            }
            for entry in walker.build().filter_map(Result::ok).take(MAX_WALKED) {
                if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                    continue;
                }
                let Ok(body) = std::fs::read_to_string(entry.path()) else {
                    continue;
                };
                let shown = entry
                    .path()
                    .strip_prefix(&workspace)
                    .unwrap_or_else(|_| entry.path())
                    .display()
                    .to_string();
                if files_only {
                    if regex.is_match(&body) {
                        out.push(shown);
                    }
                    if out.len() >= MAX_MATCHES {
                        return (out, true);
                    }
                    continue;
                }
                let lines: Vec<&str> = body.lines().collect();
                // the byte offset each line starts at, so a match is placed by a binary
                // search. counting newlines from the top for every match made a file with
                // many hits quadratic in its own length.
                let starts: Vec<usize> = std::iter::once(0)
                    .chain(body.match_indices('\n').map(|(at, _)| at + 1))
                    .collect();
                let mut wanted: std::collections::BTreeSet<usize> =
                    std::collections::BTreeSet::new();
                for found in regex.find_iter(&body) {
                    // the line a match starts on, which is what a caller can act on.
                    let line = starts.partition_point(|start| *start <= found.start()) - 1;
                    for around in line.saturating_sub(context)
                        ..=(line + context).min(lines.len().saturating_sub(1))
                    {
                        wanted.insert(around);
                    }
                }
                for line in wanted {
                    let Some(text) = lines.get(line) else {
                        continue;
                    };
                    out.push(format!("{shown}:{}:{}", line + 1, text.trim_end()));
                    if out.len() >= MAX_MATCHES {
                        return (out, true);
                    }
                }
            }
            (out, false)
        })
        .await
        .map_err(|e| ToolError::Args(e.to_string()))?;
        if hits.is_empty() {
            // the next move is named, because an empty result is where a model starts
            // guessing: a name is `find`, a symbol is `lsp`.
            return Ok("no matches — `find` searches names, `lsp` searches symbols".to_owned());
        }
        let mut rendered = hits.join("\n");
        if truncated {
            // a list that stopped is not a list that ended, and the difference is the
            // conclusion the model draws from it.
            let _ = write!(
                rendered,
                "\n\n… stopped at {MAX_MATCHES}; narrow with `path` or `glob`"
            );
        }
        Ok(rendered)
    }

    /// the globs a search is narrowed by, or none when the caller gave none.
    fn overrides(&self, args: &Value) -> Result<Option<ignore::overrides::Override>, ToolError> {
        let globs = string_list(args, "glob");
        let excludes = string_list(args, "exclude");
        if globs.is_empty() && excludes.is_empty() {
            return Ok(None);
        }
        let mut builder = ignore::overrides::OverrideBuilder::new(&self.workspace);
        for glob in &globs {
            builder
                .add(glob)
                .map_err(|e| ToolError::Args(format!("bad glob {glob:?}: {e}")))?;
        }
        for exclude in &excludes {
            builder
                .add(&format!("!{exclude}"))
                .map_err(|e| ToolError::Args(format!("bad exclude {exclude:?}: {e}")))?;
        }
        let overrides = builder
            .build()
            .map_err(|e| ToolError::Args(format!("bad globs: {e}")))?;
        Ok(Some(overrides))
    }

    /// runs a command in its own process group, reporting its output as it arrives.
    ///
    /// the group is what gets killed, so a `sleep 100 &` cannot outlive the shell that
    /// started it, and a cancelled turn takes the whole tree with it.
    async fn bash_streaming(
        &self,
        args: &Value,
        call_id: &str,
        sink: &dyn crate::agent::OutputSink,
    ) -> Result<ToolOutcome, ToolError> {
        let command = required(args, "command")?.to_owned();

        let mut process = tokio::process::Command::new("sh");
        process
            .arg("-c")
            .arg(&command)
            .current_dir(&self.workspace)
            // the environment is inherited from the running daemon, never rebuilt: a
            // hardcoded PATH is wrong on every machine that is not the one it was set on.
            .stdin(std::process::Stdio::null())
            // group_spawn inherits the parent's streams unless they are asked for.
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let mut child = process
            .group_spawn()
            .map_err(|e| ToolError::Args(e.to_string()))?;
        let mut killer = KillGroup(child.id().and_then(|id| i32::try_from(id).ok()));

        // both streams are read as they arrive: a build says what it is doing while it
        // does it, and waiting for the end makes a slow command look like a hung one.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        {
            let inner = child.inner();
            if let Some(stdout) = inner.stdout.take() {
                tokio::spawn(pump(stdout, tx.clone()));
            }
            if let Some(stderr) = inner.stderr.take() {
                tokio::spawn(pump(stderr, tx.clone()));
            }
        }
        drop(tx);

        let collected = async {
            // the deadline is the whole command's, not each read's: a command that chatters
            // forever must still be stopped, and one that stops talking but does not exit is
            // still a command that overran.
            let deadline = tokio::time::Instant::now() + self.command_timeout;
            let mut bytes: Vec<u8> = Vec::new();
            let mut exit = None;
            loop {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(left, rx.recv()).await {
                    Ok(Some(chunk)) => {
                        // the live view is best effort: a chunk that splits a character shows
                        // a replacement for an instant. the recorded output is decoded whole.
                        sink.output(call_id, &String::from_utf8_lossy(&chunk));
                        bytes.extend_from_slice(&chunk);
                    }
                    Ok(None) => {
                        // the command closed its streams; it still has to be reaped.
                        exit = tokio::time::timeout(left, child.wait())
                            .await
                            .ok()
                            .transpose()?;
                        break;
                    }
                    Err(_) => break,
                }
            }
            Ok::<_, std::io::Error>((String::from_utf8_lossy(&bytes).into_owned(), exit))
        };

        let (output, status) = collected.await?;
        let Some(status) = status else {
            // what the command did say is handed back with the failure: a timed-out build's
            // output is the thing that says why it took that long, and dropping it left the
            // operator with a duration and no evidence.
            let (kept, truncated) = crate::agent::cap_tool_output(output);
            return Err(ToolError::Args(format!(
                "timed out after {}s{}:\n\n{kept}",
                self.command_timeout.as_secs(),
                if truncated { " (output truncated)" } else { "" },
            )));
        };
        killer.disarm();

        Ok(ToolOutcome {
            output,
            exit_code: status.code(),
            images: Vec::new(),
        })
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
}

/// the tools a registry offers, rendered from its parts.
///
/// a free function because the list depends on the mcp hub rather than on the registry, which
/// leaves the cache as the only state involved.
fn build_specs(mcp: Option<&crate::mcp::Hub>) -> Vec<ToolSpec> {
    let mut tools = vec![
            spec(
                "bash",
                &format!(
                    "Run a shell command with `sh -c` in the workspace. Returns combined stdout \
                     and stderr plus the exit code. Times out after {COMMAND_TIMEOUT_SECS} seconds. \
                     Output is capped at {} KiB and marked when cut.",
                    MAX_TOOL_OUTPUT / 1024
                ),
                json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
            ),
            spec(
                "edit",
                "Change a file in place, addressed one of three ways. `mode: hash` (the default) \
                 takes `edits: [{hash, content}]`, where hash is the `hhhhhh` prefix `read` \
                 returned: it names the text itself, so a line that has moved is still found \
                 and a line that has changed is refused. `mode: line` takes \
                 `edits: [{line, content}]` and is for a file read a moment ago. `mode: string` \
                 takes `old`/`new` exact text and is for a change you already know verbatim. \
                 Give `content` as the replacement lines, or an empty string to delete them.",
                json!({"type": "object", "properties": {"path": {"type": "string"}, "mode": {"type": "string", "enum": ["hash", "line", "string"]}, "edits": {"type": "array", "items": {"type": "object"}}, "old": {"type": "string"}, "new": {"type": "string"}}, "required": ["path"]}),
            ),
            spec(
                "find",
                &format!(
                    "Find files whose name contains the pattern. Reach for this when you know a \
                     name or want to see what a subsystem is called; reach for `grep` when you \
                     know a string, and `lsp` when you want the code that defines or uses a \
                     symbol. Walks at most {MAX_WALKED} entries and returns at most \
                     {MAX_MATCHES} paths."
                ),
                json!({"type": "object", "properties": {"pattern": {"type": "string"}}, "required": ["pattern"]}),
            ),
            spec(
                "goal_done",
                "Signal that the active goal is genuinely achieved, or that impossibility is \
                 confirmed. Give an honest one-line summary: exploratory progress (\"investigated\", \
                 \"explored as far as possible\") is not completion. A blocker is a result too, so \
                 say exactly what blocks it.",
                json!({"type": "object", "properties": {"summary": {"type": "string"}}, "required": ["summary"]}),
            ),
            spec(
                "grep",
                &format!(
                    "Search file contents with a regular expression. `path` scopes the search to \
                     a file or directory, `glob` narrows it to matching names (`src/**/*.rs`) \
                     and `exclude` drops them; `ignore_case` and `context` do what they say. \
                     `files_only` returns just the paths. Anchors are per line and a literal \
                     newline in the pattern crosses them. Walks at most {MAX_WALKED} files and \
                     returns at most {MAX_MATCHES} lines."
                ),
                json!({"type": "object", "properties": {"pattern": {"type": "string"}, "path": {"type": "string"}, "glob": {"type": "array", "items": {"type": "string"}}, "exclude": {"type": "array", "items": {"type": "string"}}, "ignore_case": {"type": "boolean"}, "context": {"type": "integer"}, "files_only": {"type": "boolean"}}, "required": ["pattern"]}),
            ),
            spec(
                "lsp",
                "Ask the project's language server about the code, the way an editor does. \
                 `action` is one of: `diagnostics` (what is wrong with a file), `definition`, \
                 `references`, `hover`, `symbols` (the declarations a file makes), `rename` \
                 (applies the rename across the project and reports the diff), or `status` \
                 (which servers are configured, installed and running). `line` and \
                 `character` are 0-based and default to the start of the file. `new_name` is \
                 the replacement for `rename`. `path` is required except for `status`. Every \
                 `edit` and `write` also reports the findings for the file it changed.",
                json!({"type": "object", "properties": {"action": {"type": "string"}, "path": {"type": "string"}, "line": {"type": "integer"}, "character": {"type": "integer"}, "new_name": {"type": "string"}}, "required": ["action"]}),
            ),
            spec(
                "read",
                &format!(
                    "Read a file as text, each line prefixed with `hhhhhh|`: the hash names that \
                     line for `edit`. Put a range in the path the way an editor writes it — \
                     `notes.txt:450-455`, `notes.txt:-5` for the last five, `notes.txt:50-` from \
                     50 on, or `notes.txt:raw` for the text without the prefix. A directory \
                     lists what it holds. Returns at most {READ_LINES} lines or {} KiB; when \
                     there is more, the last line says where to continue. An image (`png`, \
                     `jpeg`, `gif`, `webp`) is not decoded: it is returned as the picture \
                     itself, so reading it is how you look at a screenshot, a diagram or a \
                     photo.",
                    MAX_READ_BYTES / 1024
                ),
                json!({"type": "object", "properties": {"path": {"type": "string"}, "hashline": {"type": "boolean"}, "offset": {"type": "integer"}, "limit": {"type": "integer"}}, "required": ["path"]}),
            ),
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
            spec(
                "write",
                "Write a file, creating it or replacing its contents entirely. Prefer `edit` for \
                 a change to a file that already exists: a rewrite re-sends the whole file, and \
                 every later round-trip pays for it again.",
                json!({"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}, "required": ["path", "content"]}),
            ),
        ];
    // every connected server's tools, named so they cannot shadow a built-in.
    if let Some(hub) = mcp {
        tools.extend(hub.specs());
    }
    tools
}

impl ToolExecutor for ToolRegistry {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs
            .get_or_init(|| build_specs(self.mcp.as_deref()))
            .clone()
    }

    fn execute(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolOutcome, String>> {
        Box::pin(async move { self.call(&call).await.map_err(|e| e.to_string()) })
    }

    fn execute_streaming<'a>(
        &'a self,
        call: ToolCall,
        sink: &'a dyn crate::agent::OutputSink,
    ) -> BoxFuture<'a, Result<ToolOutcome, String>> {
        Box::pin(async move { self.run(&call, sink).await.map_err(|e| e.to_string()) })
    }
}

/// writes a file so that a crash leaves the old contents or the new ones, never half of
/// either, and so that the mode it already had survives.
///
/// the work is blocking, so it runs on the pool rather than on the reactor: an fsync on a
/// slow disk must not stall every other connection the daemon is serving.
async fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    let path = path.to_path_buf();
    let body = body.as_bytes().to_vec();
    tokio::task::spawn_blocking(move || crate::workspace::write(&path, &body))
        .await
        .map_err(|err| std::io::Error::other(err.to_string()))?
}

/// wraps plain text output as a tool outcome.
const fn text(output: String) -> ToolOutcome {
    ToolOutcome {
        output,
        exit_code: None,
        images: Vec::new(),
    }
}

/// a file size the way a person reads it, for the line that names a picture.
fn bytes(size: usize) -> String {
    if size >= 1024 * 1024 {
        format!("{} MiB", size / (1024 * 1024))
    } else {
        format!("{} KiB", (size / 1024).max(1))
    }
}

fn spec(name: &str, description: &str, parameters: Value) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: description.to_owned(),
        parameters,
    }
}

/// reads one of a child's streams into the live sink until the stream closes.
async fn pump<R>(mut reader: R, tx: tokio::sync::mpsc::Sender<Vec<u8>>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;

    let mut buf = vec![0_u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                if tx.send(buf[..read].to_vec()).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// the files a search walks.
///
/// the project's own ignore files decide what is searched, so a coding agent sees the
/// files the developer sees rather than the build output. a dotfile is still source —
/// `.github/workflows/ci.yml` is searched — but the git directory itself never is.
fn walk(root: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build()
}

/// one hashline edit, read as leniently as the model writes it.
///
/// a model gets this wrong often enough that the shapes it is likely to reach for are all
/// accepted: the hash with its separator still attached, `new` for the replacement, and
/// `line_number` for the hint. anything genuinely missing is named.
/// which addressing an edit call is written in.
enum Mode<'a> {
    /// by the hash of the line's own text, which is where it is even after it moves.
    Hash(&'a [Value]),
    /// by the number the model read, which is only right until anything above it shifts.
    Line(&'a [Value]),
    /// by the exact text, which needs no read and tolerates no ambiguity.
    String,
}

/// reads the addressing a call is written in, and refuses a call that mixes them.
///
/// a mode that is asked for and a shape that contradicts it is a mistake worth naming: a
/// model that sends `edits` with `mode: string` has a different idea of the tool than the
/// tool does, and the correction is cheaper than the edit.
fn pick_mode<'a>(args: &'a Value, raw: &str) -> Result<Mode<'a>, ToolError> {
    let items = args
        .get("edits")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let literal = match (args.get("old"), args.get("new")) {
        (Some(_), Some(_)) => true,
        (None, None) => false,
        _ => {
            return Err(ToolError::Args(format!(
                "{raw}: `old` and `new` go together; give both"
            )))
        }
    };
    match args.get("mode").and_then(Value::as_str) {
        Some(mode) => match (mode, items, literal) {
            ("hash", Some(items), _) => Ok(Mode::Hash(items)),
            ("line", Some(items), _) => Ok(Mode::Line(items)),
            ("string", _, true) => Ok(Mode::String),
            ("hash" | "line" | "string", _, _) => Err(ToolError::Args(format!(
                "{raw}: mode `{mode}` needs {}",
                if mode == "string" {
                    "`old` and `new`"
                } else {
                    "`edits`"
                }
            ))),
            _ => Err(ToolError::Args(format!(
                "{raw}: mode `{mode}` is not one of: hash, line, string"
            ))),
        },
        None if items.is_some() && literal => Err(ToolError::Args(format!(
            "{raw}: give `edits` or `old`/`new`, not both"
        ))),
        None => match items {
            Some(items) => Ok(Mode::Hash(items)),
            None if literal => Ok(Mode::String),
            None => Err(ToolError::Args(format!(
                "{raw}: say how to address the change: `edits` of hashes, `edits` of lines, \
                 or `old`/`new` text"
            ))),
        },
    }
}

/// addresses edits by the line number the model read, taking the hash from the file as it
/// stands now.
///
/// the hash is what `apply` matches on, so a line that has moved is still found; a line that
/// no longer exists is refused rather than silently replacing the wrong one.
fn by_line(source: &str, items: &[Value]) -> Result<Vec<crate::hashline::Edit>, ToolError> {
    let lines: Vec<&str> = source.lines().collect();
    let mut edits = Vec::with_capacity(items.len());
    for item in items {
        let line = item
            .get("line")
            .or_else(|| item.get("line_number"))
            .and_then(Value::as_u64)
            .and_then(|number| usize::try_from(number).ok())
            .ok_or_else(|| ToolError::Args("each edit needs a line".to_owned()))?;
        let text = lines.get(line.saturating_sub(1)).ok_or_else(|| {
            ToolError::Args(format!(
                "line {line} is past the end; the file has {}",
                lines.len()
            ))
        })?;
        let content = item
            .get("content")
            .or_else(|| item.get("new"))
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::Args("each edit needs content".to_owned()))?;
        edits.push(crate::hashline::Edit {
            hash: crate::hashline::hash_line(text),
            line: Some(line),
            content: content.to_owned(),
        });
    }
    Ok(edits)
}

fn parse_hashline_edits(items: &[Value]) -> Result<Vec<crate::hashline::Edit>, ToolError> {
    let mut edits = Vec::with_capacity(items.len());
    for item in items {
        let raw = item
            .get("hash")
            .or_else(|| item.get("line_hash"))
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::Args("each edit needs a hash".to_owned()))?;
        // `hhhhhh|content` copied whole still names the line.
        let hash = raw.split('|').next().unwrap_or(raw).trim().to_owned();
        if hash.is_empty() {
            return Err(ToolError::Args("each edit needs a hash".to_owned()));
        }
        let content = item
            .get("content")
            .or_else(|| item.get("new"))
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::Args("each edit needs content".to_owned()))?;
        let line = item
            .get("line")
            .or_else(|| item.get("line_number"))
            .and_then(Value::as_u64)
            .and_then(|number| usize::try_from(number).ok());
        edits.push(crate::hashline::Edit {
            hash,
            line,
            content: content.to_owned(),
        });
    }
    Ok(edits)
}

/// where the text a model quoted still is, when an `old`/`new` edit finds nothing.
///
/// an edit that matches nothing is the model quoting a file that has moved on. pointing at
/// the line its quote starts on turns a dead end into a hashline edit it can make instead.
fn nearby(body: &str, quoted: &str) -> String {
    let Some(anchor) = quoted.lines().find(|line| !line.trim().is_empty()) else {
        return String::new();
    };
    let Some(at) = body.lines().position(|line| line == anchor) else {
        return String::new();
    };
    format!(
        "\n\nwhat the file holds there now — edit by hash instead:\n{}",
        crate::hashline::window(body, at + 1, 4)
    )
}

/// one window of a file, and what it says about the rest of it.
///
/// a read is bounded on purpose: a model that wants more asks for the next window, which is
/// cheaper than paying for a whole long file to look at one part of it. the footer is what
/// makes that possible, because a cut a model cannot see is a cut it will edit blind.
fn window(source: &str, offset: usize, limit: usize, hashed: bool) -> String {
    let lines: Vec<&str> = source.lines().collect();
    let total = lines.len();
    let start = offset.saturating_sub(1).min(total);

    let mut body = String::new();
    let mut shown = 0_usize;
    let mut bytes = 0_usize;
    for line in lines.iter().skip(start).take(limit) {
        let cost = line.len() + 1 + if hashed { 7 } else { 0 };
        // the byte budget never splits a line: a half line is worse than one fewer.
        if shown > 0 && bytes + cost > MAX_READ_BYTES {
            break;
        }
        if hashed {
            let _ = writeln!(body, "{}|{line}", crate::hashline::hash_line(line));
        } else {
            let _ = writeln!(body, "{line}");
        }
        bytes += cost;
        shown += 1;
    }

    if shown == 0 {
        return format!(
            "(no lines at offset {offset}; the file has {total}){}",
            if total == 0 { " and is empty" } else { "" }
        );
    }
    let last = start + shown;
    if last >= total {
        return body;
    }
    let _ = write!(
        body,
        "\n… lines {offset}-{last} of {total}; continue with offset={}",
        last + 1
    );
    body
}

/// the change an edit made, as a unified diff with the context that shows it in place.
///
/// a diff is what makes an edit reviewable: the lines around it say whether the change
/// landed where it was meant to, which a byte count cannot.
#[must_use]
pub fn diff(before: &str, after: &str, path: &str) -> String {
    similar::TextDiff::from_lines(before, after)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string()
}

/// splits a path from the range selector an editor writes at the end of one.
///
/// the tail only counts as a selector when it is exactly a selector: a colon in a name is
/// left alone, which is why the shape is checked rather than split on the last colon.
fn split_selector(raw: &str) -> (&str, Option<&str>) {
    let Some((named, tail)) = raw.rsplit_once(':') else {
        return (raw, None);
    };
    let looks_like_selector = tail == "raw"
        || (!tail.is_empty()
            && tail
                .chars()
                .all(|c| c.is_ascii_digit() || c == '-' || c == ','));
    if looks_like_selector {
        (named, Some(tail))
    } else {
        (raw, None)
    }
}

/// turns `50`, `50-80`, `50-` or `-60` into the window it names.
///
/// `None` means the tail was not a range at all, which is how `:raw` is told apart from a
/// typo.
fn range(tail: &str, total: usize) -> Option<(usize, usize)> {
    match tail.split_once('-') {
        None => Some((tail.parse().ok()?, 1)),
        Some((from, "")) => Some((from.parse().ok()?, READ_LINES)),
        Some(("", to)) => {
            let count: usize = to.parse().ok()?;
            Some((total.saturating_sub(count).saturating_add(1).max(1), count))
        }
        Some((from, to)) => {
            let start: usize = from.parse().ok()?;
            let end: usize = to.parse().ok()?;
            Some((start, end.saturating_sub(start).saturating_add(1)))
        }
    }
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::Args(format!("missing argument: {key}")))
}

/// a list argument, accepting one string as a list of one.
///
/// a model that has a single glob reaches for the string form, and refusing it costs a turn
/// to learn nothing.
fn string_list(args: &Value, key: &str) -> Vec<String> {
    match args.get(key) {
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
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
///
/// a path that does not exist yet cannot hide a link, so the longest existing prefix is what
/// the filesystem is asked about and the remainder is appended as written. a path nothing on
/// disk can resolve is answered lexically, which is the best that can be said about it.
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
        assert_eq!(normalise(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
    }

    #[test]
    fn path_escape_is_refused() {
        let registry = ToolRegistry::new(PathBuf::from("/workspace"));
        assert!(registry.resolve("sub/file.rs").is_ok());
        assert!(matches!(
            registry.resolve("../outside"),
            Err(ToolError::Escape(_))
        ));
        assert!(matches!(
            registry.resolve("/etc/passwd"),
            Err(ToolError::Escape(_))
        ));
    }

    #[test]
    #[allow(clippy::expect_used)]
    fn a_link_that_points_out_is_an_escape() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        std::fs::write(outside.path().join("secret"), "s").expect("write");
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).expect("symlink");

        let registry = ToolRegistry::new(dir.path().to_path_buf());
        assert!(registry.resolve("escape/secret").is_err());
        // and a link that stays inside is not.
        std::os::unix::fs::symlink(dir.path(), dir.path().join("self")).expect("symlink");
        assert!(registry.resolve("self/secret").is_ok());
    }

    /// an edit replaces the file's inode, and a fresh inode is created with the default mode:
    /// without copying the old one across, every edit stripped the executable bit. a turn that
    /// was asked to change one line must not change anything else.
    #[tokio::test]
    #[allow(clippy::expect_used)]
    async fn an_edit_keeps_the_files_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho one\n").expect("write");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let registry = ToolRegistry::new(dir.path().to_path_buf());
        let call = ToolCall {
            id: "c1".to_owned(),
            name: "edit".to_owned(),
            arguments: json!({
                "path": "run.sh",
                "mode": "string",
                "old": "echo one",
                "new": "echo two",
            })
            .to_string(),
        };
        registry.execute(call).await.expect("edit");

        let mode = std::fs::metadata(&script)
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755, "the executable bit survived the edit");
        assert!(std::fs::read_to_string(&script)
            .expect("read")
            .contains("echo two"));
    }

    /// a command that overruns still reports what it said. the output of a timed-out build is
    /// the evidence for why it took that long, and dropping it left a duration and no reason.
    #[tokio::test]
    #[allow(clippy::expect_used)]
    async fn a_timed_out_command_hands_back_what_it_said() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry = ToolRegistry::new(dir.path().to_path_buf())
            .with_command_timeout(std::time::Duration::from_millis(200));
        let call = ToolCall {
            id: "c1".to_owned(),
            name: "bash".to_owned(),
            arguments: json!({"command": "echo before; sleep 30"}).to_string(),
        };

        let error = registry
            .execute(call)
            .await
            .expect_err("a command past its budget must fail");
        assert!(error.contains("timed out"), "{error}");
        assert!(
            error.contains("before"),
            "the output is handed back: {error}"
        );
    }
}

/// kills the whole process group when dropped, so a command that is abandoned by a
/// cancelled turn takes everything it started with it.
struct KillGroup(Option<i32>);

impl KillGroup {
    const fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            // the group may already be gone, which is not an error worth reporting.
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(group),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod group_tests {
    use super::*;

    /// a command that backgrounds a child and waits, as a long build does.
    const BACKGROUNDED: &str = "sleep 30 & echo $! > ";

    #[tokio::test]
    async fn abandoning_a_command_kills_what_it_started() {
        let dir = std::env::temp_dir().join(format!("sa-group-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let pid_file = dir.join("child.pid");
        let _ = std::fs::remove_file(&pid_file);

        let registry = std::sync::Arc::new(ToolRegistry::new(dir.clone()));
        let command = format!("{BACKGROUNDED}{}; wait", pid_file.display());
        let call = ToolCall {
            id: "c1".to_owned(),
            name: "bash".to_owned(),
            arguments: json!({ "command": command }).to_string(),
        };
        let running = tokio::spawn({
            let registry = std::sync::Arc::clone(&registry);
            async move { registry.execute(call).await }
        });

        // let the shell start and write the grandchild's pid.
        for _ in 0..100 {
            if pid_file.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("the grandchild must report its pid")
            .trim()
            .parse()
            .expect("a pid");
        assert!(alive(pid), "the grandchild is running before the drop");

        // aborting the task is what escape does: the future is dropped.
        running.abort();

        let mut dead = false;
        for _ in 0..100 {
            if !alive(pid) {
                dead = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(dead, "the grandchild outlived the turn: {pid}");
    }

    fn alive(pid: i32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
    }
}
