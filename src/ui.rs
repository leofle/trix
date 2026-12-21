use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::{Color as AColor, NamedColor};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line as TLine, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};

use crate::config::Action;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

use crate::agent::{Agent, Kind, SPARK_LEN, State};
use crate::app::{App, BroadcastTarget, CONFIRM_BUTTONS, DialogHit, MenuItem, Modal, NEW_FIELDS, RESTORE_BUTTONS, Search, SidebarSize, TRUST_BUTTONS, TextInput, ToastKind, TrustAsk, UPDATE_BUTTONS, UpdateAsk, View, tilde};
use crate::folders::Folders;
use crate::settings::{Picker, Row, Settings};
use crate::theme::{Source as ThemeSource, Theme, contrast, mix};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SIDEBAR_W: u16 = 36;
/// alt+m: number, state, name and the unseen dot.
const SIDEBAR_MINI_W: u16 = 18;
/// alt+m again: the number, the state glyph and the unseen dot, no name.
const SIDEBAR_ICONS_W: u16 = 7;
/// The narrowest a grid pane gets while the sidebar shows. Narrower
/// than this, the sidebar steps aside in grid view.
// At 120 columns this leaves two 59-column tiles instead of two 41-column
// tiles beside the wide sidebar. A deliberately narrow sidebar still fits.
const GRID_TILE_MIN: u16 = 48;
/// In focus view, the sidebar steps down a size rather than leave the
/// agent's pane narrower than this.
const FOCUS_COMFORT_W: u16 = 60;
/// ...and hides rather than leave it narrower than this beside the chosen
/// size (the floor trix always had).
const FOCUS_MIN_W: u16 = 34;

fn sidebar_w(size: SidebarSize) -> u16 {
    match size {
        SidebarSize::Wide => SIDEBAR_W,
        SidebarSize::Narrow => SIDEBAR_MINI_W,
        SidebarSize::Icons => SIDEBAR_ICONS_W,
    }
}

/// The sidebar size drawn in a body this wide, or `None` to hide it. In
/// focus view the chosen size steps down (wide, narrow, icons) while it
/// would leave the agent's pane under a comfortable width. When even the
/// icons rail can't, the sidebar keeps to the floor of the chosen size,
/// drawn as the rail, and hides below it: a smaller sidebar is never worth
/// a pane squeezed past where hiding would have left it. The grid only
/// shows the chosen size or nothing, since any sidebar narrows every
/// tile. The choice itself (prefs.json) stays as it is, so a wider window
/// brings it back.
pub fn sidebar_fit(pref: SidebarSize, width: u16, grid: bool) -> Option<SidebarSize> {
    if grid {
        // The grid puts two panes side by side; give them room to be
        // usable before giving the sidebar any.
        return (width >= sidebar_w(pref) + 2 * GRID_TILE_MIN + 2).then_some(pref);
    }
    let mut size = pref;
    loop {
        if width >= sidebar_w(size) + FOCUS_COMFORT_W {
            return Some(size);
        }
        size = match size {
            SidebarSize::Wide => SidebarSize::Narrow,
            SidebarSize::Narrow => SidebarSize::Icons,
            SidebarSize::Icons => break,
        };
    }
    (width >= sidebar_w(pref) + FOCUS_MIN_W).then_some(SidebarSize::Icons)
}

pub fn fmt_dur(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

fn frame_no(app: &App) -> usize {
    (app.started.elapsed().as_millis() / 90) as usize
}

pub fn state_color(t: &Theme, s: State) -> Color {
    match s {
        State::Starting => t.cyan,
        State::Idle => t.fg,
        State::Working => t.yellow,
        State::Blocked => t.red,
        State::Done => t.green,
        State::Exited => t.muted,
    }
}

fn glyph(app: &App, s: State) -> (&'static str, Style) {
    let t = &app.theme;
    let f = frame_no(app);
    match s {
        State::Starting => (SPINNER[f % 10], Style::new().fg(t.cyan)),
        State::Working => (SPINNER[f % 10], Style::new().fg(t.yellow)),
        State::Blocked => {
            let on = (f / 6).is_multiple_of(2);
            ("▲", Style::new().fg(if on { t.red } else { mix(t.red, t.surface, 0.55) }).add_modifier(Modifier::BOLD))
        }
        State::Done => ("✓", Style::new().fg(t.green).add_modifier(Modifier::BOLD)),
        State::Idle => ("○", Style::new().fg(t.fg)),
        State::Exited => ("■", Style::new().fg(t.muted)),
    }
}

fn elapsed(a: &Agent) -> Duration {
    match (a.state, a.work_started) {
        (State::Working | State::Blocked, Some(t)) => t.elapsed(),
        _ => a.state_since.elapsed(),
    }
}

/// Use the same limits for drawing and input, even when the key opening
/// the dialog and the next key arrive together, before we draw it.
pub(crate) fn resize_needed(app: &App) -> Option<(&'static str, u16, u16)> {
    let (name, w, h) = match app.modal.as_ref()? {
        // Two diff rows (the cursor and its note), and the commit instructions.
        Modal::Review(_) => ("Review", 40, 12),
        // Query, at least one result including its snippet, and the keys.
        Modal::Search(_) => ("Search", 44, 10),
        // At least the selected row, with room for its label and value.
        Modal::Settings(_) => ("Settings", 44, 9),
        _ => return None,
    };
    (app.hits.area.width < w || app.hits.area.height < h).then_some((name, w, h))
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let t = app.theme.clone();
    app.hits = crate::app::HitMap { area, ..Default::default() };
    // Painting the panes, paint the space around them too: nothing is left
    // in the terminal's own colors.
    if app.paints_panes() {
        f.buffer_mut().set_style(area, Style::new().fg(t.fg).bg(t.bg));
    }

    let [top, body, bottom] = Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(area);
    let shown = if app.sidebar { sidebar_fit(app.sidebar_size(), body.width, app.grid_split()) } else { None };
    (app.sidebar_drawn, app.sidebar_room) = (shown, body.width);
    let (side, main) = match shown {
        Some(size) => {
            let [s, m] = Layout::horizontal([Constraint::Length(sidebar_w(size)), Constraint::Min(20)]).areas(body);
            (Some((s, size)), m)
        }
        None => (None, body),
    };

    app.hits.update = top_bar(f, app, top, &t);
    if let Some((s, size)) = side {
        sidebar(f, app, s, size, &t);
    }
    let main = Rect { x: main.x + 1, width: main.width.saturating_sub(2), ..main };
    if app.view != View::Focus || app.agents.is_empty() {
        // Only the focus view has a strip: back there, it drops in again.
        app.resize_pending = false;
        app.strip = None;
    }
    let cursor = if app.agents.is_empty() {
        empty_state(f, app, main, &t);
        None
    } else {
        match app.view {
            View::Focus => focus_view(f, app, main, &t),
            View::Grid => grid_view(f, app, main, &t),
        }
    };
    (app.hits.hints, app.hits.esc) = bottom_bar(f, app, bottom, &t);

    if let Some((name, w, h)) = resize_needed(app) {
        backdrop(f.buffer_mut(), area, &t);
        let hint = if area.width >= 30 { format!("Resize to at least {w}×{h}") } else { format!("Resize {w}×{h}") };
        let r = centered(area, hint.width() as u16 + 6, 3);
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(hint).alignment(Alignment::Center).block(modal_block(name, &t)), r);
    } else if let Some(Modal::Menu(m)) = app.modal {
        // A menu floats over the workspace without dimming it.
        agent_menu(f, app, m, area, &t);
    } else if let Some(Modal::Settings(s)) = &app.modal {
        // A theme tried on shows undimmed all round.
        if s.picker.is_none() {
            backdrop(f.buffer_mut(), area, &t);
        }
        settings(f, app, area, &t);
    } else if matches!(app.modal, Some(Modal::Review(_))) {
        backdrop(f.buffer_mut(), area, &t);
        review(f, app, area, &t);
    } else if app.modal.is_some() {
        backdrop(f.buffer_mut(), area, &t);
        let mut hits = Vec::new();
        app.refresh_preview();
        modal(f, app, area, &t, &mut hits);
        app.hits.dialog = hits;
    } else if let Some((x, y)) = cursor {
        f.set_cursor_position((x, y));
    }
}

// ───────────────────────────── chrome ─────────────────────────────

fn top_bar(f: &mut Frame, app: &App, area: Rect, t: &Theme) -> Option<Rect> {
    f.buffer_mut().set_style(area, Style::new().bg(t.surface));
    let count = |s: State| app.agents.iter().filter(|a| a.state == s).count();
    // Each item says how soon it goes when the bar is too narrow for both
    // sides with a clear gap between ("needs you focus" would read as one
    // phrase): the lowest rank first, whole items only.
    const KEEP: u8 = u8::MAX;
    // (rank, is_update_pill, spans)
    let mut left: Vec<(u8, bool, Vec<Span>)> = vec![
        (
            KEEP,
            false,
            vec![
                Span::styled(" ◆ ", Style::new().fg(t.accent)),
                Span::styled("trix", Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD)),
            ],
        ),
        (1, false, vec![Span::styled(concat!(" v", env!("CARGO_PKG_VERSION")), Style::new().fg(t.muted))]),
    ];
    if let Some(ver) = app.available_update() {
        let fg = if contrast(t.bg, t.green) >= contrast(t.fg_bright, t.green) { t.bg } else { t.fg_bright };
        left.push((
            5,
            true,
            vec![
                Span::raw("  "),
                Span::styled(format!(" ↑ v{ver} {} ", if app.update_launched.as_deref() == Some(ver) { "check installer" } else { "available" }), Style::new().fg(fg).bg(t.green).add_modifier(Modifier::BOLD)),
            ],
        ));
    } else if let Some(ver) = app.restart_for_update() {
        let fg = if contrast(t.bg, t.accent) >= contrast(t.fg_bright, t.accent) { t.bg } else { t.fg_bright };
        left.push((
            5,
            true,
            vec![
                Span::raw("  "),
                Span::styled(format!(" ↻ binary changed · quit for v{ver} "), Style::new().fg(fg).bg(t.accent).add_modifier(Modifier::BOLD)),
            ],
        ));
    }
    if !crate::session::is_default() {
        left.push((
            4,
            false,
            vec![
                Span::styled(" · ", Style::new().fg(t.muted)),
                Span::styled(crate::session::name(), Style::new().fg(t.accent).add_modifier(Modifier::BOLD)),
            ],
        ));
    }
    // Each label for one agent, then for more: "1 needs you", "2 need you".
    let pills = [
        (State::Blocked, ("needs you", "need you"), 8),
        (State::Working, ("working", "working"), 3),
        (State::Done, ("done", "done"), 2),
        (State::Idle, ("idle", "idle"), 0),
    ];
    let mut any = false;
    for (s, (one, many), rank) in pills {
        let n = count(s) + if s == State::Working { count(State::Starting) } else { 0 };
        if n == 0 {
            continue;
        }
        any = true;
        let label = if n == 1 { one } else { many };
        let (g, gs) = glyph(app, s);
        let c = state_color(t, s);
        let bold = if s == State::Blocked { Modifier::BOLD } else { Modifier::empty() };
        left.push((
            rank,
            false,
            vec![
                Span::raw("   "),
                Span::styled(format!("{g} "), gs),
                Span::styled(format!("{n} {label}"), Style::new().fg(c).add_modifier(bold)),
            ],
        ));
    }
    if !any {
        left.push((0, false, vec![Span::raw("   "), Span::styled("no agents yet", Style::new().fg(t.dim))]));
    }

    let view = match app.view {
        View::Focus => "focus",
        View::Grid => "grid",
    };
    let mut right: Vec<(u8, Vec<Span>)> = Vec::new();
    // With a monthly budget, the month is what's held to it: "$256.50 of $300 this month".
    if let Some(b) = app.config.cost.monthly_budget {
        let c = app.month_cost().1;
        let level = crate::cost::level(c.usd, Some(b), app.config.cost.warn_at);
        right.push((4, vec![
            Span::styled(crate::cost::label(&c), Style::new().fg(budget_color(t, level))),
            Span::styled(format!(" of {} this month", crate::cost::usd(b)), Style::new().fg(t.dim)),
            Span::styled("  ·  ", Style::new().fg(t.muted)),
        ]));
    } else {
        // What every agent has spent: "$4.21 of $25 · 3.1M tok".
        let spent = app.totals();
        let tokens = crate::usage::total(&spent).total();
        if tokens > 0 {
            let c = app.cost_of(&spent);
            let level = crate::cost::level(c.usd, app.config.cost.budget, app.config.cost.warn_at);
            let color = budget_color(t, level);
            let mut spans = vec![];
            if c.usd > 0.0 || c.unpriced == 0 {
                spans.push(Span::styled(crate::cost::label(&c), Style::new().fg(color)));
                if let Some(b) = app.config.cost.budget {
                    spans.push(Span::styled(format!(" of {}", crate::cost::usd(b)), Style::new().fg(t.dim)));
                }
                spans.push(Span::styled(" · ", Style::new().fg(t.muted)));
            }
            spans.push(Span::styled(format!("{} tok", crate::usage::tokens(tokens)), Style::new().fg(t.fg)));
            spans.push(Span::styled("  ·  ", Style::new().fg(t.muted)));
            right.push((4, spans));
        }
    }
    if app.viewers > 0 {
        right.push((5, vec![
            Span::styled("◉ ", Style::new().fg(t.accent)),
            Span::styled(format!("{} watching", app.viewers), Style::new().fg(t.fg)),
            Span::styled("  ·  ", Style::new().fg(t.muted)),
        ]));
    }
    let count = if app.selected.is_empty() { app.agents.len() } else { app.selected.len() };
    if app.view == View::Grid && !app.selected.is_empty() {
        let selection = format!("{count} of {} · the selection  ·  ", app.agents.len());
        right.push((5, vec![Span::styled(selection, Style::new().fg(t.fg))]));
    }
    let view = if app.view == View::Grid && count > GRID_PAGE {
        let page = app.grid_slot(app.focus).unwrap_or(0) / GRID_PAGE + 1;
        Span::styled(format!(" page {page}/{} ", count.div_ceil(GRID_PAGE)), Style::new().fg(t.bg).bg(t.accent).add_modifier(Modifier::BOLD))
    } else {
        Span::styled(view, Style::new().fg(t.fg).add_modifier(Modifier::BOLD))
    };
    right.push((6, vec![view]));
    // Give up the clock before activity and cost. Keep its separator with it.
    right.push((1, vec![Span::styled("  ·  ", Style::new().fg(t.muted)), Span::styled(clock(), Style::new().fg(t.dim)), Span::raw(" ")]));

    let left_w = |items: &[(u8, bool, Vec<Span>)]| items.iter().flat_map(|(_, _, s)| s).map(|s| s.width()).sum::<usize>();
    let right_w = |items: &[(u8, Vec<Span>)]| items.iter().flat_map(|(_, s)| s).map(|s| s.width()).sum::<usize>();
    let gap = |right: &[(u8, Vec<Span>)]| if right.is_empty() { 0 } else { 3 };
    while left_w(&left) + gap(&right) + right_w(&right) > area.width as usize {
        let low_l = left.iter().enumerate().filter(|(_, (r, _, _))| *r != KEEP).min_by_key(|(_, (r, _, _))| *r).map(|(i, (r, _, _))| (*r, i));
        let low_r = right.iter().enumerate().filter(|(_, (r, _))| *r != KEEP).min_by_key(|(_, (r, _))| *r).map(|(i, (r, _))| (*r, i));
        match (low_l, low_r) {
            (Some(l), Some(r)) if r.0 < l.0 => drop(right.remove(r.1)),
            (Some(l), _) => drop(left.remove(l.1)),
            (None, Some(r)) => drop(right.remove(r.1)),
            (None, None) => break,
        }
    }
    let mut update_hit = None;
    let mut x = area.x;
    for (_, is_update, spans) in &left {
        if *is_update && spans.len() >= 2 {
            let lead = spans[0].width() as u16;
            let pill_w = spans[1].width() as u16;
            let px = x.saturating_add(lead);
            if px < area.right() && pill_w > 0 {
                update_hit = Some(Rect { x: px, y: area.y, width: pill_w.min(area.right() - px), height: 1 });
            }
        }
        x = x.saturating_add(spans.iter().map(|s| s.width()).sum::<usize>() as u16);
    }
    let left_line = TLine::from(left.into_iter().flat_map(|(_, _, s)| s).collect::<Vec<_>>());
    let right_line = TLine::from(right.into_iter().flat_map(|(_, s)| s).collect::<Vec<_>>());
    f.render_widget(Paragraph::new(left_line), area);
    f.render_widget(Paragraph::new(right_line).alignment(Alignment::Right), area);
    update_hit
}

/// Every time shown on screen as text: the clock and each agent's time in
/// its state. Redrawing for the clock only matters when this changes, which
/// is once a minute once every timer is past an hour.
pub fn times_shown(app: &App) -> String {
    let mut s = clock();
    for a in &app.agents {
        s.push(' ');
        s.push_str(&fmt_dur(elapsed(a)));
    }
    s
}

fn clock() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&now, &mut tm) };
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

/// The keys to know, each a button for what it does but `jump` (which
/// agent?): returns where they are, and where esc is while something is
/// open over the workspace.
fn bottom_bar(f: &mut Frame, app: &App, area: Rect, t: &Theme) -> (Vec<(Rect, Action)>, Option<Rect>) {
    let key = |k: &str| Span::styled(format!(" {k} "), Style::new().fg(t.fg_bright).bg(t.surface_hi));
    let lab = |l: &str| Span::styled(format!(" {l}   "), Style::new().fg(t.fg));
    let mut spans = vec![Span::raw(" ")];
    let hints: Vec<(String, String, Option<Action>)> = if app.modal.is_some() {
        // A list or a page of help has nothing to cancel.
        let leaves = matches!(app.modal, Some(Modal::Help | Modal::Guide(_) | Modal::Spend(_) | Modal::Settings(_) | Modal::Search(_) | Modal::Menu(_) | Modal::Review(_)));
        vec![("esc".into(), (if leaves { "close" } else { "cancel" }).into(), None)]
    } else {
        let n = app.selected.len();
        let shown: Vec<(Action, String)> = if app.view == View::Grid && !app.agents.is_empty() {
            let mut actions = vec![
                (Action::Grid, "focus".into()),
                (Action::Next, "next pane".into()),
                (Action::Help, "help".into()),
                (Action::Attention, "attention".into()),
            ];
            if n > 0 {
                actions.push((Action::Broadcast, format!("send to {n}")));
                actions.push((Action::Close, format!("close {n}")));
            }
            actions.extend([(Action::Jump, "to jump".into()), (Action::New, "new".into()), (Action::Menu, "menu".into())]);
            actions
        } else if app.agents.is_empty() {
            vec![(Action::New, "new agent".into()), (Action::Projects, "projects".into()), (Action::Missions, "missions".into()), (Action::Help, "help".into()), (Action::Settings, "settings".into()), (Action::Quit, "quit".into())]
        } else if n > 0 {
            // What the keys do to the selection now.
            vec![
                (Action::Grid, format!("grid of {n}")),
                (Action::Broadcast, format!("send to {n}")),
                (Action::Close, format!("close {n}")),
                (Action::Menu, "menu".into()),
                (Action::Select, "select".into()),
                (Action::Help, "help".into()),
            ]
        } else {
            [
                (Action::New, "new"),
                (Action::Attention, "attention"),
                (Action::Help, "help"),
                (Action::Grid, "grid"),
                (Action::Jump, "to jump"),
                (Action::Projects, "projects"),
                (Action::Missions, "missions"),
                (Action::Broadcast, "broadcast"),
                (Action::Settings, "settings"),
            ]
            .into_iter()
            .map(|(a, l)| (a, l.to_string()))
            .collect()
        };
        // An action with no key has nothing to hint at.
        shown.into_iter().filter_map(|(a, l)| Some((app.config.keys.label(a)?, l, Some(a)))).collect()
    };
    // A toast sits at the right: the hints stop two cells short of it.
    let toast = app.toast.as_ref().map(|toast| {
        let (icon, c) = match toast.kind {
            ToastKind::Good => ("✓", t.green),
            ToastKind::Bad => ("✕", t.red),
            ToastKind::Info => ("•", t.accent),
        };
        let fade = toast.at.elapsed() > Duration::from_millis(3200);
        let c = if fade { mix(c, t.bg, 0.5) } else { c };
        let text = trunc(&toast.text, (area.width as usize).saturating_sub(4));
        let line = TLine::from(vec![
            Span::styled(format!("{icon} "), Style::new().fg(c).add_modifier(Modifier::BOLD)),
            Span::styled(text, Style::new().fg(if fade { t.dim } else { t.fg_bright })),
            Span::raw(" "),
        ]);
        let w = line.width() as u16 + 1;
        (line, Rect { x: area.right().saturating_sub(w), width: w.min(area.width), ..area })
    });
    let right = toast.as_ref().map_or(area.right(), |(_, r)| r.x.saturating_sub(2));
    let mut buttons = Vec::new();
    let mut esc = None;
    let mut x = area.x + 1;
    for (k, l, action) in hints {
        // Jump needs a digit. Show it as plain text, without a button.
        let k = if action == Some(Action::Jump) {
            Span::styled(format!(" {k}"), Style::new().fg(t.dim))
        } else {
            key(&k)
        };
        let l = lab(&l);
        // The button is the key and its word, not the gap after them.
        let w = (k.width() + l.width()).saturating_sub(2) as u16;
        // A key without its word says nothing: on a narrow terminal, stop at
        // the last hint that fits whole.
        if x.saturating_add(w) > right {
            break;
        }
        if x < area.right() {
            let r = Rect { x, y: area.y, width: w.min(area.right() - x), height: 1 };
            match action {
                Some(Action::Jump) => {}
                Some(a) => buttons.push((r, a)),
                // With something open, the only hint is its esc.
                None => esc = Some(r),
            }
        }
        x = x.saturating_add(w + 2);
        spans.push(k);
        spans.push(l);
    }
    f.render_widget(Paragraph::new(TLine::from(spans)), area);

    if let Some((line, r)) = toast {
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(line), r);
    }
    (buttons, esc)
}

fn sidebar(f: &mut Frame, app: &mut App, area: Rect, size: SidebarSize, t: &Theme) {
    f.buffer_mut().set_style(area, Style::new().bg(t.surface));
    let inner = Rect { x: area.x + 1, y: area.y + 1, width: area.width.saturating_sub(2), height: area.height.saturating_sub(1) };
    if inner.height < 4 {
        return;
    }
    let icons = size == SidebarSize::Icons;
    let mini = size != SidebarSize::Wide;
    let mut header = if icons {
        // No room for the word: just how many.
        TLine::from(Span::styled(format!(" {}", app.agents.len()), Style::new().fg(t.dim).add_modifier(Modifier::BOLD)))
    } else {
        TLine::from(vec![
            Span::styled(" AGENTS", Style::new().fg(t.dim).add_modifier(Modifier::BOLD)),
            Span::styled(format!("  {}", app.agents.len()), Style::new().fg(t.muted)),
        ])
    };
    // How many are selected, and a ✕ that unselects them. The icons rail
    // has no room: its tinted cards show who, and the menu unselects.
    if !app.selected.is_empty() && !icons {
        let n = app.selected.len();
        let picked = if mini { format!(" ✓{n}") } else { format!("   ✓ {n} selected") };
        header.push_span(Span::styled(picked, Style::new().fg(t.accent).add_modifier(Modifier::BOLD)));
        let x = inner.x + header.width() as u16 + 1;
        header.push_span(Span::styled(" ✕", Style::new().fg(t.dim)));
        if x < inner.right() {
            app.hits.unselect = Some(Rect { x, y: inner.y, width: 1, height: 1 });
        }
    }
    f.render_widget(Paragraph::new(header), Rect { height: 1, ..inner });

    // The icons rail gives its cards the right-hand margin too, so a row
    // has room for a two-digit number: " ▌12 ⠹•".
    let list = Rect { y: inner.y + 2, height: inner.height.saturating_sub(5), width: inner.width + u16::from(icons), ..inner };
    let n = app.agents.len();
    // Cards keep their size (alt+c makes them one line); what doesn't fit
    // scrolls, with the focused card always in view.
    let compact = mini || app.sidebar_compact;
    let per = if compact { 1 } else { 4 };
    // A full card is 3 rows and a gap; the last needs no gap.
    let fit = if compact { list.height as usize } else { (list.height as usize + 1) / 4 };
    // Pinned agents (the first ones) hold still at the top while the rest
    // scroll under them. Between the two, a row says what's scrolled out of
    // view: a full card's gap row, or one a one-line list gives up for it.
    let pins = app.agents.iter().take_while(|a| a.pinned).count();
    let gap = usize::from(compact);
    // Unless it all fits, or holding them leaves no room for the rest.
    let held = if n > fit && fit > pins + gap { pins } else { 0 };
    let gap = if held > 0 { gap } else { 0 };
    let room = fit - held - gap;
    let height = if compact { 1 } else { 3 };
    for i in 0..held {
        let r = Rect { x: list.x, y: list.y + (i * per) as u16, width: list.width, height };
        card(f, app, i, r, compact, size, t);
        app.hits.cards.push((r, app.agents[i].id));
    }
    let top = list.y + (held * per + gap) as u16;
    let rest = n - held;
    // A held card in focus is already in view: the rest stay where they were.
    let first = sidebar_window(app.sidebar_scroll, app.focus.checked_sub(held), rest, room);
    app.sidebar_scroll = first;
    let shown = room.min(rest - first.min(rest));
    for (k, i) in (held + first..held + first + shown).enumerate() {
        let r = Rect { x: list.x, y: top + (k * per) as u16, width: list.width, height };
        card(f, app, i, r, compact, size, t);
        app.hits.cards.push((r, app.agents[i].id));
    }
    // What's out of view, in the free rows above and below the scrolling part.
    let more = |k: usize, arrow: &str| {
        let mut label = if mini { format!(" {arrow} {k}") } else { format!("  {arrow} {k} more") };
        let (action, verb) = if !compact { (Action::Compact, "compact") } else if arrow == "↑" { (Action::Prev, "prev") } else { (Action::Next, "next") };
        if let Some(key) = app.config.keys.label(action) {
            let hint = format!(" · {key} {verb}");
            if label.width() + hint.width() <= inner.width as usize {
                label.push_str(&hint);
            }
        }
        label
    };
    if first > 0 {
        f.render_widget(Paragraph::new(Span::styled(more(first, "↑"), Style::new().fg(t.fg))), Rect { y: top - 1, height: 1, ..inner });
    }
    // Right under the last card shown: its gap row, or the next row.
    let below = rest - first.min(rest) - shown;
    let y = top + (shown.saturating_sub(1) * per) as u16 + if compact { 1 } else { 3 };
    if below > 0 && shown > 0 && y < area.bottom().saturating_sub(2) {
        f.render_widget(Paragraph::new(Span::styled(more(below, "↓"), Style::new().fg(t.fg))), Rect { y, height: 1, ..inner });
    }

    // "new agent" button pinned to the bottom of the rail.
    let by = area.bottom().saturating_sub(2);
    let btn = Rect { x: inner.x, y: by, width: inner.width, height: 1 };
    let line = TLine::from(vec![
        Span::styled(" + ", Style::new().fg(t.accent).add_modifier(Modifier::BOLD)),
        Span::styled(if icons { "" } else if mini { "new" } else { "new agent" }, Style::new().fg(t.fg)),
    ]);
    f.render_widget(Paragraph::new(line), btn);
    if let Some(k) = app.config.keys.label(Action::New).filter(|_| !mini) {
        f.render_widget(
            Paragraph::new(Span::styled(format!("{k} "), Style::new().fg(t.muted))).alignment(Alignment::Right),
            btn,
        );
    }
    app.hits.new_button = Some(btn);
}

/// The first of `n` cards to show when `fit` fit: where the list was, moved
/// just enough to show the focused card (if it's one of these), and never
/// past the end.
fn sidebar_window(was: usize, focus: Option<usize>, n: usize, fit: usize) -> usize {
    if fit == 0 || n <= fit {
        return 0;
    }
    let first = was.min(n - fit);
    match focus {
        Some(f) if f < first => f,
        Some(f) if f >= first + fit => f + 1 - fit,
        _ => first,
    }
}

/// A card's background: lighter when focused, tinted when selected (for
/// the keys that act on several at once).
fn card_bg(app: &App, i: usize, t: &Theme) -> Color {
    let base = if i == app.focus { t.surface_hi } else { t.surface };
    if app.selected.contains(&app.agents[i].id) { mix(base, t.accent, 0.2) } else { base }
}

fn card(f: &mut Frame, app: &App, i: usize, r: Rect, compact: bool, size: SidebarSize, t: &Theme) {
    let a = &app.agents[i];
    let selected = i == app.focus;
    let bg = card_bg(app, i, t);
    f.buffer_mut().set_style(r, Style::new().bg(bg));
    card_text(f, app, i, r, compact, size, t);
    // Last, so the text's leading spaces don't paint over it.
    let bar_color = if a.state == State::Blocked {
        Some(t.red)
    } else if selected {
        Some(t.accent)
    } else if a.unseen {
        Some(state_color(t, a.state))
    } else if app.config.ui.nerd_font && size != SidebarSize::Icons {
        Some(kind_bar_color(t, a.kind))
    } else {
        None
    };
    if let Some(c) = bar_color {
        for y in r.y..r.bottom() {
            if let Some(cell) = f.buffer_mut().cell_mut((r.x, y)) {
                cell.set_symbol(if selected && y == r.y { "▶" } else { "▌" }).set_fg(c);
            }
        }
    }
}

fn card_text(f: &mut Frame, app: &App, i: usize, r: Rect, compact: bool, size: SidebarSize, t: &Theme) {
    let mini = size != SidebarSize::Wide;
    let a = &app.agents[i];
    let selected = i == app.focus;
    let sc = state_color(t, a.state);
    let bg = card_bg(app, i, t);
    let picked = app.selected.contains(&a.id);
    let idx_style = match (picked, selected) {
        (true, _) => Style::new().fg(t.accent).add_modifier(Modifier::BOLD),
        (false, true) => Style::new().fg(t.accent),
        (false, false) => Style::new().fg(t.muted),
    };

    let (g, gs) = glyph(app, a.state);
    let num = app.agent_number(i);
    let idx = if (1..=9).contains(&num) { format!("{num}") } else { " ".into() };
    let name_style = if selected {
        Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD)
    } else if a.state == State::Exited {
        Style::new().fg(t.dim)
    } else {
        Style::new().fg(t.fg)
    };
    if size == SidebarSize::Icons {
        // "  1 ⠹•" or " 12 ⠹•": which agent, and its state. With no names
        // here, the number is all that tells rows apart, so 10 and up get
        // theirs too, right-aligned. The bar on the left still marks the
        // focus and who needs you.
        let mut line = vec![
            Span::raw(" "),
            Span::styled(format!("{num:>2}"), idx_style),
            Span::raw(" "),
            Span::styled(g, gs),
        ];
        if a.unseen && a.state != State::Blocked {
            line.push(Span::styled("•", Style::new().fg(sc).add_modifier(Modifier::BOLD)));
        }
        f.render_widget(Paragraph::new(TLine::from(line)), Rect { height: 1, ..r });
        return;
    }
    if mini {
        let dot = a.unseen && a.state != State::Blocked;
        let (mark, gap) = if app.config.ui.nerd_font { (kind_icon(a.kind), "  ") } else { (kind_mark(a.kind), " ") };
        let name_max = (r.width as usize).saturating_sub(6 + mark.width() + gap.len() + if dot { 2 } else { 0 } + if a.pinned { 2 } else { 0 });
        let mut line = vec![
            Span::raw(" "),
            Span::styled(idx, idx_style),
            Span::raw(" "),
            Span::styled(mark, Style::new().fg(kind_icon_fg(t, a.kind, bg))),
            Span::raw(gap),
            Span::styled(trunc(&a.name, name_max), name_style),
        ];
        if a.pinned {
            line.extend([Span::raw(" "), pin_span(app, true)]);
        }
        if dot {
            line.push(Span::styled(" •", Style::new().fg(sc).add_modifier(Modifier::BOLD)));
        }
        let row = Rect { height: 1, ..r };
        f.render_widget(Paragraph::new(TLine::from(line)), row);
        f.render_widget(Paragraph::new(TLine::from(vec![Span::styled(g, gs), Span::raw(" ")])).alignment(Alignment::Right), row);
        return;
    }
    let time = fmt_dur(elapsed(a));
    let w = r.width as usize;
    let tstyle = if matches!(a.state, State::Working | State::Blocked) { Style::new().fg(mix(sc, t.dim, 0.3)) } else { Style::new().fg(t.muted) };
    let row1 = Rect { height: 1, ..r };
    if app.config.ui.nerd_font {
        let dot = a.unseen && a.state != State::Blocked;
        let lead = if picked { Span::styled(" ✓", Style::new().fg(t.accent).add_modifier(Modifier::BOLD)) } else { Span::raw("  ") };
        if compact {
            // " 1 [  ] name           ▲ 12s "
            let right_w = 2 + time.len().max(3) + 1;
            let name_max = w.saturating_sub(8 + right_w + 1 + if a.pinned { 2 } else { 0 } + if dot { 2 } else { 0 });
            let mut line1 = vec![
                lead,
                Span::styled(idx, idx_style),
                Span::raw(" "),
                kind_pill(app, t, a.kind, bg),
                Span::raw(" "),
                Span::styled(trunc(&a.name, name_max), name_style),
            ];
            if a.pinned {
                line1.extend([Span::raw(" "), pin_span(app, true)]);
            }
            if dot {
                line1.push(Span::styled(" •", Style::new().fg(sc).add_modifier(Modifier::BOLD)));
            }
            if let Some(by) = &a.managed_by {
                line1.push(Span::styled(format!(" ‹{by}"), Style::new().fg(t.muted)));
            }
            f.render_widget(Paragraph::new(TLine::from(line1)), row1);
            let right = TLine::from(vec![Span::styled(g, gs), Span::raw(" "), Span::styled(format!("{time:>3} "), tstyle)]);
            f.render_widget(Paragraph::new(right).alignment(Alignment::Right), row1);
            return;
        }
        // Row 1: tinted 3-cell brand pill left of the name; time on the right.
        let name_max = w.saturating_sub(6 + time.len() + 2 + if a.pinned { 2 } else { 0 } + if dot { 2 } else { 0 });
        let mut line1 = vec![
            lead,
            kind_pill(app, t, a.kind, bg),
            Span::raw(" "),
            Span::styled(trunc(&a.name, name_max), name_style),
        ];
        if a.pinned {
            line1.extend([Span::raw(" "), pin_span(app, true)]);
        }
        if dot {
            line1.push(Span::styled(" •", Style::new().fg(sc).add_modifier(Modifier::BOLD)));
        }
        if let Some(by) = &a.managed_by {
            line1.push(Span::styled(format!(" ‹{by}"), Style::new().fg(t.muted)));
        }
        f.render_widget(Paragraph::new(TLine::from(line1)), row1);
        f.render_widget(Paragraph::new(Span::styled(format!("{time} "), tstyle)).alignment(Alignment::Right), row1);

        // Row 2: index centered under the pill; status glyph leading activity.
        let act_style = match a.state {
            State::Blocked => Style::new().fg(t.red),
            State::Working | State::Idle => Style::new().fg(t.fg),
            State::Done => Style::new().fg(mix(t.green, t.fg, 0.4)),
            _ => Style::new().fg(t.dim),
        };
        let line2 = TLine::from(vec![
            Span::raw("   "),
            Span::styled(idx, idx_style),
            Span::raw("  "),
            Span::styled(g, gs),
            Span::raw(" "),
            Span::styled(trunc(&a.activity, w.saturating_sub(9)), act_style),
        ]);
        f.render_widget(Paragraph::new(line2), Rect { y: r.y + 1, height: 1, ..r });

        // Row 3: sparkline · git branch · diff (kind word replaced by the pill).
        let spark_w = spark_width(10usize.min(w.saturating_sub(7)));
        let mut spans = vec![Span::raw("      ")];
        spans.extend(sparkline(a, spark_w, if a.state == State::Idle || a.state == State::Exited { t.dim } else { sc }, mix(t.muted, bg, 0.4)));
        let used = 6 + spark_w;
        let diff = a.diff.filter(|d| d.0 > 0).map(|(_, add, del)| (format!(" +{add}"), format!(" −{del}")));
        let diff_w = diff.as_ref().map(|(a, d)| a.width() + d.width()).unwrap_or(0);
        if let Some(b) = &a.branch {
            let avail = w.saturating_sub(used + diff_w + 1);
            let lead = if diff.is_some() && avail < b.width() + 4 { " " } else { "  " };
            let prefix_w = lead.len() + 2;
            let git = if avail > prefix_w {
                format!("{lead}{} {}", branch_icon(app), trunc(b, avail - prefix_w))
            } else if avail > lead.len() {
                format!("{lead}{}", branch_icon(app))
            } else {
                String::new()
            };
            spans.push(Span::styled(git, Style::new().fg(t.dim)));
        }
        let row3 = Rect { y: r.y + 2, height: 1, ..r };
        f.render_widget(Paragraph::new(TLine::from(spans)), row3);
        if let Some((ad, de)) = diff {
            let width = (ad.width() + de.width()) as u16;
            let x = r.width.saturating_sub(width + 1);
            if x < r.width {
                let hit = Rect { x: r.x + x, y: r.y + 2, width: width.min(r.width - x), height: 1 };
                app.hits.diffs.borrow_mut().push((hit, a.id));
            }
            let diff_line = TLine::from(vec![
                Span::styled(ad, Style::new().fg(mix(t.green, t.dim, 0.2))),
                Span::styled(de, Style::new().fg(mix(t.red, t.dim, 0.2))),
                Span::raw(" "),
            ]);
            f.render_widget(Paragraph::new(diff_line).alignment(Alignment::Right), row3);
        }
        return;
    }
    let dot = a.unseen && a.state != State::Blocked;
    let name_max = w.saturating_sub(10 + time.len() + 2 + if a.pinned { 2 } else { 0 } + if dot { 2 } else { 0 });
    let mut line1 = vec![
        // Selected: a check by its number.
        if picked { Span::styled(" ✓", Style::new().fg(t.accent).add_modifier(Modifier::BOLD)) } else { Span::raw("  ") },
        Span::styled(idx, idx_style),
        Span::raw(" "),
        kind_pill(app, t, a.kind, bg),
        Span::raw(" "),
        Span::styled(g, gs),
        Span::raw(" "),
        Span::styled(trunc(&a.name, name_max), name_style),
    ];
    if a.pinned {
        line1.extend([Span::raw(" "), pin_span(app, true)]);
    }
    if dot {
        line1.push(Span::styled(" •", Style::new().fg(sc).add_modifier(Modifier::BOLD)));
    }
    if let Some(by) = &a.managed_by {
        line1.push(Span::styled(format!(" ‹{by}"), Style::new().fg(t.muted)));
    }
    f.render_widget(Paragraph::new(TLine::from(line1)), row1);
    f.render_widget(Paragraph::new(Span::styled(format!("{time} "), tstyle)).alignment(Alignment::Right), row1);
    if compact {
        return;
    }

    // Row 2: what it is doing right now.
    let act_style = match a.state {
        State::Blocked => Style::new().fg(t.red),
        State::Working | State::Idle => Style::new().fg(t.fg),
        State::Done => Style::new().fg(mix(t.green, t.fg, 0.4)),
        _ => Style::new().fg(t.dim),
    };
    let line2 = TLine::from(vec![Span::raw("       "), Span::styled(trunc(&a.activity, w.saturating_sub(8)), act_style)]);
    f.render_widget(Paragraph::new(line2), Rect { y: r.y + 1, height: 1, ..r });

    // Row 3: kind · output sparkline · git.
    let kind = a.kind.label();
    // The longest kind ("opencode") still gets a space before the sparkline.
    let spark_w = spark_width(10usize.min(w.saturating_sub(17)));
    let mut spans = vec![
        Span::raw("       "),
        Span::styled(format!("{kind:<9}"), Style::new().fg(mix(kind_color(t, a.kind), bg, 0.25))),
    ];
    spans.extend(sparkline(a, spark_w, if a.state == State::Idle || a.state == State::Exited { t.dim } else { sc }, mix(t.muted, bg, 0.4)));
    let used = 7 + 9 + spark_w;
    let mut git = String::new();
    let mut diff = None;
    if let Some((files, add, del)) = a.diff.filter(|d| d.0 > 0) {
        let _ = files;
        diff = Some((format!(" +{add}"), format!(" −{del}")));
    }
    let diff_w = diff.as_ref().map(|(a, d)| a.width() + d.width()).unwrap_or(0);
    if let Some(b) = &a.branch {
        // The icon and its space come out of the name's room: just the
        // icon when there's none left for the name.
        git = match w.saturating_sub(used + diff_w + 3) {
            0 => String::new(),
            1 | 2 => format!("  {}", branch_icon(app)),
            room => format!("  {} {}", branch_icon(app), trunc(b, room - 2)),
        };
    }
    spans.push(Span::styled(git, Style::new().fg(t.dim)));
    if let Some((ad, de)) = diff {
        // A click on the count opens the review.
        let x = spans.iter().map(|s| s.width()).sum::<usize>() as u16;
        let width = (ad.width() + de.width()) as u16;
        if x < r.width {
            let hit = Rect { x: r.x + x, y: r.y + 2, width: width.min(r.width - x), height: 1 };
            app.hits.diffs.borrow_mut().push((hit, a.id));
        }
        spans.push(Span::styled(ad, Style::new().fg(mix(t.green, t.dim, 0.2))));
        spans.push(Span::styled(de, Style::new().fg(mix(t.red, t.dim, 0.2))));
    }
    f.render_widget(Paragraph::new(TLine::from(spans)), Rect { y: r.y + 2, height: 1, ..r });
}

