//! the tui state machine, independent of any terminal so it can be tested.

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, ModifierKeyCode, MouseButton, MouseEvent,
    MouseEventKind,
};
use gix_hash::Kind as HashKind;
use gix_ref::file::ReferenceExt as _;
use gix_ref::Target;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

/// the keyboard flags the terminal says it has enabled. `-1` means it never answered, `0`
/// means it ignored the request, and anything with the disambiguate bit set means modified
/// keys are reported. this is the difference between a key we mishandle and a key the
/// terminal cannot send.
/// the trailing window the live rate is measured over, so it tracks current speed.
const RATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);
const FLASH_DURATION: std::time::Duration = std::time::Duration::from_millis(2400);
const FLASH_PHASE: std::time::Duration = std::time::Duration::from_millis(400);

/// whether an event arrived from the daemon's stream or came back from a replay.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    /// an event that arrived live, so its timing counts as generation.
    Live,
    /// an event replayed from the log; its timing does not count.
    Replay,
}

impl Source {
    const fn is_live(self) -> bool {
        matches!(self, Self::Live)
    }
}

/// how a body section is rendered.
#[derive(Clone, Copy)]
struct BodyStyle {
    /// render the text as markdown; plain text is shown as it came.
    markdown: bool,
    /// slant the text.
    italic: bool,
}

impl BodyStyle {
    /// plain monospace text.
    const PLAIN: Self = Self {
        markdown: false,
        italic: false,
    };
    /// text rendered as markdown.
    const MARKDOWN: Self = Self {
        markdown: true,
        italic: false,
    };
    /// markdown rendered as an aside.
    const ITALIC: Self = Self {
        markdown: true,
        italic: true,
    };
}

/// whether a tool frame shows its whole output or only the preview.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Expansion {
    /// the whole output.
    Expanded,
    /// the preview, with a hint to expand.
    Collapsed,
}

/// what a path completion may return.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CompletionKind {
    /// files and directories.
    Any,
    /// directories only, for the arguments that can only name a directory.
    Directories,
}

/// the context a session was given, as one tree rooted at the project it applies to.
///
/// the tree names the project as `<host>:<group>/<project>` and groups its files by the
/// scope that supplied them (`global`, `group`, `project`). no filesystem paths are shown:
/// the operator cares which project loaded a file, not where the daemon stores it.
#[must_use]
pub fn context_summary(host: &str, cwd: &str, groups: &[Value]) -> String {
    let project = project_label(cwd);
    let label = if project.is_empty() {
        host.to_owned()
    } else {
        format!("{host}:{project}")
    };
    if groups.is_empty() {
        return format!("context: nothing loaded for {label}");
    }
    let (group_name, project_name) = project
        .split_once('/')
        .map_or((project.as_str(), ""), |(group, name)| (group, name));
    let scope_of = |path: &str| -> Option<&'static str> {
        if path.is_empty() {
            return None;
        }
        if path.ends_with("/_global") {
            return Some("global");
        }
        if !project_name.is_empty() && path.ends_with(&format!("/{group_name}/{project_name}")) {
            return Some("project");
        }
        if !group_name.is_empty() && path.ends_with(&format!("/{group_name}")) {
            return Some("group");
        }
        None
    };

    let mut root = ContextNode {
        label,
        tokens: None,
        children: Vec::new(),
        fixed: false,
    };
    let mut total = 0_u64;
    for group in groups {
        let group_root = group["root"].as_str().unwrap_or_default();
        let group_scope = scope_of(group_root);
        let files: Vec<(&Value, String, u64)> = group["files"]
            .as_array()
            .map(|files| {
                files
                    .iter()
                    .filter_map(|file| {
                        let relative = file["relative"]
                            .as_str()
                            .or_else(|| file["path"].as_str())
                            .map(str::to_owned)?;
                        let tokens = file["tokens"].as_u64()?;
                        Some((file, relative, tokens))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut files = files;
        files.sort_by(|left, right| left.1.cmp(&right.1));
        for (file, relative, tokens) in files {
            total = total.saturating_add(tokens);
            let provider_scope = file["provider"].as_str().and_then(scope_of);
            let scope = provider_scope.or(group_scope);
            let mut path = scope_cursor(&mut root, scope);
            let mut parts: Vec<&str> = relative
                .split('/')
                .filter(|part| !part.is_empty())
                .collect();
            let Some(name) = parts.pop() else {
                continue;
            };
            for part in parts {
                let Some(node) = node_at(&mut root, &path) else {
                    break;
                };
                let children = &mut node.children;
                let index = children.iter().position(|node| node.label == part);
                let index = index.unwrap_or_else(|| {
                    children.push(ContextNode {
                        label: part.to_owned(),
                        tokens: None,
                        children: Vec::new(),
                        fixed: false,
                    });
                    children.len().saturating_sub(1)
                });
                path.push(index);
            }
            if let Some(node) = node_at(&mut root, &path) {
                node.children.push(ContextNode {
                    label: name.to_owned(),
                    tokens: Some(tokens),
                    children: Vec::new(),
                    fixed: false,
                });
            }
        }
    }

    let mut lines = vec![
        format!("Files loaded into context for {}:", root.label),
        String::new(),
    ];
    root.children = root.children.into_iter().map(collapse).collect();
    let drawn = context_tree(&root).with_glyphs(LISTING_GLYPHS).to_string();
    lines.extend(drawn.trim_end().split('\n').map(str::to_owned));
    lines.push(String::new());
    lines.push(format!(
        "Total context added: {} tokens",
        with_thousands(total)
    ));
    lines.join("\n")
}

/// the branch under the project root for one context scope, created on first use.
fn scope_cursor(root: &mut ContextNode, scope: Option<&str>) -> Vec<usize> {
    let Some(scope) = scope else {
        return Vec::new();
    };
    let children = &mut root.children;
    let index = children
        .iter()
        .position(|node| node.label == scope && node.tokens.is_none())
        .unwrap_or_else(|| {
            children.push(ContextNode {
                label: scope.to_owned(),
                tokens: None,
                children: Vec::new(),
                fixed: true,
            });
            children.len().saturating_sub(1)
        });
    vec![index]
}

/// one line of the context tree: a directory, or a file with what it costs.
struct ContextNode {
    label: String,
    tokens: Option<u64>,
    children: Vec<Self>,
    /// a node that stands for a real directory named by its full path, which must not be
    /// folded into the directory above it.
    fixed: bool,
}

/// walks to the entry a cursor points at, so the tree can be built without holding a
/// borrow across iterations.
fn node_at<'a>(root: &'a mut ContextNode, cursor: &[usize]) -> Option<&'a mut ContextNode> {
    let mut node = root;
    for &index in cursor {
        node = node.children.get_mut(index)?;
    }
    Some(node)
}

/// folds a directory that holds nothing but one other directory into a single line, so a
/// deep path is not stretched over a dozen levels with one entry on each.
fn collapse(node: ContextNode) -> ContextNode {
    let mut node = node;
    // a directory that holds one thing is that thing's path: `i-have-adhd/SKILL.md`
    // rather than a folder with a single line under it.
    while node.tokens.is_none()
        && node.children.len() == 1
        && node.children.first().is_some_and(|child| !child.fixed)
    {
        let only = node.children.remove(0);
        node.label = format!("{}/{}", node.label, only.label);
        if only.tokens.is_some() {
            node.tokens = only.tokens;
            node.children = Vec::new();
        } else {
            node.children = only.children;
        }
    }
    node.children = node.children.into_iter().map(collapse).collect();
    node
}

/// the listing's tree, as termtree draws it.
fn context_tree(node: &ContextNode) -> termtree::Tree<String> {
    let mut tree = termtree::Tree::new(node_label(node));
    for child in &node.children {
        tree.push(context_tree(child));
    }
    tree
}

/// the guides this listing uses: the same box-drawing tree it has always drawn.
const LISTING_GLYPHS: termtree::GlyphPalette = termtree::GlyphPalette {
    middle_item: "\u{251c}",
    last_item: "\u{2514}",
    item_indent: "\u{2500} ",
    middle_skip: "\u{2502}",
    last_skip: " ",
    skip_indent: "  ",
};

/// one entry: a folder, or a file with what it costs.
fn node_label(node: &ContextNode) -> String {
    let icon = if node.children.is_empty() && node.tokens.is_some() {
        FILE_ICON
    } else {
        '\u{f07b}'
    };
    let suffix = node
        .tokens
        .map_or_else(String::new, |tokens| format!(" ({tokens} tokens)"));
    format!("{icon} {}{suffix}", node.label)
}

/// the nerd font glyph every loaded file carries.
const FILE_ICON: char = '\u{f15c}';

/// a count with its thousands separated, which is how a large figure is read at a glance.
fn with_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && digits.len().saturating_sub(index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// the short form of a checkpoint id: enough to type unambiguously, short enough to read in
/// a transcript.
#[must_use]
pub fn short_id(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

/// how long ago a checkpoint was made, as a timeline shows it. relative rather than absolute:
/// the question a timeline answers is "how far back is this", not "what date was that".
#[must_use]
#[expect(
    clippy::integer_division,
    reason = "splitting an age in seconds into minutes, hours and days; the divisors are constants"
)]
pub fn when(at: u64) -> String {
    let now = crate::clock::now_seconds();
    let ago = now.saturating_sub(at);
    match ago {
        0..=59 => "just now".to_owned(),
        60..=3599 => format!("{}m ago", ago / 60),
        3600..=86_399 => format!("{}h ago", ago / 3600),
        _ => format!("{}d ago", ago / 86_400),
    }
}

/// every command the composer understands, grouped by what it acts on, with what it does.
pub const HELP_COMMANDS: &str = "\
turn
  /cancel — interrupt the turn that is running
  /exit — quit

session
  /new — open a tab
  /resume — reopen a session that was closed

goal
  /goal <text> — keep working toward a goal until goal_done
  /goal status — show the goal loop
  /goal stop — stop the goal loop

model
  /effort [level] — show or set the reasoning effort; tab completes the levels
  /model <name> — switch the model for this tab; tab completes the served models
  /providers — manage the rig providers and their configuration

workspace
  /checkpoints — list this project's checkpoints, newest first
  /handback [group/name] — sync the remote project back to local and unlock local
  /handover [group/name] — sync the local project to remote and lock local (ctrl+h toggles)
  /project [group/name] — switch project; bare opens the project picker
  /projects — list the projects on this daemon
  /rewind <id> — restore the project to a checkpoint

keys
  /keys — manage ssh and gpg keys for signing and pushing commits

servers
  /lsp — list the language servers, whether each is installed, and whether it is running
  /mcp — list the mcp servers and their tools

remote
  /term — open a terminal on the daemon's host; ctrl+d leaves it

help
  /help — this list";

/// a gap between text deltas longer than this is a stall, not generation: the clock stops
/// for it, so thinking and tool time never dilute the figure.
const STALL_GAP: std::time::Duration = std::time::Duration::from_secs(2);
/// the shortest span a rate is computed over, so a burst cannot divide by near-zero.
const MIN_SPAN: std::time::Duration = std::time::Duration::from_millis(500);
/// how long the scrollbar stays up after the last scroll. it is a hint, not furniture.
const SCROLLBAR_HOLD: std::time::Duration = std::time::Duration::from_millis(1200);
/// lines moved per page key.
const PAGE_STEP: u16 = 20;

/// the rows of a fetched page the transcript shows before `ctrl+x` opens the rest.
const PROSE_PREVIEW: usize = 12;

/// lines moved per wheel notch.
const WHEEL_STEP: i32 = 3;

/// primary text colour.
pub const INK: Color = Color::Rgb(0xc8, 0xd0, 0xdc);
/// secondary text colour.
pub const DIM: Color = Color::Rgb(0x6c, 0x76, 0x86);
/// faintest text colour, for chrome.
pub const FAINT: Color = Color::Rgb(0x44, 0x4c, 0x58);
/// accent colour for selected items.
pub const ACCENT: Color = Color::Rgb(0x8a, 0xc8, 0xff);
/// the colour of a good outcome.
pub const OK: Color = Color::Rgb(0x7f, 0xc7, 0x9a);
/// the colour of a failed outcome.
pub const BAD: Color = Color::Rgb(0xe8, 0x7c, 0x7c);

/// what the composer's edge says a running tool is doing, as a verb.
///
/// the operator's word for it rather than the tool's own name with a suffix stuck on the
/// end: `shell` is `running`, because a command is what they think it is, and `search` is
/// `grepping`.
#[must_use]
pub fn present_participle(tool: &str) -> String {
    let verb = match tool {
        "delete" => "deleting",
        "edit" => "editing",
        "goal_done" => "finishing",
        "list" => "listing",
        "lsp" => "checking",
        "move" => "moving",
        "read" => "reading",
        "search" => "grepping",
        "shell" => "running",
        "todo" => "planning",
        "web_fetch" => "fetching",
        "web_search" => "searching",
        "write" => "writing",
        // a server's tool is named for its server and its task: the task is the part
        // that says what is happening, and the generic -ing rule below handles it.
        other => {
            let name = other.rsplit_once("__").map_or(other, |(_, tool)| tool);
            // a snake_case name is not a word: only a plain one gets the silent-e rule,
            // and anything else just takes the suffix.
            let stem = if name.contains('_') {
                name
            } else {
                name.strip_suffix('e').unwrap_or(name)
            };
            return format!("{stem}ing");
        }
    };
    verb.to_owned()
}

/// which daemon a tab is attached to. both run this same program on different hosts, so
/// this is what decides where the tab's files are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Daemon {
    /// the daemon on this machine, reached over its unix socket.
    #[default]
    Local,
    /// the daemon on the other host, reached over tcp.
    Remote,
}

impl Daemon {
    /// the name the interface shows for it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }

    /// one cell for the tab strip, where there is no room for the name.
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Local => "L",
            Self::Remote => "R",
        }
    }

    /// the other one: where a swap moves the tab.
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::Local => Self::Remote,
            Self::Remote => Self::Local,
        }
    }
}

/// who a transcript entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Role {
    /// the operator's prompt.
    User,
    /// the model's reply.
    Assistant,
    /// a tool call, as the model asked for it.
    Tool,
    /// what a tool returned.
    ToolOutput,
    /// the model's reasoning trace.
    Thinking,
    /// a notice from the daemon, not the model.
    System,
    /// an error shown in the transcript.
    Error,
}

/// one line of the transcript, with what produced it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Entry {
    /// who it came from.
    pub role: Role,
    /// the text shown.
    pub text: String,
    /// for tool entries: which tool ran.
    pub tool: Option<String>,
    /// for tool output: the process exit code, when the tool ran a process.
    pub exit_code: Option<i32>,
    /// pictures sent with the prompt, drawn inside the message frame.
    pub images: Vec<Thumb>,
    /// the model that produced this message, when it came from one.
    pub model: Option<String>,
    /// the reasoning effort that produced it, when the turn set one.
    pub effort: Option<String>,
    /// for tool output: whether the operator has asked for every line. collapsed, only the
    /// tail is drawn, because the end of a command is what says how it went.
    pub expanded: bool,
    /// for tool entries: whether the call is still in flight. a command that runs for a
    /// minute looks finished without this.
    pub running: bool,
    /// when this step started. absent on an entry that was replayed or never ran, so a
    /// transcript read back from disk carries no invented durations.
    pub started: Option<std::time::Instant>,
    /// when this step ended. `None` while it is still going, so the clock keeps moving.
    pub finished: Option<std::time::Instant>,
    /// for a background job started by the interface (such as a git update), its daemon job
    /// id. such entries are not part of the conversation and are never settled by turn events.
    pub job: Option<String>,
}

impl Entry {
    fn new(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            text: text.into(),
            tool: None,
            exit_code: None,
            images: Vec::new(),
            model: None,
            effort: None,
            expanded: false,
            running: false,
            started: None,
            finished: None,
            job: None,
        }
    }

    /// how long this step took, or has been going for so far. fixed once the step ends, so
    /// the transcript keeps saying what it cost. `None` when the entry was never timed.
    #[must_use]
    pub fn elapsed(&self) -> Option<std::time::Duration> {
        let started = self.started?;
        let ended = self.finished.unwrap_or_else(crate::clock::now);
        Some(ended.saturating_duration_since(started))
    }

    /// whether the entry's clock is still moving.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.started.is_some() && self.finished.is_none()
    }

    /// fixes the clock at `now`. an entry already closed, or never timed, is left alone.
    pub const fn close(&mut self, now: std::time::Instant) {
        if self.is_open() {
            self.finished = Some(now);
        }
    }
}

/// what an endpoint reports about one model it serves.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ServedModel {
    /// the context window the endpoint reports, when it reports one.
    pub context_limit: Option<u64>,
    /// the reasoning effort levels the endpoint accepts.
    pub effort_levels: Vec<String>,
}

impl ServedModel {
    /// what an endpoint reports about the model it serves.
    #[must_use]
    pub const fn new(context_limit: Option<u64>, effort_levels: Vec<String>) -> Self {
        Self {
            context_limit,
            effort_levels,
        }
    }
}

/// a rendered transcript, reused until its content or width changes. rebuilding it on every
/// scroll keypress is what made scrolling crawl.
#[non_exhaustive]
pub struct Cache {
    /// matches [`Tab::content_rev`]: the render is reused while these agree.
    pub content_rev: u64,
    /// the pane width the lines were rendered at.
    pub width: u16,
    /// the rendered lines.
    pub lines: Vec<Line<'static>>,
}

/// what the status bar shows.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Status {
    /// the model this tab is pinned to.
    pub model: String,
    /// the reasoning effort this tab is pinned to.
    pub effort: String,
    /// estimated tokens in the model's view, and the window it has.
    pub context_tokens: u64,
    /// the model's context window, when known.
    pub context_limit: u64,
    /// whether a turn is running in this tab.
    pub turn_running: bool,
    /// input tokens billed in the session.
    pub prompt_tokens: u64,
    /// output tokens generated in the session.
    pub completion_tokens: u64,
}

/// one step of the plan the model recorded with the `todo` tool.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Todo {
    /// what the step is.
    pub content: String,
    /// `completed`, `in_progress` or `pending`.
    pub status: String,
}

impl Todo {
    /// whether the step is still to do, which is what makes the plan worth showing.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.status != "completed"
    }
}

/// a message waiting for the running turn.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Queued {
    /// which queue it is in.
    pub kind: QueuedKind,
    /// the message text.
    pub text: String,
}

/// which queue a message is in. the two are delivered at different points, so they are
/// shown under their own headings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueuedKind {
    /// delivered between model round-trips.
    Steering,
    /// delivered as the next turn.
    FollowUp,
}

impl QueuedKind {
    /// the name the daemon knows this queue by.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Steering => "steering",
            Self::FollowUp => "follow_up",
        }
    }

    /// the heading it is shown under.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Steering => "steering",
            Self::FollowUp => "after this turn",
        }
    }
}

/// one session's view state.
pub struct Tab {
    /// the session this tab is attached to.
    pub session: String,
    /// which daemon that session lives on, and so which host this tab's files are on.
    pub daemon: Daemon,
    /// the directory this tab works in. tools and context follow it.
    pub cwd: String,
    /// whether history has been replayed and the event stream subscribed. a tab that is not
    /// hydrated is deaf: it shows nothing and never learns that its turn finished.
    pub hydrated: bool,
    /// the branch and short commit of `cwd`, for the status bar. absent outside a repository.
    pub branch: Option<String>,
    /// the transcript entries, oldest first.
    pub transcript: Vec<Entry>,
    editor: edtui::EditorState,
    keys: edtui::EditorEventHandler,
    /// what the status bar shows for this tab.
    pub status: Status,
    /// a tool is executing right now. the model is not thinking, it is waiting for it.
    pub tool_running: bool,
    /// prompts this session has already sent, oldest first: what up and down walk.
    pub history: Vec<String>,
    /// where in that history the composer is browsing, if it is.
    pub history_at: Option<usize>,
    /// what was in the composer before browsing started, restored when browsing ends.
    history_draft: String,
    /// the plan the model last recorded with the `todo` tool, in its own order. it is not
    /// stored anywhere else: the model sends the whole list each time, so this is what the
    /// newest call said and a plan it cleared is empty again.
    pub todos: Vec<Todo>,
    /// whether the plan shows every step or only as many as the panel has room for. the
    /// same `ctrl+x` that opens a collapsed tool output opens it.
    pub todos_expanded: bool,
    /// messages the daemon is holding for the running turn, in delivery order.
    pub queued: Vec<Queued>,
    /// which queued message the operator is on, when the queue has focus.
    pub queue_focus: Option<usize>,
    /// images queued for the next prompt.
    pub attachments: Vec<Attachment>,
    /// the first line drawn, in the rendered transcript.
    pub scroll: u16,
    /// the furthest scroll the rendered transcript allows.
    pub max_scroll: u16,
    /// when the operator last scrolled. drives the scrollbar's appearance.
    pub scroll_touched: Option<std::time::Instant>,
    /// whether the view sticks to the bottom as new lines arrive.
    pub follow: bool,
    /// the current generation rate, in tokens per second.
    pub tok_per_sec: f32,
    /// whether the rate should flash: it changed within the last moment.
    pub flash_highlight: bool,
    samples: std::collections::VecDeque<(std::time::Instant, f32)>,
    /// text characters seen in this turn. reasoning and tool output are not counted.
    stream_tokens: f32,
    /// time actually spent streaming text, with every stall capped out of it.
    stream_elapsed: std::time::Duration,
    /// when the previous text delta arrived, so the next one can measure the gap.
    last_delta: Option<std::time::Instant>,
    /// whether text is arriving right now. false while thinking or while a tool runs.
    streaming: bool,
    flash: Option<(f32, std::time::Instant)>,
    frozen: Option<f32>,
    /// bumped on every visible change so the renderer can skip clean frames.
    pub revision: u64,
    /// bumped only when transcript entries change, so scrolling can reuse the render.
    pub content_rev: u64,
    /// the rendered transcript, kept between frames.
    pub cache: Option<Cache>,
}

