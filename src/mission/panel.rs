use super::*;
use crate::app::{DialogHit, Modal, TextInput, View};
use crate::theme::Theme;
use crate::ui::{centered, input_spans, modal_block, trunc};
use crossterm::event::{KeyCode as K, KeyEvent};
use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Wrap},
};
use std::cell::{Cell, RefCell};
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
struct Review {
    mission: String,
    width: usize,
    // Only count a contiguous prefix of lines actually drawn, never a keypress.
    seen: Vec<usize>,
}

impl Review {
    fn unread(&self, m: &Mission) -> Option<(usize, usize)> {
        (0..m.tasks.len()).find_map(|i| {
            let end = if self.mission == m.id { self.seen.get(i).copied().unwrap_or(0) } else { 0 };
            (end != usize::MAX).then_some((i + usize::from(m.planner.is_some()), end))
        })
    }
}

fn wrap_words(text: &str, width: usize) -> Vec<String> {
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
            let mut parts = crate::ui::wrapped(&[word.to_owned()], width);
            line = parts.pop().unwrap();
            lines.extend(parts);
        } else {
            line.push_str(word);
        }
    }
    lines.push(line);
    lines
}

enum Mode {
    Board,
    New,
    Confirm(Op),
    Budget(TextInput),
}

pub struct Panel {
    current: usize,
    selected: usize,
    offset: Cell<usize>,
    page: Cell<usize>,
    review: RefCell<Review>,
    mode: Mode,
    fields: [TextInput; 4],
    field: usize,
    error: Option<String>,
    folder: PathBuf,
}

impl Panel {
    pub fn browsing(&self) -> bool {
        matches!(self.mode, Mode::Board)
    }
    pub fn paste(&mut self, text: &str) {
        match &mut self.mode {
            Mode::New => self.fields[self.field].insert(&text.replace('\n', " ")),
            Mode::Budget(input) => input.insert(text),
            _ => {}
        }
    }
    pub fn select(&mut self, index: usize) {
        match self.mode {
            Mode::Board => {
                self.selected = index;
                self.offset.set(0);
            }
            Mode::New => self.field = index.min(3),
            _ => {}
        }
    }
    fn start(&self) -> Result<Op, String> {
        let [goal, agent, budget, workers] = &self.fields;
        Ok(Op::Start {
            goal: goal.text.clone(),
            agent: agent.text.trim().to_string(),
            budget: budget.text.parse().map_err(|_| "Enter a budget in USD")?,
            parallel: workers.text.parse().map_err(|_| "Enter the number of workers")?,
            cwd: self.folder.clone(),
            workflow: None,
        })
    }
}

impl App {
    pub fn open_missions(&mut self) {
        let cwd = self.focused().map(|a| a.live_cwd()).unwrap_or_else(|| self.start_dir.clone());
        let folder = match folder(cwd) {
            Ok(p) => p,
            Err(e) => {
                self.toast(e, ToastKind::Bad);
                return;
            }
        };
        let agent = self.config.new.agent.filter(|k| k.takes_prompts()).map(|k| k.label().to_string()).unwrap_or_else(default_agent);
        let panel = Panel {
            current: self.missions.items.len().saturating_sub(1),
            selected: 0,
            offset: Cell::new(0),
            page: Cell::new(1),
            review: RefCell::default(),
            mode: if self.missions.items.is_empty() { Mode::New } else { Mode::Board },
            fields: [TextInput::default(), TextInput::new(&agent), TextInput::new("15"), TextInput::new("2")],
            field: 0,
            error: None,
            folder,
        };
        self.modal = Some(Modal::Missions(Box::new(panel)));
        self.dirty = true;
    }

