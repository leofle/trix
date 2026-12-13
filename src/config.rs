//! `~/.config/trix/config.toml`: key bindings, sounds, notifications, how
//! new agents start, the theme in the panes, Nerd Font icons, and restoring
//! the workspace.
//!
//! The server reads it when it starts and again whenever the file changes
//! (checked once a second). A file that doesn't parse leaves the settings as
//! they were and says why in a toast; `trix config` checks it from a shell.
//! Every setting is optional: no file means the defaults.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn path() -> PathBuf {
    crate::state::xdg_dir("XDG_CONFIG_HOME", ".config").join("trix/config.toml")
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    pub keys: Keys,
    pub notify: Notify,
    pub sound: Sound,
    pub strip: Strip,
    pub new: NewAgent,
    pub theme: ThemeOpts,
    pub ui: Ui,
    pub workspace: Workspace,
    pub cost: CostOpts,
    pub worktree: WorktreeOpts,
    pub session: SessionOpts,
    pub triage: TriageOpts,
}

/// `trix triage`: what a case may spend, how many fix rounds it gets, and
/// which agent takes each role (`case.rs`).
#[derive(Debug, Clone, PartialEq)]
pub struct TriageOpts {
    /// USD per case.
    pub budget: f64,
    pub max_rounds: u32,
    /// Builds the PR for an issue that has none (`trix triage <issue>`).
    pub builder: Role,
    pub reviewer: Role,
    /// The second reviewer, working beside the first on its own: another
    /// agent or model gives the gatekeeper a second view.
    pub reviewer2: Role,
    /// 2, or 1 for the first reviewer alone.
    pub reviewers: u32,
    pub fixer: Role,
    pub gatekeeper: Role,
}

/// The agent a role starts, and its extra arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct Role {
    pub agent: String,
    pub args: Vec<String>,
}

impl Default for TriageOpts {
    fn default() -> TriageOpts {
        // Claude for every role: it starts work in a new folder at once,
        // where Codex first asks whether to trust it, and the case would
        // wait for you there. The gatekeeper's independence is its own
        // agent in a fresh checkout that never sees the fixer's reasoning.
        let role = |agent: &str| Role { agent: agent.into(), args: Vec::new() };
        TriageOpts { budget: 10.0, max_rounds: 2, builder: role("claude"), reviewer: role("claude"), reviewer2: role("claude"), reviewers: 2, fixer: role("claude"), gatekeeper: role("claude") }
    }
}

/// When a session left alone gets a hint in `trix ls`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionOpts {
    /// `None`: never ("off").
    pub idle_after: Option<std::time::Duration>,
}

impl Default for SessionOpts {
    fn default() -> SessionOpts {
        // A day, not 8h: a session left overnight isn't forgotten.
        SessionOpts { idle_after: Some(std::time::Duration::from_secs(86400)) }
    }
}

/// The ports each of trix's worktrees gets (`TRIX_PORT`…).
#[derive(Debug, Clone, PartialEq)]
pub struct WorktreeOpts {
    pub ports: bool,
    /// Where blocks start. Below the range systems hand out on their own.
    pub port_base: u16,
    /// A block's size, unless the repository's `.trix.toml` says.
    pub port_count: u16,
    /// Offer to remove a worktree as its last agent closes.
    pub on_close: OnClose,
}

/// What closing the last agent in a worktree offers. There's no "remove":
/// even a merged worktree holds ignored files only you know about.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum OnClose {
    /// The close dialog offers `r` when it's safe; an exited agent's close
    /// says the worktree was kept.
    #[default]
    Ask,
    /// Neither.
    Keep,
}

impl Default for WorktreeOpts {
    fn default() -> WorktreeOpts {
        WorktreeOpts { ports: true, port_base: 20000, port_count: 10, on_close: OnClose::Ask }
    }
}

/// What agents spend: the budgets to hold it to, and prices of your own.
#[derive(Debug, Clone, PartialEq)]
pub struct CostOpts {
    /// USD for the whole workspace, every agent's spend added up.
    pub budget: Option<f64>,
    /// USD for each agent.
    pub agent_budget: Option<f64>,
    /// USD for a calendar month, every session's agents together (`ledger.rs`).
    pub monthly_budget: Option<f64>,
    /// Warn this far into a budget, in percent.
    pub warn_at: u8,
    /// Per model: ahead of the live list and trix's own prices.
    pub prices: BTreeMap<String, crate::cost::Price>,
    /// Fetch the live price list (and use it).
    pub live_prices: bool,
    pub prices_url: String,
}

impl Default for CostOpts {
    fn default() -> CostOpts {
        CostOpts { budget: None, agent_budget: None, monthly_budget: None, warn_at: 80, prices: BTreeMap::new(), live_prices: true, prices_url: crate::prices::DEFAULT_URL.into() }
    }
}

/// How trix draws its own icons, and what its panes keep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ui {
    /// Use Nerd Font glyphs for agent badges, pins and branches. The
    /// default uses ASCII badges and standard Unicode symbols.
    pub nerd_font: bool,
    /// Lines of scrollback each pane keeps. Memory goes with it: a full
    /// pane is about 24 bytes a cell.
    pub scrollback: usize,
}

impl Default for Ui {
    fn default() -> Ui {
        Ui { nerd_font: false, scrollback: crate::agent::SCROLLBACK }
    }
}

/// The most `[ui] scrollback` takes (as Alacritty's own limit).
pub const MAX_SCROLLBACK: usize = 100_000;

/// alt+n's form, as it opens.
#[derive(Debug, Clone, PartialEq)]
pub struct NewAgent {
    /// The agent it's on. `None`: the one started last.
    pub agent: Option<crate::agent::Kind>,
    /// "Worktree" ticked already.
    pub worktree: bool,
    /// The kinds on its main row, in order. The rest wait under "more ▸".
    pub kinds: Vec<crate::agent::Kind>,
}

impl Default for NewAgent {
    fn default() -> NewAgent {
        use crate::agent::Kind;
        NewAgent { agent: Some(Kind::Claude), worktree: false, kinds: vec![Kind::Claude, Kind::Codex, Kind::Shell, Kind::Custom] }
    }
}

/// A theme of trix's own, beyond its bars and sidebar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeOpts {
    /// It paints the panes too, and Claude, Grok and OpenCode are asked for
    /// their themes that follow. Off, the panes keep the terminal's colors,
    /// its transparency with them, and the agents their own themes.
    pub panes: bool,
}

impl Default for ThemeOpts {
    fn default() -> ThemeOpts {
        ThemeOpts { panes: true }
    }
}

/// A fresh trix finding the workspace saved last time.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Restore {
    #[default]
    Ask,
    Always,
    Never,
}

impl Restore {
    pub const ALL: [Restore; 3] = [Restore::Ask, Restore::Always, Restore::Never];