impl Tab {
    /// a fresh tab on a session, pinned to a model.
    #[must_use]
    pub fn new(session: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            daemon: Daemon::Local,
            cwd: String::new(),
            hydrated: false,
            branch: None,
            transcript: Vec::new(),
            editor: {
                let mut editor = edtui::EditorState::default();
                editor.mode = edtui::EditorMode::Insert;
                editor
            },
            keys: {
                // emacs mode binds ctrl+u to undo; this composer kills to the line start,
                // which is what the rest of the terminal does.
                let mut handler = edtui::events::KeyEventHandler::emacs_mode();
                handler.insert(
                    edtui::events::KeyEventRegister::i(vec![edtui::events::KeyInput::ctrl('u')]),
                    edtui::actions::DeleteToFirstCharOfLine,
                );
                edtui::EditorEventHandler::new(handler)
            },
            status: Status {
                model: model.into(),
                ..Status::default()
            },
            tool_running: false,
            attachments: Vec::new(),
            scroll_touched: None,
            scroll: 0,
            history: Vec::new(),
            history_at: None,
            history_draft: String::new(),
            todos: Vec::new(),
            todos_expanded: false,
            queued: Vec::new(),
            queue_focus: None,
            max_scroll: 0,
            follow: true,
            tok_per_sec: 0.0,
            flash_highlight: false,
            samples: std::collections::VecDeque::new(),
            stream_tokens: 0.0,
            stream_elapsed: std::time::Duration::ZERO,
            last_delta: None,
            streaming: false,
            flash: None,
            frozen: None,
            revision: 1,
            content_rev: 1,
            cache: None,
        }
    }

    /// marks the tab as changed so the next frame redraws.
    pub const fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// appends a transcript entry with the given role.
    pub fn push(&mut self, role: Role, text: impl Into<String>) {
        self.push_entry(Entry::new(role, text));
    }

    /// appends an entry and invalidates the render cache.
    ///
    /// every path that changes the transcript goes through here: a push that skipped the
    /// cache would leave the pane showing stale lines until the next streamed delta, which
    /// is what made a running tool look like it had produced nothing.
    fn push_entry(&mut self, entry: Entry) {
        self.transcript.push(entry);
        if self.follow {
            self.scroll = self.max_scroll;
        }
        self.content_rev = self.content_rev.wrapping_add(1);
        self.cache = None;
        self.touch();
    }

    /// every line of every tool output, or only their tails. the plan opens with them:
    /// the panel caps a long plan, and this is the key that shows the rest of it.
    pub fn toggle_expand(&mut self) {
        let folded = self
            .transcript
            .iter()
            .any(|entry| entry.role == Role::ToolOutput && !entry.expanded);
        for entry in &mut self.transcript {
            if entry.role == Role::ToolOutput {
                entry.expanded = folded;
            }
        }
        self.todos_expanded = !self.todos_expanded;
        self.content_rev = self.content_rev.wrapping_add(1);
        self.cache = None;
        self.touch();
    }

    /// the composer's text: the editor's lines joined by newlines.
    #[must_use]
    pub fn input_text(&self) -> String {
        self.editor
            .lines
            .iter_row()
            .map(|row| row.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// whether closing this tab would throw away work: a conversation, tool output, or a
    /// prompt typed but not sent. notices the app wrote itself, and errors, do not count.
    #[must_use]
    pub fn has_content(&self) -> bool {
        !self.input_text().trim().is_empty()
            || self.transcript.iter().any(|entry| {
                entry.job.is_none()
                    && matches!(
                        entry.role,
                        Role::User
                            | Role::Assistant
                            | Role::Thinking
                            | Role::Tool
                            | Role::ToolOutput
                    )
            })
    }

    /// starts a background git update as a normal tool entry, timed while it runs.
    pub fn start_git_tool(
        &mut self,
        job_id: impl Into<String>,
        key: &str,
        now: std::time::Instant,
    ) {
        let mut entry = Entry::new(Role::Tool, key);
        entry.tool = Some("git".to_owned());
        entry.running = true;
        entry.started = Some(now);
        entry.job = Some(job_id.into());
        self.push_entry(entry);
    }

    /// finishes a background git update, freezing its timer and placing the result directly
    /// under the tool call so the frame pairs them.
    pub fn finish_git_tool(&mut self, job_id: &str, output: &str, now: std::time::Instant) {
        let Some(index) = self
            .transcript
            .iter()
            .rposition(|entry| entry.job.as_deref() == Some(job_id))
        else {
            return;
        };
        if let Some(entry) = self.transcript.get_mut(index) {
            entry.running = false;
            entry.close(now);
        }
        let Some(after) = index.checked_add(1) else {
            return;
        };
        let mut result = Entry::new(Role::ToolOutput, output);
        result.job = Some(job_id.to_owned());
        self.transcript.insert(after, result);
        if self.follow {
            self.scroll = self.max_scroll;
        }
        self.content_rev = self.content_rev.wrapping_add(1);
        self.cache = None;
        self.touch();
    }

    /// records a git update that could not even be started, with a zero-length timer.
    pub fn failed_git_tool(&mut self, key: &str, output: &str, now: std::time::Instant) {
        let job = format!("failed:{key}:{}", self.transcript.len());
        self.start_git_tool(job.clone(), key, now);
        self.finish_git_tool(&job, output, now);
    }

    /// appends pasted text to the composer at the end.
    pub fn insert_input(&mut self, text: &str) {
        if !text.is_empty() {
            let joined = format!("{}{text}", self.input_text());
            self.set_input(&joined);
        }
    }

    /// puts `text` in the composer with the cursor at the end.
    pub fn set_input(&mut self, text: &str) {
        self.editor = edtui::EditorState::new(edtui::Lines::from(text));
        self.editor.mode = edtui::EditorMode::Insert;
        // the cursor belongs where the next character would go: text put here is text the
        // operator is about to edit or send, not text to prepend to.
        self.cursor_to_end();
        self.touch();
    }

    /// takes the daemon's account of the queue as the view's own.
    fn apply_queue(&mut self, payload: &Value) {
        let mut queued = Vec::new();
        for (kind, key) in [
            (QueuedKind::Steering, "steering"),
            (QueuedKind::FollowUp, "follow_up"),
        ] {
            for text in payload[key].as_array().into_iter().flatten() {
                if let Some(text) = text.as_str() {
                    queued.push(Queued {
                        kind,
                        text: text.to_owned(),
                    });
                }
            }
        }
        self.queued = queued;
        // the selection follows the list: a message that left takes the focus with it.
        self.queue_focus = self
            .queue_focus
            .filter(|_| !self.queued.is_empty())
            .map(|index| index.min(self.queued.len().saturating_sub(1)));
    }

    /// where a flat queue index sits within its own queue.
    #[must_use]
    pub fn queue_position(&self, index: usize) -> Option<(QueuedKind, usize)> {
        let kind = self.queued.get(index)?.kind;
        let local = self
            .queued
            .iter()
            .take(index)
            .filter(|queued| queued.kind == kind)
            .count();
        Some((kind, local))
    }

    /// steps back one edit. the history is the editor's.
    fn undo(&mut self) {
        self.editor.undo();
        self.touch();
    }

    /// hands a key to the editor: insertion, deletion, movement and its own undo.
    fn edit(&mut self, key: KeyEvent) {
        self.keys.on_key_event(key, &mut self.editor);
        self.touch();
    }

    /// completes the path token at the cursor. returns true when the text changed, so
    /// tab keeps its other meanings when there is nothing to complete.
    fn complete_path(&mut self) -> bool {
        // a path on the other host is not a path here: completing it against this machine's
        // filesystem would offer files the tab cannot reach.
        if self.daemon != Daemon::Local {
            return false;
        }
        let text = self.input_text();
        let cursor = self.cursor_offset();
        let byte = text
            .char_indices()
            .nth(cursor)
            .map_or(text.len(), |(index, _)| index);
        let Some(before) = text.get(..byte) else {
            return false;
        };
        let start = before
            .char_indices()
            .rev()
            .find(|(_, character)| character.is_whitespace())
            .map_or(0, |(index, character)| {
                index.saturating_add(character.len_utf8())
            });
        let (Some(token), Some(head), Some(tail)) =
            (text.get(start..byte), text.get(..start), text.get(byte..))
        else {
            return false;
        };
        let Some(replacement) = complete_token(token, CompletionKind::Any) else {
            return false;
        };
        let new_text = format!("{head}{replacement}{tail}");
        let new_cursor = head
            .chars()
            .count()
            .saturating_add(replacement.chars().count());
        self.set_input(&new_text);
        self.cursor_to(new_cursor);
        true
    }

    /// inserts a line break at the cursor without sending, so a prompt can be composed over
    /// several lines.
    fn insert_newline(&mut self) -> Action {
        // the editor's own newline action, so its undo history stays coherent.
        self.edit(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        Action::None
    }

    /// the cursor as an offset in characters from the start of the text.
    fn cursor_offset(&self) -> usize {
        let (line, column) = (self.editor.cursor.row, self.editor.cursor.col);
        let text = self.input_text();
        let mut offset = 0_usize;
        for (index, row) in text.split('\n').enumerate() {
            if index == line {
                return offset.saturating_add(column.min(row.chars().count()));
            }
            offset = offset.saturating_add(row.chars().count()).saturating_add(1);
        }
        text.chars().count()
    }

    /// puts the cursor at an offset in characters from the start of the text.
    fn cursor_to(&mut self, offset: usize) {
        let text = self.input_text();
        let mut remaining = offset;
        for (index, row) in text.split('\n').enumerate() {
            let width = row.chars().count();
            if remaining <= width {
                self.editor.cursor = edtui::Index2::new(index, remaining);
                return;
            }
            remaining = remaining.saturating_sub(width.saturating_add(1));
        }
        self.cursor_to_end();
    }

    fn cursor_to_end(&mut self) {
        let text = self.input_text();
        let line = text.matches('\n').count();
        let column = text
            .rsplit('\n')
            .next()
            .map_or(0, |row| row.chars().count());
        self.editor.cursor = edtui::Index2::new(line, column);
    }

    /// the composer's text split into lines, with where the cursor sits among them.
    #[must_use]
    pub fn input_lines(&self) -> (Vec<String>, usize, usize) {
        let text = self.input_text();
        let cursor = self.cursor_offset();
        let mut lines: Vec<String> = vec![String::new()];
        let mut at: Option<(usize, usize)> = None;
        for (index, character) in text.chars().enumerate() {
            if index == cursor {
                let line = lines.len().saturating_sub(1);
                let column = lines.get(line).map_or(0, |text| text.chars().count());
                at = Some((line, column));
            }
            if character == '\n' {
                lines.push(String::new());
            } else if let Some(last) = lines.last_mut() {
                last.push(character);
            }
        }
        let (line, column) = at.unwrap_or_else(|| {
            let line = lines.len().saturating_sub(1);
            let column = lines.get(line).map_or(0, |text| text.chars().count());
            (line, column)
        });
        (lines, line, column)
    }

    /// the candidates that could complete the argument of `command` being typed. the
    /// candidates are the endpoint's, so they are passed in rather than looked up here.
    fn argument_suggestions(&self, command: &str, candidates: &[String]) -> Vec<String> {
        let text = self.input_text();
        if self.cursor_offset() != text.chars().count() {
            return Vec::new();
        }
        let Some(arg) = command_arg(&text, command) else {
            return Vec::new();
        };
        let mut matches: Vec<String> = candidates
            .iter()
            .filter(|candidate| candidate.starts_with(arg))
            .cloned()
            .collect();
        matches.truncate(SUGGESTION_LIMIT);
        matches
    }

    /// the effort levels that could complete the `/effort` argument being typed.
    #[must_use]
    pub fn effort_suggestions(&self, levels: &[String]) -> Vec<String> {
        self.argument_suggestions("/effort", levels)
    }

    /// the models that could complete the `/model` argument being typed.
    #[must_use]
    pub fn model_suggestions(&self, models: &[String]) -> Vec<String> {
        self.argument_suggestions("/model", models)
    }

    /// the projects that could complete the `/project` argument being typed.
    #[must_use]
    pub fn project_suggestions(&self, projects: &[String]) -> Vec<String> {
        self.argument_suggestions("/project", projects)
    }

    /// whether the composer is typing the argument of `/project`.
    #[must_use]
    pub fn is_project_command(&self) -> bool {
        command_arg(&self.input_text(), "/project").is_some()
    }

    /// whether the composer is typing the argument of `/effort`.
    #[must_use]
    pub fn is_effort_command(&self) -> bool {
        command_arg(&self.input_text(), "/effort").is_some()
    }

    /// whether the composer is typing the argument of `/model`.
    #[must_use]
    pub fn is_model_command(&self) -> bool {
        command_arg(&self.input_text(), "/model").is_some()
    }

    /// completes the argument of `command` to the only candidate it can mean, or to their
    /// shared prefix.
    fn complete_argument(&mut self, command: &str, candidates: &[String]) -> bool {
        let text = self.input_text();
        let Some(arg) = command_arg(&text, command) else {
            return false;
        };
        let matches: Vec<&String> = candidates
            .iter()
            .filter(|candidate| candidate.starts_with(arg))
            .collect();
        let Some(completion) = shared_completion(&matches) else {
            return false;
        };
        self.set_input(&format!("{command} {completion}"));
        self.cursor_to_end();
        true
    }

    /// completes `/effort` to the only level it can mean, or to their shared prefix.
    pub fn complete_effort(&mut self, levels: &[String]) -> bool {
        self.complete_argument("/effort", levels)
    }

    /// completes `/model` to the only model it can mean, or to their shared prefix.
    pub fn complete_model(&mut self, models: &[String]) -> bool {
        self.complete_argument("/model", models)
    }

    /// completes `/project` to the only project it can mean, or to their shared prefix.
    pub fn complete_project(&mut self, projects: &[String]) -> bool {
        self.complete_argument("/project", projects)
    }

    /// queues the text for after the running turn, as alt+enter does in pi.
    fn follow_up(&mut self) -> Action {
        let text = self.input_text().trim().to_owned();
        if text.is_empty() {
            return Action::None;
        }
        self.set_input("");
        self.follow = true;
        self.touch();
        Action::FollowUp(text)
    }

    /// the previous prompt, saving whatever is in the composer first so it can come back.
    fn history_previous(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let index = match self.history_at {
            None => {
                self.history_draft = self.input_text();
                self.history.len().saturating_sub(1)
            }
            Some(0) => 0,
            Some(index) => index.saturating_sub(1),
        };
        self.history_at = Some(index);
        if let Some(text) = self.history.get(index).cloned() {
            self.set_input(&text);
        }
    }

    /// the next prompt. past the newest one, the composer goes back to what was being typed
    /// before the operator started walking, which is where they left off.
    fn history_next(&mut self) {
        let Some(index) = self.history_at else {
            return;
        };
        let next = index.saturating_add(1);
        if next < self.history.len() {
            self.history_at = Some(next);
            if let Some(text) = self.history.get(next).cloned() {
                self.set_input(&text);
            }
            return;
        }
        self.history_at = None;
        let draft = std::mem::take(&mut self.history_draft);
        self.set_input(&draft);
    }

    fn submit(&mut self) -> Action {
        let text = self.input_text().trim().to_owned();
        if text.is_empty() {
            return Action::None;
        }
        self.set_input("");
        self.history_at = None;
        self.follow = true;
        self.touch();
        if text.starts_with('/') {
            Action::Command(text)
        } else {
            Action::Submit(text)
        }
    }

    /// a delta of text from the model, whether it is its reasoning or its answer. these are
    /// the only events that advance the count or the clock: silence, tools and replays are
    /// not generation.
    fn note_delta(&mut self, text: &str, now: std::time::Instant) {
        let tokens = sa_proto::tokens::estimate(text);
        if tokens <= 0.0 {
            return;
        }
        if let Some(last) = self.last_delta {
            // a stall between deltas is the model doing nothing: it is not counted.
            self.stream_elapsed = self
                .stream_elapsed
                .saturating_add(now.saturating_duration_since(last).min(STALL_GAP));
        }
        self.last_delta = Some(now);
        self.streaming = true;
        self.stream_tokens += tokens;
        // cumulative samples, so the window's rate is the difference across it. one sample
        // before the window is kept as the baseline, exactly as pi-open-tui does.
        self.samples.push_back((now, self.stream_tokens));
        while self.samples.len() > 2
            && self
                .samples
                .get(1)
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= RATE_WINDOW)
        {
            self.samples.pop_front();
        }
    }

    /// closes a streaming run, counting the trailing interval but capping it like any other
    /// gap so a burst followed by a pause does not read as an absurd rate.
    fn end_stream(&mut self, now: std::time::Instant) {
        if let Some(last) = self.last_delta.take() {
            self.stream_elapsed = self
                .stream_elapsed
                .saturating_add(now.saturating_duration_since(last).min(STALL_GAP));
        }
        self.streaming = false;
        // the live window restarts when text resumes, so a pause cannot dilute it.
        self.samples.clear();
    }

    fn finish_message(&mut self, now: std::time::Instant, reported_tokens: Option<u64>) {
        self.end_stream(now);
        let estimated = self.stream_tokens;
        let elapsed = self.stream_elapsed;
        self.samples.clear();
        self.streaming = false;
        self.stream_tokens = 0.0;
        self.stream_elapsed = std::time::Duration::ZERO;

        if estimated <= 0.0 || elapsed.is_zero() {
            self.flash = None;
            self.flash_highlight = false;
            self.tok_per_sec = 0.0;
            self.touch();
            return;
        }
        // the provider counts every token it emitted, reasoning included, and the clock
        // measures all of that time, so its figure is exact when it gives one.
        let tokens = reported_tokens.map_or(estimated, |tokens| tokens as f32);
        let average = tokens / elapsed.as_secs_f32().max(MIN_SPAN.as_secs_f32());
        self.flash = Some((average, now));
        self.tok_per_sec = average;
        self.flash_highlight = true;
        self.touch();
    }

    /// advances the animations to now.
    pub fn tick(&mut self) {
        self.tick_at(crate::clock::now());
    }

    /// records a scroll. the bar appears on the first one and the tick clears it.
    /// moves the transcript by whole lines, the way the wheel does.
    pub fn scroll_by(&mut self, lines: i32) {
        if lines < 0 {
            let step = u16::try_from(lines.unsigned_abs()).unwrap_or(u16::MAX);
            self.scroll = self.scroll.saturating_sub(step);
            self.follow = false;
        } else {
            let step = u16::try_from(lines).unwrap_or(u16::MAX);
            self.scroll = self.scroll.saturating_add(step).min(self.max_scroll);
            self.follow = self.scroll >= self.max_scroll;
        }
        self.scrolled();
    }

    fn scrolled(&mut self) {
        self.scroll_touched = Some(crate::clock::now());
        self.touch();
    }

    /// advances the animations and the flash to `now`.
    pub fn tick_at(&mut self, now: std::time::Instant) {
        // a step in flight says how long it has been going, and that figure lives in the
        // rendered transcript: rebuild it each tick, or the clock stops where the cache was
        // built and a step that is still working looks wedged after a minute.
        if self.transcript.iter().any(Entry::is_open) {
            self.content_rev = self.content_rev.wrapping_add(1);
        }
        // the bar is transient: drop it once the operator has stopped scrolling. this runs
        // before the early return below, or a busy tab would keep the bar up forever.
        if let Some(at) = self.scroll_touched {
            if now.duration_since(at) >= SCROLLBAR_HOLD {
                self.scroll_touched = None;
                self.touch();
            }
        }

        let before = (self.tok_per_sec * 10.0) as i64;
        let lit_before = self.flash_highlight;

        if let Some((rate, started)) = self.flash {
            let elapsed = now.duration_since(started);
            if elapsed >= FLASH_DURATION {
                self.flash = None;
                self.flash_highlight = false;
                self.frozen = Some(rate);
                self.tok_per_sec = rate;
            } else {
                self.tok_per_sec = rate;
                let period = FLASH_PHASE.as_millis().max(1);
                let phase = elapsed
                    .as_millis()
                    .checked_div(period)
                    .unwrap_or(0)
                    .checked_rem(2)
                    .unwrap_or(0);
                self.flash_highlight = phase == 0;
            }
        } else {
            self.flash_highlight = false;
            if !self.streaming {
                // between messages: a tool or a quiet moment is not generation, so the last
                // measured rate stands rather than decaying to zero.
                if self.tok_per_sec <= 0.0 {
                    self.tok_per_sec = self.frozen.unwrap_or(0.0);
                }
                return;
            }
            let (Some(&(last_at, last_tokens)), Some(&(first_at, first_tokens))) =
                (self.samples.back(), self.samples.front())
            else {
                self.tok_per_sec = self.frozen.unwrap_or(0.0);
                return;
            };
            if self.samples.len() < 2 {
                self.tok_per_sec = self.frozen.unwrap_or(0.0);
                return;
            }
            if now.saturating_duration_since(last_at) >= RATE_WINDOW {
                // nothing has arrived for a whole window: the rate is zero, not a stale
                // figure that keeps flattering the meter.
                self.tok_per_sec = 0.0;
            } else {
                let span = now
                    .saturating_duration_since(first_at)
                    .as_secs_f32()
                    .max(MIN_SPAN.as_secs_f32())
                    .min(RATE_WINDOW.as_secs_f32());
                let rate = (last_tokens - first_tokens) / span;
                self.tok_per_sec = rate;
            }
        }

        // only dirty the frame when the displayed figure actually changes.
        if (self.tok_per_sec * 10.0) as i64 != before || self.flash_highlight != lit_before {
            self.touch();
        }
    }

    /// takes the tab's directory, model, effort and title from the daemon's session row.
    /// every tab is filled from its row, so none can stand in the strip without a directory.
    pub fn apply_session_row(&mut self, row: &Value) {
        let cwd = row["cwd"].as_str().unwrap_or_default();
        if cwd != self.cwd {
            self.cwd = cwd.to_owned();
            // the branch is read from this machine's git: a directory on the other host is
            // not a directory here, and a branch guessed from it would be a lie.
            self.branch = (self.daemon == Daemon::Local)
                .then(|| git_head(&self.cwd))
                .flatten();
        }
        self.status.effort = row["effort"].as_str().unwrap_or_default().to_owned();
        if let Some(model) = row["model"].as_str().filter(|model| !model.is_empty()) {
            self.status.model = model.to_owned();
        }
        self.touch();
    }

    /// a live event from the daemon.
    pub fn on_event(&mut self, kind: &str, payload: &Value) {
        self.apply_event(kind, payload, crate::clock::now(), Source::Live);
    }

    /// a replayed event, on the way back from disk. it rebuilds the transcript and the
    /// status, but never touches the rate: a replay is not generation, and timing one
    /// produces the nonsense four-figure rates that made the bar untrustworthy.
    pub fn on_replay(&mut self, kind: &str, payload: &Value) {
        self.apply_event(kind, payload, crate::clock::now(), Source::Replay);
    }

    /// applies one live event, stamped as arriving at `now`.
    pub fn on_event_at(&mut self, kind: &str, payload: &Value, now: std::time::Instant) {
        self.apply_event(kind, payload, now, Source::Live);
    }

    fn apply_event(
        &mut self,
        kind: &str,
        payload: &Value,
        now: std::time::Instant,
        source: Source,
    ) {
        match kind {
            "checkpoint" => {
                // the transcript is the timeline: a checkpoint is drawn where the turn made
                // it, and a rewind where it was asked for.
                if let Some(id) = payload.get("id").and_then(Value::as_str) {
                    self.push(
                        Role::System,
                        format!("⏱ checkpoint {} · /rewind {}", short_id(id), short_id(id)),
                    );
                } else if let Some(id) = payload.get("rewound_to").and_then(Value::as_str) {
                    let files = payload.get("files").and_then(Value::as_u64).unwrap_or(0);
                    self.push(
                        Role::System,
                        format!("⏮ rewound to {} · {files} files restored", short_id(id)),
                    );
                }
            }
            "compaction.applied" => self.push(Role::System, "context compacted"),
            "context.loaded" => {
                let cwd = payload["cwd"].as_str().unwrap_or_default();
                let groups = payload["groups"].as_array().cloned().unwrap_or_default();
                self.push(
                    Role::System,
                    context_summary(self.daemon.name(), cwd, &groups),
                );
            }
            "llm.completed" => {
                if source.is_live() {
                    self.end_stream(now);
                }
                self.close_last(now);
            }
            "llm.delta" => {
                let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
                if source.is_live() {
                    self.note_delta(text, now);
                }
                self.append_stream_as(Role::Assistant, text, now, source);
            }
            "llm.reasoning" => {
                let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
                // thinking is the model producing tokens, so it counts. only silence is
                // excluded, and the gap logic already handles that.
                if source.is_live() {
                    self.note_delta(text, now);
                }
                self.append_stream_as(Role::Thinking, text, now, source);
            }
            "session.cwd" => {
                if let Some(cwd) = payload.get("cwd").and_then(Value::as_str) {
                    self.cwd = cwd.to_owned();
                    self.touch();
                }
            }
            "tool.completed" => {
                let output = payload.get("output").and_then(Value::as_str).unwrap_or("");
                let exit_code = payload
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .and_then(|c| i32::try_from(c).ok());
                self.tool_running = false;
                self.settle_tool(now);
                self.finish_tool_output(output, exit_code);
            }
            "tool.delta" => {
                // the command is still running: this is what it has said so far.
                let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() {
                    self.tool_running = true;
                    self.append_stream_as(Role::ToolOutput, text, now, source);
                }
            }
            "tool.failed" => {
                self.tool_running = false;
                self.settle_tool(now);
                let error = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("failed");
                self.push(Role::Error, error.to_owned());
            }
            "tool.requested" => {
                if source.is_live() {
                    self.end_stream(now);
                }
                let tool = payload
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                // the plan is state, not history: the newest list replaces the last, so a
                // cleared plan is empty again rather than a list that never goes away.
                if tool == "todo" {
                    self.apply_todos(&payload["args"]);
                }
                let args = summarise(&payload["args"]);
                let mut entry = Entry::new(Role::Tool, args);
                entry.tool = Some(tool.to_owned());
                entry.running = true;
                // a replayed call is not running now: timing it would invent a duration.
                if source.is_live() {
                    entry.started = Some(now);
                }
                self.close_last(now);
                self.tool_running = true;
                self.push_entry(entry);
            }
            "turn.completed" => {
                self.status.turn_running = false;
                self.tool_running = false;
                self.settle_tool(now);
                let reported = payload
                    .pointer("/usage/completion_tokens")
                    .and_then(Value::as_u64);
                if source.is_live() {
                    self.finish_message(now, reported);
                }
                self.note_truncation(payload);
                self.status.prompt_tokens = self.status.prompt_tokens.saturating_add(
                    payload
                        .pointer("/usage/prompt_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
                self.status.completion_tokens = self.status.completion_tokens.saturating_add(
                    payload
                        .pointer("/usage/completion_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
                if let Some(context) = payload.get("context") {
                    self.status.context_tokens = context
                        .get("tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(self.status.context_tokens);
                    // a null limit means the endpoint never said: clear it rather than
                    // keeping a figure from another model.
                    self.status.context_limit =
                        context.get("limit").and_then(Value::as_u64).unwrap_or(0);
                }
                self.touch();
            }
            "turn.context" => {
                if let Some(tokens) = payload["tokens"].as_u64() {
                    self.status.context_tokens = tokens;
                    self.touch();
                }
            }
            "turn.interrupted" => {
                self.status.turn_running = false;
                self.tool_running = false;
                self.settle_tool(now);
                if source.is_live() {
                    self.finish_message(now, None);
                }
                let cause = payload.get("cause").and_then(Value::as_str).unwrap_or("");
                // the call that was open when the turn ended already reported the same
                // cause: one interruption is one error, not two.
                let shown = self.transcript.last().is_some_and(|entry| {
                    entry.role == Role::Error && !cause.is_empty() && entry.text.contains(cause)
                });
                if !shown {
                    self.push(Role::Error, format!("interrupted: {cause}"));
                }
            }
            "turn.queued" => {
                self.apply_queue(payload);
                self.touch();
            }
            "turn.started" => {
                let prompt = payload.get("prompt").and_then(Value::as_str).unwrap_or("");
                // what was sent is what up and down walk, whether this window sent it or
                // another one did, and whether it is happening now or being replayed.
                if !prompt.trim().is_empty() {
                    self.history.push(prompt.to_owned());
                }
                // what this turn runs at, so each message it produces carries it.
                if let Some(model) = payload.get("model").and_then(Value::as_str) {
                    if !model.is_empty() {
                        self.status.model = model.to_owned();
                    }
                }
                if let Some(effort) = payload.get("effort").and_then(Value::as_str) {
                    self.status.effort = effort.to_owned();
                }
                let images = thumbnails(&payload["images"]);
                // a bare dot carries on the interrupted answer: it is not a message to the
                // model, so it is not drawn as one.
                let continues =
                    payload.get("continue_final").and_then(Value::as_bool) == Some(true);
                if self.transcript.last().map(|e| e.role) == Some(Role::User) {
                    // a steer or a resubmit already put the prompt up; the pictures belong
                    // on that same message rather than a second one.
                    if !images.is_empty() {
                        if let Some(entry) = self.transcript.last_mut() {
                            entry.images = images;
                        }
                        self.content_rev = self.content_rev.wrapping_add(1);
                        self.cache = None;
                    }
                } else if (!prompt.is_empty() && !continues) || !images.is_empty() {
                    self.push(Role::User, prompt.to_owned());
                    if let Some(entry) = self.transcript.last_mut() {
                        entry.images = images;
                    }
                }
                // a new turn starts a clean meter. a replay of an old turn must not wipe
                // a figure that belongs to what is happening now.
                if source.is_live() {
                    self.status.turn_running = true;
                    self.stream_tokens = 0.0;
                    self.stream_elapsed = std::time::Duration::ZERO;
                    self.last_delta = None;
                    self.streaming = false;
                    self.samples.clear();
                    self.frozen = None;
                    self.tok_per_sec = 0.0;
                }
                self.touch();
            }
            "turn.steered" => {
                if let Some(prompt) = payload.get("prompt").and_then(Value::as_str) {
                    self.push(Role::User, prompt.to_owned());
                }
            }
            _ => {}
        }
    }

    /// takes the `todo` tool's arguments as the plan this tab is working to.
    fn apply_todos(&mut self, args: &Value) {
        let todos: Vec<Todo> = args["items"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| Todo {
                        content: item["content"]
                            .as_str()
                            .unwrap_or_default()
                            .trim()
                            .to_owned(),
                        status: item["status"].as_str().unwrap_or_default().to_owned(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        // an item with nothing in it is not a step, and a call the tool refused sends none.
        self.todos = todos
            .into_iter()
            .filter(|todo| !todo.content.is_empty())
            .collect();
        // a plan with nothing left to do is finished, not pinned: drop it whole rather than
        // leave a section behind that says what is already done.
        if !self.todos.iter().any(Todo::is_open) {
            self.todos.clear();
            self.todos_expanded = false;
        }
    }

    /// no tool is still in flight: its frame stops claiming it is running, and every step
    /// that was still going has its clock frozen at `now`.
    fn settle_tool(&mut self, now: std::time::Instant) {
        for entry in &mut self.transcript {
            if entry.job.is_some() {
                continue;
            }
            entry.running = false;
            entry.close(now);
        }
    }

    /// freezes the clock on the newest step still running, so a finished message keeps its
    /// figure without waiting for the turn to end.
    fn close_last(&mut self, now: std::time::Instant) {
        if let Some(entry) = self
            .transcript
            .iter_mut()
            .rev()
            .find(|entry| entry.is_open() && entry.job.is_none())
        {
            entry.close(now);
        }
    }

    /// the finished result of a tool.
    ///
    /// a streamed output is already on screen: the record replaces it, because the live
    /// view is best effort and this is what the daemon stored.
    fn finish_tool_output(&mut self, output: &str, exit_code: Option<i32>) {
        let streamed = self
            .transcript
            .last()
            .is_some_and(|entry| entry.role == Role::ToolOutput && entry.job.is_none());
        if streamed {
            if let Some(entry) = self.transcript.last_mut() {
                entry.text = output.to_owned();
                entry.exit_code = exit_code;
            }
            self.content_rev = self.content_rev.wrapping_add(1);
            self.cache = None;
            self.touch();
            return;
        }
        let mut entry = Entry::new(Role::ToolOutput, output);
        entry.exit_code = exit_code;
        self.push_entry(entry);
    }

    /// a turn the endpoint cut short is not a clean answer: say so, or an empty or
    /// half-finished reply reads as the whole of it.
    fn note_truncation(&mut self, payload: &Value) {
        let Some(reason) = payload["finish_reason"]
            .as_str()
            .filter(|reason| matches!(*reason, "length" | "content_filter"))
        else {
            return;
        };
        let why = if reason == "length" {
            "the output budget ran out"
        } else {
            "the endpoint filtered the reply"
        };
        self.push(Role::System, format!("turn ended early: {why}"));
    }

    fn append_stream_as(
        &mut self,
        role: Role,
        text: &str,
        now: std::time::Instant,
        source: Source,
    ) {
        // a streamed delta belongs to the message being streamed, whatever the delta ends
        // with. splitting on a trailing newline turned every line of a code block into its
        // own entry, and entries are drawn apart from one another.
        let continuing = self
            .transcript
            .last()
            .is_some_and(|entry| entry.role == role);
        if continuing {
            if let Some(entry) = self.transcript.last_mut() {
                entry.text.push_str(text);
            }
        } else if !text.is_empty() {
            // a new message ends the step before it: a reasoning run is timed on its own
            // rather than left open until the turn finishes.
            let timed = matches!(role, Role::Assistant | Role::Thinking);
            if timed {
                self.close_last(now);
            }
            let mut entry = Entry::new(role, text);
            if timed && source.is_live() {
                entry.started = Some(now);
            }
            if role == Role::Assistant {
                entry.model = Some(self.status.model.clone()).filter(|m| !m.is_empty());
                entry.effort = Some(self.status.effort.clone()).filter(|e| !e.is_empty());
            }
            self.transcript.push(entry);
        }
        if self.follow {
            self.scroll = self.max_scroll;
        }
        self.content_rev = self.content_rev.wrapping_add(1);
        self.cache = None;
        self.touch();
    }
}

/// an image attached to the next prompt. `protocol` is the terminal's own encoding, so
/// the preview is drawn without decoding twice.
#[non_exhaustive]
pub struct Attachment {
    /// the path as typed, so the list can follow the composer.
    pub path: String,
    /// the file name without its directory.
    pub name: String,
    /// e.g. `image/png`.
    pub media_type: String,
    /// the base64-encoded bytes.
    pub data: String,
    /// the terminal's own encoding of the preview, once decoded.
    pub protocol: Option<ratatui_image::protocol::StatefulProtocol>,
}

/// a picture already in the transcript, rendered as half-block cells so it scrolls with
/// the conversation and needs no terminal image protocol.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Thumb {
    /// the file name shown above the picture.
    pub name: String,
    /// the half-block cells the picture is drawn with.
    pub lines: Vec<Line<'static>>,
}

/// the widest and tallest a transcript picture may be, in cells.
const THUMB_COLS: u32 = 40;
const THUMB_ROWS: u32 = 12;

/// pictures from a `turn.started` payload. undecodable entries are simply left out.
fn thumbnails(images: &Value) -> Vec<Thumb> {
    let Some(items) = images.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let data = item.get("data").and_then(Value::as_str)?;
            let bytes =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data).ok()?;
            let lines = thumb_lines(&bytes)?;
            Some(Thumb {
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("image")
                    .to_owned(),
                lines,
            })
        })
        .collect()
}

/// renders a picture as coloured half-block cells. one cell is one pixel across and two
/// down, which keeps the aspect ratio square.
fn thumb_lines(bytes: &[u8]) -> Option<Vec<Line<'static>>> {
    let image = image::load_from_memory(bytes).ok()?;
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return None;
    }
    let mut cols = THUMB_COLS.min(width);
    let mut rows = cols
        .saturating_mul(height)
        .checked_div(width)
        .unwrap_or(2)
        .max(2);
    let max_rows = THUMB_ROWS.saturating_mul(2);
    if rows > max_rows {
        rows = max_rows;
        cols = rows
            .saturating_mul(width)
            .checked_div(height)
            .unwrap_or(1)
            .max(1);
    }
    // whole cell rows only: each row paints two pixel rows.
    rows = rows.saturating_sub(rows.checked_rem(2).unwrap_or(0));

    let scaled = image
        .resize_exact(cols, rows, image::imageops::FilterType::Triangle)
        .to_rgba8();
    let mut lines = Vec::new();
    for row in 0..rows >> 1 {
        let spans: Vec<Span<'static>> = (0..cols)
            .map(|col| {
                let top = scaled.get_pixel(col, row.saturating_mul(2)).0;
                let bottom = scaled
                    .get_pixel(col, row.saturating_mul(2).saturating_add(1))
                    .0;
                Span::styled(
                    "\u{2580}",
                    Style::default().fg(blend(top)).bg(blend(bottom)),
                )
            })
            .collect();
        lines.push(Line::from(spans));
    }
    Some(lines)
}

/// composites a pixel over the transcript background, so transparency does not show as
/// black holes in the middle of a picture.
fn blend(pixel: [u8; 4]) -> Color {
    const BG: [u16; 3] = [0x10, 0x14, 0x1a];
    let alpha = u16::from(pixel[3]);
    let mix = |channel: u8, under: u16| {
        let over = u16::from(channel).saturating_mul(alpha);
        let beneath = under.saturating_mul(255_u16.saturating_sub(alpha));
        let blended = over.saturating_add(beneath);
        u8::try_from(blended.checked_div(255).unwrap_or(0)).unwrap_or(0)
    };
    Color::Rgb(
        mix(pixel[0], BG[0]),
        mix(pixel[1], BG[1]),
        mix(pixel[2], BG[2]),
    )
}

/// the short name a path is shown by: `<group>/<repo>` for a project path.
#[must_use]
pub fn project_label(path: &str) -> String {
    let path = std::path::Path::new(path);
    let parts: Vec<String> = path
        .components()
        .filter_map(|part| part.as_os_str().to_str().map(str::to_owned))
        .collect();
    if let Some(at) = parts.iter().position(|part| part == "projects") {
        if let (Some(group), Some(name)) = (
            parts.get(at.saturating_add(1)),
            parts.get(at.saturating_add(2)),
        ) {
            return format!("{group}/{name}");
        }
    }
    parts
        .last()
        .filter(|name| !name.is_empty())
        .cloned()
        .unwrap_or_default()
}

/// what a tab is called.
///
/// `<group>/<repo>` for the project it works in, because that is what tells two pieces of
/// work apart. tabs sharing a project are numbered while there is more than one of them,
/// and the numbers go when they are alone again.
#[must_use]
pub fn tab_names(tabs: &[Tab]) -> Vec<String> {
    let names: Vec<String> = tabs
        .iter()
        .map(|tab| {
            let label = project_label(&tab.cwd);
            if label.is_empty() {
                tab.session.chars().take(8).collect()
            } else {
                label
            }
        })
        .collect();
    let mut totals: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for name in &names {
        let count = totals.entry(name.as_str()).or_default();
        *count = count.saturating_add(1);
    }
    let mut seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    names
        .iter()
        .map(|name| {
            if totals.get(name.as_str()).copied().unwrap_or(0) > 1 {
                let slot = seen.entry(name.as_str()).or_default();
                *slot = slot.saturating_add(1);
                format!("{name}[{slot}]")
            } else {
                name.clone()
            }
        })
        .collect()
}

/// a name too long for its tab, shown as a window that walks along it with a gap, so the
/// whole of it passes by instead of being cut off.
#[must_use]
fn scrolled(name: &str, offset: usize, cap: usize) -> String {
    const GAP: usize = 3;
    let chars: Vec<char> = name.chars().collect();
    let cycle = chars.len().saturating_add(GAP);
    let start = offset.checked_rem(cycle).unwrap_or(0);
    (0..cap)
        .map(|step| {
            let at = start.saturating_add(step).checked_rem(cycle).unwrap_or(0);
            chars.get(at).copied().unwrap_or(' ')
        })
        .collect()
}

/// the branch and short commit of a directory, for the status bar: `main:6213c57`.
///
/// absent outside a repository, where the bar draws no segment at all rather than an empty
/// one. a detached HEAD has no branch to name, so it shows the commit alone, and a branch
/// with no commit yet shows the branch alone.
#[must_use]
pub fn git_head(cwd: &str) -> Option<String> {
    if cwd.is_empty() {
        return None;
    }
    // the repository is read in this process: a client that shells out to git draws nothing
    // on a machine without it, and the bar is not worth a subprocess per frame.
    let (path, _trust) = gix_discover::upwards(std::path::Path::new(cwd)).ok()?;
    let (git_dir, _worktree) = path.into_repository_and_work_tree_directories();
    let refs = gix_ref::file::Store::at(git_dir, HashKind::Sha1);
    let head = refs.find("HEAD").ok()?;
    let branch = match &head.target {
        Target::Symbolic(name) => Some(name.shorten().to_string()),
        Target::Object(_) => None,
    };
    let commit = match &head.target {
        Target::Object(id) => Some(*id),
        // an unborn branch has a name and no commit yet, so the segment shows the name alone.
        Target::Symbolic(_) => head
            .follow(&refs)
            .and_then(Result::ok)
            .and_then(|found| found.target.try_id().map(ToOwned::to_owned)),
    };
    // seven characters, which is what `git rev-parse --short=7` prints and what the bar has
    // room for. the id is a sha-1, so it is always longer than that.
    let commit = commit.and_then(|id| id.to_string().get(..7).map(str::to_owned));
    match (branch, commit) {
        (Some(branch), Some(commit)) => Some(format!("{branch}:{commit}")),
        (Some(branch), None) => Some(branch),
        (None, Some(commit)) => Some(commit),
        (None, None) => None,
    }
}

/// one project the operator can select, as its group and directory name.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProjectItem {
    /// the group directory, e.g. `work`.
    pub group: String,
    /// the project directory, e.g. `stuffies-agent`.
    pub name: String,
    /// where the project lives on its daemon's host.
    pub path: String,
    /// how many regular files the project holds, excluding `.git`.
    pub files: u64,
    /// how many directories the project holds, excluding `.git`.
    pub folders: u64,
    /// whether the project is locked by handover on this daemon.
    pub locked: bool,
    /// why the project is locked, when it is.
    pub lock_reason: String,
}

impl ProjectItem {
    /// one project under its group directory.
    #[must_use]
    pub fn new(
        group: impl Into<String>,
        name: impl Into<String>,
        path: impl Into<String>,
        files: u64,
        folders: u64,
    ) -> Self {
        Self {
            group: group.into(),
            name: name.into(),
            path: path.into(),
            files,
            folders,
            locked: false,
            lock_reason: String::new(),
        }
    }

    /// the `group/name` key the interface uses.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}/{}", self.group, self.name)
    }

    /// the row the picker and `/projects` show, with its counts.
    #[must_use]
    pub fn summary(&self) -> String {
        let lock = if self.locked {
            if self.lock_reason.is_empty() {
                " \u{00b7} locked".to_owned()
            } else {
                format!(" \u{00b7} locked ({})", self.lock_reason)
            }
        } else {
            String::new()
        };
        format!(
            "{} ({} folder{}, {} file{}){lock}",
            self.name,
            self.folders,
            if self.folders == 1 { "" } else { "s" },
            self.files,
            if self.files == 1 { "" } else { "s" }
        )
    }
}

/// a group row with how many projects it contains.
#[must_use]
pub fn group_summary(group: &str, count: usize) -> String {
    format!(
        "{group} ({count} project{})",
        if count == 1 { "" } else { "s" }
    )
}

/// one configured provider profile, as the provider manager lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProviderItem {
    /// the profile's unique name.
    pub id: String,
    /// the rig provider vendor.
    pub vendor: String,
    /// the protocol family.
    pub format: String,
    /// the default model for new sessions.
    pub model: String,
    /// additional model ids configured manually.
    pub models: Vec<String>,
    /// the endpoint override, when any.
    pub base_url: String,
    /// whether an api key is configured for this profile.
    pub has_api_key: bool,
    /// the fallback context window in tokens.
    pub context_limit: u64,
    /// the openai-family completion route override.
    pub route: String,
    /// azure's api-version query parameter.
    pub api_version: String,
    /// the account id a gateway requires.
    pub account_id: String,
    /// the anthropic-version header override.
    pub anthropic_version: String,
    /// anthropic beta flags.
    pub anthropic_betas: Vec<String>,
}

