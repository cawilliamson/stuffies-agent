//! the one screen layout, and the pieces it is built from. there is no theming layer:
//! adding a second visual means adding a second `render`, not a registry.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState,
};
use ratatui::Frame;

use crate::app::{self, App};

/// the tallest the composer may grow to hold a multi-line prompt.
const MAX_COMPOSER_ROWS: usize = 10;

/// the muted rule colour used across layouts.
pub const RULE: Color = Color::Rgb(0x2a, 0x30, 0x3a);

/// where a box of `inner` cells sits centred along an axis that starts at `start` and is
/// `outer` cells long.
const fn centred(start: u16, outer: u16, inner: u16) -> u16 {
    start.saturating_add(outer.saturating_sub(inner) >> 1)
}

/// the transcript for a pane, pinned to the newest content when following.
pub fn transcript(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    // the bar column is reserved even while the bar is hidden: reflowing the text as it
    // appears would invalidate the render cache and make the whole pane jump.
    let bar_column = area.width > 1;
    let text_area = if bar_column {
        Rect {
            width: area.width.saturating_sub(1),
            ..area
        }
    } else {
        area
    };
    let area = text_area;
    // rebuilding the whole transcript on every scroll keypress is what made scrolling
    // crawl, so reuse the render until the content or the width actually changes.
    let stale = {
        let tab = app.tab();
        tab.cache
            .as_ref()
            .is_none_or(|c| (c.content_rev != tab.content_rev) || (c.width != area.width))
    };
    if stale {
        let lines = {
            let tab = app.tab();
            app::transcript_lines(tab, area.width)
        };
        let tab = app.tab_mut();
        tab.cache = Some(app::Cache {
            content_rev: tab.content_rev,
            width: area.width,
            lines,
        });
    }

    let hovered = app.scrollbar_hovered;
    let tab = app.tab_mut();
    let content = tab
        .cache
        .as_ref()
        .map(|c| c.lines.clone())
        .unwrap_or_default();
    // the paragraph draws one row per line and never wraps, so the number of rows is the
    // number of lines. counting wrapped rows here overran the transcript by however much
    // the wide glyphs overflowed, and a scroll to the bottom landed on blank rows.
    tab.max_scroll =
        u16::try_from(content.len().saturating_sub(usize::from(area.height))).unwrap_or(u16::MAX);
    if tab.follow {
        tab.scroll = tab.max_scroll;
    } else {
        tab.scroll = tab.scroll.min(tab.max_scroll);
    }
    let scroll = tab.scroll;
    let span = tab.max_scroll;
    // the bar is a hint that fades after a scroll, but a bar under the pointer is what the
    // pointer is aiming at: while it is hovered it stays up, however long the operator
    // takes to click it.
    let visible = span > 0 && (tab.scroll_touched.is_some() || hovered);
    frame.render_widget(Paragraph::new(content).scroll((scroll, 0)), area);

    if visible {
        let mut bar_state =
            ScrollbarState::new(usize::from(span)).position(usize::from(scroll.min(span)));
        let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .style(Style::default().fg(RULE))
            .thumb_symbol("\u{2503}")
            .track_symbol(Some(" "))
            .begin_symbol(None)
            .end_symbol(None);
        let bar_area = Rect {
            x: area.x.saturating_add(area.width),
            y: area.y,
            width: 1,
            height: area.height,
        };
        frame.render_stateful_widget(bar, bar_area, &mut bar_state);
    }
}

/// the busy marker: a braille cycle, which reads as work in progress without a solid glyph
/// blinking on and off.
const BUSY_FRAMES: [&str; 10] = [
    "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280f}",
];

/// the frame of that marker for the current tick.
#[must_use]
pub fn busy_frame(spinner: usize) -> &'static str {
    spinner
        .checked_rem(BUSY_FRAMES.len())
        .and_then(|frame| BUSY_FRAMES.get(frame))
        .copied()
        .unwrap_or("")
}

/// shortens a tab label while keeping its trailing `[n]` marker intact, then cuts it hard
/// so the result never exceeds the budget.
fn fit_label(label: &str, max: usize) -> String {
    if label.chars().count() <= max {
        return label.to_owned();
    }
    let tail = label
        .rfind('[')
        .and_then(|at| label.get(at..))
        .unwrap_or_default()
        .to_owned();
    let room = max.saturating_sub(tail.chars().count().saturating_add(1));
    let head: String = label.chars().take(room).collect();
    let fitted = format!("{head}\u{2026}{tail}");
    if fitted.chars().count() <= max {
        return fitted;
    }
    // the marker alone can be wider than the budget, so cut to what is really there.
    let mut cut: String = fitted.chars().take(max.saturating_sub(1)).collect();
    if max > 0 {
        cut.push('\u{2026}');
    }
    cut
}

/// the widest a single tab label may be, before it is cut to keep its id marker.
const TAB_LABEL_MAX: usize = 28;

/// the cells a tab spends before its name: the busy spinner while it runs, then the number
/// that says which tab it is, and with two daemons attached which of the two it speaks to.
fn tab_prefix(app: &App, index: usize) -> String {
    let Some(tab) = app.tabs.get(index) else {
        return String::new();
    };
    let mark = if tab.status.turn_running {
        format!("{} ", busy_frame(app.spinner))
    } else {
        String::new()
    };
    // one daemon is the whole world: naming it on every tab would only take cells off the
    // name, so the tag appears only when there is a choice.
    let which = if app.multi_daemon() {
        tab.daemon.tag()
    } else {
        ""
    };
    format!("{mark}{}{which} ", index.saturating_add(1))
}

/// how many cells a tab's name may occupy once the cap and that tab's own prefix are taken
/// off. the marquee measures against the same number, or a name would scroll that fits.
#[must_use]
pub fn tab_name_room(app: &App, index: usize, cap: usize) -> usize {
    cap.saturating_sub(tab_prefix(app, index).chars().count())
}

/// one tab's text: the busy spinner, its position, and its name.
fn tab_text(app: &App, index: usize, cap: usize) -> String {
    let prefix = tab_prefix(app, index);
    // the tab is named by its directory. a name too long for the strip scrolls while it is
    // the one being looked at, so the whole of it can be read.
    let room = cap.saturating_sub(prefix.chars().count());
    let name = app.tab_name(index, room, app.marquee).unwrap_or_default();
    fit_label(&format!("{prefix}{name}"), cap)
}

/// how wide a label may be, so the active tab always fits beside its markers.
///
/// the marquee measures against the same number, or a name would scroll that already fits.
/// the width it takes is the whole strip, including the new-tab button's cells.
#[must_use]
pub fn tab_label_cap(width: usize) -> usize {
    let room = width.saturating_sub(NEW_TAB_CELLS);
    TAB_LABEL_MAX.min(room.saturating_sub(6).max(8))
}

/// the cells one tab occupies: its chip padding, its text and its close button, before any
/// divider.
fn tab_cells(label: &str) -> usize {
    label.chars().count().saturating_add(CLOSE_CELLS)
}

/// the cells a run of tabs needs, including the divider between each and the marker on
/// whichever end still has tabs hidden behind it.
fn run_cells(widths: &[usize], start: usize, end: usize) -> usize {
    let tabs: usize = widths
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .sum::<usize>()
        .saturating_add(end.saturating_sub(start).saturating_sub(1));
    tabs.saturating_add(usize::from(start > 0))
        .saturating_add(usize::from(end < widths.len()))
}

/// the run of tabs to draw: as many as fit, positioned so the active tab is on screen and
/// the strip is flush with whichever end it has reached. that is what stops the active tab
/// drifting into the middle with a dead margin beside it.
fn visible_tabs(widths: &[usize], active: usize, room: usize) -> (usize, usize) {
    let len = widths.len();
    if len == 0 {
        return (0, 0);
    }
    let active = active.min(len.saturating_sub(1));

    for count in (1..=len).rev() {
        // the window must contain the active tab, and cannot run off either end.
        let lowest = active.saturating_sub(count.saturating_sub(1));
        let highest = active.min(len.saturating_sub(count));
        // centre the active tab, then clamp: near either end the strip sits against it
        // rather than leaving the space it would have centred into.
        let start = active
            .saturating_sub(count.saturating_sub(1) >> 1)
            .clamp(lowest, highest);
        if run_cells(widths, start, start.saturating_add(count)) <= room {
            return (start, start.saturating_add(count));
        }
    }
    // a single tab that alone overflows: show it anyway, clipped.
    (active, active.saturating_add(1))
}