    pub fn name(self) -> &'static str {
        match self {
            Restore::Ask => "ask",
            Restore::Always => "always",
            Restore::Never => "never",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Workspace {
    pub restore: Restore,
    /// Check GitHub releases daily and show a top-bar pill when a newer trix is out.
    pub check_updates: bool,
}

impl Default for Workspace {
    fn default() -> Self {
        Workspace { restore: Restore::Ask, check_updates: true }
    }
}

/// The attention strip: the bar over your pane that says another agent
/// needs you.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Strip {
    /// Its color. `None`: the theme's red.
    pub color: Option<Paint>,
    /// Its text. `None`: the theme's dark or light, whichever reads best on it.
    pub text: Option<Paint>,
}

/// A color in the config file: `#rrggbb`, or one of the theme's, so it
/// follows a theme switch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Paint {
    Rgb(u8, u8, u8),
    Theme(&'static str),
}

/// What happens when an agent you're not looking at needs you or finishes.
#[derive(Debug, Clone, PartialEq)]
pub struct Notify {
    /// Which of the two notify at all: desktop, bell and command.
    pub needs_you: bool,
    pub done: bool,
    pub desktop: bool,
    /// The terminal bell, which sets the urgency hint while trix is unfocused.
    pub bell: bool,
    /// Run on each notification, as an argv (never through a shell), with the
    /// event as JSON on stdin.
    pub command: Option<Vec<String>>,
}

impl Default for Notify {
    fn default() -> Notify {
        Notify { needs_you: true, done: true, desktop: true, bell: true, command: None }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tone {
    Off,
    /// One of trix's own sounds.
    Builtin(Builtin),
    File(PathBuf),
}

/// trix's own sounds, in the binary so an install needs no asset folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    /// Rising, the default for done.
    Chime,
    Bell,
    Drop,
    Knock,
    Marimba,
}

impl Builtin {
    /// In the order the settings go round them.
    pub const ALL: [Builtin; 5] = [Builtin::Chime, Builtin::Bell, Builtin::Drop, Builtin::Knock, Builtin::Marimba];

    /// As `config.toml` and the settings name it, and its file in `assets/`.
    pub fn name(self) -> &'static str {
        match self {
            Builtin::Chime => "chime",
            Builtin::Bell => "bell",
            Builtin::Drop => "drop",
            Builtin::Knock => "knock",
            Builtin::Marimba => "marimba",
        }
    }

    pub fn wav(self) -> &'static [u8] {
        match self {
            Builtin::Chime => include_bytes!("../assets/chime.wav"),
            Builtin::Bell => include_bytes!("../assets/bell.wav"),
            Builtin::Drop => include_bytes!("../assets/drop.wav"),
            Builtin::Knock => include_bytes!("../assets/knock.wav"),
            Builtin::Marimba => include_bytes!("../assets/marimba.wav"),
        }
    }
}