impl ProviderItem {
    /// the `vendor/format` selection this profile names.
    #[must_use]
    pub fn selection(&self) -> String {
        if self.format.is_empty() {
            self.vendor.clone()
        } else {
            format!("{}/{}", self.vendor, self.format)
        }
    }

    /// the row the provider picker shows.
    #[must_use]
    pub fn summary(&self) -> String {
        let model = if self.model.is_empty() {
            "no model"
        } else {
            &self.model
        };
        let key = if self.has_api_key {
            "key set"
        } else {
            "no key"
        };
        let extra = if self.models.is_empty() {
            String::new()
        } else {
            format!(" \u{00b7} +{} models", self.models.len())
        };
        format!(
            "{} \u{00b7} {} \u{00b7} {model}{extra} \u{00b7} {key}",
            self.id,
            self.selection()
        )
    }
}

/// one provider selection rig supports, for the provider chooser.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SupportedItem {
    /// the canonical `vendor/format` selection.
    pub selection: String,
    /// the vendor name.
    pub vendor: String,
    /// the protocol family.
    pub format: String,
    /// whether the provider needs a credential.
    pub requires_credential: bool,
    /// the provider's default base url.
    pub default_base_url: String,
    /// the provider's default api-version parameter.
    pub default_api_version: String,
    /// the provider's default anthropic-version header.
    pub default_anthropic_version: String,
}