/// what the composer's edge announces while a turn runs, or `None` when nothing is running.
///
/// it names what is happening now rather than a word picked for the turn: `thinking` while
/// the model is generating, and the tool that is running while one is, so a command that
/// takes a minute is told apart from a model that is quiet.
fn working_word(tab: &app::Tab) -> Option<String> {
    if !tab.status.turn_running {
        return None;
    }
    if let Some(entry) = tab.transcript.iter().rev().find(|entry| entry.running) {
        let tool = entry.tool.as_deref().unwrap_or("tool");
        return Some(app::present_participle(tool));
    }
    // a tool is running but its entry is not on screen yet: its name is not known here,
    // and saying the model is thinking would be a lie.
    if tab.tool_running {
        return Some("running".to_owned());
    }
    Some("thinking".to_owned())
}

/// the cells the working label occupies on the composer's top edge. the activity run starts
/// after it rather than sweeping through the word.
fn working_label_cells(tab: &app::Tab) -> u16 {
    working_word(tab).map_or(0, |word| {
        u16::try_from(word.chars().count().saturating_add(5)).unwrap_or(0)
    })
}

/// an indeterminate run sliding along the composer's top edge. it says that work is
/// happening without pretending to know how much is left.
fn activity_bar(frame: &mut Frame<'_>, area: Rect, app: &App, skip: u16) {
    let reserved = usize::from(skip);
    if area.height == 0 || usize::from(area.width) < reserved + 10 {
        return;
    }
    let track = usize::from(area.width).saturating_sub(2 + reserved);
    let run = (track >> 2).clamp(4, 16);
    let travel = track.saturating_add(run);
    let offset = i64::try_from(
        app.spinner
            .saturating_mul(3)
            .checked_rem(travel)
            .unwrap_or(0),
    )
    .unwrap_or_default();
    let run_length = i64::try_from(run).unwrap_or_default();
    let track_length = i64::try_from(track).unwrap_or_default();
    let buffer = frame.buffer_mut();
    for step in 0..run {
        let position = offset
            .saturating_sub(run_length)
            .saturating_add(i64::try_from(step).unwrap_or_default());
        if position < 0 || position >= track_length {
            continue;
        }
        let x = area
            .x
            .saturating_add(1)
            .saturating_add(skip)
            .saturating_add(u16::try_from(position).unwrap_or_default());
        if let Some(cell) = buffer.cell_mut((x, area.y)) {
            cell.set_char('\u{2500}')
                .set_style(Style::default().fg(app::ACCENT));
        }
    }
}

