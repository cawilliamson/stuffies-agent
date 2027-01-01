//! the user-facing commands: run, attach, sessions.

use std::cell::Cell;
use std::io::{BufRead, IsTerminal, Write};

use sa_client::Client;
use serde_json::{json, Value};

type Result<T> = std::result::Result<T, String>;

/// how much of a tool result is shown before it is elided.
const TOOL_PREVIEW_LINES: usize = 8;
/// the most characters one previewed line may occupy, so a single long line cannot flood
/// the terminal.
const TOOL_PREVIEW_CHARS: usize = 160;

/// the byte stream to the backend: a socket to the daemon, or an encrypted connection to a
/// remote one.
pub async fn stream() -> Result<Box<dyn sa_client::Stream>> {
    let config = crate::cli::config()?;
    if let Some(addr) = crate::cli::remote_addr(&config) {
        return remote_stream(&config, &addr).await;
    }
    let path = crate::cli::socket_path(&config);
    let stream = sa_client::connect_raw(&path)
        .await
        .map_err(|e| format!("cannot reach daemon at {}: {e}", path.display()))?;
    Ok(Box::new(stream))
}

/// the encrypted stream to a remote daemon. this device's identity and the daemon's pinned
/// public key come from the managed config, and the key has no unverified fallback.
async fn remote_stream(
    config: &sa_paths::AppConfig,
    addr: &str,
) -> Result<Box<dyn sa_client::Stream>> {
    let key = crate::cli::daemon_key(config).ok_or_else(|| {
        format!("client.daemon_key must name the public key of the daemon at {addr}")
    })?;
    let key = sa_transport::from_hex(&key)
        .ok_or_else(|| "client.daemon_key is not a hex public key".to_owned())?;
    let identity_path = config.state_dir().join("identity.key");
    let identity = sa_transport::Identity::load_or_create(&identity_path)
        .map_err(|e| format!("cannot read device identity: {e}"))?;
    sa_client::connect_remote(addr, &identity, &key)
        .await
        .map_err(|e| format!("cannot reach daemon at {addr}: {e}"))
}

pub async fn connect() -> Result<Client> {
    connect_over(stream().await?).await
}

/// connects to the local daemon's unix socket, ignoring `client.remote`.
///
/// the terminal window always holds the local daemon as well as the remote one; using
/// `connect()` for the local half would connect to the remote daemon twice when `client.remote`
/// is set, subscribing every session twice and streaming each delta twice.
async fn connect_local() -> Result<Client> {
    let config = crate::cli::config()?;
    let path = crate::cli::socket_path(&config);
    let stream = sa_client::connect_raw(&path)
        .await
        .map_err(|e| format!("cannot reach daemon at {}: {e}", path.display()))?;
    connect_over(Box::new(stream)).await
}

/// handshakes a stream that is already connected. every connection says hello before it is
/// used, so a daemon from other code is refused at once rather than mid-turn.
async fn connect_over(stream: Box<dyn sa_client::Stream>) -> Result<Client> {
    let mut client = Client::from_stream(stream);
    client
        .handshake("sa")
        .await
        .map_err(|e| format!("handshake failed: {e}"))?;
    Ok(client)
}

/// the client for the daemon on the other host, when `client.remote` names one.
async fn remote_client(config: &sa_paths::AppConfig, addr: &str) -> Result<Client> {
    connect_over(remote_stream(config, addr).await?).await
}

// ---- rendering ----------------------------------------------------------

/// renders a session transcript for a terminal.
#[derive(Default)]
struct Renderer {
    show_reasoning: bool,
    /// whether a running tool has printed output live, so the finished result is not
    /// printed a second time on top of it.
    streamed: Cell<bool>,
    /// whether the streamed output stopped mid-line, so the next chunk is not indented
    /// back out to the margin.
    mid_line: Cell<bool>,
    /// the last error printed, so a turn that ended because of it does not say it twice.
    last_error: std::cell::RefCell<Option<String>>,
}