/// the provider manager's state for one daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProviderList {
    /// the active profile's id.
    pub active: String,
    /// the configured profiles.
    pub profiles: Vec<ProviderItem>,
    /// every provider selection rig knows.
    pub supported: Vec<SupportedItem>,
    /// the managed configuration file's path.
    pub config_path: String,
    /// why the active profile could not be built.
    pub error: Option<String>,
}

impl ProviderList {
    /// the profile with `id`.
    #[must_use]
    pub fn profile(&self, id: &str) -> Option<&ProviderItem> {
        self.profiles.iter().find(|profile| profile.id == id)
    }

    /// the supported selection `selection`.
    #[must_use]
    pub fn supported(&self, selection: &str) -> Option<&SupportedItem> {
        self.supported
            .iter()
            .find(|item| item.selection == selection)
    }
}

/// the provider form's non-blocking verification status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum VerifyState {
    /// no verification has been run for this form.
    #[default]
    Idle,
    /// the daemon is checking the endpoint and credentials.
    Running,
    /// the endpoint accepted the credentials and listed these models.
    Ok {
        /// the model ids the endpoint listed.
        models: Vec<String>,
        /// how long the check took, in milliseconds.
        latency_ms: u64,
    },
    /// the verification failed with this reason.
    Failed(String),
}

/// the status of the last automatic provider verification.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProviderCheck {
    /// the daemon that ran the check.
    pub daemon: Daemon,
    /// the profile that was checked.
    pub profile: String,
    /// the daemon job id of the running check.
    pub job_id: Option<String>,
    /// the current verification state.
    pub state: VerifyState,
}

impl ProviderCheck {
    /// the row shown at the top of the provider picker.
    #[must_use]
    pub fn status_label(&self) -> String {
        match &self.state {
            VerifyState::Idle => format!("  {} not verified", self.profile),
            VerifyState::Running => format!("  verifying {}...", self.profile),
            VerifyState::Ok { models, latency_ms } => format!(
                "  \u{2713} verified {} in {latency_ms}ms \u{00b7} {} model(s): {}",
                self.profile,
                models.len(),
                models.join(", ")
            ),
            VerifyState::Failed(error) => {
                format!("  \u{2717} verification failed {}: {error}", self.profile)
            }
        }
    }
}

/// one managed signing/push key, as the key picker lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeyItem {
    /// the key's unique name.
    pub name: String,
    /// ssh or gpg.
    pub kind: String,
    /// the fingerprint computed by the daemon.
    pub fingerprint: String,
    /// the group and project scopes this key is selected for.
    pub scopes: Vec<String>,
}

impl KeyItem {
    /// the short fingerprint the pickers show.
    #[must_use]
    pub fn short_fingerprint(&self) -> String {
        self.fingerprint.chars().take(18).collect()
    }

    /// the row the key picker shows.
    #[must_use]
    pub fn summary(&self) -> String {
        let short = self.short_fingerprint();
        let applied = if self.scopes.is_empty() {
            "not selected".to_owned()
        } else {
            self.scopes.join(", ")
        };
        if short.is_empty() {
            format!("{} \u{00b7} {} \u{00b7} {applied}", self.name, self.kind)
        } else {
            format!(
                "{} \u{00b7} {} \u{00b7} {short} \u{00b7} {applied}",
                self.name, self.kind
            )
        }
    }

    /// the row shown when selecting keys for `scope`.
    #[must_use]
    pub fn selection_summary(&self, scope: &str) -> String {
        let mark = if self.scopes.iter().any(|selected| selected == scope) {
            "\u{2713}"
        } else {
            "\u{25cb}"
        };
        let short = self.short_fingerprint();
        if short.is_empty() {
            format!("{mark} {} \u{00b7} {}", self.name, self.kind)
        } else {
            format!(
                "{mark} {} \u{00b7} {} \u{00b7} {short}",
                self.name, self.kind
            )
        }
    }
}

/// the add/edit-key form. the key store is global; selections happen at group or project
/// level rather than on the key itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeyForm {
    /// the existing key name when editing; empty when adding.
    pub editing: String,
    /// the key's unique name.
    pub name: String,
    /// ssh or gpg.
    pub kind: String,
    /// private key material, or a path to the private key file on the client host; blank
    /// keeps an existing key. multiline so an ssh or armoured gpg key can be pasted whole.
    pub key: String,
    /// which field the keys edit.
    pub field: usize,
    /// why the last enter did not submit.
    pub error: Option<String>,
}

impl KeyForm {
    /// the number of editable fields.
    pub const FIELD_COUNT: usize = 3;

    /// a form for a new key.
    #[must_use]
    pub fn new() -> Self {
        Self {
            kind: "ssh".to_owned(),
            ..Self::default()
        }
    }

    /// a form populated from an existing key.
    #[must_use]
    pub fn from_item(item: &KeyItem) -> Self {
        Self {
            editing: item.name.clone(),
            name: item.name.clone(),
            kind: item.kind.clone(),
            key: String::new(),
            field: 0,
            error: None,
        }
    }
}

/// edits the focused key field. the name of an existing key is its identity, so it does not
/// take typed characters, and the kind is a dropdown rather than typed text.
fn edit_key_field(form: &mut KeyForm, character: Option<char>) {
    let target = match form.field {
        0 if form.editing.is_empty() => &mut form.name,
        2 => &mut form.key,
        _ => return,
    };
    if let Some(character) = character {
        target.push(character);
    } else {
        target.pop();
    }
}

/// the add/edit-provider form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProviderForm {
    /// the daemon whose config is being edited.
    pub daemon: Daemon,
    /// the existing profile id when editing; empty when creating.
    pub editing: String,
    /// the profile name.
    pub id: String,
    /// the rig provider vendor.
    pub vendor: String,
    /// the protocol family.
    pub format: String,
    /// the default model.
    pub model: String,
    /// additional model ids, comma separated.
    pub models: String,
    /// the endpoint override.
    pub base_url: String,
    /// the api key; blank keeps an existing key when editing.
    pub api_key: String,
    /// whether the profile being edited already has a key.
    pub has_api_key: bool,
    /// the fallback context window in tokens.
    pub context_limit: String,
    /// the openai-family completion route.
    pub route: String,
    /// azure's api-version query parameter.
    pub api_version: String,
    /// the account id a gateway requires.
    pub account_id: String,
    /// the anthropic-version header override.
    pub anthropic_version: String,
    /// comma-separated anthropic beta flags.
    pub anthropic_betas: String,
    /// which field the keys edit.
    pub field: usize,
    /// why the last enter did not submit.
    pub error: Option<String>,
}

impl ProviderForm {
    /// the number of editable fields.
    pub const FIELD_COUNT: usize = 12;

    /// a form for a new profile on `daemon`.
    #[must_use]
    pub fn new(daemon: Daemon) -> Self {
        Self {
            daemon,
            vendor: "openai".to_owned(),
            format: "openai".to_owned(),
            context_limit: sa_paths::DEFAULT_CONTEXT_LIMIT.to_string(),
            route: "chat".to_owned(),
            ..Self::default()
        }
    }

    /// a form populated from an existing profile.
    #[must_use]
    pub fn from_item(daemon: Daemon, item: &ProviderItem) -> Self {
        Self {
            daemon,
            editing: item.id.clone(),
            id: item.id.clone(),
            vendor: item.vendor.clone(),
            format: item.format.clone(),
            model: item.model.clone(),
            models: item.models.join(", "),
            base_url: item.base_url.clone(),
            api_key: String::new(),
            has_api_key: item.has_api_key,
            context_limit: item.context_limit.to_string(),
            route: item.route.clone(),
            api_version: item.api_version.clone(),
            account_id: item.account_id.clone(),
            anthropic_version: item.anthropic_version.clone(),
            anthropic_betas: item.anthropic_betas.join(", "),
            field: 0,
            error: None,
        }
    }

    /// the `vendor/format` selection this form will save.
    #[must_use]
    pub fn selection(&self) -> String {
        if self.format.trim().is_empty() {
            self.vendor.trim().to_owned()
        } else {
            format!("{}/{}", self.vendor.trim(), self.format.trim())
        }
    }
}

/// edits the focused provider field. the provider selection is chosen from the picker, and
/// the name of an existing profile is its identity, so neither takes typed characters.
fn edit_provider_field(form: &mut ProviderForm, character: Option<char>) {
    if form.field == 6 {
        match character {
            Some(character) if character.is_ascii_digit() => form.context_limit.push(character),
            Some(_) => {}
            None => {
                form.context_limit.pop();
            }
        }
        return;
    }
    let target = match form.field {
        0 if form.editing.is_empty() => &mut form.id,
        2 => &mut form.model,
        3 => &mut form.models,
        4 => &mut form.base_url,
        5 => &mut form.api_key,
        7 => &mut form.route,
        8 => &mut form.api_version,
        9 => &mut form.account_id,
        10 => &mut form.anthropic_version,
        11 => &mut form.anthropic_betas,
        _ => return,
    };
    if let Some(character) = character {
        target.push(character);
    } else {
        target.pop();
    }
}

/// fills the fields that have a provider preset when the field is still its default: the
/// endpoint, azure's api version and the anthropic version header.
fn apply_provider_defaults(
    form: &mut ProviderForm,
    supported: &SupportedItem,
    previous: Option<&SupportedItem>,
) {
    let keep_base = previous.is_none_or(|previous| {
        form.base_url.trim().is_empty() || form.base_url == previous.default_base_url
    });
    if keep_base {
        form.base_url.clone_from(&supported.default_base_url);
    }
    let keep_api_version = previous.is_none_or(|previous| {
        form.api_version.trim().is_empty() || form.api_version == previous.default_api_version
    });
    if keep_api_version {
        form.api_version.clone_from(&supported.default_api_version);
    }
    let keep_anthropic_version = previous.is_none_or(|previous| {
        form.anthropic_version.trim().is_empty()
            || form.anthropic_version == previous.default_anthropic_version
    });
    if keep_anthropic_version {
        form.anthropic_version
            .clone_from(&supported.default_anthropic_version);
    }
    form.vendor.clone_from(&supported.vendor);
    form.format.clone_from(&supported.format);
    form.error = None;
}

/// the add-new-project form: a group chosen from the daemon's list, a project name and an
/// optional git url.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ProjectForm {
    /// the daemon the project lives on.
    pub daemon: Daemon,
    /// the group the project belongs to, chosen from the group list.
    pub group: String,
    /// the project directory name.
    pub name: String,
    /// the optional repository url to clone from.
    pub url: String,
    /// which field the keys edit: 0 for the name, 1 for the url.
    pub field: usize,
    /// why the last enter did not submit.
    pub error: Option<String>,
}

/// the create-group form: just the new group's directory name.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct GroupForm {
    /// the daemon the group is created on.
    pub daemon: Daemon,
    /// the group name being created.
    pub name: String,
    /// why the last enter did not submit.
    pub error: Option<String>,
}

/// the progress of a clone running on a daemon.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CloneProgress {
    /// the daemon job this progress belongs to.
    pub job_id: String,
    /// the group the project is being cloned into.
    pub group: String,
    /// the project directory name.
    pub name: String,
    /// the repository url being cloned.
    pub url: String,
    /// the current stage reported by the daemon.
    pub stage: String,
    /// when the progress screen opened, so elapsed time can be shown.
    pub started: std::time::Instant,
}

impl CloneProgress {
    /// the progress screen for one clone job.
    #[must_use]
    pub fn new(
        job_id: impl Into<String>,
        group: impl Into<String>,
        name: impl Into<String>,
        url: impl Into<String>,
        stage: impl Into<String>,
        started: std::time::Instant,
    ) -> Self {
        Self {
            job_id: job_id.into(),
            group: group.into(),
            name: name.into(),
            url: url.into(),
            stage: stage.into(),
            started,
        }
    }
}

/// progress of a local/remote project handover.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct HandoverProgress {
    /// the daemon job id this progress belongs to.
    pub job_id: String,
    /// the group of the project.
    pub group: String,
    /// the project name.
    pub name: String,
    /// `over` (local to remote) or `back` (remote to local).
    pub direction: String,
    /// the session the operator started the move from, so the view can follow it to the
    /// host that runs it now.
    pub session: String,
    /// the current phase reported by the daemon.
    pub phase: String,
    /// bytes transferred so far.
    pub bytes_done: u64,
    /// total bytes to transfer.
    pub bytes_total: u64,
    /// entries processed so far.
    pub files_done: u64,
    /// total entries.
    pub files_total: u64,
    /// when the transfer started, for elapsed time.
    pub started: std::time::Instant,
}

impl HandoverProgress {
    /// progress for one handover job.
    #[must_use]
    pub fn new(
        job_id: impl Into<String>,
        group: impl Into<String>,
        name: impl Into<String>,
        direction: impl Into<String>,
        session: impl Into<String>,
        started: std::time::Instant,
    ) -> Self {
        Self {
            job_id: job_id.into(),
            group: group.into(),
            name: name.into(),
            direction: direction.into(),
            session: session.into(),
            phase: "starting".to_owned(),
            bytes_done: 0,
            bytes_total: 0,
            files_done: 0,
            files_total: 0,
            started,
        }
    }
}

/// a background git update started when checking into a project.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct GitJob {
    /// the daemon running the update.
    pub daemon: Daemon,
    /// the tab that opened the project and displays the git tool call.
    pub session: String,
    /// the `group/name` key the update belongs to.
    pub key: String,
}

impl GitJob {
    /// a job for one session's project.
    #[must_use]
    pub fn new(daemon: Daemon, session: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            daemon,
            session: session.into(),
            key: key.into(),
        }
    }
}

/// the typed confirmation before a project or group is deleted.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DeleteConfirm {
    /// the daemon the project or group lives on.
    pub daemon: Daemon,
    /// the `group/name` or group being deleted.
    pub key: String,
    /// the directory name the operator must type to confirm.
    pub name: String,
    /// whether a group is being deleted rather than a project.
    pub is_group: bool,
    /// what the operator has typed so far.
    pub typed: String,
    /// why the last enter did not confirm.
    pub error: Option<String>,
}

/// one selectable row in a picker.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PickerItem {
    /// the id the chosen action carries.
    pub id: String,
    /// the text the operator sees.
    pub label: String,
}

impl PickerItem {
    /// one selectable row in a picker.
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
        }
    }
}

/// what a picker is choosing, so its result can be routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PickerKind {
    /// a session to bring back.
    Resume,
    /// a reasoning effort level for this tab.
    Effort,
    /// a project on the tab's daemon.
    Project,
    /// a group to add a new project under.
    Group,
    /// a configured provider profile to edit or manage.
    Provider,
    /// a rig provider selection for the provider form.
    ProviderSelect,
    /// a managed signing/push key.
    Key,
    /// ssh or gpg, chosen from a dropdown on the key form.
    KeyKind,
    /// managed keys toggled on or off for one group or project scope.
    KeySelect,
}

/// a list the operator chooses from, drawn over the interface.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Picker {
    /// what is being chosen.
    pub kind: PickerKind,
    /// the heading shown above the list.
    pub title: String,
    /// the rows to choose from.
    pub items: Vec<PickerItem>,
    /// the highlighted row.
    pub selected: usize,
}

/// what a key or click asked the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// nothing to do.
    None,
    /// send the composer's text as a prompt.
    Submit(String),
    /// queue for after the running turn, rather than inside it.
    FollowUp(String),
    /// take everything queued back into the editor.
    Dequeue,
    /// put the queue under the operator's cursor.
    QueueFocus,
    /// take one queued message back into the editor.
    QueueEdit(usize),
    /// drop one queued message.
    QueueDrop(usize),
    /// abort the running turn.
    Cancel,
    /// leave the terminal interface.
    Quit,
    /// run a slash command.
    Command(String),
    /// move to the next tab.
    NextTab,
    /// move to the previous tab.
    PrevTab,
    /// open a new tab.
    NewTab,
    /// close the current tab.
    CloseTab,
    /// hand the active project over, or hand it back when it is already handed over.
    ToggleHandover,
    /// open the project/group picker.
    OpenProjects,
    /// jump straight to a tab by index.
    SwitchTab(usize),
    /// the operator chose a session to resume.
    ResumePicked(String),
    /// the operator chose a reasoning effort level.
    EffortPicked(String),
    /// the operator chose a project, as `group/name`, on a daemon.
    ProjectPicked(Daemon, String),
    /// the operator submitted the add-new-project form.
    ProjectAdd {
        /// the daemon the project lives on.
        daemon: Daemon,
        /// the group the project belongs to.
        group: String,
        /// the project directory name.
        name: String,
        /// the optional repository url to clone from.
        url: String,
    },
    /// the operator confirmed deleting a project, as `group/name`.
    ProjectDelete(Daemon, String),
    /// the operator submitted the create-group form.
    GroupAdd(Daemon, String),
    /// the operator confirmed deleting a group.
    GroupDelete(Daemon, String),
    /// the operator submitted the add/edit-provider form.
    ProviderSave(Box<ProviderForm>),
    /// the operator chose a provider profile to activate.
    ProviderActivate(Daemon, String),
    /// the operator chose a provider profile to delete.
    ProviderDelete(Daemon, String),
    /// the operator submitted the add/edit-key form.
    KeySave(Box<KeyForm>),
    /// the operator chose a key to delete.
    KeyDelete(String),
    /// the operator changed which keys apply at one group or project scope.
    KeySelect(String, Vec<String>),
    /// keystrokes for the open terminal.
    TermInput(Vec<u8>),
    /// leave the open terminal, stopping its shell.
    TermClose,
}

/// the terminal interface's whole state: tabs, overlays and what the pointer is doing.
#[non_exhaustive]
pub struct App {
    /// every open tab, in strip order.
    pub tabs: Vec<Tab>,
    /// the index of the active tab.
    pub active: usize,
    /// bumped on every visible change, so the renderer can skip clean frames.
    pub revision: u64,
    /// animation frame for the activity spinner.
    pub spinner: usize,
    /// the tab the pointer is over, and the marquee that scrolls a name too long to fit.
    pub hovered_tab: Option<usize>,
    /// the tab the marquee is scrolling, when a name does not fit.
    pub marquee_tab: Option<usize>,
    /// the marquee's scroll offset.
    pub marquee: usize,
    /// the open picker, if any. keys route to it while it is up.
    pub picker: Option<Picker>,
    /// the add-new-project form, when it is up.
    pub project_form: Option<ProjectForm>,
    /// the create-group form, when it is up.
    pub group_form: Option<GroupForm>,
    /// the add/edit-provider form, when it is up.
    pub provider_form: Option<ProviderForm>,
    /// the status of the last provider verification.
    pub provider_check: Option<ProviderCheck>,
    /// each daemon's provider profiles and supported providers, as last listed.
    pub providers: std::collections::HashMap<Daemon, ProviderList>,
    /// the managed signing/push keys, as last listed from the local daemon.
    pub keys: Vec<KeyItem>,
    /// the add/edit-key form, when it is up.
    pub key_form: Option<KeyForm>,
    /// the group or project scope the key selection picker is editing.
    pub pending_key_scope: Option<String>,
    /// a clone running on a daemon, shown as a progress screen.
    pub clone: Option<CloneProgress>,
    /// a project handover running on the local daemon.
    pub handover: Option<HandoverProgress>,
    /// background git updates by daemon job id, so their result finds the right tab.
    pub git_jobs: std::collections::HashMap<String, GitJob>,
    /// the group whose project list the picker is showing.
    pub pending_group: Option<String>,
    /// the daemon the group/project picker is working on.
    pub pending_daemon: Option<Daemon>,
    /// the typed delete confirmation, when it is up.
    pub delete_confirm: Option<DeleteConfirm>,
    /// each daemon's projects, as last listed, for completion.
    pub projects: std::collections::HashMap<Daemon, Vec<ProjectItem>>,
    /// each daemon's project groups, including empty groups.
    pub project_groups: std::collections::HashMap<Daemon, Vec<String>>,
    /// the question awaiting a yes/no answer, if any. keys route to it while it is up.
    pub confirm: Option<String>,
    /// the terminal's image protocol, resolved once at startup. none means the terminal
    /// cannot show pictures, so attachments still send but do not preview.
    pub image_picker: Option<ratatui_image::picker::Picker>,
    /// whether the shift key is physically down, as reported by the terminal. a terminal that
    /// cannot put shift+enter in a key event still reports the shift key itself, and a bare
    /// enter arriving while it is held is a shift+enter.
    pub shift_held: bool,
    /// the same for control: a terminal that sends a bare carriage return for ctrl+enter
    /// still reports the control key, and enter while it is down is not a send.
    pub ctrl_held: bool,
    /// what the endpoint says about each model it serves. a model absent here has no
    /// known window or effort list, and is not given guessed ones.
    pub served: std::collections::HashMap<String, ServedModel>,
    /// the scrollbar is being dragged: the thumb follows the pointer until the button is
    /// released, the way a real scrollbar does.
    pub dragging: bool,
    /// the pointer is over the scrollbar. a bar under the pointer is not a hint that may
    /// fade: it is the thing being aimed at, so it stays up while it is hovered.
    pub scrollbar_hovered: bool,
    /// a shell open on the daemon's host, when `/term` has been run. keys route to it while
    /// it is up, and it takes the screen until it closes.
    pub term: Option<crate::term::TermView>,
    /// the size the last frame was drawn at, so the terminal opens at the right one.
    pub viewport: (u16, u16),
    /// the daemons this window can talk to. one entry means the interface has nothing to
    /// swap between and says nothing about daemons at all.
    pub daemons: Vec<Daemon>,
}