/// Yellow from 70% used, red from 85%; otherwise nothing to say.
fn context_color(t: &Theme, used: f32) -> Option<Color> {
    if used >= 0.85 {
        Some(t.red)
    } else if used >= 0.70 {
        Some(t.yellow)
    } else {
        None
    }
}

/// Spend's color: plain, then yellow past the warning, red over budget.
fn budget_color(t: &Theme, level: u8) -> Color {
    match level {
        0 => t.fg,
        1 => t.yellow,
        _ => t.red,
    }
}

/// "$1.23 · 4.1M tok": for the pane's bottom border. Tokens alone for a
/// model with no price.
pub fn spend_label(c: &crate::cost::Cost, tokens: u64) -> String {
    if c.usd == 0.0 && c.unpriced > 0 {
        format!("{} tok", crate::usage::tokens(tokens))
    } else {
        format!("{} · {} tok", crate::cost::label(c), crate::usage::tokens(tokens))
    }
}

/// "context 31% · ~691k left": for the pane's bottom border.
fn context_label(c: &crate::usage::Context) -> String {
    format!("context {}% · {}{} left", c.used_percent(), if c.exact { "" } else { "~" }, crate::usage::tokens(c.left()))
}

fn kind_color(t: &Theme, k: Kind) -> Color {
    match k {
        Kind::Claude => t.orange,
        Kind::Codex => t.cyan,
        Kind::Grok => t.fg_bright,
        Kind::OpenCode => t.accent,
        Kind::Cursor => mix(t.cyan, t.magenta, 0.5),
        Kind::Copilot => t.green,
        Kind::Muse => mix(t.magenta, t.orange, 0.5),
        Kind::Gemini => mix(t.accent, t.magenta, 0.5),
        Kind::Antigravity => mix(t.accent, t.cyan, 0.5),
        Kind::Amp => t.yellow,
        Kind::Shell => t.dim,
        Kind::Custom => t.magenta,
    }
}

/// Verified Nerd Fonts 3.5.1 glyph per agent kind, for `[ui] nerd_font = true`.
fn kind_icon(k: Kind) -> &'static str {
    match k {
        Kind::Claude => "\u{ec82}",       // cod-claude
        Kind::Codex => "\u{ec81}",        // cod-openai
        Kind::Grok => "\u{f0018}",        // md-orbit
        Kind::OpenCode => "\u{eac4}",     // cod-code
        Kind::Cursor => "\u{f01a7}",      // md-cube_outline
        Kind::Copilot => "\u{f4b8}",      // oct-copilot
        Kind::Muse => "\u{f4e6}",         // oct-infinity
        Kind::Gemini => "\u{f0ae2}",      // md-star_four_points
        Kind::Antigravity => "\u{f14df}", // md-rocket_launch_outline
        Kind::Amp => "\u{f140c}",         // md-lightning_bolt_outline
        Kind::Shell => "\u{f07b7}",       // md-console_line
        Kind::Custom => "\u{eaf8}",       // cod-gear
    }
}

/// Readable foreground for `k`'s icon on `bg`: keeps `kind_color` when it
/// clears 3.0 WCAG contrast, otherwise steps toward `t.fg` so light themes
/// and low-contrast surfaces stay crisp.
fn kind_icon_fg(t: &Theme, k: Kind, bg: Color) -> Color {
    let kc = kind_color(t, k);
    let mut fg = kc;
    for step in [0.2, 0.4, 0.6, 0.8] {
        if contrast(fg, bg) >= 3.0 {
            break;
        }
        fg = mix(kc, t.fg, step);
    }
    fg
}

/// Foreground and tinted chip background for `k`'s 3-cell brand pill on `base`.
fn kind_pill_colors(t: &Theme, k: Kind, base: Color) -> (Color, Color) {
    let kc = kind_color(t, k);
    let bg = mix(kc, base, if t.light { 0.86 } else { 0.83 });
    (kind_icon_fg(t, k, bg), bg)
}

/// Three ASCII cells, the same space as a padded Nerd Font icon.
fn kind_mark(k: Kind) -> &'static str {
    match k {
        Kind::Claude => "CLA",
        Kind::Codex => "CDX",
        Kind::Grok => "GRK",
        Kind::OpenCode => "OPC",
        Kind::Cursor => "CUR",
        Kind::Copilot => "COP",
        Kind::Muse => "MUS",
        Kind::Gemini => "GEM",
        Kind::Antigravity => "AGY",
        Kind::Amp => "AMP",
        Kind::Shell => ">_ ",
        Kind::Custom => "{ }",
    }
}

fn kind_pill(app: &App, t: &Theme, k: Kind, base: Color) -> Span<'static> {
    let (fg, bg) = kind_pill_colors(t, k, base);
    let style = Style::new().fg(fg).bg(bg);
    if app.config.ui.nerd_font {
        Span::styled(format!(" {} ", kind_icon(k)), style)
    } else {
        Span::styled(kind_mark(k), style.add_modifier(Modifier::BOLD))
    }
}

/// Quiet kind-tinted left bar for calm sidebar cards when `nerd_font` is on.
fn kind_bar_color(t: &Theme, k: Kind) -> Color {
    mix(kind_color(t, k), t.surface, if t.light { 0.48 } else { 0.62 })
}

/// The widest bar count up to `room` that divides `SPARK_LEN`, so every bar
/// covers the same number of seconds and the line spans the whole history.
fn spark_width(room: usize) -> usize {
    (1..=room.min(SPARK_LEN)).rev().find(|&n| SPARK_LEN.is_multiple_of(n)).unwrap_or(0)
}

fn sparkline(a: &Agent, width: usize, color: Color, base: Color) -> Vec<Span<'static>> {
    const BARS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
    let buckets = SPARK_LEN / width.max(1);
    let data: Vec<u32> = a.spark.iter().copied().collect();
    let start = data.len().saturating_sub(width * buckets);
    let mut out = Vec::new();
    for c in 0..width {
        let s = start + c * buckets;
        let v: u32 = data[s..(s + buckets).min(data.len())].iter().sum();
        if v == 0 {
            out.push(Span::styled("▁", Style::new().fg(base)));
        } else {
            let lvl = (((v as f32 + 1.0).log2() * 1.4) as usize).clamp(1, 7);
            out.push(Span::styled(BARS[lvl], Style::new().fg(color)));
        }
    }
    out
}

/// `trunc` from the other end: the last `max` cells of `s`, after an ellipsis.
pub(crate) fn trunc_start(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    let mut out = Vec::new();
    let mut w = 0;
    for ch in s.chars().rev() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw + 1 > max {
            break;
        }
        w += cw;
        out.push(ch);
    }
    if max > 0 {
        out.push('…');
    }
    out.into_iter().rev().collect()
}

pub(crate) fn trunc(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    // Leave a column for the ellipsis, and never split a wide character.
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw + 1 > max {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

// ───────────────────────────── panes ─────────────────────────────

/// The pin is this red in every theme.
pub const PIN_RED: Color = Color::Rgb(0xe5, 0x1c, 0x23);
/// A flat pushpin: a round head on a stem, one cell wide, in any font.
const PIN: &str = "⚲";
/// The Nerd Font pin (nf-oct-pin), for `[ui] nerd_font = true`.
const PIN_NERD: &str = "\u{f435}";

/// Before a branch name: the branch symbol, one cell wide, in any font.
const BRANCH: &str = "⎇";
/// The Nerd Font git branch (nf-dev-git_branch), for `[ui] nerd_font = true`.
const BRANCH_NERD: &str = "\u{e725}";

fn branch_icon(app: &App) -> &'static str {
    if app.config.ui.nerd_font { BRANCH_NERD } else { BRANCH }
}

/// Where a pane's pin is: right after "╭─ " in plain Unicode mode, or in the
/// top-right corner (" ─╮", 2 cells covering the glyph and its overhang space)
/// when `[ui] nerd_font = true`.
fn pin_rect(pane: Rect, nerd_font: bool) -> Rect {
    if nerd_font {
        if pane.width < 5 {
            Rect { x: pane.right().saturating_sub(2), y: pane.y, width: 0, height: 1 }
        } else {
            Rect { x: pane.right() - 4, y: pane.y, width: 2, height: 1 }
        }
    } else {
        Rect { x: pane.x + 3, y: pane.y, width: 1.min(pane.width.saturating_sub(3)), height: 1 }
    }
}

fn pin_span(app: &App, pinned: bool) -> Span<'static> {
    let style = Style::new().fg(PIN_RED);
    let glyph = if app.config.ui.nerd_font { PIN_NERD } else { PIN };
    Span::styled(glyph, if pinned { style.add_modifier(Modifier::BOLD) } else { style })
}

/// How much of a pane's title fits. The parts go in this order as the
/// pane narrows: what the agent is doing, the folder, the word "pinned",
/// the kind, the diff, the branch. The name goes last, cut short with an
/// ellipsis, so every pane still says whose it is.
#[derive(Clone, Copy, PartialEq, Debug)]
struct TitleFit {
    activity: bool,
    cwd: bool,
    pinned_word: bool,
    kind: bool,
    badge: bool,
    diff: bool,
    branch: bool,
    /// The widest the name may be, or None for all of it.
    name: Option<usize>,
}

impl TitleFit {
    /// Every level from all of it to the least, before cutting the name.
    const LEVELS: [TitleFit; 8] = {
        let all = TitleFit { activity: true, cwd: true, pinned_word: true, kind: true, badge: true, diff: true, branch: true, name: None };
        [
            all,
            TitleFit { activity: false, ..all },
            TitleFit { activity: false, cwd: false, ..all },
            TitleFit { activity: false, cwd: false, pinned_word: false, ..all },
            TitleFit { activity: false, cwd: false, pinned_word: false, kind: false, ..all },
            TitleFit { activity: false, cwd: false, pinned_word: false, kind: false, diff: false, ..all },
            TitleFit { activity: false, cwd: false, pinned_word: false, kind: false, diff: false, branch: false, ..all },
            TitleFit { activity: false, cwd: false, pinned_word: false, kind: false, diff: false, branch: false, badge: false, name: None },
        ]
    };
}

/// A pane's title, left part and right part, fitted to a pane `width`
/// wide. `compact` leaves out the activity and folder whatever the width.
fn pane_title(app: &App, a: &Agent, border: Color, width: u16, compact: bool, t: &Theme) -> (TLine<'static>, TLine<'static>) {
    let build = |fit: TitleFit| {
        let (g, gs) = glyph(app, a.state);
        let name = match fit.name {
            Some(w) => trunc(&a.name, w),
            None => a.name.clone(),
        };
        if app.config.ui.nerd_font {
            let mut left = vec![
                Span::styled("─ ", Style::new().fg(border)),
                kind_pill(app, t, a.kind, t.bg),
                Span::raw(" "),
                Span::styled(name, Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD)),
                Span::raw("  "),
                Span::styled(g, gs),
                Span::raw(" "),
            ];
            if fit.activity && !compact && !a.activity.is_empty() {
                left.push(Span::styled(
                    trunc(&a.activity, 60),
                    Style::new().fg(if a.state == State::Blocked { t.red } else { t.fg }),
                ));
                left.push(Span::raw(" "));
            }
            let mut right = vec![];
            if fit.cwd && !compact {
                right.push(Span::styled(format!(" {}", tilde(&a.cwd)), Style::new().fg(t.dim)));
            }
            if let Some(b) = a.branch.as_ref().filter(|_| fit.branch) {
                right.push(Span::styled(format!("  {} {b}", branch_icon(app)), Style::new().fg(t.magenta)));
            }
            if let Some((files, add, del)) = a.diff
                && files > 0
                && fit.diff
            {
                right.push(Span::styled(format!(" +{add}"), Style::new().fg(t.green)));
                right.push(Span::styled(format!(" −{del}"), Style::new().fg(t.red)));
            }
            let pin_lead = if right.is_empty() { " " } else { "  " };
            right.push(Span::raw(pin_lead));
            if a.pinned {
                if fit.pinned_word {
                    right.push(Span::styled("pinned ", Style::new().fg(PIN_RED)));
                }
                right.push(pin_span(app, true));
            } else {
                right.push(Span::styled(PIN_NERD, Style::new().fg(t.muted)));
            }
            right.push(Span::raw(" "));
            right.push(Span::styled("─", Style::new().fg(border)));
            return (TLine::from(left), TLine::from(right));
        }
        let mut left = vec![
            Span::styled("─ ", Style::new().fg(border)),
            pin_span(app, a.pinned),
            Span::styled(if a.pinned && fit.pinned_word { " pinned " } else { " " }, Style::new().fg(PIN_RED)),
        ];
        if fit.badge {
            left.extend([kind_pill(app, t, a.kind, t.bg), Span::raw(" ")]);
        }
        left.extend([
            Span::styled(g, gs),
            Span::raw(" "),
            Span::styled(name, Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD)),
            Span::raw(" "),
        ]);
        if fit.kind {
            left.push(Span::styled(a.kind.label(), Style::new().fg(kind_color(t, a.kind))));
            left.push(Span::raw(" "));
        }
        if fit.activity && !compact && !a.activity.is_empty() {
            left.push(Span::styled("· ", Style::new().fg(t.muted)));
            left.push(Span::styled(
                trunc(&a.activity, 60),
                Style::new().fg(if a.state == State::Blocked { t.red } else { t.fg }),
            ));
            left.push(Span::raw(" "));
        }
        let mut right = vec![];
        if fit.cwd && !compact {
            right.push(Span::styled(format!(" {}", tilde(&a.cwd)), Style::new().fg(t.dim)));
        }
        if let Some(b) = a.branch.as_ref().filter(|_| fit.branch) {
            right.push(Span::styled(format!("  {} {b}", branch_icon(app)), Style::new().fg(t.magenta)));
        }
        if let Some((files, add, del)) = a.diff
            && files > 0
            && fit.diff
        {
            right.push(Span::styled(format!(" +{add}"), Style::new().fg(t.green)));
            right.push(Span::styled(format!(" −{del}"), Style::new().fg(t.red)));
        }
        right.push(Span::raw(" "));
        (TLine::from(left), TLine::from(right))
    };
    // The corners take a column each.
    let room = width.saturating_sub(2) as usize;
    let fits = |(l, r): &(TLine, TLine)| l.width() + r.width() <= room;
    for fit in TitleFit::LEVELS {
        let title = build(fit);
        if fits(&title) {
            return title;
        }
    }
    // Even the name alone is too wide: cut it to what's left.
    let least = TitleFit::LEVELS[TitleFit::LEVELS.len() - 1];
    let (l, r) = build(least);
    let over = (l.width() + r.width()).saturating_sub(room);
    build(TitleFit { name: Some(a.name.width().saturating_sub(over).max(1)), ..least })
}

fn pane_block<'a>(app: &App, a: &Agent, focused: bool, width: u16, compact: bool, t: &Theme) -> Block<'a> {
    let sc = state_color(t, a.state);
    let border = if a.state == State::Blocked {
        t.red
    } else if focused && app.view == View::Grid {
        t.accent
    } else {
        mix(t.muted, sc, if a.state == State::Working { 0.35 } else { 0.0 })
    };
    let (left, right) = pane_title(app, a, border, width, compact, t);
    let mut status = vec![];
    if let Some(c) = a.context.filter(|_| !compact) {
        let color = context_color(t, c.used_frac()).unwrap_or(t.dim);
        status.push(Span::styled(format!(" {} ", context_label(&c)), Style::new().fg(color)));
        status.push(Span::styled("·", Style::new().fg(t.muted)));
    }
    let tokens = crate::usage::total(&a.spend).total();
    if tokens > 0 && !compact {
        let c = app.cost_of(&a.spend);
        let level = crate::cost::level(c.usd, app.config.cost.agent_budget, app.config.cost.warn_at);
        status.push(Span::styled(format!(" {} ", spend_label(&c, tokens)), Style::new().fg(budget_color(t, level))));
        status.push(Span::styled("·", Style::new().fg(t.muted)));
    }
    status.push(Span::styled(format!(" {} ", a.state.label()), Style::new().fg(sc)));
    status.push(Span::styled(format!("{} ", fmt_dur(elapsed(a))), Style::new().fg(t.dim)));
    // Leave the state and the input marker intact when metrics would crowd them out.
    let marker = if focused && app.view == View::Grid { " ▶ " } else { "" };
    let room = (width as usize).saturating_sub(2 + marker.width());
    while status.len() > 2 && status.iter().map(Span::width).sum::<usize>() > room {
        status.drain(..2);
    }
    if status.iter().map(Span::width).sum::<usize>() > room {
        status.pop();
    }
    let status = TLine::from(status);
    let hint = if focused && app.view == View::Focus && a.kind.takes_prompts() && a.state != State::Exited {
        let scope = format!(" {} controls approvals ", a.kind.label());
        if scope.width() + status.width() + 2 <= room { scope } else { String::new() }
    } else {
        marker.to_string()
    };
    Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border))
        .padding(Padding::horizontal(1))
        .title_top(left)
        .title_top(right.right_aligned())
        .title_bottom(Span::styled(hint, Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD)))
        .title_bottom(status.right_aligned())
}

fn focus_view(f: &mut Frame, app: &mut App, area: Rect, t: &Theme) -> Option<(u16, u16)> {
    let block = pane_block(app, &app.agents[app.focus], true, area.width, false, t);
    let inner = block.inner(area);
    f.render_widget(block, area);
    app.hits.titles.push((Rect { height: 1, ..area }, app.agents[app.focus].id));
    app.hits.pins.push((pin_rect(area, app.config.ui.nerd_font), app.agents[app.focus].id));
    app.size_focus(inner.width, inner.height);
    let a = &app.agents[app.focus];
    app.hits.panes.push((inner, a.id));
    let cur = render_term(f.buffer_mut(), inner, a, t, app.paints_panes().then_some(t), app.term_focused);
    pane_overlays(f, a, area, inner, &app.key(Action::Close), t);
    attention_strip(f, app, area, t);
    cur
}

/// When the strip's drop-in steps, in ms from when it appeared: its lower
/// edge first, then the whole bar, flashing bright and settling.
pub const STRIP_STEPS: [u64; 3] = [90, 180, 270];

/// The strip's background `ms` after it appeared: none while only its
/// lower edge shows, then `bar`, flashing bright and settling.
pub fn strip_bg(bar: Color, ms: u64) -> Option<Color> {
    let white = Color::Rgb(255, 255, 255);
    match ms {
        ms if ms < STRIP_STEPS[0] => None,
        ms if ms < STRIP_STEPS[1] => Some(mix(bar, white, 0.45)),
        ms if ms < STRIP_STEPS[2] => Some(mix(bar, white, 0.2)),
        _ => Some(bar),
    }
}

/// How long after it appeared the strip, `age` old now, steps next. None
/// once it has settled.
pub fn next_strip_step(age: Duration) -> Option<Duration> {
    STRIP_STEPS.iter().map(|&ms| Duration::from_millis(ms)).find(|&at| age < at)
}

/// A config color, as this theme has it.
fn paint(t: &Theme, p: crate::config::Paint) -> Color {
    match p {
        crate::config::Paint::Rgb(r, g, b) => Color::Rgb(r, g, b),
        crate::config::Paint::Theme(name) => t.named(name).unwrap_or(t.red),
    }
}

/// The strip's colors: the configured ones, or the theme's red with
/// whichever of its dark and light reads best on it.
fn strip_colors(app: &App, t: &Theme) -> (Color, Color) {
    let bar = app.config.strip.color.map_or(t.red, |p| paint(t, p));
    let text = match app.config.strip.text {
        Some(p) => paint(t, p),
        None if contrast(t.bg, bar) >= contrast(t.fg_bright, bar) => t.bg,
        None => t.fg_bright,
    };
    (bar, text)
}

/// The strip's rounded ends (Powerline Extra's half circles), for
/// `[ui] nerd_font = true`.
const STRIP_CAP_LEFT: &str = "\u{e0b6}";
const STRIP_CAP_RIGHT: &str = "\u{e0b4}";

/// The bar over the focused pane's title when someone *else* is waiting
/// on the human. It covers the title rather than taking a row, so nothing
/// moves and no agent is resized when it comes and goes.
fn attention_strip(f: &mut Frame, app: &mut App, pane: Rect, t: &Theme) {
    let waiting: Vec<(usize, &Agent)> = app
        .agents
        .iter()
        .enumerate()
        .filter(|(i, a)| *i != app.focus && a.state == State::Blocked)
        .collect();
    let Some(&(i, first)) = waiting.iter().min_by_key(|(_, a)| a.state_since).filter(|_| pane.width >= 24 && pane.height >= 3) else {
        app.strip = None;
        return;
    };
    let (id, name, activity) = (first.id, first.name.clone(), first.activity.clone());
    let waited = fmt_dur(elapsed(first));
    let more = if waiting.len() > 1 { format!("  +{} more", waiting.len() - 1) } else { String::new() };
    let since = match app.strip {
        Some((shown, at)) if shown == id => at,
        _ => Instant::now(),
    };
    app.strip = Some((id, since));
    let r = Rect { x: pane.x + 1, width: pane.width - 2, ..Rect { height: 1, ..pane } };
    app.hits.strip = Some((r, id));

    let (bar, text) = strip_colors(app, t);
    let buf = f.buffer_mut();
    let Some(bg) = strip_bg(bar, since.elapsed().as_millis() as u64) else {
        // Its lower edge, coming down over the title.
        for x in r.x..r.right() {
            if let Some(c) = buf.cell_mut((x, r.y)) {
                c.set_symbol("▀").set_fg(bar);
            }
        }
        return;
    };
    let st = Style::new().fg(text).bg(bg);
    let bold = st.add_modifier(Modifier::BOLD);
    // With a Nerd Font, round its ends with Powerline's half circles, drawn
    // in the strip's color over whatever background the title row has.
    let r = if app.config.ui.nerd_font {
        for (x, cap) in [(r.x, STRIP_CAP_LEFT), (r.right() - 1, STRIP_CAP_RIGHT)] {
            if let Some(c) = buf.cell_mut((x, r.y)) {
                c.set_symbol(cap).set_fg(bg).modifier = Modifier::empty();
            }
        }
        Rect { x: r.x + 1, width: r.width - 2, ..r }
    } else {
        r
    };
    for x in r.x..r.right() {
        if let Some(c) = buf.cell_mut((x, r.y)) {
            c.set_symbol(" ").set_style(st);
        }
    }
    let number = format!(" ({})", app.agent_number(i));
    let wait = format!(" · {waited}");
    let right = app.config.keys.label(Action::Attention).map(|k| (k, "  jump "));
    let right_w = right.as_ref().map_or(0, |(k, j)| k.width() + j.width());
    let fixed = 3 + name.width() + number.width() + 2 + wait.width() + more.width() + right_w + 1;
    let room = (r.width as usize).saturating_sub(fixed);
    let mut left = vec![Span::styled(" ▲ ", bold), Span::styled(name, bold), Span::styled(number, st), Span::styled("  ", st)];
    if room >= 4 {
        left.push(Span::styled(trunc(&activity, room), st));
    }
    left.extend([Span::styled(wait, st), Span::styled(more, st)]);
    f.render_widget(Paragraph::new(TLine::from(left)), r);
    if let Some((k, jump)) = right {
        f.render_widget(Paragraph::new(TLine::from(vec![Span::styled(k, bold), Span::styled(jump, st)])).alignment(Alignment::Right), r);
    }
}

/// Agents per grid page: more than that and each gets too small to read.
pub const GRID_PAGE: usize = 4;

/// Is the agent in grid slot `i` on the page that's on screen (the one with
/// the focused agent's slot)? See `App::grid_slot`.
pub fn on_grid_page(i: usize, focus: usize) -> bool {
    i / GRID_PAGE == focus / GRID_PAGE
}

/// Where each agent shown in the grid goes, and which page of how many
/// this is. A page holds up to four, two to a row; an odd one out gets its
/// row's whole width (three: two on top, one below).
fn grid_tiles(n: usize, focus: usize, area: Rect) -> (Vec<(usize, Rect)>, usize, usize) {
    if n == 0 {
        return (Vec::new(), 1, 1);
    }
    let page = focus.min(n - 1) / GRID_PAGE;
    let first = page * GRID_PAGE;
    let here = (n - first).min(GRID_PAGE);
    let rows = here.div_ceil(2);
    let row_rects = Layout::vertical(vec![Constraint::Ratio(1, rows as u32); rows]).split(area);
    let mut tiles = Vec::with_capacity(here);
    for (r, rr) in row_rects.iter().enumerate() {
        let in_row = (here - r * 2).min(2);
        let cells = Layout::horizontal(vec![Constraint::Ratio(1, in_row as u32); in_row]).split(*rr);
        tiles.extend(cells.iter().enumerate().map(|(k, c)| (first + r * 2 + k, *c)));
    }
    (tiles, page + 1, n.div_ceil(GRID_PAGE))
}

fn grid_view(f: &mut Frame, app: &mut App, area: Rect, t: &Theme) -> Option<(u16, u16)> {
    // The selected agents, or with none selected, all of them.
    let shown = app.grid_shown();
    let slot = app.grid_slot(app.focus).unwrap_or(0);
    let (tiles, _, _) = grid_tiles(shown.len(), slot, area);
    let mut cursor = None;
    for (i, c) in tiles.into_iter().map(|(s, c)| (shown[s], c)) {
        let focused = i == app.focus;
        let block = pane_block(app, &app.agents[i], focused, c.width, c.width < 70, t);
        let inner = block.inner(c);
        f.render_widget(block, c);
        app.hits.titles.push((Rect { height: 1, ..c }, app.agents[i].id));
        app.hits.pins.push((pin_rect(c, app.config.ui.nerd_font), app.agents[i].id));
        app.agents[i].resize(inner.width, inner.height);
        let a = &app.agents[i];
        app.hits.panes.push((inner, a.id));
        let cur = render_term(f.buffer_mut(), inner, a, t, app.paints_panes().then_some(t), focused && app.term_focused);
        if focused {
            cursor = cur;
        } else {
            // Unfocused tiles recede a little.
            fade(f.buffer_mut(), inner, t, 0.35);
        }
        pane_overlays(f, a, c, inner, &app.key(Action::Close), t);
    }
    cursor
}

fn pane_overlays(f: &mut Frame, a: &Agent, outer: Rect, inner: Rect, close: &str, t: &Theme) {
    let offset = a.term.lock().grid().display_offset();
    if offset > 0 {
        let s = TLine::from(vec![Span::styled(
            format!(" ↑ {offset} lines · shift+pgdn "),
            Style::new().fg(t.bg).bg(t.accent),
        )]);
        let r = Rect { x: outer.x + 2, y: outer.bottom().saturating_sub(1), width: (s.width() as u16).min(outer.width.saturating_sub(4)), height: 1 };
        f.render_widget(Paragraph::new(s), r);
    }
    if a.state == State::Exited && inner.height > 2 {
        let r = Rect { y: inner.bottom() - 1, height: 1, ..inner };
        f.buffer_mut().set_style(r, Style::new().bg(t.surface_hi));
        let code = a.exit_code.map(|c| format!(" · code {c}")).unwrap_or_default();
        let line = TLine::from(vec![
            Span::styled(" ■ ", Style::new().fg(t.muted)),
            Span::styled(format!("process exited{code}"), Style::new().fg(t.fg)),
            Span::styled("    enter", Style::new().fg(t.accent)),
            Span::styled(" restart", Style::new().fg(t.dim)),
            Span::styled(format!("   {close}"), Style::new().fg(t.accent)),
            Span::styled(" close", Style::new().fg(t.dim)),
        ]);
        f.render_widget(Paragraph::new(line), r);
    }
}

/// An emulator color as ratatui's, and whether it's a dim one. With a
/// palette, the 16 terminal colors and the default ones are the theme's;
/// without, they're left to the terminal. Exact (24-bit) colors stay.
fn map_color(c: AColor, palette: Option<&Theme>) -> (Color, bool) {
    let color = |i: u8| palette.map_or_else(|| ansi(i), |t| t.ansi[i as usize]);
    match c {
        AColor::Spec(rgb) => (Color::Rgb(rgb.r, rgb.g, rgb.b), false),
        AColor::Indexed(i) if i < 16 => (color(i), false),
        AColor::Indexed(i) => (Color::Indexed(i), false),
        AColor::Named(n) => {
            let v = n as usize;
            if v < 16 {
                (color(v as u8), false)
            } else {
                let (fg, bg, bright) = palette.map_or((Color::Reset, Color::Reset, Color::Reset), |t| (t.fg, t.bg, t.fg_bright));
                match n {
                    NamedColor::DimBlack => (color(0), true),
                    NamedColor::DimRed => (color(1), true),
                    NamedColor::DimGreen => (color(2), true),
                    NamedColor::DimYellow => (color(3), true),
                    NamedColor::DimBlue => (color(4), true),
                    NamedColor::DimMagenta => (color(5), true),
                    NamedColor::DimCyan => (color(6), true),
                    NamedColor::DimWhite => (color(7), true),
                    NamedColor::Foreground => (fg, false),
                    NamedColor::Background => (bg, false),
                    NamedColor::BrightForeground => (bright, false),
                    NamedColor::DimForeground => (fg, true),
                    _ => (Color::Reset, false),
                }
            }
        }
    }
}

fn ansi(i: u8) -> Color {
    match i {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        7 => Color::Gray,
        8 => Color::DarkGray,
        9 => Color::LightRed,
        10 => Color::LightGreen,
        11 => Color::LightYellow,
        12 => Color::LightBlue,
        13 => Color::LightMagenta,
        14 => Color::LightCyan,
        _ => Color::White,
    }
}