    pub fn missions_key(&mut self, key: KeyEvent) {
        let Some(Modal::Missions(mut p)) = self.modal.take() else { return };
        self.dirty = true;
        if key.code == K::Esc {
            if matches!(p.mode, Mode::Board) || self.missions.items.is_empty() {
                return;
            }
            p.mode = Mode::Board;
            p.error = None;
            self.modal = Some(Modal::Missions(p));
            return;
        }
        if self.dialog_hidden.get() {
            self.modal = Some(Modal::Missions(p));
            return;
        }
        p.error = None;
        let mut cmd = None;
        match &mut p.mode {
            Mode::New => match key.code {
                K::Tab | K::Down => p.field = (p.field + 1) % 4,
                K::BackTab | K::Up => p.field = (p.field + 3) % 4,
                K::Enter => match p.start() {
                    Ok(op) => cmd = Some(op),
                    Err(e) => p.error = Some(e),
                },
                _ => {
                    p.fields[p.field].key(&key);
                }
            },
            Mode::Confirm(op) => {
                if key.code == K::Enter {
                    cmd = Some(op.clone());
                }
            }
            Mode::Budget(input) => {
                if key.code == K::Enter {
                    match input.text.parse() {
                        Ok(usd) => cmd = Some(Op::Budget(self.missions.items[p.current].id.clone(), usd)),
                        Err(_) => p.error = Some("Enter a budget in USD".into()),
                    }
                } else {
                    input.key(&key);
                }
            }
            Mode::Board => {
                let m = &self.missions.items[p.current];
                let id = m.id.clone();
                let count = m.all().count();
                let task = m.all().nth(p.selected);
                let mut confirm = None;
                match key.code {
                    K::Left | K::Right => {
                        let n = self.missions.items.len();
                        p.current = if key.code == K::Right { (p.current + 1) % n } else { (p.current + n - 1) % n };
                        p.select(0);
                    }
                    K::Up => p.select(p.selected.saturating_sub(1)),
                    K::Down => p.select((p.selected + 1).min(count.saturating_sub(1))),
                    K::PageUp => p.offset.set(p.offset.get().saturating_sub(p.page.get())),
                    K::PageDown => p.offset.set(p.offset.get().saturating_add(p.page.get())),
                    K::Char('n') => {
                        p.mode = Mode::New;
                        p.fields[0] = TextInput::default();
                        p.field = 0;
                        self.dialog_hidden.set(true);
                    }
                    K::Char('a') if m.phase == Phase::Review => {
                        let unread = p.review.borrow().unread(m);
                        if let Some((index, start)) = unread {
                            p.select(index);
                            p.offset.set(start);
                            p.error = Some("Review all tasks first · pgdn for more".into());
                        } else {
                            confirm = Some(Op::Approve(id));
                        }
                    }
                    K::Char('p') if !m.over() && m.phase != Phase::Review => cmd = Some(if m.paused { Op::Resume(id) } else { Op::Pause(id) }),
                    K::Char('b') if !m.over() => p.mode = Mode::Budget(TextInput::new(&m.budget.to_string())),
                    K::Char('x') if !m.over() => confirm = Some(Op::Cancel(id)),
                    K::Char('r') if !m.over() && task.is_some_and(|t| t.status == Status::Failed) => {
                        confirm = Some(Op::Retry(id, task.unwrap().step.id.clone()))
                    }
                    K::Enter => {
                        if let Some(i) = task.and_then(|t| self.agents.iter().position(|a| Some(a.id) == t.pane)) {
                            self.set_focus(i);
                            self.view = View::Focus;
                            return;
                        }
                        p.error = Some("No live pane for this task".into());
                    }
                    _ => {}
                }
                if let Some(op) = confirm {
                    p.mode = Mode::Confirm(op);
                    self.dialog_hidden.set(true);
                }
            }
        }
        if let Some(op) = cmd {
            let new = matches!(op, Op::Start { .. });
            match self.mission_command(op) {
                Ok(_) => {
                    if new {
                        p.current = self.missions.items.len() - 1;
                        p.selected = 0;
                        p.offset.set(0);
                    }
                    p.mode = Mode::Board;
                }
                Err(e) => {
                    p.error = Some(e);
                    if matches!(p.mode, Mode::Confirm(_)) {
                        p.mode = Mode::Board;
                    }
                }
            }
        }
        self.modal = Some(Modal::Missions(p));
    }
}

fn styled(s: impl Into<String>, color: Color) -> Span<'static> {
    Span::styled(s.into(), Style::new().fg(color))
}
fn row(r: Rect, y: u16) -> Rect {
    Rect { y: r.y + y, height: 1, ..r }
}
fn hints(f: &mut Frame, area: Rect, items: &[(K, &str)], t: &Theme, hits: &mut Vec<(Rect, DialogHit)>) {
    let mut x = area.x;
    for &(key, label) in items {
        let width = label.width() as u16;
        if x + width > area.right() {
            continue;
        }
        let cell = Rect { x, width, ..area };
        f.render_widget(Paragraph::new(label).style(Style::new().fg(t.accent)), cell);
        hits.push((cell, DialogHit::Key(key)));
        x += width + 2;
    }
}