impl Tone {
    /// Off for an agent whose sounds are muted.
    pub fn filter_muted(self, muted: bool) -> Tone {
        if muted { Tone::Off } else { self }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sound {
    pub done: Tone,
    pub needs_you: Tone,
    /// Agent kinds (`codex`) or names (`web`) that never make a sound.
    pub mute: Vec<String>,
}

impl Default for Sound {
    fn default() -> Sound {
        Sound { done: Tone::Builtin(Builtin::Chime), needs_you: Tone::Off, mute: Vec::new() }
    }
}

impl Sound {
    pub fn muted(&self, kind: &str, name: &str) -> bool {
        self.mute.iter().any(|m| m == kind || m == name)
    }
}

/// Read the config file. No file is the defaults; one that doesn't parse is
/// an error naming the line.
pub fn load() -> Result<Config, String> {
    let p = path();
    match std::fs::read_to_string(&p) {
        Ok(text) => parse(&text, p.parent().unwrap_or(Path::new("/"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(format!("{}: {e}", crate::app::tilde(&p))),
    }
}

/// Which file the config is and when it was written, to notice edits.
pub type Stamp = [i64; 8];

/// The file's `Stamp`. Not only its time and size: a symlink swapped to
/// another file of the same size and time (Nix and home-manager set every
/// store file's time to 1) is an edit too, seen by which file it points at.
pub fn stamp() -> Option<Stamp> {
    stamp_of(&path())
}

/// Any file's `Stamp`, the same way (the theme watcher uses it too).
pub fn stamp_of(p: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    let link = std::fs::symlink_metadata(p).ok()?;
    Some([m.mtime(), m.mtime_nsec(), m.size() as i64, m.dev() as i64, m.ino() as i64, m.ctime(), m.ctime_nsec(), link.ino() as i64])
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    keys: BTreeMap<String, Binding>,
    #[serde(default)]
    notify: FileNotify,
    #[serde(default)]
    sound: FileSound,
    #[serde(default)]
    strip: FileStrip,
    #[serde(default)]
    new: FileNew,
    #[serde(default)]
    theme: FileTheme,
    #[serde(default)]
    ui: FileUi,
    #[serde(default)]
    workspace: FileWorkspace,
    #[serde(default)]
    cost: FileCost,
    #[serde(default)]
    worktree: FileWorktree,
    #[serde(default)]
    session: FileSession,
    #[serde(default)]
    triage: FileTriage,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileTriage {
    budget: Option<f64>,
    max_rounds: Option<i64>,
    reviewers: Option<i64>,
    builder: Option<FileRole>,
    reviewer: Option<FileRole>,
    reviewer2: Option<FileRole>,
    fixer: Option<FileRole>,
    gatekeeper: Option<FileRole>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRole {
    agent: Option<String>,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileSession {
    idle_after: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileWorktree {
    ports: Option<bool>,
    port_base: Option<i64>,
    port_count: Option<i64>,
    on_close: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileCost {
    budget: Option<f64>,
    agent_budget: Option<f64>,
    monthly_budget: Option<f64>,
    warn_at: Option<i64>,
    #[serde(default)]
    prices: BTreeMap<String, FilePrice>,
    live_prices: Option<bool>,
    prices_url: Option<String>,
}

/// USD per million tokens.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePrice {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
    cache_write_1h: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileUi {
    nerd_font: Option<bool>,
    scrollback: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileNew {
    agent: Option<String>,
    worktree: Option<bool>,
    kinds: Option<Vec<String>>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileTheme {
    panes: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileWorkspace {
    restore: Option<String>,
    check_updates: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileStrip {
    color: Option<String>,
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Binding {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Command {
    Line(String),
    Argv(Vec<String>),
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileNotify {
    on: Option<Vec<String>>,
    desktop: Option<bool>,
    bell: Option<bool>,
    command: Option<Command>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileSound {
    done: Option<String>,
    needs_you: Option<String>,
    mute: Option<Vec<String>>,
}

/// `dir` is where relative sound files are looked up: the config's folder.
pub fn parse(text: &str, dir: &Path) -> Result<Config, String> {
    let f: File = toml::from_str(text).map_err(|e| toml_error(text, &e))?;
    let mut notify = Notify::default();
    if let Some(on) = f.notify.on {
        notify.needs_you = false;
        notify.done = false;
        for w in on {
            match w.as_str() {
                "needs-you" => notify.needs_you = true,
                "done" => notify.done = true,
                other => return Err(format!("notify.on: '{other}' is not an event (needs-you, done)")),
            }
        }
    }
    notify.desktop = f.notify.desktop.unwrap_or(notify.desktop);
    notify.bell = f.notify.bell.unwrap_or(notify.bell);
    notify.command = match f.notify.command {
        None => None,
        Some(Command::Argv(v)) => Some(v),
        Some(Command::Line(s)) => Some(shell_words::split(&s).map_err(|e| format!("notify.command: {e}"))?),
    };
    if notify.command.as_ref().is_some_and(|c| c.is_empty() || c[0].trim().is_empty()) {
        return Err("notify.command is empty".into());
    }
    if let Some(c) = notify.command.as_mut() {
        c[0] = crate::app::expand(&c[0]).display().to_string();
    }
    let mut sound = Sound::default();
    if let Some(s) = f.sound.done {
        sound.done = tone("sound.done", &s, dir)?;
    }
    if let Some(s) = f.sound.needs_you {
        sound.needs_you = tone("sound.needs_you", &s, dir)?;
    }
    sound.mute = f.sound.mute.unwrap_or_default();
    let strip = Strip {
        color: f.strip.color.as_deref().map(|s| paint("strip.color", s)).transpose()?,
        text: f.strip.text.as_deref().map(|s| paint("strip.text", s)).transpose()?,
    };
    use crate::agent::Kind;
    let names = Kind::ALL.iter().map(|k| k.label()).collect::<Vec<_>>().join(", ");
    let new = NewAgent {
        agent: match f.new.agent.as_deref().map(str::trim) {
            None => Some(Kind::Claude),
            Some("last") => None,
            Some(s) => Some(Kind::from_label(s).ok_or_else(|| format!("new.agent: '{s}' is not an agent ({names}, or last)"))?),
        },
        worktree: f.new.worktree.unwrap_or(false),
        kinds: match f.new.kinds {
            None => NewAgent::default().kinds,
            Some(list) => {
                let mut kinds = Vec::new();
                for s in list.iter().map(|s| s.trim()) {
                    let k = Kind::from_label(s).ok_or_else(|| format!("new.kinds: '{s}' is not an agent ({names})"))?;
                    if kinds.contains(&k) {
                        return Err(format!("new.kinds: '{s}' is named twice"));
                    }
                    kinds.push(k);
                }
                kinds
            }
        },
    };
    let theme = ThemeOpts { panes: f.theme.panes.unwrap_or(true) };
    let restore = match f.workspace.restore.as_deref().map(str::trim) {
        None => Restore::Ask,
        Some(s) => Restore::ALL.into_iter().find(|r| r.name() == s).ok_or_else(|| format!("workspace.restore: '{s}' is not ask, always or never"))?,
    };
    let scrollback = match f.ui.scrollback {
        None => crate::agent::SCROLLBACK,
        Some(n) if (0..=MAX_SCROLLBACK as i64).contains(&n) => n as usize,
        Some(n) => return Err(format!("ui.scrollback: {n} is not a number of lines from 0 to {MAX_SCROLLBACK}")),
    };
    let ui = Ui { nerd_font: f.ui.nerd_font.unwrap_or(false), scrollback };
    let cost = cost_opts(f.cost)?;
    let worktree = worktree_opts(f.worktree)?;
    let session = match f.session.idle_after.as_deref() {
        None => SessionOpts::default(),
        Some(s) => SessionOpts { idle_after: crate::idle::parse_after(s).map_err(|e| format!("session.idle_after: {e}"))? },
    };
    let check_updates = f.workspace.check_updates.unwrap_or(true);
    let triage = triage_opts(f.triage)?;
    Ok(Config { keys: Keys::from_file(f.keys)?, notify, sound, strip, new, theme, ui, workspace: Workspace { restore, check_updates }, cost, worktree, session, triage })
}

fn triage_opts(f: FileTriage) -> Result<TriageOpts, String> {
    let d = TriageOpts::default();
    let budget = match f.budget {
        Some(x) if !(x.is_finite() && x > 0.0) => return Err(format!("triage.budget: {x} is not an amount (USD, more than 0)")),
        v => v.unwrap_or(d.budget),
    };
    let max_rounds = match f.max_rounds {
        None => d.max_rounds,
        Some(n @ 1..=10) => n as u32,
        Some(n) => return Err(format!("triage.max_rounds: {n} is not from 1 to 10")),
    };
    let reviewers = match f.reviewers {
        None => d.reviewers,
        Some(n @ 1..=2) => n as u32,
        Some(n) => return Err(format!("triage.reviewers: {n} is not 1 or 2")),
    };
    let role = |what: &str, r: Option<FileRole>, default: Role| -> Result<Role, String> {
        let Some(r) = r else { return Ok(default) };
        let agent = r.agent.unwrap_or(default.agent);
        match crate::agent::Kind::from_label(&agent) {
            Some(k) if k.takes_prompts() => Ok(Role { agent, args: r.args }),
            _ => Err(format!("triage.{what}.agent: '{agent}' isn't an agent that takes a prompt (claude, codex, …)")),
        }
    };
    Ok(TriageOpts { budget, max_rounds, builder: role("builder", f.builder, d.builder)?, reviewer: role("reviewer", f.reviewer, d.reviewer)?, reviewer2: role("reviewer2", f.reviewer2, d.reviewer2)?, reviewers, fixer: role("fixer", f.fixer, d.fixer)?, gatekeeper: role("gatekeeper", f.gatekeeper, d.gatekeeper)? })
}

fn worktree_opts(f: FileWorktree) -> Result<WorktreeOpts, String> {
    let d = WorktreeOpts::default();
    let base = f.port_base.unwrap_or(d.port_base as i64);
    if !(1024..=65535).contains(&base) {
        return Err(format!("worktree.port_base: {base} is not a port from 1024 to 65535"));
    }
    let count = f.port_count.unwrap_or(d.port_count as i64);
    if !(1..=100).contains(&count) {
        return Err(format!("worktree.port_count: {count} is not from 1 to 100"));
    }
    if base + count - 1 > 65535 {
        return Err(format!("worktree.port_count: {count} ports from {base} go past 65535"));
    }
    let on_close = match f.on_close.as_deref().map(str::trim) {
        None | Some("ask") => OnClose::Ask,
        Some("keep") => OnClose::Keep,
        Some(other) => return Err(format!("worktree.on_close: '{other}' is not ask or keep")),
    };
    Ok(WorktreeOpts { ports: f.ports.unwrap_or(d.ports), port_base: base as u16, port_count: count as u16, on_close })
}

fn cost_opts(f: FileCost) -> Result<CostOpts, String> {
    let money = |what: &str, v: Option<f64>| match v {
        Some(x) if !(x.is_finite() && x > 0.0) => Err(format!("cost.{what}: {x} is not an amount (USD, more than 0)")),
        v => Ok(v),
    };
    let warn_at = match f.warn_at {
        None => 80,
        Some(n @ 1..=100) => n as u8,
        Some(n) => return Err(format!("cost.warn_at: {n} is not a percent from 1 to 100")),
    };
    let mut prices = BTreeMap::new();
    for (model, p) in f.prices {
        let rates = [Some(p.input), Some(p.output), p.cache_read, p.cache_write, p.cache_write_1h];
        if rates.iter().flatten().any(|r| !(r.is_finite() && *r >= 0.0)) {
            return Err(format!("cost.prices.\"{model}\": prices are USD per million tokens, 0 or more"));
        }
        // Left out: a cache read is input at a tenth, a write plain input.
        let cache_write = p.cache_write.unwrap_or(p.input);
        let price = crate::cost::Price {
            input: p.input,
            output: p.output,
            cache_read: p.cache_read.unwrap_or(p.input / 10.0),
            cache_write,
            cache_write_1h: p.cache_write_1h.unwrap_or(cache_write),
        };
        prices.insert(model, price);
    }
    let prices_url = match f.prices_url.as_deref().map(str::trim) {
        None => crate::prices::DEFAULT_URL.to_string(),
        Some(u) if u.starts_with("https://") || u.starts_with("http://") => u.to_string(),
        Some(u) => return Err(format!("cost.prices_url: '{u}' is not an http(s) URL")),
    };
    Ok(CostOpts { budget: money("budget", f.budget)?, agent_budget: money("agent_budget", f.agent_budget)?, monthly_budget: money("monthly_budget", f.monthly_budget)?, warn_at, prices, live_prices: f.live_prices.unwrap_or(true), prices_url })
}

fn paint(what: &str, s: &str) -> Result<Paint, String> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix('#') {
        let digits: Option<Vec<u8>> = hex.chars().map(|c| c.to_digit(16).map(|d| d as u8)).collect();
        match digits.as_deref() {
            Some(&[r1, r2, g1, g2, b1, b2]) => return Ok(Paint::Rgb(r1 * 16 + r2, g1 * 16 + g2, b1 * 16 + b2)),
            // #f80 is #ff8800.
            Some(&[r, g, b]) => return Ok(Paint::Rgb(r * 17, g * 17, b * 17)),
            _ => {}
        }
    }
    let name = t.to_lowercase().replace('-', "_");
    match crate::theme::NAMES.iter().find(|n| **n == name) {
        Some(n) => Ok(Paint::Theme(n)),
        None => Err(format!("{what}: '{s}' is not a color: use \"#rrggbb\" or one of the theme's ({})", crate::theme::NAMES.join(", "))),
    }
}

/// A built-in sound's name is always that sound, even with a file of
/// that name next to the config: `./bell` is the file.
fn tone(what: &str, s: &str, dir: &Path) -> Result<Tone, String> {
    let s = s.trim();
    if let Some(&b) = Builtin::ALL.iter().find(|b| b.name() == s) {
        return Ok(Tone::Builtin(b));
    }
    match s {
        "off" | "none" | "" => Ok(Tone::Off),
        p => {
            let p = crate::app::expand(p);
            let p = if p.is_absolute() { p } else { dir.join(p) };
            if !p.is_file() {
                let names: Vec<&str> = Builtin::ALL.iter().map(|b| b.name()).collect();
                return Err(format!("{what}: no file at {}: use a sound file, or one of trix's ({}) or \"off\"", crate::app::tilde(&p), names.join(", ")));
            }
            Ok(Tone::File(p))
        }
    }
}

/// toml's errors run over several lines: one line, with where.
fn toml_error(text: &str, e: &toml::de::Error) -> String {
    let msg = e.message().trim().to_string();
    match e.span() {
        Some(span) => {
            let line = text[..span.start.min(text.len())].matches('\n').count() + 1;
            format!("line {line}: {msg}")
        }
        None => msg,
    }
}

// ───────────────────────────── keys ─────────────────────────────

/// What a key can do. The names are the `[keys]` table's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    New,
    Projects,
    Missions,
    Jump,
    Next,
    Prev,
    Attention,
    Grid,
    Sidebar,
    MiniSidebar,
    Compact,
    Search,
    Broadcast,
    Review,
    Clone,
    Rename,
    Close,
    Menu,
    Select,
    Detach,
    Help,
    Spend,
    Settings,
    Quit,
}

impl Action {
    pub const ALL: [Action; 24] = [
        Action::New,
        Action::Projects,
        Action::Missions,
        Action::Jump,
        Action::Next,
        Action::Prev,
        Action::Attention,
        Action::Grid,
        Action::Sidebar,
        Action::MiniSidebar,
        Action::Compact,
        Action::Search,
        Action::Broadcast,
        Action::Review,
        Action::Clone,
        Action::Rename,
        Action::Close,
        Action::Menu,
        Action::Select,
        Action::Detach,
        Action::Help,
        Action::Spend,
        Action::Settings,
        Action::Quit,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Action::New => "new",
            Action::Projects => "projects",
            Action::Missions => "missions",
            Action::Jump => "jump",
            Action::Next => "next",
            Action::Prev => "prev",
            Action::Attention => "attention",
            Action::Grid => "grid",
            Action::Sidebar => "sidebar",
            Action::MiniSidebar => "mini_sidebar",
            Action::Compact => "compact",
            Action::Search => "search",
            Action::Broadcast => "broadcast",
            Action::Review => "review",
            Action::Clone => "clone",
            Action::Rename => "rename",
            Action::Close => "close",
            Action::Menu => "menu",
            Action::Select => "select",
            Action::Detach => "detach",
            Action::Help => "help",
            Action::Spend => "spend",
            Action::Settings => "settings",
            Action::Quit => "quit",
        }
    }

    fn defaults(self) -> &'static [&'static str] {
        match self {
            Action::New => &["alt+n"],
            Action::Projects => &["alt+p"],
            Action::Missions => &["alt+i"],
            Action::Jump => &["alt+1..9"],
            Action::Next => &["alt+j", "alt+down"],
            Action::Prev => &["alt+k", "alt+up"],
            Action::Attention => &["alt+a"],
            Action::Grid => &["alt+g"],
            Action::Sidebar => &["alt+s"],
            Action::MiniSidebar => &["alt+m"],
            Action::Compact => &["alt+c"],
            Action::Search => &["alt+f"],
            Action::Broadcast => &["alt+b"],
            Action::Review => &["alt+v"],
            Action::Clone => &["alt+l"],
            Action::Rename => &["alt+r"],
            Action::Close => &["alt+w"],
            Action::Menu => &["alt+o"],
            Action::Select => &["alt+x"],
            Action::Detach => &["alt+d"],
            Action::Help => &["alt+?", "alt+/"],
            Action::Spend => &["alt+$"],
            Action::Settings => &["alt+,"],
            Action::Quit => &["alt+q"],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Code(KeyCode),
    /// `1..9`, for `jump`.
    Digits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chord {
    /// Only ALT, CONTROL and SHIFT. A character key carries its shift in the
    /// character (`N`, `?`), so it never has SHIFT here.
    mods: KeyModifiers,
    key: Key,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Keys {
    /// Every action, in `Action::ALL` order, with its keys (none: unbound).
    binds: Vec<(Action, Vec<Chord>)>,
}

impl Default for Keys {
    fn default() -> Keys {
        let binds = Action::ALL.iter().map(|&a| (a, a.defaults().iter().map(|s| chord(s).expect("default key")).collect())).collect();
        Keys { binds }
    }
}

impl Keys {
    fn from_file(file: BTreeMap<String, Binding>) -> Result<Keys, String> {
        let mut keys = Keys::default();
        let mut set = Vec::new();
        for (name, b) in file {
            let Some(action) = Action::ALL.iter().copied().find(|a| a.name() == name) else {
                let names: Vec<&str> = Action::ALL.iter().map(|a| a.name()).collect();
                return Err(format!("keys.{name}: no such action ({})", names.join(", ")));
            };
            let specs = match b {
                Binding::One(s) => vec![s],
                Binding::Many(v) => v,
            };
            let mut chords = Vec::new();
            for s in &specs {
                let c = chord(s).map_err(|e| format!("keys.{name}: {e}"))?;
                if (c.key == Key::Digits) != (action == Action::Jump) {
                    return Err(if action == Action::Jump {
                        format!("keys.jump: '{s}' is one key; jump takes a range, like \"alt+1..9\"")
                    } else {
                        format!("keys.{name}: '{s}': only jump takes a range")
                    });
                }
                chords.push(c);
            }
            keys.binds.iter_mut().find(|(a, _)| *a == action).expect("every action").1 = chords;
            set.push(action);
        }
        // A key you bind is yours: an action that has it only by default
        // goes without it, so a default added later never breaks your file.
        // Not jump's range, which can't go without one digit of it.
        let yours: Vec<Chord> = keys.binds.iter().filter(|(a, _)| set.contains(a)).flat_map(|(_, cs)| cs.clone()).collect();
        for (_, cs) in keys.binds.iter_mut().filter(|(a, _)| !set.contains(a)) {
            cs.retain(|c| c.key == Key::Digits || !yours.iter().any(|y| overlaps(c, y)));
        }
        // One key, one action.
        for (i, (a, cs)) in keys.binds.iter().enumerate() {
            for c in cs {
                if let Some((b, _)) = keys.binds[i + 1..].iter().find(|(_, other)| other.iter().any(|o| overlaps(c, o))) {
                    return Err(format!("{} is bound to both {} and {}", label(c), a.name(), b.name()));
                }
            }
        }
        Ok(keys)
    }

    /// The action for this key, and for `jump` which agent (0-based).
    pub fn lookup(&self, k: &KeyEvent) -> Option<(Action, usize)> {
        let mods = k.modifiers & (KeyModifiers::ALT | KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        let (mods, code) = match k.code {
            KeyCode::Char(c) => (mods - KeyModifiers::SHIFT, KeyCode::Char(c)),
            c => (mods, c),
        };
        for (a, cs) in &self.binds {
            for c in cs.iter().filter(|c| c.mods == mods) {
                match (c.key, code) {
                    (Key::Code(want), got) if want == got => return Some((*a, 0)),
                    (Key::Digits, KeyCode::Char(d @ '1'..='9')) => return Some((*a, d as usize - '1' as usize)),
                    _ => {}
                }
            }
        }
        None
    }

    /// The first key bound to it, as the help shows it (`alt+n`). `None`:
    /// unbound.
    pub fn label(&self, a: Action) -> Option<String> {
        self.binds.iter().find(|(b, _)| *b == a).and_then(|(_, cs)| cs.first()).map(label)
    }
}

fn overlaps(a: &Chord, b: &Chord) -> bool {
    a.mods == b.mods
        && match (a.key, b.key) {
            (Key::Digits, Key::Digits) => true,
            (Key::Digits, Key::Code(KeyCode::Char(c))) | (Key::Code(KeyCode::Char(c)), Key::Digits) => ('1'..='9').contains(&c),
            (x, y) => x == y,
        }
}

const NAMED: [(&str, KeyCode); 21] = [
    ("up", KeyCode::Up),
    ("down", KeyCode::Down),
    ("left", KeyCode::Left),
    ("right", KeyCode::Right),
    ("enter", KeyCode::Enter),
    ("return", KeyCode::Enter),
    ("tab", KeyCode::Tab),
    ("esc", KeyCode::Esc),
    ("escape", KeyCode::Esc),
    ("space", KeyCode::Char(' ')),
    ("backspace", KeyCode::Backspace),
    ("delete", KeyCode::Delete),
    ("del", KeyCode::Delete),
    ("insert", KeyCode::Insert),
    ("home", KeyCode::Home),
    ("end", KeyCode::End),
    ("pageup", KeyCode::PageUp),
    ("pgup", KeyCode::PageUp),
    ("pagedown", KeyCode::PageDown),
    ("pgdn", KeyCode::PageDown),
    ("plus", KeyCode::Char('+')),
];

/// `alt+n`, `ctrl+alt+x`, `alt+shift+n`, `alt+?`, `alt+down`, `f5`,
/// `alt+1..9`.
fn chord(spec: &str) -> Result<Chord, String> {
    let s = spec.trim();
    let mut parts: Vec<&str> = s.split('+').collect();
    // `alt++` is alt and the plus key.
    let key = if parts.len() >= 3 && parts[parts.len() - 1].is_empty() && parts[parts.len() - 2].is_empty() {
        parts.truncate(parts.len() - 2);
        "+"
    } else {
        parts.pop().unwrap_or_default()
    };
    if key.is_empty() {
        return Err(format!("'{spec}' has no key"));
    }
    let mut mods = KeyModifiers::NONE;
    for m in parts {
        mods |= match m.to_lowercase().as_str() {
            "alt" | "option" | "opt" | "meta" => KeyModifiers::ALT,
            "ctrl" | "control" => KeyModifiers::CONTROL,
            "shift" => KeyModifiers::SHIFT,
            "super" | "cmd" | "command" | "win" => return Err(format!("'{spec}': terminals don't pass {m} on to trix")),
            other => return Err(format!("'{spec}': unknown modifier '{other}' (alt, ctrl, shift)")),
        };
    }
    let lower = key.to_lowercase();
    // "1…9" too: that is how the help prints it.
    let key = if key == "1..9" || key == "1…9" {
        if mods.contains(KeyModifiers::SHIFT) {
            return Err(format!("'{spec}': shift changes what digits type"));
        }
        Key::Digits
    } else if let Some((_, code)) = NAMED.iter().find(|(n, _)| *n == lower) {
        match code {
            KeyCode::Char(c) => char_key(*c, &mut mods, spec)?,
            c => Key::Code(*c),
        }
    } else if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()).filter(|n| (1..=12).contains(n)) {
        Key::Code(KeyCode::F(n))
    } else {
        let mut cs = key.chars();
        match (cs.next(), cs.next()) {
            (Some(c), None) => char_key(c, &mut mods, spec)?,
            _ => return Err(format!("'{spec}': unknown key '{key}'")),
        }
    };
    let chord = Chord { mods, key };
    // Bare keys would be taken from what you type into agents.
    if !mods.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) && !matches!(key, Key::Code(KeyCode::F(_))) {
        return Err(format!("'{spec}' alone would catch what you type into agents: add alt or ctrl"));
    }
    Ok(chord)
}

fn char_key(c: char, mods: &mut KeyModifiers, spec: &str) -> Result<Key, String> {
    if mods.contains(KeyModifiers::SHIFT) {
        *mods -= KeyModifiers::SHIFT;
        if !c.is_ascii_alphabetic() {
            return Err(format!("'{spec}': write the character shift types instead (alt+? for alt+shift+/)"));
        }
        return Ok(Key::Code(KeyCode::Char(c.to_ascii_uppercase())));
    }
    Ok(Key::Code(KeyCode::Char(c)))
}

fn label(c: &Chord) -> String {
    let mut s = String::new();
    if c.mods.contains(KeyModifiers::CONTROL) {
        s.push_str("ctrl+");
    }
    if c.mods.contains(KeyModifiers::ALT) {
        s.push_str("alt+");
    }
    if c.mods.contains(KeyModifiers::SHIFT) {
        s.push_str("shift+");
    }
    match c.key {
        Key::Digits => s.push_str("1…9"),
        Key::Code(KeyCode::Char(' ')) => s.push_str("space"),
        Key::Code(KeyCode::Char(ch)) if ch.is_ascii_uppercase() => {
            s.push_str("shift+");
            s.push(ch.to_ascii_lowercase());
        }
        Key::Code(KeyCode::Char(ch)) => s.push(ch),
        Key::Code(KeyCode::F(n)) => s.push_str(&format!("f{n}")),
        Key::Code(code) => {
            let name = NAMED.iter().find(|(_, k)| *k == code).map(|(n, _)| *n).unwrap_or("?");
            s.push_str(name);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }
    const ALT: KeyModifiers = KeyModifiers::ALT;

    #[test]
    fn a_symlink_swapped_to_a_file_of_the_same_size_and_time_is_an_edit() {
        let dir = std::env::temp_dir().join(format!("trix-stamp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The way Nix store files look: same length, time 1.
        let one = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
        for (name, text) in [("a.toml", "[keys]\nnew = \"alt+t\"\n"), ("b.toml", "[keys]\nnew = \"alt+y\"\n")] {
            let f = std::fs::File::create(dir.join(name)).unwrap();
            std::io::Write::write_all(&mut &f, text.as_bytes()).unwrap();
            f.set_modified(one).unwrap();
        }
        let link = dir.join("config.toml");
        std::os::unix::fs::symlink(dir.join("a.toml"), &link).unwrap();
        let before = stamp_of(&link).unwrap();
        assert_eq!(stamp_of(&link), Some(before), "nothing changed, nothing to reload");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(dir.join("b.toml"), &link).unwrap();
        assert_ne!(stamp_of(&link), Some(before));
        assert_eq!(stamp_of(&dir.join("missing.toml")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn triage_roles_budget_and_rounds() {
        let read = |s: &str| parse(s, Path::new("/"));
        let d = read("").unwrap().triage;
        assert_eq!((d.budget, d.max_rounds, d.reviewer.agent.as_str(), d.fixer.agent.as_str(), d.gatekeeper.agent.as_str()), (10.0, 2, "claude", "claude", "claude"));
        assert_eq!(d.builder.agent, "claude");
        assert_eq!(read("[triage.builder]\nagent = \"codex\"\n").unwrap().triage.builder.agent, "codex");
        let t = read("[triage]\nbudget = 4.5\nmax_rounds = 3\n[triage.gatekeeper]\nagent = \"claude\"\nargs = [\"--model\", \"claude-sonnet-5-5\"]\n").unwrap().triage;
        assert_eq!((t.budget, t.max_rounds, t.gatekeeper.args.len(), t.fixer.agent.as_str()), (4.5, 3, 2, "claude"));
        assert!(read("[triage.fixer]\nagent = \"shell\"\n").unwrap_err().contains("triage.fixer.agent"));
        assert!(read("[triage]\nmax_rounds = 0\n").unwrap_err().contains("triage.max_rounds"));
        assert!(read("[triage]\nbudget = -1\n").unwrap_err().contains("triage.budget"));
        assert!(read("[triage]\nmerge = \"auto\"\n").is_err(), "not in M1");
        // A second reviewer, claude unless it's set; 1 turns it off.
        assert_eq!((d.reviewers, d.reviewer2.agent.as_str()), (2, "claude"));
        let t = read("[triage]\nreviewers = 1\n[triage.reviewer2]\nagent = \"codex\"\nargs = [\"-m\", \"o9\"]\n").unwrap().triage;
        assert_eq!((t.reviewers, t.reviewer2.agent.as_str(), t.reviewer2.args.len()), (1, "codex", 2));
        assert!(read("[triage]\nreviewers = 3\n").unwrap_err().contains("triage.reviewers"));
        assert!(read("[triage.reviewer2]\nagent = \"shell\"\n").unwrap_err().contains("triage.reviewer2.agent"));
    }

    #[test]
    fn cost_budgets_and_prices() {
        let read = |s: &str| parse(s, Path::new("/"));
        assert_eq!(read("").unwrap().cost, CostOpts::default());
        let c = read("[cost]\nbudget = 20\nagent_budget = 2.5\nwarn_at = 90\n[cost.prices.\"gpt-6.1-sol\"]\ninput = 2\noutput = 10\ncache_read = 0.1\n").unwrap().cost;
        assert_eq!((c.budget, c.agent_budget, c.warn_at), (Some(20.0), Some(2.5), 90), "whole dollars read as amounts too");
        let p = c.prices["gpt-6.1-sol"];
        assert_eq!((p.input, p.output, p.cache_read, p.cache_write, p.cache_write_1h), (2.0, 10.0, 0.1, 2.0, 2.0));
        let p = read("[cost.prices.x]\ninput = 3\noutput = 15\n").unwrap().cost.prices["x"];
        assert_eq!(p.cache_read, 0.3, "a cache read is a tenth of input unless said");
        assert_eq!(read("[cost]\nmonthly_budget = 300\n").unwrap().cost.monthly_budget, Some(300.0));
        assert!(read("[cost]\nmonthly_budget = -5\n").unwrap_err().contains("cost.monthly_budget"));
        assert!(read("[cost]\nbudget = 0\n").unwrap_err().contains("cost.budget"));
        assert!(read("[cost]\nagent_budget = -1\n").unwrap_err().contains("cost.agent_budget"));
        assert!(read("[cost]\nwarn_at = 120\n").unwrap_err().contains("1 to 100"));
        assert!(read("[cost.prices.x]\ninput = 3\n").unwrap_err().contains("output"));
        assert!(read("[cost.prices.x]\ninput = 3\noutput = -1\n").unwrap_err().contains("0 or more"));
        assert!(read("[cost]\nlimit = 3\n").unwrap_err().contains("limit"));
        let c = read("").unwrap().cost;
        assert_eq!((c.live_prices, c.prices_url.as_str()), (true, crate::prices::DEFAULT_URL), "fetched by default");
        let c = read("[cost]\nlive_prices = false\nprices_url = \"https://example.com/p.json\"\n").unwrap().cost;
        assert_eq!((c.live_prices, c.prices_url.as_str()), (false, "https://example.com/p.json"));
        assert!(read("[cost]\nprices_url = \"file:///etc/passwd\"\n").unwrap_err().contains("http(s)"));
    }

    #[test]
    fn defaults_are_the_keys_trix_always_had() {
        let k = Keys::default();
        assert_eq!(k.lookup(&key(KeyCode::Char('n'), ALT)), Some((Action::New, 0)));
        assert_eq!(k.lookup(&key(KeyCode::Char('3'), ALT)), Some((Action::Jump, 2)));
        assert_eq!(k.lookup(&key(KeyCode::Down, ALT)), Some((Action::Next, 0)));
        assert_eq!(k.lookup(&key(KeyCode::Char('o'), ALT)), Some((Action::Menu, 0)));
        // `?` comes with shift; it's the character that counts.
        assert_eq!(k.lookup(&key(KeyCode::Char('?'), ALT | KeyModifiers::SHIFT)), Some((Action::Help, 0)));
        // As a terminal reports it with the shifted character (kitty's alternate keys).
        assert_eq!(k.lookup(&key(KeyCode::Char('$'), ALT)), Some((Action::Spend, 0)));
        assert_eq!(k.label(Action::Spend).as_deref(), Some("alt+$"));
        assert_eq!(k.lookup(&key(KeyCode::Char('n'), KeyModifiers::NONE)), None, "plain n is typing");
        assert_eq!(k.lookup(&key(KeyCode::Char('n'), ALT | KeyModifiers::CONTROL)), None);
        assert_eq!(k.lookup(&key(KeyCode::Char('0'), ALT)), None);
        assert_eq!(k.label(Action::New).as_deref(), Some("alt+n"));
        assert_eq!(k.label(Action::Jump).as_deref(), Some("alt+1…9"));
        assert_eq!(k.label(Action::Help).as_deref(), Some("alt+?"));
        assert_eq!(Config::default(), parse("", Path::new("/")).unwrap());
    }

    #[test]
    fn rebinding_replaces_an_actions_keys() {
        let c = parse("[keys]\nnew = \"ctrl+alt+t\"\ngrid = [\"alt+shift+g\", \"f5\"]\njump = \"ctrl+1..9\"\nquit = []\n", Path::new("/")).unwrap();
        let k = &c.keys;
        assert_eq!(k.lookup(&key(KeyCode::Char('t'), ALT | KeyModifiers::CONTROL)), Some((Action::New, 0)));
        assert_eq!(k.lookup(&key(KeyCode::Char('n'), ALT)), None, "the old key is free");
        assert_eq!(k.lookup(&key(KeyCode::Char('G'), ALT | KeyModifiers::SHIFT)), Some((Action::Grid, 0)));
        assert_eq!(k.lookup(&key(KeyCode::Char('G'), ALT)), Some((Action::Grid, 0)), "some terminals drop the shift flag");
        assert_eq!(k.lookup(&key(KeyCode::F(5), KeyModifiers::NONE)), Some((Action::Grid, 0)));
        assert_eq!(k.lookup(&key(KeyCode::Char('4'), KeyModifiers::CONTROL)), Some((Action::Jump, 3)));
        assert_eq!(k.lookup(&key(KeyCode::Char('q'), ALT)), None, "unbound");
        assert_eq!(k.label(Action::Quit), None);
        assert_eq!(k.label(Action::Grid).as_deref(), Some("alt+shift+g"));
        assert_eq!(k.label(Action::New).as_deref(), Some("ctrl+alt+t"));
        // Untouched actions keep their defaults.
        assert_eq!(k.lookup(&key(KeyCode::Char('a'), ALT)), Some((Action::Attention, 0)));
    }

    #[test]
    fn your_keys_take_them_from_defaults() {
        let c = parse("[keys]\nnew = \"alt+l\"\n", Path::new("/")).unwrap();
        assert_eq!(c.keys.lookup(&key(KeyCode::Char('l'), ALT)), Some((Action::New, 0)), "yours, not clone's default");
        assert_eq!(c.keys.label(Action::Clone), None, "clone goes without a key");
        let c = parse("[keys]\nnew = \"alt+a\"\n", Path::new("/")).unwrap();
        assert_eq!(c.keys.lookup(&key(KeyCode::Char('a'), ALT)), Some((Action::New, 0)));
        assert_eq!(c.keys.label(Action::Attention), None);
        assert_eq!(Keys::default().lookup(&key(KeyCode::Char('l'), ALT)), Some((Action::Clone, 0)));
        // Claude Code's alt+t (thinking) goes through to the pane.
        assert_eq!(Keys::default().lookup(&key(KeyCode::Char('t'), ALT)), None);
    }

    #[test]
    fn bad_keys_say_what_is_wrong() {
        let err = |s: &str| parse(s, Path::new("/")).unwrap_err();
        assert!(err("[keys]\nnew = \"alt+a\"\nattention = \"alt+a\"").contains("alt+a is bound to both new and attention"));
        assert!(err("[keys]\nnew = \"n\"").contains("alone would catch"));
        assert!(err("[keys]\nnew = \"shift+n\"").contains("alone would catch"));
        assert!(err("[keys]\nfoo = \"alt+x\"").contains("keys.foo: no such action"));
        assert!(err("[keys]\nnew = \"alt+banana\"").contains("unknown key 'banana'"));
        assert!(err("[keys]\nnew = \"hyper+n\"").contains("unknown modifier"));
        assert!(err("[keys]\nnew = \"cmd+n\"").contains("don't pass cmd"));
        assert!(err("[keys]\njump = \"alt+j\"").contains("jump takes a range"));
        assert!(err("[keys]\nnew = \"alt+1..9\"").contains("only jump takes a range"));
        assert!(err("[keys]\nnew = \"alt+shift+/\"").contains("write the character"));
        // A digit inside jump's range is taken.
        assert!(err("[keys]\nnew = \"alt+5\"").contains("bound to both new and jump"));
        // Unknown tables and fields, with the line.
        assert!(err("[keys]\nnew = \"alt+n\"\n\n[colours]\nx = 1").starts_with("line 4:"), "{}", err("[colours]\nx = 1"));
        assert!(err("[notify]\nloud = true").contains("loud"));
    }

    #[test]
    fn chords_parse_and_print() {
        for (spec, shown) in [("alt+n", "alt+n"), ("Alt+N", "alt+shift+n"), ("ctrl+alt+x", "ctrl+alt+x"), ("alt++", "alt++"), ("alt+plus", "alt++"), ("alt+space", "alt+space"), ("f12", "f12"), ("alt+pgdn", "alt+pagedown"), ("option+k", "alt+k"), ("ctrl+1..9", "ctrl+1…9"), ("ctrl+1…9", "ctrl+1…9")] {
            assert_eq!(label(&chord(spec).unwrap()), shown, "{spec}");
        }
    }

    #[test]
    fn new_agents_the_theme_and_restoring() {
        use crate::agent::Kind;
        let read = |text: &str| parse(text, Path::new("/"));
        let c = read("").unwrap();
        assert_eq!((c.new.agent, c.new.worktree, c.theme.panes, c.workspace.restore), (Some(Kind::Claude), false, true, Restore::Ask));
        let c = read("[new]\nagent = \"codex\"\nworktree = true\n[theme]\npanes = false\n[workspace]\nrestore = \"never\"\n").unwrap();
        assert_eq!((c.new.agent, c.new.worktree, c.theme.panes, c.workspace.restore), (Some(Kind::Codex), true, false, Restore::Never));
        assert!(!c.ui.nerd_font, "plain Unicode by default");
        assert!(read("[ui]\nnerd_font = true\n").unwrap().ui.nerd_font);
        assert!(read("[ui]\nnerd_fonts = true\n").is_err(), "a misspelling is a mistake");
        assert_eq!(c.ui.scrollback, 10_000, "10,000 lines by default");
        assert_eq!(read("[ui]\nscrollback = 2000\n").unwrap().ui.scrollback, 2000);
        assert_eq!(read("[ui]\nscrollback = 0\n").unwrap().ui.scrollback, 0, "none at all is fine");
        assert!(read("[ui]\nscrollback = -1\n").unwrap_err().contains("ui.scrollback: -1 is not"));
        assert!(read("[ui]\nscrollback = 100001\n").is_err(), "past Alacritty's limit");
        assert!(read("[ui]\nscrollback = \"lots\"\n").is_err());
        assert_eq!(read("[new]\nagent = \"last\"\n").unwrap().new.agent, None, "the one started last");
        assert!(read("[new]\nagent = \"gpt\"\n").unwrap_err().contains("not an agent (claude, codex"));
        assert!(read("[workspace]\nrestore = \"yes\"\n").unwrap_err().contains("ask, always or never"));
        assert_eq!(read("").unwrap().worktree.on_close, OnClose::Ask);
        assert_eq!(read("[worktree]\non_close = \"keep\"\n").unwrap().worktree.on_close, OnClose::Keep);
        assert!(read("[worktree]\non_close = \"remove\"\n").unwrap_err().contains("ask or keep"), "there's no remove");
        assert_eq!(read("").unwrap().session.idle_after, Some(std::time::Duration::from_secs(86400)), "a day by default");
        assert_eq!(read("[session]\nidle_after = \"8h\"\n").unwrap().session.idle_after, Some(std::time::Duration::from_secs(8 * 3600)));
        assert_eq!(read("[session]\nidle_after = \"off\"\n").unwrap().session.idle_after, None);
        assert!(read("[session]\nidle_after = \"soon\"\n").unwrap_err().contains("session.idle_after"));
        assert!(read("[theme]\nfile = \"x\"\n").is_err(), "unknown keys are mistakes, as everywhere");
    }

    #[test]
    fn the_forms_main_row() {
        use crate::agent::Kind;
        let kinds = |text: &str| parse(text, Path::new("/")).map(|c| c.new.kinds);
        assert_eq!(kinds("").unwrap(), [Kind::Claude, Kind::Codex, Kind::Shell, Kind::Custom]);
        assert_eq!(kinds("[new]\nkinds = [\"claude\", \"codex\", \"opencode\", \"shell\"]\n").unwrap(), [Kind::Claude, Kind::Codex, Kind::OpenCode, Kind::Shell]);
        assert_eq!(kinds("[new]\nkinds = [\"copilot\", \" grok \"]\n").unwrap(), [Kind::Copilot, Kind::Grok], "in your order");
        assert_eq!(kinds("[new]\nkinds = []\n").unwrap(), [], "all of them under more");
        let e = kinds("[new]\nkinds = [\"claude\", \"gpt\"]\n").unwrap_err();
        assert_eq!(e, "new.kinds: 'gpt' is not an agent (claude, codex, grok, opencode, cursor, copilot, muse, gemini, antigravity, amp, shell, custom)");
        assert_eq!(kinds("[new]\nkinds = [\"codex\", \"codex\"]\n").unwrap_err(), "new.kinds: 'codex' is named twice");
        assert!(kinds("[new]\nkinds = \"claude\"\n").unwrap_err().starts_with("line 2:"), "a list, not one name");
    }

    #[test]
    fn strip_colors() {
        let strip = |text: &str| parse(text, Path::new("/")).map(|c| c.strip);
        assert_eq!(strip("").unwrap(), Strip::default(), "the theme's red, readable text");
        assert_eq!(strip("[strip]\ncolor = \"#E0af68\"\ntext = \"#000\"\n").unwrap(), Strip { color: Some(Paint::Rgb(0xe0, 0xaf, 0x68)), text: Some(Paint::Rgb(0, 0, 0)) });
        assert_eq!(strip("[strip]\ncolor = \"Magenta\"\ntext = \"fg-bright\"\n").unwrap(), Strip { color: Some(Paint::Theme("magenta")), text: Some(Paint::Theme("fg_bright")) });
        for bad in ["pink", "#12345", "#ggg", "#1234567", ""] {
            let e = strip(&format!("[strip]\ncolor = \"{bad}\"\n")).unwrap_err();
            assert!(e.starts_with("strip.color: ") && e.contains("#rrggbb") && e.contains("magenta"), "{bad}: {e}");
        }
        assert!(strip("[strip]\ncolour = \"red\"\n").unwrap_err().contains("colour"));
    }

    #[test]
    fn notify_and_sound_settings() {
        let dir = std::env::temp_dir().join(format!("trix-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ding.wav"), b"RIFF").unwrap();
        let c = parse(
            "[notify]\non = [\"needs-you\"]\ndesktop = false\ncommand = \"ntfy publish 'my topic'\"\n[sound]\ndone = \"off\"\nneeds_you = \"ding.wav\"\nmute = [\"codex\", \"web\"]\n",
            &dir,
        )
        .unwrap();
        assert_eq!(c.notify, Notify { needs_you: true, done: false, desktop: false, bell: true, command: Some(vec!["ntfy".into(), "publish".into(), "my topic".into()]) });
        assert_eq!((c.sound.done.clone(), c.sound.needs_you.clone()), (Tone::Off, Tone::File(dir.join("ding.wav"))));
        assert!(c.sound.muted("codex", "api") && c.sound.muted("claude", "web") && !c.sound.muted("claude", "api"));
        let c = parse("[notify]\ncommand = [\"/bin/notify\", \"--urgent\"]\n", &dir).unwrap();
        assert_eq!(c.notify.command, Some(vec!["/bin/notify".into(), "--urgent".into()]));
        let err = |s: &str| parse(s, &dir).unwrap_err();
        assert!(err("[notify]\non = [\"finished\"]").contains("'finished' is not an event"));
        assert!(err("[notify]\ncommand = \"\"").contains("empty"));
        assert!(err("[sound]\ndone = \"nope.wav\"").contains("no file at"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn built_in_sounds() {
        let dir = std::env::temp_dir().join(format!("trix-config-sounds-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sound = |text: &str| parse(text, &dir).map(|c| c.sound);
        let d = Sound::default();
        assert_eq!((d.done, d.needs_you), (Tone::Builtin(Builtin::Chime), Tone::Off), "the defaults stay");
        let names: Vec<&str> = Builtin::ALL.iter().map(|b| b.name()).collect();
        assert_eq!(names, ["chime", "bell", "drop", "knock", "marimba"]);
        for b in Builtin::ALL {
            let s = sound(&format!("[sound]\ndone = \"{}\"\nneeds_you = \" {} \"\n", b.name(), b.name())).unwrap();
            assert_eq!((s.done, s.needs_you), (Tone::Builtin(b), Tone::Builtin(b)), "{}", b.name());
            // A WAV like the chime: 44.1 kHz, mono, 16-bit.
            let w = b.wav();
            assert!(w.starts_with(b"RIFF") && &w[8..16] == b"WAVEfmt ", "{}", b.name());
            assert_eq!((u16::from_le_bytes([w[22], w[23]]), u32::from_le_bytes([w[24], w[25], w[26], w[27]]), u16::from_le_bytes([w[34], w[35]])), (1, 44100, 16), "{}", b.name());
        }
        let s = sound("[sound]\ndone = \"marimba\"\nneeds_you = \"knock\"\n").unwrap();
        assert_eq!((s.done, s.needs_you), (Tone::Builtin(Builtin::Marimba), Tone::Builtin(Builtin::Knock)));
        assert!(sound("[sound]\ndone = \"Bell\"\n").is_err(), "names are lowercase, as written");
        // A file named like one is still the built-in one; its path is the file.
        std::fs::write(dir.join("bell"), b"RIFF").unwrap();
        assert_eq!(sound("[sound]\ndone = \"bell\"\n").unwrap().done, Tone::Builtin(Builtin::Bell));
        assert_eq!(sound("[sound]\ndone = \"./bell\"\n").unwrap().done, Tone::File(dir.join("./bell")));
        for off in ["off", "none", ""] {
            assert_eq!(sound(&format!("[sound]\ndone = \"{off}\"\n")).unwrap().done, Tone::Off);
        }
        // A name trix doesn't have is looked for as a file, and the error names trix's.
        let e = sound("[sound]\nneeds_you = \"marimbo\"\n").unwrap_err();
        assert!(e.starts_with("sound.needs_you: no file at ") && e.contains("marimbo") && e.contains("chime, bell, drop, knock, marimba") && e.contains("off"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn workspace_check_updates_setting() {
        let dir = Path::new("/nonexistent");
        assert!(parse("", dir).unwrap().workspace.check_updates, "enabled by default");
        assert!(!parse("[workspace]\ncheck_updates = false\n", dir).unwrap().workspace.check_updates);
        assert!(parse("[workspace]\ncheck_updates = true\n", dir).unwrap().workspace.check_updates);
    }
}