impl Renderer {
    fn event(&self, kind: &str, payload: &Value) {
        match kind {
            "llm.delta" => {
                if let Some(text) = payload.get("text").and_then(Value::as_str) {
                    print!("{text}");
                    std::io::stdout().flush().unwrap_or(());
                }
            }
            "llm.reasoning" => {
                if self.show_reasoning {
                    if let Some(text) = payload.get("text").and_then(Value::as_str) {
                        print!("\x1b[2m{text}\x1b[0m");
                        std::io::stdout().flush().unwrap_or(());
                    }
                }
            }
            "tool.requested" => {
                self.streamed.set(false);
                self.mid_line.set(false);
                Self::tool_requested(payload);
            }
            "tool.delta" => self.tool_delta(payload),
            "tool.completed" => self.tool_completed(payload),
            "tool.failed" => {
                let error = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                println!("\n  \x1b[31m✗ {error}\x1b[0m");
                self.last_error.replace(Some(error.to_owned()));
            }
            "turn.completed" => {
                println!();
                let usage = &payload["usage"];
                let prompt = usage
                    .get("prompt_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let completion = usage
                    .get("completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cached = usage
                    .get("cached_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                // the cached share is billed differently, so a total that hides it cannot
                // say what the turn cost.
                if cached > 0 {
                    println!("\x1b[2m[{prompt} in ({cached} cached) / {completion} out]\x1b[0m");
                } else {
                    println!("\x1b[2m[{prompt} in / {completion} out]\x1b[0m");
                }
            }
            "turn.interrupted" => {
                let cause = payload
                    .get("cause")
                    .and_then(Value::as_str)
                    .unwrap_or("interrupted");
                // the call that was open when the turn ended already reported this cause: one
                // interruption is one error, not two.
                let shown = self
                    .last_error
                    .borrow()
                    .as_ref()
                    .is_some_and(|error| error.contains(cause));
                if !shown {
                    println!("\n\x1b[31m[turn interrupted: {cause}]\x1b[0m");
                }
            }
            "checkpoint" => {
                if let Some(id) = payload.get("id").and_then(Value::as_str) {
                    let short = sa_tui::app::short_id(id);
                    println!("\n\x1b[2m⏱ checkpoint {short} · /rewind {short}\x1b[0m");
                } else if let Some(id) = payload.get("rewound_to").and_then(Value::as_str) {
                    let files = payload.get("files").and_then(Value::as_u64).unwrap_or(0);
                    println!(
                        "\n\x1b[2m⏮ rewound to {} · {files} files restored\x1b[0m",
                        sa_tui::app::short_id(id)
                    );
                }
            }
            "compaction.applied" => {
                println!("\x1b[2m[compacted: context summarised]\x1b[0m");
            }
            _ => {}
        }
    }

    fn tool_requested(payload: &Value) {
        let tool = payload
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("tool");
        println!(
            "\n  \x1b[36m→ {tool}\x1b[0m {}",
            summarise_args(&payload["args"])
        );
    }

    /// a running command's output, as it arrives, indented like the finished result.
    fn tool_delta(&self, payload: &Value) {
        let Some(text) = payload.get("text").and_then(Value::as_str) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.streamed.set(true);
        for line in text.split_inclusive('\n') {
            if !self.mid_line.replace(!line.ends_with('\n')) {
                print!("    ");
            }
            print!("{line}");
        }
        std::io::stdout().flush().unwrap_or(());
    }

    fn tool_completed(&self, payload: &Value) {
        let output = payload.get("output").and_then(Value::as_str).unwrap_or("");
        // output already printed as it arrived is not printed again: the preview would be
        // the head of what the operator has just watched scroll past.
        if self.streamed.replace(false) {
            if self.mid_line.replace(false) {
                println!();
            }
        } else {
            for line in preview(output) {
                println!("    {line}");
            }
        }
        if payload.get("truncated").and_then(Value::as_bool) == Some(true) {
            println!("    \x1b[2m[truncated by the daemon]\x1b[0m");
        }
    }
}

/// a one-line summary of tool arguments.
fn summarise_args(args: &Value) -> String {
    let pick = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_default()
    };
    for key in ["path", "command", "pattern"] {
        let value = pick(key);
        if !value.is_empty() {
            return truncate_chars(&value, 100);
        }
    }
    if let Some(content) = args.get("content").and_then(Value::as_str) {
        return format!("{} bytes", content.len());
    }
    String::new()
}

/// the readable window of a tool result.
fn preview(output: &str) -> Vec<String> {
    if output.trim().is_empty() {
        return vec!["(no output)".to_owned()];
    }
    let mut lines: Vec<String> = output
        .lines()
        .take(TOOL_PREVIEW_LINES)
        .map(|line| truncate_chars(line, TOOL_PREVIEW_CHARS))
        .collect();
    let total = output.lines().count();
    if total > TOOL_PREVIEW_LINES {
        lines.push(format!(
            "\x1b[2m… {total} lines, showing {TOOL_PREVIEW_LINES}\x1b[0m"
        ));
    }
    lines
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

// ---- session helpers ----------------------------------------------------

/// the project a session should use: the first on the daemon, else a default project is
/// added. the directory sa was launched from is irrelevant.
async fn project_cwd(client: &mut Client) -> Result<String> {
    let listed = client
        .call("project.list", json!({}))
        .await
        .map_err(|e| format!("project.list failed: {e}"))?;
    let projects = listed
        .get("projects")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(path) = projects
        .first()
        .and_then(|project| project.get("path").and_then(Value::as_str))
    {
        return Ok(path.to_owned());
    }
    let added = client
        .call(
            "project.add",
            json!({"group": "personal", "name": "default"}),
        )
        .await
        .map_err(|e| format!("project.add failed: {e}"))?;
    Ok(added
        .get("path")
        .and_then(Value::as_str)
        .map_or_else(String::new, str::to_owned))
}

async fn create_session(client: &mut Client) -> Result<String> {
    let cwd = project_cwd(client).await?;
    create_session_at(client, &cwd).await
}

async fn create_session_at(client: &mut Client, cwd: &str) -> Result<String> {
    let response = client
        .call("session.create", json!({"cwd": cwd}))
        .await
        .map_err(|e| format!("session.create failed: {e}"))?;
    response
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "session.create returned no id".to_owned())
}

/// the active session already rooted at `cwd`, so opening `sa` where a session is running
/// returns to it instead of starting a second one over the same files.
async fn session_for_cwd(client: &mut Client, cwd: &str) -> Result<Option<String>> {
    let want = std::path::Path::new(cwd);
    let response = client
        .call("session.list", json!({}))
        .await
        .map_err(|e| format!("session.list failed: {e}"))?;
    Ok(response
        .as_array()
        .and_then(|sessions| {
            sessions.iter().find(|session| {
                session["state"] == "active"
                    && session["cwd"]
                        .as_str()
                        .is_some_and(|cwd| std::path::Path::new(cwd) == want)
            })
        })
        .and_then(|session| session["id"].as_str())
        .map(str::to_owned))
}

/// what the operator asked to attach to, and how.
pub struct AttachRequest {
    /// the session to attach to, when one was named.
    pub session: Option<String>,
    /// start a fresh session rather than attaching to an existing one.
    pub new: bool,
    /// write plain lines to stdout instead of handing the terminal to the tui.
    pub line: bool,
}

/// the session attach lands on: the named one, a fresh one on `--new`, or the project's
/// active session, making one where none exists.
async fn attach_session(client: &mut Client, request: &AttachRequest) -> Result<String> {
    let target = project_cwd(client).await?;
    if request.new {
        return create_session_at(client, &target).await;
    }
    if let Some(id) = &request.session {
        return Ok(id.clone());
    }
    match session_for_cwd(client, &target).await? {
        Some(id) => Ok(id),
        None => create_session_at(client, &target).await,
    }
}

/// the events a history replay shows: everything except the live deltas, which a replay
/// has no stream to belong to.
fn history_events(events: &[Value]) -> impl Iterator<Item = &Value> {
    events.iter().filter(|event| {
        let kind = event["kind"].as_str().unwrap_or_default();
        kind != "llm.delta" && kind != "tool.delta"
    })
}

fn render_history(renderer: &Renderer, events: &[Value]) {
    for event in history_events(events) {
        renderer.event(
            event["kind"].as_str().unwrap_or_default(),
            &event["payload"],
        );
    }
}

// ---- context ------------------------------------------------------------

/// shows what context and skills would be injected for a project directory.
pub fn context(dir: Option<String>) -> Result<()> {
    let workspace = match dir {
        Some(dir) => std::path::PathBuf::from(dir),
        None => std::env::current_dir().map_err(|e| format!("cannot read cwd: {e}"))?,
    };
    print!("{}", render_context(&workspace));
    Ok(())
}

/// the report `sa context` prints, so a test can read what it would show.
fn render_context(workspace: &std::path::Path) -> String {
    render_context_roots(&sa_core::workspace::context_roots(workspace))
}

/// the same report against explicit context roots.
fn render_context_roots(roots: &[std::path::PathBuf]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    out.push_str("context roots, global then group then project:\n");
    for root in roots {
        writeln!(out, "  {}", root.display()).unwrap_or(());
    }

    let files = sa_core::workspace::context_files_in(roots);
    if files.is_empty() {
        out.push_str("\nno context files found\n");
    } else {
        out.push_str("\ncontext files, outermost scope first:\n");
        for file in &files {
            writeln!(
                out,
                "  {:<18} {} ({} bytes)",
                file.name,
                file.path.display(),
                file.body.len()
            )
            .unwrap_or(());
        }
    }

    let skills = sa_core::workspace::skills_in(roots);
    if !skills.is_empty() {
        out.push_str("\nskills:\n");
        for skill in &skills {
            writeln!(
                out,
                "  {:<18} {} — {}",
                skill.name,
                skill.path.display(),
                skill.summary
            )
            .unwrap_or(());
        }
    }
    out
}

// ---- sessions -----------------------------------------------------------

pub async fn sessions() -> Result<()> {
    let mut client = connect().await?;
    sessions_with(&mut client).await
}

/// as [`sessions`], over a client the caller already holds, so a test can drive it against
/// a scripted daemon instead of a real one.
pub async fn sessions_with(client: &mut Client) -> Result<()> {
    let response = client
        .call("session.list", json!({}))
        .await
        .map_err(|e| format!("session.list failed: {e}"))?;
    print!("{}", render_sessions(&response));
    Ok(())
}

/// the table `sa sessions` prints, so a test can read what it would show.
fn render_sessions(response: &Value) -> String {
    use std::fmt::Write as _;

    let Some(sessions) = response.as_array().filter(|rows| !rows.is_empty()) else {
        return "no sessions\n".to_owned();
    };
    let mut out = format!(
        "{:<38} {:<10} {:<8} {:<6} TITLE\n",
        "ID", "STATE", "EFFORT", "AGE"
    );
    for session in sessions {
        writeln!(
            out,
            "{:<38} {:<10} {:<8} {:<6} {}",
            session["id"].as_str().unwrap_or("-"),
            session["state"].as_str().unwrap_or("-"),
            session["effort"].as_str().unwrap_or("-"),
            age(session["updated_at"].as_i64().unwrap_or_default()),
            session["title"].as_str().unwrap_or("-"),
        )
        .unwrap_or(());
    }
    out
}

/// how long since the session last changed, in the shortest unit that reads as an age. a
/// session is resumed by recency, so the age is the part of the row that decides it.
#[expect(
    clippy::integer_division,
    reason = "splitting an age in seconds into minutes, hours and days; the divisors are constants"
)]
fn age(changed: i64) -> String {
    let seconds = sa_core::store::now_seconds().saturating_sub(changed).max(0);
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86_399 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

// ---- lsp ----------------------------------------------------------------

pub async fn lsp() -> Result<()> {
    let mut client = connect().await?;
    lsp_with(&mut client).await
}

/// as [`lsp`], over a client the caller already holds.
pub async fn lsp_with(client: &mut Client) -> Result<()> {
    let response = client
        .call("lsp.list", json!({}))
        .await
        .map_err(|e| format!("lsp.list failed: {e}"))?;
    print!("{}", render_lsp(&response, &sa_core::lsp::config_path()));
    Ok(())
}

/// the table `sa lsp` prints, so a test can read what it would show. the table it names is
/// the caller's, so a snapshot does not carry the operator's own path.
fn render_lsp(response: &Value, config: &std::path::Path) -> String {
    use std::fmt::Write as _;

    let Some(servers) = response["servers"]
        .as_array()
        .filter(|rows| !rows.is_empty())
    else {
        return "no language servers configured\n".to_owned();
    };
    let mut out = String::new();
    for server in servers {
        let name = server["name"].as_str().unwrap_or("-");
        let (ink, state) = match (
            server["installed"].as_bool().unwrap_or(false),
            server["running"].as_bool().unwrap_or(false),
        ) {
            (_, true) => ("\x1b[1;32m", "running"),
            (true, false) => ("\x1b[32m", "installed"),
            (false, false) => ("\x1b[31m", "missing"),
        };
        let version = server["version"]
            .as_str()
            .filter(|version| !version.is_empty())
            .map_or_else(String::new, |version| format!(" \x1b[2m({version})\x1b[0m"));
        writeln!(out, "{ink}{name:<28}\x1b[0m {state}{version}").unwrap_or(());
    }
    writeln!(
        out,
        "\nthe table is {}; an entry there is merged over the built-in servers.",
        config.display()
    )
    .unwrap_or(());
    let searched = response["search_path"]
        .as_array()
        .map(|paths| {
            paths
                .iter()
                .filter_map(|path| path.as_str())
                .collect::<Vec<_>>()
                .join(":")
        })
        .unwrap_or_default();
    writeln!(out, "searched: {searched}").unwrap_or(());
    out
}

// ---- mcp ----------------------------------------------------------------

pub async fn mcp() -> Result<()> {
    let mut client = connect().await?;
    mcp_with(&mut client).await
}

/// as [`mcp`], over a client the caller already holds.
pub async fn mcp_with(client: &mut Client) -> Result<()> {
    let response = client
        .call("mcp.list", json!({}))
        .await
        .map_err(|e| format!("mcp.list failed: {e}"))?;
    print!("{}", render_mcp(&response, &sa_core::mcp::config_path()));
    Ok(())
}

/// the listing `sa mcp` prints, so a test can read what it would show. the config file it
/// names is the caller's, so a snapshot does not carry the operator's own path.
fn render_mcp(response: &Value, config: &std::path::Path) -> String {
    use std::fmt::Write as _;

    let Some(servers) = response.as_array() else {
        return "no mcp servers configured\n".to_owned();
    };
    if servers.is_empty() {
        return format!("no mcp servers configured in {}\n", config.display());
    }
    let mut out = String::new();
    for server in servers {
        let name = server["name"].as_str().unwrap_or("-");
        let transport = server["transport"].as_str().unwrap_or("-");
        if let Some(error) = server["error"].as_str() {
            writeln!(out, "{name:<20} {transport:<6} unavailable: {error}").unwrap_or(());
        } else {
            let tools = server["tools"].as_array().map_or(0, Vec::len);
            writeln!(out, "{name:<20} {transport:<6} {tools} tools").unwrap_or(());
            for tool in server["tools"].as_array().into_iter().flatten() {
                if let Some(tool) = tool.as_str() {
                    writeln!(out, "    {tool}").unwrap_or(());
                }
            }
        }
    }
    out
}

// ---- run ----------------------------------------------------------------

pub async fn run_once(prompt: &str) -> Result<()> {
    let mut client = connect().await?;
    run_once_with(&mut client, prompt).await
}

/// as [`run_once`], over a client the caller already holds.
pub async fn run_once_with(client: &mut Client, prompt: &str) -> Result<()> {
    let session = create_session(client).await?;

    client
        .call(
            "events.subscribe",
            json!({"session_id": session, "from_seq": 0}),
        )
        .await
        .map_err(|e| format!("subscribe failed: {e}"))?;

    let started = client
        .call(
            "turn.start",
            json!({"session_id": session, "prompt": prompt, "detach": true}),
        )
        .await
        .map_err(|e| format!("turn.start failed: {e}"))?;
    let turn_id = started
        .get("turn_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let renderer = Renderer::default();
    loop {
        let frame = client
            .next_notification()
            .await
            .map_err(|e| format!("connection lost: {e}"))?;
        if frame.get("method").and_then(Value::as_str) != Some("event") {
            continue;
        }
        let Some(params) = frame.get("params") else {
            continue;
        };
        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        renderer.event(kind, params.get("payload").unwrap_or(&Value::Null));
        if kind == "turn.completed" || kind == "turn.interrupted" {
            let matches = params.pointer("/payload/turn_id").and_then(Value::as_str)
                == Some(turn_id.as_str());
            if matches || turn_id.is_empty() {
                println!();
                // a turn that did not reach its own end is a failure the exit status has to
                // carry: a script watching `sa run` sees nothing else.
                if kind == "turn.interrupted" {
                    let cause = params
                        .pointer("/payload/cause")
                        .and_then(Value::as_str)
                        .unwrap_or("interrupted");
                    return Err(format!("turn interrupted: {cause}"));
                }
                return Ok(());
            }
        }
    }
}

// ---- attach -------------------------------------------------------------

enum Incoming {
    Line(String),
    Frame(Value),
    Interrupt,
}

async fn start_turn(client: &mut Client, session_id: &str, prompt: &str) -> Result<()> {
    client
        .call(
            "turn.start",
            json!({"session_id": session_id, "prompt": prompt, "detach": false}),
        )
        .await
        .map_err(|e| format!("turn.start failed: {e}"))?;
    Ok(())
}

/// `/goal <text>` starts the loop and hands back the prompt that opens it; `status` and `stop`
/// report and close it. the daemon owns the loop, so a restart or a second client picks it up.
async fn goal_command(client: &mut Client, session_id: &str, arg: &str) -> Result<Option<String>> {
    let arg = arg.trim();
    if arg.is_empty() || arg == "status" {
        let status = client
            .call("goal.status", json!({"session_id": session_id}))
            .await
            .map_err(|e| format!("goal.status failed: {e}"))?;
        println!("{}", describe_goal(&status));
        return Ok(None);
    }
    if arg == "stop" {
        let status = client
            .call("goal.stop", json!({"session_id": session_id}))
            .await
            .map_err(|e| format!("goal.stop failed: {e}"))?;
        let summary = status
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("stopped by you");
        println!("sa: goal loop stopped · {summary}");
        return Ok(None);
    }
    let status = client
        .call("goal.set", json!({"session_id": session_id, "text": arg}))
        .await
        .map_err(|e| format!("goal.set failed: {e}"))?;
    let max = status
        .get("max_iterations")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    println!("sa: goal set · stops after {max} nudges · /goal status · /goal stop");
    Ok(Some(arg.to_owned()))
}

fn describe_goal(status: &Value) -> String {
    if !status["active"].as_bool().unwrap_or(false) {
        return status["summary"].as_str().map_or_else(
            || "no active goal · /goal <text> to set one".to_owned(),
            |summary| format!("no active goal · last result: {summary}"),
        );
    }
    format!(
        "goal: {}\n  nudges: {} of {}",
        status["text"].as_str().unwrap_or_default(),
        status["iterations"].as_u64().unwrap_or_default(),
        status["max_iterations"].as_u64().unwrap_or_default()
    )
}

fn help() {
    println!(
        "\x1b[2m\
         turn\n  \
         /cancel — interrupt the turn that is running\n  \
         /exit — quit\n\
         \n\
         session\n  \
         /cost — tokens spent on this session\n  \
         /new — start a fresh session\n  \
         /sessions — list the sessions in this workspace\n\
         \n\
         goal\n  \
         /goal <text> — set a goal and let the loop work it\n  \
         /goal status | stop — show it, or stop it\n\
         \n\
         model\n  \
         /model <id> — switch the model for this session\n  \
         /reasoning [on|off] — show or hide reasoning output\n\
         \n\
         workspace\n  \
         /checkpoints — list this workspace's checkpoints, newest first\n  \
         /rewind <id> — restore the workspace to a checkpoint\n\
         \n\
         help\n  \
         /help — this list\n\
         ctrl-c cancels the running turn; at an idle prompt it exits.\x1b[0m"
    );
}

// the tui it hands off to holds an `Rc` editor clipboard, so this future is not `Send`.
// it is awaited by `main` directly and never spawned.

/// what a slash command asked the loop to do next.
enum Slash {
    /// done; carry on reading input.
    Handled,
    /// leave the session, or once the running turn has finished.
    Quit,
    /// start a turn with this prompt.
    Start(String),
}

/// every `/command`. it takes the loop's own state by reference, so a command can change the
/// session (`/new`) or the renderer (`/reasoning`) and answer with what the loop should do.
async fn slash_command(
    client: &mut Client,
    session_id: &mut String,
    renderer: &mut Renderer,
    command: &str,
) -> Result<Slash> {
    match command
        .split_once(' ')
        .map_or((command, ""), |(a, b)| (a, b.trim()))
    {
        ("exit" | "quit" | "q", _) => return Ok(Slash::Quit),
        ("goal", arg) => {
            if let Some(prompt) = goal_command(client, session_id.as_str(), arg).await? {
                return Ok(Slash::Start(prompt));
            }
        }
        ("help", _) => help(),
        ("new", _) => {
            *session_id = create_session(client).await?;
            client
                .call(
                    "events.subscribe",
                    json!({"session_id": session_id.as_str(), "from_seq": 0}),
                )
                .await
                .map_err(|e| format!("subscribe failed: {e}"))?;
            println!("sa: new session {}", session_id.as_str());
        }
        // the same connection, not a second one: the session is already held here.
        ("sessions", _) => sessions_with(client).await?,
        ("checkpoints", _) => {
            let list = client
                .call(
                    "checkpoint.list",
                    json!({"session_id": session_id.as_str()}),
                )
                .await
                .map_err(|e| format!("checkpoint.list failed: {e}"))?;
            let rows = list.as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                println!("no checkpoints in this workspace");
            }
            for row in rows {
                let id = row.get("id").and_then(Value::as_str).unwrap_or("?");
                let at = row.get("at").and_then(Value::as_u64).unwrap_or_default();
                println!(
                    "{} \u{b7} {}",
                    sa_tui::app::short_id(id),
                    sa_tui::app::when(at)
                );
            }
        }
        ("rewind", id) if !id.is_empty() => {
            let done = client
                .call(
                    "checkpoint.rewind",
                    json!({"session_id": session_id.as_str(), "id": id}),
                )
                .await
                .map_err(|e| format!("checkpoint.rewind failed: {e}"))?;
            let files = done.get("files").and_then(Value::as_u64).unwrap_or(0);
            println!(
                "rewound to {} \u{b7} {files} files restored",
                sa_tui::app::short_id(id)
            );
        }
        ("rewind", _) => println!("usage: /rewind <checkpoint id>"),
        ("model", model) if !model.is_empty() => {
            client
                .call(
                    "model.select",
                    json!({"session_id": session_id.as_str(), "model": model}),
                )
                .await
                .map_err(|e| format!("model.select failed: {e}"))?;
            println!("sa: model set to {model}");
        }
        ("cancel", _) => {
            client
                .call("turn.cancel", json!({"session_id": session_id.as_str()}))
                .await
                .map_err(|e| format!("turn.cancel failed: {e}"))?;
        }
        ("cost", _) => {
            let usage = client
                .call("session.usage", json!({"session_id": session_id.as_str()}))
                .await
                .map_err(|e| format!("session.usage failed: {e}"))?;
            println!(
                "{} in ({} cached) / {} out",
                usage.get("prompt_tokens").cloned().unwrap_or(Value::Null),
                usage.get("cached_tokens").cloned().unwrap_or(Value::Null),
                usage
                    .get("completion_tokens")
                    .cloned()
                    .unwrap_or(Value::Null)
            );
        }
        ("reasoning", arg) => {
            renderer.show_reasoning = matches!(arg, "on" | "true" | "1");
            println!(
                "sa: reasoning {}",
                if renderer.show_reasoning { "on" } else { "off" }
            );
        }
        (other, _) => println!("sa: unknown command /{other}, try /help"),
    }
    Ok(Slash::Handled)
}

/// hands the terminal to the tui. the window holds both daemons, so the remote one is
/// connected first when one is configured: a host that does not answer leaves the window
/// working locally and saying why.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn attach_screen(request: AttachRequest) -> Result<()> {
    let config = crate::cli::config()?;
    let local = connect_local().await?;
    let mut daemons = sa_tui::Daemons::local(local);
    if let Some(addr) = crate::cli::remote_addr(&config) {
        daemons = match remote_client(&config, &addr).await {
            Ok(client) => daemons.with_remote(client),
            Err(err) => daemons.with_remote_error(err),
        };
    }
    let landing = if request.new {
        sa_tui::Landing::New
    } else {
        sa_tui::Landing::Existing(request.session)
    };
    sa_tui::run(&mut daemons, landing).await
}

