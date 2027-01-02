//! terminal front end: session tabs, a framed transcript pane, prompt and status bar.
//!
//! one visual, no theming layer. the renderer is dirty-gated: a frame is only built when
//! something visible changed, so an idle session costs nothing.

pub mod app;
pub mod clock;
pub mod term;
pub mod ui;

use std::io::Write;

use app::{Action, App, Daemon};
use crossterm::event::{Event, EventStream, KeyEventKind};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::text::Line;
use ratatui::Terminal;
use sa_client::Client;
use serde_json::{json, Value};

/// which session the window lands on.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Landing {
    /// the session named, or the most recent when none is named.
    Existing(Option<String>),
    /// a fresh session, ignoring any named one.
    New,
}

/// whether taking the queue back also interrupts the running turn.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cancel {
    /// interrupt the running turn.
    Turn,
    /// leave the turn running.
    Keep,
}

/// the fastest a frame may be rebuilt. streamed deltas invalidate the render on every
/// token, so an unthrottled loop spends all its time rebuilding the transcript and the UI
/// stops answering keys.
const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// the daemons this window is attached to: this machine's, and the other host's when one is
/// configured and reachable.
///
/// both run the same program, so the only thing that differs between them is which host's
/// files a tab is working on, and that is a property of the tab.
pub struct Daemons {
    local: Client,
    remote: Option<Client>,
    remote_error: Option<String>,
}

impl Daemons {
    /// a window attached to the local daemon alone.
    #[must_use]
    pub const fn local(client: Client) -> Self {
        Self {
            local: client,
            remote: None,
            remote_error: None,
        }
    }

    /// adds the daemon on the other host, refusing a second connection to the same daemon.
    ///
    /// every event a daemon emits is delivered once per subscribed connection. attaching the
    /// same daemon as both local and remote would therefore apply each delta twice, which is
    /// how a transcript starts saying everything twice. the handshake gives each daemon
    /// process an instance id, so this cannot slip through as a misconfigured `client.remote`
    /// or `paths.socket_path`.
    #[must_use]
    pub fn with_remote(mut self, client: Client) -> Self {
        let local = self.local.instance_id();
        let remote = client.instance_id();
        if !local.is_empty() && local == remote {
            self.remote_error = Some(format!(
                "remote daemon at the configured address is the same daemon as local (instance {local})"
            ));
            return self;
        }
        self.remote = Some(client);
        self.remote_error = None;
        self
    }

    /// records why there is no remote daemon, so the operator is told once at startup and a
    /// swap says the reason rather than looking like a key that does nothing.
    #[must_use]
    pub fn with_remote_error(mut self, error: impl Into<String>) -> Self {
        self.remote_error = Some(error.into());
        self
    }

    /// the connection to one daemon, or `none` when that daemon is not attached.
    pub const fn client(&mut self, which: Daemon) -> Option<&mut Client> {
        match which {
            Daemon::Local => Some(&mut self.local),
            Daemon::Remote => self.remote.as_mut(),
        }
    }

    /// the daemons this window can talk to.
    #[must_use]
    pub fn attached(&self) -> Vec<Daemon> {
        let mut out = vec![Daemon::Local];
        if self.remote.is_some() {
            out.push(Daemon::Remote);
        }
        out
    }

    /// why the remote daemon is absent, when it was meant to be there.
    #[must_use]
    pub fn remote_error(&self) -> Option<&str> {
        self.remote_error.as_deref()
    }
}

/// the next notification from the remote daemon. with no remote attached this never
/// completes, so the loop's select has an arm that simply does not fire.
async fn next_remote(remote: &mut Option<Client>) -> Result<Value, sa_client::ClientError> {
    match remote {
        Some(client) => client.next_notification().await,
        None => std::future::pending().await,
    }
}

/// frame pacing: only rebuild when the view changed, and never faster than the interval.
struct Frame {
    drawn: u64,
    last: std::time::Instant,
    /// set by input, which must never be starved by the throttle.
    forced: bool,
}

impl Frame {
    fn new() -> Self {
        Self {
            drawn: 0,
            // the first frame is always due: otherwise the screen stays blank for one
            // interval before anything appears.
            last: crate::clock::now()
                .checked_sub(FRAME_INTERVAL)
                .unwrap_or_else(crate::clock::now),
            forced: false,
        }
    }

    /// makes the next render unconditional, so input is never starved by the throttle.
    const fn force(&mut self) {
        self.forced = true;
    }

    /// whether a frame is due: the view changed and the interval has elapsed. taking the
    /// clock as an argument keeps the rule testable without waiting on real time.
    fn due(&self, now: std::time::Instant, revision: u64) -> bool {
        self.forced || (revision != self.drawn && now.duration_since(self.last) >= FRAME_INTERVAL)
    }

    fn render<B: ratatui::backend::Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        app: &mut App,
    ) -> std::io::Result<()> {
        let now = crate::clock::now();
        let revision = app.revision();
        if !self.due(now, revision) {
            return Ok(());
        }
        self.drawn = revision;
        self.last = now;
        self.forced = false;
        draw(terminal, app)
    }
}

struct Restore {
    /// whether the keyboard enhancement protocol was turned on, so it is turned back off.
    enhanced: bool,
}

impl Drop for Restore {
    fn drop(&mut self) {
        if self.enhanced {
            crossterm::execute!(
                std::io::stdout(),
                crossterm::event::PopKeyboardEnhancementFlags
            )
            .unwrap_or(());
        }
        crossterm::terminal::disable_raw_mode().unwrap_or(());
        crossterm::execute!(
            std::io::stdout(),
            crossterm::event::DisableMouseCapture,
            crossterm::event::DisableBracketedPaste,
            LeaveAlternateScreen
        )
        .unwrap_or(());
    }
}

/// draws the tab strip: one row, no background bands. the active tab is a lit chip; the
/// rest are plain text separated by dim dividers.
pub fn draw<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
) -> std::io::Result<()> {
    terminal
        .draw(|frame| {
            if let Some((x, y)) = ui::render(frame, app) {
                frame.set_cursor_position((x, y));
            }
            ui::attachment_preview(frame, app);
            ui::key_form_panel(frame, app);
            ui::provider_form_panel(frame, app);
            ui::picker(frame, app);
            ui::project_form_panel(frame, app);
            ui::group_form_panel(frame, app);
            ui::clone_panel(frame, app);
            ui::handover_panel(frame, app);
            ui::delete_confirm_panel(frame, app);
            ui::confirm_prompt(frame, app);
        })
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(())
}

/// runs the interactive terminal front end. every session the daemon knows about is a tab
/// in this one window; `session` only says which tab to land on.
// the editor holds an `Rc` clipboard, so the app is not `Send` and neither is this future.
// it is awaited by the one task that owns the terminal, never spawned.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
pub async fn run(daemons: &mut Daemons, landing: Landing) -> Result<(), String> {
    crossterm::terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    crossterm::execute!(
        std::io::stdout(),
        EnterAlternateScreen,
        // tabs and the scroll wheel are clickable, so the terminal reports the mouse.
        crossterm::event::EnableMouseCapture,
        // bracketed paste keeps a pasted ssh or gpg key as one multiline block instead of a
        // stream of newlines that would submit the form halfway through.
        crossterm::event::EnableBracketedPaste
    )
    .map_err(|e| e.to_string())?;
    // without this the terminal reports shift+enter as a plain enter, and the operator's
    // newline arrives as a send. it is pushed unconditionally: asking first needs a reply
    // many terminals never send, and one that does not speak the protocol ignores the
    // sequence.
    // client.keylog writes what the terminal actually delivers, which is the only way to
    // tell a key the terminal cannot report from a key we mishandle.
    let keylog = sa_paths::AppConfig::load()
        .unwrap_or_default()
        .client
        .keylog;
    if let Some(path) = &keylog {
        use std::io::Write as _;
        let mut file = std::fs::File::create(path).ok();
        if let Some(file) = file.as_mut() {
            writeln!(
                file,
                "supports_keyboard_enhancement: {:?}",
                crossterm::terminal::supports_keyboard_enhancement()
            )
            .unwrap_or(());
        }
    }
    let enhanced = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::PushKeyboardEnhancementFlags(
            // 7, as pi requests: disambiguate, report event types and alternate keys.
            // disambiguate alone does not make every terminal report shift+enter.
            crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | crossterm::event::KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                | crossterm::event::KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
        )
    )
    .is_ok();
    // the same bytes pi writes: push the flags, then ask the terminal to report them. some
    // terminals only honour the push once they have been asked. the reply is a key report
    // rather than a key, so crossterm drops it; what matters is what arrives afterwards.
    {
        use std::io::Write as _;
        std::io::stdout().write_all(b"\x1b[?u").unwrap_or(());
        std::io::stdout().flush().unwrap_or(());
    }
    let _restore = Restore { enhanced };

    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend).map_err(|e| e.to_string())?;
    terminal.clear().map_err(|e| e.to_string())?;
    run_with(daemons, landing, &mut terminal, EventStream::new()).await
}

/// everything the window loads from the daemons before the first frame is drawn.
struct Startup {
    /// the daemons this window can talk to.
    attached: Vec<Daemon>,
    /// every model the daemons advertise, keyed by id.
    served: std::collections::HashMap<String, app::ServedModel>,
    /// each daemon's projects, as last listed.
    project_map: std::collections::HashMap<Daemon, Vec<app::ProjectItem>>,
    /// each daemon's project groups, as last listed.
    group_map: std::collections::HashMap<Daemon, Vec<String>>,
    /// the model a session without a pin falls back to.
    fallback_model: String,
    /// every session row, with the daemon it came from.
    rows: Vec<(Daemon, Value)>,
    /// the session the window lands on, when the local daemon has one.
    landing: Option<String>,
}

/// loads every attached daemon's models, projects and sessions, and picks a landing session.
async fn startup(daemons: &mut Daemons, landing: &Landing) -> Result<Startup, String> {
    let attached = daemons.attached();
    let mut served: std::collections::HashMap<String, app::ServedModel> =
        std::collections::HashMap::new();
    let mut project_map: std::collections::HashMap<Daemon, Vec<app::ProjectItem>> =
        std::collections::HashMap::new();
    let mut group_map: std::collections::HashMap<Daemon, Vec<String>> =
        std::collections::HashMap::new();
    let mut fallback_model = String::new();
    let mut rows: Vec<(Daemon, Value)> = Vec::new();
    for which in &attached {
        let Some(client) = daemons.client(*which) else {
            continue;
        };
        let catalog = model_catalog(client).await;
        if *which == Daemon::Local {
            fallback_model = catalog
                .first()
                .map(|(id, _)| id.clone())
                .unwrap_or_default();
        }
        for (id, model) in catalog {
            served.entry(id).or_insert(model);
        }
        if let Ok((projects, groups)) = list_projects(client).await {
            project_map.insert(*which, projects);
            group_map.insert(*which, groups);
        }
        for row in list_sessions(client).await? {
            rows.push((*which, row));
        }
    }

    let landing = landing_session(daemons, &rows, landing, &mut project_map).await?;
    Ok(Startup {
        attached,
        served,
        project_map,
        group_map,
        fallback_model,
        rows,
        landing,
    })
}

/// the session the window lands on, making one for a project when there is none.
async fn landing_session(
    daemons: &mut Daemons,
    rows: &[(Daemon, Value)],
    landing: &Landing,
    project_map: &mut std::collections::HashMap<Daemon, Vec<app::ProjectItem>>,
) -> Result<Option<String>, String> {
    if let Landing::Existing(session) = landing {
        let chosen = session
            .clone()
            .filter(|id| rows.iter().any(|(_, row)| row["id"] == *id))
            .or_else(|| {
                rows.iter()
                    .find(|(which, row)| *which == Daemon::Local && row["state"] == "active")
                    .and_then(|(_, row)| row["id"].as_str().map(str::to_owned))
            });
        if let Some(id) = chosen {
            return Ok(Some(id));
        }
    }
    let Some(client) = daemons.client(Daemon::Local) else {
        return Err("the local daemon is not attached".to_owned());
    };
    // the launch directory is irrelevant: a fresh window opens the first project on the
    // host, and leaves the project picker up when there are none yet; no project is
    // invented on the operator's behalf.
    let (projects, _groups) = list_projects(client).await?;
    let Some(path) = projects.first().map(|project| project.path.clone()) else {
        return Ok(None);
    };
    let id = create_session(client, &path).await?;
    if let Ok((projects, _groups)) = list_projects(client).await {
        project_map.insert(Daemon::Local, projects);
    }
    Ok(Some(id))
}

/// the interaction itself, over a terminal and an event source the caller supplies. a test
/// drives this with a test backend and a scripted key stream, which is the only way to reach
/// the loop without owning a tty.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn run_with<S, B>(
    daemons: &mut Daemons,
    landing: Landing,
    terminal: &mut Terminal<B>,
    mut keys: S,
) -> Result<(), String>
where
    B: ratatui::backend::Backend,
    S: futures_util::Stream<Item = std::io::Result<Event>> + Unpin,
{
    let Startup {
        attached,
        served,
        project_map,
        fallback_model,
        mut rows,
        landing,
        group_map,
    } = startup(daemons, &landing).await?;

    // the strip is ordered by creation time so tabs never shuffle under the operator.
    rows.sort_by_key(|(_, row)| row["created_at"].as_i64().unwrap_or_default());
    let no_sessions = rows.is_empty();
    let (mut app, first_daemon) = match rows.first() {
        Some((daemon, first)) => (
            App::new(
                first
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                tab_model(first, &fallback_model),
            ),
            *daemon,
        ),
        None => (
            App::new(String::new(), fallback_model.clone()),
            Daemon::Local,
        ),
    };
    if let Some(tab) = app.tabs.first_mut() {
        tab.daemon = first_daemon;
    }
    app.image_picker = ratatui_image::picker::Picker::from_query_stdio().ok();
    app.served = served;
    app.projects = project_map;
    app.project_groups = group_map;
    app.daemons = attached;
    for (which, row) in &rows {
        let Some(client) = daemons.client(*which) else {
            continue;
        };
        open_tab(client, &mut app, row, &fallback_model, *which).await;
    }
    if let Some(landing) = &landing {
        if let Some(index) = app.tabs.iter().position(|tab| tab.session == *landing) {
            app.switch_tab(index);
        }
    }
    if no_sessions {
        app.tab_mut().push(
            app::Role::System,
            "no projects yet \u{00b7} press ctrl+p to add one".to_owned(),
        );
        app.open_group_picker();
    }
    // a remote daemon that was configured and did not answer is said once, here: silently
    // working locally would leave the operator thinking the swap key was broken.
    if let Some(error) = daemons.remote_error() {
        let notice = format!("remote daemon unavailable: {error}");
        app.tab_mut().push(app::Role::Error, notice);
    }
    // the local daemon is the source of truth for managed keys; push its snapshot to every
    // other attached daemon as the window opens.
    if let Err(err) = sync_keys_to_nodes(daemons).await {
        app.tab_mut().push(app::Role::Error, err);
    }

    // what the terminal actually delivers, when client.keylog names a file.
    let keylog = sa_paths::AppConfig::load()
        .unwrap_or_default()
        .client
        .keylog;

    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(250));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut frame = Frame::new();
    frame
        .render(terminal, &mut app)
        .map_err(|e| e.to_string())?;

    loop {
        enum Incoming {
            Key(crossterm::event::KeyEvent),
            Mouse(crossterm::event::MouseEvent),
            Paste(String),
            /// a notification, and the daemon it came from.
            Frame(Daemon, Value),
            Tick,
            Resize,
        }

        let incoming = tokio::select! {
            event = keys.next() => match event {
                // a release carries no character, but the modifier keys are tracked by
                // their own press and release, so those must reach the app.
                Some(Ok(Event::Key(key)))
                    if key.kind == KeyEventKind::Press
                        || matches!(key.code, crossterm::event::KeyCode::Modifier(_)) =>
                {
                    Incoming::Key(key)
                }
                Some(Ok(Event::Mouse(mouse))) => Incoming::Mouse(mouse),
                Some(Ok(Event::Paste(text))) => Incoming::Paste(text),
                // a resize must force a redraw, or the frames keep their old width.
                Some(Ok(Event::Resize(_, _))) => Incoming::Resize,
                Some(Ok(_)) => continue,
                Some(Err(err)) => return Err(err.to_string()),
                None => break,
            },
            frame = daemons.local.next_notification() => Incoming::Frame(
                Daemon::Local,
                frame.map_err(|e| format!("connection lost: {e}"))?,
            ),
            frame = next_remote(&mut daemons.remote) => Incoming::Frame(
                Daemon::Remote,
                frame.map_err(|e| format!("remote connection lost: {e}"))?,
            ),
            _ = ticker.tick() => Incoming::Tick,
        };

        let mut action = Action::None;
        let mut force_draw = false;
        match incoming {
            Incoming::Tick => {
                for tab in &mut app.tabs {
                    tab.tick();
                }
                // animate the spinner while anything is in flight, including a clone,
                // handover or provider verification; handover also redraws elapsed/eta.
                if app.clone.is_some()
                    || app.handover.is_some()
                    || app
                        .provider_check
                        .as_ref()
                        .is_some_and(|check| matches!(check.state, app::VerifyState::Running))
                    || app.tabs.iter().any(|t| t.status.turn_running)
                {
                    app.spinner = app.spinner.wrapping_add(1);
                    app.touch();
                }
                // a tab name too long for the strip walks past while it is hovered or
                // active, slowly enough to read.
                let width = terminal.size().map_or(0, |size| usize::from(size.width));
                if tick_marquee(&mut app, width) {
                    app.touch();
                }
            }
            Incoming::Resize => app.touch(),
            Incoming::Paste(text) => {
                action = app.on_paste(&text);
                force_draw = true;
            }
            Incoming::Mouse(mouse) => {
                let area = terminal
                    .size()
                    .map(|size| ratatui::layout::Rect::new(0, 0, size.width, size.height))
                    .map_err(|e| e.to_string())?;
                action = app.on_mouse(area, mouse);
                force_draw = true;
            }
            Incoming::Key(key) => {
                if let Some(path) = &keylog {
                    use std::io::Write as _;
                    if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path) {
                        writeln!(file, "{key:?}").unwrap_or(());
                    }
                }
                action = app.on_key(key);
                // a key press must always produce a frame, even inside the throttle window.
                force_draw = true;
            }
            Incoming::Frame(from, frame) => {
                let handover_done =
                    frame.get("method").and_then(Value::as_str) == Some("project.handover.done");
                if let Some(client) = daemons.client(from) {
                    apply_frame(client, &mut app, from, &frame, &fallback_model).await?;
                }
                if handover_done {
                    after_handover_done(daemons, &mut app, &fallback_model, &frame).await;
                }
            }
        }

        // a follow-up with nothing running is just a prompt.
        let action = match action {
            Action::FollowUp(prompt) if !app.tab().status.turn_running => Action::Submit(prompt),
            other => other,
        };

        match apply_action(daemons, &mut app, &fallback_model, action).await? {
            Flow::Quit => break,
            Flow::Continue => {}
            Flow::Skip => continue,
        }

        // the pty and the screen must agree on their size, or the shell wraps at a width the
        // client does not draw.
        if let Some(client) = daemons.client(app.tab().daemon) {
            sync_term_size(client, &mut app).await;
        }

        if force_draw {
            frame.force();
        }
        frame
            .render(terminal, &mut app)
            .map_err(|e| e.to_string())?;
        std::io::stdout().flush().unwrap_or(());
    }
    Ok(())
}