impl App {
    /// an interface with one tab on a session, pinned to a model.
    #[must_use]
    pub fn new(session: impl Into<String>, model: impl Into<String>) -> Self {
        let tab = Tab::new(session, model);
        Self {
            tabs: vec![tab],
            active: 0,
            revision: 1,
            spinner: 0,
            hovered_tab: None,
            marquee_tab: None,
            marquee: 0,
            picker: None,
            project_form: None,
            group_form: None,
            provider_form: None,
            provider_check: None,
            providers: std::collections::HashMap::new(),
            keys: Vec::new(),
            key_form: None,
            pending_key_scope: None,
            clone: None,
            handover: None,
            git_jobs: std::collections::HashMap::new(),
            delete_confirm: None,
            pending_group: None,
            pending_daemon: None,
            projects: std::collections::HashMap::new(),
            project_groups: std::collections::HashMap::new(),
            confirm: None,
            image_picker: None,
            shift_held: false,
            ctrl_held: false,
            served: std::collections::HashMap::new(),
            dragging: false,
            scrollbar_hovered: false,
            term: None,
            viewport: (80, 24),
            daemons: vec![Daemon::Local],
        }
    }

    /// whether there is more than one daemon to swap between, so the interface has to say
    /// which one a tab is on.
    #[must_use]
    pub const fn multi_daemon(&self) -> bool {
        self.daemons.len() > 1
    }

    /// scrolls the transcript to where the pointer is on the scrollbar.
    fn scroll_to(&mut self, area: ratatui::layout::Rect, row: u16) {
        let Some(track) = crate::ui::scrollbar_track(self, area) else {
            return;
        };
        let span = track.height.saturating_sub(1).max(1);
        let offset = row.saturating_sub(track.y).min(span);
        let tab = self.tab_mut();
        let scroll = u32::from(offset)
            .saturating_mul(u32::from(tab.max_scroll))
            .checked_div(u32::from(span))
            .unwrap_or(0);
        tab.scroll = u16::try_from(scroll).unwrap_or(u16::MAX);
        tab.follow = tab.scroll >= tab.max_scroll;
        tab.scrolled();
    }