/// Blit the emulator grid into the ratatui buffer, its terminal colors from
/// `palette` when trix paints the panes. Returns the cursor cell when the
/// child wants a visible cursor.
fn render_term(buf: &mut Buffer, area: Rect, a: &Agent, t: &Theme, palette: Option<&Theme>, focused: bool) -> Option<(u16, u16)> {
    let term = a.term.lock();
    let content = term.renderable_content();
    let offset = content.display_offset as i32;
    let sel = content.selection;
    let mode = content.mode;
    let cursor = content.cursor.point;
    let mut sym = String::with_capacity(8);
    for ind in content.display_iter {
        let row = ind.point.line.0 + offset;
        let col = ind.point.column.0;
        if row < 0 || row >= area.height as i32 || col >= area.width as usize {
            continue;
        }
        let cell = ind.cell;
        // draw starts each pane with its default colors and blank cells.
        // Plain text needs just the glyph, and empty space is already right.
        if sel.is_none() && cell.flags.is_empty() && cell.extra.is_none()
            && cell.fg == AColor::Named(NamedColor::Foreground) && cell.bg == AColor::Named(NamedColor::Background)
        {
            if !matches!(cell.c, ' ' | '\0' | '\t')
                && let Some(bc) = buf.cell_mut((area.x + col as u16, area.y + row as u16))
            {
                bc.set_char(cell.c);
            }
            continue;
        }
        if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }
        let (fg, dim_fg) = map_color(cell.fg, palette);
        let (bg, _) = map_color(cell.bg, palette);
        let mut m = Modifier::empty();
        let fl = cell.flags;
        if fl.contains(Flags::BOLD) {
            m |= Modifier::BOLD;
        }
        if fl.contains(Flags::DIM) || dim_fg {
            m |= Modifier::DIM;
        }
        if fl.contains(Flags::ITALIC) {
            m |= Modifier::ITALIC;
        }
        if fl.intersects(Flags::ALL_UNDERLINES) || cell.hyperlink().is_some() {
            m |= Modifier::UNDERLINED;
        }
        if fl.contains(Flags::STRIKEOUT) {
            m |= Modifier::CROSSED_OUT;
        }
        if fl.contains(Flags::INVERSE) {
            m |= Modifier::REVERSED;
        }
        let mut style = Style::new().fg(fg).bg(bg).add_modifier(m);
        if sel.is_some_and(|s| s.contains(ind.point)) {
            style = style.bg(t.selection).fg(t.fg_bright).remove_modifier(Modifier::REVERSED);
        }
        sym.clear();
        if fl.contains(Flags::HIDDEN) || cell.c == '\0' || cell.c == '\t' {
            sym.push(' ');
        } else {
            sym.push(cell.c);
            if let Some(zw) = cell.zerowidth() {
                sym.extend(zw.iter());
            }
        }
        if let Some(bc) = buf.cell_mut((area.x + col as u16, area.y + row as u16)) {
            bc.set_symbol(&sym).set_style(style);
        }
    }
    let _ = Point::new(Line(0), Column(0));
    if focused && offset == 0 && mode.contains(TermMode::SHOW_CURSOR) {
        let (x, y) = (cursor.column.0 as u16, cursor.line.0);
        if y >= 0 && (y as u16) < area.height && x < area.width {
            return Some((area.x + x, area.y + y as u16));
        }
    }
    None
}

fn fade(buf: &mut Buffer, area: Rect, t: &Theme, amount: f32) {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if let Some(c) = buf.cell_mut((x, y)) {
                let fg = match c.fg {
                    Color::Rgb(..) => mix(c.fg, t.bg, amount),
                    _ => {
                        c.modifier |= Modifier::DIM;
                        c.fg
                    }
                };
                c.set_fg(fg);
            }
        }
    }
}

fn backdrop(buf: &mut Buffer, area: Rect, t: &Theme) {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if let Some(c) = buf.cell_mut((x, y)) {
                c.set_fg(t.muted);
                c.modifier = Modifier::empty();
                if let Color::Rgb(..) = c.bg {
                    c.set_bg(mix(c.bg, t.bg, 0.5));
                }
            }
        }
    }
}

// ───────────────────────────── empty state ─────────────────────────────

const LOGO: [&str; 3] = ["▀█▀ █▀█ █ ▀▄▀", " █  █▀▄ █ ▄▀▄", ""];

fn empty_state(f: &mut Frame, app: &mut App, area: Rect, t: &Theme) {
    let h = if cfg!(target_os = "macos") { 14u16 } else { 13u16 };
    let y0 = area.y + area.height.saturating_sub(h) / 2;
    let w = LOGO[0].chars().count() as u16;
    let x0 = area.x + area.width.saturating_sub(w) / 2;
    let buf = f.buffer_mut();
    let shimmer = (app.started.elapsed().as_millis() as f32 / 1800.0).sin() * 0.5 + 0.5;
    for (ry, line) in LOGO.iter().enumerate() {
        for (cx, ch) in line.chars().enumerate() {
            let tpos = cx as f32 / (w as f32 - 1.0);
            let c = mix(t.accent, t.magenta, (tpos * 0.8 + shimmer * 0.2).clamp(0.0, 1.0));
            if let Some(cell) = buf.cell_mut((x0 + cx as u16, y0 + ry as u16)) {
                cell.set_char(ch).set_fg(c);
            }
        }
    }
    let center = |f: &mut Frame, y: u16, line: TLine| {
        f.render_widget(Paragraph::new(line).alignment(Alignment::Center), Rect { x: area.x, y, width: area.width, height: 1 });
    };
    center(f, y0 + 3, TLine::from(Span::styled("a workspace where agents live", Style::new().fg(t.dim))));
    center(f, y0 + 4, TLine::from(Span::styled(concat!("v", env!("CARGO_PKG_VERSION")), Style::new().fg(t.muted))));
    let rows = [
        ("enter".to_string(), "spawn your first agent"),
        (app.key(Action::Projects), "manage projects"),
        (app.key(Action::Missions), "plan a mission"),
        (app.key(Action::Attention), "jump to who needs you"),
        (app.key(Action::Help), "every shortcut"),
        (app.key(Action::Settings), "theme, sounds, notifications"),
    ];
    let w = rows.iter().map(|(k, _)| k.chars().count()).max().unwrap_or(0).max(6) + 1;
    for (y, (k, l)) in (y0 + 6..).zip(rows) {
        let line = TLine::from(vec![
            Span::styled(format!(" {k:<w$}"), Style::new().fg(t.accent)),
            Span::styled(format!("{l:<29}"), Style::new().fg(t.fg)),
        ]);
        center(f, y, line);
    }
    #[cfg(target_os = "macos")]
    center(f, y0 + 13, TLine::from(Span::styled("Mac · Set Option to send Alt (Meta) in your terminal", Style::new().fg(t.fg))));
    let theme_note = match &app.theme_source {
        ThemeSource::Omarchy => "following your omarchy theme".to_string(),
        ThemeSource::File(p) => format!("theme from {}", crate::app::tilde(p)),
        ThemeSource::Builtin => "tokyo night".to_string(),
    };
    center(f, y0 + 12, TLine::from(Span::styled(theme_note, Style::new().fg(t.muted))));
}

// ───────────────────────────── modals ─────────────────────────────

pub(crate) fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 3, width: w, height: h }
}

/// The lines inside a dialog's borders, `inset` cells in from each side. A line
/// that would land on the foot (the last line, when the dialog has one) or
/// past the bottom border isn't handed out, so on a short terminal a dialog
/// loses lines rather than drawing them over its foot, its border or the
/// screen under it.
#[derive(Clone, Copy)]
struct Rows {
    area: Rect,
    /// The first line that isn't body: the foot's, or the bottom border's.
    end: u16,
    foot: bool,
}

impl Rows {
    fn new(inner: Rect, inset: u16, foot: bool) -> Self {
        let inset = inset.min(inner.width / 2);
        let area = Rect { x: inner.x + inset, width: inner.width - 2 * inset, ..inner };
        Rows { area, end: inner.bottom().saturating_sub(u16::from(foot)).max(inner.y), foot }
    }

    /// How many body lines there are above the foot.
    fn body(&self) -> u16 {
        self.end - self.area.y
    }

    /// Body line `dy`, if the dialog is tall enough to have it.
    fn at(&self, dy: u16) -> Option<Rect> {
        (dy < self.body()).then(|| Rect { y: self.area.y + dy, height: 1, ..self.area })
    }

    /// Lines top to bottom, each with how much it matters. Short of room, a
    /// dialog loses the one that matters least (blank spacers rank lowest; the
    /// lower one goes first among equals) and the rest close up, so what you
    /// type and the keys that act are the last to go.
    fn fit(&self, keep: &[u8]) -> Vec<Option<Rect>> {
        let mut shown = vec![true; keep.len()];
        for _ in 0..keep.len().saturating_sub(self.body() as usize) {
            if let Some(i) = (0..keep.len()).filter(|&i| shown[i]).min_by_key(|&i| (keep[i], std::cmp::Reverse(i))) {
                shown[i] = false;
            }
        }
        let mut dy = 0;
        shown
            .iter()
            .map(|&s| {
                s.then(|| {
                    dy += 1;
                    self.at(dy - 1)
                })
                .flatten()
            })
            .collect()
    }

    /// The foot's line, if there's room for one.
    fn foot(&self) -> Option<Rect> {
        (self.foot && self.area.height > 0).then(|| Rect { y: self.area.bottom() - 1, height: 1, ..self.area })
    }
}

pub(crate) fn modal_block<'a>(title: &'a str, t: &Theme) -> Block<'a> {
    Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(t.accent))
        .style(Style::new().bg(t.surface).fg(t.fg))
        .title(TLine::from(vec![
            Span::styled(" ✦ ", Style::new().fg(t.accent)),
            Span::styled(format!("{title} "), Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD)),
        ]))
}

pub(crate) fn input_spans(inp: &TextInput, active: bool, placeholder: &str, t: &Theme, max: usize) -> (Vec<Span<'static>>, Option<u16>) {
    if inp.text.is_empty() {
        let mut v = vec![Span::styled(placeholder.to_string(), Style::new().fg(t.muted).add_modifier(Modifier::ITALIC))];
        if active {
            v.insert(0, Span::raw(""));
        }
        return (v, active.then_some(0));
    }
    // Keep the cursor visible in long inputs by scrolling the window. `max`
    // is in cells, and CJK and emoji take two, so count cells, not chars.
    let chars: Vec<char> = inp.text.chars().collect();
    let cells = |c: char| unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
    let cursor = inp.cursor.min(chars.len());
    let (mut start, mut before) = (cursor, 0);
    while start > 0 && before + cells(chars[start - 1]) < max {
        start -= 1;
        before += cells(chars[start]);
    }
    let (mut shown, mut used) = (String::new(), 0);
    for &c in &chars[start..] {
        if used + cells(c) > max {
            break;
        }
        used += cells(c);
        shown.push(c);
    }
    (vec![Span::styled(shown, Style::new().fg(if active { t.fg_bright } else { t.fg }))], active.then_some(before as u16))
}

/// The Folder field's list, hung under it over the fields below, labels
/// and all, so a folder never reads as another field's value: as many
/// folders as `room` has lines, scrolled only to keep the chosen one in
/// sight, each `indent` in, under the field's text, with why it's there
/// on the right.
fn folder_list(f: &mut Frame, folders: &Folders, room: Rect, indent: usize, t: &Theme, hits: &mut Vec<(Rect, DialogHit)>) {
    let n = folders.list.len();
    let fit = (room.height as usize).min(n).min(FOLDER_LINES);
    if fit == 0 || (room.width as usize) < indent + 12 {
        return;
    }
    let mut top = folders.top.get().min(n - fit);
    if let Some(sel) = folders.sel {
        top = top.clamp((sel + 1).saturating_sub(fit), sel);
    }
    folders.top.set(top);
    let area = Rect { height: fit as u16, ..room };
    f.render_widget(Clear, area);
    f.buffer_mut().set_style(area, Style::new().bg(t.surface_hi));
    for (i, s) in folders.list.iter().enumerate().skip(top).take(fit) {
        let row = Rect { y: room.y + (i - top) as u16, height: 1, ..room };
        hits.push((row, DialogHit::Folder(i)));
        let chosen = folders.sel == Some(i);
        let (fg, note) = if chosen { (t.bg, t.bg) } else { (t.fg, t.muted) };
        if chosen {
            f.buffer_mut().set_style(row, Style::new().bg(t.accent).add_modifier(Modifier::BOLD));
        }
        // More above or below is said at the list's corners.
        let more = if i == top && top > 0 {
            " ▲"
        } else if i + 1 == top + fit && top + fit < n {
            " ▼"
        } else {
            ""
        };
        let why = format!("{}{more} ", s.why.label());
        // A path's end says more than its start.
        let path = trunc_start(&s.text, (row.width as usize).saturating_sub(indent + why.width() + 1));
        f.render_widget(Paragraph::new(Span::styled(format!("{:indent$}{path}", ""), Style::new().fg(fg))), row);
        f.render_widget(Paragraph::new(Span::styled(why, Style::new().fg(note))).alignment(Alignment::Right), row);
    }
}

/// The most folders the Folder field's list shows at once.
const FOLDER_LINES: usize = 8;

/// The chips `from..to` of a row too long for `room` cells: as many as fit,
/// scrolled only as far as it takes to keep `sel` in sight.
fn chip_window(widths: &[usize], sel: usize, room: usize) -> (usize, usize) {
    let mut from = 0;
    while from < sel && widths[from..=sel].iter().sum::<usize>() > room {
        from += 1;
    }
    let (mut to, mut used) = (from, 0);
    while to < widths.len() && used + widths[to] <= room {
        used += widths[to];
        to += 1;
    }
    (from, to.max(sel + 1))
}

/// The worktree branch and full path are one launch decision. Wrap the
/// path by cell width without losing separators, spaces or the repo root.
fn launch_details(form: &crate::app::NewForm, width: usize) -> (Vec<String>, bool) {
    use crate::app::checkout::Destination;
    let (title, path) = match form.destination() {
        Some(Ok(Destination::Direct(path))) => ("Direct edits in".to_string(), path),
        Some(Ok(Destination::Worktree { path, branch, reused })) => {
            let action = if *reused { "Reuse worktree" } else { "Create worktree" };
            (format!("{action} · {branch}"), path)
        }
        Some(Err(e)) => return (wrapped(std::slice::from_ref(e), width), false),
        None => return (vec!["Checking worktree destination…".into()], false),
    };
    let path = tilde(path);
    if path.chars().any(char::is_control) {
        return (vec!["Cannot display this path · change folder".into()], false);
    }
    if !form.worktree && title.width() + 1 + path.width() <= width {
        return (vec![format!("{title} {path}")], true);
    }
    (wrapped(&[title, path], width), true)
}

/// An open dialog. What in it can be clicked goes in `hits`.
fn modal(f: &mut Frame, app: &App, area: Rect, t: &Theme, hits: &mut Vec<(Rect, DialogHit)>) {
    app.dialog_hidden.set(false);
    let Some(m) = &app.modal else { return };
    match m {
        Modal::Menu(_) | Modal::Settings(_) | Modal::Review(_) => {}
        Modal::Missions(p) => crate::mission::panel::draw(f, app, p, area, t, hits),
        Modal::Preparing(_) | Modal::CheckingDelete(_) => {
            let (title, message, foot) = match m {
                Modal::Preparing(name) => ("Preparing worktree", format!("Starting {name}…"), "esc cancel launch · any created worktree stays"),
                _ => ("Delete project", "Checking whether the project is in use…".into(), "esc cancel deletion"),
            };
            let r = centered(area, 62, 5);
            f.render_widget(Clear, r);
            let block = modal_block(title, t);
            let rows = Rows::new(block.inner(r), 1, true);
            f.render_widget(block, r);
            if let Some(row) = rows.at(0) {
                f.render_widget(Paragraph::new(message), row);
            }
            if let Some(row) = rows.foot() {
                f.render_widget(Paragraph::new(foot).style(Style::new().fg(t.dim)), row);
                hits.push((row, DialogHit::Key(crossterm::event::KeyCode::Esc)));
            }
        }
        Modal::Projects { items, sel } => {
            let r = centered(area, 80, items.len().min(10) as u16 + 6);
            f.render_widget(Clear, r);
            let block = modal_block("Projects", t);
            let rows = Rows::new(block.inner(r), 1, true);
            f.render_widget(block, r);
            let intro = u16::from(rows.body() >= 3);
            if intro > 0 {
                let what = if items.len() == 1 {
                    "Create a project to group agents in their own session and starting folder."
                } else {
                    "Each project has its own agents and starting folder. * marks this session."
                };
                let short = "Projects group agents by starting folder.";
                let text = if what.width() <= rows.area.width as usize { what } else { short };
                f.render_widget(Paragraph::new(text).style(Style::new().fg(t.fg_bright)), rows.at(0).unwrap());
            }
            let fit = (rows.body() - intro) as usize;
            app.dialog_hidden.set(fit == 0 || rows.area.width < 8);
            let start = (sel + 1).saturating_sub(fit);
            for i in start..(start + fit).min(items.len() + 1) {
                let Some(row) = rows.at(intro + (i - start) as u16) else { continue };
                let cursor = if i == *sel { "›" } else { " " };
                let (label, path) = match items.get(i) {
                    Some((name, path, saved)) => {
                        let current = name == crate::session::name();
                        let mark = if current { "*" } else { " " };
                        let count = if current {
                            let n = app.agents.len();
                            format!(" · {n} agent{}", if n == 1 { "" } else { "s" })
                        } else {
                            saved.map(|n| format!(" · {n} saved")).unwrap_or_default()
                        };
                        let folder = if current && path.as_os_str().is_empty() {
                            tilde(&app.start_dir)
                        } else if path.as_os_str().is_empty() {
                            "no fixed folder".into()
                        } else {
                            tilde(path)
                        };
                        (format!("{cursor}{mark} {name}{count}  "), crate::hooks::printable(&folder))
                    }
                    None => (format!("{cursor}+ New project"), String::new()),
                };
                let style = if i == *sel { Style::new().fg(t.bg).bg(t.accent) } else { Style::new().fg(t.fg) };
                let room = (row.width as usize).saturating_sub(label.width() + 1);
                let line = TLine::from(vec![
                    Span::styled(label, style.add_modifier(Modifier::BOLD)),
                    Span::styled(trunc_start(&path, room), style),
                ]);
                f.render_widget(Paragraph::new(line).style(style), row);
                hits.push((row, DialogHit::Result(i)));
            }
            if let Some(row) = rows.foot() {
                let delete = *sel > 0 && *sel < items.len();
                let keys = " ↑↓ select   enter open   n new   esc close   ";
                let mut spans = vec![Span::styled(keys, Style::new().fg(t.dim))];
                if delete {
                    spans.push(Span::styled("d delete", Style::new().fg(t.red)));
                    hits.push((Rect { x: row.x + keys.width() as u16, width: 8, ..row }, DialogHit::Key(crossterm::event::KeyCode::Delete)));
                }
                f.render_widget(Paragraph::new(TLine::from(spans)), row);
            }
        }
        Modal::DeleteProject { plan, input } => {
            use crossterm::event::KeyCode;
            let width = area.width.saturating_sub(2).min(76);
            let path = crate::hooks::printable(&plan.folder.display().to_string());
            let lines = wrapped(&[path], width.saturating_sub(4) as usize);
            let r = centered(area, width, lines.len() as u16 + 12);
            f.render_widget(Clear, r);
            let title = format!("Delete project {}?", plan.name);
            let block = modal_block(&title, t);
            let rows = Rows::new(block.inner(r), 1, true);
            f.render_widget(block, r);
            if rows.area.width < 66 || (rows.body() as usize) < lines.len() + 9 {
                app.dialog_hidden.set(true);
                f.render_widget(Paragraph::new("Enlarge the window to review deletion. Esc cancels.").wrap(ratatui::widgets::Wrap { trim: true }), rows.area);
                return;
            }
            let danger = Style::new().fg(t.red).add_modifier(Modifier::BOLD);
            let row = |n| rows.at(n).unwrap();
            f.render_widget(Paragraph::new("All agents will stop. Unsaved work will be lost.").style(danger), row(0));
            f.render_widget(Paragraph::new("Deletes saved agents, missions, layouts, cases and clean worktrees,"), row(1));
            f.render_widget(Paragraph::new("including ignored files and merged branches. Dirty or shared"), row(2));
            f.render_widget(Paragraph::new("worktrees stay. This cannot be undone."), row(3));
            let y = lines.len() as u16 + 5;
            for (i, line) in lines.into_iter().enumerate() {
                f.render_widget(Paragraph::new(line).style(Style::new().fg(t.fg_bright)), row(5 + i as u16));
            }
            let (label, style) = if plan.files {
                ("[x] Delete this folder, ALL files and local Git history", danger)
            } else {
                ("[ ] Delete this folder and its files  (currently kept)", Style::new().fg(t.accent))
            };
            f.render_widget(Paragraph::new(label).style(style), row(y));
            hits.push((row(y), DialogHit::Key(KeyCode::Tab)));
            let confirmation = plan.confirmation();
            f.render_widget(Paragraph::new(format!("Type “{confirmation}” to confirm")), row(y + 2));
            let (spans, cursor) = input_spans(input, true, "", t, rows.area.width as usize);
            f.render_widget(Paragraph::new(TLine::from(spans)), row(y + 3));
            if let Some(x) = cursor {
                f.set_cursor_position((rows.area.x + x, row(y + 3).y));
            }
            if let Some(foot) = rows.foot() {
                let mut x = foot.x;
                for (label, key) in [("tab toggle files    ", KeyCode::Tab), ("esc cancel    ", KeyCode::Esc), ("enter delete", KeyCode::Enter)] {
                    let rect = Rect { x, width: label.width() as u16, ..foot };
                    let style = if key == KeyCode::Enter && input.text == confirmation { danger } else { Style::new().fg(t.dim) };
                    f.render_widget(Paragraph::new(label).style(style), rect);
                    hits.push((rect, DialogHit::Key(key)));
                    x += rect.width;
                }
            }
        }
        Modal::NewProject { base, fields, field } => {
            let r = centered(area, 68, 9);
            f.render_widget(Clear, r);
            let block = modal_block("New project", t);
            let rows = Rows::new(block.inner(r), 2, true);
            f.render_widget(block, r);
            let lines = rows.fit(&[0, 2, 0, 2, 1]);
            app.dialog_hidden.set(rows.body() < 2 || rows.area.width < 12);
            let default = tilde(&base.join(if fields[0].text.is_empty() { "<name>" } else { fields[0].text.trim() }));
            let default = trunc_start(&default, rows.area.width.saturating_sub(8) as usize);
            for (i, (label, hint)) in [("Name", "project name"), ("Folder", default.as_str())].into_iter().enumerate() {
                let Some(row) = lines[1 + 2 * i] else { continue };
                let active = i == *field;
                let (input, cursor) = input_spans(&fields[i], active, hint, t, row.width.saturating_sub(8) as usize);
                let mut spans = vec![Span::styled(format!("{label:<8}"), Style::new().fg(if active { t.accent } else { t.dim }))];
                spans.extend(input);
                f.render_widget(Paragraph::new(TLine::from(spans)), row);
                hits.push((row, DialogHit::Field(i)));
                if let Some(x) = cursor {
                    f.set_cursor_position((row.x + 8 + x, row.y));
                }
            }
            if let Some(row) = lines[4] {
                f.render_widget(Paragraph::new("        Missing folders will be created.").style(Style::new().fg(t.dim)), row);
            }
            if let Some(row) = rows.foot() {
                f.render_widget(Paragraph::new("tab next field    enter create and open    esc cancel").style(Style::new().fg(t.dim)), row);
            }
        }
        Modal::Search(s) => search_box(f, app, s, area, t, hits),
        Modal::Link(url, sel) => {
            use crate::app::LINK_BUTTONS;
            let w = url.width().max(buttons_width(&LINK_BUTTONS)) as u16 + 6;
            let rows = wrapped(std::slice::from_ref(url), w.min(area.width.saturating_sub(2)).saturating_sub(4) as usize);
            let r = centered(area, w, rows.len() as u16 + 5);
            f.render_widget(Clear, r);
            let block = modal_block("Open link in browser?", t);
            let inner = block.inner(r);
            f.render_widget(block, r);
            // Only offer to open a destination the user can read in full.
            if inner.height < rows.len() as u16 + 2 || (inner.width as usize) < buttons_width(&LINK_BUTTONS) {
                f.render_widget(Paragraph::new("Resize to see the link").alignment(Alignment::Center), inner);
                return;
            }
            let body = Rect { x: inner.x + 1, width: inner.width - 2, y: inner.y + 1, height: rows.len() as u16 };
            f.render_widget(Paragraph::new(rows.join("\n")).style(Style::new().fg(t.fg_bright)), body);
            let row = Rect { y: inner.bottom() - 1, height: 1, ..inner };
            buttons(f, row, t, &LINK_BUTTONS, *sel, t.green, hits);
        }
        Modal::New(form) => {
            // The kind row keeps the main kinds and "more ▸", so new kinds
            // don't widen it.
            let width = 72.min(area.width.saturating_sub(2)).saturating_sub(6) as usize;
            let (mut details, ready) = launch_details(form, width);
            if let Some(reason) = form.review {
                let reason = match reason {
                    crate::app::DestinationChange::NameTaken => "Name taken · review the new destination",
                    crate::app::DestinationChange::CheckoutChanged => "Destination changed · review before launch",
                };
                details.insert(0, trunc(reason, width));
            }
            // Keep the complete destination above the footer, out of the folder
            // list. Grow for long paths rather than clipping their leading root.
            let n = NEW_FIELDS.len() as u16;
            let needed = u16::try_from(details.len()).unwrap_or(u16::MAX);
            let r = centered(area, 72, 20.max(needed.saturating_add(n + 3)));
            f.render_widget(Clear, r);
            let block = modal_block("New agent", t);
            let inner = block.inner(r);
            f.render_widget(block, r);
            let rows = Rows::new(inner, 2, true);
            let fits = width >= 24 && rows.body() >= needed.saturating_add(2);
            let shown = if fits { needed } else { 0 };
            let notes = if form.kind.takes_prompts() && fits { (rows.body() - shown).saturating_sub(n).min(3) } else { 0 };
            let summary = shown + notes;
            let body = rows.body() - summary;
            for (i, line) in details.iter().take(shown as usize).enumerate() {
                let title = Span::styled(line.as_str(), Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD));
                f.render_widget(Paragraph::new(title), rows.at(body + i as u16).unwrap());
            }
            if notes > 0 {
                let note = "Auto may edit files or run commands without asking.";
                f.render_widget(Paragraph::new(trunc(note, width)).style(Style::new().fg(t.fg)), rows.at(body + shown).unwrap());
            }
            if notes >= 2 {
                let via = crate::install::needs(form.kind).replace("curl", "vendor script");
                let setup = format!("If missing, Trix installs via {via}.");
                f.render_widget(Paragraph::new(trunc(&setup, width)).style(Style::new().fg(t.fg)), rows.at(body + shown + 1).unwrap());
            }
            if notes >= 3 {
                f.render_widget(Paragraph::new("Sign-in and provider charges may apply.").style(Style::new().fg(t.fg)), rows.at(body + shown + 2).unwrap());
            }
            let step = if body >= 2 * n - 1 { 2 } else { 1 };
            let pad = u16::from(body >= (n - 1) * step + 2);
            let fit = (body - pad).div_ceil(step) as usize;
            // No line for a field: the active one takes the hint's, as
            // Broadcast's message does, so enter never launches unseen.
            let on_foot = fit == 0 && rows.foot().is_some();
            let fit = if on_foot { 1 } else { fit };
            app.dialog_hidden.set(!fits || !ready);
            // Scroll only as far as it takes to keep the active field in sight,
            // and never past the last field.
            let mut first = form.top.get().min(NEW_FIELDS.len().saturating_sub(fit));
            if form.field < first {
                first = form.field;
            } else if fit > 0 && form.field >= first + fit {
                first = form.field + 1 - fit;
            }
            form.top.set(first);
            let label_w = 11u16;
            let field_w = rows.area.width.saturating_sub(label_w) as usize;
            let mut cursor = None;
            // The Folder field's line, for its list to hang under, and where
            // the list's clicks go: before the fields it covers.
            let mut folder_row = None;
            let under = hits.len();
            for (i, name) in NEW_FIELDS.iter().enumerate().skip(first).take(fit) {
                let Some(row) = (if on_foot { rows.foot() } else { rows.at(pad + (i - first) as u16 * step) }) else { break };
                let y = row.y;
                let row_rect = row;
                let active = form.field == i;
                let lab = Span::styled(
                    format!("{}{:<9}", if active { "› " } else { "  " }, name),
                    Style::new().fg(if active { t.accent } else { t.dim }).add_modifier(if active { Modifier::BOLD } else { Modifier::empty() }),
                );
                let (spans, cur): (Vec<Span>, Option<u16>) = match i {
                    0 => {
                        let row = form.kind_row();
                        // Each chip is " label " and a space.
                        let widths: Vec<usize> = row.iter().map(|(l, _)| l.width() + 3).collect();
                        let chosen = row.iter().position(|(_, k)| *k == Some(form.kind)).unwrap_or(0);
                        // Open, more's kinds follow the main ones: ‹ says so.
                        let lead = usize::from(form.more);
                        let (from, to) = if lead + widths.iter().sum::<usize>() <= field_w { (0, row.len()) } else { chip_window(&widths, chosen, field_w.saturating_sub(2)) };
                        let mut v = Vec::new();
                        if form.more || from > 0 {
                            v.push(Span::styled("‹", Style::new().fg(t.muted)));
                        }
                        let mut x = row_rect.x + label_w + u16::from(form.more || from > 0);
                        for (label, kind) in row.iter().take(to).skip(from) {
                            let w = label.width() as u16 + 2;
                            if x + w <= row_rect.right() {
                                hits.push((Rect { x, width: w, ..row_rect }, DialogHit::Kind(*kind)));
                            }
                            x += w + 1;
                        }
                        for (c, (label, kind)) in row.iter().enumerate().take(to).skip(from) {
                            v.push(match kind {
                                Some(k) if c == chosen => Span::styled(
                                    format!(" {label} "),
                                    Style::new().fg(t.bg).bg(if active { t.accent } else { kind_color(t, *k) }).add_modifier(Modifier::BOLD),
                                ),
                                Some(_) => Span::styled(format!(" {label} "), Style::new().fg(t.dim)),
                                None => Span::styled(format!(" {label} "), Style::new().fg(t.muted)),
                            });
                            v.push(Span::raw(" "));
                        }
                        if to < row.len() {
                            v.push(Span::styled("›", Style::new().fg(t.muted)));
                        }
                        (v, None)
                    }
                    1 => input_spans(&form.dir, active, "~/path/to/project", t, field_w),
                    2 => input_spans(&form.name, active, "agent name", t, field_w),
                    3 => input_spans(&form.prompt, active, "optional first message", t, field_w),
                    4 => {
                        let (dot, txt) = if form.worktree { ("●", "on · separate checkout") } else { ("○", "off · anyone here edits the same files") };
                        let v = vec![
                            Span::styled(format!("{dot} "), Style::new().fg(if form.worktree { t.green } else { t.dim })),
                            Span::styled(txt, Style::new().fg(t.fg_bright)),
                        ];
                        (v, None)
                    }
                    _ => {
                        let ph = if form.kind == Kind::Custom { "command to run, e.g. aider --model …" } else { "extra flags, e.g. --model opus" };
                        input_spans(&form.args, active, ph, t, field_w)
                    }
                };
                if i == 1 && active && !on_foot {
                    folder_row = Some(row);
                }
                // After the kind chips: those are found first.
                hits.push((row, DialogHit::Field(i)));
                let mut line = vec![lab];
                if !matches!(i, 0) {
                    line.push(Span::raw(" "));
                }
                line.extend(spans);
                f.render_widget(Paragraph::new(TLine::from(line)), row);
                if let Some(cx) = cur {
                    cursor = Some((row.x + label_w + 1 + cx, y));
                }
            }
            let picking = folder_row.is_some_and(|row| {
                let room = Rect { y: row.y + 1, height: (rows.end - summary).saturating_sub(row.y + 1), ..row };
                let mut over = Vec::new();
                folder_list(f, &form.folders, room, label_w as usize + 1, t, &mut over);
                hits.splice(under..under, over);
                form.folders.sel.is_some()
            });
            // Fields out of sight are marked on the border, which costs no line.
            if first > 0 {
                border_note(f, r, true, "▲ more", t);
            }
            if first + fit < NEW_FIELDS.len() {
                border_note(f, r, false, "▼ more", t);
            }
            let foot_w = r.width.saturating_sub(4) as usize;
            let foot = if !fits {
                TLine::from(Span::styled(trunc("Resize to see destination", foot_w), Style::new().fg(t.accent)))
            } else if let Some(e) = &form.error {
                TLine::from(Span::styled(trunc(&format!("✕ {e}"), foot_w), Style::new().fg(t.red)))
            } else if !ready && !picking {
                let hint = if matches!(form.destination(), Some(Err(_))) { "enter retry · esc cancel" } else { "esc cancel" };
                TLine::from(Span::styled(hint, Style::new().fg(t.fg)))
            } else if form.review.is_some() && ready {
                fit_hints(&[("tab", "accept destination")], &[], foot_w, true, t)
            } else if form.field == 1 {
                // Short of room, pick goes first, then complete.
                fit_hints(&[("tab", "complete"), ("↑↓", "pick"), ("enter", if picking { "choose" } else { "launch" })], &[1, 0], foot_w, true, t)
            } else {
                let mut hints = vec![("tab", "next")];
                match form.field {
                    0 => hints.push(("←→", "agent")),
                    4 => hints.push(("space", "toggle")),
                    _ => {}
                }
                hints.push(("enter", "launch"));
                let drop = if hints.len() == 3 { &[1, 0, 2][..] } else { &[0, 1][..] };
                fit_hints(&hints, drop, foot_w, true, t)
            };
            if let Some(row) = rows.foot().filter(|_| !on_foot) {
                // One cell nearer the right border than the fields' edge.
                let row = Rect { x: r.x + 2, width: r.width.saturating_sub(4), ..row };
                hint_hits(&foot, row, hits);
                f.render_widget(Paragraph::new(foot).alignment(Alignment::Right), row);
            }
            if let Some(c) = cursor {
                f.set_cursor_position(c);
            }
        }
        Modal::Broadcast(inp, target) => {
            let r = centered(area, 72, 9);
            f.render_widget(Clear, r);
            let block = modal_block("Broadcast", t);
            let inner = block.inner(r);
            f.render_widget(block, r);
            // A spacer, the target, a spacer, the message, then a note under a
            // spacer when there is one; the hint is on the last line.
            let rows = Rows::new(inner, 2, true);
            let n = app.agents.iter().filter(|a| app.reaches(a, *target)).count();
            let held = app.agents.iter().filter(|a| a.kind.takes_prompts() && matches!(a.state, State::Blocked | State::Starting)).count();
            let pill = |on: bool, s: &'static str| {
                if on {
                    Span::styled(format!(" {s} "), Style::new().fg(t.bg).bg(t.accent).add_modifier(Modifier::BOLD))
                } else {
                    Span::styled(format!(" {s} "), Style::new().fg(t.dim))
                }
            };
            let note = if held > 0 {
                Some(format!("skipping {held} on a prompt — answer {} first", if held == 1 { "it" } else { "them" }))
            } else if n == 0 {
                // "→ 0 agents" alone leaves you guessing.
                let any = app.agents.iter().any(|a| a.kind.takes_prompts() && a.state != State::Exited);
                Some(if any { "no agent is free to take it right now" } else { "shells and exited agents don't take a broadcast" }.to_string())
            } else {
                None
            };
            // The message is the last to go: typing into a box you can't see
            // is worse than not knowing where it goes.
            let keep: &[u8] = if note.is_some() { &[1, 4, 2, 6, 0, 3] } else { &[1, 4, 2, 6] };
            let lines = rows.fit(keep);
            // No room for it in the body: it takes the hint's line.
            let (input_row, hint_row) = match lines[3] {
                Some(r) => (Some(r), rows.foot()),
                None => (rows.foot(), None),
            };
            app.dialog_hidden.set(input_row.is_none());
            if let Some(row) = lines[1] {
                // Narrow, the target not chosen goes, then "To", then the
                // count's spacing: how many it reaches stays to the last.
                let count = format!("→ {n} agent{}", if n == 1 { "" } else { "s" });
                let to = Span::styled("To  ", Style::new().fg(t.dim));
                let word = |target| match target {
                    BroadcastTarget::All => "every agent",
                    BroadcastTarget::Waiting => "idle & done only",
                    BroadcastTarget::Selected => "selected",
                };
                let chosen = pill(true, word(*target));
                // The selection comes first, and only while there is one.
                let mut every = vec![to.clone()];
                let targets: &[BroadcastTarget] = if app.selected.is_empty() {
                    &[BroadcastTarget::All, BroadcastTarget::Waiting]
                } else {
                    &[BroadcastTarget::Selected, BroadcastTarget::All, BroadcastTarget::Waiting]
                };
                for (k, &o) in targets.iter().enumerate() {
                    if k > 0 {
                        every.push(Span::raw(" "));
                    }
                    every.push(pill(*target == o, word(o)));
                }
                every.push(Span::styled(format!("   {count}"), Style::new().fg(t.fg)));
                let tries = [
                    every,
                    vec![to, chosen.clone(), Span::styled(format!("   {count}"), Style::new().fg(t.fg))],
                    vec![chosen, Span::styled(format!(" {count}"), Style::new().fg(t.fg))],
                ];
                // All the targets fit: each can be clicked.
                if TLine::from(tries[0].clone()).width() <= row.width as usize {
                    let mut x = row.x + 4;
                    for &o in targets {
                        let w = word(o).width() as u16 + 2;
                        hits.push((Rect { x, width: w, ..row }, DialogHit::Target(o)));
                        x += w + 1;
                    }
                }
                let line = tries
                    .into_iter()
                    .map(TLine::from)
                    .find(|l| l.width() <= row.width as usize)
                    .unwrap_or_else(|| TLine::from(Span::styled(trunc(&count, row.width as usize), Style::new().fg(t.fg))));
                f.render_widget(Paragraph::new(line), row);
            }
            if let (Some(note), Some(Some(row))) = (note, lines.get(5)) {
                f.render_widget(Paragraph::new(Span::styled(note, Style::new().fg(t.dim))), *row);
            }
            if let Some(row) = input_row {
                let (spans, cur) = input_spans(inp, true, "message to send…", t, (row.width as usize).saturating_sub(2));
                let mut line = vec![Span::styled("› ", Style::new().fg(t.accent))];
                line.extend(spans);
                f.render_widget(Paragraph::new(TLine::from(line)), row);
                if let Some(cx) = cur {
                    f.set_cursor_position((row.x + 2 + cx, row.y));
                }
            }
            if let Some(row) = hint_row {
                let hints = fit_hints(&[("tab", "target"), ("enter", "send")], &[0, 1], row.width as usize, true, t);
                hint_hits(&hints, row, hits);
                f.render_widget(Paragraph::new(hints).alignment(Alignment::Right), row);
            }
        }
        Modal::Rename(_, inp) => {
            let r = centered(area, 50, 5);
            f.render_widget(Clear, r);
            let block = modal_block("Rename", t);
            let inner = block.inner(r);
            f.render_widget(block, r);
            let Some(row) = Rows::new(inner, 2, false).fit(&[0, 1])[1] else {
                app.dialog_hidden.set(true);
                return;
            };
            let (spans, cur) = input_spans(inp, true, "name", t, (row.width as usize).saturating_sub(2));
            let mut line = vec![Span::styled("› ", Style::new().fg(t.accent))];
            line.extend(spans);
            f.render_widget(Paragraph::new(TLine::from(line)), row);
            if let Some(cx) = cur {
                f.set_cursor_position((row.x + 2 + cx, row.y));
            }
        }
        Modal::ConfirmClose(id, sel) => {
            let name = app.agents.iter().find(|a| a.id == *id).map(|a| a.name.clone()).unwrap_or_default();
            let extra = close_line(app, false);
            // Named in the title too: on a short terminal the question goes.
            app.dialog_hidden.set(confirm_with(f, area, t, &format!("Close {name}"), &format!("Stop {name} and close its pane?"), extra.as_deref(), app.close_buttons(), *sel, hits));
        }
        Modal::ConfirmCloseMany(ids, sel) => {
            let picked: Vec<&Agent> = app.agents.iter().filter(|a| ids.contains(&a.id)).collect();
            let n = picked.len();
            let running = picked.iter().filter(|a| a.state != State::Exited).count();
            let names = picked.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
            let still = match running {
                0 => String::new(),
                1 => " 1 is still running.".into(),
                r => format!(" {r} are still running."),
            };
            let text = format!("Stop {} and close their panes?{still}", trunc(&names, 48));
            let extra = close_line(app, true);
            app.dialog_hidden.set(confirm_with(f, area, t, &format!("Close {n} agent{}", if n == 1 { "" } else { "s" }), &text, extra.as_deref(), app.close_buttons(), *sel, hits));
        }
        Modal::ConfirmQuit(sel) => {
            let live = app.agents.iter().filter(|a| a.state != State::Exited).count();
            let detach = app.config.keys.label(Action::Detach).map(|k| format!(" {k} detaches instead.")).unwrap_or_default();
            if let Some(target) = app.restart_for_update() {
                let title = format!("Quit trix v{} · target v{target}", env!("CARGO_PKG_VERSION"));
                let text = format!("Quit stops {live} running agent{}. Finish work first.", if live == 1 { "" } else { "s" });
                let extra = format!("Binary changed. Run `{}` again to load it.", crate::session::command());
                app.dialog_hidden.set(confirm_with(f, area, t, &title, &text, Some(&extra), &CONFIRM_BUTTONS, *sel, hits));
                return;
            }
            app.dialog_hidden.set(confirm(f, area, t, "Quit trix", &format!("{live} agent{} still running and will be stopped.{detach}", if live == 1 { " is" } else { "s are" }), *sel, hits));
        }
        Modal::Help => help(f, app, area, t, hits),
        Modal::Guide(offset) => guide(f, app, area, t, offset, hits),
        Modal::Spend(s) => spend_panel(f, app, s, area, t),
        Modal::Restore(sel) => {
            let summary = app.pending_restore.as_ref().map(|p| p.summary()).unwrap_or_default();
            restore_prompt(f, area, t, &summary, *sel, &app.dialog_hidden, hits);
        }
        Modal::TrustSetup(ask) => app.dialog_hidden.set(trust_prompt(f, area, t, ask, hits)),
        Modal::Update(ask) => app.dialog_hidden.set(update_prompt(f, area, t, ask, hits)),
    }
}