/// lists the choices that would complete the argument being typed.
fn suggestion_list(frame: &mut Frame<'_>, above: Rect, title: &str, items: Vec<String>) {
    if items.is_empty() {
        return;
    }
    let widest = items
        .iter()
        .map(|item| item.chars().count())
        .max()
        .unwrap_or_default();
    let width = u16::try_from(widest.saturating_add(4))
        .unwrap_or(above.width)
        .clamp(16, above.width);
    let height = u16::try_from(items.len()).unwrap_or(1).saturating_add(2);
    let rect = Rect {
        x: above.x,
        y: above.y.saturating_sub(height),
        width,
        height,
    };

    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(RULE))
        .title(Line::from(format!(" {title} ")).style(Style::default().fg(app::DIM)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let lines: Vec<Line<'static>> = items
        .into_iter()
        .map(|item| Line::from(Span::styled(item, Style::default().fg(app::INK))))
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

/// the glyph a tab's close button is drawn with, and the new-tab button's own.
pub const CLOSE_GLYPH: &str = "\u{2715}";
const CLOSE_CELLS: usize = 4;
/// the glyph on the button that opens a new tab.
pub const NEW_TAB_GLYPH: &str = "+";
const NEW_TAB_CELLS: usize = 3;

/// one cell run in the tab strip: a tab's chip, its close button, the new-tab button, or one
/// of the markers that says more tabs are hidden behind an edge.
struct Chip {
    text: String,
    style: Style,
    /// what a click on this run does, when it does anything.
    hit: Option<Hit>,
}

/// the session tab strip's chips. it slides to keep the active tab visible and marks that
/// tabs are hidden on either side, the way a browser does.
fn tab_chips(app: &App, width: u16) -> Vec<Chip> {
    // the new-tab button keeps its cells at the right edge whatever the tabs need.
    let room = usize::from(width).saturating_sub(NEW_TAB_CELLS);
    let cap = tab_label_cap(usize::from(width));
    let labels: Vec<String> = (0..app.tabs.len())
        .map(|index| tab_text(app, index, cap))
        .collect();
    let widths: Vec<usize> = labels.iter().map(|label| tab_cells(label)).collect();
    let (start, end) = visible_tabs(&widths, app.active, room);

    let mut chips: Vec<Chip> = Vec::new();
    if start > 0 {
        chips.push(Chip {
            text: "\u{2039}".to_owned(),
            style: Style::default().fg(app::FAINT),
            hit: None,
        });
    }
    for (offset, label) in labels
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        if offset > 0 {
            chips.push(Chip {
                text: "\u{2502}".to_owned(),
                style: Style::default().fg(app::FAINT),
                hit: None,
            });
        }
        let index = start.saturating_add(offset);
        // the chip against a marker loses the padding the marker already provides, so the
        // strip reads `\u{2039}12 ... 18\u{203a}` rather than `\u{2039} 12 ... 18 \u{203a}`.
        let first = offset == 0 && start > 0;
        let lead = if first { "" } else { " " };
        let active = index == app.active;
        let style = if active {
            Style::default()
                .fg(Color::Rgb(0x10, 0x14, 0x1a))
                .bg(app::ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(app::DIM)
        };
        chips.push(Chip {
            text: format!("{lead}{label}"),
            style,
            hit: Some(Hit::Tab(index)),
        });
        // the close button belongs to the tab it sits in, so a click closes that tab rather
        // than switching to it. it keeps a space on both sides of the glyph: flush against
        // the divider or the new-tab button it read as belonging to neither, and on an
        // unfilled tab it hung off the edge of the name it closes.
        chips.push(Chip {
            text: format!(" {CLOSE_GLYPH} "),
            style: if active {
                style
            } else {
                Style::default().fg(app::FAINT)
            },
            hit: Some(Hit::CloseTab(index)),
        });
    }
    if end < labels.len() {
        chips.push(Chip {
            text: "\u{203a}".to_owned(),
            style: Style::default().fg(app::FAINT),
            hit: None,
        });
    }
    // the new-tab button follows the last tab on the strip, so it is beside the tabs rather
    // than stranded at the far edge of an empty bar. the cells it needs are kept clear of the
    // tabs above, whatever the bar's width.
    //
    // it always keeps a space in front of it. without one it sat flush against the active
    // tab's coloured block and read as part of that tab rather than as its own button.
    chips.push(Chip {
        text: format!(" {NEW_TAB_GLYPH}"),
        style: Style::default().fg(app::FAINT),
        hit: Some(Hit::NewTab),
    });
    let drawn: usize = chips.iter().map(|chip| chip.text.chars().count()).sum();
    let pad = room.saturating_sub(drawn);
    if pad > 0 {
        chips.push(Chip {
            text: " ".repeat(pad),
            style: Style::default(),
            hit: None,
        });
    }
    chips
}

/// the tab strip: every tab's chip, its close button and the new-tab button.
#[must_use]
pub fn tab_bar(app: &App, width: u16) -> Line<'static> {
    let spans: Vec<Span<'static>> = tab_chips(app, width)
        .into_iter()
        .map(|chip| Span::styled(chip.text, chip.style))
        .collect();
    Line::from(spans)
}

/// the column range of each clickable run in the strip, so a click lands on the thing it hit.
#[must_use]
pub fn tab_hits(app: &App, width: u16) -> Vec<(u16, u16, Hit)> {
    let mut hits = Vec::new();
    let mut column = 0u16;
    for chip in tab_chips(app, width) {
        let cells = u16::try_from(chip.text.chars().count()).unwrap_or(0);
        if let Some(hit) = chip.hit {
            hits.push((column, column.saturating_add(cells), hit));
        }
        column = column.saturating_add(cells);
    }
    hits
}

/// how many steps a folded plan shows before it counts the rest.
const TODO_SHOWN: usize = 6;

/// the rows the pinned plan needs: its frame and one line per outstanding step.
///
/// zero when nothing is outstanding, so the transcript takes the band back.
#[must_use]
pub fn todo_height(app: &App) -> u16 {
    let rows = todo_rows(app.tab());
    if rows == 0 {
        return 0;
    }
    u16::try_from(rows.saturating_add(2)).unwrap_or(1)
}

/// how many rows the plan takes, and therefore whether there is a plan to show at all.
///
/// a finished step is not work in progress, so it leaves the list, and a plan with nothing
/// left to do is not pinned to the screen. the list is capped so a long plan cannot take the
/// screen, and `ctrl+x` opens the rest the way it opens a collapsed tool output.
fn todo_rows(tab: &app::Tab) -> usize {
    let open = tab.todos.iter().filter(|todo| todo.is_open()).count();
    if open == 0 {
        return 0;
    }
    if tab.todos_expanded {
        return open;
    }
    open.min(TODO_SHOWN)
        .saturating_add(usize::from(open > TODO_SHOWN))
}

/// the plan the model is working to, pinned under the transcript: a checklist that is still
/// on screen when the conversation has scrolled past the call that wrote it.
pub fn todo_panel(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let tab = app.tab();
    if area.height == 0 || todo_rows(tab) == 0 {
        return;
    }
    let done = tab.todos.iter().filter(|todo| !todo.is_open()).count();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(RULE))
        .title(
            Line::from(format!(" {done}/{} plan ", tab.todos.len()))
                .style(Style::default().fg(app::DIM)),
        );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let open: Vec<&app::Todo> = tab.todos.iter().filter(|todo| todo.is_open()).collect();
    let shown = if tab.todos_expanded {
        open.len()
    } else {
        open.len().min(TODO_SHOWN)
    };
    let mut lines: Vec<Line<'static>> = open
        .iter()
        .take(shown)
        .map(|todo| {
            let (mark, style) = match todo.status.as_str() {
                "in_progress" => (
                    "[~]",
                    Style::default()
                        .fg(app::ACCENT)
                        .add_modifier(Modifier::BOLD),
                ),
                _ => ("[ ]", Style::default().fg(app::INK)),
            };
            Line::from(Span::styled(format!(" {mark} {}", todo.content), style))
        })
        .collect();
    // the rows past the cap are counted rather than dropped silently, and named with the key
    // that opens them, as every other collapsed list is.
    if open.len() > shown {
        lines.push(Line::from(Span::styled(
            format!(
                " \u{2026} {} more \u{00b7} ctrl+x to expand",
                open.len().saturating_sub(shown)
            ),
            Style::default().fg(app::FAINT),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// the rows the queue needs: its frame, a heading per queue, a line per message and a line
/// of keys. zero when nothing is queued, so the transcript takes the whole band back.
#[must_use]
pub fn queue_height(app: &App) -> u16 {
    let tab = app.tab();
    if tab.queued.is_empty() {
        return 0;
    }
    let headings = [app::QueuedKind::Steering, app::QueuedKind::FollowUp]
        .iter()
        .filter(|kind| tab.queued.iter().any(|queued| queued.kind == **kind))
        .count();
    u16::try_from(tab.queued.len().saturating_add(headings))
        .unwrap_or(1)
        .saturating_add(2)
}

/// the messages waiting for the running turn, one list per queue under its own heading.
///
/// the cursor is a `ListState`, so ratatui owns the highlight and the scrolling.
pub fn queue_panel(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let tab = app.tab();
    if tab.queued.is_empty() || area.height == 0 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(RULE))
        .title(
            Line::from(format!(" {} queued ", tab.queued.len()))
                .style(Style::default().fg(app::DIM)),
        )
        .title_bottom(
            Line::from(" \u{2191}\u{2193} move \u{00b7} enter edit \u{00b7} del drop \u{00b7} a all \u{00b7} esc close ")
                .style(Style::default().fg(app::FAINT))
                .right_aligned(),
        );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // a section per queue that has anything in it, sized to what it holds.
    let mut sections: Vec<(app::QueuedKind, Vec<(usize, String)>)> = Vec::new();
    for kind in [app::QueuedKind::Steering, app::QueuedKind::FollowUp] {
        let rows: Vec<(usize, String)> = tab
            .queued
            .iter()
            .enumerate()
            .filter(|(_, queued)| queued.kind == kind)
            .map(|(index, queued)| (index, queued.text.clone()))
            .collect();
        if !rows.is_empty() {
            sections.push((kind, rows));
        }
    }
    if sections.is_empty() {
        return;
    }
    // a heading row and one row per message, so a section is never taller than its rows and
    // the heading cannot eat the message it introduces.
    let mut constraints: Vec<Constraint> = Vec::new();
    for (_, rows) in &sections {
        constraints.push(Constraint::Length(1));
        constraints.push(Constraint::Length(u16::try_from(rows.len()).unwrap_or(1)));
    }
    let bands = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    for (section, (kind, rows)) in sections.iter().enumerate() {
        let label_band = section.saturating_mul(2);
        let Some(label_area) = bands.get(label_band) else {
            continue;
        };
        frame.render_widget(
            Paragraph::new(
                Line::from(format!(" {} ", kind.label())).style(Style::default().fg(app::FAINT)),
            ),
            *label_area,
        );

        let items: Vec<ListItem<'static>> = rows
            .iter()
            .enumerate()
            .map(|(number, (_, text))| {
                ListItem::new(Line::from(format!("{}. {text}", number.saturating_add(1))))
            })
            .collect();
        let mut state = ListState::default();
        // the cursor only belongs to this list when the focused message is one of its rows.
        if let Some(focus) = tab.queue_focus {
            if let Some(local) = rows.iter().position(|(index, _)| *index == focus) {
                state.select(Some(local));
            }
        }
        let list = List::new(items)
            .highlight_symbol("\u{25b8} ")
            .highlight_style(
                Style::default()
                    .fg(app::ACCENT)
                    .add_modifier(Modifier::BOLD),
            );
        let list_band = label_band.saturating_add(1);
        if let Some(list_area) = bands.get(list_band) {
            frame.render_stateful_widget(list, *list_area, &mut state);
        }
    }
}

/// the background the meter and the segments beside it sit on.
const TRACK: Color = Color::Rgb(0x2a, 0x2a, 0x2a);

/// one plain status segment: its text in `fg` on `bg`, with the bg kept for the separator
/// that follows it.
fn segment(text: String, fg: Color, bg: Color) -> (Vec<Span<'static>>, Color) {
    (vec![Span::styled(text, Style::default().fg(fg).bg(bg))], bg)
}

/// a compact context meter: the used share filled in the pressure ink, the rest a dim
/// track, then the share as a percentage. both halves are drawn with the same block and
/// told apart by colour, because a shade glyph beside a solid one left a seam at the join
/// that read as a divider between the two.
fn context_meter(used: u64, limit: u64) -> Vec<Span<'static>> {
    const CELLS: usize = 10;
    // partial cells, an eighth at a time: on a million-token window a whole cell is a
    // hundred thousand tokens, so a whole-cell bar sits empty for most of a session.
    const EIGHTHS: [char; 7] = [
        '\u{258f}', '\u{258e}', '\u{258d}', '\u{258c}', '\u{258b}', '\u{258a}', '\u{2589}',
    ];
    // no advertised window: show what was measured and invent no percentage.
    if limit == 0 {
        return vec![Span::styled(
            format!(" {} tokens ", compact(used)),
            Style::default().fg(app::DIM).bg(TRACK),
        )];
    }
    let pct = used
        .saturating_mul(100)
        .checked_div(limit)
        .unwrap_or(0)
        .min(100);
    // any use at all lights a sliver, so the bar is never blank next to a nonzero figure.
    let cell_eighths = (CELLS as u64).saturating_mul(8);
    let ceiling = usize::try_from(cell_eighths).unwrap_or(usize::MAX);
    let units = usize::try_from(
        used.saturating_mul(cell_eighths)
            .checked_div(limit)
            .unwrap_or(cell_eighths),
    )
    .unwrap_or(ceiling)
    .min(CELLS.saturating_mul(8));
    let units = if used > 0 { units.max(1) } else { units };
    let full = units >> 3;
    let rem = units.checked_rem(8).unwrap_or(0);
    let partial = rem > 0 && full < CELLS;
    let ink = if pct >= 85 {
        app::BAD
    } else if pct >= 60 {
        Color::Rgb(0xe0, 0xb0, 0x60)
    } else {
        app::OK
    };
    let empty = CELLS
        .saturating_sub(full)
        .saturating_sub(usize::from(partial));
    // one space between the bar and the figure, no padding. below one percent the share is
    // shown to a tenth, because a real conversation on a million-token window sits at a
    // whole zero for a long time and a figure that never moves reads as broken.
    let share = if pct >= 1 {
        format!("{pct}%")
    } else {
        format!("{:.1}%", used as f64 * 100.0 / limit as f64)
    };
    let mut spans = vec![Span::styled(" ", Style::default().bg(TRACK))];
    if full > 0 {
        spans.push(Span::styled(
            "\u{2588}".repeat(full),
            Style::default().fg(ink).bg(TRACK),
        ));
    }
    if partial {
        // the shade glyph covers only the left slice of its cell, so the rest of that cell
        // is background: it has to be the unfilled colour, or the bar shows a dark notch at
        // the join.
        spans.push(Span::styled(
            EIGHTHS
                .get(rem.saturating_sub(1))
                .copied()
                .unwrap_or_default()
                .to_string(),
            Style::default().fg(ink).bg(app::FAINT),
        ));
    }
    spans.push(Span::styled(
        "\u{2588}".repeat(empty),
        Style::default().fg(app::FAINT).bg(TRACK),
    ));
    spans.push(Span::styled(
        format!(" {share} "),
        Style::default().fg(ink).bg(TRACK),
    ));
    spans
}

/// whether the rate figure is lit by the flash animation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lit {
    /// the flash is on.
    On,
    /// the flash is off.
    Off,
}

/// the rate segment: the figure in tokens per second, lit while a message is streaming.
fn rate_segment(tab: &app::Tab, lit: Lit, bg: Color) -> Vec<Span<'static>> {
    let ink = match lit {
        Lit::On => Color::Rgb(0xff, 0xff, 0xff),
        Lit::Off => Color::Rgb(0xff, 0xd8, 0xd8),
    };
    vec![Span::styled(
        format!(" \u{f0e4} {:.1} t/s ", tab.tok_per_sec),
        Style::default().fg(ink).bg(bg),
    )]
}

/// the powerline status bar.
#[must_use]
pub fn status_bar(app: &App, width: u16) -> Line<'static> {
    const SEP: &str = "\u{e0b0}";
    let tab = app.tab();
    // each segment is its own styled spans plus the colour the separator before the next
    // one leaves in. most segments are one span; the meter is three.
    let mut segments: Vec<(Vec<Span<'static>>, Color)> = Vec::new();
    segments.push(segment(
        format!(" {}:{} ", tab.daemon.name(), app::project_label(&tab.cwd)),
        Color::Rgb(0xd8, 0xd8, 0xd8),
        TRACK,
    ));
    if let Some(branch) = &tab.branch {
        segments.push(segment(
            format!(" \u{e725} {branch} "),
            Color::Rgb(0xd8, 0xd8, 0xf0),
            Color::Rgb(0x3b, 0x3b, 0x5c),
        ));
    }
    if !tab.status.model.is_empty() {
        let label = if tab.status.effort.is_empty() {
            tab.status.model.clone()
        } else {
            format!("{}:{}", tab.status.model, tab.status.effort)
        };
        segments.push(segment(
            format!(" \u{f2db} {label} "),
            Color::Rgb(0xe0, 0xe8, 0xff),
            Color::Rgb(0x2f, 0x45, 0x66),
        ));
    }
    // the rate
    let hot = if tab.flash_highlight {
        Color::Rgb(0xc0, 0x30, 0x30)
    } else {
        Color::Rgb(0x5c, 0x2f, 0x2f)
    };
    let lit = if tab.flash_highlight {
        Lit::On
    } else {
        Lit::Off
    };
    segments.push((rate_segment(tab, lit, hot), hot));
    // context pressure, not raw throughput: how much of the window is in use.
    segments.push((
        context_meter(tab.status.context_tokens, app.context_limit(tab)),
        TRACK,
    ));
    if !tab.queued.is_empty() {
        segments.push(segment(
            format!(" \u{f0c9} {} queued ", tab.queued.len()),
            Color::Rgb(0x2a, 0x2a, 0x1a),
            Color::Rgb(0x8a, 0x7a, 0x3a),
        ));
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    for (index, (content, bg)) in segments.iter().enumerate() {
        spans.extend(content.iter().cloned());
        let next = segments
            .get(index.saturating_add(1))
            .map_or(Color::Reset, |s| s.1);
        spans.push(Span::styled(SEP, Style::default().fg(*bg).bg(next)));
    }
    let used = Line::from(spans.clone()).width();

    // the hint is contextual: while a turn runs, interrupting is the only useful key, so it
    // takes the whole hint rather than sharing it.
    let busy = tab.status.turn_running;
    let mut hint = String::from(if busy {
        " esc interrupt \u{00b7} alt+enter after \u{00b7} alt+up queue"
    } else {
        " \u{2191}\u{2193} history \u{00b7} ctrl+p projects \u{00b7} ctrl+t new \u{00b7} ctrl+w close \u{00b7} ctrl+1..9 jump"
    });
    // the shortcut is only offered while there is a tail to open, so it never claims a key
    // that would do nothing.
    if tab
        .transcript
        .iter()
        .any(|entry| entry.role == app::Role::ToolOutput && !entry.expanded)
    {
        hint.push_str(" \u{00b7} ctrl+x expand");
    }
    hint.push(' ');
    let pad = usize::from(width).saturating_sub(used.saturating_add(hint.chars().count()));
    spans.push(Span::raw(" ".repeat(pad)));
    spans.push(Span::styled(hint, Style::default().fg(app::FAINT)));
    Line::from(spans)
}

/// a bordered composer. returns where the text cursor belongs.
pub fn composer(frame: &mut Frame<'_>, area: Rect, app: &App) -> Option<(u16, u16)> {
    let tab = app.tab();
    let (lines, cursor_line, cursor_column) = tab.input_lines();
    let inner_height = usize::from(area.height.saturating_sub(2)).max(1);
    let field = usize::from(area.width.saturating_sub(4)).max(1);
    // keep the cursor in view: along its own line, and vertically within the box.
    let hscroll = cursor_column.saturating_sub(field.saturating_sub(1));
    let vscroll = cursor_line.saturating_sub(inner_height.saturating_sub(1));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(RULE))
        .padding(Padding::new(1, 1, 0, 0));
    let mut block = block;

    // what the model is doing, on the edge the operator is already looking at. the moving
    // bar below says it is alive; this says what it is.
    if let Some(word) = working_word(tab) {
        block = block.title(
            Line::from(format!(" {} {word}\u{2026} ", busy_frame(app.spinner)))
                .style(Style::default().fg(app::ACCENT)),
        );
    }

    let rendered: Vec<Line<'static>> = lines
        .iter()
        .map(|line| Line::from(Span::styled(line.clone(), Style::default().fg(app::INK))))
        .collect();
    frame.render_widget(
        Paragraph::new(rendered)
            .scroll((
                u16::try_from(vscroll).unwrap_or(u16::MAX),
                u16::try_from(hscroll).unwrap_or(u16::MAX),
            ))
            .block(block),
        area,
    );
    Some((
        area.x
            .saturating_add(2)
            .saturating_add(u16::try_from(cursor_column.saturating_sub(hscroll)).unwrap_or(0)),
        area.y
            .saturating_add(1)
            .saturating_add(u16::try_from(cursor_line.saturating_sub(vscroll)).unwrap_or(0)),
    ))
}

/// abbreviates large counts.
#[must_use]
pub fn compact(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{}M", count.checked_div(1_000_000).unwrap_or(0))
    } else if count >= 1_000 {
        format!("{}k", count.checked_div(1_000).unwrap_or(0))
    } else {
        count.to_string()
    }
}