    /// marks the app and its active tab as changed.
    pub fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        let active = self.active.min(self.tabs.len().saturating_sub(1));
        if let Some(tab) = self.tabs.get_mut(active) {
            tab.touch();
        }
    }

    /// whether a session still needs its history replayed and its events subscribed. a tab
    /// that exists but was never hydrated is deaf: it shows nothing and never learns that
    /// its turn finished.
    #[must_use]
    pub fn needs_hydration(&self, session: &str) -> bool {
        !self
            .tabs
            .iter()
            .any(|tab| tab.session == session && tab.hydrated)
    }

    /// the context window for the active tab's model. zero means unknown.
    #[must_use]
    pub fn context_limit(&self, tab: &Tab) -> u64 {
        self.served
            .get(&tab.status.model)
            .and_then(|model| model.context_limit)
            .unwrap_or(tab.status.context_limit)
    }

    /// the reasoning effort values the active tab's model accepts, as the endpoint lists
    /// them. empty means it advertises none. duplicates are dropped: a server that repeats
    /// a value is not offering it twice.
    #[must_use]
    pub fn effort_levels(&self, tab: &Tab) -> Vec<String> {
        let mut levels: Vec<String> = Vec::new();
        for level in self
            .served
            .get(&tab.status.model)
            .map(|model| model.effort_levels.clone())
            .unwrap_or_default()
        {
            if !levels.contains(&level) {
                levels.push(level);
            }
        }
        levels
    }

    /// the ids of every model the endpoint serves, sorted so the completion list reads the
    /// same way twice.
    #[must_use]
    pub fn model_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.served.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// the current revision of the app and the active tab.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
            .wrapping_mul(31)
            .wrapping_add(self.tab().revision)
    }

    /// the active tab.
    ///
    /// # Panics
    ///
    /// panics when the window has no tabs, which cannot happen: a window always has one.
    #[must_use]
    #[expect(clippy::expect_used, reason = "a window always has at least one tab")]
    pub fn tab(&self) -> &Tab {
        let index = self.active.min(self.tabs.len().saturating_sub(1));
        self.tabs
            .get(index)
            .expect("a window always has at least one tab")
    }

    /// the active tab, mutably.
    ///
    /// # Panics
    ///
    /// panics when the window has no tabs, which cannot happen: a window always has one.
    #[expect(clippy::expect_used, reason = "a window always has at least one tab")]
    pub fn tab_mut(&mut self) -> &mut Tab {
        let index = self.active.min(self.tabs.len().saturating_sub(1));
        self.tabs
            .get_mut(index)
            .expect("a window always has at least one tab")
    }

    /// the tab attached to a session, when one exists.
    pub fn tab_for(&mut self, session: &str) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.session == session)
    }

    /// opens a tab on a session and makes it active, returning its index.
    pub fn add_tab(&mut self, session: impl Into<String>, model: impl Into<String>) -> usize {
        self.tabs.push(Tab::new(session, model));
        self.active = self.tabs.len().saturating_sub(1);
        self.touch();
        self.active
    }

    /// closes the active tab, returning the session it was on; `None` when it is the last.
    pub fn close_tab(&mut self) -> Option<String> {
        if self.tabs.len() <= 1 {
            return None;
        }
        let removed = self.tabs.remove(self.active);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len().saturating_sub(1);
        }
        self.touch();
        Some(removed.session)
    }

    /// applies a generated session title to the tab that owns it. the id is always kept,
    /// so a tab stays identifiable after it is renamed.
    /// drops every tab on `daemon` whose session is no longer in `keep`, leaving the same tab
    /// active where it survives. tabs on the other daemon are none of this call's business.
    /// returns whether the active tab survived.
    pub fn retain_tabs(&mut self, daemon: Daemon, keep: &[&str]) -> bool {
        let active = self.tab().session.clone();
        self.tabs
            .retain(|tab| tab.daemon != daemon || keep.contains(&tab.session.as_str()));
        let survived = self.tabs.iter().any(|tab| tab.session == active);
        self.active = self
            .tabs
            .iter()
            .position(|tab| tab.session == active)
            .unwrap_or(0);
        self.touch();
        survived
    }

    /// replaces the active tab with a fresh one, keeping the strip non-empty.
    pub fn replace_active(&mut self, session: impl Into<String>, model: impl Into<String>) {
        let index = self.active.min(self.tabs.len().saturating_sub(1));
        if let Some(tab) = self.tabs.get_mut(index) {
            *tab = Tab::new(session, model);
        }
        self.touch();
    }

    /// jumps to a tab by zero-based index, ignoring out-of-range presses.
    pub fn switch_tab(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active = index;
            self.touch();
        }
    }

    /// makes the next tab active, wrapping.
    pub fn next_tab(&mut self) {
        if self.tabs.len() > 1 {
            self.active = self
                .active
                .saturating_add(1)
                .checked_rem(self.tabs.len())
                .unwrap_or(0);
            self.touch();
        }
    }

    /// makes the previous tab active, wrapping.
    pub fn prev_tab(&mut self) {
        if self.tabs.len() > 1 {
            self.active = self
                .active
                .saturating_add(self.tabs.len())
                .saturating_sub(1)
                .checked_rem(self.tabs.len())
                .unwrap_or(0);
            self.touch();
        }
    }

    /// records the projects and groups one daemon reported.
    pub fn set_projects(
        &mut self,
        daemon: Daemon,
        projects: Vec<ProjectItem>,
        groups: Vec<String>,
    ) {
        self.projects.insert(daemon, projects);
        self.project_groups.insert(daemon, groups);
    }

    /// the `group/name` keys of one daemon's projects, for completion.
    #[must_use]
    pub fn project_keys(&self, daemon: Daemon) -> Vec<String> {
        self.projects
            .get(&daemon)
            .map(|projects| projects.iter().map(ProjectItem::key).collect())
            .unwrap_or_default()
    }

    /// opens the single project-group picker for the local daemon, with a create-group row.
    pub fn open_group_picker(&mut self) {
        let mut items: Vec<PickerItem> = Vec::new();
        let projects = self
            .projects
            .get(&Daemon::Local)
            .cloned()
            .unwrap_or_default();
        let mut groups = self
            .project_groups
            .get(&Daemon::Local)
            .cloned()
            .unwrap_or_default();
        for project in &projects {
            if !groups.contains(&project.group) {
                groups.push(project.group.clone());
            }
        }
        groups.sort();
        groups.dedup();
        for group in groups {
            let count = projects
                .iter()
                .filter(|project| project.group == group)
                .count();
            items.push(PickerItem {
                id: format!("{}/{}", Daemon::Local.tag(), group),
                label: format!("  {}", group_summary(&group, count)),
            });
        }
        items.push(PickerItem {
            id: format!("{}/__new__", Daemon::Local.tag()),
            label: "  + create group".to_owned(),
        });
        self.pending_group = None;
        self.pending_daemon = None;
        self.open_picker(PickerKind::Group, "projects", items);
    }

    /// opens the project picker for one group on `daemon`, with an add-new row.
    pub fn open_project_picker(&mut self, daemon: Daemon, group: &str) {
        let mut items: Vec<PickerItem> = self
            .projects
            .get(&daemon)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|project| project.group == group)
            .map(|project| PickerItem {
                id: project.key(),
                label: project.summary(),
            })
            .collect();
        if daemon == Daemon::Local {
            items.push(PickerItem {
                id: "__add__".to_owned(),
                label: "+ add new project".to_owned(),
            });
        }
        self.pending_daemon = Some(daemon);
        self.pending_group = Some(group.to_owned());
        self.open_picker(PickerKind::Project, format!("projects · {group}"), items);
    }

    /// starts showing verification status for a saved profile and keeps the picker in step.
    pub fn start_provider_check(&mut self, daemon: Daemon, profile: &str, job_id: String) {
        self.provider_check = Some(ProviderCheck {
            daemon,
            profile: profile.to_owned(),
            job_id: Some(job_id),
            state: VerifyState::Running,
        });
        self.sync_provider_picker(daemon);
        self.touch();
    }

    /// records an immediate failure to start verification for a saved profile.
    pub fn fail_provider_check(&mut self, daemon: Daemon, profile: &str, error: impl Into<String>) {
        self.provider_check = Some(ProviderCheck {
            daemon,
            profile: profile.to_owned(),
            job_id: None,
            state: VerifyState::Failed(error.into()),
        });
        self.sync_provider_picker(daemon);
        self.touch();
    }

    /// records a completed verification for the saved profile.
    pub fn provider_verify_done(&mut self, job_id: &str, models: &[String], latency_ms: u64) {
        let Some((daemon, profile)) = self.pending_check(job_id) else {
            return;
        };
        if let Some(check) = self.provider_check.as_mut() {
            check.state = VerifyState::Ok {
                models: models.to_vec(),
                latency_ms,
            };
            check.job_id = None;
        }
        self.sync_provider_picker(daemon);
        self.tab_mut().push(
            Role::System,
            format!(
                "provider verified: {profile} \u{00b7} {} model(s): {}",
                models.len(),
                models.join(", ")
            ),
        );
        self.touch();
    }

    /// records a failed verification for the saved profile.
    pub fn provider_verify_error(&mut self, job_id: &str, error: impl Into<String>) {
        let Some((daemon, profile)) = self.pending_check(job_id) else {
            return;
        };
        let error = error.into();
        if let Some(check) = self.provider_check.as_mut() {
            check.state = VerifyState::Failed(error.clone());
            check.job_id = None;
        }
        self.sync_provider_picker(daemon);
        self.tab_mut()
            .push(Role::Error, format!("provider {profile}: {error}"));
        self.touch();
    }

    /// the daemon and profile of the pending check matching `job_id`.
    fn pending_check(&self, job_id: &str) -> Option<(Daemon, String)> {
        let check = self
            .provider_check
            .as_ref()
            .filter(|check| check.job_id.as_deref() == Some(job_id))?;
        Some((check.daemon, check.profile.clone()))
    }

    /// rebuilds an open provider picker with the current verification status row, keeping
    /// the selected profile where it still exists.
    fn sync_provider_picker(&mut self, daemon: Daemon) {
        let open = self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.kind == PickerKind::Provider)
            && self.pending_daemon == Some(daemon);
        if !open {
            return;
        }
        let selected = self
            .picker
            .as_ref()
            .and_then(|picker| picker.items.get(picker.selected))
            .map(|item| item.id.clone())
            .unwrap_or_default();
        self.open_provider_picker(daemon);
        if let Some(picker) = self.picker.as_mut() {
            if let Some(index) = picker
                .items
                .iter()
                .position(|item| !item.id.is_empty() && item.id == selected)
            {
                picker.selected = index;
            }
        }
    }

    /// stores the keys the local daemon reported.
    pub fn set_keys(&mut self, keys: Vec<KeyItem>) {
        self.keys = keys;
        self.touch();
    }

    /// opens the key manager picker.
    pub fn open_key_picker(&mut self) {
        let mut items: Vec<PickerItem> = self
            .keys
            .iter()
            .map(|key| PickerItem {
                id: key.name.clone(),
                label: key.summary(),
            })
            .collect();
        items.push(PickerItem {
            id: "__add__".to_owned(),
            label: "+ add key".to_owned(),
        });
        self.pending_key_scope = None;
        self.open_picker(PickerKind::Key, "managed keys", items);
    }

    /// opens the ssh/gpg dropdown over the key form.
    pub fn open_key_kind_picker(&mut self) {
        let current = self
            .key_form
            .as_ref()
            .map(|form| form.kind.clone())
            .unwrap_or_default();
        let items = ["ssh", "gpg"]
            .into_iter()
            .map(|kind| PickerItem {
                id: kind.to_owned(),
                label: if kind == current {
                    format!("\u{25cf} {kind}")
                } else {
                    format!("\u{25cb} {kind}")
                },
            })
            .collect();
        self.open_picker(PickerKind::KeyKind, "key kind", items);
    }

    /// opens the key selection picker for one group or project scope. keeping the current
    /// selection index lets a key be toggled without the cursor jumping back to the top.
    pub fn open_key_select_picker(&mut self, scope: &str) {
        let previous_selected = self
            .picker
            .as_ref()
            .filter(|picker| {
                picker.kind == PickerKind::KeySelect
                    && self.pending_key_scope.as_deref() == Some(scope)
            })
            .map_or(0, |picker| picker.selected);
        let items: Vec<PickerItem> = self
            .keys
            .iter()
            .map(|key| PickerItem {
                id: key.name.clone(),
                label: key.selection_summary(scope),
            })
            .collect();
        self.pending_key_scope = Some(scope.to_owned());
        self.open_picker(
            PickerKind::KeySelect,
            format!("keys \u{00b7} {scope}"),
            items,
        );
        if let Some(picker) = self.picker.as_mut() {
            picker.selected = previous_selected.min(picker.items.len().saturating_sub(1));
        }
    }

    /// the keys currently selected for one scope, in name order.
    #[must_use]
    pub fn selected_keys_for(&self, scope: &str) -> Vec<String> {
        let mut selected: Vec<String> = self
            .keys
            .iter()
            .filter(|key| key.scopes.iter().any(|chosen| chosen == scope))
            .map(|key| key.name.clone())
            .collect();
        selected.sort();
        selected
    }

    /// stores the provider list one daemon reported.
    pub fn set_providers(&mut self, daemon: Daemon, list: ProviderList) {
        self.providers.insert(daemon, list);
        self.touch();
    }

    /// opens the provider manager picker for `daemon`.
    pub fn open_provider_picker(&mut self, daemon: Daemon) {
        let list = self.providers.get(&daemon).cloned().unwrap_or_default();
        let active = list.active.clone();
        let mut items: Vec<PickerItem> = Vec::new();
        if let Some(check) = self
            .provider_check
            .as_ref()
            .filter(|check| check.daemon == daemon)
        {
            items.push(PickerItem {
                id: String::new(),
                label: check.status_label(),
            });
        }
        if let Some(error) = &list.error {
            items.push(PickerItem {
                id: String::new(),
                label: format!("  error: {error}"),
            });
        }
        items.extend(list.profiles.iter().map(|profile| PickerItem {
            id: profile.id.clone(),
            label: format!(
                "{} {}",
                if profile.id == active {
                    "\u{25cf}"
                } else {
                    "\u{25cb}"
                },
                profile.summary()
            ),
        }));
        items.push(PickerItem {
            id: "__add__".to_owned(),
            label: "+ add provider".to_owned(),
        });
        self.pending_daemon = Some(daemon);
        self.pending_group = None;
        self.open_picker(
            PickerKind::Provider,
            format!("providers \u{00b7} {}", daemon.name()),
            items,
        );
    }

    /// opens the rig provider chooser over the provider form.
    pub fn open_provider_select(&mut self, daemon: Daemon) {
        let list = self.providers.get(&daemon).cloned().unwrap_or_default();
        let items: Vec<PickerItem> = list
            .supported
            .iter()
            .map(|provider| PickerItem {
                id: provider.selection.clone(),
                label: if provider.requires_credential {
                    format!("{} (key required)", provider.selection)
                } else {
                    provider.selection.clone()
                },
            })
            .collect();
        self.pending_daemon = Some(daemon);
        self.open_picker(PickerKind::ProviderSelect, "rig providers", items);
    }

    /// opens a picker over the interface, replacing any that is already up.
    pub fn open_picker(
        &mut self,
        kind: PickerKind,
        title: impl Into<String>,
        items: Vec<PickerItem>,
    ) {
        let selected = items
            .iter()
            .position(|item| !item.id.is_empty())
            .unwrap_or(0);
        self.picker = Some(Picker {
            kind,
            title: title.into(),
            items,
            selected,
        });
        self.touch();
    }

    /// the attachment the composer still names, if any. the preview shows what will be
    /// sent, so it cannot outlive the text it was read from: a picture left on screen after
    /// the message went is a picture attached to nothing.
    pub fn shown_attachment(&mut self) -> Option<&mut Attachment> {
        let wanted = attachment_paths(&self.tab().input_text());
        self.tab_mut()
            .attachments
            .iter_mut()
            .rev()
            .find(|held| wanted.contains(&held.path))
    }

    /// keeps attachments in step with the image paths in the composer, so the operator
    /// just types a filename rather than running a command.
    fn refresh_attachments(&mut self) {
        let text = self.tab().input_text();
        let wanted = attachment_paths(&text);
        let Self {
            tabs,
            active,
            image_picker,
            ..
        } = self;
        let index = (*active).min(tabs.len().saturating_sub(1));
        let Some(tab) = tabs.get_mut(index) else {
            return;
        };
        tab.attachments.retain(|held| wanted.contains(&held.path));
        for path in wanted {
            if tab.attachments.iter().any(|held| held.path == path) {
                continue;
            }
            if let Some(attachment) = load_attachment(&path, image_picker.as_ref()) {
                tab.attachments.push(attachment);
            }
        }
    }

    /// keys belong to the confirm while it is up, so nothing else can happen under it.
    fn on_confirm_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Char('y' | 'Y') => {
                self.confirm = None;
                self.touch();
                Action::CloseTab
            }
            KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                self.confirm = None;
                self.touch();
                Action::None
            }
            _ => Action::None,
        }
    }

    /// closing a tab that holds work asks first; an untouched tab just goes.
    fn request_close(&mut self) -> Action {
        if !self.tab().has_content() {
            return Action::CloseTab;
        }
        let name = tab_names(&self.tabs)
            .get(self.active)
            .cloned()
            .unwrap_or_default();
        self.confirm = Some(format!("close {name}?"));
        self.touch();
        Action::None
    }

    /// keys belong to the picker while it is open, so the composer never sees them.
    /// takes the picker's current selection, closing it either way.
    fn pick_selected(&mut self) -> Action {
        let picked = self.picker.as_ref().and_then(|picker| {
            let item = picker.items.get(picker.selected)?;
            Some((picker.kind, item.id.clone()))
        });
        self.picker = None;
        self.touch();
        picked.map_or(Action::None, |(kind, id)| match kind {
            PickerKind::Resume => Action::ResumePicked(id),
            PickerKind::Effort => Action::EffortPicked(id),
            PickerKind::Provider if id == "__add__" => {
                let daemon = self.pending_daemon.unwrap_or_else(|| self.tab().daemon);
                let list = self.providers.get(&daemon).cloned().unwrap_or_default();
                let mut form = ProviderForm::new(daemon);
                if let Some(openai) = list.supported.first() {
                    // keep the default openai profile when the list has it; otherwise take
                    // the first provider rig supports so the form is always saveable.
                    let preferred = list.supported("openai/openai").unwrap_or(openai);
                    apply_provider_defaults(&mut form, preferred, None);
                }
                self.provider_form = Some(form);
                self.touch();
                Action::None
            }
            PickerKind::Provider => {
                let daemon = self.pending_daemon.unwrap_or_else(|| self.tab().daemon);
                let item = self
                    .providers
                    .get(&daemon)
                    .and_then(|list| list.profile(&id))
                    .cloned();
                if let Some(item) = item {
                    self.provider_form = Some(ProviderForm::from_item(daemon, &item));
                    self.touch();
                }
                Action::None
            }
            PickerKind::ProviderSelect => {
                let daemon = self.pending_daemon.unwrap_or_else(|| self.tab().daemon);
                let list = self.providers.get(&daemon).cloned().unwrap_or_default();
                let supported = list.supported(&id).cloned();
                let previous = self
                    .provider_form
                    .as_ref()
                    .and_then(|form| list.supported(&form.selection()).cloned());
                if let (Some(form), Some(supported)) = (self.provider_form.as_mut(), supported) {
                    apply_provider_defaults(form, &supported, previous.as_ref());
                }
                self.touch();
                Action::None
            }
            PickerKind::KeyKind => {
                if let Some(form) = self.key_form.as_mut() {
                    form.kind = id;
                    form.error = None;
                    self.touch();
                }
                Action::None
            }
            PickerKind::KeySelect => Action::None,
            PickerKind::Key if id == "__add__" => {
                self.key_form = Some(KeyForm::new());
                self.touch();
                Action::None
            }
            PickerKind::Key => {
                let item = self.keys.iter().find(|key| key.name == id).cloned();
                if let Some(item) = item {
                    self.key_form = Some(KeyForm::from_item(&item));
                    self.touch();
                }
                Action::None
            }
            PickerKind::Project if id == "__add__" => {
                let daemon = self.pending_daemon.unwrap_or_else(|| self.tab().daemon);
                self.project_form = Some(ProjectForm {
                    daemon,
                    group: self.pending_group.clone().unwrap_or_default(),
                    field: 0,
                    ..ProjectForm::default()
                });
                self.touch();
                Action::None
            }
            PickerKind::Project => {
                let daemon = self.pending_daemon.unwrap_or_else(|| self.tab().daemon);
                Action::ProjectPicked(daemon, id)
            }
            PickerKind::Group => {
                let Some((daemon, rest)) = parse_host_id(&id) else {
                    return Action::None;
                };
                if rest == "__new__" {
                    self.group_form = Some(GroupForm {
                        daemon,
                        ..GroupForm::default()
                    });
                    self.touch();
                } else {
                    self.open_project_picker(daemon, &rest);
                }
                Action::None
            }
        })
    }

    /// a click on a picker row chooses that row.
    pub fn pick_at(&mut self, index: usize) -> Action {
        if let Some(picker) = self.picker.as_mut() {
            if picker
                .items
                .get(index)
                .is_some_and(|item| !item.id.is_empty())
            {
                picker.selected = index;
            }
        }
        self.pick_selected()
    }

    /// keys while the queue has focus: move, edit, drop, take everything back.
    fn on_queue_key(&mut self, key: KeyEvent) -> Action {
        let tab = self.tab_mut();
        let count = tab.queued.len();
        match key.code {
            KeyCode::Up => {
                if let Some(index) = tab.queue_focus {
                    tab.queue_focus = Some(index.saturating_sub(1));
                }
                tab.touch();
                Action::None
            }
            KeyCode::Down => {
                if let Some(index) = tab.queue_focus {
                    tab.queue_focus = Some(index.saturating_add(1).min(count.saturating_sub(1)));
                }
                tab.touch();
                Action::None
            }
            KeyCode::Enter => tab.queue_focus.map_or(Action::None, Action::QueueEdit),
            KeyCode::Delete | KeyCode::Backspace => {
                tab.queue_focus.map_or(Action::None, Action::QueueDrop)
            }
            KeyCode::Char('a') => Action::Dequeue,
            KeyCode::Esc => {
                tab.queue_focus = None;
                tab.touch();
                Action::None
            }
            _ => Action::None,
        }
    }

    /// puts one queued message in the composer, replacing what is there: this is the
    /// message being edited, not an addition to whatever was already typed. the queue then
    /// lets go of the cursor, so enter sends instead of taking the next one back.
    pub fn edit_queued(&mut self, text: &str) {
        let tab = self.tab_mut();
        tab.set_input(text);
        tab.queue_focus = None;
    }

    /// the open picker's text area and the index of its first visible row, so a click can
    /// be mapped to an item without the caller repeating the layout.
    #[must_use]
    pub fn picker_text_area(
        &self,
        area: ratatui::layout::Rect,
    ) -> Option<(ratatui::layout::Rect, usize)> {
        crate::ui::picker_text_area(self, area)
    }

    /// the name shown for a tab, scrolled by `offset` when it does not fit `cap` columns.
    /// only the tab being looked at scrolls, and only when it has to.
    #[must_use]
    pub fn tab_name(&self, index: usize, cap: usize, offset: usize) -> Option<String> {
        let names = tab_names(&self.tabs);
        let name = names.get(index)?;
        if name.chars().count() <= cap {
            return Some(name.clone());
        }
        if self.marquee_tab != Some(index) {
            return Some(name.clone());
        }
        Some(scrolled(name, offset, cap))
    }

    /// the tab the marquee follows: the one under the pointer, or the active one.
    #[must_use]
    pub fn marquee_target(&self) -> Option<usize> {
        self.hovered_tab
            .or(Some(self.active))
            .filter(|index| *index < self.tabs.len())
    }

    /// advances the marquee, and says whether the strip has to be drawn again. `room` is how
    /// many cells the target tab's name may occupy, which the strip decides: the number and
    /// the spinner in front of it are not the name's space.
    pub fn advance_marquee(&mut self, room: usize) -> bool {
        let names = tab_names(&self.tabs);
        let Some(index) = self.marquee_target() else {
            return false;
        };
        if names.get(index).map_or(0, |name| name.chars().count()) <= room {
            // nothing to scroll here: park it so another tab can start from the top.
            let changed = self.marquee_tab.take().is_some() || self.marquee != 0;
            self.marquee = 0;
            return changed;
        }
        if self.marquee_tab != Some(index) {
            self.marquee_tab = Some(index);
            self.marquee = 0;
            return true;
        }
        self.marquee = self.marquee.wrapping_add(1);
        true
    }

    /// the tab under the pointer, if any.
    pub fn hover(&mut self, tab: Option<usize>) {
        if self.hovered_tab != tab {
            self.hovered_tab = tab;
            self.marquee = 0;
            self.touch();
        }
    }

    /// puts the queue under the cursor, on its last message.
    pub fn focus_queue(&mut self) {
        let tab = self.tab_mut();
        if !tab.queued.is_empty() {
            tab.queue_focus = Some(tab.queued.len().saturating_sub(1));
            tab.touch();
        }
    }

    fn on_picker_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Up => {
                if let Some(picker) = self.picker.as_mut() {
                    picker.selected = previous_selectable(picker, picker.selected);
                }
                self.touch();
                Action::None
            }
            KeyCode::Down => {
                if let Some(picker) = self.picker.as_mut() {
                    picker.selected = next_selectable(picker, picker.selected);
                }
                self.touch();
                Action::None
            }
            KeyCode::Enter => {
                let key_select = self.picker.as_ref().and_then(|picker| {
                    if picker.kind != PickerKind::KeySelect {
                        return None;
                    }
                    let scope = self.pending_key_scope.clone()?;
                    let item = picker.items.get(picker.selected)?;
                    (!item.id.is_empty()).then(|| (scope, item.id.clone()))
                });
                if let Some((scope, name)) = key_select {
                    let mut names = self.selected_keys_for(&scope);
                    if let Some(index) = names.iter().position(|selected| selected == &name) {
                        names.remove(index);
                    } else {
                        names.push(name);
                        names.sort();
                    }
                    self.touch();
                    return Action::KeySelect(scope, names);
                }
                let heading = self.picker.as_ref().is_some_and(|picker| {
                    picker
                        .items
                        .get(picker.selected)
                        .is_none_or(|item| item.id.is_empty())
                });
                if heading {
                    Action::None
                } else {
                    self.pick_selected()
                }
            }
            KeyCode::Char('a')
                if key.modifiers == KeyModifiers::NONE
                    && self
                        .picker
                        .as_ref()
                        .is_some_and(|picker| picker.kind == PickerKind::Provider) =>
            {
                let chosen = self.picker.as_ref().and_then(|picker| {
                    let item = picker.items.get(picker.selected)?;
                    (!item.id.is_empty() && item.id != "__add__").then(|| item.id.clone())
                });
                if let Some(id) = chosen {
                    let daemon = self.pending_daemon.unwrap_or_else(|| self.tab().daemon);
                    self.picker = None;
                    self.touch();
                    return Action::ProviderActivate(daemon, id);
                }
                Action::None
            }
            KeyCode::Char('n')
                if key.modifiers == KeyModifiers::NONE
                    && self
                        .picker
                        .as_ref()
                        .is_some_and(|picker| picker.kind == PickerKind::Key) =>
            {
                self.picker = None;
                self.key_form = Some(KeyForm::new());
                self.touch();
                Action::None
            }
            KeyCode::Char('d')
                if key.modifiers == KeyModifiers::NONE
                    && self
                        .picker
                        .as_ref()
                        .is_some_and(|picker| picker.kind == PickerKind::Key) =>
            {
                let chosen = self.picker.as_ref().and_then(|picker| {
                    let item = picker.items.get(picker.selected)?;
                    (!item.id.is_empty() && item.id != "__add__").then(|| item.id.clone())
                });
                if let Some(name) = chosen {
                    self.picker = None;
                    self.touch();
                    return Action::KeyDelete(name);
                }
                Action::None
            }
            KeyCode::Char('n')
                if key.modifiers == KeyModifiers::NONE
                    && self
                        .picker
                        .as_ref()
                        .is_some_and(|picker| picker.kind == PickerKind::Provider) =>
            {
                let daemon = self.pending_daemon.unwrap_or_else(|| self.tab().daemon);
                self.picker = None;
                self.provider_form = Some(ProviderForm::new(daemon));
                self.touch();
                Action::None
            }
            KeyCode::Char('d')
                if key.modifiers == KeyModifiers::NONE
                    && self
                        .picker
                        .as_ref()
                        .is_some_and(|picker| picker.kind == PickerKind::Provider) =>
            {
                let chosen = self.picker.as_ref().and_then(|picker| {
                    let item = picker.items.get(picker.selected)?;
                    (!item.id.is_empty() && item.id != "__add__").then(|| item.id.clone())
                });
                if let Some(id) = chosen {
                    let daemon = self.pending_daemon.unwrap_or_else(|| self.tab().daemon);
                    self.picker = None;
                    self.touch();
                    return Action::ProviderDelete(daemon, id);
                }
                Action::None
            }
            KeyCode::Char('k')
                if key.modifiers == KeyModifiers::NONE
                    && self.picker.as_ref().is_some_and(|picker| {
                        matches!(picker.kind, PickerKind::Group | PickerKind::Project)
                    }) =>
            {
                let target = self.picker.as_ref().and_then(|picker| {
                    let item = picker.items.get(picker.selected)?;
                    if item.id.is_empty() || item.id == "__add__" {
                        return None;
                    }
                    if picker.kind == PickerKind::Group {
                        let (_, group) = parse_host_id(&item.id)?;
                        (group != "__new__").then(|| format!("group:{group}"))
                    } else {
                        Some(format!("project:{}", item.id))
                    }
                });
                if let Some(scope) = target {
                    self.open_key_select_picker(&scope);
                }
                Action::None
            }
            KeyCode::Char('c')
                if key.modifiers == KeyModifiers::NONE
                    && self.picker.as_ref().is_some_and(|picker| {
                        matches!(picker.kind, PickerKind::Group | PickerKind::Project)
                    }) =>
            {
                let daemon = self
                    .picker
                    .as_ref()
                    .and_then(|picker| {
                        if picker.kind == PickerKind::Group {
                            picker
                                .items
                                .get(picker.selected)
                                .and_then(|item| parse_host_id(&item.id))
                                .map(|(daemon, _)| daemon)
                        } else {
                            self.pending_daemon
                        }
                    })
                    .unwrap_or_else(|| self.tab().daemon);
                if daemon != Daemon::Local {
                    return Action::None;
                }
                self.picker = None;
                self.group_form = Some(GroupForm {
                    daemon,
                    ..GroupForm::default()
                });
                self.touch();
                Action::None
            }
            KeyCode::Char('d')
                if key.modifiers == KeyModifiers::NONE
                    && self.picker.as_ref().is_some_and(|picker| {
                        matches!(picker.kind, PickerKind::Project | PickerKind::Group)
                    }) =>
            {
                let chosen = self.picker.as_ref().and_then(|picker| {
                    let item = picker.items.get(picker.selected)?;
                    if item.id.is_empty() || item.id == "__add__" {
                        return None;
                    }
                    Some((picker.kind, item.id.clone()))
                });
                if let Some((kind, raw)) = chosen {
                    let (daemon, key, name, is_group) = if kind == PickerKind::Group {
                        let Some((daemon, group)) = parse_host_id(&raw) else {
                            return Action::None;
                        };
                        if group == "__new__" {
                            return Action::None;
                        }
                        (daemon, group.clone(), group, true)
                    } else {
                        let daemon = self.pending_daemon.unwrap_or_else(|| self.tab().daemon);
                        let name = raw.rsplit('/').next().unwrap_or_default().to_owned();
                        (daemon, raw, name, false)
                    };
                    if daemon != Daemon::Local {
                        return Action::None;
                    }
                    self.delete_confirm = Some(DeleteConfirm {
                        daemon,
                        key,
                        name,
                        is_group,
                        typed: String::new(),
                        error: None,
                    });
                    self.touch();
                }
                Action::None
            }
            KeyCode::Esc => {
                if self
                    .picker
                    .as_ref()
                    .is_some_and(|picker| picker.kind == PickerKind::KeyKind)
                {
                    self.picker = None;
                    self.touch();
                    return Action::None;
                }
                if self
                    .picker
                    .as_ref()
                    .is_some_and(|picker| picker.kind == PickerKind::KeySelect)
                {
                    self.pending_key_scope = None;
                    if let Some(group) = self.pending_group.clone() {
                        self.open_project_picker(Daemon::Local, &group);
                    } else {
                        self.open_group_picker();
                    }
                    return Action::None;
                }
                if self
                    .picker
                    .as_ref()
                    .is_some_and(|picker| picker.kind == PickerKind::ProviderSelect)
                {
                    self.picker = None;
                    self.touch();
                    return Action::None;
                }
                if self
                    .picker
                    .as_ref()
                    .is_some_and(|picker| picker.kind == PickerKind::Project)
                {
                    self.open_group_picker();
                    return Action::None;
                }
                self.picker = None;
                self.pending_group = None;
                self.pending_daemon = None;
                self.project_form = None;
                self.group_form = None;
                self.delete_confirm = None;
                self.touch();
                Action::None
            }
            _ => Action::None,
        }
    }

    /// keys while the add/edit-key form is open.
    fn on_key_form_key(&mut self, key: KeyEvent) -> Action {
        let field = self.key_form.as_ref().map(|form| form.field);
        let Some(field) = field else {
            return Action::None;
        };
        match key.code {
            KeyCode::Esc => {
                self.key_form = None;
                self.open_key_picker();
                Action::None
            }
            KeyCode::Tab | KeyCode::Down => {
                if let Some(form) = self.key_form.as_mut() {
                    form.field = form.field.saturating_add(1) % KeyForm::FIELD_COUNT;
                    form.error = None;
                }
                self.touch();
                Action::None
            }
            KeyCode::Up | KeyCode::BackTab => {
                if let Some(form) = self.key_form.as_mut() {
                    form.field = form
                        .field
                        .checked_sub(1)
                        .unwrap_or(KeyForm::FIELD_COUNT - 1);
                    form.error = None;
                }
                self.touch();
                Action::None
            }
            KeyCode::Enter | KeyCode::Char(' ') if field == 1 => {
                self.open_key_kind_picker();
                Action::None
            }
            KeyCode::Enter
                if field == 2
                    && (key.modifiers.contains(KeyModifiers::SHIFT) || self.shift_held) =>
            {
                if let Some(form) = self.key_form.as_mut() {
                    form.key.push('\n');
                    form.error = None;
                }
                self.touch();
                Action::None
            }
            KeyCode::Backspace => {
                if let Some(form) = self.key_form.as_mut() {
                    edit_key_field(form, None);
                    form.error = None;
                }
                self.touch();
                Action::None
            }
            KeyCode::Char(c) => {
                if field == 1 {
                    return Action::None;
                }
                if let Some(form) = self.key_form.as_mut() {
                    edit_key_field(form, Some(c));
                    form.error = None;
                }
                self.touch();
                Action::None
            }
            KeyCode::Enter => {
                let Some(form) = self.key_form.as_mut() else {
                    return Action::None;
                };
                let name = form.name.trim().to_owned();
                if name.is_empty()
                    || !name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
                {
                    form.error =
                        Some("name must be letters, digits, dot, dash or underscore".to_owned());
                    self.touch();
                    return Action::None;
                }
                if !matches!(form.kind.trim(), "ssh" | "gpg") {
                    form.error = Some("kind must be ssh or gpg".to_owned());
                    self.touch();
                    return Action::None;
                }
                if form.editing.is_empty() && form.key.trim().is_empty() {
                    form.error = Some("key material or key file is required".to_owned());
                    self.touch();
                    return Action::None;
                }
                let submitted = Box::new(form.clone());
                self.key_form = None;
                self.touch();
                Action::KeySave(submitted)
            }
            _ => Action::None,
        }
    }

    /// keys while the add/edit-provider form is open.
    fn on_provider_form_key(&mut self, key: KeyEvent) -> Action {
        let Some(form) = self.provider_form.as_mut() else {
            return Action::None;
        };
        match key.code {
            KeyCode::Esc => {
                let daemon = form.daemon;
                self.provider_form = None;
                self.open_provider_picker(daemon);
                Action::None
            }
            KeyCode::Tab | KeyCode::Down => {
                form.field = form.field.saturating_add(1) % ProviderForm::FIELD_COUNT;
                form.error = None;
                self.touch();
                Action::None
            }
            KeyCode::Up | KeyCode::BackTab => {
                form.field = form
                    .field
                    .checked_sub(1)
                    .unwrap_or(ProviderForm::FIELD_COUNT - 1);
                form.error = None;
                self.touch();
                Action::None
            }
            KeyCode::Backspace => {
                edit_provider_field(form, None);
                self.touch();
                Action::None
            }
            KeyCode::Char(c) => {
                edit_provider_field(form, Some(c));
                form.error = None;
                self.touch();
                Action::None
            }
            KeyCode::Enter => {
                if form.field == 1 {
                    let daemon = form.daemon;
                    self.open_provider_select(daemon);
                    return Action::None;
                }
                let id = form.id.trim().to_owned();
                if id.is_empty()
                    || !id
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
                {
                    form.error =
                        Some("name must be letters, digits, dot, dash or underscore".to_owned());
                    self.touch();
                    return Action::None;
                }
                if form.vendor.trim().is_empty() {
                    form.error = Some("choose a rig provider".to_owned());
                    self.touch();
                    return Action::None;
                }
                let submitted = Box::new(form.clone());
                self.provider_form = None;
                self.touch();
                Action::ProviderSave(submitted)
            }
            _ => Action::None,
        }
    }

    /// keys while the add-project form is open.
    fn on_project_form_key(&mut self, key: KeyEvent) -> Action {
        let Some(form) = self.project_form.as_mut() else {
            return Action::None;
        };
        match key.code {
            KeyCode::Esc => {
                self.project_form = None;
                self.pending_group = None;
                self.pending_daemon = None;
                self.touch();
                Action::None
            }
            KeyCode::Tab | KeyCode::Down | KeyCode::Up => {
                form.field = form.field.saturating_add(1).checked_rem(2).unwrap_or(0);
                form.error = None;
                self.touch();
                Action::None
            }
            KeyCode::Backspace => {
                let target = if form.field == 0 {
                    &mut form.name
                } else {
                    &mut form.url
                };
                target.pop();
                form.error = None;
                self.touch();
                Action::None
            }
            KeyCode::Char(c) => {
                let target = if form.field == 0 {
                    &mut form.name
                } else {
                    &mut form.url
                };
                target.push(c);
                form.error = None;
                self.touch();
                Action::None
            }
            KeyCode::Enter => {
                let name = form.name.trim().to_owned();
                let url = form.url.trim().to_owned();
                if name.is_empty() || name.contains('/') {
                    form.error = Some("enter a plain project name".to_owned());
                    self.touch();
                    return Action::None;
                }
                let daemon = form.daemon;
                let group = form.group.clone();
                self.project_form = None;
                self.touch();
                Action::ProjectAdd {
                    daemon,
                    group,
                    name,
                    url,
                }
            }
            _ => Action::None,
        }
    }

    /// keys while the create-group form is open.
    fn on_group_form_key(&mut self, key: KeyEvent) -> Action {
        let Some(form) = self.group_form.as_mut() else {
            return Action::None;
        };
        match key.code {
            KeyCode::Esc => {
                self.group_form = None;
                self.open_group_picker();
                Action::None
            }
            KeyCode::Backspace => {
                form.name.pop();
                form.error = None;
                self.touch();
                Action::None
            }
            KeyCode::Char(c) => {
                form.name.push(c);
                form.error = None;
                self.touch();
                Action::None
            }
            KeyCode::Enter => {
                let name = form.name.trim().to_owned();
                if name.is_empty() || name.contains('/') {
                    form.error = Some("enter a plain group name".to_owned());
                    self.touch();
                    return Action::None;
                }
                let daemon = form.daemon;
                self.group_form = None;
                self.touch();
                Action::GroupAdd(daemon, name)
            }
            _ => Action::None,
        }
    }

    /// keys while the typed delete confirmation is open.
    fn on_delete_confirm_key(&mut self, key: KeyEvent) -> Action {
        let Some(confirm) = self.delete_confirm.as_mut() else {
            return Action::None;
        };
        match key.code {
            KeyCode::Esc => {
                self.delete_confirm = None;
                self.touch();
                Action::None
            }
            KeyCode::Backspace => {
                confirm.typed.pop();
                confirm.error = None;
                self.touch();
                Action::None
            }
            KeyCode::Char(c) => {
                confirm.typed.push(c);
                confirm.error = None;
                self.touch();
                Action::None
            }
            KeyCode::Enter => {
                if confirm.typed.trim() != confirm.name {
                    confirm.error = Some(format!("type {} to confirm", confirm.name));
                    self.touch();
                    return Action::None;
                }
                let daemon = confirm.daemon;
                let key = confirm.key.clone();
                let is_group = confirm.is_group;
                self.delete_confirm = None;
                self.picker = None;
                self.touch();
                if is_group {
                    Action::GroupDelete(daemon, key)
                } else {
                    Action::ProjectDelete(daemon, key)
                }
            }
            _ => Action::None,
        }
    }

    /// what a mouse event means.    /// what a mouse event means. the mouse is a shortcut for something a key also does: no
    /// action is reachable only by clicking.
    pub fn on_mouse(&mut self, area: ratatui::layout::Rect, mouse: MouseEvent) -> Action {
        let hit = crate::ui::hit(self, area, mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => match hit {
                Some(crate::ui::Hit::Tab(index)) => Action::SwitchTab(index),
                // the close button closes the tab it belongs to, and the confirm it may
                // raise names the tab under the pointer rather than whatever was active.
                Some(crate::ui::Hit::CloseTab(index)) => {
                    self.switch_tab(index);
                    self.request_close()
                }
                Some(crate::ui::Hit::NewTab) => Action::NewTab,
                Some(crate::ui::Hit::Picker(index)) => self.pick_at(index),
                // a press on the bar grabs it where it was pressed, and holding drags it.
                Some(crate::ui::Hit::Scrollbar) => {
                    self.scrollbar_hovered = true;
                    self.dragging = true;
                    self.scroll_to(area, mouse.row);
                    Action::None
                }
                _ => Action::None,
            },
            // the thumb follows the pointer until the button is released.
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {
                self.scroll_to(area, mouse.row);
                Action::None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.dragging = false;
                Action::None
            }
            // a middle click closes the tab it lands on, as a browser does.
            MouseEventKind::Down(MouseButton::Middle) => match hit {
                Some(crate::ui::Hit::Tab(index) | crate::ui::Hit::CloseTab(index)) => {
                    self.switch_tab(index);
                    Action::CloseTab
                }
                _ => Action::None,
            },
            MouseEventKind::Moved => {
                // hovering the bar keeps it up, so it can be grabbed at all, and keeps it up
                // for as long as the pointer is on it rather than for the hold after the
                // last scroll.
                let on_bar = hit == Some(crate::ui::Hit::Scrollbar);
                if on_bar {
                    self.tab_mut().scrolled();
                }
                if self.scrollbar_hovered != on_bar {
                    self.scrollbar_hovered = on_bar;
                    self.touch();
                }
                let tab = match hit {
                    Some(crate::ui::Hit::Tab(index) | crate::ui::Hit::CloseTab(index)) => {
                        Some(index)
                    }
                    _ => None,
                };
                self.hover(tab);
                Action::None
            }
            MouseEventKind::ScrollUp if hit == Some(crate::ui::Hit::Transcript) => {
                self.tab_mut().scroll_by(-WHEEL_STEP);
                Action::None
            }
            MouseEventKind::ScrollDown if hit == Some(crate::ui::Hit::Transcript) => {
                self.tab_mut().scroll_by(WHEEL_STEP);
                Action::None
            }
            _ => Action::None,
        }
    }

    /// opens the terminal view over `id`, sized to the body of the last frame.
    pub fn open_term(&mut self, id: impl Into<String>, cols: u16, rows: u16) {
        self.term = Some(crate::term::TermView::new(id, cols, rows));
        self.touch();
    }

    /// keys go to the shell while a terminal is open. ctrl+d leaves it: the shell goes with
    /// it, which is what makes leaving the terminal one keystroke and no command.
    fn on_term_key(key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('d' | 'D')) {
            return Action::TermClose;
        }
        crate::term::encode_key(&key).map_or(Action::None, Action::TermInput)
    }

    /// routes pasted text: the key form's material box takes it whole, including newlines.
    pub fn on_paste(&mut self, text: &str) -> Action {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if let Some(form) = self.key_form.as_mut() {
            match form.field {
                0 if form.editing.is_empty() => {
                    form.name.push_str(&text.replace('\n', ""));
                    form.error = None;
                }
                2 => {
                    form.key.push_str(text.trim_end_matches('\n'));
                    form.error = None;
                }
                _ => {}
            }
            self.touch();
            return Action::None;
        }
        if self.picker.is_none()
            && self.provider_form.is_none()
            && self.project_form.is_none()
            && self.group_form.is_none()
            && self.term.is_none()
        {
            self.tab_mut().insert_input(&text);
        }
        Action::None
    }

    /// routes one key press to the open overlay, the composer or the tab keys.
    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if self.clone.is_some() || self.handover.is_some() {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            if ctrl && matches!(key.code, KeyCode::Char('c' | 'C')) {
                return Action::Quit;
            }
            return Action::None;
        }
        if self.confirm.is_some() {
            return self.on_confirm_key(key);
        }
        if self.group_form.is_some() {
            return self.on_group_form_key(key);
        }
        if self.delete_confirm.is_some() {
            return self.on_delete_confirm_key(key);
        }
        if self.project_form.is_some() {
            return self.on_project_form_key(key);
        }
        if self.picker.is_some() {
            return self.on_picker_key(key);
        }
        if self.provider_form.is_some() {
            return self.on_provider_form_key(key);
        }
        if self.key_form.is_some() {
            return self.on_key_form_key(key);
        }
        if self.tab().queue_focus.is_some() {
            return self.on_queue_key(key);
        }
        // a terminal takes every key: the shell is what the operator is typing into.
        if self.term.is_some() {
            return Self::on_term_key(key);
        }

        // the terminal reports the shift key on its own, so its state is known even when it
        // cannot put the modifier in the enter event.
        if let KeyCode::Modifier(modifier) = key.code {
            let down = key.kind != KeyEventKind::Release;
            match modifier {
                ModifierKeyCode::LeftShift | ModifierKeyCode::RightShift => {
                    self.shift_held = down;
                }
                ModifierKeyCode::LeftControl | ModifierKeyCode::RightControl => {
                    self.ctrl_held = down;
                }
                _ => {}
            }
            return Action::None;
        }
        // a release carries no new intent, and acting on one would type every key twice.
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // a newline without sending: shift+enter and ctrl+j, which is what pi binds. alt is
        // not a newline alias any more: it carries the queue keys below.
        let enter = matches!(key.code, KeyCode::Enter | KeyCode::Char('\r'));
        // a terminal that loses a release must not leave a modifier stuck down, or enter
        // would stop sending for the rest of the session.
        if !enter {
            if !shift {
                self.shift_held = false;
            }
            if !ctrl {
                self.ctrl_held = false;
            }
        }
        let newline = shift || (self.shift_held && enter) || (self.ctrl_held && enter);

        if ctrl {
            return match key.code {
                KeyCode::Char('c' | 'd') => Action::Quit,
                // plain ctrl+n / ctrl+w, with the shifted forms accepted as aliases.
                KeyCode::Char('n' | 'N' | 't' | 'T') => Action::NewTab,
                // hand the active project over, or bring it back when it is handed over.
                KeyCode::Char('h' | 'H') => Action::ToggleHandover,
                // the single local project picker.
                KeyCode::Char('p' | 'P') => Action::OpenProjects,
                KeyCode::Char('-' | 'z') => {
                    self.tab_mut().undo();
                    Action::None
                }
                KeyCode::Char('w' | 'W') => self.request_close(),
                // every line of every tool output, or only their tails.
                KeyCode::Char('x') => {
                    self.tab_mut().toggle_expand();
                    Action::None
                }
                KeyCode::Char(digit @ '1'..='9') => {
                    Action::SwitchTab((digit as usize).saturating_sub('1' as usize))
                }
                // a new line, not a send: ctrl+enter, or ctrl+j which some terminals report
                // as a bare newline and others as the key.
                KeyCode::Enter | KeyCode::Char('\n' | '\r' | 'j') => {
                    self.tab_mut().insert_newline()
                }
                // everything else, including ctrl+u, is the editor's: its own key map
                // already binds ctrl+u to kill-to-line-start.
                _ => {
                    self.tab_mut().edit(key);
                    Action::None
                }
            };
        }

        match key.code {
            KeyCode::Tab => {
                let levels = self.effort_levels(self.tab());
                let models = self.model_ids();
                let projects = self.project_keys(self.tab().daemon);
                let tab = self.tab_mut();
                if tab.is_project_command() {
                    tab.complete_project(&projects);
                } else if tab.is_effort_command() {
                    tab.complete_effort(&levels);
                } else if tab.is_model_command() {
                    tab.complete_model(&models);
                } else if tab.complete_path() {
                    self.refresh_attachments();
                }
                Action::None
            }
            KeyCode::BackTab => Action::NextTab,
            // alt+enter queues for after this turn; alt+up takes the queue back, as pi
            // binds them.
            KeyCode::Enter | KeyCode::Char('\r') if alt => self.tab_mut().follow_up(),
            KeyCode::Up if alt => Action::QueueFocus,
            // shift+enter makes a new line; enter alone sends.
            // ctrl+j arrives as a bare newline and needs no terminal protocol, so it is the
            // newline that always works. shift+enter joins it.
            KeyCode::Char('\n') => self.tab_mut().insert_newline(),
            KeyCode::Enter | KeyCode::Char('\r') if newline => self.tab_mut().insert_newline(),
            KeyCode::Enter | KeyCode::Char('\r') => self.tab_mut().submit(),
            // up and down walk the prompts this session has sent, the way a shell does. they
            // move the cursor while a draft is multi-line, and only walk history at its top
            // and bottom edges, which is where pi draws the same line. the transcript scrolls
            // on the page keys.
            KeyCode::Up => {
                let tab = self.tab_mut();
                let (_, line, _) = tab.input_lines();
                if line > 0 {
                    tab.edit(key);
                } else {
                    tab.history_previous();
                }
                Action::None
            }
            KeyCode::Down => {
                let tab = self.tab_mut();
                let (lines, line, _) = tab.input_lines();
                if line.saturating_add(1) < lines.len() {
                    tab.edit(key);
                } else {
                    tab.history_next();
                }
                Action::None
            }
            KeyCode::PageUp => {
                let tab = self.tab_mut();
                tab.follow = false;
                tab.scroll = tab.scroll.saturating_sub(PAGE_STEP);
                tab.scrolled();
                Action::None
            }
            KeyCode::PageDown => {
                let tab = self.tab_mut();
                tab.scroll = tab.scroll.saturating_add(PAGE_STEP).min(tab.max_scroll);
                tab.follow = tab.scroll >= tab.max_scroll;
                tab.scrolled();
                Action::None
            }
            KeyCode::Esc => {
                let tab = self.tab_mut();
                tab.status.turn_running = false;
                tab.tool_running = false;
                tab.settle_tool(crate::clock::now());
                tab.touch();
                Action::Cancel
            }
            _ => {
                self.tab_mut().edit(key);
                self.refresh_attachments();
                Action::None
            }
        }
    }
}

