//! terminal front end: session tabs, a framed transcript pane, prompt and status bar.
//!
//! one visual, no theming layer. the renderer is dirty-gated: a frame is only built when
//! something visible changed, so an idle session costs nothing.

pub mod app;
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

    /// adds the daemon on the other host.
    #[must_use]
    pub fn with_remote(mut self, client: Client) -> Self {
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
            last: std::time::Instant::now()
                .checked_sub(FRAME_INTERVAL)
                .unwrap_or_else(std::time::Instant::now),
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
        let now = std::time::Instant::now();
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
            let _ = crossterm::execute!(
                std::io::stdout(),
                crossterm::event::PopKeyboardEnhancementFlags
            );
        }
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::event::DisableMouseCapture,
            LeaveAlternateScreen
        );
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
            ui::picker(frame, app);
            ui::project_form_panel(frame, app);
            ui::group_form_panel(frame, app);
            ui::clone_panel(frame, app);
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
#[allow(clippy::future_not_send)]
pub async fn run(daemons: &mut Daemons, session: Option<String>, new: bool) -> Result<(), String> {
    crossterm::terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    crossterm::execute!(
        std::io::stdout(),
        EnterAlternateScreen,
        // tabs and the scroll wheel are clickable, so the terminal reports the mouse.
        crossterm::event::EnableMouseCapture
    )
    .map_err(|e| e.to_string())?;
    // without this the terminal reports shift+enter as a plain enter, and the operator's
    // newline arrives as a send. it is pushed unconditionally: asking first needs a reply
    // many terminals never send, and one that does not speak the protocol ignores the
    // sequence.
    // SA_KEYLOG writes what the terminal actually delivers, which is the only way to tell a
    // key the terminal cannot report from a key we mishandle.
    let keylog = std::env::var_os("SA_KEYLOG").map(std::path::PathBuf::from);
    if let Some(path) = &keylog {
        use std::io::Write as _;
        let mut file = std::fs::File::create(path).ok();
        if let Some(file) = file.as_mut() {
            let _ = writeln!(
                file,
                "supports_keyboard_enhancement: {:?}",
                crossterm::terminal::supports_keyboard_enhancement()
            );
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
        let _ = std::io::stdout().write_all(b"\x1b[?u");
        let _ = std::io::stdout().flush();
    }
    let _restore = Restore { enhanced };

    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend).map_err(|e| e.to_string())?;
    terminal.clear().map_err(|e| e.to_string())?;
    run_with(daemons, session, new, &mut terminal, EventStream::new()).await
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
    /// the session the window lands on.
    landing: String,
}