/// what handling one action means for the event loop.
enum Flow {
    /// carry on and draw the frame.
    Continue,
    /// carry on without drawing another frame yet.
    Skip,
    /// leave the loop.
    Quit,
}

/// removes every tab working in the deleted project on `daemon`, keeping a surviving tab
/// active where possible. leaves the strip empty when the deleted project held every tab,
/// which is the caller's cue to start a fresh session.
fn close_deleted_project_tabs(app: &mut app::App, daemon: Daemon, key: &str) {
    let affected: Vec<usize> = app
        .tabs
        .iter()
        .enumerate()
        .filter(|(_, tab)| tab.daemon == daemon && app::project_label(&tab.cwd) == key)
        .map(|(index, _)| index)
        .collect();
    if affected.is_empty() {
        return;
    }
    let active = app.active;
    let active_removed = affected.contains(&active);
    let removed_before = affected.iter().filter(|&&index| index < active).count();
    for index in affected.into_iter().rev() {
        app.tabs.remove(index);
    }
    if !app.tabs.is_empty() {
        app.active = if active_removed {
            active
                .saturating_sub(removed_before)
                .min(app.tabs.len().saturating_sub(1))
        } else {
            active.saturating_sub(removed_before)
        };
    }
    app.touch();
}

/// starts a fresh session after deleting the last project its window was showing:
/// the first remaining project, or an empty landing tab when there are none left.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn fresh_session_after_delete(
    client: &mut Client,
    app: &mut app::App,
    fallback_model: &str,
    daemon: Daemon,
) -> Result<(), String> {
    let (projects, groups) = list_projects(client).await?;
    app.set_projects(daemon, projects.clone(), groups);
    let Some(cwd) = projects.first().map(|project| project.path.clone()) else {
        app.tabs.clear();
        app.active = 0;
        app.add_tab(String::new(), fallback_model);
        app.tab_mut().daemon = daemon;
        app.tab_mut().push(
            app::Role::System,
            "no projects left \u{00b7} press ctrl+p to add one".to_owned(),
        );
        app.touch();
        return Ok(());
    };
    let id = create_session(client, &cwd).await?;
    let row = json!({"id": id, "cwd": cwd, "state": "active"});
    let model = tab_model(&row, fallback_model);
    if app.tabs.is_empty() {
        let first = app.add_tab(id, model);
        if let Some(tab) = app.tabs.get_mut(first) {
            tab.daemon = daemon;
        }
    } else {
        app.replace_active(id, model);
        app.tab_mut().daemon = daemon;
    }
    open_tab(client, app, &row, fallback_model, daemon).await;
    Ok(())
}

/// opens a picked project: locked projects become selectable locked tabs, unlocked ones
/// enter normally.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn pick_project(
    client: &mut Client,
    app: &mut App,
    fallback_model: &str,
    daemon: Daemon,
    key: &str,
) {
    let Some(project) = app
        .projects
        .get(&daemon)
        .and_then(|projects| projects.iter().find(|project| project.key() == key))
        .cloned()
    else {
        return;
    };
    if project.locked {
        enter_locked_project(
            client,
            app,
            fallback_model,
            key,
            &project.path,
            &project.lock_reason,
        )
        .await;
    } else {
        enter_project(client, app, fallback_model, daemon, key, &project.path).await;
    }
}

/// the project actions, which all speak to a daemon about projects.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn apply_project_action(
    daemons: &mut Daemons,
    app: &mut App,
    fallback_model: &str,
    action: Action,
) -> Result<Flow, String> {
    if let Some(daemon) = match &action {
        Action::ProjectAdd { daemon, .. }
        | Action::ProjectDelete(daemon, _)
        | Action::GroupAdd(daemon, _)
        | Action::GroupDelete(daemon, _) => Some(*daemon),
        _ => None,
    } {
        if daemon != Daemon::Local {
            app.tab_mut().push(
                app::Role::Error,
                "projects are managed locally; hand a project over to work on a remote node"
                    .to_owned(),
            );
            return Ok(Flow::Continue);
        }
    }
    match action {
        Action::ProjectPicked(daemon, key) => {
            if let Some(client) = daemons.client(daemon) {
                pick_project(client, app, fallback_model, daemon, &key).await;
            }
        }
        Action::GroupAdd(daemon, group) => {
            let Some(client) = daemons.client(daemon) else {
                return Ok(Flow::Skip);
            };
            match rpc(client, "project.group.add", json!({"group": group})).await {
                Ok(_) => {
                    if let Ok((projects, groups)) = list_projects(client).await {
                        app.set_projects(daemon, projects, groups);
                    }
                    app.tab_mut()
                        .push(app::Role::System, format!("group created: {group}"));
                    app.open_project_picker(daemon, &group);
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err.clone());
                    app.group_form = Some(app::GroupForm {
                        daemon,
                        name: group,
                        error: Some(err),
                    });
                }
            }
        }
        Action::GroupDelete(daemon, group) => {
            let Some(client) = daemons.client(daemon) else {
                return Ok(Flow::Skip);
            };
            match rpc(client, "project.group.delete", json!({"group": group})).await {
                Ok(_) => {
                    if let Ok((projects, groups)) = list_projects(client).await {
                        app.set_projects(daemon, projects, groups);
                    }
                    app.tab_mut()
                        .push(app::Role::System, format!("group deleted: {group}"));
                    app.open_group_picker();
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err);
                    app.open_group_picker();
                }
            }
        }
        Action::ProjectDelete(daemon, key) => {
            let Some(client) = daemons.client(daemon) else {
                return Ok(Flow::Skip);
            };
            let (group, name) = key
                .split_once('/')
                .map_or((key.as_str(), key.as_str()), |(g, n)| (g, n));
            match rpc(
                client,
                "project.delete",
                json!({"group": group, "name": name}),
            )
            .await
            {
                Ok(_) => {
                    if let Ok((projects, groups)) = list_projects(client).await {
                        app.set_projects(daemon, projects, groups);
                    }
                    close_deleted_project_tabs(app, daemon, &key);
                    if app.tabs.is_empty() {
                        if let Err(err) =
                            fresh_session_after_delete(client, app, fallback_model, daemon).await
                        {
                            app.add_tab(String::new(), fallback_model.to_owned());
                            app.tab_mut().daemon = daemon;
                            app.tab_mut().push(app::Role::Error, err);
                        }
                    }
                    if !app.tabs.is_empty() {
                        app.tab_mut()
                            .push(app::Role::System, format!("project deleted: {key}"));
                    }
                    app.open_group_picker();
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err);
                    app.open_project_picker(daemon, group);
                }
            }
        }
        Action::ProjectAdd {
            daemon,
            group,
            name,
            url,
        } => {
            let Some(client) = daemons.client(daemon) else {
                return Ok(Flow::Skip);
            };
            let trimmed = url.trim().to_owned();
            if !trimmed.is_empty() {
                // a clone can take a long time, so it runs as a daemon job and the progress
                // screen stays up until the done or error notification arrives.
                match rpc(
                    client,
                    "project.clone",
                    json!({"group": group, "name": name, "url": trimmed}),
                )
                .await
                {
                    Ok(started) => {
                        app.clone = Some(app::CloneProgress {
                            job_id: started
                                .get("job_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            group,
                            name,
                            url: trimmed,
                            stage: "starting".to_owned(),
                            started: crate::clock::now(),
                        });
                        app.touch();
                    }
                    Err(err) => {
                        app.tab_mut().push(app::Role::Error, err.clone());
                        app.project_form = Some(app::ProjectForm {
                            daemon,
                            group,
                            name,
                            url,
                            field: 0,
                            error: Some(err),
                        });
                    }
                }
                return Ok(Flow::Continue);
            }
            match rpc(client, "project.add", json!({"group": group, "name": name})).await {
                Ok(added) => {
                    let key = added
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let path = added
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if let Ok((projects, groups)) = list_projects(client).await {
                        app.set_projects(daemon, projects, groups);
                    }
                    enter_project(client, app, fallback_model, daemon, &key, &path).await;
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err);
                    app.project_form = Some(app::ProjectForm {
                        daemon,
                        group,
                        name,
                        url,
                        field: 0,
                        error: None,
                    });
                }
            }
        }
        _ => {}
    }
    Ok(Flow::Continue)
}

/// starts a `/handover` or `/handback` command on the local daemon.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn start_handover_command(daemons: &mut Daemons, app: &mut App, name: &str, arg: &str) {
    let key = if arg.is_empty() {
        app::project_label(&app.tab().cwd)
    } else {
        arg.to_owned()
    };
    let Some((group, project_name)) = key.split_once('/') else {
        app.tab_mut().push(
            app::Role::Error,
            format!("{name}: no active project or invalid project key"),
        );
        return;
    };
    if name == "/handover" && app.tab().daemon != Daemon::Local {
        app.tab_mut().push(
            app::Role::Error,
            "handover starts from the local project tab".to_owned(),
        );
        return;
    }
    let result = {
        let Some(local) = daemons.client(Daemon::Local) else {
            app.tab_mut().push(
                app::Role::Error,
                "the local daemon is not attached".to_owned(),
            );
            return;
        };
        rpc(
            local,
            if name == "/handover" {
                "project.handover"
            } else {
                "project.handback"
            },
            json!({"group": group, "name": project_name}),
        )
        .await
    };
    match result {
        Ok(started) => {
            let job_id = started
                .get("job_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            app.handover = Some(app::HandoverProgress::new(
                job_id,
                group,
                project_name,
                if name == "/handover" { "over" } else { "back" },
                app.tab().session.clone(),
                crate::clock::now(),
            ));
            app.touch();
        }
        Err(err) => app.tab_mut().push(app::Role::Error, err),
    }
}

/// handles handover progress notifications, returning whether the frame was one.
fn handover_frame(app: &mut App, method: &str, frame: &Value) -> bool {
    let job = frame
        .pointer("/params/job_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match method {
        "project.handover" => {
            if let Some(handover) = app.handover.as_mut().filter(|h| h.job_id == job) {
                let fields = [
                    ("/params/phase", &mut handover.phase as &mut String),
                    ("/params/direction", &mut handover.direction),
                    ("/params/group", &mut handover.group),
                    ("/params/name", &mut handover.name),
                ];
                for (path, target) in fields {
                    if let Some(value) = frame.pointer(path).and_then(Value::as_str) {
                        target.clone_from(&value.to_owned());
                    }
                }
                if let Some(value) = frame.pointer("/params/bytes_done").and_then(Value::as_u64) {
                    handover.bytes_done = value;
                }
                if let Some(value) = frame.pointer("/params/bytes_total").and_then(Value::as_u64) {
                    handover.bytes_total = value;
                }
                if let Some(value) = frame.pointer("/params/files_done").and_then(Value::as_u64) {
                    handover.files_done = value;
                }
                if let Some(value) = frame.pointer("/params/files_total").and_then(Value::as_u64) {
                    handover.files_total = value;
                }
                app.touch();
            }
        }
        "project.handover.done" => {
            // the landing tab and the notice are the view's business, and after_handover_done
            // has both: it is the one that knows which host the session moved to.
        }
        "project.handover.error" => {
            if app
                .handover
                .take()
                .is_some_and(|handover| handover.job_id == job)
            {
                let error = frame
                    .pointer("/params/error")
                    .and_then(Value::as_str)
                    .unwrap_or("handover failed");
                app.tab_mut()
                    .push(app::Role::Error, format!("handover failed: {error}"));
                app.touch();
            }
        }
        _ => return false,
    }
    true
}