fn summarise(args: &Value) -> String {
    for key in ["command", "path", "pattern", "query", "url"] {
        if let Some(value) = args.get(key).and_then(Value::as_str) {
            return value.to_owned();
        }
    }
    String::new()
}

/// the label and edge colour for a role.
#[must_use]
pub fn role_style(role: Role, model: &str) -> (String, Color, Color) {
    let label = match role {
        Role::User => "you".to_owned(),
        // the assistant speaks as whichever model produced it.
        Role::Assistant => {
            if model.is_empty() {
                "assistant".to_owned()
            } else {
                model.to_owned()
            }
        }
        Role::Thinking => "thinking".to_owned(),
        Role::Tool => "tool".to_owned(),
        Role::ToolOutput => "output".to_owned(),
        Role::System => "system".to_owned(),
        Role::Error => "error".to_owned(),
    };
    let edge = match role {
        Role::User => ACCENT,
        Role::Assistant => OK,
        Role::Thinking | Role::System => DIM,
        Role::Tool => Color::Rgb(0xe0, 0xb0, 0x60),
        Role::ToolOutput => FAINT,
        Role::Error => BAD,
    };
    let body = match role {
        Role::User => Color::Rgb(0xe8, 0xf0, 0xff),
        Role::Assistant => Color::Rgb(0xd8, 0xe8, 0xdc),
        Role::Thinking => Color::Rgb(0x8a, 0x93, 0xa0),
        Role::Tool => Color::Rgb(0xd8, 0xc8, 0xa8),
        Role::ToolOutput | Role::System => DIM,
        Role::Error => Color::Rgb(0xf0, 0xc0, 0xc0),
    };
    (label, edge, body)
}

/// drops the inline markdown markers so text can be measured.
/// cuts styled spans to a visible width.
fn fit_spans(spans: Vec<Span<'static>>, room: usize) -> (Vec<Span<'static>>, usize) {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for span in spans {
        if used >= room {
            break;
        }
        let mut text = String::new();
        for ch in span.content.chars() {
            if used >= room {
                break;
            }
            text.push(ch);
            used = used.saturating_add(1);
        }
        if !text.is_empty() {
            out.push(Span::styled(text, span.style));
        }
    }
    (out, used)
}

/// the banner a session opens on, before it has been asked anything: the wordmark, with a
/// ramp down it.
///
/// the art is six rows and 67 columns. below that the pane cannot hold it without folding it
/// in half, so the name is written plainly instead of being mangled.
fn banner(width: usize) -> Vec<Line<'static>> {
    const ART: [&str; 6] = [
        r" ____  _          __  __ _                _                    _",
        r"/ ___|| |_ _   _ / _|/ _(_) ___  ___     / \   __ _  ___ _ __ | |_",
        r"\___ \| __| | | | |_| |_| |/ _ \/ __|   / _ \ / _` |/ _ \ '_ \| __|",
        r" ___) | |_| |_| |  _|  _| |  __/\__ \  / ___ \ (_| |  __/ | | | |_",
        r"|____/ \__|\__,_|_| |_| |_|\___||___/ /_/   \_\__, |\___|_| |_|\__|",
        r"                                              |___/",
    ];
    // the transcript's frames sit one column in (see `inset`), so the art takes the same
    // margin: anything else and the greeting does not line up with the messages below it.
    const PAD: usize = 1;
    let widest = ART
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0);
    let bold = Modifier::BOLD;
    let mut out = Vec::new();
    if width >= widest.saturating_add(PAD).saturating_add(2) {
        // a flat colour on line art reads as a wireframe. the ramp, and the weight, are what
        // make a wordmark look solid.
        let last = ART.len().saturating_sub(1).max(1);
        for (index, line) in ART.iter().enumerate() {
            let shade = ramp(index, last);
            out.push(Line::from(Span::styled(
                format!("{}{line}", " ".repeat(PAD)),
                Style::default().fg(shade).add_modifier(bold),
            )));
        }
    } else {
        out.push(Line::from(Span::styled(
            format!("{}Stuffies Agent", " ".repeat(PAD)),
            Style::default().fg(ACCENT).add_modifier(bold),
        )));
    }
    out
}

/// the shade a banner row takes: bright at the top of the art, deeper at the bottom.
fn ramp(row: usize, last: usize) -> Color {
    const TOP: (u8, u8, u8) = (0xd8, 0xf0, 0xff);
    const BOTTOM: (u8, u8, u8) = (0x5f, 0x9f, 0xe0);
    let t = (row.min(last) as f32) / (last as f32);
    let mix = |from: u8, to: u8| {
        let from = f32::from(from);
        (f32::from(to) - from)
            .mul_add(t, from)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color::Rgb(
        mix(TOP.0, BOTTOM.0),
        mix(TOP.1, BOTTOM.1),
        mix(TOP.2, BOTTOM.2),
    )
}

/// the colour a patch or diff line should carry.
fn diff_ink(line: &str, base: Color) -> Color {
    // a diff's file headers start with the same characters as a removal and an addition,
    // and they are neither: they are the file's name.
    if line.starts_with("--- ") || line.starts_with("+++ ") {
        return base;
    }
    match line.chars().next() {
        Some('+') => Color::Rgb(0x7f, 0xc7, 0x9a),
        Some('-') => Color::Rgb(0xe8, 0x7c, 0x7c),
        Some('@') => Color::Rgb(0x8a, 0xc8, 0xff),
        _ => base,
    }
}

/// pushes a body section whose text may carry ANSI colouring, as command output does.
fn body_ansi(out: &mut Vec<Line<'static>>, text: &str, width: usize, ink: Color, edge: Color) {
    use ansi_to_tui::IntoText;

    let parsed = text.as_bytes().into_text().unwrap_or_else(|_| {
        ratatui::text::Text::from(
            text.lines()
                .map(|l| Line::from(l.to_owned()))
                .collect::<Vec<_>>(),
        )
    });

    let room = width.saturating_sub(4);
    for line in parsed.lines {
        let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        let coloured = line.spans.iter().any(|s| s.style.fg.is_some());
        let mut spans = line.spans;
        if !coloured {
            let tint = diff_ink(&plain, ink);
            spans = spans
                .into_iter()
                .map(|s| Span::styled(s.content, Style::default().fg(tint)))
                .collect();
        }
        for row in wrap_spans(&spans, room) {
            out.push(framed_line(row, room, edge));
        }
    }
}

/// pushes one body section: each row is exactly `width` cells.
///
/// markdown is rendered by tui-markdown, which owns headings, lists, fenced code with
/// syntax highlighting, and tables; plain text is shown as it came.
fn body(
    out: &mut Vec<Line<'static>>,
    text: &str,
    width: usize,
    ink: Color,
    body_style: BodyStyle,
    edge: Color,
) {
    let markdown = body_style.markdown;
    let italic = body_style.italic;
    let slant = |style: Style| {
        if italic {
            style.add_modifier(Modifier::ITALIC)
        } else {
            style
        }
    };
    let room = width.saturating_sub(4);
    if markdown {
        let options = tui_markdown::Options::new(ListingStyle)
            .table_width(u16::try_from(room).unwrap_or(u16::MAX));
        let rendered = tui_markdown::from_str_with_options(text, &options);
        for line in rendered.lines {
            let spans: Vec<Span<'static>> = line
                .spans
                .into_iter()
                .map(|span| {
                    // the sheet leaves body text uncoloured so it takes the transcript's ink.
                    let style = if span.style.fg.is_none() {
                        span.style.fg(ink)
                    } else {
                        span.style
                    };
                    Span::styled(span.content.into_owned(), slant(style))
                })
                .collect();
            for row in wrap_spans(&spans, room) {
                out.push(framed_line(row, room, edge));
            }
        }
        return;
    }

    for raw in text.lines() {
        let spans = [Span::styled(
            raw.to_owned(),
            slant(Style::default().fg(ink)),
        )];
        for row in wrap_spans(&spans, room) {
            out.push(framed_line(row, room, edge));
        }
    }
}

/// the renderer's sheet, with the fence lines around a code block turned off: the code is
/// the message, and the renderer's own fence markers above and below it are noise.
#[derive(Clone, Copy, Debug)]
struct ListingStyle;

impl tui_markdown::StyleSheet for ListingStyle {
    fn code_block_fence(&self) -> &'static str {
        ""
    }

    // a heading is already set apart by its style, so the marker that produced it is one more
    // piece of markup on screen than the reader needs.
    fn heading_marker(&self, _level: u8) -> &'static str {
        ""
    }
}

/// splits styled text into rows that fit `room`, breaking at a space where one is close
/// enough. nothing is dropped: a long command or a long line of output is shown in full.
fn wrap_spans(spans: &[Span<'static>], room: usize) -> Vec<Vec<Span<'static>>> {
    let mut cells: Vec<(char, Style)> = Vec::new();
    for span in spans {
        for ch in span.content.chars() {
            cells.push((ch, span.style));
        }
    }
    // an empty line is a line: dropping it would close up every paragraph break.
    if room == 0 || cells.is_empty() {
        return vec![Vec::new()];
    }

    let mut rows = Vec::new();
    let mut start = 0;
    while start < cells.len() {
        let mut end = start.saturating_add(room).min(cells.len());
        if end < cells.len() {
            // break at the last space, so a command keeps its words together.
            if let Some(at) = cells
                .get(start..end)
                .and_then(|row| row.iter().rposition(|(ch, _)| *ch == ' '))
            {
                #[expect(
                    clippy::integer_division,
                    reason = "a third of the row is the minimum worth breaking at; the divisor is the constant 3"
                )]
                let third = room / 3;
                if at > third {
                    end = start.saturating_add(at);
                }
            }
        }
        let mut row: Vec<Span<'static>> = Vec::new();
        let mut text = String::new();
        let mut style: Option<Style> = None;
        for (ch, cell_style) in cells.get(start..end).unwrap_or_default() {
            if style != Some(*cell_style) {
                if let Some(previous) = style {
                    row.push(Span::styled(std::mem::take(&mut text), previous));
                }
                style = Some(*cell_style);
            }
            text.push(*ch);
        }
        if let Some(previous) = style {
            row.push(Span::styled(text, previous));
        }
        rows.push(row);
        start = if cells.get(end).is_some_and(|(ch, _)| *ch == ' ') {
            end.saturating_add(1)
        } else {
            end
        };
    }
    rows
}