/// `lines`, each cut to `width` cells. Nothing is dropped: a long command
/// reads on the next row.
pub(crate) fn wrapped(lines: &[String], width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in lines {
        let (mut row, mut w) = (String::new(), 0);
        for c in line.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if w + cw > width {
                out.push(std::mem::take(&mut row));
                w = 0;
            }
            row.push(c);
            w += cw;
        }
        out.push(row);
    }
    out
}

/// What a repository's `.trix.toml` would do, all of it, or no buttons: you
/// can't say yes to commands the window is too small to show. True when the
/// buttons aren't there.
fn trust_prompt(f: &mut Frame, area: Rect, t: &Theme, ask: &TrustAsk, hits: &mut Vec<(Rect, DialogHit)>) -> bool {
    let text = ask.repo.describe();
    let widest = text.iter().map(|l| l.width()).max().unwrap_or(0).max(buttons_width(&TRUST_BUTTONS));
    let w = (widest as u16 + 6).min(area.width.saturating_sub(2));
    let rows = wrapped(&text, w.saturating_sub(4) as usize);
    let r = centered(area, w, rows.len() as u16 + 6);
    f.render_widget(Clear, r);
    let block = modal_block("Trust this repository's worktree setup?", t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let fits = inner.height as usize >= rows.len() + 3 && inner.width >= 3;
    if !fits {
        let say = Paragraph::new(Span::styled("Too small to show what would run: make the window bigger. esc goes back.", Style::new().fg(t.fg))).wrap(ratatui::widgets::Wrap { trim: true });
        f.render_widget(say, inner);
        return true;
    }
    let body = Rect { x: inner.x + 1, y: inner.y + 1, width: inner.width - 2, height: rows.len() as u16 };
    let lines: Vec<TLine> = rows.into_iter().map(|l| TLine::from(Span::styled(l, Style::new().fg(t.fg)))).collect();
    f.render_widget(Paragraph::new(lines), body);
    let row = Rect { y: inner.bottom() - 1, height: 1, ..inner };
    buttons(f, row, t, &TRUST_BUTTONS, ask.sel, t.red, hits);
    false
}

/// Confirmation dialog for updating trix: shows the exact commands that will
/// run in a separate OS terminal window, or hides its buttons if the window is
/// too small to read them.
fn update_prompt(f: &mut Frame, area: Rect, t: &Theme, ask: &UpdateAsk, hits: &mut Vec<(Rect, DialogHit)>) -> bool {
    let text = ask.plan.describe(&ask.current);
    let widest = text.iter().map(|l| l.width()).max().unwrap_or(0).max(buttons_width(&UPDATE_BUTTONS));
    let w = (widest as u16 + 6).min(area.width.saturating_sub(2));
    let rows = wrapped(&text, w.saturating_sub(4) as usize);
    let r = centered(area, w, rows.len() as u16 + 6);
    f.render_widget(Clear, r);
    let block = modal_block("Update trix", t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let fits = inner.height as usize >= rows.len() + 3 && inner.width >= 3;
    if !fits {
        let say = Paragraph::new(Span::styled("Too small to show what would run: make the window bigger. esc goes back.", Style::new().fg(t.fg))).wrap(ratatui::widgets::Wrap { trim: true });
        f.render_widget(say, inner);
        return true;
    }
    let body = Rect { x: inner.x + 1, y: inner.y + 1, width: inner.width - 2, height: rows.len() as u16 };
    let lines: Vec<TLine> = rows
        .into_iter()
        .map(|l| {
            let color = if l.starts_with("  ") { t.fg_bright } else { t.fg };
            TLine::from(Span::styled(l, Style::new().fg(color)))
        })
        .collect();
    f.render_widget(Paragraph::new(lines), body);
    let row = Rect { y: inner.bottom() - 1, height: 1, ..inner };
    buttons(f, row, t, &UPDATE_BUTTONS, ask.sel, t.green, hits);
    false
}

fn restore_prompt(f: &mut Frame, area: Rect, t: &Theme, text: &str, sel: usize, hidden: &std::cell::Cell<bool>, hits: &mut Vec<(Rect, DialogHit)>) {
    let r = centered(area, (text.width() as u16 + 8).max(52), 7);
    f.render_widget(Clear, r);
    let block = modal_block("Pick up where you left off?", t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    // Centered across the whole width; a line with no room isn't drawn.
    let lines = Rows::new(inner, 0, false).fit(&[0, 2, 1, 3]);
    hidden.set(lines[3].is_none());
    if let Some(row) = lines[1] {
        f.render_widget(Paragraph::new(Span::styled(text.to_string(), Style::new().fg(t.fg))).alignment(Alignment::Center), row);
    }
    if let Some(row) = lines[3] {
        buttons(f, row, t, &RESTORE_BUTTONS, sel, t.green, hits);
    }
}

/// What the close dialog says of the worktrees its agents leave: still
/// looking, or what was found. `many`: the many-close's one summary line.
pub(crate) fn close_line(app: &App, many: bool) -> Option<String> {
    let c = app.close_check.as_ref()?;
    let Some(found) = &c.found else { return Some(if many { "checking their worktrees…" } else { "checking its worktree…" }.into()) };
    if many {
        return crate::offer::summary(found);
    }
    found.first().map(crate::offer::line)
}

/// A yes/no dialog. True when it had no room to show its buttons.
fn confirm(f: &mut Frame, area: Rect, t: &Theme, title: &str, text: &str, sel: usize, hits: &mut Vec<(Rect, DialogHit)>) -> bool {
    confirm_with(f, area, t, title, text, None, &CONFIRM_BUTTONS, sel, hits)
}

/// `confirm`, with a line more under the question and its own buttons.
#[allow(clippy::too_many_arguments)]
fn confirm_with(f: &mut Frame, area: Rect, t: &Theme, title: &str, text: &str, extra: Option<&str>, all: &[(&str, &str)], sel: usize, hits: &mut Vec<(Rect, DialogHit)>) -> bool {
    let widest = text.width().max(extra.map_or(0, |e| e.width())).max(buttons_width(all));
    let r = centered(area, (widest as u16 + 8).max(44), if extra.is_some() { 8 } else { 7 });
    f.render_widget(Clear, r);
    let block = modal_block(title, t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    // Centered across the whole width; a line with no room isn't drawn.
    // Short of room, the spacers go, then the question: the keys stay. The
    // line about the worktree goes before the question does.
    let say = |f: &mut Frame, row: Rect, s: &str, c| f.render_widget(Paragraph::new(Span::styled(s.to_string(), Style::new().fg(c))).alignment(Alignment::Center), row);
    let keys = if let Some(extra) = extra {
        let lines = Rows::new(inner, 0, false).fit(&[0, 2, 2, 1, 3]);
        if let Some(row) = lines[1] {
            say(f, row, text, t.fg);
        }
        if let Some(row) = lines[2] {
            say(f, row, extra, t.dim);
        }
        lines[4]
    } else {
        let lines = Rows::new(inner, 0, false).fit(&[0, 2, 1, 3]);
        if let Some(row) = lines[1] {
            say(f, row, text, t.fg);
        }
        lines[3]
    };
    if let Some(row) = keys {
        buttons(f, row, t, all, sel, t.red, hits);
    }
    keys.is_none()
}

/// A yes/no dialog's buttons, centred on `row`: each its key and what it
/// does. The active one (`sel`, the one enter presses) is lit, the first in
/// `first`'s colour and the others in the accent; each can be clicked.
/// How wide `buttons` draws these, gaps included.
fn buttons_width(all: &[(&str, &str)]) -> usize {
    all.iter().map(|(k, l)| k.width() + l.width() + 3).sum::<usize>() + 5 * all.len().saturating_sub(1)
}

fn buttons(f: &mut Frame, row: Rect, t: &Theme, all: &[(&str, &str)], sel: usize, first: Color, hits: &mut Vec<(Rect, DialogHit)>) {
    const GAP: usize = 5;
    let mut spans = Vec::new();
    let mut at = Vec::new();
    let mut w = 0;
    for (i, (key, label)) in all.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" ".repeat(GAP)));
            w += GAP;
        }
        let (chip, text) = if i == sel {
            (
                Style::new().fg(t.bg).bg(if i == 0 { first } else { t.accent }).add_modifier(Modifier::BOLD),
                Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            )
        } else {
            (Style::new().fg(t.fg_bright).bg(t.surface_hi), Style::new().fg(t.dim))
        };
        let (chip_s, text_s) = (format!(" {key} "), format!(" {label}"));
        let bw = chip_s.width() + text_s.width();
        at.push((w, bw));
        w += bw;
        spans.push(Span::styled(chip_s, chip));
        spans.push(Span::styled(text_s, text));
    }
    // Where centring puts the line, so the clicks land on what they show.
    let x0 = row.x + (row.width as usize).saturating_sub(w) as u16 / 2;
    for (i, (from, bw)) in at.into_iter().enumerate() {
        let x = x0 + from as u16;
        if x < row.right() {
            hits.push((Rect { x, width: (bw as u16).min(row.right() - x), ..row }, DialogHit::Button(i)));
        }
    }
    f.render_widget(Paragraph::new(TLine::from(spans)).alignment(Alignment::Center), row);
}

/// "↑340", "↑12k", or "on screen" for a hit on the live screen.
fn hit_place(h: &crate::search::Hit) -> String {
    match h.from_bottom {
        _ if h.start.line.0 >= 0 => "on screen".into(),
        n if n >= 10_000 => format!("↑{}k", n / 1000),
        n if n >= 1000 => format!("↑{:.1}k", n as f32 / 1000.0),
        n => format!("↑{n}"),
    }
}

fn search_box(f: &mut Frame, app: &App, s: &Search, area: Rect, t: &Theme, hits: &mut Vec<(Rect, DialogHit)>) {
    let r = centered(area, 110, area.height.saturating_sub(4).clamp(9, 26));
    f.render_widget(Clear, r);
    let block = modal_block("Search every agent", t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let inner = Rect { x: inner.x + 2, y: inner.y + 1, width: inner.width.saturating_sub(4), height: inner.height.saturating_sub(1) };
    // Query, and the count on the right.
    let searching = s.pending.is_some() || app.search_due.is_some();
    let count = match (s.input.text.trim().is_empty(), s.hits.len()) {
        (true, _) => String::new(),
        (false, 0) if searching => "searching…".into(),
        (false, 0) => "no matches".into(),
        (false, n) => {
            let more = if s.capped { "+" } else { "" };
            format!("{n}{more} line{} · {} agent{}", if n == 1 { "" } else { "s" }, s.agents, if s.agents == 1 { "" } else { "s" })
        }
    };
    let room = (inner.width as usize).saturating_sub(count.width() + 4);
    let (spans, cur) = input_spans(&s.input, true, "search all scrollback…", t, room);
    let mut line = vec![Span::styled("› ", Style::new().fg(t.accent))];
    line.extend(spans);
    f.render_widget(Paragraph::new(TLine::from(line)), Rect { height: 1, ..inner });
    f.render_widget(
        Paragraph::new(Span::styled(count, Style::new().fg(t.dim))).alignment(Alignment::Right),
        Rect { height: 1, ..inner },
    );
    if let Some(cx) = cur {
        f.set_cursor_position((inner.x + 2 + cx, inner.y));
    }

    let list = Rect { y: inner.y + 2, height: inner.height.saturating_sub(4), ..inner };
    if s.hits.is_empty() {
        let note = if s.input.text.trim().is_empty() {
            "lowercase ignores case · any capital matches exactly"
        } else if searching {
            ""
        } else {
            "nothing in any agent's scrollback matches"
        };
        f.render_widget(Paragraph::new(Span::styled(note, Style::new().fg(t.muted))), Rect { height: 1, ..list });
    } else {
        let names: std::collections::HashMap<u32, &Agent> = app.agents.iter().map(|a| (a.id, a)).collect();
        let name_w = s.hits.iter().filter_map(|h| names.get(&h.agent)).map(|a| a.name.width()).max().unwrap_or(4).min(16);
        let rows = list.height as usize;
        let top = if s.sel >= rows { s.sel + 1 - rows } else { 0 };
        for (i, h) in s.hits.iter().enumerate().skip(top).take(rows) {
            let y = list.y + (i - top) as u16;
            let selected = i == s.sel;
            let row = Rect { y, height: 1, ..list };
            hits.push((row, DialogHit::Result(i)));
            if selected {
                f.buffer_mut().set_style(row, Style::new().bg(t.surface_hi));
            }
            let (name, color) = match names.get(&h.agent) {
                Some(a) => (trunc(&a.name, name_w), kind_color(t, a.kind)),
                None => ("gone".into(), t.muted),
            };
            let place = hit_place(h);
            let fixed = 2 + name_w + 2 + 10 + 1;
            let width = (list.width as usize).saturating_sub(fixed);
            let (text, at) = crate::search::snippet(&h.text, h.at, h.len, width);
            let chars: Vec<char> = text.chars().collect();
            let end = (at + h.len).min(chars.len());
            let (before, hit, after): (String, String, String) =
                (chars[..at].iter().collect(), chars[at..end].iter().collect(), chars[end..].iter().collect());
            let base = Style::new().fg(if selected { t.fg_bright } else { t.fg });
            let spans = vec![
                Span::styled(if selected { "▸ " } else { "  " }, Style::new().fg(t.accent)),
                Span::styled(format!("{name:<name_w$}  "), Style::new().fg(color)),
                Span::styled(format!("{place:>9} "), Style::new().fg(t.dim)),
                Span::raw(" "),
                Span::styled(before, base),
                Span::styled(hit, Style::new().fg(t.bg).bg(t.accent).add_modifier(Modifier::BOLD)),
                Span::styled(after, base),
            ];
            f.render_widget(Paragraph::new(TLine::from(spans)), row);
        }
    }

    // The gaps are spans of their own, so a click on one presses nothing.
    let foot = TLine::from(vec![
        Span::styled("↑↓", Style::new().fg(t.fg)),
        Span::styled(" select", Style::new().fg(t.dim)),
        Span::raw("   "),
        Span::styled("enter", Style::new().fg(t.accent).add_modifier(Modifier::BOLD)),
        Span::styled(" jump", Style::new().fg(t.dim)),
        Span::raw("   "),
        Span::styled("esc", Style::new().fg(t.fg)),
        Span::styled(" close", Style::new().fg(t.dim)),
    ]);
    let row = Rect { y: r.bottom().saturating_sub(2), height: 1, ..inner };
    hint_hits(&foot, row, hits);
    f.render_widget(Paragraph::new(foot).alignment(Alignment::Right), row);
}

/// The key shown beside a menu item: its workspace key, if it has one and
/// it works in the menu too. (Enter restarts an exited agent outside the
/// menu, but in it Enter picks the highlighted item.)
fn menu_key(app: &App, item: MenuItem) -> String {
    item.action().and_then(|a| app.config.keys.label(a)).unwrap_or_default()
}

/// Where a menu goes: from the click down and right, kept on screen
/// (up or left when there's no room), or centred when opened by key.
fn menu_rect(at: Option<(u16, u16)>, w: u16, h: u16, area: Rect) -> Rect {
    let (w, h) = (w.min(area.width), h.min(area.height));
    let Some((x, y)) = at else { return centered(area, w, h) };
    let x = x.min(area.right().saturating_sub(w)).max(area.x);
    // Up from the click when there's no room below. A click left below the
    // screen by a resize since still lands it on screen.
    let y = if y + h <= area.bottom() { y } else { (y + 1).min(area.bottom()).saturating_sub(h).max(area.y) };
    Rect { x, y, width: w, height: h }
}

fn agent_menu(f: &mut Frame, app: &mut App, m: crate::app::Menu, area: Rect, t: &Theme) {
    let items = app.menu_items(m.agent);
    let Some(a) = app.agents.iter().find(|a| a.id == m.agent) else { return };
    let keys: Vec<String> = items.iter().map(|&i| menu_key(app, i)).collect();
    let labels: Vec<String> = items.iter().map(|&i| app.menu_label(m.agent, i)).collect();
    let label_w = labels.iter().map(|l| l.width()).max().unwrap_or(0);
    let key_w = keys.iter().map(|k| k.width()).max().unwrap_or(0);
    // The selection's menu is about all of them.
    let name = if app.menu_is_bulk(m.agent) { format!("{} selected", app.selected.len()) } else { trunc(&a.name, 24) };
    let w = (label_w + if key_w > 0 { key_w + 3 } else { 0 } + 4).max(name.width() + 7) as u16;
    let r = menu_rect(m.at, w, items.len() as u16 + 2, area);
    f.render_widget(Clear, r);
    let block = modal_block(&name, t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    app.hits.menu = Some(r);
    for (n, ((&item, key), label)) in items.iter().zip(&keys).zip(&labels).enumerate() {
        let row = Rect { y: inner.y + n as u16, height: 1, ..inner };
        if row.y >= inner.bottom() {
            break;
        }
        let selected = item == m.sel || (n == 0 && !items.contains(&m.sel));
        let base = if selected { Style::new().fg(t.bg).bg(t.accent).add_modifier(Modifier::BOLD) } else { Style::new().fg(t.fg) };
        // The item's letter, underlined where it first appears.
        let label = label.as_str();
        let at = label.char_indices().find(|(_, c)| c.to_ascii_lowercase() == item.letter()).map(|(i, _)| i);
        let mut spans = vec![Span::styled(" ", base)];
        match at {
            Some(i) => {
                let end = i + label[i..].chars().next().map_or(0, char::len_utf8);
                spans.push(Span::styled(&label[..i], base));
                spans.push(Span::styled(&label[i..end], base.add_modifier(Modifier::UNDERLINED)));
                spans.push(Span::styled(&label[end..], base));
            }
            None => spans.push(Span::styled(label, base)),
        }
        let gap = (row.width as usize).saturating_sub(label.width() + key.width() + 2);
        spans.push(Span::styled(" ".repeat(gap), base));
        spans.push(Span::styled(key.clone(), if selected { base } else { Style::new().fg(t.dim) }));
        spans.push(Span::styled(" ", base));
        f.render_widget(Paragraph::new(TLine::from(spans)), row);
        app.hits.menu_items.push((row, item));
    }
}

// ───────────────────────────── review ─────────────────────────────

/// A row of the review: a line of the diff, or the note under one.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ReviewRow {
    Line(usize),
    Note(usize),
}

/// The review's rows, in order: each line, and under a line with a note
/// (or the one being written) the note.
pub fn review_rows(r: &crate::review::Review) -> Vec<ReviewRow> {
    let writing = matches!(r.mode, crate::review::Mode::Note(_)).then_some(r.cursor);
    let mut rows = Vec::with_capacity(r.lines.len() + r.notes.len());
    for i in 0..r.lines.len() {
        rows.push(ReviewRow::Line(i));
        if writing == Some(i) || r.note_at(i).is_some() {
            rows.push(ReviewRow::Note(i));
        }
    }
    rows
}

/// A diff line's text as one row of cells: tabs as spaces, no controls.
fn diff_text(s: &str) -> String {
    s.replace('\t', "    ").chars().filter(|c| !c.is_control()).collect()
}

fn review(f: &mut Frame, app: &mut App, area: Rect, t: &Theme) {
    use crate::review::{Kind as L, Mode};
    let Some(Modal::Review(rv)) = &app.modal else { return };
    // Edge to edge between the bars: a margin would show the pane's own
    // border beside the review's, a second edge.
    let r = Rect { x: area.x, y: area.y + 1, width: area.width, height: area.height.saturating_sub(2) };
    f.render_widget(Clear, r);
    let name = app.agents.iter().find(|a| a.id == rv.agent).map(|a| a.name.clone()).unwrap_or_default();
    let title = if name.is_empty() { "Review".to_string() } else { format!("Review · {name}") };
    let block = modal_block(&title, t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let inner = Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner };
    let w = inner.width as usize;

    // The head: where it is, what changed, how many notes.
    let p = &rv.place;
    let mut head = vec![Span::styled(p.branch.clone().unwrap_or_else(|| "detached HEAD".into()), Style::new().fg(t.magenta).add_modifier(Modifier::BOLD))];
    if let Some(base) = &p.base {
        head.push(Span::styled(format!(" → {base}"), Style::new().fg(t.dim)));
        if let Some(n) = p.ahead {
            head.push(Span::styled(format!(" · {n} commit{} ahead", if n == 1 { "" } else { "s" }), Style::new().fg(t.dim)));
        }
    }
    head.push(Span::styled("   ", Style::new()));
    if rv.files.is_empty() {
        head.push(Span::styled("nothing uncommitted", Style::new().fg(t.dim)));
    } else {
        let n = rv.files.len();
        head.push(Span::styled(format!("{n} file{} ", if n == 1 { "" } else { "s" }), Style::new().fg(t.fg)));
        head.push(Span::styled(format!("+{}", rv.added()), Style::new().fg(t.green)));
        head.push(Span::styled(format!(" −{}", rv.removed()), Style::new().fg(t.red)));
    }
    if !rv.notes.is_empty() {
        let n = rv.notes.len();
        head.push(Span::styled(format!("   ● {n} note{}", if n == 1 { "" } else { "s" }), Style::new().fg(t.yellow)));
    }
    f.render_widget(Paragraph::new(TLine::from(head)), Rect { height: 1, ..inner });

    // The diff, between the head and the foot.
    let body = Rect { y: inner.y + 2, height: inner.height.saturating_sub(6), ..inner };
    let rows = review_rows(rv);
    let fit = body.height as usize;
    rv.page.set(fit.saturating_sub(2).max(1));
    let cur = rows.iter().position(|&x| x == ReviewRow::Line(rv.cursor)).unwrap_or(0);
    // The cursor's line and its note stay on screen; the view scrolls only
    // when they'd leave it.
    let last = cur + usize::from(rows.get(cur + 1) == Some(&ReviewRow::Note(rv.cursor)));
    let mut top = rv.top.get().min(rows.len().saturating_sub(fit));
    if cur < top {
        top = cur;
    } else if last >= top + fit {
        top = last + 1 - fit;
    }
    rv.top.set(top);
    let mut hits = Vec::new();
    let mut cursor_at = None;
    if rows.is_empty() {
        let text = "Nothing uncommitted here. Commits not merged yet can still be pushed, opened as a PR or merged.";
        f.render_widget(Paragraph::new(Span::styled(trunc(text, w), Style::new().fg(t.dim))), Rect { height: 1, ..body });
    }
    let num = |n: Option<u32>| n.map(|n| format!("{n:>4}")).unwrap_or_else(|| "    ".into());
    for (k, row) in rows.iter().skip(top).take(fit).enumerate() {
        let y = body.y + k as u16;
        let rect = Rect { y, height: 1, ..body };
        match *row {
            ReviewRow::Line(i) => {
                let l = &rv.lines[i];
                let on = i == rv.cursor;
                let noted = rv.note_at(i).is_some();
                let mark = Span::styled(if noted { "●" } else if on { "›" } else { " " }, Style::new().fg(if noted { t.yellow } else { t.accent }));
                let (band, spans) = match l.kind {
                    L::File => {
                        let file = &rv.files[l.file];
                        let mut v = vec![mark, Span::styled(format!(" {}", l.text), Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD))];
                        if !file.status.is_empty() {
                            v.push(Span::styled(format!("  {}", file.status), Style::new().fg(t.cyan)));
                        }
                        v.push(Span::styled(format!("  +{}", file.added), Style::new().fg(t.green)));
                        v.push(Span::styled(format!(" −{}", file.removed), Style::new().fg(t.red)));
                        (Some(t.surface_hi), v)
                    }
                    L::Hunk => (None, vec![mark, Span::styled(format!("           {}", diff_text(&l.text)), Style::new().fg(t.magenta))]),
                    L::Meta => (None, vec![mark, Span::styled(format!("           {}", diff_text(&l.text)), Style::new().fg(t.dim).add_modifier(Modifier::ITALIC))]),
                    kind => {
                        let (sign, c, bg) = match kind {
                            L::Add => ("+", t.green, Some(mix(t.green, t.surface, 0.88))),
                            L::Del => ("-", t.red, Some(mix(t.red, t.surface, 0.88))),
                            _ => (" ", t.fg, None),
                        };
                        let gutter = format!("{} {} ", num(l.old), num(l.new));
                        let text = trunc(&diff_text(&l.text), w.saturating_sub(13));
                        (bg, vec![mark, Span::styled(gutter, Style::new().fg(t.muted)), Span::styled(format!("{sign} {text}"), Style::new().fg(c))])
                    }
                };
                let band = if on { Some(t.selection) } else { band };
                let style = band.map(|b| Style::new().bg(b)).unwrap_or_default();
                f.render_widget(Paragraph::new(TLine::from(spans)).style(style), rect);
                hits.push((rect, i));
            }
            ReviewRow::Note(i) => {
                let lead = Span::styled("            ↳ ", Style::new().fg(t.yellow));
                let room = w.saturating_sub(15);
                match &rv.mode {
                    Mode::Note(inp) if i == rv.cursor => {
                        let (spans, cur) = input_spans(inp, true, "your note for the agent · enter keeps it, esc drops it", t, room);
                        let mut line = vec![lead];
                        line.extend(spans);
                        f.render_widget(Paragraph::new(TLine::from(line)).style(Style::new().bg(t.surface_hi)), rect);
                        cursor_at = cur.map(|cx| (rect.x + 14 + cx, y));
                    }
                    _ => {
                        let body = rv.note_at(i).map(|n| n.body.as_str()).unwrap_or("");
                        let line = vec![lead, Span::styled(trunc(body, room), Style::new().fg(t.yellow))];
                        f.render_widget(Paragraph::new(TLine::from(line)), rect);
                    }
                }
                hits.push((rect, i));
            }
        }
    }

    // The foot: the review's keys, git's, then what's going on or the
    // commit message.
    let foot = Rect { y: inner.bottom().saturating_sub(3), height: 1, ..inner };
    type Keys = &'static [(&'static str, &'static str)];
    let (keys, git): (Keys, Keys) = match rv.mode {
        Mode::Browse => (
            &[("↑↓", "move"), ("[ ]", "file"), ("enter", "note"), ("x", "drop note"), ("n", "next note"), ("s", "send notes to the agent")],
            &[("C", "commit all"), ("P", "push"), ("O", "open PR"), ("M", "merge"), ("X", "clean up worktree"), ("r", "reload")],
        ),
        Mode::Note(_) => (&[("enter", "keep note"), ("esc", "drop it")], &[]),
        Mode::Commit(_) => (&[("enter", "stage everything and commit"), ("esc", "cancel")], &[]),
        Mode::Confirm(..) => (&[("enter", "choose"), ("esc", "keep")], &[]),
    };
    f.render_widget(Paragraph::new(key_help(keys, t)), foot);
    f.render_widget(Paragraph::new(key_help(git, t)), Rect { y: foot.y + 1, ..foot });
    let under = Rect { y: foot.y + 2, ..foot };
    match &rv.mode {
        Mode::Commit(inp) => {
            let label = "commit message › ";
            let (spans, cur) = input_spans(inp, true, "what this commit does", t, w.saturating_sub(label.len() + 1));
            let mut line = vec![Span::styled(label, Style::new().fg(t.accent))];
            line.extend(spans);
            f.render_widget(Paragraph::new(TLine::from(line)), under);
            cursor_at = cur.map(|cx| (under.x + label.chars().count() as u16 + cx, under.y));
        }
        _ => {
            let (text, color) = match &rv.status {
                Some((s, ok)) => (s.clone(), if rv.busy.is_some() { t.accent } else if *ok { t.green } else { t.red }),
                None => (format!("notes go to {name} as one prompt · {}", crate::app::tilde(&rv.dir)), t.muted),
            };
            f.render_widget(Paragraph::new(Span::styled(trunc(&text, w), Style::new().fg(color))), under);
        }
    }

    let mut dialog = Vec::new();
    if let Mode::Confirm(op, sel) = &rv.mode {
        let branch = p.branch.clone().unwrap_or_default();
        let (title, text) = match op {
            crate::review::Op::Push => ("Push".to_string(), format!("Push {branch} to the remote?")),
            crate::review::Op::Pr => ("Open a pull request".into(), format!("Push {branch} and open a pull request with gh?")),
            crate::review::Op::Merge => ("Merge".into(), format!("Merge {branch} into {} in {}?", p.base.clone().unwrap_or_default(), crate::app::tilde(&p.main))),
            _ => ("Clean up".into(), format!("Close {name}, remove {} and delete {branch} if it's merged?", crate::app::tilde(&p.top))),
        };
        let all = rv.buttons(op);
        let first = if matches!(op, crate::review::Op::Cleanup) { t.red } else { t.green };
        // As wide as the question or the buttons, whichever is wider, with
        // room to spare on both sides.
        let b = centered(area, (text.width().max(buttons_width(&all)) as u16 + 8).max(44), 7);
        f.render_widget(Clear, b);
        let block = modal_block(&title, t);
        let bi = block.inner(b);
        f.render_widget(block, b);
        let lines = Rows::new(bi, 0, false).fit(&[0, 2, 1, 3]);
        if let Some(row) = lines[1] {
            f.render_widget(Paragraph::new(Span::styled(text.clone(), Style::new().fg(t.fg))).alignment(Alignment::Center), row);
        }
        if let Some(row) = lines[3] {
            buttons(f, row, t, &all, *sel, first, &mut dialog);
        }
        cursor_at = None;
    }
    if let Some(at) = cursor_at {
        f.set_cursor_position(at);
    }
    app.hits.review = Some(r);
    app.hits.review_rows = hits;
    app.hits.dialog = dialog;
}

// ───────────────────────────── settings ─────────────────────────────

fn settings(f: &mut Frame, app: &mut App, area: Rect, t: &Theme) {
    let Some(Modal::Settings(s)) = &app.modal else { return };
    let mut rows = Vec::new();
    let r = match &s.picker {
        Some(p) => theme_list(f, p, area, t, &mut rows),
        None => settings_list(f, app, s, area, t, &mut rows),
    };
    app.hits.settings = Some(r);
    app.hits.settings_rows = rows;
}