/// loads every attached daemon's models, projects and sessions, and picks a landing session.
#[allow(clippy::future_not_send)]
async fn startup(
    daemons: &mut Daemons,
    session: Option<String>,
    new: bool,
) -> Result<Startup, String> {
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

    let landing = landing_session(daemons, &rows, session, new, &mut project_map).await?;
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
#[allow(clippy::future_not_send)]
async fn landing_session(
    daemons: &mut Daemons,
    rows: &[(Daemon, Value)],
    session: Option<String>,
    new: bool,
    project_map: &mut std::collections::HashMap<Daemon, Vec<app::ProjectItem>>,
) -> Result<String, String> {
    if !new {
        let chosen = session
            .filter(|id| rows.iter().any(|(_, row)| row["id"] == *id))
            .or_else(|| {
                rows.iter()
                    .find(|(which, row)| *which == Daemon::Local && row["state"] == "active")
                    .and_then(|(_, row)| row["id"].as_str().map(str::to_owned))
            });
        if let Some(id) = chosen {
            return Ok(id);
        }
    }
    let Some(client) = daemons.client(Daemon::Local) else {
        return Err("the local daemon is not attached".to_owned());
    };
    // the launch directory is irrelevant: a fresh window opens the first project on the
    // host, or a default one when there are none yet; /project adds the rest.
    let (projects, _groups) = list_projects(client).await?;
    let cwd = if let Some(path) = projects.first().map(|project| project.path.clone()) {
        path
    } else {
        let added = rpc(
            client,
            "project.add",
            json!({"group": "personal", "name": "default"}),
        )
        .await?;
        added["path"].as_str().unwrap_or_default().to_owned()
    };
    let id = create_session(client, &cwd).await?;
    if let Ok((projects, _groups)) = list_projects(client).await {
        project_map.insert(Daemon::Local, projects);
    }
    Ok(id)
}

/// the interaction itself, over a terminal and an event source the caller supplies. a test
/// drives this with a test backend and a scripted key stream, which is the only way to reach
/// the loop without owning a tty.
#[allow(clippy::future_not_send)]
async fn run_with<S, B>(
    daemons: &mut Daemons,
    session: Option<String>,
    new: bool,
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
    } = startup(daemons, session, new).await?;

    // the strip is ordered by creation time so tabs never shuffle under the operator.
    rows.sort_by_key(|(_, row)| row["created_at"].as_i64().unwrap_or_default());
    let Some((first_daemon, first)) = rows.first() else {
        return Err("the daemon reported no sessions".to_owned());
    };
    let mut app = App::new(
        first["id"].as_str().unwrap_or_default().to_owned(),
        tab_model(first, &fallback_model),
    );
    app.tabs[0].daemon = *first_daemon;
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
    if let Some(index) = app.tabs.iter().position(|tab| tab.session == landing) {
        app.switch_tab(index);
    }
    // a remote daemon that was configured and did not answer is said once, here: silently
    // working locally would leave the operator thinking the swap key was broken.
    if let Some(error) = daemons.remote_error() {
        let notice = format!("remote daemon unavailable: {error}");
        app.tab_mut().push(app::Role::Error, notice);
    }

    // what the terminal actually delivers, when SA_KEYLOG names a file.
    let keylog = std::env::var_os("SA_KEYLOG").map(std::path::PathBuf::from);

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
                // animate the spinner while anything is in flight, including a clone.
                if app.clone.is_some() || app.tabs.iter().any(|t| t.status.turn_running) {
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
                        let _ = writeln!(file, "{key:?}");
                    }
                }
                action = app.on_key(key);
                // a key press must always produce a frame, even inside the throttle window.
                force_draw = true;
            }
            Incoming::Frame(from, frame) => {
                if let Some(client) = daemons.client(from) {
                    apply_frame(client, &mut app, from, &frame, &fallback_model).await?;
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
        let _ = std::io::stdout().flush();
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

/// the project and daemon-swap actions, which all speak to a daemon about projects.
#[allow(clippy::future_not_send)]
async fn apply_project_action(
    daemons: &mut Daemons,
    app: &mut App,
    fallback_model: &str,
    action: Action,
) -> Result<Flow, String> {
    match action {
        Action::SwapDaemon => {
            let target = app.tab().daemon.other();
            let reason = daemons.remote_error().map(str::to_owned);
            if let Some(client) = daemons.client(target) {
                swap_daemon(client, app, fallback_model, target).await;
            } else {
                let why = reason.unwrap_or_else(|| {
                    "no remote daemon: set SA_REMOTE and SA_DAEMON_KEY".to_owned()
                });
                app.tab_mut().push(app::Role::Error, why);
            }
        }
        Action::ProjectPicked(key) => {
            let pending = app.pending_swap.take();
            if let Some(target) = pending {
                let path = app
                    .projects
                    .get(&target)
                    .and_then(|projects| projects.iter().find(|project| project.key() == key))
                    .map(|project| project.path.clone());
                if let (Some(client), Some(path)) = (daemons.client(target), path) {
                    swap_to_project(client, app, fallback_model, target, &path).await;
                }
            } else {
                let which = app.tab().daemon;
                let path = app
                    .projects
                    .get(&which)
                    .and_then(|projects| projects.iter().find(|project| project.key() == key))
                    .map(|project| project.path.clone());
                if let (Some(client), Some(path)) = (daemons.client(which), path) {
                    enter_project(client, app, fallback_model, which, &key, &path).await;
                }
            }
        }
        Action::GroupAdd(group) => {
            let which = app.pending_swap.unwrap_or_else(|| app.tab().daemon);
            let Some(client) = daemons.client(which) else {
                return Ok(Flow::Skip);
            };
            match rpc(client, "project.group.add", json!({"group": group})).await {
                Ok(_) => {
                    if let Ok((projects, groups)) = list_projects(client).await {
                        app.set_projects(which, projects, groups);
                    }
                    app.tab_mut()
                        .push(app::Role::System, format!("group created: {group}"));
                    let pending = app.pending_swap;
                    app.open_project_picker(which, pending, &group);
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err.clone());
                    app.group_form = Some(app::GroupForm {
                        name: group,
                        error: Some(err),
                    });
                }
            }
        }
        Action::GroupDelete(group) => {
            let which = app.pending_swap.unwrap_or_else(|| app.tab().daemon);
            let Some(client) = daemons.client(which) else {
                return Ok(Flow::Skip);
            };
            match rpc(client, "project.group.delete", json!({"group": group})).await {
                Ok(_) => {
                    if let Ok((projects, groups)) = list_projects(client).await {
                        app.set_projects(which, projects, groups);
                    }
                    app.tab_mut()
                        .push(app::Role::System, format!("group deleted: {group}"));
                    let pending = app.pending_swap;
                    app.open_group_picker(which, pending);
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err);
                    let pending = app.pending_swap;
                    app.open_group_picker(which, pending);
                }
            }
        }
        Action::ProjectDelete(key) => {
            let which = app.pending_swap.unwrap_or_else(|| app.tab().daemon);
            let Some(client) = daemons.client(which) else {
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
                        app.set_projects(which, projects, groups);
                    }
                    app.tab_mut()
                        .push(app::Role::System, format!("project deleted: {key}"));
                    let pending = app.pending_swap;
                    app.open_project_picker(which, pending, group);
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err);
                    let pending = app.pending_swap;
                    app.open_project_picker(which, pending, group);
                }
            }
        }
        Action::ProjectAdd { group, name, url } => {
            let which = app.pending_swap.unwrap_or_else(|| app.tab().daemon);
            let Some(client) = daemons.client(which) else {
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
                            job_id: started["job_id"].as_str().unwrap_or_default().to_owned(),
                            group,
                            name,
                            url: trimmed,
                            stage: "starting".to_owned(),
                            started: std::time::Instant::now(),
                        });
                        app.touch();
                    }
                    Err(err) => {
                        app.tab_mut().push(app::Role::Error, err.clone());
                        app.project_form = Some(app::ProjectForm {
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
                    let key = added["key"].as_str().unwrap_or_default().to_owned();
                    let path = added["path"].as_str().unwrap_or_default().to_owned();
                    if let Ok((projects, groups)) = list_projects(client).await {
                        app.set_projects(which, projects, groups);
                    }
                    if app.pending_swap.take().is_some() {
                        swap_to_project(client, app, fallback_model, which, &path).await;
                    } else {
                        enter_project(client, app, fallback_model, which, &key, &path).await;
                    }
                }
                Err(err) => {
                    app.tab_mut().push(app::Role::Error, err);
                    app.project_form = Some(app::ProjectForm {
                        group,
                        name,
                        url,
                        field: 0,
                        error: None,
                    });
                    app.pending_swap = None;
                }
            }
        }
        _ => {}
    }
    Ok(Flow::Continue)
}