/// the open picker's frame, its text area, and which item its first visible row shows.
pub(crate) fn picker_layout(app: &App, screen: Rect) -> Option<(Rect, Rect, usize)> {
    let picker = app.picker.as_ref()?;
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(24, 72)
        .min(screen.width);
    let wanted = u16::try_from(picker.items.len().clamp(1, 12)).unwrap_or(12);
    let height = wanted.saturating_add(3).min(screen.height);
    let rect = Rect {
        x: centred(screen.x, screen.width, width),
        y: centred(screen.y, screen.height, height),
        width,
        height,
    };
    let inner = Block::default().borders(Borders::ALL).inner(rect);
    // keep the selection on screen without scrolling the whole list into view.
    let visible = usize::from(inner.height).max(1);
    let offset = picker.selected.saturating_sub(visible.saturating_sub(1));
    Some((rect, inner, offset))
}

/// the open picker's text area and the index of its first visible row, so a click can be
/// mapped to an item without repeating the layout.
#[must_use]
pub fn picker_text_area(app: &App, screen: Rect) -> Option<(Rect, usize)> {
    picker_layout(app, screen).map(|(_, inner, offset)| (inner, offset))
}

/// draws the open picker over the interface.
pub fn picker(frame: &mut Frame<'_>, app: &App) {
    let Some(picker) = &app.picker else {
        return;
    };
    let screen = frame.area();
    let Some((rect, inner, offset)) = picker_layout(app, screen) else {
        return;
    };

    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app::ACCENT))
        .title(Line::from(format!(" {} ", picker.title)).style(Style::default().fg(app::ACCENT)))
        .title_bottom(
            Line::from(match picker.kind {
                app::PickerKind::Project => {
                    " enter select \u{00b7} k keys \u{00b7} d delete \u{00b7} c create group \u{00b7} esc back "
                }
                app::PickerKind::Group => {
                    " enter select \u{00b7} k keys \u{00b7} d delete \u{00b7} c create group \u{00b7} esc close "
                }
                app::PickerKind::Provider => {
                    " enter edit \u{00b7} a activate \u{00b7} n new \u{00b7} d delete \u{00b7} esc close "
                }
                app::PickerKind::ProviderSelect | app::PickerKind::KeyKind => {
                    " enter choose \u{00b7} esc back "
                }
                app::PickerKind::Key => {
                    " enter edit \u{00b7} n new \u{00b7} d delete \u{00b7} esc close "
                }
                app::PickerKind::KeySelect => {
                    " enter toggle \u{00b7} esc back "
                }
                _ => " enter select \u{00b7} esc close ",
            })
            .style(Style::default().fg(app::FAINT)),
        );
    frame.render_widget(block, rect);

    let visible = usize::from(inner.height).max(1);
    let lines: Vec<Line<'static>> = picker
        .items
        .iter()
        .enumerate()
        .skip(offset)
        .take(visible)
        .map(|(index, item)| {
            if item.id.is_empty() {
                return Line::from(format!(" {}", item.label))
                    .style(Style::default().fg(app::DIM).add_modifier(Modifier::BOLD));
            }
            let chosen = index == picker.selected;
            let mark = if chosen { "\u{25b8} " } else { "  " };
            let style = if chosen {
                Style::default()
                    .fg(app::ACCENT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(app::FAINT)
            };
            Line::from(format!("{mark}{}", item.label)).style(style)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

/// formats a duration as hours:minutes:seconds, rounding up to the next second.
fn hms_ceil(duration: std::time::Duration) -> String {
    let extra = u64::from(duration.subsec_nanos().min(1));
    let total = duration.as_secs().saturating_add(extra);
    let hours = total.checked_div(3600).unwrap_or(0);
    let rest = total.checked_rem(3600).unwrap_or(0);
    let minutes = rest.checked_div(60).unwrap_or(0);
    let seconds = rest.checked_rem(60).unwrap_or(0);
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// estimates the time left from the progress figures, preferring bytes when present.
fn handover_eta(
    handover: &app::HandoverProgress,
    elapsed: std::time::Duration,
) -> Option<std::time::Duration> {
    let (done, total) = if handover.bytes_total > 0 {
        (handover.bytes_done, handover.bytes_total)
    } else if handover.files_total > 0 {
        (handover.files_done, handover.files_total)
    } else {
        return None;
    };
    let done = done.min(total);
    if done == 0 {
        return None;
    }
    let remaining = total.saturating_sub(done);
    if remaining == 0 {
        return Some(std::time::Duration::ZERO);
    }
    let nanos = elapsed
        .as_nanos()
        .saturating_mul(u128::from(remaining))
        .checked_div(u128::from(done))?;
    let secs = u64::try_from(nanos.checked_div(1_000_000_000).unwrap_or(0)).unwrap_or(u64::MAX);
    let sub = u32::try_from(nanos.checked_rem(1_000_000_000).unwrap_or(0)).unwrap_or(0);
    Some(std::time::Duration::new(secs, sub))
}

/// draws the handover progress overlay with a progress bar.
pub fn handover_panel(frame: &mut Frame<'_>, app: &App) {
    let Some(handover) = &app.handover else {
        return;
    };
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(42, 72)
        .min(screen.width);
    let height = 9.min(screen.height);
    let rect = Rect {
        x: centred(screen.x, screen.width, width),
        y: centred(screen.y, screen.height, height),
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let title = if handover.direction == "back" {
        " handing back \u{00b7} remote -> local "
    } else {
        " handing over \u{00b7} local -> remote "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app::ACCENT))
        .title(Line::from(title).style(Style::default().fg(app::ACCENT)))
        .title_bottom(
            Line::from(" ctrl+c quit ")
                .style(Style::default().fg(app::FAINT))
                .right_aligned(),
        );
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let elapsed_duration = handover.started.elapsed();
    let elapsed = hms_ceil(elapsed_duration);
    let total = handover.bytes_total;
    let done = handover.bytes_done.min(total.max(1));
    let ratio = if total == 0 {
        0_u16
    } else {
        u16::try_from(done.saturating_mul(100).checked_div(total).unwrap_or(100))
            .unwrap_or(100)
            .min(100)
    };
    let bar_width = usize::from(inner.width).saturating_sub(18).max(8);
    let filled = bar_width
        .saturating_mul(usize::from(ratio))
        .checked_div(100)
        .unwrap_or(0);
    let bar = format!(
        "{}{} {ratio}%",
        "\u{2588}".repeat(filled),
        "\u{2591}".repeat(bar_width.saturating_sub(filled))
    );
    let detail = if handover.files_total > 0 {
        format!("{} / {} entries", handover.files_done, handover.files_total)
    } else {
        format!("{} / {} bytes", handover.bytes_done, handover.bytes_total)
    };
    let eta = handover_eta(handover, elapsed_duration).map_or_else(
        || "eta estimating\u{2026}".to_owned(),
        |remaining| format!("eta {}", hms_ceil(remaining)),
    );
    let lines = vec![
        Line::from(format!("  {}/{}", handover.group, handover.name))
            .style(Style::default().fg(app::INK)),
        Line::from(format!(
            " {} {}… elapsed {elapsed}",
            busy_frame(app.spinner),
            handover.phase
        ))
        .style(Style::default().fg(app::ACCENT)),
        Line::from(format!(" {bar}")).style(Style::default().fg(app::ACCENT)),
        Line::from(format!(" {detail} \u{00b7} {eta}")).style(Style::default().fg(app::DIM)),
        Line::from(Span::styled(
            "skipping gitignored files; permissions, symlinks and .git are kept",
            Style::default().fg(app::FAINT),
        )),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

/// draws the yes/no question over the interface.
pub fn confirm_prompt(frame: &mut Frame<'_>, app: &App) {
    let Some(question) = &app.confirm else {
        return;
    };
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(24, 60)
        .min(screen.width);
    let height = 4.min(screen.height);
    let rect = Rect {
        x: centred(screen.x, screen.width, width),
        y: centred(screen.y, screen.height, height),
        width,
        height,
    };

    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app::ACCENT))
        .title(Line::from(" close tab ").style(Style::default().fg(app::ACCENT)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let lines = vec![
        Line::from(Span::styled(
            question.clone(),
            Style::default().fg(app::INK),
        )),
        Line::from(Span::styled(
            "y close \u{00b7} n keep",
            Style::default().fg(app::FAINT),
        )),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

/// draws the add-new-project form over the interface.
pub fn project_form_panel(frame: &mut Frame<'_>, app: &App) {
    let Some(form) = &app.project_form else {
        return;
    };
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(28, 64)
        .min(screen.width);
    let height = 8.min(screen.height);
    let rect = Rect {
        x: centred(screen.x, screen.width, width),
        y: centred(screen.y, screen.height, height),
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app::ACCENT))
        .title(Line::from(" add new project ").style(Style::default().fg(app::ACCENT)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let field = |label: &str, value: &str, focused: bool| {
        let mark = if focused { "\u{25b8} " } else { "  " };
        let style = if focused {
            Style::default().fg(app::ACCENT)
        } else {
            Style::default().fg(app::INK)
        };
        Line::from(format!("{mark}{label}: {value}")).style(style)
    };
    let mut lines = vec![
        Line::from(format!("  group: {}", form.group)),
        field("name", &form.name, form.field == 0),
        field("git url (optional)", &form.url, form.field == 1),
    ];
    if let Some(error) = &form.error {
        lines.push(Line::from(Span::styled(
            error.clone(),
            Style::default().fg(app::BAD),
        )));
    } else {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        "tab next \u{00b7} enter add \u{00b7} esc cancel",
        Style::default().fg(app::FAINT),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

/// draws the add/edit-key form over the interface.
pub fn key_form_panel(frame: &mut Frame<'_>, app: &App) {
    let Some(form) = &app.key_form else {
        return;
    };
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(40, 88)
        .min(screen.width);
    let key_lines: Vec<String> = if form.key.is_empty() {
        if form.editing.is_empty() {
            vec![String::new()]
        } else {
            vec!["(leave blank to keep)".to_owned()]
        }
    } else {
        form.key.lines().map(str::to_owned).collect()
    };
    let shown = key_lines.len().clamp(1, 8);
    let hidden = key_lines.len().saturating_sub(shown);
    let body_rows = 2_usize
        .saturating_add(shown)
        .saturating_add(usize::from(hidden > 0))
        .saturating_add(2);
    let height = u16::try_from(body_rows.saturating_add(2))
        .unwrap_or(u16::MAX)
        .min(screen.height);
    let rect = Rect {
        x: centred(screen.x, screen.width, width),
        y: centred(screen.y, screen.height, height),
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let title = if form.editing.is_empty() {
        " add key "
    } else {
        " edit key "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app::ACCENT))
        .title(Line::from(title).style(Style::default().fg(app::ACCENT)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let field = |index: usize, label: &str, value: &str| {
        let focused = index == form.field;
        let mark = if focused { "\u{25b8} " } else { "  " };
        let style = if focused {
            Style::default().fg(app::ACCENT)
        } else {
            Style::default().fg(app::INK)
        };
        Line::from(format!("{mark}{label}: {value}")).style(style)
    };
    let name = if form.editing.is_empty() {
        form.name.as_str()
    } else {
        form.editing.as_str()
    };
    let key_focused = form.field == 2;
    let key_style = if key_focused {
        Style::default().fg(app::ACCENT)
    } else {
        Style::default().fg(app::INK)
    };
    let mut lines = vec![
        field(0, "name", name),
        field(1, "kind \u{25be}", &form.kind),
    ];
    let first = key_lines.first().map_or("", String::as_str);
    let mark = if key_focused { "\u{25b8} " } else { "  " };
    lines.push(Line::from(format!("{mark}key: {first}")).style(key_style));
    for line in key_lines.iter().skip(1).take(shown.saturating_sub(1)) {
        lines.push(Line::from(format!("   {line}")).style(key_style));
    }
    if hidden > 0 {
        lines.push(
            Line::from(format!("   \u{2026} {hidden} more line(s)"))
                .style(Style::default().fg(app::FAINT)),
        );
    }
    if let Some(error) = &form.error {
        lines.push(Line::from(Span::styled(
            error.clone(),
            Style::default().fg(app::BAD),
        )));
    } else {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        "tab next \u{00b7} shift+enter newline \u{00b7} enter save \u{00b7} esc back",
        Style::default().fg(app::FAINT),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

/// draws the add/edit-provider form over the interface.
pub fn provider_form_panel(frame: &mut Frame<'_>, app: &App) {
    let Some(form) = &app.provider_form else {
        return;
    };
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(36, 76)
        .min(screen.width);
    let height = 19.min(screen.height);
    let rect = Rect {
        x: centred(screen.x, screen.width, width),
        y: centred(screen.y, screen.height, height),
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let title = if form.editing.is_empty() {
        format!(" add provider \u{00b7} {} ", form.daemon.name())
    } else {
        format!(
            " edit provider {} \u{00b7} {} ",
            form.editing,
            form.daemon.name()
        )
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app::ACCENT))
        .title(Line::from(title).style(Style::default().fg(app::ACCENT)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let field = |index: usize, label: &str, value: &str| {
        let focused = index == form.field;
        let mark = if focused { "\u{25b8} " } else { "  " };
        let style = if focused {
            Style::default().fg(app::ACCENT)
        } else {
            Style::default().fg(app::INK)
        };
        Line::from(format!("{mark}{label}: {value}")).style(style)
    };
    let id = if form.editing.is_empty() {
        form.id.as_str()
    } else {
        &form.editing
    };
    let selection = form.selection();
    let selection = if form.field == 1 {
        format!("{selection} (enter to choose)")
    } else {
        selection
    };
    let api_key = if form.api_key.is_empty() {
        if form.has_api_key {
            "(set; leave blank to keep)".to_owned()
        } else {
            "(not set)".to_owned()
        }
    } else {
        "\u{2022}".repeat(form.api_key.chars().count())
    };
    let mut lines = vec![
        field(0, "name", id),
        field(1, "provider", &selection),
        field(2, "model", &form.model),
        field(3, "additional models", &form.models),
        field(4, "base url", &form.base_url),
        field(5, "api key", &api_key),
        field(6, "context limit", &form.context_limit),
        field(7, "route (chat/responses)", &form.route),
        field(8, "api version", &form.api_version),
        field(9, "account id", &form.account_id),
        field(10, "anthropic version", &form.anthropic_version),
        field(11, "anthropic betas", &form.anthropic_betas),
    ];
    if let Some(error) = &form.error {
        lines.push(Line::from(Span::styled(
            error.clone(),
            Style::default().fg(app::BAD),
        )));
    } else {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        "tab next \u{00b7} enter save \u{00b7} esc back",
        Style::default().fg(app::FAINT),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

/// draws the create-group form over the interface.
pub fn group_form_panel(frame: &mut Frame<'_>, app: &App) {
    let Some(form) = &app.group_form else {
        return;
    };
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(28, 56)
        .min(screen.width);
    let height = 6.min(screen.height);
    let rect = Rect {
        x: centred(screen.x, screen.width, width),
        y: centred(screen.y, screen.height, height),
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app::ACCENT))
        .title(Line::from(" create group ").style(Style::default().fg(app::ACCENT)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let mut lines =
        vec![Line::from(format!("\u{25b8} name: {}", form.name))
            .style(Style::default().fg(app::ACCENT))];
    if let Some(error) = &form.error {
        lines.push(Line::from(Span::styled(
            error.clone(),
            Style::default().fg(app::BAD),
        )));
    } else {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        "enter create \u{00b7} esc cancel",
        Style::default().fg(app::FAINT),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

/// draws the clone progress screen over the interface while a clone is running.
pub fn clone_panel(frame: &mut Frame<'_>, app: &App) {
    let Some(clone) = &app.clone else {
        return;
    };
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(30, 68)
        .min(screen.width);
    let height = 8.min(screen.height);
    let rect = Rect {
        x: centred(screen.x, screen.width, width),
        y: centred(screen.y, screen.height, height),
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app::ACCENT))
        .title(Line::from(" cloning project ").style(Style::default().fg(app::ACCENT)))
        .title_bottom(
            Line::from(" ctrl+c quit ")
                .style(Style::default().fg(app::FAINT))
                .right_aligned(),
        );
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let elapsed = hms_ceil(clone.started.elapsed());
    let lines = vec![
        Line::from(format!("  {}/{}", clone.group, clone.name))
            .style(Style::default().fg(app::INK)),
        Line::from(format!("  {}", clone.url)).style(Style::default().fg(app::DIM)),
        Line::from(format!(
            " {} {}… elapsed {elapsed}",
            busy_frame(app.spinner),
            clone.stage,
        ))
        .style(Style::default().fg(app::ACCENT)),
        Line::from(""),
        Line::from(Span::styled(
            "the project appears when the clone finishes",
            Style::default().fg(app::FAINT),
        )),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

/// draws the typed delete confirmation over the interface.
pub fn delete_confirm_panel(frame: &mut Frame<'_>, app: &App) {
    let Some(confirm) = &app.delete_confirm else {
        return;
    };
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(28, 64)
        .min(screen.width);
    let height = 7.min(screen.height);
    let rect = Rect {
        x: centred(screen.x, screen.width, width),
        y: centred(screen.y, screen.height, height),
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app::BAD))
        .title(
            Line::from(if confirm.is_group {
                " delete group "
            } else {
                " delete project "
            })
            .style(Style::default().fg(app::BAD)),
        );
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let mut lines = vec![
        Line::from(format!(
            "delete {} {} on this daemon?",
            if confirm.is_group { "group" } else { "project" },
            confirm.key
        ))
        .style(Style::default().fg(app::INK)),
        Line::from(format!("type {} to confirm:", confirm.name))
            .style(Style::default().fg(app::DIM)),
        Line::from(format!("\u{25b8} {}", confirm.typed)).style(Style::default().fg(app::ACCENT)),
    ];
    if let Some(error) = &confirm.error {
        lines.push(Line::from(Span::styled(
            error.clone(),
            Style::default().fg(app::BAD),
        )));
    } else {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        "enter confirm \u{00b7} esc cancel",
        Style::default().fg(app::FAINT),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

/// draws the queued attachment over the interface, so the operator sees what is about to
/// be sent. skipped when the terminal has no image protocol.
pub fn attachment_preview(frame: &mut Frame<'_>, app: &mut App) {
    let Some(attachment) = app.shown_attachment() else {
        return;
    };
    let Some(protocol) = attachment.protocol.as_mut() else {
        return;
    };
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(16, 56)
        .min(screen.width);
    let height = screen
        .height
        .saturating_sub(6)
        .clamp(8, 22)
        .min(screen.height);
    let rect = Rect {
        x: centred(screen.x, screen.width, width),
        y: centred(screen.y, screen.height, height),
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app::ACCENT))
        .title(
            Line::from(format!(" {} ", attachment.name)).style(Style::default().fg(app::ACCENT)),
        );
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    frame.render_stateful_widget(ratatui_image::StatefulImage::default(), inner, protocol);
}

/// the screen's regions, so a click can be mapped to what it landed on.
#[non_exhaustive]
pub struct Regions {
    /// the tab strip.
    pub tabs: Rect,
    /// the transcript pane.
    pub transcript: Rect,
    /// the pinned plan, empty when nothing is outstanding.
    pub todo: Rect,
    /// the queued messages, empty when there are none.
    pub queue: Rect,
    /// the prompt composer.
    pub composer: Rect,
    /// the status bar.
    pub status: Rect,
}

/// the same layout `render` draws, computed from the app rather than from a frame.
#[must_use]
pub fn regions(app: &App, area: Rect) -> Regions {
    // a composed prompt may be several lines: give it the room, up to a cap.
    let input_rows = app.tab().input_lines().0.len().clamp(1, MAX_COMPOSER_ROWS);
    let composer_height = u16::try_from(input_rows).unwrap_or(1).saturating_add(2);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            // the transcript gives up the rows the queue needs: a pending message must not
            // be drawn over the conversation it is pending against.
            Constraint::Min(3),
            // the plan is pinned under the conversation, so it stays in view however far
            // the transcript has scrolled.
            Constraint::Length(todo_height(app)),
            Constraint::Length(queue_height(app)),
            Constraint::Length(composer_height),
            Constraint::Length(1),
        ])
        .split(area);
    let area = |index: usize| rows.get(index).copied().unwrap_or_default();
    Regions {
        tabs: area(0),
        transcript: area(1),
        todo: area(2),
        queue: area(3),
        composer: area(4),
        status: area(5),
    }
}

/// what a point on the screen belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Hit {
    /// the tab at this index.
    Tab(usize),
    /// the close button inside the tab at this index.
    CloseTab(usize),
    /// the button that opens a new tab.
    NewTab,
    /// the picker item at this index.
    Picker(usize),
    /// the scrollbar column, which can be grabbed and dragged.
    Scrollbar,
    /// the transcript, which scrolls.
    Transcript,
    /// the prompt composer.
    Composer,
    /// the status bar.
    Status,
}

/// the column the scrollbar occupies, when there is anything to scroll.
///
/// the bar is drawn against the transcript's inner edge, so the column a click can grab is
/// the last column inside the frame.
#[must_use]
pub fn scrollbar_track(app: &App, area: Rect) -> Option<Rect> {
    let screen = regions(app, area);
    let inner = Block::default()
        .borders(Borders::ALL)
        .inner(screen.transcript);
    (app.tab().max_scroll > 0 && inner.width > 1).then(|| Rect {
        x: inner.x.saturating_add(inner.width.saturating_sub(1)),
        y: inner.y,
        width: 1,
        height: inner.height,
    })
}

/// the thing under a point, if it is anything a click can act on.
#[must_use]
pub fn hit(app: &App, area: Rect, column: u16, row: u16) -> Option<Hit> {
    let point = ratatui::layout::Position::new(column, row);
    // a picker is modal: a click belongs to it, or to nothing behind it.
    if let Some((rect, inner, offset)) = picker_layout(app, area) {
        if !rect.contains(point) {
            return None;
        }
        if !inner.contains(point) {
            return None;
        }
        let index = usize::from(row.saturating_sub(inner.y)).saturating_add(offset);
        return Some(Hit::Picker(index));
    }
    // the bar sits inside the transcript's frame, so it is tested before the pane it is
    // drawn on: a drag on it must scroll, not just land on the transcript.
    if scrollbar_track(app, area).is_some_and(|track| track.contains(point)) {
        return Some(Hit::Scrollbar);
    }
    let screen = regions(app, area);
    if screen.tabs.contains(point) {
        let within = column.saturating_sub(screen.tabs.x);
        return tab_hits(app, screen.tabs.width)
            .into_iter()
            .find(|(start, end, _)| within >= *start && within < *end)
            .map(|(_, _, hit)| hit);
    }
    if screen.transcript.contains(point) {
        return Some(Hit::Transcript);
    }
    if screen.composer.contains(point) {
        return Some(Hit::Composer);
    }
    screen.status.contains(point).then_some(Hit::Status)
}

/// draws the whole screen, returning where the text cursor belongs.
pub fn render(frame: &mut Frame<'_>, app: &mut App) -> Option<(u16, u16)> {
    let area = frame.area();
    app.viewport = (area.width, area.height);
    let screen = regions(app, area);

    frame.render_widget(Paragraph::new(tab_bar(app, screen.tabs.width)), screen.tabs);

    // a session that has not been asked anything yet opens on the greeting, and a greeting
    // is not a transcript: it is drawn on the pane rather than inside a frame. that puts the
    // wordmark on the pane's first row instead of one row down behind a border, and there is
    // nothing in an empty transcript for a frame to hold.
    let greeting = !app
        .tab()
        .transcript
        .iter()
        .any(|entry| entry.role == app::Role::User);
    if greeting {
        transcript(frame, screen.transcript, app);
    } else {
        let border = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(RULE));
        let inner = border.inner(screen.transcript);
        frame.render_widget(border, screen.transcript);
        transcript(frame, inner, app);
    }

    let cursor = composer(frame, screen.composer, app);
    // work in progress reads as a moving bar along the composer's edge, the way a browser
    // shows an indeterminate load, rather than as a character spinning in place. it rides
    // with the word that says what the work is, so it is never drawn on its own.
    if working_word(app.tab()).is_some() {
        activity_bar(frame, screen.composer, app, working_label_cells(app.tab()));
    }
    queue_panel(frame, screen.queue, app);
    todo_panel(frame, screen.todo, app);
    // the choices for the argument being typed sit directly above the composer, where the
    // operator is looking.
    let projects = app.project_keys(app.tab().daemon);
    suggestion_list(
        frame,
        screen.composer,
        "project",
        app.tab().project_suggestions(&projects),
    );
    let levels = app.effort_levels(app.tab());
    suggestion_list(
        frame,
        screen.composer,
        "effort",
        app.tab().effort_suggestions(&levels),
    );
    let models = app.model_ids();
    suggestion_list(
        frame,
        screen.composer,
        "model",
        app.tab().model_suggestions(&models),
    );
    frame.render_widget(
        Paragraph::new(status_bar(app, screen.status.width)),
        screen.status,
    );
    // the shell rides over the top of everything: the conversation stays drawn around it, so
    // the operator can read what the turn said while running a command beside it.
    if app.term.is_some() {
        return term_panel(frame, term_window(area), app);
    }
    cursor
}

/// the terminal's floating window: nine tenths of the screen wide and seventeen twentieths
/// tall, centred, so the conversation behind it is still readable around the edges.
#[must_use]
pub fn term_window(area: Rect) -> Rect {
    let width = area
        .width
        .saturating_mul(9)
        .checked_div(10)
        .unwrap_or(0)
        .max(24)
        .min(area.width);
    let height = area
        .height
        .saturating_mul(17)
        .checked_div(20)
        .unwrap_or(0)
        .max(8)
        .min(area.height);
    Rect {
        x: centred(area.x, area.width, width),
        y: centred(area.y, area.height, height),
        width,
        height,
    }
}

/// the cells inside that window: what the pty on the daemon's host is sized to.
#[must_use]
pub fn term_inner(area_width: u16, area_height: u16) -> (u16, u16) {
    let window = term_window(Rect::new(0, 0, area_width, area_height));
    (
        window.width.saturating_sub(2).max(1),
        window.height.saturating_sub(2).max(1),
    )
}

/// the cells this client's parser holds for the daemon's terminal.
///
/// every cell carries its own colours and attributes, so the screen the shell drew is the
/// screen the operator sees: nothing here interprets a sequence, it draws what the parser
/// already understood.
fn term_panel(frame: &mut Frame<'_>, area: Rect, app: &App) -> Option<(u16, u16)> {
    let term = app.term.as_ref()?;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(RULE))
        .title(
            Line::from(format!(" {} \u{00b7} ctrl+d to exit ", term.id))
                .style(Style::default().fg(app::DIM)),
        );
    let inner = block.inner(area);
    // the window is over the top of the screen, not cut into it: clear first, or the chat
    // shows through every cell the shell has not written.
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let screen = term.screen();
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(usize::from(inner.height));
    for row in 0..inner.height {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut text = String::new();
        let mut style = Style::default().fg(app::INK);
        for col in 0..inner.width {
            let Some(cell) = screen.cell(row, col) else {
                break;
            };
            // a wide character's second cell is covered by the character before it.
            if cell.is_wide_continuation() {
                continue;
            }
            let cell_style = cell_style(cell);
            if cell_style != style {
                if !text.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut text), style));
                }
                style = cell_style;
            }
            let contents = cell.contents();
            if contents.is_empty() {
                text.push(' ');
            } else {
                text.push_str(contents);
            }
        }
        if !text.is_empty() {
            spans.push(Span::styled(text, style));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), inner);

    let (row, col) = screen.cursor_position();
    let visible = !screen.hide_cursor() && row < inner.height && col < inner.width;
    visible.then(|| (inner.x.saturating_add(col), inner.y.saturating_add(row)))
}

/// one cell's colours and attributes as a ratatui style. a default colour is our ink, so a
/// shell that never set a colour still reads on this theme.
fn cell_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::default().fg(vt100_colour(cell.fgcolor()).unwrap_or(app::INK));
    if let Some(bg) = vt100_colour(cell.bgcolor()) {
        style = style.bg(bg);
    }
    if cell.bold() {
        style = style.add_modifier(Modifier::BOLD);
    }
    if cell.dim() {
        style = style.add_modifier(Modifier::DIM);
    }
    if cell.italic() {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if cell.underline() {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if cell.inverse() {
        style = style.add_modifier(Modifier::REVERSED);
    }
    style
}

/// a terminal colour, or `None` when the shell left it at the default.
const fn vt100_colour(colour: vt100::Color) -> Option<Color> {
    match colour {
        vt100::Color::Default => None,
        vt100::Color::Idx(index) => Some(Color::Indexed(index)),
        vt100::Color::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;

    #[test]
    fn a_partial_cell_sits_on_the_unfilled_colour() {
        // 283 of 800 is 28 units of 80: three whole cells and half of the fourth, so the
        // bar ends in a shade glyph. the part of that cell the glyph does not cover must be
        // the unfilled colour, or the bar reads as broken at the join.
        let spans = context_meter(283, 800);
        let partial = spans
            .iter()
            .find(|s| s.content.contains('\u{258c}'))
            .expect("a partial cell");
        assert_eq!(
            partial.style.bg,
            Some(app::FAINT),
            "the rest of a partial cell is unfilled bar"
        );
    }
}

#[cfg(test)]
mod progress_time_tests {
    use super::hms_ceil;

    #[test]
    fn elapsed_rounds_up_to_hours_minutes_seconds() {
        assert_eq!(hms_ceil(std::time::Duration::ZERO), "00:00:00");
        assert_eq!(hms_ceil(std::time::Duration::from_millis(1)), "00:00:01");
        assert_eq!(hms_ceil(std::time::Duration::from_secs(61)), "00:01:01");
        assert_eq!(hms_ceil(std::time::Duration::from_secs(3600)), "01:00:00");
        assert_eq!(
            hms_ceil(std::time::Duration::from_millis(3_600_001)),
            "01:00:01"
        );
    }
}