/// What a setting is now, and in what color, flush right on its row.
fn setting_value(app: &App, s: &Settings, row: Row, t: &Theme) -> Vec<Span<'static>> {
    use crate::config::Tone;
    let text = |v: String, c: Color| vec![Span::styled(v, Style::new().fg(c))];
    let toggle = |on: bool| if on { text("on".into(), t.green) } else { text("off".into(), t.dim) };
    let tone = |tone: &Tone| text(crate::settings::tone_label(tone), if *tone == Tone::Off { t.dim } else { t.fg });
    let n = &app.config.notify;
    match row {
        Row::Theme => text(format!("{} ›", s.theme), t.accent),
        Row::ThemePanes => toggle(app.config.theme.panes),
        Row::Strip => {
            let (bar, words) = strip_colors(app, t);
            let name = crate::settings::paint_text(app.config.strip.color);
            vec![Span::styled(format!("{name} "), Style::new().fg(t.fg)), Span::styled(" ▲ ", Style::new().fg(words).bg(bar))]
        }
        Row::SidebarMini => text(app.sidebar_size().word().into(), t.fg),
        Row::SidebarCompact => text((if app.sidebar_compact { "compact" } else { "full" }).into(), t.fg),
        Row::NerdFont => {
            let mut v = toggle(app.config.ui.nerd_font);
            v.insert(0, kind_pill(app, t, Kind::Codex, t.surface));
            v.insert(1, Span::raw("  "));
            v
        }
        Row::NewAgent => text(crate::settings::start_as_text(app.config.new.agent).into(), t.fg),
        Row::NewWorktree => toggle(app.config.new.worktree),
        Row::Restore => text(crate::settings::restore_label(app.config.workspace.restore).into(), t.fg),
        Row::CheckUpdates => toggle(app.config.workspace.check_updates),
        Row::NotifyNeedsYou => toggle(n.needs_you),
        Row::NotifyDone => toggle(n.done),
        Row::Desktop => toggle(n.desktop),
        Row::Bell => toggle(n.bell),
        Row::SoundNeedsYou => tone(&app.config.sound.needs_you),
        Row::SoundDone => tone(&app.config.sound.done),
    }
}

/// One row of a list, `right` flush right: the selected one on a lighter
/// band, with a marker.
fn list_row(f: &mut Frame, r: Rect, selected: bool, left: Vec<Span<'static>>, right: Vec<Span<'static>>, t: &Theme) {
    let band = if selected { Style::new().bg(t.surface_hi) } else { Style::new() };
    let marker = Span::styled(if selected { " › " } else { "   " }, Style::new().fg(t.accent).add_modifier(Modifier::BOLD));
    let used = 3 + left.iter().chain(&right).map(|s| s.width()).sum::<usize>() + 1;
    let gap = Span::raw(" ".repeat((r.width as usize).saturating_sub(used)));
    let spans: Vec<Span> = std::iter::once(marker).chain(left).chain([gap]).chain(right).chain([Span::raw(" ")]).collect();
    f.render_widget(Paragraph::new(TLine::from(spans)).style(band), r);
}

/// Keys and what they do, for the foot of a panel.
fn key_help(pairs: &[(&str, &str)], t: &Theme) -> TLine<'static> {
    let mut spans = Vec::new();
    for (i, (k, what)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(k.to_string(), Style::new().fg(t.accent)));
        spans.push(Span::styled(format!(" {what}"), Style::new().fg(t.fg)));
    }
    TLine::from(spans)
}

/// The foot of a panel `r`: its keys, and a line under them.
fn panel_foot(f: &mut Frame, r: Rect, keys: TLine<'static>, note: String, t: &Theme) {
    let foot = Rect { x: r.x + 3, width: r.width.saturating_sub(6), y: r.bottom().saturating_sub(3), height: 1 };
    if r.height < 6 {
        return;
    }
    f.render_widget(Paragraph::new(keys), foot);
    let width = foot.width as usize;
    f.render_widget(Paragraph::new(Span::styled(trunc(&note, width), Style::new().fg(t.muted))), Rect { y: foot.y + 1, ..foot });
}

/// A line of the settings list: a heading, the gap before one, or a row
/// (its number in `Row::ALL`).
#[derive(Clone, Copy, PartialEq)]
enum SettingsLine {
    Gap,
    Heading(&'static str),
    Row(usize),
}

fn settings_lines() -> Vec<SettingsLine> {
    let mut lines = Vec::new();
    for (i, row) in Row::ALL.iter().enumerate() {
        if let Some(h) = row.heading() {
            if i > 0 {
                lines.push(SettingsLine::Gap);
            }
            lines.push(SettingsLine::Heading(h));
        }
        lines.push(SettingsLine::Row(i));
    }
    lines
}

/// The first of `n` lines to show in room for `fit`, keeping line `at` on
/// screen, in the middle once they don't all fit.
fn window(at: usize, n: usize, fit: usize) -> usize {
    if n <= fit { 0 } else { at.saturating_sub(fit / 2).min(n - fit) }
}

fn settings_list(f: &mut Frame, app: &App, s: &Settings, area: Rect, t: &Theme, rows: &mut Vec<(Rect, usize)>) -> Rect {
    let lines = settings_lines();
    // Borders, a line above and below the list, two lines at the foot.
    let r = centered(area, 66, lines.len() as u16 + 6);
    f.render_widget(Clear, r);
    let block = modal_block("Settings", t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let inner = Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner };
    let fit = (inner.height as usize).saturating_sub(4);
    let sel = Row::ALL.iter().position(|&r| r == s.sel).unwrap_or(0);
    let at = lines.iter().position(|&l| l == SettingsLine::Row(sel)).unwrap_or(0);
    // Up to the heading over the first one, so the list starts with it.
    let start = match window(at, lines.len(), fit) {
        1 if at < fit && matches!(lines[0], SettingsLine::Heading(_)) => 0,
        n => n,
    };
    // Notifications that never come have no way to come; a theme that's
    // not trix's own has no panes to paint.
    let quiet = !app.config.notify.needs_you && !app.config.notify.done;
    let unpainted = !app.theme_source.paints_panes();
    for (k, line) in lines.iter().skip(start).take(fit).enumerate() {
        let l = Rect { y: inner.y + 1 + k as u16, height: 1, ..inner };
        let i = match *line {
            SettingsLine::Gap => continue,
            SettingsLine::Heading(head) => {
                f.render_widget(Paragraph::new(Span::styled(format!("   {head}"), Style::new().fg(t.dim).add_modifier(Modifier::BOLD))), l);
                continue;
            }
            SettingsLine::Row(i) => i,
        };
        let row = Row::ALL[i];
        let selected = row == s.sel;
        let off = (quiet && matches!(row, Row::Desktop | Row::Bell)) || (unpainted && row == Row::ThemePanes);
        let label = Style::new().fg(if off { t.muted } else if selected { t.fg_bright } else { t.fg });
        let mut left = vec![Span::styled(row.label(), if selected { label.add_modifier(Modifier::BOLD) } else { label })];
        let key = match row {
            Row::SidebarMini => app.config.keys.label(Action::MiniSidebar),
            Row::SidebarCompact => app.config.keys.label(Action::Compact),
            _ => None,
        };
        if let Some(k) = key {
            left.push(Span::styled(format!("  {k}"), Style::new().fg(t.muted)));
        }
        let mut value = setting_value(app, s, row, t);
        for v in &mut value {
            if off {
                v.style = v.style.fg(t.muted);
            }
            if selected {
                v.style = v.style.add_modifier(Modifier::BOLD);
            }
        }
        list_row(f, l, selected, left, value, t);
        rows.push((l, i));
    }
    more_marks(f, inner, start, fit, lines.len(), t);
    let keys = key_help(&[("↑↓", "choose"), ("enter ←→", "change"), ("esc", "close")], t);
    panel_foot(f, r, keys, format!("Keys, mutes, a notify command: {}", tilde(&app.config_path)), t);
    r
}

/// A note set into the top or bottom border of dialog `r`, at its right,
/// for when what's inside doesn't all fit. Costs no line of the body.
fn border_note(f: &mut Frame, r: Rect, top: bool, note: &str, t: &Theme) {
    // Two cells clear of each corner, and a space either side of the note.
    let room = (r.width as usize).saturating_sub(6);
    if room < 3 || r.height < 2 {
        return;
    }
    let s = format!(" {} ", trunc(note, room - 2));
    let w = s.width() as u16;
    let y = if top { r.y } else { r.bottom() - 1 };
    f.render_widget(Paragraph::new(Span::styled(s, Style::new().fg(t.muted))), Rect { x: r.right() - 2 - w, y, width: w, height: 1 });
}

/// Hints as "key what" pairs that fit in `width`: when they don't all fit,
/// whole hints go, in the order `drop` gives, rather than one being cut.
fn fit_hints(pairs: &[(&str, &str)], drop: &[usize], width: usize, accent_last: bool, t: &Theme) -> TLine<'static> {
    let wide = |keep: &[bool]| -> usize {
        let shown: Vec<_> = pairs.iter().zip(keep).filter(|(_, k)| **k).map(|(p, _)| p).collect();
        shown.iter().map(|(k, w)| k.width() + 1 + w.width()).sum::<usize>() + 3 * shown.len().saturating_sub(1) + 1
    };
    let mut keep = vec![true; pairs.len()];
    for &i in drop {
        if wide(&keep) <= width {
            break;
        }
        keep[i] = false;
    }
    if wide(&keep) > width {
        return TLine::default();
    }
    let last = pairs.len() - 1;
    let mut spans = Vec::new();
    for (i, (k, what)) in pairs.iter().enumerate().filter(|(i, _)| keep[*i]) {
        if !spans.is_empty() {
            spans.push(Span::raw("   "));
        }
        let key = if accent_last && i == last { Style::new().fg(t.accent).add_modifier(Modifier::BOLD) } else { Style::new().fg(t.fg) };
        spans.push(Span::styled(k.to_string(), key));
        spans.push(Span::styled(format!(" {what}"), Style::new().fg(if accent_last && i == last { t.fg_bright } else { t.fg })));
    }
    spans.push(Span::raw(" "));
    TLine::from(spans)
}

/// The hints of a `fit_hints` line drawn right-aligned on `row` that are
/// a key a click can press: enter, tab and esc.
fn hint_hits(line: &TLine, row: Rect, hits: &mut Vec<(Rect, DialogHit)>) {
    use crossterm::event::KeyCode;
    let mut x = row.right().saturating_sub(line.width() as u16).max(row.x);
    let mut spans = line.spans.iter().peekable();
    while let Some(s) = spans.next() {
        let w = s.content.width() as u16;
        let key = match s.content.as_ref() {
            "enter" => Some(KeyCode::Enter),
            "tab" => Some(KeyCode::Tab),
            "esc" => Some(KeyCode::Esc),
            _ => None,
        };
        let Some(key) = key else {
            x += w;
            continue;
        };
        // The key and what it does, after it.
        let what = spans.next().map_or(0, |s| s.content.width() as u16);
        let width = (w + what).min(row.right().saturating_sub(x));
        hits.push((Rect { x, width, ..row }, DialogHit::Key(key)));
        x += w + what;
    }
}

/// "▲ more" and "▼ more" over and under a list that goes on.
fn more_marks(f: &mut Frame, inner: Rect, start: usize, fit: usize, n: usize, t: &Theme) {
    let more = |f: &mut Frame, y: u16, s: &'static str| {
        f.render_widget(Paragraph::new(Span::styled(s, Style::new().fg(t.muted))).alignment(Alignment::Right), Rect { y, height: 1, width: inner.width.saturating_sub(1), ..inner });
    };
    if start > 0 {
        more(f, inner.y, "▲ more");
    }
    if start + fit < n {
        more(f, inner.y + 1 + fit as u16, "▼ more");
    }
}

/// The list of themes: each with its colors, the one in use marked.
fn theme_list(f: &mut Frame, p: &Picker, area: Rect, t: &Theme, rows: &mut Vec<(Rect, usize)>) -> Rect {
    let n = p.choices.len();
    // Borders, a line above and below the list, two lines at the foot.
    let h = (n as u16).saturating_add(2 + 2 + 2);
    let r = centered(area, 60, h);
    f.render_widget(Clear, r);
    let block = modal_block("Theme", t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let inner = Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner };
    let fit = (inner.height as usize).saturating_sub(4);
    let start = window(p.sel, n, fit);
    for (k, (i, c)) in p.choices.iter().enumerate().skip(start).take(fit).enumerate() {
        let l = Rect { y: inner.y + 1 + k as u16, height: 1, ..inner };
        let selected = i == p.sel;
        let name = Style::new().fg(if selected { t.fg_bright } else { t.fg });
        let mut left = vec![Span::styled(c.name.clone(), if selected { name.add_modifier(Modifier::BOLD) } else { name })];
        if i == p.current {
            left.push(Span::styled("  in use", Style::new().fg(t.green)));
        }
        list_row(f, l, selected, left, swatch(c), t);
        rows.push((l, i));
    }
    more_marks(f, inner, start, fit, n, t);
    let keys = key_help(&[("↑↓", "try one"), ("enter", "keep it"), ("esc", "back")], t);
    panel_foot(f, r, keys, "Agents running now may need a restart to match.".into(), t);
    r
}

/// A theme's colors at a glance: its text on its background, then its
/// red, yellow, green, cyan, accent and magenta. None for the terminal's
/// own, which trix doesn't know.
fn swatch(c: &crate::theme::Choice) -> Vec<Span<'static>> {
    if c.source == ThemeSource::Builtin {
        return Vec::new();
    }
    let l = &c.look;
    let mut v = vec![Span::styled(" Aa ", Style::new().fg(l.fg).bg(l.bg))];
    v.extend([l.red, l.yellow, l.green, l.cyan, l.accent, l.magenta].map(|c| Span::styled("  ", Style::new().bg(c))));
    v
}

/// Two actions' keys as one label: `alt+j / k` when they share a prefix.
fn key_pair(a: &str, b: &str) -> String {
    match (a.rsplit_once('+'), b.rsplit_once('+')) {
        (Some((pa, _)), Some((pb, kb))) if pa == pb && !kb.is_empty() => format!("{a} / {kb}"),
        _ => format!("{a} / {b}"),
    }
}

pub(crate) fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.width() + 1 + word.width() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        if word.width() > width {
            let mut parts = wrapped(&[word.to_owned()], width);
            line = parts.pop().unwrap();
            lines.extend(parts);
        } else {
            line.push_str(word);
        }
    }
    lines.push(line);
    lines
}