// the tui editor holds an `Rc` clipboard, so awaiting it makes this future non-send. it is
// awaited from `main` on the current task and never spawned, so that costs nothing.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
pub async fn attach(request: AttachRequest) -> Result<()> {
    // a terminal gets the whole window: every session is a tab in it, so there is nothing
    // to choose here beyond which tab to land on.
    if !request.line && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        return attach_screen(request).await;
    }

    let mut client = connect().await?;

    // a pipe gets plain lines for one session, which is also what the tests drive.
    let mut session_id = attach_session(&mut client, &request).await?;

    let attached = client
        .call(
            "session.attach",
            json!({"session_id": session_id, "from_seq": 0}),
        )
        .await
        .map_err(|e| format!("attach failed: {e}"))?;

    let mut renderer = Renderer::default();
    if let Some(events) = attached.get("events").and_then(Value::as_array) {
        render_history(&renderer, events);
    }

    client
        .call(
            "events.subscribe",
            json!({"session_id": session_id, "from_seq": 0}),
        )
        .await
        .map_err(|e| format!("subscribe failed: {e}"))?;

    println!(
        "sa: attached to {session_id}. /help for commands, ctrl-c to interrupt, /exit to leave."
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(64);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(text) => {
                    if tx.blocking_send(text).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });

    let mut turn_running = false;
    let mut quit_after_turn = false;

    loop {
        let incoming = tokio::select! {
            line = rx.recv() => match line {
                Some(line) => Incoming::Line(line),
                None => break,
            },
            frame = client.next_notification() => Incoming::Frame(
                frame.map_err(|e| format!("connection lost: {e}"))?,
            ),
            _ = tokio::signal::ctrl_c() => Incoming::Interrupt,
        };

        match incoming {
            Incoming::Interrupt => {
                if turn_running {
                    client
                        .call("turn.cancel", json!({"session_id": session_id}))
                        .await
                        .map_err(|e| format!("turn.cancel failed: {e}"))?;
                    println!("\n\x1b[2m[cancelling]\x1b[0m");
                } else {
                    break;
                }
            }
            Incoming::Line(line) => {
                let text = line.trim();
                if text.is_empty() {
                    continue;
                }
                if let Some(command) = text.strip_prefix('/') {
                    match slash_command(&mut client, &mut session_id, &mut renderer, command)
                        .await?
                    {
                        Slash::Handled => {}
                        Slash::Quit => {
                            if turn_running {
                                quit_after_turn = true;
                            } else {
                                break;
                            }
                        }
                        Slash::Start(prompt) => {
                            start_turn(&mut client, &session_id, &prompt).await?;
                            turn_running = true;
                        }
                    }
                    continue;
                }
                if turn_running {
                    // a prompt sent while a turn runs redirects it rather than being
                    // refused: the operator is not made to wait.
                    client
                        .call(
                            "turn.steer",
                            json!({"session_id": session_id, "prompt": text}),
                        )
                        .await
                        .map_err(|e| format!("turn.steer failed: {e}"))?;
                    println!("\x1b[2m[steering the running turn]\x1b[0m");
                    continue;
                }
                start_turn(&mut client, &session_id, text).await?;
                turn_running = true;
            }
            Incoming::Frame(frame) => {
                let method = frame
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match method {
                    "event" => {
                        let Some(params) = frame.get("params") else {
                            continue;
                        };
                        let kind = params
                            .get("kind")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        renderer.event(kind, params.get("payload").unwrap_or(&Value::Null));
                        // a turn the daemon started by itself, as a goal nudge does, is
                        // still a turn: typing during it steers rather than queueing.
                        if kind == "turn.started" {
                            turn_running = true;
                        }
                        if kind == "turn.completed" || kind == "turn.interrupted" {
                            turn_running = false;
                            if quit_after_turn {
                                break;
                            }
                        }
                    }
                    "evicted" => {
                        println!("\n[evicted: another client took this session]");
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    /// a scripted daemon on the far end of a socketpair, so the client half of a command
    /// can be exercised without a real daemon.
    fn daemon(
        replies: Vec<(&'static str, Value)>,
    ) -> (Client, tokio::task::JoinHandle<Vec<Value>>) {
        daemon_notifying(replies, Vec::new())
    }

    /// as [`daemon`], but also pushes a notification after answering the named method.
    fn daemon_notifying(
        replies: Vec<(&'static str, Value)>,
        notify: Vec<(&'static str, Value)>,
    ) -> (Client, tokio::task::JoinHandle<Vec<Value>>) {
        let (ours, theirs) = UnixStream::pair().expect("socketpair");
        let handle = tokio::spawn(async move {
            let (read, mut write) = theirs.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut seen = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    break;
                };
                seen.push(request.clone());
                let method = request
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let result = replies
                    .iter()
                    .find(|(name, _)| *name == method)
                    .map_or_else(|| json!({}), |(_, value)| value.clone());
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": request.get("id").cloned().unwrap_or(Value::Null),
                    "result": result
                });
                if write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
                // some methods end a turn, so the client is waiting for this.
                if let Some((_, params)) = notify.iter().find(|(name, _)| *name == method) {
                    let pushed = json!({"jsonrpc": "2.0", "method": "event", "params": params});
                    if write
                        .write_all(format!("{pushed}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
            seen
        });
        (Client::from_stream(ours), handle)
    }

    #[test]
    fn tool_arguments_summarise_to_their_most_useful_field() {
        assert_eq!(
            summarise_args(&json!({"path": "src/main.rs"})),
            "src/main.rs"
        );
        assert_eq!(summarise_args(&json!({"command": "ls -la"})), "ls -la");
        assert_eq!(summarise_args(&json!({"pattern": "fn main"})), "fn main");
        assert_eq!(
            summarise_args(&json!({"content": "abcdef"})),
            "6 bytes",
            "a write reports its size"
        );
        assert_eq!(summarise_args(&json!({})), "");
    }

    #[test]
    fn long_values_are_cut_with_a_marker() {
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("abcdefghij", 5), "abcde\u{2026}");
    }

    #[test]
    fn a_tool_result_preview_is_bounded_and_says_how_much_it_hid() {
        let many = (0..20)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let shown = preview(&many);
        assert_eq!(shown.len(), TOOL_PREVIEW_LINES + 1);
        assert!(shown.last().expect("tail").contains("20 lines"));

        assert_eq!(preview(""), vec!["(no output)".to_owned()]);
        assert_eq!(preview("one line"), vec!["one line".to_owned()]);
    }

    #[test]
    fn the_renderer_takes_every_event_kind() {
        let renderer = Renderer::default();
        // every kind must render without panicking, including one it does not know.
        for kind in [
            "compaction.applied",
            "llm.completed",
            "llm.delta",
            "llm.reasoning",
            "not.a.kind",
            "tool.completed",
            "tool.delta",
            "tool.failed",
            "tool.requested",
            "turn.completed",
            "turn.interrupted",
        ] {
            renderer.event(
                kind,
                &json!({
                    "text": "x",
                    "call_id": "c1",
                    "tool": "shell",
                    "args": {"command": "ls"},
                    "output": "out",
                    "cause": "cause",
                    "usage": {"prompt_tokens": 1, "completion_tokens": 2},
                }),
            );
        }
        // a completed tool clears the live-stream flag it was set by, whatever ended it.
        assert!(!renderer.streamed.get());
        assert!(!renderer.mid_line.get());
    }

    #[test]
    fn a_streamed_result_is_not_printed_again_when_it_finishes() {
        let renderer = Renderer::default();
        renderer.event("tool.requested", &json!({"tool": "shell"}));
        renderer.event("tool.delta", &json!({"text": "building\n"}));
        assert!(renderer.streamed.get(), "the chunk is live, not held back");

        renderer.event("tool.completed", &json!({"output": "building\n"}));
        assert!(
            !renderer.streamed.get(),
            "the finished result is not printed over what already scrolled past"
        );

        // a tool that says nothing until it ends still prints its preview.
        renderer.event("tool.requested", &json!({"tool": "read"}));
        renderer.event("tool.completed", &json!({"output": "body"}));
        assert!(!renderer.streamed.get());
    }

    #[test]
    fn history_replay_skips_the_live_deltas() {
        let events = vec![
            json!({"kind": "llm.delta", "payload": {"text": "streamed"}}),
            json!({"kind": "tool.delta", "payload": {"text": "streamed"}}),
            json!({"kind": "turn.completed", "payload": {"usage": {}}}),
        ];
        let kinds: Vec<&str> = history_events(&events)
            .filter_map(|event| event["kind"].as_str())
            .collect();
        assert_eq!(
            kinds,
            vec!["turn.completed"],
            "a replay must not print the live deltas again"
        );
    }

    #[tokio::test]
    async fn the_session_for_this_directory_is_found_by_its_cwd() {
        let here = std::env::current_dir().expect("cwd");
        let here = std::fs::canonicalize(&here).unwrap_or(here);
        let elsewhere = "/somewhere/else";
        let list = json!([
            {"id": "other", "state": "active", "cwd": elsewhere},
            {"id": "mine", "state": "active", "cwd": here.display().to_string()},
            {"id": "deleted", "state": "deleted", "cwd": here.display().to_string()},
        ]);
        let (mut client, _server) = daemon(vec![("session.list", list)]);

        assert_eq!(
            session_for_cwd(&mut client, &here.display().to_string())
                .await
                .expect("list"),
            Some("mine".to_owned()),
            "the live session rooted here, not another directory's"
        );
    }

    #[tokio::test]
    async fn creating_a_session_reports_the_id_or_the_failure() {
        let (mut client, _server) = daemon(vec![("session.create", json!({"session_id": "abc"}))]);
        assert_eq!(create_session(&mut client).await, Ok("abc".to_owned()));

        let (mut client, _server) = daemon(vec![("session.create", json!({}))]);
        assert!(create_session(&mut client).await.is_err());
    }

    #[test]
    fn the_context_command_reads_a_directory_without_a_daemon() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("AGENTS.md"), "be brief").expect("write");
        std::fs::create_dir_all(dir.path().join("skills/demo")).expect("dirs");
        std::fs::write(
            dir.path().join("skills/demo/SKILL.md"),
            "---\nname: demo\n---\nbody",
        )
        .expect("write");

        // the report is compared whole: what `sa context` prints for this project is the
        // thing an operator reads. the sa dir is rooted at the temporary directory so the
        // report is the same on every machine.
        let app = dir.path().join("app");
        std::fs::create_dir_all(app.join("projects/work/demo")).expect("dirs");
        std::fs::create_dir_all(app.join("context/work/demo")).expect("dirs");
        std::fs::write(app.join("context/AGENTS.md"), "be brief").expect("write");
        std::fs::create_dir_all(app.join("context/skills/demo")).expect("dirs");
        std::fs::write(
            app.join("context/skills/demo/SKILL.md"),
            "---\nname: demo\n---\nbody",
        )
        .expect("write");
        let roots = sa_core::workspace::context_roots_in(
            &app.join("projects/work/demo"),
            &app.join("projects"),
            &app.join("context"),
        );
        let shown = render_context_roots(&roots);
        let redacted = shown.replace(dir.path().to_str().expect("utf8"), "[TMP]");
        insta::assert_snapshot!(redacted);
    }

    #[tokio::test]
    async fn listing_sessions_works_against_a_held_client() {
        let list = json!([{"id": "one", "state": "active", "title": "t"}]);
        let (mut client, _server) = daemon(vec![("session.list", list)]);
        sessions_with(&mut client).await.expect("sessions");

        let (mut client, _server) = daemon(vec![("session.list", json!([]))]);
        sessions_with(&mut client)
            .await
            .expect("an empty list is fine");
    }

    #[test]
    fn a_session_row_carries_its_id_state_and_title() {
        let shown = render_sessions(&json!([{
            "id": "7fd3a576",
            "state": "active",
            "effort": "high",
            "title": "work",
            "updated_at": sa_core::store::now_seconds(),
        }]));
        insta::assert_snapshot!(shown);
        let empty = render_sessions(&json!([]));
        insta::assert_snapshot!(empty);
    }

    #[tokio::test]
    async fn running_a_prompt_drives_the_turn_to_its_end() {
        let done = json!({
            "session_id": "s1",
            "kind": "turn.completed",
            "payload": {"turn_id": "t1", "usage": {"prompt_tokens": 1, "completion_tokens": 2}},
        });
        let (mut client, server) = daemon_notifying(
            vec![
                ("session.create", json!({"session_id": "s1"})),
                ("events.subscribe", json!({"subscription_id": 1})),
                ("turn.start", json!({"turn_id": "t1", "seq": 1})),
            ],
            vec![("turn.start", done)],
        );

        run_once_with(&mut client, "say hello").await.expect("run");

        drop(client);
        let seen = server.await.expect("server");
        let started = seen
            .iter()
            .find(|r| r["method"] == "turn.start")
            .expect("turn.start");
        assert_eq!(started.pointer("/params/prompt"), Some(&json!("say hello")));
        assert_eq!(
            started.pointer("/params/detach"),
            Some(&json!(true)),
            "a one-shot turn is detached"
        );
    }

    #[test]
    fn listing_language_servers_reports_their_state() {
        let shown = render_lsp(
            &json!({"servers": [
                {"name": "pyright", "installed": true, "running": true},
                {"name": "zls", "installed": false, "running": false},
            ], "search_path": ["/usr/bin"]}),
            std::path::Path::new("/etc/sa/lsp.json"),
        );
        insta::with_settings!({strip_ansi_escape_codes => true}, {
            insta::assert_snapshot!(shown);
        });
        // no servers is not an error.
        let empty = render_lsp(
            &json!({"servers": []}),
            std::path::Path::new("/etc/sa/lsp.json"),
        );
        insta::assert_snapshot!(empty);
    }

    #[test]
    fn listing_mcp_servers_reports_their_state_and_tools() {
        let shown = render_mcp(
            &json!([
                {"name": "filesystem", "transport": "stdio", "tools": ["mcp__filesystem__read_file"], "error": null},
                {"name": "broken", "transport": "http", "tools": [], "error": "connection refused"},
            ]),
            std::path::Path::new("/etc/sa/mcp.json"),
        );
        insta::assert_snapshot!(shown);
        // no servers is not an error.
        let empty = render_mcp(&json!([]), std::path::Path::new("/etc/sa/mcp.json"));
        insta::assert_snapshot!(empty);
    }
}