pub fn draw(f: &mut Frame, app: &App, p: &Panel, area: Rect, t: &Theme, hits: &mut Vec<(Rect, DialogHit)>) {
    let new = matches!(p.mode, Mode::New);
    let height = if new { 14 } else { area.height };
    let r = centered(area, 96, height);
    f.render_widget(Clear, r);
    let block = modal_block(if new { "New mission" } else { "Missions" }, t);
    let inner = block.inner(r).inner(Margin { horizontal: 2, vertical: 0 });
    f.render_widget(block, r);
    let hidden = inner.width < 44 || inner.height < 11;
    app.dialog_hidden.set(hidden);
    if hidden {
        f.render_widget(Paragraph::new("Enlarge the terminal to use Missions"), inner);
        return;
    }
    let line = |y| row(inner, y);
    let w = inner.width as usize;
    let foot = line(inner.height - 1);
    let note = line(inner.height - 2);
    let mut actions = Vec::new();
    if new {
        f.render_widget(Paragraph::new(styled(trunc(&crate::app::tilde(&p.folder), w), t.dim)), line(0));
        for (i, (title, placeholder)) in
            [("Goal", "What should the team accomplish?"), ("Planner", "codex, claude, gemini…"), ("Budget USD", "15"), ("Parallel", "1–8 workers")]
                .into_iter()
                .enumerate()
        {
            let r = line(i as u16 + 2);
            let active = p.field == i;
            let (input, cursor) = input_spans(&p.fields[i], active, placeholder, t, w - 15);
            let mut spans = vec![styled(format!("{} {title:<12}", if active { "›" } else { " " }), if active { t.accent } else { t.dim })];
            spans.extend(input);
            f.render_widget(Paragraph::new(Line::from(spans)), r);
            if let Some(cx) = cursor {
                f.set_cursor_position((r.x + 14 + cx, r.y));
            }
            hits.push((r, DialogHit::Field(i)));
        }
        if no_spend_data(p.fields[1].text.trim()) {
            f.render_widget(Paragraph::new(styled("No spend data · planner cost excluded", t.yellow)), line(6));
        }
        f.render_widget(
            Paragraph::new("One planner starts in a worktree at HEAD. Review its plan before workers start. The budget pauses new launches only.")
                .wrap(Wrap { trim: true })
                .style(Style::new().fg(t.dim)),
            Rect { height: 3, ..line(7) },
        );
        actions.extend([(K::Tab, "tab next"), (K::Enter, "enter start planner"), (K::Esc, "esc back")]);
    } else {
        let m = &app.missions.items[p.current];
        let fraction = format!("{} / {}  ‹ ›", p.current + 1, app.missions.items.len());
        let status = if m.phase == Phase::Complete {
            t.green
        } else if m.active() {
            t.cyan
        } else {
            t.yellow
        };
        let header = Line::from(vec![styled(format!("{}   ", m.id), t.dim), styled(m.label(), status), styled(format!("   {fraction}"), t.dim)]);
        f.render_widget(Paragraph::new(header), line(0));
        f.render_widget(Paragraph::new(trunc(&m.goal, w)).style(Style::new().fg(t.fg_bright).add_modifier(Modifier::BOLD)), line(1));
        let n = m.tasks.len();
        let done = m.done();
        let bars = (12 * done).checked_div(n).unwrap_or_default();
        let meter = Line::from(vec![
            styled("━".repeat(bars), t.green),
            styled("━".repeat(12 - bars), t.muted),
            styled(format!("  {done}/{n}   ~${:.2} / ${:.2}", m.spent(), m.budget), t.fg),
            styled(format!("   {} parallel", m.parallel), t.dim),
        ]);
        f.render_widget(Paragraph::new(meter), line(2));
        let mut first = 4;
        if let Some(warning) = m.spend_warning() {
            f.render_widget(Paragraph::new(styled(warning, t.yellow)), line(3));
        }
        if m.phase == Phase::Complete
            && let Some(task) = m.result()
        {
            first += u16::from(m.spend_warning().is_some());
            f.render_widget(Paragraph::new(styled(trunc(&format!("Final branch   trix/{}", task.name), w), t.green)), line(first - 1));
        }
        let rows = m.all().count().min(((inner.height - 8) / 2) as usize);
        let top = (p.selected + 1).saturating_sub(rows);
        let selected = p.selected;
        for (i, task) in m.all().enumerate().skip(top).take(rows) {
            let r = line(first + (i - top) as u16);
            let live = app.agents.iter().find(|a| Some(a.id) == task.pane);
            let (label, color) = match task.status {
                Status::Running if m.phase == Phase::Cancelled => ("released", t.dim),
                Status::Done => ("done", t.green),
                Status::Failed => ("failed", t.red),
                Status::Running if live.is_some_and(|a| a.state == State::Blocked) => ("needs you", t.yellow),
                Status::Waiting => (if m.over() { "cancelled" } else { "waiting" }, t.dim),
                _ => (task.label(), t.cyan),
            };
            let step = &task.step;
            let agent = step.agent.as_ref().unwrap_or(&m.agent);
            let detail = if step.after.is_empty() { step.prompt.clone() } else { format!("after {}", step.after.join(", ")) };
            let spans = vec![
                styled(if i == selected { "› " } else { "  " }, t.accent),
                styled(format!("{label:<10} "), color),
                styled(format!("{:<17}", trunc(&step.id, 16)), t.fg_bright),
                styled(format!("{agent:<13}"), t.magenta),
                styled(trunc(&detail, w.saturating_sub(43)), t.dim),
            ];
            let bg = if i == selected { t.surface_hi } else { t.surface };
            f.render_widget(Paragraph::new(Line::from(spans)).style(Style::new().bg(bg)), r);
            if matches!(p.mode, Mode::Board) {
                hits.push((r, DialogHit::Result(i)));
            }
        }
        if let Some(task) = m.all().nth(selected) {
            let mut info = format!("{}  ·  {}", task.step.id, task.step.prompt);
            if !task.step.after.is_empty() {
                info.push_str(&format!("  ·  after {}", task.step.after.join(", ")));
            }
            if !task.report.is_empty() {
                info.push_str(&format!("  ·  {}", task.report));
            }
            if !task.name.is_empty() {
                info.push_str(&format!("  ·  trix/{}", task.name));
            }
            let y = first + rows as u16;
            let detail = Rect { height: inner.height - y - 3, ..line(y + 1) };
            let lines = wrap_words(&info, w);
            let page = detail.height as usize;
            let start = p.offset.get().min(lines.len().saturating_sub(page));
            let end = lines.len().min(start + page);
            p.offset.set(start);
            p.page.set(page);
            let more = if end < lines.len() { " · more ↓" } else { "" };
            let pos = format!("Task {}/{} · lines {}-{end} of {}{more}", selected + 1, m.all().count(), start + 1, lines.len());
            f.render_widget(Paragraph::new(styled(pos, t.accent)), line(y));
            f.render_widget(Paragraph::new(lines[start..end].join("\n")), detail);
            if m.phase == Phase::Review && task.step.id != PLANNER {
                let mut review = p.review.borrow_mut();
                if review.mission != m.id {
                    *review = Review { mission: m.id.clone(), width: w, seen: vec![0; m.tasks.len()] };
                } else if review.width != w {
                    review.width = w;
                    review.seen.iter_mut().filter(|s| **s != usize::MAX).for_each(|s| *s = 0);
                }
                let seen = &mut review.seen[selected - usize::from(m.planner.is_some())];
                if start <= *seen {
                    *seen = if end == lines.len() { usize::MAX } else { (*seen).max(end) };
                }
            }
        }
        match &p.mode {
            Mode::Board => {
                if m.phase == Phase::Review {
                    actions.push((K::Char('a'), "a approve"));
                }
                if !m.over() && m.all().nth(selected).is_some_and(|s| s.status == Status::Failed) {
                    actions.push((K::Char('r'), "r retry"));
                }
                if !m.over() && m.phase != Phase::Review {
                    actions.push((K::Char('p'), if m.paused { "p resume" } else { "p pause" }));
                }
                if !m.over() {
                    actions.extend([(K::Char('b'), "b budget"), (K::Char('x'), "x cancel")]);
                }
                actions.extend([(K::Char('n'), "n new"), (K::Enter, "enter pane"), (K::Esc, "esc close")]);
                f.render_widget(Paragraph::new(styled("↑↓ task   ←→ mission   pgup/pgdn details", t.dim)), note);
            }
            Mode::Confirm(op) => {
                let action = match op {
                    Op::Cancel(_) => "Cancel? Running panes and worktrees stay.",
                    Op::Retry(..) => "Retry in a new worktree? Old work stays.",
                    _ => "Approve this plan and launch workers?",
                };
                f.render_widget(Paragraph::new(styled(action, t.yellow)), note);
                actions.extend([(K::Enter, "enter confirm"), (K::Esc, "esc back")]);
            }
            Mode::Budget(input) => {
                let (text, cursor) = input_spans(input, true, "USD", t, w - 15);
                let mut spans = vec![styled("Budget USD   ", t.accent)];
                spans.extend(text);
                f.render_widget(Paragraph::new(Line::from(spans)), note);
                if let Some(cx) = cursor {
                    f.set_cursor_position((note.x + 13 + cx, note.y));
                }
                actions.extend([(K::Enter, "enter save"), (K::Esc, "esc back")]);
            }
            Mode::New => unreachable!(),
        }
    }
    if let Some(error) = app.missions.error.as_ref().or(p.error.as_ref()) {
        f.render_widget(Paragraph::new(styled(trunc(&crate::hooks::printable(error), w), t.red)), note);
    }
    hints(f, foot, &actions, t, hits);
}