type Shortcut = (String, &'static str);

fn shortcuts(app: &App) -> [Vec<Shortcut>; 2] {
    let k = |a| app.key(a);
    let left: Vec<(String, &str)> = vec![
        (String::new(), "AGENTS"),
        (k(Action::New), "new agent"),
        (k(Action::Jump), "jump to agent"),
        (key_pair(&k(Action::Next), &k(Action::Prev)), "next / previous"),
        (k(Action::Attention), "next one that needs you"),
        (k(Action::Broadcast), "broadcast a prompt"),
        (k(Action::Search), "search all scrollback"),
        (k(Action::Review), "review diff, then merge"),
        (k(Action::Clone), "clone · new worktree"),
        (k(Action::Rename), "rename · double-click"),
        (k(Action::Close), "close"),
        (k(Action::Menu), "menu · or right-click"),
        (k(Action::Select), "select · or alt+click"),
        ("enter".into(), "restart an exited agent"),
        ("wheel".into(), "scroll · click focus"),
    ];
    let right: Vec<(String, &str)> = vec![
        (String::new(), "VIEW"),
        (k(Action::Projects), "manage projects"),
        (k(Action::Missions), "plan and track missions"),
        (k(Action::Grid), "grid ⇄ focus"),
        (k(Action::Sidebar), "toggle sidebar"),
        (k(Action::MiniSidebar), "mini sidebar"),
        (k(Action::Compact), "compact sidebar cards"),
        ("shift+pgup".into(), "scroll back"),
        ("drag".into(), "select & copy"),
        ("ctrl+click".into(), "open or copy link"),
        ("shift+enter".into(), "newline to agent"),
        (k(Action::Spend), "spend · month, by model"),
        (k(Action::Settings), "settings · theme, sounds"),
        (k(Action::Detach), "detach · keeps running"),
        (k(Action::Quit), "quit · stops agents"),
    ];
    [left, right]
}

fn guide(f: &mut Frame, app: &App, area: Rect, t: &Theme, offset: &std::cell::Cell<usize>, hits: &mut Vec<(Rect, DialogHit)>) {
    use crossterm::event::KeyCode;
    let r = centered(area, 82, 24);
    f.render_widget(Clear, r);
    let block = modal_block("Workspace guide", t);
    let rows = Rows::new(block.inner(r), 2, true);
    f.render_widget(block, r);
    let width = rows.area.width as usize;
    if width < 2 || rows.body() == 0 {
        return;
    }
    let mut lines = Vec::new();
    let mut add = |text: &str, color| {
        for line in wrap_words(text, width) {
            lines.push(TLine::from(Span::styled(line, Style::new().fg(color))));
        }
    };
    add("AGENT STATES", t.accent);
    add("▶ Focus receives your typing. A check beside the number marks a selection.", t.fg);
    add("○ Idle or ready means waiting for a task. A spinner means starting or working.", t.fg);
    add("▲ Needs you means a question or approval. Read the prompt in that pane.", t.fg);
    add("✓ Done means the turn ended. • Unseen marks activity. ■ Exited means stopped.", t.fg);
    add("PERMISSIONS", t.accent);
    add("The agent controls permissions. Auto may edit files and run commands without asking. Check its mode and allowed actions before sending a task.", t.fg);
    add("Use Shift+Tab only when the agent offers it. Trix passes it through and never answers approval prompts.", t.fg);
    add("USAGE", t.accent);
    add("tok includes input, output and cache reads and writes. Context is the current conversation window. $ estimates reported usage at model prices.", t.fg);
    add("Pane totals cover one agent. The header covers the session or the monthly budget. Missing prices or usage can leave costs out.", t.fg);
    add(&format!("{} shows monthly spend by model.", app.key(Action::Spend)), t.fg);
    if cfg!(target_os = "macos") {
        add("MAC KEYBOARD", t.accent);
        add("Set Option to send Alt. In Terminal enable Use Option as Meta key. In iTerm2 set Left Option to Esc+.", t.fg);
    }
    add(&format!("TRIX v{} ACTIVE", env!("CARGO_PKG_VERSION")), t.accent);
    if let Some(target) = app.restart_for_update() {
        add(&format!("Binary changed. Target v{target}. Quit stops running agents. Finish work, quit and run {} again.", crate::session::command()), t.fg);
    } else if let Some(target) = app.available_update() {
        if app.update_launched.as_deref() == Some(target) {
            add(&format!("Installer opened for v{target}. Check its terminal for progress or errors."), t.fg);
        } else {
            add(&format!("v{target} available. Click the update badge to review installation."), t.fg);
        }
    }
    add("Updates inside a pane belong to that program. Trix updates appear in the top bar.", t.fg);
    for (key, label) in shortcuts(app).into_iter().flatten() {
        if key.is_empty() {
            add(label, t.accent);
        } else {
            add(&format!("{key}   {label}"), t.fg);
        }
    }
    let start = offset.get().min(lines.len().saturating_sub(rows.body() as usize));
    offset.set(start);
    let end = (start + rows.body() as usize).min(lines.len());
    let foot = rows.foot().unwrap();
    let note = format!("tab keys   ↑↓ scroll   {}–{end}/{}", start + 1, lines.len());
    f.render_widget(Paragraph::new(note).style(Style::new().fg(t.accent)), foot);
    hits.push((Rect { width: 8.min(foot.width), ..foot }, DialogHit::Key(KeyCode::Tab)));
    f.render_widget(Paragraph::new(lines[start..end].to_vec()), Rect { height: rows.body(), ..rows.area });
}

fn help(f: &mut Frame, app: &App, area: Rect, t: &Theme, hits: &mut Vec<(Rect, DialogHit)>) {
    let r = centered(area, 82, 20);
    f.render_widget(Clear, r);
    let block = modal_block("Keys", t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let [left, right] = shortcuts(app);
    // On a short terminal the legend goes first, then the line above the
    // keys, then the one under the headings. Keys that still don't fit are
    // left out rather than drawn past the border.
    let rows = left.len().max(right.len()) as u16;
    let legend = inner.height > rows + 2;
    let body = inner.height.saturating_sub(u16::from(legend));
    let gap = u16::from(body > rows);
    let pad = u16::from(body > rows + 1);
    // Each column's keys are as wide as its longest and a gutter, and each
    // column as wide as its longest row needs, in proportion: a narrow window
    // keeps more of each label. One that still doesn't fit ends in "…".
    let kw = |items: &[(String, &str)]| items.iter().map(|(k, _)| k.width()).max().unwrap_or(0) + 2;
    let need = |items: &[(String, &str)]| items.iter().map(|(_, d)| kw(items) + d.width()).max().unwrap_or(1).max(1) as u32;
    let (nl, nr) = (need(&left), need(&right));
    let width = inner.width.saturating_sub(3);
    let split = (u32::from(width.saturating_sub(2)) * nl / (nl + nr)) as u16;
    let cols = Layout::horizontal([Constraint::Length(split), Constraint::Fill(1)])
        .spacing(2)
        .split(Rect { x: inner.x + 2, y: inner.y + pad, width, height: body.saturating_sub(pad) });
    let mut hidden = 0;
    for (col, items) in cols.iter().zip([left, right]) {
        let kw = kw(&items);
        for (i, (k, d)) in items.iter().enumerate() {
            let y = col.y + i as u16 + if i > 0 { gap } else { 0 };
            if y >= col.bottom() {
                hidden += items.len() - i;
                break;
            }
            let line = if k.is_empty() {
                TLine::from(Span::styled(trunc(d, col.width as usize), Style::new().fg(t.dim).add_modifier(Modifier::BOLD)))
            } else {
                let room = (col.width as usize).saturating_sub(kw);
                TLine::from(vec![Span::styled(format!("{k:<kw$}"), Style::new().fg(t.accent)), Span::styled(trunc(d, room), Style::new().fg(t.fg))])
            };
            f.render_widget(Paragraph::new(line), Rect { y, height: 1, ..*col });
        }
    }
    if r.height >= 2 && r.width >= 16 {
        let label = if hidden > 0 { format!("▼ tab guide · {hidden} more") } else { "▼ tab guide · states, permissions, cost".into() };
        let text = format!(" {} ", trunc(&label, r.width as usize - 6));
        let width = text.width() as u16;
        let at = Rect { x: r.right() - width - 2, y: r.bottom() - 1, width, height: 1 };
        f.render_widget(Paragraph::new(text).style(Style::new().fg(t.accent)), at);
        hits.push((at, DialogHit::Key(crossterm::event::KeyCode::Tab)));
    }
    if legend {
        // Inset like the keys. Narrow, whole items go from the end, so none
        // is left as a bare mark.
        let items = [("⠹", t.yellow, "working"), ("▲", t.red, "needs you"), ("✓", t.green, "done"), ("○", t.fg, "idle"), ("•", t.green, "unseen")];
        let room = inner.width.saturating_sub(4) as usize;
        let wide = |n: usize| items[..n].iter().map(|(m, _, w)| m.width() + 1 + w.width()).sum::<usize>() + 3 * n.saturating_sub(1);
        let n = (0..=items.len()).rev().find(|&n| wide(n) <= room).unwrap_or(0);
        let mut spans = Vec::new();
        for (i, (mark, c, what)) in items[..n].iter().enumerate() {
            spans.push(Span::styled(format!("{mark} "), Style::new().fg(*c)));
            spans.push(Span::styled(if i + 1 < n { format!("{what}   ") } else { what.to_string() }, Style::new().fg(t.dim)));
        }
        let row = Rect { x: inner.x + 2, y: inner.bottom() - 1, width: room as u16, height: 1 };
        f.render_widget(Paragraph::new(TLine::from(spans)).alignment(Alignment::Center), row);
    }
}

/// alt+$: what each model cost in a month, this month's pace, and the
/// monthly budget. This month is the record the server keeps up to date;
/// others are loaded onto `SpendModal` once when opened or stepped to.
fn spend_panel(f: &mut Frame, app: &App, panel: &crate::app::SpendModal, area: Rect, t: &Theme) {
    let ym = panel.ym;
    let today = crate::ledger::local(crate::prices::now());
    let current = ym == today.0;
    let empty = crate::ledger::Month::default();
    let month = match &panel.month {
        Some(m) => m,
        None if app.month.0 == ym => &app.month.1,
        None => &empty,
    };
    let mut models: Vec<(String, crate::usage::Tokens, crate::cost::Cost)> = month.by_model().into_iter().map(|(m, s)| (m, crate::usage::total(&s), app.cost_of(&s))).collect();
    models.sort_by(|a, b| b.2.usd.total_cmp(&a.2.usd).then(b.1.total().cmp(&a.1.total())));
    let total = month.total();
    let cost = app.cost_of(&total);
    let budget = app.config.cost.monthly_budget.filter(|_| current);

    let rows_wanted = models.len().max(1) as u16 + 9 + 2 * u16::from(current || !panel.before.days.is_empty()) + u16::from(budget.is_some());
    let r = centered(area, 66, rows_wanted);
    f.render_widget(Clear, r);
    let block = modal_block("Spend", t);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let rows = Rows::new(inner, 2, true);
    let w = rows.area.width as usize;
    let mut lines: Vec<TLine> = Vec::new();
    let right = if current { format!("day {} of {}", today.1, ym.days()) } else { String::new() };
    let title = ym.label();
    lines.push(TLine::from(vec![
        Span::styled(title.clone(), Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(w.saturating_sub(title.width() + right.width()))),
        Span::styled(right, Style::new().fg(t.dim)),
    ]));
    lines.push(TLine::default());
    // model · tokens · cost · share: the name takes what the figures leave.
    let (tw, cw, sw) = (8, 11, 7);
    let nw = w.saturating_sub(tw + cw + sw);
    let row = |name: &str, tok: String, usd: String, share: String, st: Style| {
        TLine::from(Span::styled(format!("{:<nw$}{tok:>tw$}{usd:>cw$}{share:>sw$}", trunc(name, nw.saturating_sub(1))), st))
    };
    lines.push(row("model", "tokens".into(), "cost".into(), "share".into(), Style::new().fg(t.dim)));
    if models.is_empty() {
        lines.push(TLine::from(Span::styled("nothing spent yet", Style::new().fg(t.dim))));
    }
    for (m, tok, c) in &models {
        let usd = if c.unpriced > 0 && c.usd == 0.0 { "no price".to_string() } else { crate::cost::label(c) };
        let share = if cost.usd > 0.0 && c.usd > 0.0 { format!("{}%", (c.usd / cost.usd * 100.0).round() as u64) } else { String::new() };
        lines.push(row(m, crate::usage::tokens(tok.total()), usd, share, Style::new().fg(t.fg)));
    }
    lines.push(TLine::from(Span::styled("─".repeat(w), Style::new().fg(t.muted))));
    let total_tok = crate::usage::total(&total).total();
    lines.push(row("total", crate::usage::tokens(total_tok), crate::cost::label(&cost), String::new(), Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD)));
    lines.push(TLine::default());
    // Today, the month before and the pace: what there is of them.
    let mut facts: Vec<String> = Vec::new();
    if current {
        let day = month.days.get(&today.1).map(|s| app.cost_of(s)).unwrap_or_default();
        facts.push(format!("today {}", crate::cost::label(&day)));
    }
    if !panel.before.days.is_empty() {
        facts.push(format!("{} {}", if current { "last month" } else { "month before" }, crate::cost::label(&app.cost_of(&panel.before.total()))));
    }
    if let Some(p) = month.pace(cost.usd, ym, today) {
        facts.push(format!("on pace for ~{}", crate::cost::usd(p)));
    }
    if facts.is_empty() {
        lines.pop();
    } else {
        lines.push(TLine::from(Span::styled(trunc(&facts.join(" · "), w), Style::new().fg(t.fg))));
    }
    if let Some(b) = budget {
        let frac = if b > 0.0 { (cost.usd / b).min(1.0) } else { 1.0 };
        let label = format!("budget {}", crate::cost::usd(b));
        let pct = format!("{}%", (cost.usd / b * 100.0).round() as u64);
        let bar = w.saturating_sub(label.width() + pct.width() + 4);
        let full = (frac * bar as f64).round() as usize;
        let c = match crate::cost::level(cost.usd, Some(b), app.config.cost.warn_at) {
            0 => t.green,
            l => budget_color(t, l),
        };
        lines.push(TLine::from(vec![
            Span::styled(format!("{label}  "), Style::new().fg(t.fg)),
            Span::styled("█".repeat(full), Style::new().fg(c)),
            Span::styled("░".repeat(bar - full), Style::new().fg(t.muted)),
            Span::styled(format!("  {pct}"), Style::new().fg(c)),
        ]));
    }
    lines.push(TLine::from(Span::styled(trunc("at list prices: on a subscription, not what you're billed", w), Style::new().fg(t.muted))));
    let keep: Vec<u8> = lines.iter().enumerate().map(|(i, l)| if l.width() == 0 { 0 } else if i < 3 { 3 } else { 2 }).collect();
    for (line, at) in lines.into_iter().zip(rows.fit(&keep)) {
        if let Some(at) = at {
            f.render_widget(Paragraph::new(line), at);
        }
    }
    if let Some(at) = rows.foot() {
        let next = if current { "" } else { " · → later" };
        f.render_widget(Paragraph::new(TLine::from(Span::styled(format!("← earlier{next} · esc close"), Style::new().fg(t.dim)))).alignment(Alignment::Center), at);
    }
}

#[cfg(test)]
mod tests {
    /// A dialog, drawn over an empty workspace of this size, as lines of text.
    fn dialog(open: impl FnOnce(&mut App), w: u16, h: u16) -> Vec<String> {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        open(&mut app);
        assert!(app.modal.is_some(), "a dialog is open");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect()
    }

    fn keys(app: &mut App) {
        app.modal = Some(Modal::Help);
    }

    #[test]
    fn the_review_shows_the_diff_its_notes_and_its_steps() {
        let (_keep, _main, wt) = crate::review::tests::repo("ui");
        std::fs::write(wt.join("a.txt"), "one\nTWO\n").unwrap();
        let open = |mode: fn(&mut crate::review::Review)| {
            let wt = wt.clone();
            move |app: &mut App| {
                let mut r = crate::review::Review::open(9, &wt).unwrap();
                let add = r.lines.iter().position(|l| l.kind == crate::review::Kind::Add).unwrap();
                r.set_note(add, "keep it lower case");
                mode(&mut r);
                app.modal = Some(Modal::Review(Box::new(r)));
            }
        };
        let lines = dialog(open(|_| {}), 100, 30);
        let all = lines.join("\n");
        for want in ["Review", "trix/w → main · 0 commits ahead", "1 file +1 −1", "● 1 note", "a.txt", "@@ -1,2 +1,2 @@", "    2      - two", "●        2 + TWO", "↳ keep it lower case", "s send notes", "M merge", "X clean up"] {
            assert!(all.contains(want), "{want:?} missing:\n{all}");
        }
        // The note sits right under its line.
        let at = lines.iter().position(|l| l.contains("+ TWO")).unwrap();
        assert!(lines[at + 1].contains("↳ keep it lower case"), "{all}");
        // Writing a commit message, and asking before a merge.
        let lines = dialog(open(|r| r.mode = crate::review::Mode::Commit(TextInput::new("Shout"))), 100, 30);
        assert!(lines.iter().any(|l| l.contains("commit message › Shout")), "{lines:#?}");
        let lines = dialog(open(|r| r.mode = crate::review::Mode::Confirm(crate::review::Op::Merge, 0)), 100, 30);
        let all = lines.join("\n");
        assert!(all.contains("Merge trix/w into main in") && all.contains("merge locally"), "{all}");
        // Not pushed: there's no pull request to offer.
        assert!(!all.contains("merge the PR"), "{all}");
        // The buttons keep clear of the dialog's border.
        let row = lines.iter().find(|l| l.contains("esc  keep")).expect("the buttons");
        assert!(row.contains("esc  keep  ") && row.contains("  l  merge locally"), "{row:?}");
        // One edge on the right, the review's own: no pane border beside it.
        let lines = dialog(open(|_| {}), 100, 30);
        for l in &lines[1..29] {
            assert!(!l.contains("╮╮") && !l.contains("││") && !l.ends_with("│ │"), "a second edge: {l:?}");
        }
        let lines = dialog(open(|_| {}), 80, 8);
        assert!(lines.join("").contains("Resize to at least 40×12"));
    }

    /// The rows from a dialog's top border to its bottom one, and the rest.
    fn boxed(lines: &[String]) -> (&[String], &[String]) {
        let top = lines.iter().position(|l| l.contains('╭')).expect("a top border");
        let bottom = lines.iter().rposition(|l| l.contains('╰')).expect("a bottom border");
        (&lines[top..=bottom], &lines[bottom + 1..])
    }

    #[test]
    fn the_keys_columns_never_touch() {
        for w in [160, 100, 84, 70, 60] {
            let lines = dialog(keys, w, 40);
            let row = lines.iter().find(|l| l.contains("grid ⇄ focus")).expect("the first row of keys");
            let (left, right) = row.split_at(row.find("alt+g").expect("the right column"));
            assert!(left.ends_with("  "), "a gutter before the right column at {w} wide: {row:?}");
            assert!(right.contains("grid"), "{row:?}");
        }
        let lines = dialog(keys, 160, 40);
        let longest = lines.iter().find(|l| l.contains("next one that needs you")).unwrap();
        assert!(longest.contains("next one that needs you  "), "the longest description keeps clear of the next key: {longest:?}");
    }

    #[test]
    fn dialogs_stay_inside_their_borders_on_a_short_terminal() {
        for h in [30, 20, 16, 14, 12, 10, 8, 6] {
            type Open = fn(&mut App);
            for (open, inside) in [(keys as Open, "alt+"), (App::open_new as Open, "Agent")] {
                let lines = dialog(open, 60, h);
                let (dialog, below) = boxed(&lines);
                assert!(dialog[1..dialog.len() - 1].iter().any(|l| l.contains(inside)), "{inside} shows at {h} rows: {lines:#?}");
                // The borders are whole: nothing was written across them.
                for l in [&dialog[0], &dialog[dialog.len() - 1]] {
                    // A note on a border ("▼ more") isn't drawn across it.
                    let edge: String = l.trim().chars().take_while(|c| !"▲▼".contains(*c)).filter(|c| !"╭╮╰╯─ ✦".contains(*c)).collect();
                    assert!(edge.is_empty() || edge == "Keys" || edge == "Newagent", "a border is written over at {h} rows: {l:?}");
                }
                // And nothing of the dialog's lands under it, on the bottom bar.
                for word in ["detach", "quit ·", "Args", "restart"] {
                    assert!(!below.iter().any(|l| l.contains(word)), "{word} under the dialog at {h} rows: {lines:#?}");
                }
            }
        }
        // With room for one line each, every field is there, and the hint
        // has its own line.
        let lines = dialog(App::open_new, 60, 14);
        for field in NEW_FIELDS {
            assert_eq!(lines.iter().filter(|l| l.contains(field)).count(), 1, "{field}: {lines:#?}");
        }
        let hint = lines.iter().find(|l| l.contains("enter launch")).expect("the hint");
        assert!(!hint.contains("Worktree") && !hint.contains("Args"), "{hint:?}");
        // With room for fewer, the field being filled in is one of them.
        let last = |app: &mut App| {
            app.open_new();
            let Some(Modal::New(f)) = &mut app.modal else { panic!("no form") };
            f.field = NEW_FIELDS.len() - 1;
        };
        let lines = dialog(last, 60, 8);
        assert!(lines.iter().any(|l| l.contains("› Args")), "{lines:#?}");
        assert!(!lines.iter().any(|l| l.contains("Agent ")), "{lines:#?}");
    }

    #[test]
    fn no_dialog_line_lands_on_its_foot_or_border_however_short() {
        fn broadcast(app: &mut App) {
            app.modal = Some(Modal::Broadcast(TextInput::new(""), BroadcastTarget::All));
        }
        fn rename(app: &mut App) {
            app.modal = Some(Modal::Rename(0, TextInput::new("")));
        }
        fn quit(app: &mut App) {
            app.modal = Some(Modal::ConfirmQuit(0));
        }
        fn restore(app: &mut App) {
            app.modal = Some(Modal::Restore(0));
        }
        type Open = fn(&mut App);
        // What each dialog draws above its foot, and its foot.
        let cases = [
            (keys as Open, &["next / previous", "quit ·"][..], None),
            (App::open_new as Open, &["Agent", "Folder", "Args"][..], Some("enter launch")),
            (broadcast as Open, &["To ", "message to send", "don't take a broadcast"][..], Some("enter send")),
            (rename as Open, &["› name"][..], None),
            (quit as Open, &["still running", " keep"][..], None),
            (restore as Open, &["start fresh"][..], None),
        ];
        for h in (3..=30).rev() {
            for (open, body, foot) in cases {
                let lines = dialog(open, 80, h);
                let Some(top) = lines.iter().position(|l| l.contains('╭')) else { continue };
                let Some(bottom) = lines.iter().rposition(|l| l.contains('╰')) else { continue };
                let (dialog, below) = (&lines[top..=bottom], &lines[bottom + 1..]);
                for l in [&dialog[0], &dialog[dialog.len() - 1]] {
                    // Corner to corner: the screen behind shows either side.
                    let edge: String =
                        l.chars().skip_while(|c| !"╭╰".contains(*c)).take_while(|c| !"╮╯▲▼".contains(*c)).filter(|c| !"╭╰─ ✦".contains(*c)).collect();
                    assert!(["", "Keys", "Newagent", "Broadcast", "Rename", "Quittrix", "Pickupwhereyouleftoff?"].contains(&edge.as_str()), "a border is written over at {h} rows: {lines:#?}");
                }
                for word in body.iter().chain(foot.as_slice()) {
                    assert!(!below.iter().any(|l| l.contains(word)), "{word:?} under the dialog at {h} rows: {lines:#?}");
                }
                // The foot's line is the foot's alone.
                if let Some(l) = foot.and_then(|foot| dialog.iter().find(|l| l.contains(foot))) {
                    assert!(!body.iter().any(|w| l.contains(w)) && !l.contains('›'), "a line drawn over the foot at {h} rows: {l:?}");
                }
            }
        }
        // Tall enough, the broadcast says why nobody gets it.
        assert!(dialog(broadcast, 80, 16).iter().any(|l| l.contains("don't take a broadcast")));
    }

    #[test]
    fn a_short_dialog_gives_up_its_spacers_before_its_input_or_keys() {
        fn broadcast(app: &mut App) {
            app.modal = Some(Modal::Broadcast(TextInput::new("hello"), BroadcastTarget::All));
        }
        fn rename(app: &mut App) {
            app.modal = Some(Modal::Rename(0, TextInput::new("web")));
        }
        fn quit(app: &mut App) {
            app.modal = Some(Modal::ConfirmQuit(0));
        }
        fn restore(app: &mut App) {
            app.modal = Some(Modal::Restore(0));
        }
        type Open = fn(&mut App);
        // Whatever the height, if the dialog has a line inside its borders,
        // that line is the one you'd act on.
        for (open, must) in [(broadcast as Open, "› hello"), (rename, "web"), (quit, " y  yes"), (restore, " y  restore"), (App::open_new, "› Agent")] {
            for h in 3..=30 {
                let lines = dialog(open, 80, h);
                let Some(top) = lines.iter().position(|l| l.contains('╭')) else { continue };
                let Some(bottom) = lines.iter().rposition(|l| l.contains('╰')) else { continue };
                if bottom > top + 1 {
                    assert!(lines[top + 1..bottom].iter().any(|l| l.contains(must)), "{must:?} at {h} rows: {lines:#?}");
                }
            }
        }
        // With no line inside at all, the dialog says it's hidden, so its
        // keys do nothing.
        for (n, (open, h)) in [(broadcast as Open, 3), (quit, 3), (restore, 3), (broadcast, 2), (quit, 1), (App::open_new, 3)].into_iter().enumerate() {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
            app.pending_restore = None;
            open(&mut app);
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, h)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            assert!(app.dialog_hidden.get(), "case {n} at {h} rows");
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            assert!(!app.dialog_hidden.get(), "case {n} at 20 rows");
        }
    }

    fn opus(input: u64) -> crate::usage::Spend {
        crate::usage::Spend::from([(crate::usage::Bucket { model: "claude-opus-5-5".into(), fast: false, prompt: 0 }, crate::usage::Tokens { input, ..Default::default() })])
    }

    #[test]
    fn the_spend_panel_shows_each_model_this_month() {
        let now = crate::ledger::Ym::now();
        let sonnet = crate::usage::Spend::from([(crate::usage::Bucket { model: "claude-sonnet-5-5".into(), fast: false, prompt: 0 }, crate::usage::Tokens { output: 1_000_000, ..Default::default() })]);
        let open = |budget: Option<f64>| {
            let sonnet = sonnet.clone();
            move |app: &mut App| {
                app.config.cost.monthly_budget = budget;
                app.month = (now, crate::ledger::Month { days: [(1, opus(30_000_000)), (2, sonnet)].into() });
                app.modal = Some(Modal::Spend(crate::app::SpendModal { ym: now, month: None, before: Default::default() }));
            }
        };
        let lines = dialog(open(Some(300.0)), 90, 30);
        let text = lines.join("\n");
        assert!(text.contains(&now.label()), "{text}");
        let opus_row = lines.iter().position(|l| l.contains("claude-opus-5-5")).expect("opus");
        let sonnet_row = lines.iter().position(|l| l.contains("claude-sonnet-5-5")).expect("sonnet");
        assert!(opus_row < sonnet_row, "the costliest first: {text}");
        assert!(lines[opus_row].contains("$120") && lines[opus_row].contains("30M"), "{}", lines[opus_row]);
        assert!(text.contains("total") && text.contains("budget $300"), "{text}");
        assert!(text.contains("not what you're billed"), "{text}");
        // The top bar holds the month to its budget.
        assert!(lines[0].contains("of $300 this month"), "{}", lines[0]);
        // No budget: no budget line, and the top bar as it was.
        let lines = dialog(open(None), 90, 30);
        assert!(!lines.join("\n").contains("budget"), "{lines:#?}");
        assert!(!lines[0].contains("this month"), "{}", lines[0]);
        // A short window keeps the month and the models.
        let lines = dialog(open(Some(300.0)), 60, 12);
        assert!(lines.iter().any(|l| l.contains("claude-opus-5-5")), "{lines:#?}");
    }

    #[test]
    fn spend_panel_uses_cached_months_without_reading_disk_on_draw() {
        let now = crate::ledger::Ym::now();
        let prev = now.prev();
        let prev2 = prev.prev();
        let dir = std::env::temp_dir().join(format!("trix-spend-modal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write_month = |ym: crate::ledger::Ym, input: u64| {
            let path = dir.join(format!("{}.json", ym.key()));
            let json = serde_json::json!({ "days": { "1": crate::usage::to_list(&opus(input)) } });
            std::fs::write(path, serde_json::to_vec(&json).unwrap()).unwrap();
        };
        write_month(prev, 10_000_000);
        write_month(prev2, 5_000_000);

        let mut panel = crate::app::SpendModal::open_in(&dir, now, now);
        assert!(panel.month.is_none(), "current month reads App::month live");
        assert!(!panel.before.days.is_empty(), "previous month loaded on open");

        // Step to the previous month: reuses `before` and loads `prev2`.
        panel.step_prev(&dir, now);
        assert_eq!(panel.ym, prev);
        assert!(panel.month.as_ref().is_some_and(|m| !m.days.is_empty()));
        assert!(!panel.before.days.is_empty());

        // Delete the directory before drawing: draw must render both months from cache.
        std::fs::remove_dir_all(&dir).unwrap();
        let lines = dialog(
            move |app| {
                app.modal = Some(Modal::Spend(panel));
            },
            90,
            30,
        );
        let text = lines.join("\n");
        assert!(text.contains(&prev.label()), "{text}");
        assert!(text.contains("claude-opus-5-5"), "{text}");
        assert!(text.contains("month before $20"), "{text}");

        // Stepping forward to the current month moves `month` into `before` without hitting disk.
        let mut panel = crate::app::SpendModal {
            ym: prev,
            month: Some(crate::ledger::Month { days: [(1, opus(10_000_000))].into() }),
            before: Default::default(),
        };
        panel.step_next(&dir, now);
        assert_eq!(panel.ym, now);
        assert!(panel.month.is_none());
        assert!(!panel.before.days.is_empty());
    }

    #[test]
    fn short_dialogs_say_what_they_left_out() {
        // Keys: a label that doesn't fit ends in "…", never mid-word.
        let lines = dialog(keys, 60, 40);
        assert!(lines.iter().any(|l| l.contains('…')), "{lines:#?}");
        let row = lines.iter().find(|l| l.contains("next one th")).expect("the attention row");
        assert!(row.contains("next one that needs you") || row.contains('…'), "cut with no ellipsis: {row:?}");
        // The legend, narrow, drops whole items and keeps clear of the border.
        for w in 20..100 {
            let lines = dialog(keys, w, 40);
            let Some(l) = lines.iter().find(|l| l.contains("working")) else { continue };
            let inside = l.trim().trim_start_matches('│').trim_end_matches('│');
            assert!(inside.starts_with("  ") && inside.ends_with("  "), "the legend touches the border at {w} wide: {l:?}");
            for (mark, what) in [("⠹", "working"), ("▲", "needs you"), ("✓", "done"), ("○", "idle"), ("•", "unseen")] {
                assert_eq!(l.contains(mark), l.contains(&format!("{mark} {what}")), "half an item at {w} wide: {l:?}");
            }
        }
        // At 80 wide, every label is whole.
        let lines = dialog(keys, 80, 40);
        for label in ["next one that needs you", "settings · theme, sounds", "restart an exited agent"] {
            assert!(lines.iter().any(|l| l.contains(label)), "{label:?} cut at 80 wide: {lines:#?}");
        }
        // Every key keeps a gap before its label, the longest too.
        let row = lines.iter().find(|l| l.contains("shift+enter")).expect("shift+enter");
        assert!(row.contains("shift+enter  "), "{row:?}");
        // Keys that don't fit are counted on the border.
        let lines = dialog(keys, 80, 12);
        assert!(lines.iter().any(|l| l.contains('╰') && l.contains("tab guide") && l.contains("more")), "{lines:#?}");
        assert!(!dialog(keys, 80, 40).iter().any(|l| l.contains("more:")));
        // Broadcast: narrow, the count of who gets it stays whole.
        for w in [30, 40, 50, 60, 80] {
            let lines = dialog(|app| app.modal = Some(Modal::Broadcast(TextInput::new(""), BroadcastTarget::All)), w, 20);
            assert!(lines.iter().any(|l| l.contains("→ 0 agents")), "at {w} wide: {lines:#?}");
        }
        // New agent: fields out of sight are marked on the border.
        let lines = dialog(App::open_new, 80, 9);
        assert!(lines.iter().any(|l| l.contains('╰') && l.contains("▼ more")), "{lines:#?}");
        assert!(!dialog(App::open_new, 80, 40).iter().any(|l| l.contains("▲ more") || l.contains("▼ more")));
        // Its hints drop whole, the launch key last.
        for w in 10..80 {
            let lines = dialog(App::open_new, w, 30);
            let Some(l) = lines.iter().find(|l| l.contains("launch") || l.contains("next")) else { continue };
            for (k, what) in [("tab", "next"), ("←→", "agent"), ("space", "toggle"), ("enter", "launch")] {
                assert_eq!(l.contains(k), l.contains(&format!("{k} {what}")), "half a hint at {w} wide: {l:?}");
            }
            if l.contains("next") {
                assert!(l.contains("enter launch"), "the launch key went before the others at {w} wide: {l:?}");
            }
        }
    }

    #[test]
    fn new_agent_fields_scroll_only_to_keep_the_active_one_in_sight() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.open_new();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 9)).unwrap();
        let mut at = |app: &mut App, field: usize| {
            let Some(Modal::New(f)) = &mut app.modal else { panic!("no form") };
            f.field = field;
            term.draw(|f| draw(f, app)).unwrap();
            let buf = term.backend().buffer();
            (0..9).map(|y| (0..60).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>()
        };
        let shows = |lines: &[String], field: &str| lines.iter().any(|l| l.contains(&format!(" {field} ")));
        // Down to the last field: the window follows it.
        for i in 0..NEW_FIELDS.len() {
            at(&mut app, i);
        }
        let lines = at(&mut app, NEW_FIELDS.len() - 1);
        assert!(!shows(&lines, "Agent") && shows(&lines, "Args"), "{lines:#?}");
        // Up onto a field already in sight: nothing moves.
        let lines = at(&mut app, NEW_FIELDS.len() - 2);
        assert!(shows(&lines, "› Worktree") && shows(&lines, "Args"), "{lines:#?}");
        // Up past the top of the window: it follows again.
        let lines = at(&mut app, 0);
        assert!(shows(&lines, "› Agent") && !shows(&lines, "Args"), "{lines:#?}");
    }

    #[test]
    fn the_bottom_bar_never_ends_on_half_a_hint() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.agents.push(crate::agent::test_agent(Kind::Claude));
        for w in 1..130 {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 12)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            let bar: String = (0..w).map(|x| buf[(x, 11)].symbol().to_string()).collect();
            let last = bar.split_whitespace().last().unwrap_or_default();
            assert!(!last.contains('+'), "the bar ends on a key without its word at {w} wide: {bar:?}");
        }
        // Under a dialog the bar is a single hint: too narrow for it, no hint.
        for w in 1..20 {
            let bar = dialog(keys, w, 12).pop().unwrap();
            assert!(!bar.contains("esc") || bar.contains("esc  close"), "half a hint at {w} wide: {bar:?}");
        }
        // With a toast, the hints stop short of it, whole, with a gap.
        app.modal = None;
        for w in 20..130 {
            app.toast("sent to 1 agent", ToastKind::Good);
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 12)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            let bar: String = (0..w).map(|x| buf[(x, 11)].symbol().to_string()).collect();
            let Some(at) = bar.find('✓') else { continue };
            let before = &bar[..at];
            assert!(before.trim().is_empty() || before.ends_with("  "), "no gap before the toast at {w} wide: {bar:?}");
            let last = before.split_whitespace().last().unwrap_or_default();
            assert!(!last.contains('+'), "a key without its word before the toast at {w} wide: {bar:?}");
        }
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn esc_closes_what_has_nothing_to_cancel() {
        let bar = |m: fn() -> Modal| dialog(|app| app.modal = Some(m()), 100, 30).pop().unwrap();
        assert!(bar(|| Modal::Help).contains("esc  close"), "{:?}", bar(|| Modal::Help));
        assert!(bar(|| Modal::ConfirmQuit(0)).contains("esc  cancel"), "{:?}", bar(|| Modal::ConfirmQuit(0)));
    }

    #[test]
    fn a_broadcast_that_reaches_nobody_says_why() {
        let lines = dialog(|app| app.modal = Some(Modal::Broadcast(TextInput::new(""), BroadcastTarget::All)), 100, 30);
        assert!(lines.iter().any(|l| l.contains("→ 0 agents")), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains("don't take a broadcast")), "{lines:#?}");
    }

    #[test]
    fn wide_text_in_an_input_stays_inside_it() {
        let t = Theme::default();
        let cells = |spans: &[Span<'static>]| spans.iter().map(|s| s.content.width()).sum::<usize>();
        for (text, cursor) in [("漢".repeat(45), 45), ("漢".repeat(45), 0), ("a😀b".repeat(20), 30), ("x".repeat(80), 80)] {
            let mut inp = TextInput::new(&text);
            inp.cursor = cursor;
            let (spans, x) = input_spans(&inp, true, "", &t, 20);
            let x = x.unwrap() as usize;
            assert!(cells(&spans) <= 20, "{text:?}@{cursor}: {} cells in 20", cells(&spans));
            assert!(x < 20, "{text:?}@{cursor}: cursor at cell {x}");
        }
    }

    use super::*;

    #[test]
    fn a_menu_stays_on_screen() {
        let area = Rect::new(0, 0, 100, 20);
        // Below and right of the click when there's room, up when not.
        assert_eq!(menu_rect(Some((10, 5)), 24, 6, area), Rect::new(10, 5, 24, 6));
        assert_eq!(menu_rect(Some((10, 17)), 24, 6, area), Rect::new(10, 12, 24, 6));
        // Opened at row 45 of a taller window that has since shrunk.
        for at in [(10, 45), (500, 500), (99, 19)] {
            let r = menu_rect(Some(at), 24, 6, area);
            assert!(r.bottom() <= area.bottom() && r.right() <= area.right(), "{at:?}: {r:?}");
        }
        // Bigger than the screen: as much as fits.
        assert_eq!(menu_rect(Some((10, 45)), 24, 30, area), Rect::new(10, 0, 24, 20));
    }

    #[test]
    fn spark_width_divides_the_history() {
        assert_eq!(spark_width(10), 8);
        assert_eq!(spark_width(12), 12);
        assert_eq!(spark_width(5), 4);
        assert_eq!(spark_width(1), 1);
        assert_eq!(spark_width(0), 0);
        assert_eq!(spark_width(100), SPARK_LEN);
    }

    #[test]
    fn modals_survive_tiny_terminals() {
        let (_, mut app) = screen(false, 60);
        let id = app.agents[0].id;
        let modals = || vec![
            Modal::Broadcast(TextInput::new("hello"), BroadcastTarget::All),
            Modal::Rename(id, TextInput::new("web")),
            Modal::Help,
            Modal::Settings(Settings { sel: Row::Bell, theme: "Ristretto".into(), files: [None, None], strip: None, picker: None }),
            Modal::Settings(Settings {
                sel: Row::Theme,
                theme: "Ristretto".into(),
                files: [None, None],
                strip: None,
                picker: Some(Picker { choices: crate::theme::choices_here(std::path::Path::new("/nonexistent")).0, sel: 3, current: 0 }),
            }),
        ];
        for (w, h) in [(1, 1), (2, 2), (6, 2), (8, 3), (12, 4), (3, 18)] {
            for m in modals() {
                app.modal = Some(m);
                let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
                term.draw(|f| draw(f, &mut app)).unwrap();
            }
        }
        for a in &app.agents {
            a.shutdown();
        }
    }

    /// The whole screen, drawn into a test terminal: four agents, the second
    /// one needing you, the third with unseen finished work.
    #[test]
    fn a_theme_of_trix_own_paints_the_panes() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        let a = crate::agent::test_agent(crate::agent::Kind::Claude);
        let mut p: alacritty_terminal::vte::ansi::Processor = alacritty_terminal::vte::ansi::Processor::new();
        p.advance(&mut *a.term.lock(), b"zplain \x1b[31mzred\x1b[0m \x1b[38;2;1;2;3mzexact\x1b[0m");
        app.agents.push(a);
        let t = app.theme.clone();
        // fg and bg of the first letter of `word`, and of the pane's border left of it.
        let cells = |app: &mut App, word: &str| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 24)).unwrap();
            term.draw(|f| draw(f, app)).unwrap();
            let b = term.backend().buffer().clone();
            let (w, h) = (b.area.width, b.area.height);
            let at = (0..h).flat_map(|y| (0..w).map(move |x| (x, y)));
            let hit = |&(x, y): &(u16, u16)| word.chars().enumerate().all(|(i, c)| x + (i as u16) < w && b[(x + i as u16, y)].symbol() == c.to_string());
            let (x, y) = at.clone().find(hit).unwrap_or_else(|| panic!("{word} not on screen"));
            ((b[(x, y)].fg, b[(x, y)].bg), b[(x - 1, y)].bg)
        };

        app.theme_source = ThemeSource::Builtin;
        assert_eq!(cells(&mut app, "zplain"), ((Color::Reset, Color::Reset), Color::Reset), "no file: the terminal's colors");
        assert_eq!(cells(&mut app, "zred").0.0, Color::Red, "and its palette");
        app.theme_source = ThemeSource::Omarchy;
        assert_eq!(cells(&mut app, "zplain"), ((Color::Reset, Color::Reset), Color::Reset), "Omarchy themes the terminal already");

        app.theme_source = ThemeSource::File("/x/colors.toml".into());
        assert_eq!(cells(&mut app, "zplain"), ((t.fg, t.bg), t.bg), "default text, and the space around it");
        assert_eq!(cells(&mut app, "zred").0, (t.ansi[1], t.bg), "the theme's red");
        assert_eq!(cells(&mut app, "zexact").0.0, Color::Rgb(1, 2, 3), "an exact color stays");
        app.config.theme.panes = false;
        assert_eq!(cells(&mut app, "zplain"), ((Color::Reset, Color::Reset), Color::Reset), "[theme] panes = false: the terminal's");
        assert_eq!(cells(&mut app, "zred").0.0, Color::Red);
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn empty_screen_says_where_the_theme_is_from() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        let own = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".config/trix/colors.toml");
        for (source, note) in [
            (ThemeSource::Builtin, "tokyo night"),
            (ThemeSource::Omarchy, "following your omarchy theme"),
            (ThemeSource::File(own), "theme from ~/.config/trix/colors.toml"),
            (ThemeSource::File("/opt/themes/colors.toml".into()), "theme from /opt/themes/colors.toml"),
        ] {
            app.theme_source = source;
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            let text: Vec<String> = (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect();
            assert!(text.iter().any(|l| l.contains(note)), "{note}:\n{}", text.join("\n"));
        }
    }

    fn spend_of(model: &str, input: u64, output: u64) -> crate::usage::Spend {
        crate::usage::Spend::from([(crate::usage::Bucket { model: model.into(), fast: false, prompt: 0 }, crate::usage::Tokens { input, output, ..Default::default() })])
    }

    #[test]
    fn spend_on_the_pane_and_totals_in_the_top_bar() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        let rows = |app: &mut App, w: u16| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 24)).unwrap();
            term.draw(|f| draw(f, app)).unwrap();
            let b = term.backend().buffer().clone();
            let text: Vec<String> = (0..b.area.height).map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol().to_string()).collect()).collect();
            let bottom = text.iter().find(|l| l.contains('╰')).cloned().unwrap_or_default();
            (text[0].clone(), bottom, b)
        };
        let mut a = crate::agent::test_agent(crate::agent::Kind::Claude);
        a.set_state(State::Idle, false);
        app.agents.push(a);
        let (top, bottom, _) = rows(&mut app, 120);
        assert!(!top.contains("tok") && !bottom.contains("tok"), "nothing spent, nothing shown: {top}\n{bottom}");
        // Opus 5.5: 1M in, 100k out = $4 + $2.
        app.agents[0].spend = spend_of("claude-opus-5-5", 1_000_000, 100_000);
        let (top, bottom, _) = rows(&mut app, 120);
        assert!(bottom.contains("$6.00 · 1.1M tok · idle"), "{bottom}");
        assert!(top.contains("$6.00 · 1.1M tok"), "{top}");
        app.config.cost.budget = Some(7.0);
        app.config.cost.agent_budget = Some(5.0);
        let (top, bottom, buf) = rows(&mut app, 120);
        assert!(top.contains("$6.00 of $7.00 · 1.1M tok"), "{top}");
        let at = |row: &str, y: u16, s: &str| {
            let x = row.find(s).map(|b| row[..b].chars().count()).unwrap() as u16;
            buf[(x, y)].fg
        };
        let t = &app.theme;
        assert_eq!(at(&top, 0, "$6.00"), t.yellow, "past 80% of the budget");
        let y = (0..24).find(|&y| (0..120).any(|x| buf[(x, y)].symbol() == "╰")).unwrap();
        assert_eq!(at(&bottom, y, "$6.00"), t.red, "over the agent's own");
        // No price for the model: tokens only.
        app.agents[0].spend = spend_of("gpt-6.1-sol", 2_000, 0);
        let (top, bottom, _) = rows(&mut app, 120);
        assert!(bottom.contains(" 2k tok · idle") && !bottom.contains('$'), "{bottom}");
        assert!(top.contains("2k tok") && !top.contains("$0"), "{top}");
        let (top, _, _) = rows(&mut app, 34);
        assert!(top.contains("2k tok") && !top.contains(':'), "keep reported usage before the clock when narrow: {top}");
    }

    #[test]
    fn context_label_in_pane_only() {
        use crate::usage::Context;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.sidebar_mini = false;
        for (name, ctx) in [
            ("roomy", Some(Context { used: 309_460, window: 1_000_000, exact: false })),
            ("tight", Some(Context { used: 230_000, window: 258_400, exact: true })),
            ("plain", None),
        ] {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Claude);
            a.name = name.into();
            a.set_state(State::Idle, false);
            a.context = ctx;
            app.agents.push(a);
        }
        let mut narrow = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        narrow.draw(|f| draw(f, &mut app)).unwrap();
        let nb = narrow.backend().buffer();
        let bottom: String = (0..nb.area.height).map(|y| (0..nb.area.width).map(|x| nb[(x, y)].symbol().to_string()).collect::<String>()).find(|l| l.contains('╰')).unwrap();
        assert!(bottom.contains("context 31% · ~691k left · idle"), "fits an 80-column terminal: {bottom}");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer().clone();
        let text: Vec<String> = (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect();
        let row3 = |name: &str| {
            let card = app.hits.cards[app.agents.iter().position(|a| a.name == name).unwrap()].0;
            text[card.y as usize + 2].clone()
        };
        for n in ["roomy", "tight", "plain"] {
            assert!(!row3(n).contains('%') && !row3(n).contains('●'), "no gauge in the sidebar: {}", row3(n));
        }
        let bottom = text.iter().find(|l| l.contains('╰')).unwrap();
        assert!(bottom.contains("context 31% · ~691k left"), "estimated window: {bottom}");
        app.focus = 1;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let bottom: String = (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>())
            .find(|l| l.contains('╰'))
            .unwrap();
        assert!(bottom.contains("context 89% · 28k left"), "exact window, no ~: {bottom}");
        for a in &app.agents {
            a.shutdown();
        }
    }

    fn screen(mini: bool, width: u16) -> (String, App) {
        screen_sized(if mini { SidebarSize::Narrow } else { SidebarSize::Wide }, width)
    }

    fn screen_sized(size: SidebarSize, width: u16) -> (String, App) {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None; // never offer (or save over) the real workspace
        app.sidebar_mini = size != SidebarSize::Wide;
        app.sidebar_icons = size == SidebarSize::Icons;
        for (name, state, unseen) in [("web", State::Working, false), ("api-gateway-v2", State::Blocked, true), ("docs", State::Done, true), ("sh", State::Idle, false)] {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Claude);
            a.name = name.into();
            a.set_state(state, false);
            a.unseen = unseen;
            a.activity = "Edit src/app.rs".into();
            app.agents.push(a);
        }
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 18)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let text = (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        (text, app)
    }

    #[test]
    fn the_new_agent_form_keeps_its_width_with_more() {
        use crate::agent::Kind;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        // The kind row, from the label on, and the dialog's width.
        let mut kind_row = |app: &mut App| {
            term.draw(|f| draw(f, app)).unwrap();
            let buf = term.backend().buffer();
            let lines: Vec<String> = (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect();
            let top = lines.iter().find(|l| l.contains("New agent")).expect("the dialog");
            let width = top.chars().skip_while(|&c| c != '╭').take_while(|&c| c != '╮').count() + 1;
            let row = lines.iter().find(|l| l.contains("Agent ")).expect("the kind row");
            let row = row[row.find("Agent").unwrap() + 5..].trim().trim_end_matches('│').trim_end().to_string();
            (row, width)
        };
        app.open_new();
        assert_eq!(kind_row(&mut app), ("claude   codex   shell   custom   more ▸".into(), 72));
        let Some(Modal::New(f)) = &mut app.modal else { panic!("no form") };
        f.kind = Kind::Grok;
        f.more = true;
        assert_eq!(kind_row(&mut app).0, "‹ grok   opencode   cursor   copilot   muse   gemini  ›", "open, in place: antigravity and amp are off the row's end");
        let Some(Modal::New(f)) = &mut app.modal else { panic!("no form") };
        f.more = false;
        f.kind = Kind::Copilot;
        assert_eq!(kind_row(&mut app).0, "claude   codex   shell   custom   copilot ▸", "chosen, in more's place");

        // Too many for the row: it scrolls to the kind chosen, ‹ › saying what's off it.
        app.config.new.kinds = Kind::ALL.to_vec();
        app.config.new.agent = Some(Kind::Claude);
        app.open_new();
        let (row, width) = kind_row(&mut app);
        assert_eq!(width, 72, "no wider for more kinds");
        assert!(row.starts_with("claude ") && row.ends_with('›') && !row.contains('‹'), "{row}");
        let Some(Modal::New(f)) = &mut app.modal else { panic!("no form") };
        f.kind = Kind::Custom;
        let (row, _) = kind_row(&mut app);
        assert!(row.starts_with('‹') && row.ends_with("custom") && !row.contains("claude"), "{row}");
    }

    #[test]
    fn a_long_chip_row_scrolls_to_the_chosen_one() {
        let w = [8, 7, 7, 8, 9];
        assert_eq!(chip_window(&w, 0, 39), (0, 5), "it all fits");
        assert_eq!(chip_window(&w, 1, 20), (0, 2));
        assert_eq!(chip_window(&w, 4, 20), (3, 5), "only as far as it takes");
        assert_eq!(chip_window(&w, 2, 5), (2, 3), "wider than the room: the chosen one, cut off");
    }

    #[test]
    fn the_strip_steps_by_its_age() {
        let (bar, white) = (Color::Rgb(0xf7, 0x76, 0x8e), Color::Rgb(255, 255, 255));
        assert_eq!((strip_bg(bar, 0), strip_bg(bar, 89)), (None, None), "its lower edge only");
        for ms in [90, 179] {
            assert_eq!(strip_bg(bar, ms), Some(mix(bar, white, 0.45)), "{ms}: flashing bright");
        }
        for ms in [180, 269] {
            assert_eq!(strip_bg(bar, ms), Some(mix(bar, white, 0.2)), "{ms}: settling");
        }
        assert_eq!((strip_bg(bar, 270), strip_bg(bar, 60_000)), (Some(bar), Some(bar)), "settled");
        let step = |ms| next_strip_step(Duration::from_millis(ms)).map(|d| d.as_millis());
        assert_eq!([step(0), step(89), step(90), step(269), step(270), step(5000)], [Some(90), Some(90), Some(180), Some(270), None, None]);
    }

    #[test]
    fn the_strip_drops_over_the_title_and_moves_nothing() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        for (id, name) in [(1, "web"), (2, "api"), (3, "docs")] {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Claude);
            a.id = id;
            a.name = name.into();
            a.set_state(State::Idle, false);
            app.agents.push(a);
        }
        let t = app.theme.clone();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 24)).unwrap();
        let mut frame = |app: &mut App| {
            term.draw(|f| draw(f, app)).unwrap();
            term.backend().buffer().clone()
        };
        let row = |b: &Buffer, y: u16| (0..b.area.width).map(|x| b[(x, y)].symbol().to_string()).collect::<String>();
        frame(&mut app);
        let (size, title) = (app.pane_size, app.hits.titles[0].0);
        assert!(app.hits.strip.is_none() && app.strip.is_none());

        app.agents[1].set_state(State::Blocked, false);
        app.agents[1].activity = "approve Bash rm -rf dist".into();
        // It drops in: its lower edge first, over the title.
        let b = frame(&mut app);
        let (r, id) = app.hits.strip.expect("a strip");
        assert_eq!((id, r.y, r.x, r.right()), (2, title.y, title.x + 1, title.right() - 1), "over the title, inside its corners");
        assert_eq!(app.pane_size, size, "the pane keeps its size");
        assert!((r.x..r.right()).all(|x| b[(x, r.y)].symbol() == "▀" && b[(x, r.y)].fg == t.red), "{}", row(&b, r.y));
        assert!(app.next_frame_change().is_some_and(|n| n <= Instant::now() + Duration::from_millis(90)), "the next step is due");
        // Then the bar, flashing: the step for its age as the frame was
        // drawn, which a slow machine reaches a step later
        // (`the_strip_steps_by_its_age` has each step's color).
        let since = |ms| Instant::now().checked_sub(Duration::from_millis(ms)).unwrap();
        let shown = since(120);
        app.strip = Some((2, shown));
        let age = || shown.elapsed().as_millis() as u64;
        let before = age();
        let b = frame(&mut app);
        let (after, bg) = (age(), b[(r.x + 1, r.y)].bg);
        assert!((before..=after).any(|ms| strip_bg(t.red, ms) == Some(bg)), "{bg:?} is no step of {before}..={after} ms");
        // And settled.
        let shown = since(1000);
        app.strip = Some((2, shown));
        let b = frame(&mut app);
        let line = row(&b, r.y);
        println!("{}\n{}\n{}", row(&b, 0), line, row(&b, r.y + 1));
        assert!(line.contains("▲ api (2)  approve Bash rm -rf dist · ") && line.contains("alt+a  jump"), "{line}");
        assert_eq!((b[(r.x + 1, r.y)].bg, b[(r.x + 1, r.y)].fg), (t.red, t.bg), "the theme's red, dark text");
        // Nothing more for the strip to draw. (The waiting agent's ▲ still
        // blinks, on the app's own clock.)
        assert_eq!(next_strip_step(shown.elapsed()), None, "settled: no more steps");
        // A second agent waiting.
        app.agents[2].set_state(State::Blocked, false);
        assert!(row(&frame(&mut app), r.y).contains("+1 more"));
        // Its color is yours; the text stays readable.
        app.config.strip.color = Some(crate::config::Paint::Rgb(0x10, 0x20, 0x60));
        let b = frame(&mut app);
        assert_eq!((b[(r.x + 1, r.y)].bg, b[(r.x + 1, r.y)].fg), (Color::Rgb(0x10, 0x20, 0x60), t.fg_bright), "light text on a dark bar");
        app.config.strip.color = Some(crate::config::Paint::Theme("yellow"));
        app.config.strip.text = Some(crate::config::Paint::Rgb(0, 0, 0));
        let b = frame(&mut app);
        assert_eq!((b[(r.x + 1, r.y)].bg, b[(r.x + 1, r.y)].fg), (t.yellow, Color::Rgb(0, 0, 0)));
        // The grid has red tiles instead, and coming back drops it in again.
        app.view = View::Grid;
        frame(&mut app);
        assert!(app.hits.strip.is_none() && app.strip.is_none());
        // Looking at the agent that waits: no strip about it.
        app.view = View::Focus;
        app.agents[2].set_state(State::Idle, false);
        app.focus = 1;
        frame(&mut app);
        assert!(app.hits.strip.is_none());
    }

    #[test]
    fn an_agents_menu_floats_where_it_was_opened() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        for (id, name) in [(1, "web"), (2, "api")] {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Claude);
            a.id = id;
            a.name = name.into();
            a.set_state(State::Idle, false);
            app.agents.push(a);
        }
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        let mut frame = |app: &mut App| {
            term.draw(|f| draw(f, app)).unwrap();
            let buf = term.backend().buffer().clone();
            (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>()
        };
        frame(&mut app);
        assert!(app.hits.titles.iter().any(|(r, id)| *id == 1 && r.height == 1), "the focused pane's title is clickable");
        app.open_menu(2, Some((10, 4)));
        let rows = frame(&mut app);
        println!("{}", rows.join("\n"));
        let menu = app.hits.menu.expect("drawn");
        assert_eq!((menu.x, menu.y), (10, 4), "from the click, down and right");
        let row = |item| app.hits.menu_items.iter().find(|(_, i)| *i == item).map(|(r, _)| rows[r.y as usize].clone()).unwrap();
        assert!(rows[4].contains("api"), "titled with its agent: {}", rows[4]);
        assert!(row(MenuItem::Rename).contains("Rename") && row(MenuItem::Rename).contains("alt+r"), "{}", row(MenuItem::Rename));
        assert!(row(MenuItem::Close).contains("Close") && row(MenuItem::Close).contains("alt+w"));
        assert!(row(MenuItem::CopyPath).contains("Copy folder path"));
        assert!(!rows.iter().any(|r| r.contains("Restart")), "only for an exited agent");
        // In the corner it opens up and to the left, all of it on screen.
        app.open_menu(2, Some((99, 23)));
        frame(&mut app);
        let menu = app.hits.menu.expect("drawn");
        assert!(menu.right() <= 100 && menu.bottom() <= 24 && menu.bottom() == 24, "{menu:?}");
        // From the keyboard, with nowhere to start from: centred.
        app.open_menu(1, None);
        frame(&mut app);
        let menu = app.hits.menu.expect("drawn");
        assert!(menu.x > 30 && menu.x < 50, "{menu:?}");
        // The help lists it.
        app.modal = Some(Modal::Help);
        let help = frame(&mut app).join("\n");
        assert!(help.contains("alt+o") && help.contains("right-click") && help.contains("double-click"), "{help}");
    }

    #[test]
    fn mini_sidebar_is_one_narrow_line_per_agent() {
        let (full, app) = screen(false, 100);
        assert!(full.lines().any(|l| l.starts_with(" ▌ 2")), "the full sidebar shows the bar too:\n{full}");
        let full_w = app.hits.cards[0].0.width;
        assert!(full.contains("new agent") && full.contains("alt+n"));
        for a in &app.agents {
            a.shutdown();
        }
        let (mini, app) = screen(true, 100);
        println!("{mini}");
        let cards = &app.hits.cards;
        assert_eq!(cards.len(), 4);
        assert!(cards.iter().all(|(r, _)| r.height == 1 && r.width == SIDEBAR_MINI_W - 2));
        assert!(cards[0].0.width * 2 <= full_w + 2, "about half as wide");
        assert!(cards.windows(2).all(|w| w[1].0.y == w[0].0.y + 1), "one row each, no gaps");
        let row = |i: usize| mini.lines().nth(cards[i].0.y as usize).unwrap().to_string();
        assert!(row(0).starts_with(" ▶1"), "focused: accent bar: {}", row(0));
        assert!(row(1).starts_with(" ▌2"), "needs you: red bar: {}", row(1));
        assert!(row(3).starts_with("  4"), "nothing to say: no bar: {}", row(3));
        assert!(row(0).contains("1 ") && row(0).contains("web"));
        assert!(row(1).contains("CLA api-g… "), "long names are cut: {}", row(1));
        assert!(row(2).contains("docs •"), "unseen work keeps its dot: {}", row(2));
        assert!(!mini.contains("Edit src/app.rs") || mini.lines().all(|l| !l.starts_with("       Edit")), "no activity rows");
        assert!(mini.contains("+ new") && !mini.contains("new agent"));
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn icons_sidebar_shows_only_numbers_and_states() {
        let (icons, app) = screen_sized(SidebarSize::Icons, 100);
        println!("{icons}");
        let cards = &app.hits.cards;
        assert_eq!(cards.len(), 4);
        assert!(cards.iter().all(|(r, _)| r.height == 1 && r.width == SIDEBAR_ICONS_W - 1));
        let row = |i: usize| icons.lines().nth(cards[i].0.y as usize).unwrap().chars().take(SIDEBAR_ICONS_W as usize).collect::<String>();
        let (g, _) = glyph(&app, State::Blocked);
        assert!(row(0).starts_with(" ▶ 1 "), "focused: accent bar: {}", row(0));
        assert_eq!(row(1).trim_end(), format!(" ▌ 2 {g}"), "needs you: red bar and its glyph, no dot");
        assert!(row(2).trim_end().ends_with('•'), "unseen work keeps its dot: {}", row(2));
        assert!(row(3).starts_with("   4 "), "nothing to say: no bar: {}", row(3));
        for name in ["web", "api", "docs", "AGENTS", "new"] {
            assert!(!icons.lines().any(|l| l.chars().take(SIDEBAR_ICONS_W as usize).collect::<String>().contains(name)), "no {name} in the rail:\n{icons}");
        }
        assert!(icons.lines().any(|l| l.trim_end() == "  +" || l.starts_with("  +  ")), "the new button stays, as a +");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn icons_sidebar_numbers_every_agent() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.sidebar_mini = true;
        app.sidebar_icons = true;
        for i in 0..12 {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Shell);
            a.name = format!("a{i}");
            a.set_state(if i == 11 { State::Blocked } else { State::Idle }, false);
            app.agents.push(a);
        }
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 20)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let row = |i: usize| {
            let r = app.hits.cards[i].0;
            (0..SIDEBAR_ICONS_W).map(|x| buf[(x, r.y)].symbol().to_string()).collect::<String>()
        };
        let (idle, _) = glyph(&app, State::Idle);
        let (blocked, _) = glyph(&app, State::Blocked);
        assert_eq!(row(8).trim_end(), format!("   9 {idle}"), "single digits line up with two");
        assert_eq!(row(9).trim_end(), format!("  10 {idle}"));
        assert_eq!(row(10).trim_end(), format!("  11 {idle}"));
        assert_eq!(row(11).trim_end(), format!(" ▌12 {blocked}"), "the one that needs you can be named");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn sidebar_and_banner_show_bound_agent_numbers() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        for (name, num, blocked) in [("codex", 3, true), ("claude", 1, false), ("gemini", 2, false)] {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Shell);
            a.name = name.into();
            a.number = num;
            a.set_state(if blocked { State::Blocked } else { State::Idle }, false);
            app.agents.push(a);
        }
        // Focus claude so the attention banner shows codex with its bound number (3).
        app.focus = 1;
        app.strip = Some((app.agents[0].id, std::time::Instant::now() - std::time::Duration::from_secs(1)));
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 20)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let screen: String = (0..20).map(|y| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>()).collect::<Vec<_>>().join("\n");
        assert!(screen.contains("codex (3)"), "attention banner shows bound number:\n{screen}");
        let card_row = |i: usize| {
            let r = app.hits.cards[i].0;
            (0..r.width).map(|x| buf[(r.x + x, r.y)].symbol()).collect::<String>()
        };
        assert!(card_row(0).contains("3") && card_row(0).contains("codex"), "top card shows 3: {}", card_row(0));
        assert!(card_row(1).contains("1") && card_row(1).contains("claude"), "second card shows 1: {}", card_row(1));
        assert!(card_row(2).contains("2") && card_row(2).contains("gemini"), "third card shows 2: {}", card_row(2));
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn top_bar_drops_whole_items_when_narrow() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        for i in 0..12 {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Shell);
            a.name = format!("a{i}");
            a.set_state(if i == 11 { State::Blocked } else { State::Idle }, false);
            app.agents.push(a);
        }
        let version = concat!("v", env!("CARGO_PKG_VERSION"));
        let mut seen_needs = false;
        for w in (24..=80).rev() {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 20)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            let top: String = (0..w).map(|x| buf[(x, 0)].symbol().to_string()).collect();
            let top = top.trim_end();
            let (left, right) = top.split_at(top.rfind("  ").map(|i| i + 2).unwrap_or(0));
            if let (Some(l), Some(r)) = (top.find("you"), top.find("focus")) {
                assert!(r >= l + 3 + 3, "{w} cols, the sides run together: {top:?}");
            }
            // Every word is whole: no item is cut or drawn over another.
            for word in left.split_whitespace().chain(right.split_whitespace()) {
                assert!(["◆", "trix", version, "▲", "○", "1", "11", "needs", "you", "idle", "focus", "·"].contains(&word) || word.contains(':'), "{w} cols, cut word {word:?}: {top:?}");
            }
            assert!(top.contains("trix"), "the name stays at {w}: {top:?}");
            let needs = top.contains("1 needs you");
            if needs {
                seen_needs = true;
                if top.contains("idle") {
                    assert!(top.contains(version), "the idle count goes before the version at {w}: {top:?}");
                }
            } else {
                assert!(!top.contains("idle") && !top.contains(version) && !top.contains("focus") && !top.contains(':'), "needs you goes last, at {w}: {top:?}");
            }
            if w == 30 {
                assert!(needs, "needs you fits at 30, without the clock: {top:?}");
            }
        }
        assert!(seen_needs);
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn the_top_bar_says_needs_you_for_one_and_need_you_for_more() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        for (n, want) in [(1, "1 needs you"), (2, "2 need you")] {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Shell);
            a.name = format!("a{n}");
            a.set_state(State::Blocked, false);
            app.agents.push(a);
            let w = 100;
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 20)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            let top: String = (0..w).map(|x| buf[(x, 0)].symbol().to_string()).collect();
            assert!(top.contains(want), "{n} blocked: {top:?}");
            assert!(!top.contains("1 need you") && !top.contains("2 needs you"), "{n} blocked: {top:?}");
        }
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn alt_m_steps_wide_narrow_icons() {
        assert_eq!(SidebarSize::Wide.cycle(true), SidebarSize::Narrow);
        assert_eq!(SidebarSize::Narrow.cycle(true), SidebarSize::Icons);
        assert_eq!(SidebarSize::Icons.cycle(true), SidebarSize::Wide);
        assert_eq!(SidebarSize::Wide.cycle(false), SidebarSize::Icons);
    }

    #[test]
    fn the_sidebar_steps_down_before_it_hides() {
        use SidebarSize::*;
        // Focus view: wide while it leaves 60 columns, then narrow, then
        // the icons rail while that leaves 60.
        assert_eq!(sidebar_fit(Wide, 96, false), Some(Wide));
        assert_eq!(sidebar_fit(Wide, 95, false), Some(Narrow));
        assert_eq!(sidebar_fit(Wide, 80, false), Some(Narrow), "80x24: the agent keeps 62 columns");
        assert_eq!(sidebar_fit(Wide, 78, false), Some(Narrow));
        assert_eq!(sidebar_fit(Wide, 77, false), Some(Icons));
        assert_eq!(sidebar_fit(Wide, 67, false), Some(Icons));
        // Below that, the wide sidebar's own floor: it hid under 70, so
        // the rail goes too rather than squeeze the agent.
        assert_eq!(sidebar_fit(Wide, 66, false), None);
        assert_eq!(sidebar_fit(Wide, 41, false), None);
        // Never wider than the chosen size, however wide the window.
        assert_eq!(sidebar_fit(Narrow, 300, false), Some(Narrow));
        assert_eq!(sidebar_fit(Narrow, 77, false), Some(Icons));
        // The narrow one's floor is 52, and the rail holds to it.
        assert_eq!(sidebar_fit(Narrow, 52, false), Some(Icons));
        assert_eq!(sidebar_fit(Narrow, 51, false), None);
        assert_eq!(sidebar_fit(Icons, 300, false), Some(Icons));
        assert_eq!(sidebar_fit(Icons, 41, false), Some(Icons));
        assert_eq!(sidebar_fit(Icons, 40, false), None);
        // Shrinking the window never brings a bigger sidebar back.
        for pref in [Wide, Narrow, Icons] {
            let mut last = sidebar_fit(pref, 200, false).map(sidebar_w);
            for w in (20..200).rev() {
                let now = sidebar_fit(pref, w, false).map(sidebar_w);
                assert!(now.unwrap_or(0) <= last.unwrap_or(0), "{pref:?} grew at {w}");
                last = now;
            }
        }
        // Grid: the chosen size or nothing, as two tiles need the room.
        let tiles = 2 * GRID_TILE_MIN + 2;
        assert_eq!(sidebar_fit(Wide, SIDEBAR_W + tiles, true), Some(Wide));
        assert_eq!(sidebar_fit(Wide, SIDEBAR_W + tiles - 1, true), None);
        assert_eq!(sidebar_fit(Narrow, SIDEBAR_MINI_W + tiles, true), Some(Narrow));
        assert_eq!(sidebar_fit(Narrow, SIDEBAR_MINI_W + tiles - 1, true), None);
    }

    #[test]
    fn a_narrow_window_draws_a_smaller_sidebar_but_keeps_the_choice() {
        // Wide chosen, 80 columns: drawn (and clicked) as the narrow one.
        let (text, app) = screen(false, 80);
        assert_eq!(app.sidebar_size(), SidebarSize::Wide, "the choice is untouched");
        let cards = &app.hits.cards;
        assert_eq!(cards.len(), 4);
        assert!(cards.iter().all(|(r, _)| r.height == 1 && r.width == SIDEBAR_MINI_W - 2), "narrow cards:\n{text}");
        assert!(!text.contains("new agent"), "the narrow footer:\n{text}");
        for a in &app.agents {
            a.shutdown();
        }
        // Narrower still: the icons rail, its cards and hits as wide as it.
        let (text, app) = screen(false, 70);
        assert!(app.hits.cards.iter().all(|(r, _)| r.width == SIDEBAR_ICONS_W - 1), "icon cards:\n{text}");
        assert!(!text.lines().any(|l| l.chars().take(SIDEBAR_ICONS_W as usize).collect::<String>().contains("web")), "no names:\n{text}");
        for a in &app.agents {
            a.shutdown();
        }
        // Wide enough again: the chosen size is back.
        let (_, app) = screen(false, 100);
        assert!(app.hits.cards.iter().all(|(r, _)| r.width > SIDEBAR_MINI_W), "wide again");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn the_sidebar_window_follows_the_focus() {
        // Everything fits: no scrolling, wherever it was.
        assert_eq!(sidebar_window(5, Some(3), 4, 10), 0);
        // Focus in view: the list stays put.
        assert_eq!(sidebar_window(2, Some(4), 20, 5), 2);
        // Focus below or above: just enough to show it.
        assert_eq!(sidebar_window(2, Some(9), 20, 5), 5);
        assert_eq!(sidebar_window(6, Some(1), 20, 5), 1);
        // Agents closed since: never past the end.
        assert_eq!(sidebar_window(18, Some(7), 8, 5), 3);
        assert_eq!(sidebar_window(3, Some(0), 20, 0), 0, "no room at all");
        // The focus elsewhere (on a pinned card): the list stays put.
        assert_eq!(sidebar_window(9, None, 20, 5), 9);
        assert_eq!(sidebar_window(18, None, 8, 5), 3);
    }

    #[test]
    fn pinned_cards_hold_still_while_the_rest_scroll() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.sidebar_mini = false;
        app.sidebar_compact = false;
        let n = 40;
        for k in 0..n {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Claude);
            a.id = k + 1;
            a.name = format!("agent-{}", k + 1);
            a.pinned = k < 2;
            a.set_state(State::Idle, false);
            app.agents.push(a);
        }
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        let mut frame = |app: &mut App| {
            term.draw(|f| draw(f, app)).unwrap();
            let buf = term.backend().buffer().clone();
            (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>()
        };
        let ids = |app: &App| app.hits.cards.iter().map(|(_, id)| *id).collect::<Vec<u32>>();
        for compact in [false, true] {
            app.sidebar_compact = compact;
            app.focus = 0;
            app.sidebar_scroll = 0;
            frame(&mut app);
            let pins: Vec<Rect> = app.hits.cards[..2].iter().map(|(r, _)| *r).collect();
            assert_eq!(ids(&app)[..3], [1, 2, 3], "compact: {compact}");
            // The last agent: the rest scroll to it, the pinned ones stay.
            app.focus = n as usize - 1;
            let lines = frame(&mut app);
            let shown = ids(&app);
            assert_eq!((shown[0], shown[1], *shown.last().unwrap()), (1, 2, n), "compact: {compact}: {shown:?}");
            assert_eq!(app.hits.cards[..2].iter().map(|(r, _)| *r).collect::<Vec<_>>(), pins, "in the same place");
            // Right under them, what's scrolled out of view between.
            let hidden = n as usize - shown.len();
            let row = &lines[pins[1].bottom() as usize];
            assert!(row.contains(&format!("↑ {hidden} more")), "compact: {compact}:\n{}", lines.join("\n"));
            assert!(app.hits.cards[2].0.y > pins[1].bottom(), "the rest start below that row");
            // A pinned agent in focus: nothing moves.
            app.focus = 1;
            frame(&mut app);
            assert_eq!(ids(&app), shown, "compact: {compact}");
            // The first one after the pins: the rest scroll back up.
            app.focus = 2;
            let lines = frame(&mut app);
            assert_eq!(ids(&app)[..3], [1, 2, 3], "compact: {compact}");
            assert!(!lines.join("\n").contains('↑'));
        }
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn the_grid_shows_four_at_most_two_to_a_row() {
        let area = Rect::new(0, 0, 180, 46);
        let (w, h) = (90, 23);
        let shape = |n: usize, focus: usize| {
            let (tiles, page, pages) = grid_tiles(n, focus, area);
            (tiles.iter().map(|(i, r)| (*i, r.x, r.y, r.width, r.height)).collect::<Vec<_>>(), page, pages)
        };
        assert_eq!(shape(1, 0), (vec![(0, 0, 0, 180, 46)], 1, 1), "one: the whole area");
        assert_eq!(shape(2, 1), (vec![(0, 0, 0, w, 46), (1, w, 0, w, 46)], 1, 1), "two: side by side");
        assert_eq!(shape(3, 0), (vec![(0, 0, 0, w, h), (1, w, 0, w, h), (2, 0, h, 180, h)], 1, 1), "three: two up, one below");
        assert_eq!(shape(4, 3), (vec![(0, 0, 0, w, h), (1, w, 0, w, h), (2, 0, h, w, h), (3, w, h, w, h)], 1, 1), "four: 2×2");
        // More: four to a page, the page with the focused agent.
        let (tiles, page, pages) = shape(10, 5);
        assert_eq!((page, pages), (2, 3));
        assert_eq!(tiles.iter().map(|t| t.0).collect::<Vec<_>>(), [4, 5, 6, 7]);
        // The last page lays out what's left the same way: two, side by side.
        let (tiles, page, _) = shape(10, 9);
        assert_eq!((page, tiles.len()), (3, 2));
        assert_eq!((tiles[0].0, tiles[1].0, tiles[0].4), (8, 9, 46));
        assert_eq!(grid_tiles(0, 0, area).0.len(), 0);
        // Output redraws for exactly the agents on screen (see `on_grid_page`).
        for (n, focus) in [(10, 0), (10, 5), (10, 9), (3, 2), (8, 7)] {
            let shown: Vec<usize> = grid_tiles(n, focus, area).0.iter().map(|t| t.0).collect();
            assert_eq!(shown, (0..n).filter(|&i| on_grid_page(i, focus)).collect::<Vec<_>>(), "{n} agents, focus {focus}");
        }
    }

    #[test]
    fn full_cards_scroll_and_compact_ones_fit() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.sidebar_mini = false;
        app.sidebar_compact = false;
        for k in 0..12 {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Claude);
            a.id = k + 1;
            a.name = format!("agent-{}", k + 1);
            a.set_state(State::Idle, false);
            app.agents.push(a);
        }
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        let mut frame = |app: &mut App| {
            term.draw(|f| draw(f, app)).unwrap();
            let buf = term.backend().buffer().clone();
            (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>().join("\n")
        };
        let top = frame(&mut app);
        let cards = app.hits.cards.clone();
        assert!(cards.len() < 12 && cards.iter().all(|(r, _)| r.height == 3), "full cards, as many as fit: {cards:?}");
        assert_eq!(cards[0].1, 1);
        assert!(top.contains(&format!("↓ {} more · alt+c compact", 12 - cards.len())) && !top.contains("↑"), "{top}");
        // Focus the last: the list scrolls to it.
        app.focus = 11;
        let bottom = frame(&mut app);
        let ids: Vec<u32> = app.hits.cards.iter().map(|(_, id)| *id).collect();
        assert_eq!(ids.last(), Some(&12), "{bottom}");
        assert!(bottom.contains(&format!("↑ {} more", 12 - ids.len())) && !bottom.contains("↓"), "{bottom}");
        // Compact: one line each, and all twelve fit.
        app.sidebar_compact = true;
        let compact = frame(&mut app);
        assert_eq!(app.hits.cards.len(), 12, "{compact}");
        assert!(app.hits.cards.iter().all(|(r, _)| r.height == 1));
        assert!(!compact.contains(" more"));
        // The help names the key.
        app.modal = Some(Modal::Help);
        let help = frame(&mut app);
        assert!(help.contains("alt+c") && help.contains("compact sidebar cards"), "{help}");
        for a in &app.agents {
            a.shutdown();
        }
    }

    /// The grid at `width` x `height`, four Claude agents on branch main
    /// with a diff, as text, and the app.
    /// Four agents in the grid. Each one is a real terminal, so a test
    /// makes them once and draws every size from them: a few at a time is
    /// all CI's macOS hands out (os error 6 once it runs out).
    fn grid_app() -> App {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.sidebar_mini = false;
        app.view = View::Grid;
        for name in ["claude-1", "claude-2", "codex-1", "shell-1"] {
            let mut a = crate::agent::test_agent(crate::agent::Kind::Claude);
            a.name = name.into();
            a.branch = Some("main".into());
            a.diff = Some((2, 5, 1));
            app.agents.push(a);
        }
        app
    }

    fn grid_screen(app: &mut App, width: u16, height: u16) -> String {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_grid_and_the_sidebar_show_the_selection() {
        let mut app = grid_app();
        for (k, a) in app.agents.iter_mut().enumerate() {
            a.id = k as u32 + 1;
        }
        app.selected = vec![4, 2];
        app.focus = 1;
        let screen = grid_screen(&mut app, 140, 30);
        println!("{screen}");
        let tiles: Vec<u32> = app.hits.titles.iter().map(|&(_, id)| id).collect();
        assert_eq!(tiles, [2, 4], "only the selected, in the list's order");
        assert!(screen.contains("✓ 2 selected ✕"), "the header counts them");
        assert!(screen.contains("2 of 4 · the selection"), "the grid says it's the selection");
        let checked: Vec<&str> = screen.lines().filter(|l| l.starts_with(" ▶✓") || l.starts_with(" ▌✓") || l.starts_with("  ✓")).collect();
        assert_eq!(checked.len(), 2, "a check on each selected card: {checked:?}");
        assert!(checked[0].contains("claude-2") && checked[1].contains("shell-1"));
        // The ✕ is where it's drawn.
        let x = app.hits.unselect.expect("a ✕ to click").x;
        let row = screen.lines().nth(app.hits.unselect.unwrap().y as usize).unwrap();
        assert_eq!(row.chars().nth(x as usize), Some('✕'));
        // The bottom bar says what the keys do to them.
        let bottom = screen.lines().last().unwrap();
        assert!(bottom.contains("focus") && bottom.contains("close 2"), "{bottom}");
        // A dialog to close them, and their menu, say how many.
        app.modal = Some(Modal::ConfirmCloseMany(vec![2, 4], 0));
        let screen = grid_screen(&mut app, 140, 30);
        assert!(screen.contains("Close 2 agents") && screen.contains("claude-2, shell-1"), "{screen}");
        app.open_menu(2, None);
        let screen = grid_screen(&mut app, 140, 30);
        assert!(screen.contains("2 selected") && screen.contains("Close 2 agents") && !screen.contains("Rename"), "{screen}");
        // Nothing selected: everyone, no counts.
        app.modal = None;
        app.selected.clear();
        let screen = grid_screen(&mut app, 140, 30);
        assert_eq!(app.hits.titles.len(), 4);
        assert!(!screen.contains("selected") && !screen.contains('✓'));
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn grid_titles_keep_the_name_last() {
        let mut app = grid_app();
        // Wide: everything.
        let wide = grid_screen(&mut app, 140, 40);
        for name in ["claude-1", "claude-2", "codex-1", "shell-1"] {
            assert!(wide.contains(&format!("{name} claude")), "{name} and its kind at 140:\n{wide}");
        }
        assert!(wide.contains("main +5 −1"), "branch and diff at 140:\n{wide}");
        // Narrower: the kind and the branch go, never the name.
        for (w, h) in [(80, 24), (60, 12), (50, 12)] {
            let text = grid_screen(&mut app, w, h);
            for name in ["claude-1", "claude-2", "codex-1", "shell-1"] {
                assert!(text.contains(name), "{name} at {w}x{h}:\n{text}");
            }
        }
        // Too narrow for even the name: it's cut short, not dropped.
        let tiny = grid_screen(&mut app, 30, 12);
        assert!(tiny.contains("claud…") || tiny.contains("clau…") || tiny.contains("cla…"), "cut names at 30:\n{tiny}");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn the_sidebar_steps_aside_for_a_narrow_grid() {
        let mut app = grid_app();
        // Any sidebar narrows every tile, so it steps aside, not down.
        for w in [60, 70, 80] {
            let text = grid_screen(&mut app, w, 24);
            assert!(app.hits.cards.is_empty(), "no sidebar for a 2x2 grid at {w}:\n{text}");
        }
        let compact = grid_screen(&mut app, 120, 30);
        assert!(app.hits.cards.is_empty() && compact.contains("alt+g  focus"), "{compact}");
        assert_eq!(app.hits.panes.len(), 4);
        assert!(app.hits.panes.iter().all(|(rect, _)| rect.width >= 55));
        let text = grid_screen(&mut app, 140, 40);
        assert_eq!(app.hits.cards.len(), 4, "the sidebar at 140:\n{text}");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn mini_sidebar_fits_narrower_terminals() {
        let (full, app) = screen(false, 60);
        assert!(app.hits.cards.is_empty(), "60 columns is too narrow for the full sidebar:\n{full}");
        for a in &app.agents {
            a.shutdown();
        }
        let (_, app) = screen(true, 90);
        assert!(app.hits.cards.iter().all(|(r, _)| r.width == SIDEBAR_MINI_W - 2), "the mini one fits at 90");
        for a in &app.agents {
            a.shutdown();
        }
        let (text, app) = screen(true, 60);
        assert_eq!(app.hits.cards.len(), 4, "the mini one keeps a sidebar at 60:\n{text}");
        assert!(app.hits.cards.iter().all(|(r, _)| r.width == SIDEBAR_ICONS_W - 1), "as the icons rail:\n{text}");
        for a in &app.agents {
            a.shutdown();
        }
        let (_, app) = screen(true, 40);
        assert!(app.hits.cards.is_empty(), "nothing fits at 40");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn durations() {
        let s = Duration::from_secs;
        assert_eq!(fmt_dur(s(0)), "0s");
        assert_eq!(fmt_dur(s(59)), "59s");
        assert_eq!(fmt_dur(s(60)), "1m00s");
        assert_eq!(fmt_dur(s(134)), "2m14s");
        assert_eq!(fmt_dur(s(3599)), "59m59s");
        assert_eq!(fmt_dur(s(3600)), "1h00m");
        assert_eq!(fmt_dur(s(3725)), "1h02m");
    }

    #[test]
    fn trunc_fits_the_width() {
        assert_eq!(trunc("hello", 5), "hello");
        assert_eq!(trunc("hello world", 6), "hello…");
        assert_eq!(trunc("日本語テキスト", 6), "日本…");
        for max in 1..12 {
            for s in ["hello world", "日本語テキスト", "a日b本c語"] {
                assert!(trunc(s, max).width() <= max.max(1), "{s:?} at {max}: {:?}", trunc(s, max));
            }
        }
    }

    #[test]
    fn the_settings_and_the_theme_list_on_screen() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        let text = |app: &mut App| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 32)).unwrap();
            term.draw(|f| draw(f, app)).unwrap();
            let buf = term.backend().buffer();
            (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>().join("\n")
        };
        app.config.notify.bell = false;
        app.open_settings();
        let shown = text(&mut app);
        for want in ["Settings", "LOOK", "Theme", "Your terminal's colors ›", "Sidebar  alt+m", "wide", "Check for trix updates", "With the terminal bell", "off", "When one is done", "chime", "Keys, mutes, a notify command"] {
            assert!(shown.contains(want), "{want:?} in\n{shown}");
        }
        assert_eq!(app.hits.settings_rows.len(), Row::ALL.len(), "every row on screen, each one a button");
        if let Some(Modal::Settings(s)) = &mut app.modal {
            let (choices, current) = crate::theme::choices_here(std::path::Path::new("/nonexistent"));
            s.picker = Some(Picker { choices, sel: 2, current });
        }
        let shown = text(&mut app);
        for want in ["Theme", "Your terminal's colors  in use", "› Catppuccin Latte", "Everforest", "▼ more", " Aa ", "enter keep it"] {
            assert!(shown.contains(want), "{want:?} in\n{shown}");
        }
    }

    // ───── yes/no dialogs and the rest: tab moves, clicks press ─────

    use crate::app::AppEvent;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    /// An app with two idle Claudes, `a` (1) and `b` (2), not drawn yet.
    fn clickable_app() -> App {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        for (id, name) in [(1, "a"), (2, "b")] {
            let mut a = crate::agent::test_agent(Kind::Claude);
            a.id = id;
            a.name = name.into();
            a.set_state(State::Idle, false);
            app.agents.push(a);
        }
        app
    }

    /// Draw it, as the frame would, and give back what's on screen.
    fn frame(app: &mut App) -> ratatui::buffer::Buffer {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 32)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        term.backend().buffer().clone()
    }

    /// Where `text` first shows on screen.
    fn spot(buf: &ratatui::buffer::Buffer, text: &str) -> (u16, u16) {
        let want: Vec<String> = text.chars().map(String::from).collect();
        let a = buf.area;
        for y in 0..a.height {
            for x in 0..a.width.saturating_sub(want.len() as u16 - 1) {
                if want.iter().enumerate().all(|(i, c)| buf[(x + i as u16, y)].symbol() == c) {
                    return (x, y);
                }
            }
        }
        panic!("{text:?} isn't on screen");
    }

    /// Draw, then click the middle of `text`, the way a person aims.
    fn click_on(app: &mut App, text: &str) {
        let (x, y) = spot(&frame(app), text);
        let x = x + text.chars().count() as u16 / 2;
        app.handle(AppEvent::Mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: x, row: y, modifiers: KeyModifiers::NONE }));
    }

    fn press(app: &mut App, code: KeyCode) {
        let m = if code == KeyCode::BackTab { KeyModifiers::SHIFT } else { KeyModifiers::NONE };
        frame(app);
        app.handle(AppEvent::Key(KeyEvent::new(code, m)));
    }

    /// The active button is the one drawn underlined.
    fn lit(app: &mut App, text: &str) -> bool {
        let buf = frame(app);
        let (x, y) = spot(&buf, text);
        buf[(x, y)].modifier.contains(Modifier::UNDERLINED)
    }

    #[test]
    fn tab_moves_the_close_dialogs_active_button_and_enter_presses_it() {
        let mut app = clickable_app();
        app.modal = Some(Modal::ConfirmClose(2, 0));
        assert!(lit(&mut app, "yes") && !lit(&mut app, "keep"), "yes is the one enter presses, at first");
        press(&mut app, KeyCode::Tab);
        assert!(matches!(app.modal, Some(Modal::ConfirmClose(2, 1))), "tab moved, and didn't close the dialog");
        assert!(lit(&mut app, "keep") && !lit(&mut app, "yes"), "and shows it");
        press(&mut app, KeyCode::Tab);
        assert!(matches!(app.modal, Some(Modal::ConfirmClose(2, 0))), "round at the end");
        press(&mut app, KeyCode::BackTab);
        assert!(matches!(app.modal, Some(Modal::ConfirmClose(2, 1))), "shift+tab goes back");
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Right);
        assert!(matches!(app.modal, Some(Modal::ConfirmClose(2, 1))), "the arrows move it too");
        press(&mut app, KeyCode::Enter);
        assert!(app.modal.is_none() && app.agents.len() == 2, "enter on keep keeps it");
        app.modal = Some(Modal::ConfirmClose(2, 0));
        press(&mut app, KeyCode::Enter);
        assert!(app.modal.is_none() && app.agents.len() == 1, "enter on yes closes it");
    }

    #[test]
    fn the_close_dialogs_keys_still_answer_it() {
        let mut app = clickable_app();
        for (key, closes) in [(KeyCode::Esc, false), (KeyCode::Char('n'), false), (KeyCode::Char('y'), true)] {
            // y says yes from either button.
            app.modal = Some(Modal::ConfirmClose(2, 1));
            press(&mut app, key);
            assert!(app.modal.is_none(), "{key:?} answers");
            assert_eq!(app.agents.len(), if closes { 1 } else { 2 }, "{key:?}");
        }
    }

    #[test]
    fn clicking_a_yes_no_dialogs_button_presses_it() {
        let mut app = clickable_app();
        app.modal = Some(Modal::ConfirmClose(2, 0));
        click_on(&mut app, "keep");
        assert!(app.modal.is_none() && app.agents.len() == 2, "keep keeps it");
        app.modal = Some(Modal::ConfirmClose(2, 0));
        click_on(&mut app, "Stop b and close");
        assert!(matches!(app.modal, Some(Modal::ConfirmClose(2, 0))), "a click off the buttons does nothing");
        click_on(&mut app, "yes");
        assert!(app.modal.is_none() && app.agents.len() == 1, "yes closes it");
        // Every selected one.
        app.modal = Some(Modal::ConfirmCloseMany(vec![1], 1));
        click_on(&mut app, "yes");
        assert!(app.modal.is_none() && app.agents.is_empty(), "yes closes them, whichever button was active");
        // Quit.
        app.modal = Some(Modal::ConfirmQuit(0));
        click_on(&mut app, "keep");
        assert!(app.modal.is_none() && !app.quit);
        app.modal = Some(Modal::ConfirmQuit(0));
        press(&mut app, KeyCode::Tab);
        click_on(&mut app, "yes");
        assert!(app.quit, "clicked, yes quits even with keep active");
    }

    #[test]
    fn the_restore_prompt_takes_tab_enter_and_clicks() {
        let mut app = clickable_app();
        app.modal = Some(Modal::Restore(0));
        assert!(lit(&mut app, "restore"));
        press(&mut app, KeyCode::Tab);
        assert!(lit(&mut app, "start fresh") && !lit(&mut app, "restore"));
        press(&mut app, KeyCode::Tab);
        assert!(lit(&mut app, "later"));
        press(&mut app, KeyCode::BackTab);
        press(&mut app, KeyCode::Enter);
        assert!(app.modal.is_none(), "enter pressed start fresh");
        assert_eq!(app.toast.take().map(|t| t.text).as_deref(), Some("starting fresh"));
        app.modal = Some(Modal::Restore(0));
        click_on(&mut app, "later");
        assert!(app.modal.is_none() && app.toast.take().is_none(), "later: nothing restored, nothing thrown away");
        app.modal = Some(Modal::Restore(0));
        click_on(&mut app, "start fresh");
        assert_eq!(app.toast.take().map(|t| t.text).as_deref(), Some("starting fresh"));
    }

    #[test]
    fn clicking_a_broadcast_target_picks_it_and_its_hints_press_their_keys() {
        let mut app = clickable_app();
        app.modal = Some(Modal::Broadcast(TextInput::default(), BroadcastTarget::All));
        click_on(&mut app, "idle & done only");
        assert!(matches!(app.modal, Some(Modal::Broadcast(_, BroadcastTarget::Waiting))));
        click_on(&mut app, "every agent");
        assert!(matches!(app.modal, Some(Modal::Broadcast(_, BroadcastTarget::All))));
        click_on(&mut app, "tab target");
        assert!(matches!(app.modal, Some(Modal::Broadcast(_, BroadcastTarget::Waiting))), "the tab hint is tab");
    }

    #[test]
    fn clicking_the_new_agent_form_picks_what_it_is_on() {
        let mut app = clickable_app();
        app.open_new();
        click_on(&mut app, "codex");
        let form = |app: &App| match &app.modal {
            Some(Modal::New(f)) => (f.kind, f.field, f.worktree, f.more),
            _ => panic!("the form closed"),
        };
        assert_eq!(form(&app), (Kind::Codex, 0, false, false));
        click_on(&mut app, "Name");
        assert_eq!(form(&app).1, 2, "a field's label focuses it");
        click_on(&mut app, "Worktree");
        assert_eq!((form(&app).1, form(&app).2), (4, true), "the worktree row is a switch");
        click_on(&mut app, "separate checkout");
        assert!(!form(&app).2, "and flips back");
        click_on(&mut app, "more ▸");
        let (kind, field, _, more) = form(&app);
        assert!(more && field == 0 && !app.config.new.kinds.contains(&kind), "more opens on one of its kinds: {kind:?}");
        click_on(&mut app, "tab next");
        assert_eq!(form(&app).1, 1, "the tab hint is tab");
    }

    #[test]
    fn clicking_a_search_result_jumps_to_it() {
        let mut app = clickable_app();
        let hit = |agent, text: &str| crate::search::Hit {
            agent,
            start: Point::new(Line(0), Column(0)),
            end: Point::new(Line(0), Column(3)),
            text: text.into(),
            at: 0,
            len: 4,
            from_bottom: 0,
            history: 0,
        };
        let mut s = Search { input: TextInput::new("beta"), ..Default::default() };
        s.hits = vec![hit(1, "alpha line"), hit(99, "beta line")];
        s.agents = 2;
        app.modal = Some(Modal::Search(s));
        click_on(&mut app, "beta line");
        assert!(app.modal.is_none(), "the click went there");
        assert_eq!(app.toast.take().map(|t| t.text).as_deref(), Some("that agent is gone"), "the one clicked, not the one selected");
    }

    #[test]
    fn the_folder_list_hangs_under_its_field_and_takes_clicks() {
        use crate::folders::{Folders, Why};
        use std::path::PathBuf;
        let mut app = clickable_app();
        let known = || vec![(PathBuf::from("/srv/atlas"), Why::Open), (PathBuf::from("/srv/notes"), Why::Recent), (PathBuf::from("/srv/zeta"), Why::Repo)];
        let open = |app: &mut App, field: usize| {
            app.open_new();
            let Some(Modal::New(f)) = &mut app.modal else { panic!("no form") };
            f.field = field;
            f.dir = TextInput::new("/srv");
            f.folders = Folders::new("/srv".into(), known(), "/srv");
        };
        let text = |buf: &ratatui::buffer::Buffer, y: u16| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>();
        // On another field, no list: the form as it was.
        open(&mut app, 0);
        let buf = frame(&mut app);
        assert!((0..32).all(|y| !text(&buf, y).contains("/srv/atlas")));
        // On Folder: each folder with why it's there, from the line under
        // the field, over the fields below.
        open(&mut app, 1);
        let buf = frame(&mut app);
        let (x, y) = spot(&buf, "/srv/atlas");
        assert_eq!(spot(&buf, "› Folder").1 + 1, y);
        for (dy, path, why) in [(0, "/srv/atlas", "open"), (1, "/srv/notes", "recent"), (2, "/srv/zeta", "repo")] {
            let line = text(&buf, y + dy);
            assert!(line.contains(path) && line.contains(why) && !line.contains("Name"), "{line:?}");
        }
        assert!((0..32).any(|y| text(&buf, y).contains("tab complete   ↑↓ pick   enter launch")));
        // ↓ chooses one, and enter is then for it.
        press(&mut app, KeyCode::Down);
        let buf = frame(&mut app);
        assert!((0..32).any(|y| text(&buf, y).contains("enter choose")));
        // A click on one takes it, though a field is under it.
        app.handle(AppEvent::Mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: x + 2, row: y + 1, modifiers: KeyModifiers::NONE }));
        let Some(Modal::New(f)) = &app.modal else { panic!("the form stays open") };
        assert_eq!((f.field, f.dir.text.as_str(), f.name.text.as_str()), (1, "/srv/notes", "notes"));
        // A terminal too short for the fields has no room for a list
        // either: nothing is drawn over the hint or the border.
        for h in [6, 8, 10, 12] {
            open(&mut app, 1);
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, h)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer().clone();
            let lines: Vec<String> = (0..h).map(|y| text(&buf, y)).collect();
            let bottom = lines.iter().rposition(|l| l.contains('╰')).expect("a bottom border");
            assert!(!lines[bottom].contains("/srv"), "at {h} rows: {lines:#?}");
            assert!(lines.iter().any(|l| l.contains("› Folder")), "at {h} rows: {lines:#?}");
            if let Some(hint) = lines.iter().find(|l| l.contains("enter launch")) {
                assert!(!hint.contains("/srv/"), "at {h} rows: {lines:#?}");
            }
        }
    }

    #[test]
    fn trunc_start_keeps_a_paths_end() {
        assert_eq!(trunc_start("~/a/b", 10), "~/a/b");
        assert_eq!(trunc_start("~/projects/trix", 8), "…ts/trix");
        assert_eq!(trunc_start("abc", 0), "");
    }

    #[test]
    fn plain_pane_text_keeps_marks_styled_spaces_and_selection() {
        use alacritty_terminal::index::Side;
        use alacritty_terminal::selection::{Selection, SelectionType};

        let mut app = clickable_app();
        app.theme_source = ThemeSource::File("/x/colors.toml".into());
        let mut screen = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 32)).unwrap();
        screen.draw(|f| draw(f, &mut app)).unwrap();
        let term = app.agents[0].term.clone();
        let mut p: alacritty_terminal::vte::ansi::Processor = alacritty_terminal::vte::ansi::Processor::new();
        p.advance(&mut *term.lock(), "abc e\u{301}\x1b[41m \x1b[0m".as_bytes());
        screen.draw(|f| draw(f, &mut app)).unwrap();
        let b = screen.backend().buffer();
        let (x, y) = spot(b, "abc ");
        assert_eq!(b[(x + 4, y)].symbol(), "e\u{301}");
        assert_eq!(b[(x + 5, y)].bg, app.theme.ansi[1]);

        let mut sel = Selection::new(SelectionType::Simple, Point::default(), Side::Left);
        sel.update(Point::new(Line(0), Column(3)), Side::Right);
        term.lock().selection = Some(sel);
        screen.draw(|f| draw(f, &mut app)).unwrap();
        for col in x..=x + 3 {
            assert_eq!(screen.backend().buffer()[(col, y)].bg, app.theme.selection);
        }

        term.lock().selection = None;
        p.advance(&mut *term.lock(), b"\r\x1b[2K");
        screen.draw(|f| draw(f, &mut app)).unwrap();
        for col in x..=x + 5 {
            let cell = &screen.backend().buffer()[(col, y)];
            assert_eq!((cell.symbol(), cell.fg, cell.bg), (" ", app.theme.fg, app.theme.bg));
        }
    }

    #[test]
    fn ctrl_click_previews_the_link_target_and_a_plain_click_still_selects() {
        let mut app = clickable_app();
        frame(&mut app);
        let mut p: alacritty_terminal::vte::ansi::Processor = alacritty_terminal::vte::ansi::Processor::new();
        p.advance(&mut *app.agents[0].term.lock(), b"\x1b]8;;https://example.com/docs\x07Read more\x1b]8;;\x07");
        let buf = frame(&mut app);
        let (x, y) = spot(&buf, "Read more");
        assert!(buf[(x, y)].modifier.contains(Modifier::UNDERLINED));
        let mouse = |kind, modifiers| AppEvent::Mouse(MouseEvent { kind, column: x, row: y, modifiers });
        app.handle(mouse(MouseEventKind::Down(MouseButton::Left), KeyModifiers::NONE));
        assert!(app.modal.is_none() && app.agents[0].term.lock().selection.is_some());
        app.handle(mouse(MouseEventKind::Up(MouseButton::Left), KeyModifiers::NONE));
        app.handle(mouse(MouseEventKind::Down(MouseButton::Left), KeyModifiers::CONTROL));
        assert!(matches!(&app.modal, Some(Modal::Link(url, 0)) if url == "https://example.com/docs"));
        let mut small = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 5)).unwrap();
        small.draw(|f| draw(f, &mut app)).unwrap();
        app.handle(AppEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)));
        assert!(matches!(app.modal, Some(Modal::Link(..))));
        spot(&frame(&mut app), "https://example.com/docs");
        click_on(&mut app, "c  copy");
        assert!(app.modal.is_none());
        assert_eq!(app.toast.as_ref().unwrap().text, "copied link");
    }

    #[test]
    fn jump_is_plain_text_between_clickable_keys() {
        let mut app = clickable_app();
        let buf = frame(&mut app);
        let jump = spot(&buf, "alt+1…9 to jump");
        let grid = spot(&buf, "alt+g");
        assert_eq!(buf[jump].bg, buf[(0, jump.1)].bg);
        assert_ne!(buf[jump].bg, buf[grid].bg);
        assert!(!app.hits.hints.iter().any(|(_, action)| *action == Action::Jump));
        click_on(&mut app, "alt+g");
        assert!(app.view == View::Grid);
    }

    #[test]
    fn the_bottom_bars_esc_closes_whatever_is_open() {
        let mut app = clickable_app();
        frame(&mut app);
        assert_eq!(app.hits.esc, None, "nothing open, no esc");
        type Open = fn(&mut App);
        let opens: [(&str, Open); 7] = [
            ("search", |app| app.modal = Some(Modal::Search(Search::default()))),
            ("close", |app| app.modal = Some(Modal::ConfirmClose(2, 0))),
            ("quit", |app| app.modal = Some(Modal::ConfirmQuit(0))),
            ("broadcast", |app| app.modal = Some(Modal::Broadcast(TextInput::default(), BroadcastTarget::All))),
            ("help", |app| app.modal = Some(Modal::Help)),
            ("menu", |app| app.open_menu(2, None)),
            ("settings", |app| app.open_settings()),
        ];
        for (what, open) in opens {
            open(&mut app);
            frame(&mut app);
            let r = app.hits.esc.unwrap_or_else(|| panic!("{what}: an esc to click"));
            app.handle(AppEvent::Mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: r.x + r.width / 2, row: r.y, modifiers: KeyModifiers::NONE }));
            assert!(app.modal.is_none(), "{what}: the click was esc");
            assert!(app.agents.len() == 2 && !app.quit, "{what}: esc never says yes");
        }
    }

    #[test]
    fn the_search_hints_press_their_keys() {
        let mut app = clickable_app();
        let search = || {
            let mut s = Search { input: TextInput::new("beta"), ..Default::default() };
            s.hits = vec![crate::search::Hit {
                agent: 99,
                start: Point::new(Line(0), Column(0)),
                end: Point::new(Line(0), Column(3)),
                text: "beta line".into(),
                at: 0,
                len: 4,
                from_bottom: 0,
                history: 0,
            }];
            s.agents = 1;
            Modal::Search(s)
        };
        app.modal = Some(search());
        click_on(&mut app, "select");
        assert!(matches!(app.modal, Some(Modal::Search(_))), "↑↓ isn't a key a click can press");
        click_on(&mut app, "esc close");
        assert!(app.modal.is_none() && app.toast.take().is_none(), "the esc hint closes it");
        app.modal = Some(search());
        click_on(&mut app, "enter jump");
        assert!(app.modal.is_none(), "the enter hint jumps");
        assert_eq!(app.toast.take().map(|t| t.text).as_deref(), Some("that agent is gone"), "to the selected hit");
    }

    fn buf_text(buf: &ratatui::buffer::Buffer) -> String {
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn clicking_the_update_pill_opens_confirm_modal_and_handles_actions() {
        let mut app = clickable_app();
        let plan = crate::update::Plan::for_method("9.9.9", crate::update::Method::Brew, crate::update::Os::MacOs);
        app.handle(AppEvent::Update(crate::update::Feed { latest: Some("9.9.9".into()), plan: Some(plan), error: None }));
        let shown = buf_text(&frame(&mut app));
        assert!(shown.contains("↑ v9.9.9"), "top bar shows update pill:\n{shown}");
        assert!(app.hits.update.is_some());

        // Clicking the rendered pill opens the confirmation modal with the exact command.
        click_on(&mut app, "↑ v9.9.9");
        assert!(matches!(app.modal, Some(Modal::Update(_))));
        let modal_shown = buf_text(&frame(&mut app));
        assert!(modal_shown.contains("Update trix") && modal_shown.contains("brew update && brew upgrade leofle/trix/trix"), "{modal_shown}");

        // Clicking "later" dismisses the modal without hiding the pill.
        click_on(&mut app, "later");
        assert!(app.modal.is_none() && app.update_launched.is_none() && app.skipped_update.is_none());

        // Clicking the pill again and confirming launches the update.
        click_on(&mut app, "↑ v9.9.9");
        click_on(&mut app, " y  update");
        assert!(app.modal.is_none());
        assert_eq!(app.update_launched.as_deref(), Some("9.9.9"));
        assert!(buf_text(&frame(&mut app)).contains("check installer"));
        assert!(app.toast.take().is_some_and(|t| t.text.contains("v9.9.9")));

        // Clicking "skip this version" hides the pill.
        click_on(&mut app, "↑ v9.9.9");
        click_on(&mut app, "skip this version");
        assert!(app.modal.is_none());
        assert_eq!(app.skipped_update.as_deref(), Some("9.9.9"));
        let after = buf_text(&frame(&mut app));
        assert!(!after.contains("↑ v9.9.9") && app.hits.update.is_none());
    }

    #[test]
    fn update_modal_hides_buttons_when_window_is_too_small() {
        let mut app = clickable_app();
        let plan = crate::update::Plan::for_method("9.9.9", crate::update::Method::Pacman, crate::update::Os::Linux);
        app.handle(AppEvent::Update(crate::update::Feed { latest: Some("9.9.9".into()), plan: Some(plan), error: None }));
        app.open_update();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        assert!(app.dialog_hidden.get(), "too small to show all pacman commands");
        app.handle(AppEvent::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)));
        assert!(matches!(app.modal, Some(Modal::Update(_))) && app.update_launched.is_none(), "y must not act unseen");
    }

    #[test]
    fn restart_pill_replaces_update_pill_after_binary_is_replaced() {
        let dir = std::env::temp_dir().join(format!("trix-ui-restart-pill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("trix");
        std::fs::write(&exe, b"old-trix").unwrap();

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), exe.clone(), crate::session::Out::default());
        app.pending_restore = None;
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.id = 1;
        a.name = "a".into();
        a.set_state(State::Idle, false);
        app.agents.push(a);

        let plan = crate::update::Plan::for_method("9.9.9", crate::update::Method::Brew, crate::update::Os::MacOs);
        app.handle(AppEvent::Update(crate::update::Feed { latest: Some("9.9.9".into()), plan: Some(plan), error: None }));
        assert!(buf_text(&frame(&mut app)).contains("↑ v9.9.9"));

        // Replace binary on disk (new inode, as brew/pacman upgrade does).
        let next = dir.join("trix.new");
        std::fs::write(&next, b"new-trix-9.9.9").unwrap();
        std::fs::rename(&next, &exe).unwrap();

        let shown = buf_text(&frame(&mut app));
        assert!(!shown.contains("↑ v9.9.9") && shown.contains("↻ binary changed · quit for v9.9.9"), "{shown}");
        click_on(&mut app, "↻ binary changed · quit for v9.9.9");
        assert!(matches!(app.modal, Some(Modal::ConfirmQuit(_))), "clicking restart opens quit confirm while agents live");
        let warning = buf_text(&frame(&mut app));
        assert!(warning.contains("Quit stops 1 running agent.") && warning.contains("Run `trix` again"), "{warning}");
        press(&mut app, KeyCode::Enter);
        assert!(!app.quit, "default to keeping the workspace open");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_summary_tracks_the_folder_and_worktree_choice() {
        let (_keep, main, _tree) = crate::review::tests::repo("launch-summary");
        for worktree in [false, true] {
            let text = dialog(|app| {
                app.open_new();
                let Some(Modal::New(form)) = &mut app.modal else { unreachable!() };
                form.kind = Kind::Claude;
                form.dir = TextInput::new(if worktree { main.to_str().unwrap() } else { "/srv/atlas" });
                form.worktree = worktree;
                form.name = TextInput::new("demo.lock");
            }, 120, 30).join("\n");
            for label in ["enter launch", "Auto may edit", "provider charges", "Trix installs via"] {
                assert!(text.contains(label), "{text}");
            }
            if worktree {
                assert!(text.contains("Create worktree · trix/demo ") && text.contains("separate checkout"), "{text}");
            } else {
                assert!(text.contains("Direct edits in /srv/atlas") && text.contains("same files"), "{text}");
            }
        }
    }

    #[test]
    fn guide_reaches_the_last_key_on_a_short_terminal() {
        let mut app = clickable_app();
        app.modal = Some(Modal::Help);
        click_on(&mut app, "tab guide");
        let guide = grid_screen(&mut app, 120, 30);
        for label in ["PERMISSIONS", "Shift+Tab", "cache reads", "Needs you"] {
            assert!(guide.contains(label), "{guide}");
        }
        app.handle(AppEvent::Key(KeyCode::End.into()));
        let last = grid_screen(&mut app, 44, 10);
        assert!(last.contains("quit · stops agents"), "{last}");
        press(&mut app, KeyCode::Tab);
        assert!(matches!(app.modal, Some(Modal::Help)));
        for a in &app.agents { a.shutdown(); }
    }

    #[test]
    fn project_context_distinguishes_saved_and_current_counts() {
        let mut app = clickable_app();
        app.start_dir = "/srv/current".into();
        app.modal = Some(Modal::Projects {
            items: vec![(crate::session::name().into(), Default::default(), None), ("docs".into(), "/srv/docs".into(), Some(3))],
            sel: 1,
        });
        let screen = grid_screen(&mut app, 80, 16);
        assert!(screen.contains("2 agents  /srv/current") && screen.contains("docs · 3 saved  /srv/docs"), "{screen}");
        let Some(Modal::Projects { items, sel }) = &mut app.modal else { unreachable!() };
        items.pop();
        *sel = 0;
        let screen = grid_screen(&mut app, 60, 12);
        assert!(screen.contains("Projects group agents") && screen.contains("+ New project"), "{screen}");
        for a in &app.agents { a.shutdown(); }
    }

    #[test]
    fn grid_pages_and_focus_action_remain_visible_above_small_panes() {
        let mut app = grid_app();
        app.agents.push(crate::agent::test_agent(Kind::Claude));
        for (w, h) in [(120, 30), (80, 18), (60, 12)] {
            for (focus, page) in [(0, "page 1/2"), (4, "page 2/2")] {
                app.focus = focus;
                let screen = grid_screen(&mut app, w, h);
                assert!(screen.lines().next().unwrap().contains(page), "{screen}");
                assert!(screen.lines().last().unwrap().contains("alt+g  focus"), "{screen}");
            }
        }
        for a in &app.agents { a.shutdown(); }
    }

    #[test]
    fn projects_open_from_the_keyboard_and_the_mouse() {
        let mut app = clickable_app();
        app.handle(AppEvent::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT)));
        click_on(&mut app, "+ New project");
        app.handle(AppEvent::Paste("demo".into()));
        press(&mut app, KeyCode::Tab);
        app.handle(AppEvent::Paste("~/code/demo".into()));
        let shown = buf_text(&frame(&mut app));
        assert!(shown.contains("Name    demo") && shown.contains("Folder  ~/code/demo"), "{shown}");
        press(&mut app, KeyCode::Esc);
        assert!(app.modal.is_none() && app.switch_project.is_none());
        assert_eq!(app.agents.len(), 2);
        for a in &app.agents { a.shutdown(); }
    }

    #[test]
    fn project_deletion_warns_and_resets_confirmation_when_files_change() {
        let mut app = clickable_app();
        let state = crate::worktree::state_dir();
        let registry = state.join("projects");
        std::fs::create_dir_all(&registry).unwrap();
        let link = registry.join("sample");
        std::os::unix::fs::symlink(state.join("folder"), &link).unwrap();
        app.handle(AppEvent::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT)));
        press(&mut app, KeyCode::Delete);
        assert!(matches!(app.modal, Some(Modal::Projects { sel: 0, .. })));
        press(&mut app, KeyCode::Down);
        click_on(&mut app, "d delete");
        let shown = buf_text(&frame(&mut app));
        assert!(shown.contains("All agents will stop") && shown.contains("worktrees") && shown.contains("currently kept"), "{shown}");
        press(&mut app, KeyCode::Enter);
        app.handle(AppEvent::Paste("sample".into()));
        click_on(&mut app, "[ ] Delete this folder");
        assert!(matches!(&app.modal, Some(Modal::DeleteProject { plan, input }) if plan.files && input.text.is_empty()));
        assert!(buf_text(&frame(&mut app)).contains("delete sample"));
        app.handle(AppEvent::Paste("delete sample".into()));
        let mut small = ratatui::Terminal::new(ratatui::backend::TestBackend::new(42, 10)).unwrap();
        small.draw(|f| draw(f, &mut app)).unwrap();
        app.handle(AppEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert!(matches!(app.modal, Some(Modal::DeleteProject { .. })));
        click_on(&mut app, "esc cancel");
        assert!(app.modal.is_none() && link.is_symlink());
        std::fs::remove_file(link).unwrap();
        for a in &app.agents { a.shutdown(); }
    }

    #[test]
    fn default_badges_in_cards_and_panes_need_no_private_use_characters() {
        let mut app = clickable_app();
        for (mini, compact, grid) in [(false, false, false), (false, true, true), (true, false, false)] {
            app.sidebar_mini = mini;
            app.sidebar_compact = compact;
            app.view = if grid { View::Grid } else { View::Focus };
            let buf = frame(&mut app);
            for (r, _) in app.hits.cards.iter().chain(&app.hits.titles) {
                let line = (r.x..r.right()).map(|x| buf[(x, r.y)].symbol()).collect::<String>();
                assert!(line.contains("CLA"), "{line}");
                assert!(!line.chars().any(|c| matches!(c as u32, 0xe000..=0xf8ff | 0xf0000..=0x10fffd)), "{line}");
            }
        }
        for a in &app.agents { a.shutdown(); }
    }

    #[test]
    fn idle_labels_keep_contrast_on_shipped_sidebars() {
        for (dir, _, text) in crate::theme::SHIPPED {
            let theme = crate::theme::from_toml(text);
            for bg in [theme.surface, theme.surface_hi] {
                let ratio = contrast(state_color(&theme, State::Idle), bg);
                assert!(ratio >= 4.5, "{dir} idle contrast {ratio:.2}");
            }
        }
    }

    #[test]
    fn kind_icons_are_distinct_single_cell_and_readable_in_every_theme() {
        let mut seen = std::collections::HashSet::new();
        for k in Kind::ALL {
            assert!(kind_mark(k).is_ascii() && kind_mark(k).len() == 3);
            assert!(seen.insert(kind_mark(k)), "duplicate mark for {k:?}");
            let icon = kind_icon(k);
            assert_eq!(icon.width(), 1, "{k:?} icon width");
            assert!(seen.insert(icon), "duplicate icon for {k:?}");
        }
        for (dir, _, text) in crate::theme::SHIPPED {
            let t = crate::theme::from_toml(text);
            for k in Kind::ALL {
                for base in [t.bg, t.surface, t.surface_hi] {
                    let (fg, bg) = kind_pill_colors(&t, k, base);
                    assert!(
                        contrast(fg, bg) >= 3.0,
                        "{dir} {k:?}: pill contrast {:.2} < 3.0 (fg={fg:?} bg={bg:?})",
                        contrast(fg, bg)
                    );
                }
                let bar = kind_bar_color(&t, k);
                assert_ne!(bar, t.surface, "{dir} {k:?}: calm bar should tint away from surface");
            }
            if dir == "catppuccin" {
                for k in Kind::ALL {
                    let (fg, _) = kind_pill_colors(&t, k, t.surface);
                    assert_eq!(fg, kind_color(&t, k), "catppuccin mocha {k:?} keeps exact kind_color on surface");
                }
            }
        }
    }

    #[test]
    fn nerd_font_sidebar_wide_compact_and_narrow() {
        let make = |nerd_font: bool, compact: bool, mini: bool| {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
            app.pending_restore = None;
            app.config.ui.nerd_font = nerd_font;
            app.sidebar_compact = compact;
            app.sidebar_mini = mini;
            app.theme = crate::theme::from_toml(crate::theme::SHIPPED.iter().find(|s| s.0 == "catppuccin").unwrap().2);
            let specs = [
                ("api", Kind::Codex, State::Working, true, false, "Edit src/routes.rs", Some("trix/api"), Some((2, 42, 7))),
                ("auth", Kind::Claude, State::Blocked, false, false, "approve Bash cargo test", Some("trix/auth"), Some((1, 18, 3))),
                ("docs", Kind::Gemini, State::Working, false, false, "Read README.md", Some("trix/docs"), None),
                ("ui", Kind::Cursor, State::Done, false, true, "finished", Some("trix/ui"), Some((3, 96, 40))),
                ("infra", Kind::Copilot, State::Idle, false, false, "ready", Some("main"), None),
            ];
            for (name, kind, state, pinned, unseen, act, branch, diff) in specs {
                let mut a = crate::agent::test_agent(kind);
                a.name = name.into();
                a.cwd = "/repo".into();
                a.pinned = pinned;
                a.activity = act.into();
                a.branch = branch.map(String::from);
                a.diff = diff;
                a.set_state(state, false);
                a.unseen = unseen;
                app.agents.push(a);
            }
            app.focus = 2; // docs
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 32)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer().clone();
            (app, buf)
        };
        let row_text = |buf: &Buffer, r: Rect, dy: u16| -> String {
            (r.x..r.right()).map(|x| buf[(x, r.y + dy)].symbol()).collect()
        };

        // nerd_font = false: text badges (kind word on row 3, no calm bar on idle).
        let (app_off, buf_off) = make(false, false, false);
        let auth_off = app_off.hits.cards[1].0;
        let infra_off = app_off.hits.cards[4].0;
        assert!(row_text(&buf_off, auth_off, 0).contains("CLA"));
        assert!(row_text(&buf_off, auth_off, 2).contains("claude"), "kind word kept when nerd_font = false");
        assert_eq!(buf_off[(infra_off.x, infra_off.y)].symbol(), " ", "no calm bar when nerd_font = false");
        for a in &app_off.agents { a.shutdown(); }

        // nerd_font = true, wide: 3-cell tinted pill, row-2 index & status+activity, kind word dropped, bar priority.
        let (app_on, buf_on) = make(true, false, false);
        let t = &app_on.theme;
        let api_r = app_on.hits.cards[0].0;
        let auth_r = app_on.hits.cards[1].0;
        let docs_r = app_on.hits.cards[2].0;
        let ui_r = app_on.hits.cards[3].0;
        let infra_r = app_on.hits.cards[4].0;
        // Pill on row 1 at cols 2..5 with tinted bg and kind icon in center.
        let (pill_fg, pill_bg) = kind_pill_colors(t, Kind::Claude, t.surface);
        assert_eq!(buf_on[(auth_r.x + 3, auth_r.y)].symbol(), kind_icon(Kind::Claude));
        assert_eq!(buf_on[(auth_r.x + 3, auth_r.y)].fg, pill_fg);
        for dx in 2..5 {
            assert_eq!(buf_on[(auth_r.x + dx, auth_r.y)].bg, pill_bg, "3-cell pill bg at +{dx}");
        }
        assert!(row_text(&buf_on, auth_r, 0).contains("auth"));
        // Row 2: index under pill, status glyph leading activity.
        let auth_r2 = row_text(&buf_on, auth_r, 1);
        assert_eq!(buf_on[(auth_r.x + 3, auth_r.y + 1)].symbol(), "2");
        assert!(auth_r2.contains("▲ approve Bash cargo test"), "{auth_r2:?}");
        // Row 3: no kind word, full branch and diff hit recorded.
        let auth_r3 = row_text(&buf_on, auth_r, 2);
        assert!(!auth_r3.contains("claude") && auth_r3.contains("trix/auth") && auth_r3.contains("+18"), "{auth_r3:?}");
        assert!(app_on.hits.diffs.borrow().iter().any(|(_, id)| *id == app_on.agents[1].id));
        // Left bar colors: blocked > focused > unseen > calm kind bar.
        assert_eq!(buf_on[(auth_r.x, auth_r.y)].fg, t.red, "blocked wins");
        assert_eq!(buf_on[(docs_r.x, docs_r.y)].fg, t.accent, "focused wins");
        assert_eq!(buf_on[(ui_r.x, ui_r.y)].fg, state_color(t, State::Done), "unseen done wins");
        assert_eq!(buf_on[(api_r.x, api_r.y)].fg, kind_bar_color(t, Kind::Codex), "calm working uses kind bar");
        assert_eq!(buf_on[(infra_r.x, infra_r.y)].fg, kind_bar_color(t, Kind::Copilot), "calm idle uses kind bar");
        for a in &app_on.agents { a.shutdown(); }

        // nerd_font = true, compact (1-row): index + pill + name on left, status + time on right.
        let (app_c, buf_c) = make(true, true, false);
        let auth_c = app_c.hits.cards[1].0;
        let line_c = row_text(&buf_c, auth_c, 0);
        assert!(line_c.contains(&format!("2  {}  auth", kind_icon(Kind::Claude))) || line_c.contains(kind_icon(Kind::Claude)), "{line_c:?}");
        assert_eq!(buf_c[(auth_c.x + 5, auth_c.y)].symbol(), kind_icon(Kind::Claude));
        assert!(line_c.contains('▲'), "{line_c:?}");
        for a in &app_c.agents { a.shutdown(); }

        // nerd_font = true, narrow (18-col): index + bare icon + name left, status right.
        let (app_n, buf_n) = make(true, false, true);
        let auth_n = app_n.hits.cards[1].0;
        let line_n = row_text(&buf_n, auth_n, 0);
        assert_eq!(buf_n[(auth_n.x + 3, auth_n.y)].symbol(), kind_icon(Kind::Claude));
        assert_eq!(buf_n[(auth_n.x + 3, auth_n.y)].bg, app_n.theme.surface, "no cramped pill bg in narrow mode");
        assert!(line_n.contains("auth") && line_n.trim_end().ends_with('▲'), "{line_n:?}");
        for a in &app_n.agents { a.shutdown(); }
    }

    #[test]
    fn nerd_font_pane_title_and_right_pin_hit_area() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.config.ui.nerd_font = true;
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.id = 7;
        a.name = "auth".into();
        a.cwd = "/repo".into();
        a.activity = "approve Bash cargo test".into();
        a.branch = Some("trix/auth".into());
        a.diff = Some((1, 18, 3));
        a.set_state(State::Blocked, false);
        app.agents.push(a);

        // Focus view: pill, name, status+activity on left; pin at top-right matching hits.pins.
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 12)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer().clone();
        let (pin_r, pin_id) = app.hits.pins[0];
        assert_eq!(pin_id, 7);
        let pane_r = app.hits.titles[0].0;
        assert_eq!(pin_r.x, pane_r.right() - 4, "pin moved to top-right corner");
        assert_eq!(buf[(pin_r.x, pin_r.y)].symbol(), PIN_NERD, "rendered cell at pin_rect is PIN_NERD");
        let title_row: String = (pane_r.x..pane_r.right()).map(|x| buf[(x, pane_r.y)].symbol()).collect();
        assert!(title_row.contains(&format!(" {}  auth  ▲ approve Bash cargo test", kind_icon(Kind::Claude))), "{title_row:?}");
        assert!(!title_row.contains("claude"), "kind word dropped in nerd_font mode: {title_row:?}");

        // Clicking hits.pins toggles pinned state and shows "pinned " on the right.
        app.handle(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: pin_r.x,
            row: pin_r.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.agents[0].pinned, "clicking top-right pin pins the agent");
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer().clone();
        let pinned_row: String = (pane_r.x..pane_r.right()).map(|x| buf[(x, pane_r.y)].symbol()).collect();
        assert!(pinned_row.contains(&format!("pinned {PIN_NERD}")), "{pinned_row:?}");
        assert_eq!(buf[(pin_r.x, pin_r.y)].symbol(), PIN_NERD, "pin stays at exact hit x when pinned");

        // Narrow widths (grid tile, tight split, very narrow, tiny): pill, status, and right pin survive cleanly.
        for w in [52u16, 32, 24, 18] {
            let mut narrow = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 8)).unwrap();
            app.sidebar = false;
            narrow.draw(|f| draw(f, &mut app)).unwrap();
            let b = narrow.backend().buffer();
            let (pr, _) = app.hits.pins[0];
            let tr = app.hits.titles[0].0;
            let line: String = (tr.x..tr.right()).map(|x| b[(x, tr.y)].symbol()).collect();
            assert_eq!(b[(pr.x, pr.y)].symbol(), PIN_NERD, "pin at hit rect at width {w}: {line:?}");
            assert!(line.contains(kind_icon(Kind::Claude)) && line.contains('▲'), "pill & status at width {w}: {line:?}");
        }

        // nerd_font = false: pin returns to pane.x + 3.
        app.config.ui.nerd_font = false;
        app.sidebar = true;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let (legacy_pin, _) = app.hits.pins[0];
        let legacy_pane = app.hits.titles[0].0;
        assert_eq!(legacy_pin.x, legacy_pane.x + 3, "plain Unicode pin stays on the left");
        for a in &app.agents { a.shutdown(); }
    }

    #[test]
    fn nerd_font_grid_tiles_show_pills_and_clickable_right_pins() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.config.ui.nerd_font = true;
        app.view = View::Grid;
        app.theme = crate::theme::from_toml(crate::theme::SHIPPED.iter().find(|s| s.0 == "catppuccin").unwrap().2);
        let specs = [
            (1, "auth", Kind::Claude, State::Blocked, "trix/auth", Some((1, 18, 3))),
            (2, "api", Kind::Codex, State::Working, "trix/api", Some((2, 42, 7))),
            (3, "docs", Kind::Gemini, State::Done, "trix/docs", None),
            (4, "server", Kind::Shell, State::Idle, "main", None),
        ];
        for (id, name, kind, state, branch, diff) in specs {
            let mut a = crate::agent::test_agent(kind);
            a.id = id;
            a.name = name.into();
            a.cwd = "/repo".into();
            a.branch = Some(branch.into());
            a.diff = diff;
            a.set_state(state, false);
            app.agents.push(a);
        }

        // Wide 2x2 grid (with sidebar) and narrow 2x2 grid (sidebar stepped aside).
        for (w, h) in [(140u16, 40u16), (60, 24)] {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            assert_eq!(app.hits.titles.len(), 4, "4 grid tiles at {w}x{h}");
            assert_eq!(app.hits.pins.len(), 4, "4 grid pin hits at {w}x{h}");
            for ((title_r, tid), (pin_r, pid)) in app.hits.titles.iter().zip(&app.hits.pins) {
                assert_eq!(tid, pid);
                let a = app.agents.iter().find(|a| a.id == *tid).unwrap();
                let line: String = (title_r.x..title_r.right()).map(|x| buf[(x, title_r.y)].symbol()).collect();
                // 3-cell tinted brand pill starts right after "╭─ " (tile.x + 3..6).
                let (pill_fg, pill_bg) = kind_pill_colors(&app.theme, a.kind, app.theme.bg);
                assert_eq!(buf[(title_r.x + 4, title_r.y)].symbol(), kind_icon(a.kind), "{line:?}");
                assert_eq!(buf[(title_r.x + 4, title_r.y)].fg, pill_fg);
                for dx in 3..6 {
                    assert_eq!(buf[(title_r.x + dx, title_r.y)].bg, pill_bg, "3-cell pill bg at +{dx} on {line:?}");
                }
                assert!(line.contains(&a.name), "tile keeps name at {w}x{h}: {line:?}");
                assert!(!line.contains(a.kind.label()), "kind word dropped in grid tile: {line:?}");
                assert_eq!(pin_r.x, title_r.right() - 4, "pin in top-right corner of grid tile");
                assert_eq!(buf[(pin_r.x, pin_r.y)].symbol(), PIN_NERD, "PIN_NERD at grid pin_rect: {line:?}");
            }
        }

        // Clicking an unfocused grid tile's top-right pin pins and unpins that agent.
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 40)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let (docs_pin, _) = app.hits.pins.iter().copied().find(|(_, id)| *id == 3).unwrap();
        app.handle(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: docs_pin.x,
            row: docs_pin.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.agents.iter().find(|a| a.id == 3).unwrap().pinned, "clicking grid tile pin pins docs");
        assert_eq!(app.agents[0].id, 3, "pinned agent moves to slot 0");
        term.draw(|f| draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let (docs_pin_after, _) = app.hits.pins.iter().copied().find(|(_, id)| *id == 3).unwrap();
        assert_eq!(buf[(docs_pin_after.x, docs_pin_after.y)].fg, PIN_RED, "pinned grid tile pin turns red");
        app.handle(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: docs_pin_after.x,
            row: docs_pin_after.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!app.agents.iter().find(|a| a.id == 3).unwrap().pinned, "second click unpins docs");
        for a in &app.agents { a.shutdown(); }
    }
}