/// reads a key list response into the app's shape.
fn parse_key_list(value: &Value) -> Vec<app::KeyItem> {
    value
        .get("keys")
        .and_then(Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(|key| {
                    Some(app::KeyItem {
                        name: key.get("name")?.as_str()?.to_owned(),
                        kind: key
                            .get("kind")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        scopes: key
                            .get("scopes")
                            .and_then(Value::as_array)
                            .map(|scopes| {
                                scopes
                                    .iter()
                                    .filter_map(|scope| scope.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        fingerprint: key
                            .get("fingerprint")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// reads a provider list response into the app's shape.
fn parse_provider_list(value: &Value) -> app::ProviderList {
    let profiles = value
        .get("profiles")
        .and_then(Value::as_array)
        .map(|profiles| {
            profiles
                .iter()
                .filter_map(|profile| {
                    Some(app::ProviderItem {
                        id: profile.get("id")?.as_str()?.to_owned(),
                        vendor: profile.get("vendor")?.as_str()?.to_owned(),
                        format: profile
                            .get("format")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        model: profile
                            .get("model")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        models: profile
                            .get("models")
                            .and_then(Value::as_array)
                            .map(|models| {
                                models
                                    .iter()
                                    .filter_map(|model| model.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        base_url: profile
                            .get("base_url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        has_api_key: profile
                            .get("has_api_key")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        context_limit: profile
                            .get("context_limit")
                            .and_then(Value::as_u64)
                            .unwrap_or(sa_paths::DEFAULT_CONTEXT_LIMIT),
                        route: profile
                            .get("route")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        api_version: profile
                            .get("api_version")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        account_id: profile
                            .get("account_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        anthropic_version: profile
                            .get("anthropic_version")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        anthropic_betas: profile
                            .get("anthropic_betas")
                            .and_then(Value::as_array)
                            .map(|betas| {
                                betas
                                    .iter()
                                    .filter_map(|beta| beta.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let supported = value
        .get("supported")
        .and_then(Value::as_array)
        .map(|supported| {
            supported
                .iter()
                .filter_map(|provider| {
                    Some(app::SupportedItem {
                        selection: provider.get("selection")?.as_str()?.to_owned(),
                        vendor: provider.get("vendor")?.as_str()?.to_owned(),
                        format: provider
                            .get("format")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        requires_credential: provider
                            .get("requires_credential")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        default_base_url: provider
                            .get("default_base_url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        default_api_version: provider
                            .get("default_api_version")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        default_anthropic_version: provider
                            .get("default_anthropic_version")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    app::ProviderList {
        active: value
            .get("active")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        profiles,
        supported,
        config_path: value
            .get("config_path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        error: value
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

/// the provider profile json the daemon expects from one form.
fn provider_profile_json(form: &app::ProviderForm) -> Value {
    let context_limit = form.context_limit.trim().parse::<u64>().unwrap_or(0);
    let models: Vec<String> = form
        .models
        .split(',')
        .map(|model| model.trim().to_owned())
        .filter(|model| !model.is_empty())
        .collect();
    let betas: Vec<String> = form
        .anthropic_betas
        .split(',')
        .map(|beta| beta.trim().to_owned())
        .filter(|beta| !beta.is_empty())
        .collect();
    json!({
        "id": form.id.trim(),
        "vendor": form.vendor.trim(),
        "format": form.format.trim(),
        "model": form.model.trim(),
        "models": models,
        "base_url": form.base_url.trim(),
        "api_key": form.api_key.trim(),
        "context_limit": context_limit,
        "route": form.route.trim(),
        "api_version": form.api_version.trim(),
        "account_id": form.account_id.trim(),
        "anthropic_version": form.anthropic_version.trim(),
        "anthropic_betas": betas,
    })
}

/// copies the local daemon's complete key snapshot to every other attached daemon, so a
/// key added here is usable for commits on remote hosts too.
async fn sync_keys_to_nodes(daemons: &mut Daemons) -> Result<(), String> {
    let exported = {
        let Some(local) = daemons.client(Daemon::Local) else {
            return Err("the local daemon is not attached".to_owned());
        };
        rpc(local, "key.export", json!({})).await?
    };
    let mut errors = Vec::new();
    for which in daemons.attached() {
        if which == Daemon::Local {
            continue;
        }
        let Some(client) = daemons.client(which) else {
            continue;
        };
        if let Err(err) = rpc(client, "key.sync", exported.clone()).await {
            errors.push(format!("keys on {}: {err}", which.name()));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// refreshes the key list from the local daemon and syncs the snapshot to every attached
/// node. failures are reported in the transcript and the picker still opens with what the
/// local daemon has.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn refresh_keys(daemons: &mut Daemons, app: &mut App) {
    let listed = {
        let Some(local) = daemons.client(Daemon::Local) else {
            app.tab_mut().push(
                app::Role::Error,
                "the local daemon is not attached".to_owned(),
            );
            return;
        };
        rpc(local, "key.list", json!({})).await
    };
    match listed {
        Ok(list) => app.set_keys(parse_key_list(&list)),
        Err(err) => app.tab_mut().push(app::Role::Error, err),
    }
    if let Err(err) = sync_keys_to_nodes(daemons).await {
        app.tab_mut().push(app::Role::Error, err);
    }
}

/// saves or deletes one managed key and refreshes/syncs the store.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn apply_key_action(
    daemons: &mut Daemons,
    app: &mut App,
    action: Action,
) -> Result<Flow, String> {
    match action {
        Action::KeySave(form) => {
            let form = *form;
            let mut failed = form.clone();
            let raw = form.key.trim();
            let private_key = if raw.is_empty() {
                String::new()
            } else if raw.contains('\n') || raw.starts_with("-----BEGIN") {
                raw.to_owned()
            } else {
                let path = std::path::PathBuf::from(app::expand_home(raw));
                if path.is_file() {
                    match std::fs::read_to_string(&path) {
                        Ok(body) => body,
                        Err(err) => {
                            let message = format!("{}: {err}", path.display());
                            failed.error = Some(message.clone());
                            app.key_form = Some(failed);
                            app.tab_mut().push(app::Role::Error, message);
                            app.touch();
                            return Ok(Flow::Continue);
                        }
                    }
                } else {
                    raw.to_owned()
                }
            };
            let response = {
                let Some(local) = daemons.client(Daemon::Local) else {
                    return Ok(Flow::Skip);
                };
                rpc(
                    local,
                    "key.add",
                    json!({
                        "name": form.name.trim(),
                        "kind": form.kind.trim(),
                        "private_key": private_key,
                    }),
                )
                .await
            };
            match response {
                Ok(list) => {
                    app.set_keys(parse_key_list(&list));
                    app.key_form = None;
                    app.tab_mut().push(
                        app::Role::System,
                        format!("key saved: {}", form.name.trim()),
                    );
                    if let Err(err) = sync_keys_to_nodes(daemons).await {
                        app.tab_mut().push(app::Role::Error, err);
                    }
                    app.open_key_picker();
                }
                Err(err) => {
                    failed.error = Some(err.clone());
                    app.key_form = Some(failed);
                    app.tab_mut().push(app::Role::Error, err);
                }
            }
        }
        Action::KeyDelete(name) => {
            let response = {
                let Some(local) = daemons.client(Daemon::Local) else {
                    return Ok(Flow::Skip);
                };
                rpc(local, "key.delete", json!({"name": name})).await
            };
            match response {
                Ok(list) => {
                    app.set_keys(parse_key_list(&list));
                    app.tab_mut()
                        .push(app::Role::System, format!("key deleted: {name}"));
                    if let Err(err) = sync_keys_to_nodes(daemons).await {
                        app.tab_mut().push(app::Role::Error, err);
                    }
                    app.open_key_picker();
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err);
                    app.open_key_picker();
                }
            }
        }
        Action::KeySelect(scope, names) => {
            let response = {
                let Some(local) = daemons.client(Daemon::Local) else {
                    return Ok(Flow::Skip);
                };
                rpc(local, "key.select", json!({"scope": scope, "keys": names})).await
            };
            match response {
                Ok(list) => {
                    app.set_keys(parse_key_list(&list));
                    if let Err(err) = sync_keys_to_nodes(daemons).await {
                        app.tab_mut().push(app::Role::Error, err);
                    }
                }
                Err(err) => app.tab_mut().push(app::Role::Error, err),
            }
            app.open_key_select_picker(&scope);
        }
        _ => {}
    }
    app.touch();
    Ok(Flow::Continue)
}

/// saves, activates or deletes one provider profile and refreshes the manager.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn apply_provider_action(
    daemons: &mut Daemons,
    app: &mut App,
    action: Action,
) -> Result<Flow, String> {
    match action {
        Action::ProviderSave(form) => {
            let form = *form;
            let daemon = form.daemon;
            let Some(client) = daemons.client(daemon) else {
                return Ok(Flow::Skip);
            };
            let profile = provider_profile_json(&form);
            match rpc(client, "provider.save", json!({"profile": profile.clone()})).await {
                Ok(list) => {
                    app.set_providers(daemon, parse_provider_list(&list));
                    app.provider_form = None;
                    app.served = model_catalog(client).await.into_iter().collect();
                    app.open_provider_picker(daemon);
                    app.tab_mut().push(
                        app::Role::System,
                        format!("provider saved: {}", form.id.trim()),
                    );
                    let name = form.id.trim();
                    match rpc(client, "provider.verify", json!({"profile": profile})).await {
                        Ok(started) => {
                            let job_id = started
                                .get("job_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            app.start_provider_check(daemon, name, job_id);
                        }
                        Err(err) => app.fail_provider_check(daemon, name, err),
                    }
                }
                Err(err) => {
                    let mut failed = form;
                    failed.error = Some(err.clone());
                    app.provider_form = Some(failed);
                    app.tab_mut().push(app::Role::Error, err);
                }
            }
        }
        Action::ProviderActivate(daemon, id) => {
            let Some(client) = daemons.client(daemon) else {
                return Ok(Flow::Skip);
            };
            match rpc(client, "provider.activate", json!({"id": id})).await {
                Ok(list) => {
                    let parsed = parse_provider_list(&list);
                    if let Some(error) = &parsed.error {
                        app.tab_mut()
                            .push(app::Role::Error, format!("provider: {error}"));
                    }
                    app.set_providers(daemon, parsed);
                    app.served = model_catalog(client).await.into_iter().collect();
                    app.open_provider_picker(daemon);
                    app.tab_mut()
                        .push(app::Role::System, format!("provider activated: {id}"));
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err);
                    app.open_provider_picker(daemon);
                }
            }
        }
        Action::ProviderDelete(daemon, id) => {
            let Some(client) = daemons.client(daemon) else {
                return Ok(Flow::Skip);
            };
            match rpc(client, "provider.delete", json!({"id": id})).await {
                Ok(list) => {
                    app.set_providers(daemon, parse_provider_list(&list));
                    app.open_provider_picker(daemon);
                    app.tab_mut()
                        .push(app::Role::System, format!("provider deleted: {id}"));
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err);
                    app.open_provider_picker(daemon);
                }
            }
        }
        _ => {}
    }
    app.touch();
    Ok(Flow::Continue)
}

/// the queue actions: editing, dropping and taking back messages waiting for the turn.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn apply_queue_action(
    daemons: &mut Daemons,
    app: &mut App,
    action: Action,
) -> Result<Flow, String> {
    match action {
        // pi's escape: take the queue back into the editor, then interrupt.
        Action::Cancel => {
            if let Some(client) = daemons.client(app.tab().daemon) {
                take_back(client, app, Cancel::Turn).await;
            }
        }
        Action::Dequeue => {
            if let Some(client) = daemons.client(app.tab().daemon) {
                take_back(client, app, Cancel::Keep).await;
            }
        }
        Action::QueueFocus => app.focus_queue(),
        Action::QueueEdit(index) => {
            if let Some(client) = daemons.client(app.tab().daemon) {
                edit_queued(client, app, index).await;
            }
        }
        Action::QueueDrop(index) => {
            if let Some(client) = daemons.client(app.tab().daemon) {
                drop_selected(client, &*app, index).await;
            }
        }
        Action::FollowUp(prompt) => {
            let sid = app.tab().session.clone();
            // the composer was emptied when this was queued, so its pictures go with it.
            app.tab_mut().attachments.clear();
            let sent = if let Some(client) = daemons.client(app.tab().daemon) {
                rpc(
                    client,
                    "turn.follow_up",
                    json!({"session_id": sid, "prompt": prompt}),
                )
                .await
            } else {
                Err("the tab's daemon is not attached".to_owned())
            };
            match sent {
                Ok(_) => app
                    .tab_mut()
                    .push(app::Role::System, format!("after this turn: {prompt}")),
                Err(err) => app
                    .tab_mut()
                    .push(app::Role::Error, format!("turn.follow_up failed: {err}")),
            }
            app.touch();
        }
        _ => {}
    }
    Ok(Flow::Continue)
}

/// runs one action against the attached daemons. everything that can take time on the wire
/// lives here, so the event loop reads as input, action, frame.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the flow reads top to bottom without an artificial split"
)]
async fn apply_action(
    daemons: &mut Daemons,
    app: &mut App,
    fallback_model: &str,
    action: Action,
) -> Result<Flow, String> {
    if let Some(notice) = locked_action_message(app, &action) {
        app.tab_mut().push(app::Role::System, notice);
        app.touch();
        return Ok(Flow::Continue);
    }
    if matches!(
        &action,
        Action::KeySave(_) | Action::KeyDelete(_) | Action::KeySelect(..)
    ) {
        return apply_key_action(daemons, app, action).await;
    }
    if matches!(
        &action,
        Action::ProviderSave(_) | Action::ProviderActivate(..) | Action::ProviderDelete(..)
    ) {
        return apply_provider_action(daemons, app, action).await;
    }
    if matches!(
        &action,
        Action::ProjectPicked(..)
            | Action::ProjectAdd { .. }
            | Action::ProjectDelete(..)
            | Action::GroupAdd(..)
            | Action::GroupDelete(..)
    ) {
        return apply_project_action(daemons, app, fallback_model, action).await;
    }
    if matches!(
        &action,
        Action::Cancel
            | Action::Dequeue
            | Action::QueueFocus
            | Action::QueueEdit(_)
            | Action::QueueDrop(_)
            | Action::FollowUp(_)
    ) {
        return apply_queue_action(daemons, app, action).await;
    }
    match action {
        Action::None => {}
        Action::Quit => return Ok(Flow::Quit),
        Action::NextTab => app.next_tab(),
        Action::OpenProjects => {
            refresh_all_projects(daemons, app).await;
            app.open_group_picker();
        }
        Action::ToggleHandover => run_handover_shortcut(daemons, app).await,
        Action::PrevTab => app.prev_tab(),
        Action::SwitchTab(index) => app.switch_tab(index),
        // every rpc below goes to the daemon the active tab is attached to: that tab's
        // files, its shell and its turn belong to that host and no other.
        Action::ProjectPicked(..)
        | Action::ProjectAdd { .. }
        | Action::ProjectDelete(..)
        | Action::GroupAdd(..)
        | Action::GroupDelete(..) => {
            unreachable!("project actions are handled above");
        }
        Action::ProviderSave(_) | Action::ProviderActivate(..) | Action::ProviderDelete(..) => {
            unreachable!("provider actions are handled above");
        }
        Action::KeySave(_) | Action::KeyDelete(_) | Action::KeySelect(..) => {
            unreachable!("key actions are handled above");
        }
        Action::Cancel
        | Action::Dequeue
        | Action::QueueFocus
        | Action::QueueEdit(_)
        | Action::QueueDrop(_)
        | Action::FollowUp(_) => {
            return apply_queue_action(daemons, app, action).await;
        }
        Action::NewTab => {
            // a new tab starts where the current one works, on the current one's daemon:
            // a tab on the other host is a swap away, not a new-tab away.
            let which = app.tab().daemon;
            let cwd = tab_cwd(&*app);
            if let Some(client) = daemons.client(which) {
                match create_session(client, &cwd).await {
                    Ok(id) => {
                        if let Err(err) = sync_tabs(client, app, fallback_model, &cwd, which).await
                        {
                            app.tab_mut().push(app::Role::Error, err);
                        } else if let Some(index) =
                            app.tabs.iter().position(|tab| tab.session == id)
                        {
                            app.switch_tab(index);
                        }
                    }
                    Err(err) => app.tab_mut().push(app::Role::Error, err),
                }
            }
        }
        Action::ResumePicked(id) => {
            let which = app.tab().daemon;
            let cwd = tab_cwd(&*app);
            if let Some(client) = daemons.client(which) {
                // a closed session comes back before it can be shown.
                drop(rpc(client, "session.restore", json!({"session_id": id})).await);
                if let Some(index) = app.tabs.iter().position(|tab| tab.session == id) {
                    app.switch_tab(index);
                } else if let Err(err) = sync_tabs(client, app, fallback_model, &cwd, which).await {
                    app.tab_mut().push(app::Role::Error, err);
                } else if let Some(index) = app.tabs.iter().position(|tab| tab.session == id) {
                    app.switch_tab(index);
                }
            }
        }
        Action::EffortPicked(level) => {
            let which = app.tab().daemon;
            if let Some(client) = daemons.client(which) {
                set_effort(client, app, &level).await;
            }
        }
        Action::CloseTab => close_active_tab(daemons, app, fallback_model).await,
        Action::Submit(prompt) => {
            if !require_project(app) {
                return Ok(Flow::Continue);
            }
            let which = app.tab().daemon;
            let Some(client) = daemons.client(which) else {
                return Ok(Flow::Skip);
            };
            if send_prompt(client, app, &prompt).await? {
                app.touch();
                return Ok(Flow::Skip);
            }
        }
        Action::Command(command) => {
            return run_slash_action(daemons, app, fallback_model, &command).await;
        }
        // keystrokes go straight to the daemon's shell: no reply is waited on, because
        // a terminal that waited for a round trip per key would feel like lag.
        Action::TermInput(bytes) => {
            if let Some(client) = daemons.client(app.tab().daemon) {
                send_term_input(client, &*app, bytes).await;
            }
        }
        Action::TermClose => {
            if let Some(client) = daemons.client(app.tab().daemon) {
                close_term(client, app).await;
            }
        }
    }
    Ok(Flow::Continue)
}

/// the lock reason a project key carries on the local daemon, whichever host's tab asks.
fn project_lock_reason(app: &App, key: &str) -> Option<String> {
    if key.is_empty() {
        return None;
    }
    app.projects
        .get(&Daemon::Local)
        .and_then(|projects| {
            projects
                .iter()
                .find(|project| project.key() == key && project.locked)
        })
        .map(|project| {
            if project.lock_reason.is_empty() {
                "locked".to_owned()
            } else {
                project.lock_reason.clone()
            }
        })
}

/// the lock reason when the active local tab's project is handed over.
fn active_lock_reason(app: &App) -> Option<String> {
    let tab = app.tab();
    if tab.daemon != Daemon::Local {
        return None;
    }
    project_lock_reason(app, &app::project_label(&tab.cwd))
}

/// the line shown when a locked project tab is selected.
fn locked_notice(key: &str, reason: &str) -> String {
    format!("project {key} is locked ({reason}) \u{00b7} only /handback or ctrl+h is available")
}

/// what a locked project tab refuses to do, with the notice explaining why.
fn locked_action_message(app: &App, action: &Action) -> Option<String> {
    let reason = active_lock_reason(app)?;
    let blocked = match action {
        Action::Submit(_)
        | Action::FollowUp(_)
        | Action::NewTab
        | Action::TermInput(_)
        | Action::TermClose
        | Action::Dequeue
        | Action::QueueFocus
        | Action::Cancel
        | Action::EffortPicked(_) => true,
        Action::Command(command) => {
            let name = command.split_whitespace().next().unwrap_or_default();
            !matches!(
                name,
                "/handback" | "/project" | "/projects" | "/help" | "/exit" | "/quit"
            )
        }
        _ => false,
    };
    blocked.then(|| locked_notice(&app::project_label(&app.tab().cwd), &reason))
}

/// opens a handed-over project in a tab so it can be selected; only handback is allowed
/// there. reuses an existing tab or session for the project, otherwise shows a locked
/// placeholder tab without asking the daemon for a session.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn enter_locked_project(
    client: &mut Client,
    app: &mut App,
    fallback_model: &str,
    key: &str,
    path: &str,
    reason: &str,
) {
    let notice = locked_notice(key, reason);
    if let Some(index) = app
        .tabs
        .iter()
        .position(|tab| tab.daemon == Daemon::Local && app::project_label(&tab.cwd) == key)
    {
        app.switch_tab(index);
        app.tab_mut().push(app::Role::System, notice);
        return;
    }
    let existing = list_sessions(client).await.ok().and_then(|rows| {
        rows.into_iter()
            .find(|row| row.get("cwd").and_then(Value::as_str) == Some(path))
    });
    if let Some(row) = existing {
        let id = row
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if let Some(index) = app
            .tabs
            .iter()
            .position(|tab| tab.daemon == Daemon::Local && tab.session == id)
        {
            app.switch_tab(index);
            app.tab_mut().push(app::Role::System, notice);
            return;
        }
        let model = tab_model(&row, fallback_model);
        if app.tab().has_content() {
            let index = app.add_tab(id, model);
            if let Some(tab) = app.tabs.get_mut(index) {
                tab.daemon = Daemon::Local;
            }
        } else {
            let index = app.active.min(app.tabs.len().saturating_sub(1));
            if let Some(tab) = app.tabs.get_mut(index) {
                *tab = app::Tab::new(id, model);
                tab.daemon = Daemon::Local;
            }
            app.touch();
        }
        open_tab(client, app, &row, fallback_model, Daemon::Local).await;
        if let Some(index) = app
            .tabs
            .iter()
            .position(|tab| tab.daemon == Daemon::Local && app::project_label(&tab.cwd) == key)
        {
            app.switch_tab(index);
        }
        app.tab_mut().push(app::Role::System, notice);
        return;
    }
    let model = fallback_model.to_owned();
    if app.tab().has_content() {
        let index = app.add_tab(String::new(), model);
        if let Some(tab) = app.tabs.get_mut(index) {
            tab.daemon = Daemon::Local;
            tab.cwd = path.to_owned();
            tab.branch = app::git_head(path);
        }
    } else {
        let index = app.active.min(app.tabs.len().saturating_sub(1));
        if let Some(tab) = app.tabs.get_mut(index) {
            *tab = app::Tab::new(String::new(), model);
            tab.daemon = Daemon::Local;
            tab.cwd = path.to_owned();
            tab.branch = app::git_head(path);
        }
        app.touch();
    }
    app.tab_mut().push(app::Role::System, notice);
}

/// refreshes the project list after a handover and follows the session the operator was
/// on to the host that runs it now: the remote daemon for a handover, the local one for a
/// handback. the tab keeps its session id, so a goal set on it keeps running where the
/// project now is; a locked placeholder tab turns into a live session once handback
/// unlocks its project.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn after_handover_done(
    daemons: &mut Daemons,
    app: &mut App,
    fallback_model: &str,
    frame: &Value,
) {
    refresh_all_projects(daemons, app).await;
    if let Some(remote) = daemons.client(Daemon::Remote) {
        if let Ok((projects, groups)) = list_projects(remote).await {
            app.set_projects(Daemon::Remote, projects, groups);
        }
    }
    let job = frame
        .pointer("/params/job_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let finished = app
        .handover
        .take()
        .filter(|handover| handover.job_id == job);
    let back = frame.pointer("/params/direction").and_then(Value::as_str) == Some("back");
    let moved = finished
        .as_ref()
        .map(|handover| handover.session.clone())
        .unwrap_or_default();
    if !moved.is_empty() {
        let target = if back { Daemon::Local } else { Daemon::Remote };
        if let Some(client) = daemons.client(target) {
            if let Ok(rows) = list_sessions(client).await {
                if let Some(row) = rows
                    .iter()
                    .find(|row| row["id"].as_str() == Some(moved.as_str()))
                    .cloned()
                {
                    if let Some(index) = app.tabs.iter().position(|tab| tab.session == moved) {
                        // a tab on the host the session left carries that host's history:
                        // start it again on the host that runs it now rather than appending
                        // a second copy of the same conversation to the old one.
                        if app.tabs.get(index).is_some_and(|tab| tab.daemon != target) {
                            if let Some(tab) = app.tabs.get_mut(index) {
                                *tab =
                                    app::Tab::new(moved.clone(), tab_model(&row, fallback_model));
                                tab.daemon = target;
                            }
                            app.touch();
                        }
                        app.switch_tab(index);
                        open_tab(client, app, &row, fallback_model, target).await;
                    } else {
                        open_tab(client, app, &row, fallback_model, target).await;
                        if let Some(index) = app
                            .tabs
                            .iter()
                            .position(|tab| tab.daemon == target && tab.session == moved)
                        {
                            app.switch_tab(index);
                        }
                    }
                }
            }
        }
    }
    if let Some(handover) = &finished {
        let action = if handover.direction == "back" {
            "handed back to local"
        } else {
            "handed over to remote \u{00b7} turns run on the remote host"
        };
        app.tab_mut().push(
            app::Role::System,
            format!(
                "project {action}: {}/{} \u{00b7} gitignored files skipped",
                handover.group, handover.name
            ),
        );
        app.touch();
    }
    if !back {
        return;
    }
    let (Some(group), Some(name)) = (
        frame.pointer("/params/group").and_then(Value::as_str),
        frame.pointer("/params/name").and_then(Value::as_str),
    ) else {
        return;
    };
    let key = format!("{group}/{name}");
    let tab = app.tab();
    if tab.daemon != Daemon::Local || !tab.session.is_empty() || app::project_label(&tab.cwd) != key
    {
        return;
    }
    let path = tab.cwd.clone();
    if let Some(client) = daemons.client(Daemon::Local) {
        replace_active_tab_with_project(client, app, fallback_model, Daemon::Local, &key, &path)
            .await;
    }
}
/// runs the ctrl+h shortcut: handback when the active project is handed over, otherwise
/// handover. the shortcut belongs to the project, so it behaves the same from the remote
/// tab that runs it as from the locked local one.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn run_handover_shortcut(daemons: &mut Daemons, app: &mut App) {
    refresh_all_projects(daemons, app).await;
    let name = if project_lock_reason(app, &app::project_label(&app.tab().cwd)).is_some() {
        "/handback"
    } else {
        "/handover"
    };
    start_handover_command(daemons, app, name, "").await;
}

/// runs one slash command, routing the global ones to the daemons they belong to.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn run_slash_action(
    daemons: &mut Daemons,
    app: &mut App,
    fallback_model: &str,
    command: &str,
) -> Result<Flow, String> {
    let trimmed = command.trim();
    let (name, arg) = trimmed
        .split_once(' ')
        .map_or((trimmed, ""), |(head, tail)| (head, tail.trim()));
    if matches!(name, "/handover" | "/handback") {
        start_handover_command(daemons, app, name, arg).await;
        return Ok(Flow::Continue);
    }
    if matches!(name, "/project" | "/projects") {
        return run_project_slash_command(daemons, app, fallback_model, command).await;
    }
    if matches!(name, "/keys" | "/key") {
        refresh_keys(daemons, app).await;
        app.open_key_picker();
        return Ok(Flow::Continue);
    }
    if name == "/goal" {
        let which = app.tab().daemon;
        let Some(client) = daemons.client(which) else {
            return Ok(Flow::Skip);
        };
        goal_command(client, app, arg).await;
        return Ok(Flow::Continue);
    }
    let which = app.tab().daemon;
    let Some(client) = daemons.client(which) else {
        return Ok(Flow::Skip);
    };
    if run_command(client, app, fallback_model, command, which).await? {
        return Ok(Flow::Quit);
    }
    Ok(Flow::Continue)
}

/// runs `/project` or `/projects` against the local daemon's single project list.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn run_project_slash_command(
    daemons: &mut Daemons,
    app: &mut App,
    fallback_model: &str,
    command: &str,
) -> Result<Flow, String> {
    refresh_all_projects(daemons, app).await;
    let Some(client) = daemons.client(Daemon::Local) else {
        return Ok(Flow::Skip);
    };
    if run_command(client, app, fallback_model, command, Daemon::Local).await? {
        return Ok(Flow::Quit);
    }
    Ok(Flow::Continue)
}

/// refuses a prompt until a project session is open, saying how to pick one.
fn require_project(app: &mut App) -> bool {
    if !app.tab().session.is_empty() {
        return true;
    }
    app.tab_mut().push(
        app::Role::System,
        "no project open \u{00b7} press ctrl+p to choose one".to_owned(),
    );
    false
}

/// closes the active tab; closing the last tab retires its session and opens the project
/// picker on an empty landing tab rather than silently reusing the last project.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn close_active_tab(daemons: &mut Daemons, app: &mut App, fallback_model: &str) {
    let which = app.tab().daemon;
    {
        let Some(client) = daemons.client(which) else {
            return;
        };
        if let Some(closed) = app.close_tab() {
            // a closed tab is retired, not parked: sessions are tabs, not history.
            if !closed.is_empty() {
                drop(rpc(client, "session.delete", json!({"session_id": closed})).await);
            }
            return;
        }
        let previous = app.tab().session.clone();
        if !previous.is_empty() {
            drop(rpc(client, "session.delete", json!({"session_id": previous})).await);
        }
    }
    app.tabs.clear();
    app.active = 0;
    app.add_tab(String::new(), fallback_model.to_owned());
    refresh_all_projects(daemons, app).await;
    app.open_group_picker();
}

/// advances the strip's marquee for the tab the operator is looking at, and says whether
/// the strip has to be drawn again.
fn tick_marquee(app: &mut App, width: usize) -> bool {
    let cap = ui::tab_label_cap(width);
    let Some(index) = app.marquee_target() else {
        return false;
    };
    // the number and the spinner sit in front of the name, so the marquee measures what
    // the name really has rather than the whole label.
    let room = ui::tab_name_room(app, index, cap);
    app.advance_marquee(room)
}

/// the model the daemon will use when a session has not chosen one.
async fn model_catalog(client: &mut Client) -> Vec<(String, app::ServedModel)> {
    rpc(client, "model.list", json!({}))
        .await
        .ok()
        .and_then(|list| {
            list.as_array().map(|models| {
                models
                    .iter()
                    .filter_map(|model| {
                        let id = model["id"].as_str()?;
                        let effort_levels = model["effort_levels"]
                            .as_array()
                            .map(|levels| {
                                levels
                                    .iter()
                                    .filter_map(|level| level.as_str())
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        Some((
                            id.to_owned(),
                            app::ServedModel {
                                context_limit: model["context_limit"].as_u64(),
                                effort_levels,
                            },
                        ))
                    })
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// refreshes the local daemon's projects and groups, the single project list the picker shows.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn refresh_all_projects(daemons: &mut Daemons, app: &mut App) {
    let Some(client) = daemons.client(Daemon::Local) else {
        return;
    };
    if let Ok((projects, groups)) = list_projects(client).await {
        app.set_projects(Daemon::Local, projects, groups);
    }
}

/// the projects and groups one daemon reported.
async fn list_projects(
    client: &mut Client,
) -> Result<(Vec<app::ProjectItem>, Vec<String>), String> {
    let listed = rpc(client, "project.list", json!({})).await?;
    let projects = listed
        .get("projects")
        .and_then(Value::as_array)
        .map(|projects| {
            projects
                .iter()
                .filter_map(|project| {
                    Some(app::ProjectItem {
                        group: project.get("group").and_then(Value::as_str)?.to_owned(),
                        name: project.get("name").and_then(Value::as_str)?.to_owned(),
                        path: project.get("path").and_then(Value::as_str)?.to_owned(),
                        files: project.get("files").and_then(Value::as_u64).unwrap_or(0),
                        folders: project.get("folders").and_then(Value::as_u64).unwrap_or(0),
                        locked: project
                            .get("locked")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        lock_reason: project
                            .get("lock_reason")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let groups = listed
        .get("groups")
        .and_then(Value::as_array)
        .map(|groups| {
            groups
                .iter()
                .filter_map(|group| group.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Ok((projects, groups))
}

/// starts a background git update for the active tab's project. the daemon fetches and
/// fast-forwards out of band and notifies this connection when the job finishes; the tool
/// call and its timer are drawn immediately so checking in never waits on the remote.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn start_git_update(client: &mut Client, app: &mut App, daemon: Daemon, key: &str) {
    let (group, name) = key.split_once('/').unwrap_or((key, key));
    match rpc(
        client,
        "project.update",
        json!({"group": group, "name": name}),
    )
    .await
    {
        Ok(started) => {
            let Some(job_id) = started
                .get("job_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                return;
            };
            let session = app.tab().session.clone();
            app.git_jobs.insert(
                job_id.to_owned(),
                app::GitJob::new(daemon, session.clone(), key),
            );
            let now = crate::clock::now();
            if let Some(tab) = app
                .tabs
                .iter_mut()
                .find(|tab| tab.daemon == daemon && tab.session == session)
            {
                tab.start_git_tool(job_id, key, now);
            }
            app.touch();
        }
        Err(err) => {
            let now = crate::clock::now();
            app.tab_mut()
                .failed_git_tool(key, &format!("failed: {err}"), now);
            app.touch();
        }
    }
}

/// applies a finished or failed background git update to its tab, closing the tool timer
/// and placing the result directly under the tool call.
fn finish_git_job(app: &mut App, frame: &Value, error: Option<&str>) {
    let job = frame
        .pointer("/params/job_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(git_job) = app.git_jobs.remove(job) else {
        return;
    };
    let output = error.map_or_else(
        || match frame.pointer("/params/status").and_then(Value::as_str) {
            Some("updated") => {
                let from = frame
                    .pointer("/params/from")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let to = frame
                    .pointer("/params/to")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                format!(
                    "fast-forwarded {}..{}",
                    app::short_id(from),
                    app::short_id(to)
                )
            }
            Some("up_to_date") => "already up to date".to_owned(),
            Some("dirty") => "skipped: uncommitted changes".to_owned(),
            Some("diverged") => "skipped: branch has diverged from upstream".to_owned(),
            Some("no_upstream") => "skipped: no upstream branch".to_owned(),
            Some("detached") => "skipped: detached head".to_owned(),
            Some("not_repository") => "skipped: not a git repository".to_owned(),
            other => other.unwrap_or("done").to_owned(),
        },
        |error| format!("failed: {error}"),
    );
    let now = crate::clock::now();
    if let Some(tab) = app
        .tabs
        .iter_mut()
        .find(|tab| tab.daemon == git_job.daemon && tab.session == git_job.session)
    {
        tab.finish_git_tool(job, &output, now);
        if git_job.daemon == Daemon::Local {
            if let Some(branch) = app::git_head(&tab.cwd) {
                tab.branch = Some(branch);
            }
        }
    }
    app.touch();
}

/// changes the active tab to a project on its own daemon.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn set_project(client: &mut Client, app: &mut App, daemon: Daemon, key: &str, path: &str) {
    let sid = app.tab().session.clone();
    match rpc(
        client,
        "session.cwd",
        json!({"session_id": sid, "cwd": path}),
    )
    .await
    {
        Ok(result) => {
            let cwd = result
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or(path)
                .to_owned();
            let branch = (daemon == Daemon::Local)
                .then(|| app::git_head(&cwd))
                .flatten();
            let tab = app.tab_mut();
            tab.cwd = cwd;
            tab.branch = branch;
            app.touch();
            app.tab_mut()
                .push(app::Role::System, format!("project: {key}"));
            start_git_update(client, app, daemon, key).await;
        }
        Err(err) => app.tab_mut().push(app::Role::Error, err),
    }
}

/// enters a project from the picker: an empty tab is repointed (or replaced when the
/// project is on the other daemon), a tab that already has a conversation gets a new tab
/// for the chosen project so its work is not lost.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn enter_project(
    client: &mut Client,
    app: &mut App,
    fallback_model: &str,
    daemon: Daemon,
    key: &str,
    path: &str,
) {
    if !app.tab().has_content() {
        if app.tab().daemon == daemon && !app.tab().session.is_empty() {
            set_project(client, app, daemon, key, path).await;
        } else {
            replace_active_tab_with_project(client, app, fallback_model, daemon, key, path).await;
        }
        return;
    }
    match create_session(client, path).await {
        Ok(id) => {
            if let Err(err) = sync_tabs(client, app, fallback_model, path, daemon).await {
                app.tab_mut().push(app::Role::Error, err);
                return;
            }
            if let Some(index) = app.tabs.iter().position(|tab| tab.session == id) {
                app.switch_tab(index);
                app.tab_mut()
                    .push(app::Role::System, format!("project: {key}"));
                start_git_update(client, app, daemon, key).await;
            }
        }
        Err(err) => app.tab_mut().push(app::Role::Error, err),
    }
}

/// the session rows the daemon knows about.
///
/// a session that moved to another host is the other host's tab now, not this one's: only
/// a session taking turns here is listed.
async fn list_sessions(client: &mut Client) -> Result<Vec<Value>, String> {
    let list = rpc(client, "session.list", json!({})).await?;
    let mut rows: Vec<Value> = list
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|row| {
            !matches!(
                row["state"].as_str(),
                Some("relocated" | "relocating" | "deleted")
            )
        })
        .collect();
    // the strip is a history, not a recency list: a tab keeps the place it was opened in, so
    // opening a session does not shuffle the ones beside it.
    rows.sort_by_key(|row| std::cmp::Reverse(row["created_at"].as_i64().unwrap_or_default()));
    Ok(rows)
}

/// the model a tab starts on: the session's own choice, or the daemon's default.
fn tab_model(row: &Value, fallback: &str) -> String {
    row["model"]
        .as_str()
        .filter(|model| !model.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

/// creates a session rooted at `cwd` and returns its id.
async fn create_session(client: &mut Client, cwd: &str) -> Result<String, String> {
    let created = rpc(client, "session.create", json!({"cwd": cwd})).await?;
    created
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "session.create returned no id".to_owned())
}

/// fills one tab from a session row: its directory, model, effort, title and history, then
/// subscribes it. a tab that already exists is left alone. `daemon` is the host the row came
/// from: it decides which connection the history is read over, and where the tab's files are.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn open_tab(
    client: &mut Client,
    app: &mut App,
    row: &Value,
    fallback_model: &str,
    daemon: Daemon,
) {
    let Some(id) = row["id"].as_str() else {
        return;
    };
    // a tab standing in the strip without history is deaf: it shows nothing, and a turn it
    // starts is never seen to finish. hydrate on the flag, not on whether a tab object
    // happens to exist, or the app's own first slot is left permanently blank.
    if !app.needs_hydration(id) {
        if let Some(tab) = app.tab_for(id) {
            tab.apply_session_row(row);
        }
        return;
    }
    if !app.tabs.iter().any(|tab| tab.session == id) {
        let index = app.add_tab(id.to_owned(), tab_model(row, fallback_model));
        if let Some(tab) = app.tabs.get_mut(index) {
            tab.daemon = daemon;
        }
    }
    if let Some(tab) = app.tab_for(id) {
        tab.daemon = daemon;
        tab.apply_session_row(row);
        tab.hydrated = true;
    }

    // the whole history, not its first page: a long session runs past any single replay
    // limit, and the turn state has to come from the last event written, not from
    // wherever the window happened to stop reading.
    let mut from_seq = 0;
    let mut running = None;
    loop {
        // a replay that fails is said out loud: swallowed, the tab stands in the strip
        // showing the greeting with no history, which reads as a session that never ran.
        let replay = match rpc(
            client,
            "events.replay",
            json!({"session_id": id, "from_seq": from_seq, "limit": REPLAY_PAGE}),
        )
        .await
        {
            Ok(replay) => replay,
            Err(err) => {
                if let Some(tab) = app.tab_for(id) {
                    tab.push(
                        app::Role::Error,
                        format!("history could not be replayed: {err}"),
                    );
                }
                break;
            }
        };
        let Some(events) = replay.get("events").and_then(Value::as_array) else {
            break;
        };
        for event in events {
            let kind = event
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match kind {
                "turn.started" => running = Some(true),
                "turn.completed" | "turn.interrupted" => running = Some(false),
                _ => {}
            }
            if let Some(tab) = app.tab_for(id) {
                // history, not generation: it must not touch the rate meter.
                tab.on_replay(kind, event.get("payload").unwrap_or(&Value::Null));
            }
        }
        let more = replay.get("more").and_then(Value::as_bool).unwrap_or(false);
        let next = replay
            .get("next_seq")
            .and_then(Value::as_u64)
            .unwrap_or(from_seq);
        if !more || next <= from_seq {
            break;
        }
        from_seq = next;
    }
    // work that was still going when this window went away is still going now, so the tab
    // keeps showing that it is busy.
    if let Some(running) = running {
        if let Some(tab) = app.tab_for(id) {
            tab.status.turn_running = running;
            tab.touch();
        }
    }
    drop(
        rpc(
            client,
            "events.subscribe",
            json!({"session_id": id, "from_seq": 0}),
        )
        .await,
    );
}

/// how many events one replay page asks for.
const REPLAY_PAGE: usize = 5000;

/// brings the strip in line with one daemon: a session created anywhere becomes a tab, a
/// deleted one loses its tab, and the window never ends up with no tabs at all. the other
/// daemon's tabs are left exactly as they are.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn sync_tabs(
    client: &mut Client,
    app: &mut App,
    fallback_model: &str,
    cwd: &str,
    daemon: Daemon,
) -> Result<(), String> {
    let mut rows = list_sessions(client).await?;
    // a daemon with nothing in it gets a session to land on, but only the local one: an
    // unused remote must not grow a session every time the strip is refreshed.
    if rows.is_empty() && daemon == Daemon::Local && !cwd.is_empty() {
        create_session(client, cwd).await?;
        rows = list_sessions(client).await?;
    }
    let live: Vec<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
    let active = (app.tab().daemon, app.tab().session.clone());
    app.retain_tabs(daemon, &live);
    for row in &rows {
        open_tab(client, app, row, fallback_model, daemon).await;
    }
    if let Some(index) = app
        .tabs
        .iter()
        .position(|tab| tab.daemon == active.0 && tab.session == active.1)
    {
        app.switch_tab(index);
    }
    Ok(())
}

/// replaces the active tab with a session on `path` on `daemon`: reusing the session already
/// working there or making a fresh one.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn replace_active_tab_with_project(
    client: &mut Client,
    app: &mut App,
    fallback_model: &str,
    daemon: Daemon,
    key: &str,
    path: &str,
) {
    let cwd = path.to_owned();
    let rows = match list_sessions(client).await {
        Ok(rows) => rows,
        Err(err) => {
            app.tab_mut()
                .push(app::Role::Error, format!("{}: {err}", daemon.name()));
            return;
        }
    };
    let existing = rows
        .iter()
        .find(|row| row["state"] == "active" && row["cwd"] == cwd.as_str())
        .cloned();
    let row = if let Some(row) = existing {
        row
    } else {
        match create_session(client, &cwd).await {
            Ok(id) => json!({"id": id, "cwd": cwd, "state": "active"}),
            Err(err) => {
                app.tab_mut().push(app::Role::Error, err);
                return;
            }
        }
    };
    let Some(id) = row.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    // that session is already open as a tab: land on it rather than showing it twice.
    if let Some(index) = app
        .tabs
        .iter()
        .position(|tab| tab.daemon == daemon && tab.session == id)
    {
        app.switch_tab(index);
        start_git_update(client, app, daemon, key).await;
        return;
    }
    let index = app.active.min(app.tabs.len().saturating_sub(1));
    let model = tab_model(&row, fallback_model);
    if let Some(tab) = app.tabs.get_mut(index) {
        *tab = app::Tab::new(id, model);
        tab.daemon = daemon;
    }
    app.touch();
    open_tab(client, app, &row, fallback_model, daemon).await;
    start_git_update(client, app, daemon, key).await;
}

/// the directory the active tab works in.
fn tab_cwd(app: &App) -> String {
    app.tab().cwd.clone()
}

/// how many closed sessions `/resume` offers for a directory.
const RESUME_LIMIT: usize = 100;

/// how long a ui-initiated rpc may take before the front end gives up on it.
const RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// calls the daemon with a deadline, so a stalled daemon cannot freeze the interface.
/// takes the queue back into the editor, and interrupts the turn when asked.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn take_back(client: &mut Client, app: &mut App, cancel: Cancel) {
    let sid = app.tab().session.clone();
    if let Some(texts) = take_back_queue(client, &sid).await {
        restore_queue(app, &texts);
    }
    if cancel == Cancel::Turn {
        drop(rpc(client, "turn.cancel", json!({"session_id": sid})).await);
    }
}

/// takes everything queued for the session back out of the daemon, as pi's dequeue does.
///
/// the queue is read before the view is touched: holding the view across an await would
/// make this future non-`Send` for no gain.
async fn take_back_queue(client: &mut Client, session_id: &str) -> Option<Vec<String>> {
    let queue = rpc(client, "turn.dequeue", json!({"session_id": session_id}))
        .await
        .ok()?;
    let mut texts: Vec<String> = Vec::new();
    for key in ["steering", "follow_up"] {
        texts.extend(
            queue
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned)),
        );
    }
    if texts.is_empty() {
        None
    } else {
        Some(texts)
    }
}

/// takes one queued message back into the editor: dropped on the daemon, then handed to the
/// composer, where it can be changed and sent again.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn edit_queued(client: &mut Client, app: &mut App, index: usize) {
    let Some((kind, local)) = app.tab().queue_position(index) else {
        return;
    };
    let sid = app.tab().session.clone();
    let text = app
        .tab()
        .queued
        .get(index)
        .map(|queued| queued.text.clone());
    if drop_queued(client, &sid, kind, local).await {
        if let Some(text) = text {
            app.edit_queued(&text);
        }
    }
}

/// drops one queued message and nothing else.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn drop_selected(client: &mut Client, app: &App, index: usize) {
    if let Some((kind, local)) = app.tab().queue_position(index) {
        let sid = app.tab().session.clone();
        drop_queued(client, &sid, kind, local).await;
    }
}

/// drops one queued message on the daemon. the `turn.queued` event it answers with is what
/// updates the view, so nothing is removed here optimistically.
async fn drop_queued(
    client: &mut Client,
    session_id: &str,
    kind: app::QueuedKind,
    index: usize,
) -> bool {
    rpc(
        client,
        "turn.queue_drop",
        json!({"session_id": session_id, "queue": kind.wire(), "index": index}),
    )
    .await
    .is_ok()
}

/// puts taken-back messages in front of whatever the operator is already typing.
fn restore_queue(app: &mut App, texts: &[String]) {
    let restored = texts.join("\n\n");
    let existing = app.tab().input_text();
    let merged = if existing.trim().is_empty() {
        restored
    } else {
        format!("{restored}\n\n{existing}")
    };
    let tab = app.tab_mut();
    tab.set_input(&merged);
    tab.queue_focus = None;
    tab.push(
        app::Role::System,
        format!("took back {} queued message(s)", texts.len()),
    );
}

async fn rpc(client: &mut Client, method: &str, params: Value) -> Result<Value, String> {
    match tokio::time::timeout(RPC_TIMEOUT, client.call(method, params)).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!(
            "{method} timed out after {}s",
            RPC_TIMEOUT.as_secs()
        )),
    }
}

/// the transcript of the active tab as renderable lines, for tests.
#[must_use]
pub fn render(app: &App, width: u16) -> Vec<Line<'static>> {
    app::transcript_lines(app.tab(), width)
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;

    #[test]
    fn the_frame_throttle_bounds_redraws_and_input_can_force_one() {
        let backend = ratatui::backend::TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut app = App::new("s", "m");
        let mut frame = Frame::new();

        frame.render(&mut terminal, &mut app).expect("draw");
        let first = frame.drawn;
        assert_ne!(first, 0, "the first frame must draw");

        // the rule is decided by the revision and the clock, not by wall time, so the test
        // cannot flake when instrumentation slows everything down.
        let now = frame.last;
        assert!(!frame.due(now, first), "an unchanged view is not due");
        assert!(
            !frame.due(now + FRAME_INTERVAL, first),
            "elapsed time alone is not enough"
        );
        assert!(
            frame.due(now + FRAME_INTERVAL, first.wrapping_add(1)),
            "a changed view after the interval is due"
        );
        assert!(
            !frame.due(now, first.wrapping_add(1)),
            "too soon is not due"
        );

        // input forces the next frame regardless of the interval, which is what keeps a
        // key press from being starved by the throttle.
        frame.force();
        assert!(
            frame.due(now, first),
            "forcing must make a frame due immediately"
        );
        frame.render(&mut terminal, &mut app).expect("draw");
        assert!(!frame.forced, "the force is spent once it is used");
        assert_eq!(
            frame.drawn, first,
            "the frame is drawn on the current revision"
        );
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "tests assert by panicking"
)]
mod daemon_tests {
    use super::*;
    /// whether a scripted daemon answers a method in call order or by match.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ReplyOrder {
        /// each request takes the next scripted reply.
        Sequential,
        /// each request finds the reply named for its method.
        Matching,
    }
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    /// a scripted daemon on the far end of a socketpair. it answers the named methods with
    /// canned results and records every request, so a test can assert what the client
    /// actually asked the daemon to do.
    fn daemon(
        replies: Vec<(&'static str, Value)>,
    ) -> (Client, tokio::task::JoinHandle<Vec<Value>>) {
        serve(replies, ReplyOrder::Matching)
    }

    /// a daemon that answers in the order it was given, so a method called twice can be
    /// answered differently the second time.
    fn daemon_ordered(
        replies: Vec<(&'static str, Value)>,
    ) -> (Client, tokio::task::JoinHandle<Vec<Value>>) {
        serve(replies, ReplyOrder::Sequential)
    }

    fn serve(
        replies: Vec<(&'static str, Value)>,
        order: ReplyOrder,
    ) -> (Client, tokio::task::JoinHandle<Vec<Value>>) {
        let (ours, theirs) = UnixStream::pair().expect("socketpair");
        let handle = tokio::spawn(async move {
            let (read, mut write) = theirs.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut seen = Vec::new();
            let mut served = 0usize;
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    break;
                };
                seen.push(request.clone());
                let method = request
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let result = if order == ReplyOrder::Sequential {
                    let reply = replies.get(served).map(|(_, value)| value.clone());
                    served = served.saturating_add(1);
                    reply
                } else {
                    replies
                        .iter()
                        .find(|(name, _)| *name == method)
                        .map(|(_, value)| value.clone())
                };
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": request.get("id").cloned().unwrap_or(Value::Null),
                    "result": result.unwrap_or_else(|| json!({}))
                });
                if write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
            seen
        });
        (Client::from_stream(ours), handle)
    }

    fn session_row(id: &str, cwd: &str) -> Value {
        json!({
            "id": id,
            "title": "work",
            "state": "active",
            "cwd": cwd,
            "model": "m",
            "effort": "high",
            "created_at": 1,
            "updated_at": 2,
        })
    }

    fn session_row_created(id: &str, cwd: &str, created_at: i64) -> Value {
        json!({
            "id": id,
            "title": "work",
            "state": "active",
            "cwd": cwd,
            "model": "m",
            "effort": "high",
            "created_at": created_at,
            "updated_at": created_at,
        })
    }

    #[tokio::test]
    async fn tabs_do_not_reorder_under_the_operator() {
        // the daemon lists by most recently updated, so the session touched a moment ago
        // comes first. the strip is ordered by creation, so touching one never moves it.
        let rows = json!([
            session_row_created("alpha", "/work/alpha", 200),
            session_row_created("beta", "/work/beta", 100),
        ]);
        let (client, _server) = daemon(vec![
            (
                "model.list",
                json!([{"id": "m", "context_limit": 1_000_000}]),
            ),
            ("session.list", rows),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ]);
        let backend = ratatui::backend::TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let quit = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("beta".to_owned())),
            &mut terminal,
            keys(vec![quit]),
        )
        .await
        .expect("run");

        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        let strip: String = screen.chars().take(100).collect();
        let beta = strip.find("beta").expect("the beta tab");
        let alpha = strip.find("alpha").expect("the alpha tab");
        assert!(
            beta < alpha,
            "the tab strip is not in creation order: {strip}"
        );
    }

    #[tokio::test]
    async fn open_tab_hydrates_a_tab_that_already_exists() {
        // the regression: the app's own first slot is a tab object with no history, and it
        // must still be replayed and subscribed or it stays deaf for the whole run.
        let replay = json!({"events": [
            {"kind": "turn.started", "payload": {"prompt": "hello"}},
            {"kind": "llm.delta", "payload": {"text": "hi"}},
        ]});
        let (mut client, server) = daemon(vec![
            ("events.replay", replay),
            ("events.subscribe", json!({"subscription_id": 1})),
        ]);

        let mut app = App::new("s1", "m");
        assert!(app.needs_hydration("s1"));

        open_tab(
            &mut client,
            &mut app,
            &session_row("s1", "/tmp"),
            "fallback",
            Daemon::Local,
        )
        .await;

        assert!(app.tab().hydrated, "the tab must be hydrated");
        assert!(
            !app.tab().transcript.is_empty(),
            "history must be replayed into the tab"
        );
        assert_eq!(app.tab().cwd, "/tmp");

        drop(client);
        let seen = server.await.expect("server");
        assert!(seen.iter().any(|r| r["method"] == "events.replay"));
        assert!(
            seen.iter().any(|r| r["method"] == "events.subscribe"),
            "a tab that is not subscribed never learns its turn finished"
        );
    }

    #[tokio::test]
    async fn open_tab_replays_only_once() {
        let (mut client, server) = daemon(vec![
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ]);

        let mut app = App::new("s1", "m");
        let row = session_row("s1", "/tmp");
        open_tab(&mut client, &mut app, &row, "fallback", Daemon::Local).await;
        open_tab(&mut client, &mut app, &row, "fallback", Daemon::Local).await;

        drop(client);
        let seen = server.await.expect("server");
        let replays = seen
            .iter()
            .filter(|r| r["method"] == "events.replay")
            .count();
        assert_eq!(replays, 1, "a hydrated tab is not replayed again");
    }

    #[tokio::test]
    async fn sync_tabs_opens_a_tab_for_a_session_it_has_not_seen() {
        let list = json!([session_row("s1", "/tmp"), session_row("s2", "/tmp")]);
        let (mut client, _server) = daemon(vec![
            ("session.list", list),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ]);

        let mut app = App::new("s1", "m");
        sync_tabs(&mut client, &mut app, "m", "/tmp", Daemon::Local)
            .await
            .expect("sync");

        let sessions: Vec<&str> = app.tabs.iter().map(|tab| tab.session.as_str()).collect();
        assert_eq!(sessions, ["s1", "s2"]);
        assert!(!app.needs_hydration("s1"), "the tab is hydrated");
    }

    #[tokio::test]
    async fn sync_tabs_drops_the_tab_of_a_deleted_session() {
        let (mut client, _server) = daemon(vec![
            ("session.list", json!([session_row("s1", "/tmp")])),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ]);

        let mut app = App::new("s1", "m");
        app.tab_mut().hydrated = true;
        app.add_tab("gone", "m");
        app.tab_mut().hydrated = true;

        sync_tabs(&mut client, &mut app, "m", "/tmp", Daemon::Local)
            .await
            .expect("sync");

        let sessions: Vec<&str> = app.tabs.iter().map(|tab| tab.session.as_str()).collect();
        assert_eq!(sessions, ["s1"], "a deleted session loses its tab");
    }

    #[tokio::test]
    async fn the_catalog_reads_what_the_endpoint_advertises() {
        let list = json!([
            {"id": "big", "context_limit": 1_000_000, "effort_levels": ["none", "high"]},
            {"id": "silent"},
        ]);
        let (mut client, _server) = daemon(vec![("model.list", list)]);

        let catalog = model_catalog(&mut client).await;
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog[0].0, "big");
        assert_eq!(catalog[0].1.context_limit, Some(1_000_000));
        assert_eq!(catalog[0].1.effort_levels, ["none", "high"]);
        assert_eq!(
            catalog[1].1.context_limit, None,
            "an endpoint that says nothing is not given a guess"
        );
    }

    #[tokio::test]
    async fn creating_a_session_returns_the_id_and_reports_a_failure() {
        let (mut client, _server) = daemon(vec![(
            "session.create",
            json!({"session_id": "abc", "seq": 1}),
        )]);
        assert_eq!(
            create_session(&mut client, "/tmp").await,
            Ok("abc".to_owned())
        );

        let (mut client, _server) = daemon(vec![("session.create", json!({}))]);
        assert!(create_session(&mut client, "/tmp").await.is_err());
    }

    #[test]
    fn the_tab_directory_never_uses_where_sa_was_launched_from() {
        let mut app = App::new("s1", "m");
        assert_eq!(tab_cwd(&app), "", "an unset tab directory is empty");

        app.tab_mut().cwd = "/work/project".to_owned();
        assert_eq!(tab_cwd(&app), "/work/project");
    }
    /// keys as crossterm would deliver them, so the loop can be driven without a tty.
    fn keys(
        events: Vec<Event>,
    ) -> impl futures_util::Stream<Item = std::io::Result<Event>> + Unpin {
        futures_util::stream::iter(events.into_iter().map(Ok))
    }

    fn typed(text: &str) -> Vec<Event> {
        text.chars()
            .map(|c| {
                Event::Key(crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char(c),
                    crossterm::event::KeyModifiers::NONE,
                ))
            })
            .collect()
    }

    fn press(code: crossterm::event::KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ))
    }

    /// the replies a run needs to get as far as the composer.
    fn startup_replies() -> Vec<(&'static str, Value)> {
        vec![
            (
                "model.list",
                json!([{"id": "m", "context_limit": 1_000_000}]),
            ),
            ("session.list", json!([session_row("s1", "/tmp")])),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
            ("turn.start", json!({"turn_id": "t1", "seq": 1})),
        ]
    }

    // the mock daemon is a task beside the client, so the runtime must be able to run both:
    // a single-threaded one never schedules the server while the client is busy writing.
    #[tokio::test(flavor = "multi_thread")]
    async fn slash_term_sends_keystrokes_to_the_daemon_s_shell() {
        let mut replies = startup_replies();
        replies.push(("term.open", json!({"term_id": "term-1"})));
        let (client, server) = daemon(replies);
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut stream = typed("/term");
        stream.push(press(crossterm::event::KeyCode::Enter));
        // the keys after the command are the shell's, not the composer's.
        stream.extend(typed("ls"));
        stream.push(Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('d'),
            crossterm::event::KeyModifiers::CONTROL,
        )));

        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(stream),
        )
        .await
        .expect("run");

        let seen = server.await.expect("server");
        assert!(
            seen.iter().any(|r| r["method"] == "term.open"),
            "the terminal was opened: {seen:?}"
        );
        let typed_into_the_shell: String = seen
            .iter()
            .filter(|r| r["method"] == "term.input")
            .filter_map(|r| {
                let data = r["params"]["data"].as_str()?;
                String::from_utf8(
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
                        .ok()?,
                )
                .ok()
            })
            .collect();
        assert_eq!(
            typed_into_the_shell, "ls",
            "the keys after /term belong to the shell: {seen:?}"
        );
        assert!(
            seen.iter().any(|r| r["method"] == "term.close"),
            "ctrl+d closed the terminal: {seen:?}"
        );
        assert!(
            !seen.iter().any(|r| r["method"] == "turn.start"),
            "nothing was sent as a prompt: {seen:?}"
        );
    }

    #[tokio::test]
    async fn a_typed_prompt_starts_a_turn() {
        let (client, server) = daemon(startup_replies());
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut stream = typed("hello");
        stream.push(press(crossterm::event::KeyCode::Enter));

        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(stream),
        )
        .await
        .expect("run");

        let seen = server.await.expect("server");
        let started = seen
            .iter()
            .find(|r| r["method"] == "turn.start")
            .expect("a turn must have been started");
        assert_eq!(started["params"]["prompt"], "hello");
        assert_eq!(started["params"]["session_id"], "s1");
    }

    #[tokio::test]
    async fn the_bar_shows_the_effort_and_the_context_meter() {
        let mut replies = startup_replies();
        // the session carries an effort, and the endpoint advertises a window.
        replies[0] = (
            "model.list",
            json!([{"id": "m", "context_limit": 1_000_000}]),
        );
        replies[1] = (
            "session.list",
            json!([{
                "id": "s1", "title": "work", "state": "active", "cwd": "/tmp",
                "model": "m", "effort": "medium", "created_at": 1, "updated_at": 2,
            }]),
        );
        let (client, _server) = daemon(replies);

        let backend = ratatui::backend::TestBackend::new(140, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let quit = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(vec![quit]),
        )
        .await
        .expect("run");

        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(
            screen.contains("m:medium"),
            "the effort is shown:\n{screen}"
        );
        assert!(
            screen.contains('%'),
            "the meter has a percentage:\n{screen}"
        );
    }

    #[tokio::test]
    async fn ctrl_c_leaves_the_loop() {
        let (client, _server) = daemon(startup_replies());
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let quit = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(vec![quit]),
        )
        .await
        .expect("run");
    }

    #[test]
    fn help_lists_every_command() {
        for command in [
            "/cancel",
            "/effort",
            "/exit",
            "/help",
            "/lsp",
            "/mcp",
            "/model",
            "/new",
            "/project",
            "/projects",
            "/resume",
        ] {
            assert!(
                app::HELP_COMMANDS.contains(command),
                "{command} is missing from /help"
            );
        }
        assert!(
            !app::HELP_COMMANDS.contains("/cd"),
            "/cd is gone with the arbitrary-directory mode"
        );
    }

    #[test]
    fn every_help_command_sits_under_a_group() {
        let mut group: Option<&str> = None;
        for line in app::HELP_COMMANDS.lines() {
            if line.starts_with("  ") {
                assert!(
                    group.is_some(),
                    "{line:?} is listed before any group header"
                );
            } else if line.trim().is_empty() {
                group = None;
            } else {
                assert!(
                    !line.contains('/'),
                    "{line:?} looks like a command, not a group header"
                );
                group = Some(line);
            }
        }
    }

    #[tokio::test]
    async fn a_long_history_is_paged_until_its_last_event() {
        // the regression: the first replay page ended on a turn.started, so a session with
        // more events than one page spun forever on a turn that had already finished.
        let (mut client, server) = daemon_ordered(vec![
            (
                "events.replay",
                json!({
                    "events": [{"kind": "turn.started", "payload": {"prompt": "hi"}}],
                    "more": true,
                    "next_seq": 5000,
                }),
            ),
            (
                "events.replay",
                json!({
                    "events": [{"kind": "turn.completed", "payload": {"usage": {}}}],
                    "more": false,
                    "next_seq": 5001,
                }),
            ),
            ("events.subscribe", json!({"subscription_id": 1})),
        ]);

        let mut app = App::new("s1", "m");
        open_tab(
            &mut client,
            &mut app,
            &session_row("s1", "/tmp"),
            "fallback",
            Daemon::Local,
        )
        .await;

        assert!(
            !app.tab().status.turn_running,
            "the turn finished on the last page, so the tab must not spin"
        );

        drop(client);
        let seen = server.await.expect("server");
        let replays = seen
            .iter()
            .filter(|r| r["method"] == "events.replay")
            .count();
        assert_eq!(replays, 2, "the second page must be fetched");
    }

    /// a command that lists rows answers once. pushing one entry per row reads as several
    /// answers to one question, which is what /lsp used to do.
    #[test]
    fn a_command_that_lists_rows_answers_once() {
        let rows = ["a: running".to_owned(), "b: missing".to_owned()];
        let text = answer("nothing here", &rows);
        assert_eq!(text, "a: running\nb: missing", "rows join into one message");
        assert_eq!(answer("nothing here", &[]), "nothing here");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn picking_a_project_starts_a_new_tab_only_when_the_current_tab_has_stuff() {
        let replies = vec![
            ("session.create", json!({"session_id": "s2", "seq": 1})),
            (
                "session.list",
                json!([
                    session_row("s1", "/projects/work/one"),
                    session_row("s2", "/projects/work/two"),
                ]),
            ),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
            ("session.cwd", json!({"cwd": "/projects/work/two"})),
        ];
        let (mut client, server) = daemon(replies);

        // an empty tab is repointed rather than duplicated.
        let mut app = App::new("s1", "m");
        app.tab_mut().cwd = "/projects/work/one".to_owned();
        enter_project(
            &mut client,
            &mut app,
            "m",
            Daemon::Local,
            "work/two",
            "/projects/work/two",
        )
        .await;
        assert_eq!(app.tabs.len(), 1, "an empty tab is reused");
        assert_eq!(app.tab().cwd, "/projects/work/two");

        // a tab with a conversation gets a new tab so its work is kept.
        let mut app = App::new("s1", "m");
        app.tab_mut().cwd = "/projects/work/one".to_owned();
        app.tab_mut().push(app::Role::User, "hello".to_owned());
        enter_project(
            &mut client,
            &mut app,
            "m",
            Daemon::Local,
            "work/two",
            "/projects/work/two",
        )
        .await;
        assert_eq!(
            app.tabs.len(),
            2,
            "the old conversation survives in its own tab"
        );
        assert_eq!(app.tab().session, "s2");
        assert_eq!(app.tab().cwd, "/projects/work/two");

        drop(client);
        let _ = server.await.expect("server");
    }

    async fn handshaken(instance_id: &str) -> Client {
        let (mut client, _server) = daemon(vec![(
            "hello",
            json!({
                "protocol": sa_proto::rpc::PROTOCOL_VERSION,
                "version": "0.1.0",
                "build_rev": sa_proto::BUILD_REV,
                "instance_id": instance_id,
            }),
        )]);
        client.handshake("test").await.expect("handshake");
        client
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_same_daemon_cannot_be_both_local_and_remote() {
        let local = handshaken("daemon-a").await;
        let remote = handshaken("daemon-a").await;
        let daemons = Daemons::local(local).with_remote(remote);
        assert!(
            daemons.attached() == vec![Daemon::Local],
            "the duplicate remote is not attached"
        );
        let error = daemons
            .remote_error()
            .expect("an error explains the refusal");
        assert!(error.contains("same"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn distinct_daemons_attach_as_local_and_remote() {
        let local = handshaken("daemon-a").await;
        let remote = handshaken("daemon-b").await;
        let daemons = Daemons::local(local).with_remote(remote);
        assert_eq!(daemons.attached(), vec![Daemon::Local, Daemon::Remote]);
        assert!(daemons.remote_error().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn projects_command_names_the_host_and_shows_counts() {
        let (mut client, _server) = daemon(vec![(
            "project.list",
            json!({
                "projects": [
                    {
                        "group": "work",
                        "name": "sa",
                        "path": "/projects/work/sa",
                        "files": 2,
                        "folders": 1
                    }
                ],
                "groups": ["empty", "work"]
            }),
        )]);
        let mut app = App::new("s1", "m");
        project_command(&mut client, &mut app, "m", "/projects", "", Daemon::Local)
            .await
            .expect("projects");
        let text = &app.tab().transcript.last().expect("answer").text;
        assert!(text.starts_with("projects:"), "{text}");
        assert!(text.contains("empty (0 projects):"), "{text}");
        assert!(text.contains("work (1 project):"), "{text}");
        assert!(text.contains("sa (1 folder, 2 files)"), "{text}");
    }

    fn deleting_project_replies() -> (Client, tokio::task::JoinHandle<Vec<Value>>) {
        daemon(vec![
            ("project.delete", json!({"deleted": "work/one"})),
            (
                "project.list",
                json!({
                    "projects": [
                        {"group": "work", "name": "two", "path": "/projects/work/two", "files": 1, "folders": 1}
                    ],
                    "groups": ["work"]
                }),
            ),
            ("session.create", json!({"session_id": "fresh"})),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ])
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_the_active_projects_tab_closes_it() {
        let (client, _server) = deleting_project_replies();
        let mut daemons = Daemons::local(client);
        let mut app = App::new("s1", "m");
        app.tabs[0].daemon = Daemon::Local;
        app.tabs[0].cwd = "/projects/work/one".to_owned();
        app.tab_mut().hydrated = true;
        app.add_tab("s2", "m");
        app.tabs[1].daemon = Daemon::Local;
        app.tabs[1].cwd = "/projects/work/two".to_owned();
        app.tabs[1].hydrated = true;
        app.active = 0;

        apply_project_action(
            &mut daemons,
            &mut app,
            "m",
            Action::ProjectDelete(Daemon::Local, "work/one".to_owned()),
        )
        .await
        .expect("delete");

        let sessions: Vec<&str> = app.tabs.iter().map(|tab| tab.session.as_str()).collect();
        assert_eq!(sessions, ["s2"], "the deleted project's tab closes");
        assert_eq!(
            app.picker.as_ref().map(|picker| picker.kind),
            Some(app::PickerKind::Group),
            "the picker returns to host selection"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closing_the_last_tab_opens_the_project_picker_without_reusing_it() {
        let (client, _server) = daemon(vec![
            ("session.delete", json!({"deleted": true})),
            (
                "project.list",
                json!({"projects": [{"group": "work", "name": "demo", "path": "/projects/work/demo"}], "groups": ["work"]}),
            ),
        ]);
        let mut daemons = Daemons::local(client);
        let mut app = App::new("s1", "m");
        app.tabs[0].daemon = Daemon::Local;
        app.tabs[0].cwd = "/projects/work/demo".to_owned();
        app.tab_mut().hydrated = true;

        apply_action(&mut daemons, &mut app, "m", Action::CloseTab)
            .await
            .expect("close last tab");

        assert_eq!(app.tabs.len(), 1, "an empty landing tab replaces it");
        assert_eq!(app.tab().session, "");
        assert_eq!(app.tab().cwd, "");
        assert_eq!(
            app.picker.as_ref().map(|picker| picker.kind),
            Some(app::PickerKind::Group),
            "the project manager opens instead of reusing the last project"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_the_last_tab_starts_a_fresh_session_on_the_host() {
        let (client, _server) = deleting_project_replies();
        let mut daemons = Daemons::local(client);
        let mut app = App::new("s1", "m");
        app.tabs[0].daemon = Daemon::Local;
        app.tabs[0].cwd = "/projects/work/one".to_owned();
        app.tab_mut().hydrated = true;
        app.daemons = vec![Daemon::Local];

        apply_project_action(
            &mut daemons,
            &mut app,
            "m",
            Action::ProjectDelete(Daemon::Local, "work/one".to_owned()),
        )
        .await
        .expect("delete");

        assert_eq!(app.tabs.len(), 1, "a fresh tab replaces the last one");
        assert_eq!(app.tab().session, "fresh");
        assert_eq!(app.tab().cwd, "/projects/work/two");
        assert_eq!(
            app.picker.as_ref().map(|picker| picker.kind),
            Some(app::PickerKind::Group),
            "the picker returns to host selection"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn project_command_lists_only_local_groups() {
        let local = vec![
            (
                "model.list",
                json!([{"id": "m", "context_limit": 1_000_000}]),
            ),
            (
                "session.list",
                json!([session_row("s1", "/projects/work/blah")]),
            ),
            (
                "project.list",
                json!({"projects": [{"group": "work", "name": "blah", "path": "/projects/work/blah"}], "groups": ["work"]}),
            ),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ];
        let (local, _local_server) = daemon(local);
        let remote = vec![
            (
                "model.list",
                json!([{"id": "m", "context_limit": 1_000_000}]),
            ),
            ("session.list", json!([])),
            (
                "project.list",
                json!({"projects": [{"group": "work", "name": "cheese", "path": "/projects/work/cheese"}], "groups": ["tamberine", "work"]}),
            ),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ];
        let (remote, _remote_server) = daemon(remote);
        let mut daemons = Daemons::local(local).with_remote(remote);
        let backend = ratatui::backend::TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut stream = typed("/project");
        stream.push(press(crossterm::event::KeyCode::Enter));
        run_with(
            &mut daemons,
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(stream),
        )
        .await
        .expect("run");

        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(!screen.contains("remote:"), "{screen}");
        assert!(!screen.contains("tamberine"), "{screen}");
        assert!(screen.contains("work (1 project)"), "{screen}");
        assert!(screen.contains("+ create group"), "{screen}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_handed_over_session_becomes_a_tab_on_the_remote_daemon() {
        let (local, _local_server) = daemon(vec![(
            "project.list",
            json!({
                "projects": [{
                    "group": "work",
                    "name": "demo",
                    "path": "/projects/work/demo",
                    "folders": 0,
                    "files": 0,
                    "locked": true,
                    "lock_reason": "handed over to remote"
                }],
                "groups": ["work"]
            }),
        )]);
        let (remote, _remote_server) = daemon(vec![
            (
                "session.list",
                json!([session_row("s1", "/remote/projects/work/demo")]),
            ),
            (
                "events.replay",
                json!({"events": [
                    {"kind": "turn.started", "payload": {"prompt": "hello"}},
                    {"kind": "turn.completed", "payload": {}}
                ]}),
            ),
            ("events.subscribe", json!({"subscription_id": 1})),
        ]);
        let mut daemons = Daemons::local(local).with_remote(remote);
        let mut app = App::new("s1", "m");
        app.tab_mut().cwd = "/projects/work/demo".to_owned();
        app.handover = Some(app::HandoverProgress::new(
            "job-1",
            "work",
            "demo",
            "over",
            "s1",
            crate::clock::now(),
        ));
        let frame = json!({
            "method": "project.handover.done",
            "params": {"job_id": "job-1", "group": "work", "name": "demo", "direction": "over"}
        });

        after_handover_done(&mut daemons, &mut app, "m", &frame).await;

        assert!(app.handover.is_none(), "the progress overlay is gone");
        assert_eq!(
            app.tab().daemon,
            Daemon::Remote,
            "the same session is prompted from the remote host now"
        );
        assert_eq!(app.tab().session, "s1");
        assert_eq!(
            app.tabs.len(),
            1,
            "the session is one tab, not one per host: {:?}",
            app.tabs.iter().map(|tab| &tab.session).collect::<Vec<_>>()
        );
        let notice = &app.tab().transcript.last().expect("notice").text;
        assert!(notice.contains("handed over to remote"), "{notice}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_locked_project_is_selectable_but_only_handback_is_allowed() {
        let (client, _server) = daemon(vec![("session.list", json!([]))]);
        let mut daemons = Daemons::local(client);
        let mut app = App::new("s1", "m");
        let mut project = app::ProjectItem::new(
            "work".to_owned(),
            "demo".to_owned(),
            "/projects/work/demo".to_owned(),
            0,
            0,
        );
        project.locked = true;
        project.lock_reason = "handed over to remote".to_owned();
        app.set_projects(Daemon::Local, vec![project], vec!["work".to_owned()]);

        apply_project_action(
            &mut daemons,
            &mut app,
            "m",
            Action::ProjectPicked(Daemon::Local, "work/demo".to_owned()),
        )
        .await
        .expect("select locked project");

        assert_eq!(app::project_label(&app.tab().cwd), "work/demo");
        assert!(
            app.tab().session.is_empty(),
            "no session is created for a locked project"
        );
        let transcript = &app.tab().transcript.last().expect("notice").text;
        assert!(transcript.contains("locked"), "{transcript}");
        assert!(transcript.contains("/handback"), "{transcript}");
        assert!(locked_action_message(&app, &Action::Submit("hi".to_owned())).is_some());
        assert!(locked_action_message(&app, &Action::NewTab).is_some());
        assert!(locked_action_message(&app, &Action::Command("/term".to_owned())).is_some());
        assert!(locked_action_message(&app, &Action::Command("/handback".to_owned())).is_none());
        assert!(locked_action_message(&app, &Action::ToggleHandover).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn project_command_switches_the_tab_to_a_project() {
        let mut replies = startup_replies();
        replies.push((
            "project.list",
            json!({"projects": [{"group": "work", "name": "sa", "path": "/projects/work/sa"}]}),
        ));
        replies.push(("session.cwd", json!({"cwd": "/projects/work/sa"})));
        let (client, server) = daemon(replies);
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut stream = typed("/project work/sa");
        stream.push(press(crossterm::event::KeyCode::Enter));
        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(stream),
        )
        .await
        .expect("run");

        let seen = server.await.expect("server");
        assert!(
            seen.iter()
                .any(|r| r["method"] == "session.cwd" && r["params"]["cwd"] == "/projects/work/sa"),
            "/project must switch the session to the project directory: {seen:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn project_with_no_argument_opens_the_picker() {
        let mut replies = startup_replies();
        replies.push((
            "project.list",
            json!({"projects": [{"group": "work", "name": "sa", "path": "/projects/work/sa"}]}),
        ));
        let (client, _server) = daemon(replies);
        let backend = ratatui::backend::TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut stream = typed("/project");
        stream.push(press(crossterm::event::KeyCode::Enter));
        let quit = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        stream.push(quit);
        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(stream),
        )
        .await
        .expect("run");

        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(screen.contains("work"), "the group is shown:\n{screen}");
        assert!(
            screen.contains("+ create group"),
            "creating a group is offered:\n{screen}"
        );
    }

    #[tokio::test]
    async fn shift_enter_never_sends_the_message() {
        // the terminal reports the shift key itself, then sends a bare carriage return.
        let (client, server) = daemon(startup_replies());
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut stream = typed("first line");
        stream.push(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new_with_kind(
                crossterm::event::KeyCode::Modifier(crossterm::event::ModifierKeyCode::LeftShift),
                crossterm::event::KeyModifiers::SHIFT,
                crossterm::event::KeyEventKind::Press,
            ),
        ));
        stream.push(press(crossterm::event::KeyCode::Enter));
        stream.extend(typed("second line"));
        // shift goes up, so the next enter is a send.
        stream.push(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new_with_kind(
                crossterm::event::KeyCode::Modifier(crossterm::event::ModifierKeyCode::LeftShift),
                crossterm::event::KeyModifiers::SHIFT,
                crossterm::event::KeyEventKind::Release,
            ),
        ));
        stream.push(press(crossterm::event::KeyCode::Enter));

        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(stream),
        )
        .await
        .expect("run");

        let seen = server.await.expect("server");
        let started: Vec<&Value> = seen
            .iter()
            .filter(|request| request["method"] == "turn.start")
            .collect();
        assert_eq!(
            started.len(),
            1,
            "one turn only, started by the plain enter: {seen:?}"
        );
        assert_eq!(
            started[0]["params"]["prompt"], "first line\nsecond line",
            "the shift+enter made a new line inside the prompt"
        );
    }

    #[tokio::test]
    async fn a_reported_shift_enter_never_sends_the_message() {
        // a terminal that puts the modifier in the key event: the same outcome.
        let (client, server) = daemon(startup_replies());
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut stream = typed("first line");
        stream.push(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::SHIFT,
            ),
        ));
        stream.extend(typed("second line"));
        stream.push(press(crossterm::event::KeyCode::Enter));

        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(stream),
        )
        .await
        .expect("run");

        let seen = server.await.expect("server");
        let started: Vec<&Value> = seen
            .iter()
            .filter(|request| request["method"] == "turn.start")
            .collect();
        assert_eq!(started.len(), 1, "one turn only: {seen:?}");
        assert_eq!(
            started[0]["params"]["prompt"], "first line\nsecond line",
            "shift+enter made a new line inside the prompt"
        );
    }

    #[tokio::test]
    async fn a_command_reaches_the_daemon() {
        // "/help" is answered from local state, but it must not reach turn.start.
        let (client, server) = daemon(startup_replies());
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut stream = typed("/help");
        stream.push(press(crossterm::event::KeyCode::Enter));

        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(stream),
        )
        .await
        .expect("run");

        let seen = server.await.expect("server");
        assert!(
            !seen.iter().any(|r| r["method"] == "turn.start"),
            "a slash command is not a prompt"
        );
    }

    #[tokio::test]
    async fn a_bare_dot_asks_the_daemon_to_continue() {
        // resuming is a request to carry on, not a prompt of one character.
        let (client, server) = daemon(startup_replies());
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut stream = typed(".");
        stream.push(press(crossterm::event::KeyCode::Enter));
        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(stream),
        )
        .await
        .expect("run");

        let seen = server.await.expect("server");
        let started = seen
            .iter()
            .find(|request| request["method"] == "turn.start")
            .expect("a turn must be started");
        assert_eq!(
            started["params"]["continue_final"], true,
            "a bare dot carries the answer on: {started:?}"
        );
    }

    #[tokio::test]
    async fn ordinary_text_is_not_a_continue() {
        let (client, server) = daemon(startup_replies());
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let mut stream = typed("hello");
        stream.push(press(crossterm::event::KeyCode::Enter));
        run_with(
            &mut Daemons::local(client),
            Landing::Existing(Some("s1".to_owned())),
            &mut terminal,
            keys(stream),
        )
        .await
        .expect("run");

        let seen = server.await.expect("server");
        let started = seen
            .iter()
            .find(|request| request["method"] == "turn.start")
            .expect("a turn must be started");
        assert_eq!(started["params"]["continue_final"], false);
    }
}

/// lists, opens or switches projects for the active tab's daemon.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn project_command(
    client: &mut Client,
    app: &mut App,
    fallback_model: &str,
    name: &str,
    arg: &str,
    daemon: Daemon,
) -> Result<(), String> {
    let (projects, mut groups) = list_projects(client).await?;
    for project in &projects {
        if !groups.contains(&project.group) {
            groups.push(project.group.clone());
        }
    }
    groups.sort();
    app.set_projects(daemon, projects, groups);
    if name == "/projects" {
        let projects = app.projects.get(&daemon).cloned().unwrap_or_default();
        let groups = app.project_groups.get(&daemon).cloned().unwrap_or_default();
        let mut rows = Vec::new();
        for group in groups {
            let members: Vec<_> = projects
                .iter()
                .filter(|project| project.group == group)
                .collect();
            rows.push(format!("{}:", app::group_summary(&group, members.len())));
            for project in members {
                rows.push(format!("  {}", project.summary()));
            }
        }
        let heading = "projects:".to_owned();
        let message = if rows.is_empty() {
            format!("{heading} none")
        } else {
            format!("{heading}\n{}", rows.join("\n"))
        };
        app.tab_mut().push(app::Role::System, message);
        return Ok(());
    }
    if arg.is_empty() {
        app.open_group_picker();
        return Ok(());
    }
    let chosen = app
        .projects
        .get(&daemon)
        .and_then(|projects| projects.iter().find(|project| project.key() == arg))
        .cloned();
    if let Some(project) = chosen {
        if project.locked {
            enter_locked_project(
                client,
                app,
                fallback_model,
                arg,
                &project.path,
                &project.lock_reason,
            )
            .await;
        } else if app.tab().session.is_empty() {
            enter_project(client, app, fallback_model, daemon, arg, &project.path).await;
        } else {
            set_project(client, app, daemon, arg, &project.path).await;
        }
    } else {
        app.tab_mut().push(
            app::Role::Error,
            format!("no such project: {arg} — /project to choose or add"),
        );
    }
    Ok(())
}

/// runs one slash command. returns true when the operator asked to quit.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn run_command(
    client: &mut Client,
    app: &mut App,
    fallback_model: &str,
    command: &str,
    daemon: Daemon,
) -> Result<bool, String> {
    let (name, arg) = command
        .split_once(' ')
        .map_or((command, ""), |(head, tail)| (head, tail.trim()));
    let sid = app.tab().session.clone();
    match name {
        "/cancel" => {
            drop(rpc(client, "turn.cancel", json!({"session_id": sid})).await);
        }
        "/project" | "/projects" => {
            project_command(client, app, fallback_model, name, arg, daemon).await?;
        }
        "/providers" | "/provider" => match rpc(client, "provider.list", json!({})).await {
            Ok(list) => {
                app.set_providers(daemon, parse_provider_list(&list));
                app.open_provider_picker(daemon);
            }
            Err(err) => app.tab_mut().push(app::Role::Error, err),
        },
        "/effort" if arg.is_empty() => {
            // the catalog is read at startup, so refresh it when there is nothing to
            // offer yet.
            if app.effort_levels(app.tab()).is_empty() {
                app.served = model_catalog(client).await.into_iter().collect();
            }
            // the levels the daemon advertises for this model.
            let model = app.tab().status.model.clone();
            let current = app.tab().status.effort.clone();
            let levels = app.effort_levels(app.tab());
            if levels.is_empty() {
                app.tab_mut().push(
                    app::Role::System,
                    format!("{model}: the endpoint advertises no effort levels"),
                );
            } else {
                let items = levels
                    .into_iter()
                    .map(|level| app::PickerItem {
                        label: if level == current {
                            format!("{level} (current)")
                        } else {
                            level.clone()
                        },
                        id: level,
                    })
                    .collect();
                app.open_picker(app::PickerKind::Effort, format!("{model} effort"), items);
            }
        }
        "/checkpoints" => match rpc(
            client,
            "checkpoint.list",
            json!({"session_id": app.tab().session}),
        )
        .await
        {
            Ok(list) => {
                let entries = list.as_array().cloned().unwrap_or_default();
                let rows: Vec<String> = entries
                    .iter()
                    .map(|row| {
                        let id = row["id"].as_str().unwrap_or("?");
                        let at = row["at"].as_u64().unwrap_or_default();
                        format!("{} · {}", app::short_id(id), app::when(at))
                    })
                    .collect();
                app.tab_mut().push(
                    app::Role::System,
                    answer("no checkpoints in this workspace", &rows),
                );
            }
            Err(err) => app.tab_mut().push(app::Role::Error, err),
        },
        "/effort" => set_effort(client, app, arg).await,
        "/exit" | "/quit" => return Ok(true),
        // a shell on the daemon's host: the client draws it, the daemon runs it.
        "/term" => {
            let cwd = app.tab().cwd.clone();
            let (width, height) = app.viewport;
            // the shell floats over the screen at four fifths of it, and the pty is sized to
            // the cells inside that window rather than the window itself.
            let (cols, rows) = ui::term_inner(width, height);
            match rpc(
                client,
                "term.open",
                json!({"cwd": cwd, "cols": cols, "rows": rows}),
            )
            .await
            {
                Ok(result) => {
                    let id = result
                        .get("term_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    app.open_term(id, cols, rows);
                }
                Err(err) => app.tab_mut().push(app::Role::Error, err),
            }
        }
        "/help" => {
            app.tab_mut().push(app::Role::System, app::HELP_COMMANDS);
        }
        // one command is one answer: a reply is a single entry, however many rows it lists.
        "/lsp" => match rpc(client, "lsp.list", json!({})).await {
            Ok(list) => {
                let servers = list
                    .get("servers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let rows: Vec<String> = servers
                    .iter()
                    .map(|row| {
                        let name = row["name"].as_str().unwrap_or("?");
                        let (ink, state) = match (
                            row["installed"].as_bool().unwrap_or(false),
                            row["running"].as_bool().unwrap_or(false),
                        ) {
                            (_, true) => (RUNNING_INK, "running"),
                            (true, false) => (OK_INK, "installed"),
                            (false, false) => (BAD_INK, "missing"),
                        };
                        // the version is a detail, not a verdict: it stays faint.
                        let version = row["version"]
                            .as_str()
                            .filter(|version| !version.is_empty())
                            .map_or_else(String::new, |version| {
                                format!(" {FAINT_INK}({version}){INK_OFF}")
                            });
                        format!("{ink}{name}{INK_OFF}: {state}{version}")
                    })
                    .collect();
                app.tab_mut().push(
                    app::Role::System,
                    answer("no language servers configured", &rows),
                );
            }
            Err(err) => app.tab_mut().push(app::Role::Error, err),
        },
        "/mcp" => match rpc(client, "mcp.list", json!({})).await {
            Ok(list) => {
                let servers = list.as_array().cloned().unwrap_or_default();
                let rows: Vec<String> = servers
                    .iter()
                    .map(|row| {
                        let name = row["name"].as_str().unwrap_or("?");
                        row["error"].as_str().map_or_else(
                            || {
                                let tools = row["tools"]
                                    .as_array()
                                    .map(|tools| {
                                        tools
                                            .iter()
                                            .filter_map(|tool| tool.as_str())
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    })
                                    .unwrap_or_default();
                                format!("{name}: {tools}")
                            },
                            |error| format!("{name}: {error}"),
                        )
                    })
                    .collect();
                app.tab_mut().push(
                    app::Role::System,
                    answer("no mcp servers configured", &rows),
                );
            }
            Err(err) => app.tab_mut().push(app::Role::Error, err),
        },
        "/model" if !arg.is_empty() => set_model(client, app, arg).await,
        "/new" => {
            let cwd = tab_cwd(app);
            match create_session(client, &cwd).await {
                Ok(id) => {
                    if let Err(err) = sync_tabs(client, app, fallback_model, &cwd, daemon).await {
                        app.tab_mut().push(app::Role::Error, err);
                    } else if let Some(index) = app.tabs.iter().position(|tab| tab.session == id) {
                        app.switch_tab(index);
                    }
                }
                Err(err) => app.tab_mut().push(app::Role::Error, err),
            }
        }
        "/rewind" if !arg.is_empty() => {
            let session = app.tab().session.clone();
            match rpc(
                client,
                "checkpoint.rewind",
                json!({"session_id": session, "id": arg}),
            )
            .await
            {
                Ok(done) => {
                    let files = done.get("files").and_then(Value::as_u64).unwrap_or(0);
                    app.tab_mut().push(
                        app::Role::System,
                        format!("rewound to {} · {files} files restored", app::short_id(arg)),
                    );
                }
                Err(err) => app.tab_mut().push(app::Role::Error, err),
            }
        }
        "/rewind" => app
            .tab_mut()
            .push(app::Role::System, "usage: /rewind <checkpoint id>"),
        "/resume" => {
            // every live session is already a tab, so what is worth bringing
            // back is a session that was closed while working in this directory. the list is
            // this daemon's: the closed session has to come back on the host it was on.
            let cwd = app.tab().cwd.clone();
            match rpc(client, "session.list", json!({"include_deleted": true})).await {
                Ok(list) => {
                    let mut rows: Vec<&Value> = list
                        .as_array()
                        .map(|rows| {
                            rows.iter()
                                .filter(|row| {
                                    row["state"] == "deleted"
                                        && row["cwd"].as_str() == Some(cwd.as_str())
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    rows.sort_by_key(|row| {
                        std::cmp::Reverse(row["updated_at"].as_i64().unwrap_or_default())
                    });
                    let items: Vec<app::PickerItem> = rows
                        .iter()
                        .take(RESUME_LIMIT)
                        .filter_map(|row| {
                            let id = row["id"].as_str()?;
                            let cwd = row["cwd"].as_str().unwrap_or_default();
                            let name = std::path::Path::new(cwd).file_name().map_or_else(
                                || cwd.to_owned(),
                                |name| name.to_string_lossy().into_owned(),
                            );
                            let short: String = id.chars().take(8).collect();
                            Some(app::PickerItem {
                                id: id.to_owned(),
                                label: format!("{name} ({short})"),
                            })
                        })
                        .collect();
                    if items.is_empty() {
                        app.tab_mut()
                            .push(app::Role::System, "no closed sessions in this directory");
                    } else {
                        app.open_picker(app::PickerKind::Resume, "resume", items);
                    }
                }
                Err(err) => app.tab_mut().push(app::Role::Error, err),
            }
        }
        _ => app
            .tab_mut()
            .push(app::Role::System, "unknown command, /help"),
    }
    Ok(false)
}

/// the colours a listing uses for a state: green for a server that is there, red for one
/// that is not. a notice is ours, so it may colour its own rows.
const OK_INK: &str = "\x1b[32m";
const RUNNING_INK: &str = "\x1b[1;32m";
const BAD_INK: &str = "\x1b[31m";
const FAINT_INK: &str = "\x1b[2m";
const INK_OFF: &str = "\x1b[0m";

/// a command's answer is one message. rows are joined rather than pushed one at a time: a
/// command that lists ten servers is still one reply, and ten separate entries in the
/// transcript read as ten answers to ten questions.
fn answer(empty: &str, rows: &[String]) -> String {
    if rows.is_empty() {
        empty.to_owned()
    } else {
        rows.join("\n")
    }
}

/// sets the session's reasoning effort on the daemon, and says so in the transcript. the
/// view only follows a change the daemon accepted, so it never shows a level a turn will
/// not use.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn set_effort(client: &mut Client, app: &mut App, level: &str) {
    let sid = app.tab().session.clone();
    match rpc(
        client,
        "model.effort",
        json!({"session_id": sid, "effort": level}),
    )
    .await
    {
        Ok(_) => {
            app.tab_mut().status.effort = level.to_owned();
            app.touch();
            app.tab_mut()
                .push(app::Role::System, format!("effort: {level}"));
        }
        Err(err) => app.tab_mut().push(app::Role::Error, err),
    }
}

/// points the session at another model. a model the daemon refuses leaves the view on the
/// one it is really using.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn set_model(client: &mut Client, app: &mut App, model: &str) {
    let sid = app.tab().session.clone();
    match rpc(
        client,
        "model.select",
        json!({"session_id": sid, "model": model}),
    )
    .await
    {
        Ok(_) => {
            app.tab_mut().status.model = model.to_owned();
            app.touch();
            app.tab_mut()
                .push(app::Role::System, format!("model: {model}"));
        }
        Err(err) => app.tab_mut().push(app::Role::Error, err),
    }
}

/// `/goal <text>` sets the goal and starts working toward it; `status` and `stop` report and
/// close it. the daemon owns the loop, so closing the window leaves it running.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn goal_command(client: &mut Client, app: &mut App, arg: &str) {
    let sid = app.tab().session.clone();
    if sid.is_empty() {
        app.tab_mut().push(
            app::Role::Error,
            "open a project session before setting a goal".to_owned(),
        );
        return;
    }
    let arg = arg.trim();
    if arg.is_empty() || arg == "status" {
        match rpc(client, "goal.status", json!({"session_id": sid})).await {
            Ok(status) => {
                let line = describe_goal(&status);
                app.tab_mut().push(app::Role::System, line);
            }
            Err(err) => app.tab_mut().push(app::Role::Error, err),
        }
        return;
    }
    if arg == "stop" {
        match rpc(client, "goal.stop", json!({"session_id": sid})).await {
            Ok(status) => {
                let summary = status
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("stopped by you");
                app.tab_mut().push(
                    app::Role::System,
                    format!("goal loop stopped \u{00b7} {summary}"),
                );
            }
            Err(err) => app.tab_mut().push(app::Role::Error, err),
        }
        return;
    }
    match rpc(client, "goal.set", json!({"session_id": sid, "text": arg})).await {
        Ok(status) => {
            let max = status
                .get("max_iterations")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            app.tab_mut().push(
                app::Role::System,
                format!("goal set \u{00b7} stops after {max} nudges"),
            );
            if let Err(err) = send_prompt(client, app, arg).await {
                app.tab_mut().push(app::Role::Error, err);
            }
        }
        Err(err) => app.tab_mut().push(app::Role::Error, err),
    }
}

/// the one-line answer `/goal status` shows.
fn describe_goal(status: &Value) -> String {
    if !status["active"].as_bool().unwrap_or(false) {
        return status["summary"].as_str().map_or_else(
            || "no active goal \u{00b7} /goal <text> to set one".to_owned(),
            |summary| format!("no active goal \u{00b7} last result: {summary}"),
        );
    }
    format!(
        "goal: {}\n  nudges: {} of {}",
        status["text"].as_str().unwrap_or_default(),
        status["iterations"].as_u64().unwrap_or_default(),
        status["max_iterations"].as_u64().unwrap_or_default()
    )
}

/// sends a prompt: steers the running turn if there is one, otherwise starts a new
/// turn. returns true when the text went to the turn that was already running.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn send_prompt(client: &mut Client, app: &mut App, prompt: &str) -> Result<bool, String> {
    let sid = app.tab().session.clone();
    // a bare dot means "carry on": it carries the interrupted answer forward instead of
    // asking the model a question it has already been asked.
    let continues = prompt.trim() == ".";
    let images: Vec<serde_json::Value> = app
        .tab()
        .attachments
        .iter()
        .map(|a| json!({"media_type": a.media_type, "data": a.data, "name": a.name}))
        .collect();
    // the composer is empty by now, so the pictures are cleared here: whatever happens to
    // the send, nothing on screen may still claim an image is attached. steering carries no
    // image, so it is the one path that used to leave the preview up for good.
    app.tab_mut().attachments.clear();
    // a prompt sent while a turn runs redirects it rather than being refused.
    if app.tab().status.turn_running {
        match rpc(
            client,
            "turn.steer",
            json!({"session_id": sid, "prompt": prompt}),
        )
        .await
        {
            Ok(_) => return Ok(true),
            // the daemon has no turn for this session, so this window's idea of
            // "running" is stale. start a real turn instead of losing the text.
            Err(err) => {
                app.tab_mut().status.turn_running = false;
                app.tab_mut().push(
                    app::Role::System,
                    format!("no turn to steer ({err}); sending as a new turn"),
                );
            }
        }
    }
    app.tab_mut().status.turn_running = true;
    app.touch();
    match rpc(
        client,
        "turn.start",
        json!({
            "session_id": sid,
            "prompt": prompt,
            "detach": false,
            "continue_final": continues,
            "images": images,
        }),
    )
    .await
    {
        Ok(_) => {}
        Err(err) => {
            app.tab_mut().status.turn_running = false;
            app.tab_mut()
                .push(app::Role::Error, format!("turn.start failed: {err}"));
        }
    }
    Ok(false)
}

/// applies one notification from the daemon it came from to the view.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn apply_frame(
    client: &mut Client,
    app: &mut App,
    from: Daemon,
    frame: &Value,
    fallback_model: &str,
) -> Result<(), String> {
    let method = frame
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if handover_frame(app, method, frame) {
        return Ok(());
    }
    match method {
        "event" => {
            let sid = frame
                .pointer("/params/session_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let kind = frame
                .pointer("/params/kind")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(tab) = app.tab_for(sid) {
                tab.on_event(
                    kind,
                    frame.pointer("/params/payload").unwrap_or(&Value::Null),
                );
            }
        }
        "sessions.changed" => {
            // a session was created or deleted somewhere: every window shows every session on
            // that daemon, so bring its tabs back in line. the other daemon's tabs are its
            // own business, and this frame says nothing about them.
            let cwd = tab_cwd(app);
            if let Err(err) = sync_tabs(client, app, fallback_model, &cwd, from).await {
                app.tab_mut().push(app::Role::Error, err);
            }
        }
        "project.update.done" => finish_git_job(app, frame, None),
        "project.update.error" => finish_git_job(
            app,
            frame,
            Some(
                frame
                    .pointer("/params/error")
                    .and_then(Value::as_str)
                    .unwrap_or("update failed"),
            ),
        ),
        "provider.verify.done" => {
            let job = frame
                .pointer("/params/job_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let models: Vec<String> = frame
                .pointer("/params/models")
                .and_then(Value::as_array)
                .map(|models| {
                    models
                        .iter()
                        .filter_map(|model| model.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let latency_ms = frame
                .pointer("/params/latency_ms")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            app.provider_verify_done(job, &models, latency_ms);
        }
        "provider.verify.error" => {
            let job = frame
                .pointer("/params/job_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let error = frame
                .pointer("/params/error")
                .and_then(Value::as_str)
                .unwrap_or("verification failed");
            app.provider_verify_error(job, error);
        }
        "project.clone" => {
            let job = frame
                .pointer("/params/job_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(clone) = app.clone.as_mut().filter(|clone| clone.job_id == job) {
                clone.stage = frame
                    .pointer("/params/stage")
                    .and_then(Value::as_str)
                    .unwrap_or(clone.stage.as_str())
                    .to_owned();
                app.touch();
            }
        }
        "project.clone.done" => {
            let job = frame
                .pointer("/params/job_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if app.clone.as_ref().is_some_and(|clone| clone.job_id == job) {
                app.clone = None;
                let key = frame
                    .pointer("/params/key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let path = frame
                    .pointer("/params/path")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if let Ok((projects, groups)) = list_projects(client).await {
                    app.set_projects(from, projects, groups);
                }
                app.tab_mut()
                    .push(app::Role::System, format!("project cloned: {key}"));
                enter_project(client, app, fallback_model, from, &key, &path).await;
                app.touch();
            }
        }
        "project.clone.error" => {
            let job = frame
                .pointer("/params/job_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(clone) = app.clone.take().filter(|clone| clone.job_id == job) {
                let error = frame
                    .pointer("/params/error")
                    .and_then(Value::as_str)
                    .unwrap_or("clone failed")
                    .to_owned();
                app.tab_mut().push(app::Role::Error, error.clone());
                app.project_form = Some(app::ProjectForm {
                    daemon: from,
                    group: clone.group,
                    name: clone.name,
                    url: clone.url,
                    field: 0,
                    error: Some(error),
                });
                app.touch();
            }
        }
        // the daemon's shell said something: parse it into the screen and draw.
        "term.output" => {
            let id = frame
                .pointer("/params/term_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(term) = app.term.as_mut().filter(|term| term.id == id) {
                let data = frame
                    .pointer("/params/data")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Ok(bytes) =
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
                {
                    term.feed(&bytes);
                    app.touch();
                }
            }
        }
        // the shell exited on its own: nothing is left to type into.
        "term.exited" => {
            let id = frame
                .pointer("/params/term_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if app.term.as_ref().is_some_and(|term| term.id == id) {
                app.term = None;
                app.touch();
                app.tab_mut()
                    .push(app::Role::System, "terminal closed".to_owned());
            }
        }
        _ => {}
    }
    Ok(())
}

/// sends the operator's keystrokes to the daemon's shell. no reply is waited on: a terminal
/// that waited for a round trip per key would feel like lag.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn send_term_input(client: &mut Client, app: &App, bytes: Vec<u8>) {
    let Some(term) = &app.term else { return };
    let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);
    drop(
        client
            .request("term.input", json!({"term_id": term.id, "data": data}))
            .await,
    );
}

/// leaves the terminal and stops the shell behind it.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn close_term(client: &mut Client, app: &mut App) {
    if let Some(term) = app.term.take() {
        drop(
            client
                .request("term.close", json!({"term_id": term.id}))
                .await,
        );
    }
    app.touch();
}

/// tells the daemon the size of the terminal the client is drawing, when it changed. the
/// screen is resized with it, so the two never disagree about where a line wraps.
#[expect(
    clippy::future_not_send,
    reason = "the tui editor holds an rc clipboard, so this future runs on the main task and is never spawned"
)]
async fn sync_term_size(client: &mut Client, app: &mut App) {
    let Some(term) = app.term.as_mut() else {
        return;
    };
    let (width, height) = app.viewport;
    let (cols, rows) = ui::term_inner(width, height);
    if !term.resize(cols, rows) {
        return;
    }
    let id = term.id.clone();
    drop(
        client
            .request(
                "term.resize",
                json!({"term_id": id, "cols": cols, "rows": rows}),
            )
            .await,
    );
    app.touch();
}