/// one line inside a message frame, padded out to the frame's width.
fn framed_line(spans: Vec<Span<'static>>, room: usize, edge: Color) -> Line<'static> {
    let (spans, shown) = fit_spans(spans, room);
    let pad = room.saturating_sub(shown);
    let wall = Style::default().fg(edge);
    let mut row = vec![Span::styled("\u{2502} ", wall)];
    row.extend(spans);
    row.push(Span::styled(format!("{} \u{2502}", " ".repeat(pad)), wall));
    Line::from(row)
}

/// pushes a picture section: the file name, then the pixels, both inside the frame.
fn body_image(out: &mut Vec<Line<'static>>, thumb: &Thumb, width: usize, edge: Color) {
    let room = width.saturating_sub(4);
    let caption: String = thumb.name.chars().take(room).collect();
    let pad = room.saturating_sub(caption.chars().count());
    let wall = Style::default().fg(edge);
    out.push(Line::from(vec![
        Span::styled("\u{2502} ", wall),
        Span::styled(caption, Style::default().fg(edge)),
        Span::styled(format!("{} \u{2502}", " ".repeat(pad)), wall),
    ]));
    for line in &thumb.lines {
        let (spans, used) = fit_spans(line.spans.clone(), room);
        let pad = room.saturating_sub(used);
        let mut row = vec![Span::styled("\u{2502} ", wall)];
        row.extend(spans);
        row.push(Span::styled(format!("{} \u{2502}", " ".repeat(pad)), wall));
        out.push(Line::from(row));
    }
}

fn top(out: &mut Vec<Line<'static>>, label: &str, width: usize, edge: Color) {
    let head = format!("\u{256d}\u{2500} {label} ");
    let rule = width.saturating_sub(head.chars().count().saturating_add(1));
    let ink = Style::default().fg(edge);
    out.push(Line::from(vec![
        Span::styled(head, ink),
        Span::styled("\u{2500}".repeat(rule), ink),
        Span::styled("\u{256e}", ink),
    ]));
}

fn divider(out: &mut Vec<Line<'static>>, width: usize, edge: Color) {
    let ink = Style::default().fg(edge);
    out.push(Line::from(vec![
        Span::styled("\u{251c}", ink),
        Span::styled("\u{2500}".repeat(width.saturating_sub(2)), ink),
        Span::styled("\u{2524}", ink),
    ]));
}

fn bottom(out: &mut Vec<Line<'static>>, width: usize, edge: Color) {
    let ink = Style::default().fg(edge);
    out.push(Line::from(vec![
        Span::styled("\u{2570}", ink),
        Span::styled("\u{2500}".repeat(width.saturating_sub(2)), ink),
        Span::styled("\u{256f}", ink),
    ]));
}

/// a cell of clear space either side, so a bubble sits inside the pane rather than running
/// into the pane's own edge.
fn inset(out: Vec<Line<'static>>) -> Vec<Line<'static>> {
    out.into_iter()
        .map(|line| {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(line.spans);
            spans.push(Span::raw(" "));
            Line::from(spans)
        })
        .collect()
}

/// the frame title for an entry: the tool and what it was pointed at, or `output (exit N)`.
fn entry_label(entry: &Entry, model: &str, width: usize) -> String {
    match entry.role {
        Role::Tool => tool_title(
            entry.tool.as_deref().unwrap_or("tool"),
            &entry.text,
            entry.exit_code,
            entry.elapsed(),
            width,
        ),
        Role::ToolOutput => entry.exit_code.map_or_else(
            || "output".to_owned(),
            |code| format!("output (exit {code})"),
        ),
        // the model and effort that produced this message, not the session's current pair.
        Role::Assistant => {
            let named = entry.model.as_deref().unwrap_or(model);
            let label = match entry.effort.as_deref().filter(|effort| !effort.is_empty()) {
                Some(effort) if !named.is_empty() => format!("{named}:{effort}"),
                Some(effort) => effort.to_owned(),
                None if named.is_empty() => "assistant".to_owned(),
                None => named.to_owned(),
            };
            timed(label, entry.elapsed())
        }
        other => timed(role_style(other, model).0, entry.elapsed()),
    }
}

/// a heading with how long the step took. the figure is fixed once the step ends, so every
/// box says what it cost after it has gone as well as while it runs.
fn timed(label: String, elapsed: Option<std::time::Duration>) -> String {
    match elapsed {
        Some(elapsed) => format!("{label} ({})", clock(elapsed)),
        None => label,
    }
}

/// the title of a tool's frame: what the tool was pointed at belongs there. "grep" on its
/// own says nothing about what was searched, and the title is what the operator reads first.
///
/// the target is only named when it fits whole. a title cut short teaches nothing the
/// invocation below does not already say, and an ellipsis in a heading is just noise.
///
/// `shell` and `edit` are the exceptions. a command is a line, not a word, so the shell
/// keeps the tool and how it went in the heading while the command itself stays in the body
/// above the output. an `edit` already prints its path as the invocation above the diff, so
/// naming it in the heading as well only says it twice.
///
/// a shell command's exit code is not repeated here: the command's output already carries it,
/// so the heading would only say it a second time. everything else names its exit code
/// beside the clock.
fn tool_title(
    tool: &str,
    call: &str,
    exit_code: Option<i32>,
    elapsed: Option<std::time::Duration>,
    width: usize,
) -> String {
    // how long the call took: the figure moves while it runs and stays once it ends, so a
    // step that wedged is told apart from one that worked, and the transcript keeps what
    // each one cost.
    let mut parts: Vec<String> = Vec::new();
    if tool != "shell" {
        if let Some(code) = exit_code {
            parts.push(format!("exit {code}"));
        }
    }
    if let Some(elapsed) = elapsed {
        parts.push(clock(elapsed));
    }
    let suffix = if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    };
    // `top` spends five columns on the frame: `╭─ `, the space after the label, and `╮`.
    let room = width.saturating_sub(
        tool.chars()
            .count()
            .saturating_add(suffix.chars().count())
            .saturating_add(6),
    );
    let first = call.lines().next().unwrap_or_default().trim();
    let bare = matches!(tool, "shell" | "edit");
    if !bare && first.chars().count() <= room && !first.is_empty() {
        format!("{tool} {first}{suffix}")
    } else {
        format!("{tool}{suffix}")
    }
}

/// a duration as a frame shows it: tenths under ten seconds, whole seconds under a minute,
/// then minutes and seconds. a step that takes a moment reads as `0.4s` rather than
/// `00:00`, which says nothing about how long it took.
#[expect(
    clippy::integer_division,
    reason = "splitting a duration into minutes and seconds; the divisor is the constant 60"
)]
fn clock(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 10 {
        format!("{:.1}s", elapsed.as_secs_f32())
    } else if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }
}

/// renders one transcript entry as a titled frame.
fn framed(entry: &Entry, width: usize, model: &str) -> Vec<Line<'static>> {
    let (_, edge, ink) = role_style(entry.role, model);
    let width = width.saturating_sub(2);
    let mut out = Vec::new();
    top(&mut out, &entry_label(entry, model, width), width, edge);
    // only prose the model wrote is markdown. our own notices are laid out by us, and a
    // listing whose lines matter must not be folded into one paragraph.
    let markdown = !matches!(entry.role, Role::System | Role::Tool | Role::ToolOutput);
    // reasoning reads as an aside wherever it appears, in its own frame or above a reply.
    let italic = entry.role == Role::Thinking;
    if entry.role == Role::System {
        // a notice is ours, so it may carry colour: a listing where one row is green and
        // the next is red is still one message, and must be.
        body_ansi(&mut out, &entry.text, width, ink, edge);
    } else {
        body(
            &mut out,
            &entry.text,
            width,
            ink,
            BodyStyle { markdown, italic },
            edge,
        );
    }
    for thumb in &entry.images {
        body_image(&mut out, thumb, width, edge);
    }
    bottom(&mut out, width, edge);
    inset(out)
}

/// renders a tool call and its output as one frame split by a rule, rather than two boxes.
fn framed_tool(
    tool: &str,
    call: &str,
    output: &str,
    exit_code: Option<i32>,
    expansion: Expansion,
    elapsed: Option<std::time::Duration>,
    width: usize,
) -> Vec<Line<'static>> {
    let (_, edge, ink) = role_style(Role::Tool, "");
    let (_, _, out_ink) = role_style(Role::ToolOutput, "");
    let width = width.saturating_sub(2);

    let mut out = Vec::new();
    top(
        &mut out,
        &tool_title(tool, call, exit_code, elapsed, width),
        width,
        edge,
    );

    // the invocation in full, always: it is what was run, and a command that wraps or does
    // not fit a heading is still shown above its output.
    let invocation = call.to_owned();
    body(&mut out, &invocation, width, ink, BodyStyle::PLAIN, edge);
    divider(&mut out, width, edge);

    // collapsed, the tail is what says how the command went; ctrl+x shows the rest.
    //
    // `web_fetch` is the other way up. it returns markdown by its own contract, so it is
    // laid out rather than printed: as it came, the preview is a wall of `#` and
    // `[text](url)` that nobody reads. its preview is the page's opening, because a page is
    // read from the top and its last rows are the footer.
    let prose = tool == "web_fetch";
    if output.trim().is_empty() {
        // a command that printed nothing is a result, not a panel that failed to draw.
        body(
            &mut out,
            "<no output>",
            width,
            out_ink,
            BodyStyle::PLAIN,
            edge,
        );
    } else if prose {
        // the window is taken over the drawn rows, so it is a slice of the page rather than
        // of its markup.
        let mut rows = Vec::new();
        body(&mut rows, output, width, out_ink, BodyStyle::MARKDOWN, edge);
        let hidden = rows.len().saturating_sub(PROSE_PREVIEW);
        if expansion == Expansion::Collapsed && hidden > 0 {
            body(
                &mut out,
                &format!("\u{2026} {hidden} later line(s) \u{00b7} ctrl+x to expand"),
                width,
                out_ink,
                BodyStyle::PLAIN,
                edge,
            );
            out.extend(rows.into_iter().take(PROSE_PREVIEW));
        } else {
            out.extend(rows);
        }
    } else {
        let (shown, hidden) = if expansion == Expansion::Expanded {
            (output.to_owned(), 0)
        } else {
            tail(output)
        };
        if hidden > 0 {
            body(
                &mut out,
                &format!("\u{2026} {hidden} earlier line(s) \u{00b7} ctrl+x to expand"),
                width,
                out_ink,
                BodyStyle::PLAIN,
                edge,
            );
        }
        body_ansi(&mut out, &shown, width, out_ink, edge);
    }
    bottom(&mut out, width, edge);
    inset(out)
}

/// the tail of a command's output, and how many lines above it were left out.
fn tail(output: &str) -> (String, usize) {
    const SHOWN: usize = 5;
    let lines: Vec<&str> = output.lines().collect();
    if lines.len() <= SHOWN {
        return (output.to_owned(), 0);
    }
    let hidden = lines.len().saturating_sub(SHOWN);
    (lines.get(hidden..).unwrap_or_default().join("\n"), hidden)
}

/// renders a turn's reasoning and its reply as one frame split by a rule, rather than two
/// separate boxes.
fn framed_split(
    entry: &Entry,
    model: &str,
    thinking: &str,
    message: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let (_, edge, reply_ink) = role_style(Role::Assistant, model);
    let label = entry_label(entry, model, width);
    let (_, _, think_ink) = role_style(Role::Thinking, model);
    let width = width.saturating_sub(2);
    let mut out = Vec::new();
    top(&mut out, &label, width, edge);
    body(
        &mut out,
        thinking,
        width,
        think_ink,
        BodyStyle::ITALIC,
        edge,
    );
    // the rule is part of this frame, so it uses the frame's colour.
    divider(&mut out, width, edge);
    body(
        &mut out,
        message,
        width,
        reply_ink,
        BodyStyle::MARKDOWN,
        edge,
    );
    bottom(&mut out, width, edge);
    inset(out)
}

/// the transcript of a tab as renderable lines.
///
/// reasoning and the reply it produced share one frame: the reasoning sits above a rule and
/// the reply below it.
/// a blank row between frames, so one message does not sit against the next.
fn separate(out: &mut Vec<Line<'static>>) {
    if !out.is_empty() {
        out.push(Line::default());
    }
}

/// the transcript of a tab as renderable lines, at the given pane width.
#[must_use]
pub fn transcript_lines(tab: &Tab, width: u16) -> Vec<Line<'static>> {
    // fill whatever width the pane has: no cap, or wide terminals leave a dead margin.
    let inner = usize::from(width).max(16);
    // a session that has not been asked anything yet opens on the banner, at the top and
    // above whatever notices attaching produced. the test is "no turn yet", not "no
    // entries": attaching a fresh session writes a context notice straight away, so an
    // empty transcript is a state the operator never sees.
    //
    // it is a greeting rather than a record, so it is drawn here and never written to the
    // event log.
    let fresh = !tab.transcript.iter().any(|entry| entry.role == Role::User);
    let mut out: Vec<Line<'static>> = Vec::new();
    if fresh {
        out.extend(banner(inner));
    }
    // the first entry follows the art directly: a blank rule between them reads as a gap in
    // the greeting rather than as spacing between messages.
    let mut after_banner = fresh;
    let mut gap = |out: &mut Vec<Line<'static>>| {
        if !std::mem::take(&mut after_banner) {
            separate(out);
        }
    };
    let mut index = 0;

    while index < tab.transcript.len() {
        let Some(entry) = tab.transcript.get(index) else {
            break;
        };

        if entry.role == Role::Thinking {
            // gather the reasoning run, then see whether a reply follows it.
            let mut thinking = entry.text.clone();
            let mut next = index.saturating_add(1);
            while let Some(next_entry) = tab
                .transcript
                .get(next)
                .filter(|entry| entry.role == Role::Thinking)
            {
                thinking.push_str("\n\n");
                thinking.push_str(&next_entry.text);
                next = next.saturating_add(1);
            }
            // the run is one box, so its clock runs from the first reasoning delta to the
            // end of the reply that follows it, or to its own end when nothing follows.
            let started = tab
                .transcript
                .get(index..next)
                .unwrap_or_default()
                .iter()
                .find_map(|entry| entry.started);
            let finished = tab
                .transcript
                .get(index..next)
                .unwrap_or_default()
                .iter()
                .rev()
                .find_map(|entry| entry.finished);
            if let Some(ahead) = tab
                .transcript
                .get(next)
                .filter(|entry| entry.role == Role::Assistant)
            {
                let message = ahead.text.clone();
                let mut head = ahead.clone();
                head.started = started.or(head.started);
                gap(&mut out);
                out.extend(framed_split(
                    &head,
                    &tab.status.model,
                    &thinking,
                    &message,
                    inner,
                ));
                index = next.saturating_add(1);
            } else {
                let mut frame = Entry::new(Role::Thinking, thinking);
                frame.started = started;
                frame.finished = finished;
                gap(&mut out);
                out.extend(framed(&frame, inner, &tab.status.model));
                index = next;
            }
            continue;
        }

        if entry.role == Role::Tool {
            let tool = entry.tool.clone().unwrap_or_else(|| "tool".to_owned());
            let next = index.saturating_add(1);
            if let Some(result) = tab
                .transcript
                .get(next)
                .filter(|entry| entry.role == Role::ToolOutput)
            {
                gap(&mut out);
                out.extend(framed_tool(
                    &tool,
                    &entry.text,
                    &result.text,
                    result.exit_code,
                    if result.expanded {
                        Expansion::Expanded
                    } else {
                        Expansion::Collapsed
                    },
                    entry.elapsed(),
                    inner,
                ));
                index = index.saturating_add(2);
                continue;
            }
        }

        gap(&mut out);
        out.extend(framed(entry, inner, &tab.status.model));
        index = index.saturating_add(1);
    }

    out
}

/// image paths mentioned in a prompt. quoted, punctuated and home-relative forms all
/// appear in real use, so the token is cleaned before it is tested.
fn attachment_paths(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|token| {
            token.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';' | '(' | ')'))
        })
        .filter(|token| {
            let lower = token.to_ascii_lowercase();
            [".png", ".jpg", ".jpeg", ".gif", ".webp"]
                .iter()
                .any(|ext| lower.ends_with(ext))
        })
        .map(expand_home)
        .filter(|path| std::path::Path::new(path).is_file())
        .collect()
}

/// expands a leading `~/` so a typed path can be opened.
#[must_use]
pub fn expand_home(token: &str) -> String {
    if let Some(rest) = token.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return std::path::Path::new(&home).join(rest).display().to_string();
        }
    }
    token.to_owned()
}

/// the picture's real type, read from its bytes rather than trusted from its name.
fn media_type_for(bytes: &[u8]) -> &'static str {
    infer::get(bytes).map_or("image/png", |kind| kind.mime_type())
}

fn load_attachment(
    path: &str,
    picker: Option<&ratatui_image::picker::Picker>,
) -> Option<Attachment> {
    let bytes = std::fs::read(path).ok()?;
    let protocol = picker.and_then(|picker| {
        image::load_from_memory(&bytes)
            .ok()
            .map(|decoded| picker.new_resize_protocol(decoded))
    });
    Some(Attachment {
        path: path.to_owned(),
        name: std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path)
            .to_owned(),
        media_type: media_type_for(&bytes).to_owned(),
        data: base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes),
        protocol,
    })
}

/// completes `token` against the filesystem, keeping the form the operator typed so
/// `~/Dow` becomes `~/Downloads/` rather than an absolute path. `Directories` is for the
/// arguments that can only name a directory.
fn complete_token(token: &str, kind: CompletionKind) -> Option<String> {
    let found = Completion::read(token, kind)?;
    match found.names.len() {
        0 => None,
        1 => Some(found.typed(found.names.first()?)),
        _ => {
            // more than one: extend to the longest shared prefix, which is what the
            // operator expects from a second tab press.
            let shared = longest_common_prefix(&found.names);
            (shared.chars().count() > found.prefix.chars().count()).then(|| found.typed(&shared))
        }
    }
}

/// the argument of a `command` line, only while it is being typed at the end of the line.
#[must_use]
fn command_arg<'a>(text: &'a str, command: &str) -> Option<&'a str> {
    text.strip_prefix(command)?
        .strip_prefix(' ')
        .map(str::trim_start)
}

/// the longest prefix every match shares, which is what a tab press can safely add.
#[must_use]
fn shared_completion(matches: &[&String]) -> Option<String> {
    let first = matches.first()?;
    let mut shared = (*first).clone();
    for other in matches.iter().skip(1) {
        while !other.starts_with(&shared) {
            shared.pop();
            if shared.is_empty() {
                return None;
            }
        }
    }
    Some(shared)
}

/// how many suggestions are listed at once.
const SUGGESTION_LIMIT: usize = 8;

/// a path token being completed: the directory part as the operator typed it, the name
/// prefix they are part way through, and the entries under that directory that match it.
struct Completion {
    shown_dir: String,
    prefix: String,
    names: Vec<String>,
}

impl Completion {
    /// reads the directory a token names. a directory carries its trailing slash so the
    /// next completion continues into it. `None` when the directory cannot be read.
    fn read(token: &str, kind: CompletionKind) -> Option<Self> {
        let (shown_dir, prefix) = token
            .rfind('/')
            .and_then(|index| token.split_at_checked(index.saturating_add(1)))
            .unwrap_or(("", token));
        let lookup = if shown_dir.is_empty() {
            std::path::PathBuf::from(".")
        } else {
            std::path::PathBuf::from(expand_home(shown_dir))
        };
        let mut names: Vec<String> = std::fs::read_dir(&lookup)
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with(prefix) {
                    return None;
                }
                let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
                if kind == CompletionKind::Directories && !is_dir {
                    return None;
                }
                Some(if is_dir { format!("{name}/") } else { name })
            })
            .collect();
        names.sort();
        Some(Self {
            shown_dir: shown_dir.to_owned(),
            prefix: prefix.to_owned(),
            names,
        })
    }

    /// one match, as the operator would type it.
    fn typed(&self, name: &str) -> String {
        format!("{}{name}", self.shown_dir)
    }
}

/// parses a `<host-tag>/<group>` picker id into the daemon it belongs to and the group.
fn parse_host_id(id: &str) -> Option<(Daemon, String)> {
    let (tag, rest) = id.split_once('/')?;
    let daemon = match tag {
        "L" => Daemon::Local,
        "R" => Daemon::Remote,
        _ => return None,
    };
    Some((daemon, rest.to_owned()))
}

/// the previous selectable row, skipping group headings.
fn previous_selectable(picker: &Picker, from: usize) -> usize {
    (0..from)
        .rev()
        .find(|index| {
            picker
                .items
                .get(*index)
                .is_some_and(|item| !item.id.is_empty())
        })
        .unwrap_or(from)
}

/// the next selectable row, skipping group headings.
fn next_selectable(picker: &Picker, from: usize) -> usize {
    (from.saturating_add(1)..picker.items.len())
        .find(|index| {
            picker
                .items
                .get(*index)
                .is_some_and(|item| !item.id.is_empty())
        })
        .unwrap_or(from)
}

fn longest_common_prefix(values: &[String]) -> String {
    let Some(first) = values.first() else {
        return String::new();
    };
    let mut end = first.len();
    for value in values.iter().skip(1) {
        let shared = first
            .char_indices()
            .zip(value.chars())
            .take_while(|((_, a), b)| a == b)
            .map(|((index, character), _)| index.saturating_add(character.len_utf8()))
            .last()
            .unwrap_or(0);
        end = end.min(shared);
    }
    first.get(..end).unwrap_or_default().to_owned()
}