/// the queue actions: editing, dropping and taking back messages waiting for the turn.
#[allow(clippy::future_not_send)]
async fn apply_queue_action(
    daemons: &mut Daemons,
    app: &mut App,
    action: Action,
) -> Result<Flow, String> {
    match action {
        // pi's escape: take the queue back into the editor, then interrupt.
        Action::Cancel => {
            if let Some(client) = daemons.client(app.tab().daemon) {
                take_back(client, app, true).await;
            }
        }
        Action::Dequeue => {
            if let Some(client) = daemons.client(app.tab().daemon) {
                take_back(client, app, false).await;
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
#[allow(clippy::future_not_send, clippy::too_many_lines)]
async fn apply_action(
    daemons: &mut Daemons,
    app: &mut App,
    fallback_model: &str,
    action: Action,
) -> Result<Flow, String> {
    if matches!(
        &action,
        Action::SwapDaemon
            | Action::ProjectPicked(_)
            | Action::ProjectAdd { .. }
            | Action::ProjectDelete(_)
            | Action::GroupAdd(_)
            | Action::GroupDelete(_)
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
        Action::PrevTab => app.prev_tab(),
        Action::SwitchTab(index) => app.switch_tab(index),
        // every rpc below goes to the daemon the active tab is attached to: that tab's
        // files, its shell and its turn belong to that host and no other.
        Action::SwapDaemon
        | Action::ProjectPicked(_)
        | Action::ProjectAdd { .. }
        | Action::ProjectDelete(_)
        | Action::GroupAdd(_)
        | Action::GroupDelete(_) => {
            unreachable!("project actions are handled above");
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
                let _ = rpc(client, "session.restore", json!({"session_id": id})).await;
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
        Action::CloseTab => {
            // the tab being closed may be the only one on its daemon, so which daemon it
            // was is read before the tab goes.
            let which = app.tab().daemon;
            let cwd = tab_cwd(&*app);
            if let Some(client) = daemons.client(which) {
                if let Some(closed) = app.close_tab() {
                    // a closed tab is retired, not parked: sessions are tabs, not history.
                    let _ = rpc(client, "session.delete", json!({"session_id": closed})).await;
                } else {
                    // the last tab: retire it and let the strip refill, rather than
                    // leaving the window with nothing to type into.
                    let previous = app.tab().session.clone();
                    let _ = rpc(client, "session.delete", json!({"session_id": previous})).await;
                    if let Err(err) = sync_tabs(client, app, fallback_model, &cwd, which).await {
                        app.tab_mut().push(app::Role::Error, err);
                    }
                }
            }
        }
        Action::Submit(prompt) => {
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
            let which = app.tab().daemon;
            let Some(client) = daemons.client(which) else {
                return Ok(Flow::Skip);
            };
            if run_command(client, app, fallback_model, &command, which).await? {
                return Ok(Flow::Quit);
            }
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

/// the projects and groups one daemon reported.
async fn list_projects(
    client: &mut Client,
) -> Result<(Vec<app::ProjectItem>, Vec<String>), String> {
    let listed = rpc(client, "project.list", json!({})).await?;
    let projects = listed["projects"]
        .as_array()
        .map(|projects| {
            projects
                .iter()
                .filter_map(|project| {
                    Some(app::ProjectItem {
                        group: project["group"].as_str()?.to_owned(),
                        name: project["name"].as_str()?.to_owned(),
                        path: project["path"].as_str()?.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let groups = listed["groups"]
        .as_array()
        .map(|groups| {
            groups
                .iter()
                .filter_map(|group| group.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Ok((projects, groups))
}

/// the `group/name` a working directory names, as the last two path components.
fn project_key_of(cwd: &str) -> Option<String> {
    let path = std::path::Path::new(cwd);
    let name = path.file_name()?.to_str()?;
    let group = path.parent()?.file_name()?.to_str()?;
    Some(format!("{group}/{name}"))
}

/// changes the active tab to a project on its own daemon.
#[allow(clippy::future_not_send)]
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
            let cwd = result["cwd"].as_str().unwrap_or(path).to_owned();
            let branch = (daemon == Daemon::Local)
                .then(|| app::git_head(&cwd))
                .flatten();
            let tab = app.tab_mut();
            tab.cwd = cwd;
            tab.branch = branch;
            app.touch();
            app.tab_mut()
                .push(app::Role::System, format!("project: {key}"));
        }
        Err(err) => app.tab_mut().push(app::Role::Error, err),
    }
}

/// enters a project from the picker: an empty tab is repointed, a tab that already has a
/// conversation gets a new tab for the chosen project so its work is not lost.
#[allow(clippy::future_not_send)]
async fn enter_project(
    client: &mut Client,
    app: &mut App,
    fallback_model: &str,
    daemon: Daemon,
    key: &str,
    path: &str,
) {
    if !app.tab().has_content() {
        set_project(client, app, daemon, key, path).await;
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
            }
        }
        Err(err) => app.tab_mut().push(app::Role::Error, err),
    }
}

/// the session rows the daemon knows about.
async fn list_sessions(client: &mut Client) -> Result<Vec<Value>, String> {
    let list = rpc(client, "session.list", json!({})).await?;
    let mut rows = list.as_array().cloned().unwrap_or_default();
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
    created["session_id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "session.create returned no id".to_owned())
}

/// fills one tab from a session row: its directory, model, effort, title and history, then
/// subscribes it. a tab that already exists is left alone. `daemon` is the host the row came
/// from: it decides which connection the history is read over, and where the tab's files are.
#[allow(clippy::future_not_send)]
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
        app.tabs[index].daemon = daemon;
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
        let Some(events) = replay["events"].as_array() else {
            break;
        };
        for event in events {
            let kind = event["kind"].as_str().unwrap_or_default();
            match kind {
                "turn.started" => running = Some(true),
                "turn.completed" | "turn.interrupted" => running = Some(false),
                _ => {}
            }
            if let Some(tab) = app.tab_for(id) {
                // history, not generation: it must not touch the rate meter.
                tab.on_replay(kind, &event["payload"]);
            }
        }
        let more = replay["more"].as_bool().unwrap_or(false);
        let next = replay["next_seq"].as_u64().unwrap_or(from_seq);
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
    let _ = rpc(
        client,
        "events.subscribe",
        json!({"session_id": id, "from_seq": 0}),
    )
    .await;
}

/// how many events one replay page asks for.
const REPLAY_PAGE: usize = 5000;

/// brings the strip in line with one daemon: a session created anywhere becomes a tab, a
/// deleted one loses its tab, and the window never ends up with no tabs at all. the other
/// daemon's tabs are left exactly as they are.
#[allow(clippy::future_not_send)]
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
    if rows.is_empty() && daemon == Daemon::Local {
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

/// moves the active tab to the other daemon. the same project must exist there: when it
/// does the tab moves onto it, and when it does not the operator is told and offered the
/// other host's projects to choose from.
#[allow(clippy::future_not_send)]
async fn swap_daemon(client: &mut Client, app: &mut App, fallback_model: &str, target: Daemon) {
    let (projects, groups) = match list_projects(client).await {
        Ok(listed) => listed,
        Err(err) => {
            app.tab_mut()
                .push(app::Role::Error, format!("{}: {err}", target.name()));
            return;
        }
    };
    app.set_projects(target, projects.clone(), groups);
    let Some(key) = project_key_of(&tab_cwd(app)) else {
        app.tab_mut().push(
            app::Role::Error,
            format!("{}: this session is not in a project", target.name()),
        );
        app.open_group_picker(target, Some(target));
        return;
    };
    if let Some(project) = projects.iter().find(|project| project.key() == key) {
        let path = project.path.clone();
        swap_to_project(client, app, fallback_model, target, &path).await;
    } else {
        app.tab_mut().push(
            app::Role::Error,
            format!("{} has no copy of {key} — choose a project", target.name()),
        );
        app.open_group_picker(target, Some(target));
    }
}

/// moves the active tab to `path` on the other daemon, reusing a session that already works
/// there or making a fresh one.
#[allow(clippy::future_not_send)]
async fn swap_to_project(
    client: &mut Client,
    app: &mut App,
    fallback_model: &str,
    target: Daemon,
    path: &str,
) {
    let cwd = path.to_owned();
    let rows = match list_sessions(client).await {
        Ok(rows) => rows,
        Err(err) => {
            app.tab_mut()
                .push(app::Role::Error, format!("{}: {err}", target.name()));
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
    let Some(id) = row["id"].as_str().map(str::to_owned) else {
        return;
    };
    // that session is already open as a tab: land on it rather than showing it twice.
    if let Some(index) = app
        .tabs
        .iter()
        .position(|tab| tab.daemon == target && tab.session == id)
    {
        app.switch_tab(index);
        return;
    }
    let index = app.active.min(app.tabs.len().saturating_sub(1));
    let model = tab_model(&row, fallback_model);
    app.tabs[index] = app::Tab::new(id, model);
    app.tabs[index].daemon = target;
    app.touch();
    open_tab(client, app, &row, fallback_model, target).await;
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
#[allow(clippy::future_not_send)]
async fn take_back(client: &mut Client, app: &mut App, cancel: bool) {
    let sid = app.tab().session.clone();
    if let Some(texts) = take_back_queue(client, &sid).await {
        restore_queue(app, &texts);
    }
    if cancel {
        let _ = rpc(client, "turn.cancel", json!({"session_id": sid})).await;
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
            queue[key]
                .as_array()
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
#[allow(clippy::future_not_send)]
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
#[allow(clippy::future_not_send)]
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
#[allow(clippy::expect_used)]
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
#[allow(clippy::expect_used)]
mod daemon_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    /// a scripted daemon on the far end of a socketpair. it answers the named methods with
    /// canned results and records every request, so a test can assert what the client
    /// actually asked the daemon to do.
    fn daemon(
        replies: Vec<(&'static str, Value)>,
    ) -> (Client, tokio::task::JoinHandle<Vec<Value>>) {
        serve(replies, false)
    }

    /// a daemon that answers in the order it was given, so a method called twice can be
    /// answered differently the second time.
    fn daemon_ordered(
        replies: Vec<(&'static str, Value)>,
    ) -> (Client, tokio::task::JoinHandle<Vec<Value>>) {
        serve(replies, true)
    }

    fn serve(
        replies: Vec<(&'static str, Value)>,
        ordered: bool,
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
                let method = request["method"].as_str().unwrap_or_default();
                let result = if ordered {
                    let reply = replies.get(served).map(|(_, value)| value.clone());
                    served += 1;
                    reply
                } else {
                    replies
                        .iter()
                        .find(|(name, _)| *name == method)
                        .map(|(_, value)| value.clone())
                };
                let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": result.unwrap_or_else(|| json!({}))});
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
            Some("beta".to_owned()),
            false,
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
    async fn ctrl_g_moves_the_tab_to_the_remote_daemon() {
        let local_replies = vec![
            (
                "model.list",
                json!([{"id": "m", "context_limit": 1_000_000}]),
            ),
            (
                "session.list",
                json!([session_row("s1", "/projects/work/sa")]),
            ),
            (
                "project.list",
                json!({"projects": [{"group": "work", "name": "sa", "path": "/projects/work/sa"}]}),
            ),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ];
        let (local, local_server) = daemon(local_replies);
        // the other host has the same project but no session in it yet, so the swap makes one.
        let (remote, remote_server) = daemon(vec![
            (
                "model.list",
                json!([{"id": "m", "context_limit": 1_000_000}]),
            ),
            (
                "project.list",
                json!({"projects": [{"group": "work", "name": "sa", "path": "/projects/work/sa"}]}),
            ),
            ("session.list", json!([])),
            ("session.create", json!({"session_id": "r1"})),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ]);
        let mut daemons = Daemons::local(local).with_remote(remote);
        let backend = ratatui::backend::TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let swap = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('g'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        let quit = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        run_with(
            &mut daemons,
            Some("s1".to_owned()),
            false,
            &mut terminal,
            keys(vec![swap, quit]),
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
        assert!(screen.contains("1R"), "the tab is on remote now:\n{screen}");
        assert!(screen.contains(" remote "), "{screen}");

        drop(daemons);
        let remote_seen = remote_server.await.expect("remote");
        assert!(
            remote_seen
                .iter()
                .any(|r| r["method"] == "session.create"
                    && r["params"]["cwd"] == "/projects/work/sa"),
            "the other host got a session for the same project: {remote_seen:?}"
        );
        assert!(
            remote_seen
                .iter()
                .any(|r| r["method"] == "events.subscribe"),
            "its history is subscribed: {remote_seen:?}"
        );
        let local_seen = local_server.await.expect("local");
        assert!(
            !local_seen.iter().any(|r| r["method"] == "session.create"),
            "the local daemon was left alone: {local_seen:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ctrl_g_without_the_project_offers_the_other_daemon_s_projects() {
        let local_replies = vec![
            (
                "model.list",
                json!([{"id": "m", "context_limit": 1_000_000}]),
            ),
            (
                "session.list",
                json!([session_row("s1", "/projects/work/sa")]),
            ),
            (
                "project.list",
                json!({"projects": [{"group": "work", "name": "sa", "path": "/projects/work/sa"}]}),
            ),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ];
        let (local, _local_server) = daemon(local_replies);
        let (remote, _remote_server) = daemon(vec![
            (
                "model.list",
                json!([{"id": "m", "context_limit": 1_000_000}]),
            ),
            (
                "project.list",
                json!({"projects": [{"group": "home", "name": "other", "path": "/projects/home/other"}]}),
            ),
            ("session.list", json!([])),
            ("events.replay", json!({"events": []})),
            ("events.subscribe", json!({"subscription_id": 1})),
        ]);
        let mut daemons = Daemons::local(local).with_remote(remote);
        let backend = ratatui::backend::TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let swap = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('g'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        let quit = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        run_with(
            &mut daemons,
            Some("s1".to_owned()),
            false,
            &mut terminal,
            keys(vec![swap, quit]),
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
            screen.contains("remote has"),
            "the missing project is announced in the transcript:\n{screen}"
        );
        assert!(
            screen.contains("+ create group"),
            "the other host's group picker is offered:\n{screen}"
        );
        assert!(
            screen.contains("home"),
            "its group is listed before the projects:\n{screen}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_swap_with_no_remote_says_so() {
        let (client, _server) = daemon(startup_replies());
        let backend = ratatui::backend::TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");

        let swap = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('g'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        let quit = Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        run_with(
            &mut Daemons::local(client),
            Some("s1".to_owned()),
            false,
            &mut terminal,
            keys(vec![swap, quit]),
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
            screen.contains("no remote daemon"),
            "the key says why it did nothing:\n{screen}"
        );
    }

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
            Some("s1".to_owned()),
            false,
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
            Some("s1".to_owned()),
            false,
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
            Some("s1".to_owned()),
            false,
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
            Some("s1".to_owned()),
            false,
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
            Some("s1".to_owned()),
            false,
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
            Some("s1".to_owned()),
            false,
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
            Some("s1".to_owned()),
            false,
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
            Some("s1".to_owned()),
            false,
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
            Some("s1".to_owned()),
            false,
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
            Some("s1".to_owned()),
            false,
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
            Some("s1".to_owned()),
            false,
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
#[allow(clippy::future_not_send)]
async fn project_command(
    client: &mut Client,
    app: &mut App,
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
            rows.push(format!("{group}:"));
            for project in projects.iter().filter(|project| project.group == group) {
                rows.push(format!("  {}", project.name));
            }
        }
        app.tab_mut().push(
            app::Role::System,
            answer("no projects on this daemon", &rows),
        );
        return Ok(());
    }
    if arg.is_empty() {
        app.open_group_picker(daemon, None);
        return Ok(());
    }
    let chosen = app
        .projects
        .get(&daemon)
        .and_then(|projects| projects.iter().find(|project| project.key() == arg))
        .map(|project| project.path.clone());
    if let Some(path) = chosen {
        set_project(client, app, daemon, arg, &path).await;
    } else {
        app.tab_mut().push(
            app::Role::Error,
            format!("no such project: {arg} — /project to choose or add"),
        );
    }
    Ok(())
}

/// runs one slash command. returns true when the operator asked to quit.
#[allow(clippy::future_not_send)]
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
            let _ = rpc(client, "turn.cancel", json!({"session_id": sid})).await;
        }
        "/project" | "/projects" => project_command(client, app, name, arg, daemon).await?,
        "/effort" if arg.is_empty() => {
            // the catalog is read at startup, before the daemon's background
            // probe has finished, so refresh it when there is nothing to offer.
            if app.effort_levels(app.tab()).is_empty() {
                app.served = model_catalog(client).await.into_iter().collect();
            }
            // the endpoint's own values, not a list this build invented.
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
                    let id = result["term_id"].as_str().unwrap_or_default().to_owned();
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
                let servers = list["servers"].as_array().cloned().unwrap_or_default();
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
                    let files = done["files"].as_u64().unwrap_or(0);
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
#[allow(clippy::future_not_send)]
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
#[allow(clippy::future_not_send)]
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

/// sends a prompt: steers the running turn if there is one, otherwise starts a new
/// turn. returns true when the text went to the turn that was already running.
#[allow(clippy::future_not_send)]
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
#[allow(clippy::future_not_send)]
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
    match method {
        "event" => {
            let sid = frame["params"]["session_id"].as_str().unwrap_or_default();
            let kind = frame["params"]["kind"].as_str().unwrap_or_default();
            if let Some(tab) = app.tab_for(sid) {
                tab.on_event(kind, &frame["params"]["payload"]);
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
        "project.clone" => {
            let job = frame["params"]["job_id"].as_str().unwrap_or_default();
            if let Some(clone) = app.clone.as_mut().filter(|clone| clone.job_id == job) {
                clone.stage = frame["params"]["stage"]
                    .as_str()
                    .unwrap_or(clone.stage.as_str())
                    .to_owned();
                app.touch();
            }
        }
        "project.clone.done" => {
            let job = frame["params"]["job_id"].as_str().unwrap_or_default();
            if app.clone.as_ref().is_some_and(|clone| clone.job_id == job) {
                app.clone = None;
                let key = frame["params"]["key"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let path = frame["params"]["path"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                if let Ok((projects, groups)) = list_projects(client).await {
                    app.set_projects(from, projects, groups);
                }
                app.tab_mut()
                    .push(app::Role::System, format!("project cloned: {key}"));
                if app.pending_swap.take().is_some() {
                    swap_to_project(client, app, fallback_model, from, &path).await;
                } else {
                    enter_project(client, app, fallback_model, from, &key, &path).await;
                }
                app.touch();
            }
        }
        "project.clone.error" => {
            let job = frame["params"]["job_id"].as_str().unwrap_or_default();
            if let Some(clone) = app.clone.take().filter(|clone| clone.job_id == job) {
                let error = frame["params"]["error"]
                    .as_str()
                    .unwrap_or("clone failed")
                    .to_owned();
                app.tab_mut().push(app::Role::Error, error.clone());
                app.project_form = Some(app::ProjectForm {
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
            let id = frame["params"]["term_id"].as_str().unwrap_or_default();
            if let Some(term) = app.term.as_mut().filter(|term| term.id == id) {
                let data = frame["params"]["data"].as_str().unwrap_or_default();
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
            let id = frame["params"]["term_id"].as_str().unwrap_or_default();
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
#[allow(clippy::future_not_send)]
async fn send_term_input(client: &mut Client, app: &App, bytes: Vec<u8>) {
    let Some(term) = &app.term else { return };
    let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);
    let _ = client
        .request("term.input", json!({"term_id": term.id, "data": data}))
        .await;
}

/// leaves the terminal and stops the shell behind it.
#[allow(clippy::future_not_send)]
async fn close_term(client: &mut Client, app: &mut App) {
    if let Some(term) = app.term.take() {
        let _ = client
            .request("term.close", json!({"term_id": term.id}))
            .await;
    }
    app.touch();
}

/// tells the daemon the size of the terminal the client is drawing, when it changed. the
/// screen is resized with it, so the two never disagree about where a line wraps.
#[allow(clippy::future_not_send)]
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
    let _ = client
        .request(
            "term.resize",
            json!({"term_id": id, "cols": cols, "rows": rows}),
        )
        .await;
    app.touch();
}
