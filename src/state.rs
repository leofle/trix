//! Session restore: what the workspace looked like, kept on disk so a new
//! server (after `trix kill`, alt+q, a crash or a reboot) can bring it back.
//!
//! Lives under `$XDG_STATE_HOME/trix` (default `~/.local/state/trix`), not in
//! the runtime dir, because that one is wiped on reboot. Claude and Codex
//! agents keep the id of the conversation they were in, so restoring resumes
//! that exact conversation instead of the most recent one.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SavedAgent {
    pub kind: String,
    pub name: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub command: Option<String>,
    /// Claude `session_id` / Codex `thread-id`.
    #[serde(default)]
    pub session: Option<String>,
    /// Pinned to the top of the list.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// A clone's: what its conversation has of the one it was forked from,
    /// spent by the original (`Agent::inherited`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inherited: Vec<(crate::usage::Bucket, crate::usage::Tokens)>,
    /// A clone's: the name its clones are numbered after (`Agent::family`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Saved {
    pub version: u32,
    #[serde(default)]
    pub focus: usize,
    pub agents: Vec<SavedAgent>,
    /// The grid was on (alt+g), so it comes back on with the agents.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub grid: bool,
}

impl Saved {
    pub fn new(focus: usize, agents: Vec<SavedAgent>) -> Saved {
        Saved { version: VERSION, focus, agents, grid: false }
    }

    /// One line for the restore prompt, e.g. "3 agents · 2 conversations resume".
    pub fn summary(&self) -> String {
        let n = self.agents.len();
        let resumable = self.agents.iter().filter(|a| a.session.is_some()).count();
        let mut s = format!("{n} agent{} from your last session", if n == 1 { "" } else { "s" });
        if resumable > 0 {
            s.push_str(&format!(" · {resumable} conversation{} resume", if resumable == 1 { "" } else { "s" }));
        }
        s
    }
}

fn dir() -> PathBuf {
    xdg_dir("XDG_STATE_HOME", ".local/state").join("trix")
}

/// An XDG base folder: `$var` when it's an absolute path, else `~/<fallback>`.
pub fn xdg_dir(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(fallback))
}

/// Write `bytes` to `path` through a temporary file and a rename, so a crash
/// mid-write never leaves half a file. Creates the folder; a failed write
/// leaves no temporary file behind.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    // Two writers in one process (the usage thread and the UI both store
    // prefs) must not share a temporary file.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    tmp.push(format!(".{}.{}", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let tmp = PathBuf::from(tmp);
    let res = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// `write_atomic` through a symlink: a config file linked from a dotfiles
/// checkout stays linked, and the checkout gets the change.
pub fn write_through(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let linked = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let real = if linked { std::fs::canonicalize(path)? } else { path.to_path_buf() };
    write_atomic(&real, bytes)
}

/// One file per session; the default one keeps the original name.
pub fn path() -> PathBuf {
    path_for(crate::session::name())
}

/// `session`'s saved workspace, whichever session this is.
pub fn path_for(session: &str) -> PathBuf {
    path_in(&dir(), session)
}

pub(crate) fn path_in(dir: &Path, session: &str) -> PathBuf {
    if session == crate::session::DEFAULT { dir.join("workspace.json") } else { dir.join(format!("workspace-{session}.json")) }
}

pub fn saved_count(session: &str) -> Option<usize> {
    load_from(&path_for(session)).map(|saved| saved.agents.len())
}

pub fn load() -> Option<Saved> {
    load_from(&path())
}

/// Every session's saved workspace with agents in it, running or not,
/// default first: what each would bring back.
pub fn saved_workspaces() -> Vec<(String, Saved)> {
    saved_workspaces_in(&dir())
}

/// Forget `session`'s saved workspace, in `dir`, after `ask` says yes to
/// what it would drop: so it stops holding its worktrees. Refused while its
/// server runs (`served`; it would save it again as it stops) or agents a
/// server that died left running (`holders`) are still about. What was
/// done, or why not.
pub fn forget_in(dir: &Path, session: &str, served: bool, holders: usize, ask: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
    let trix = crate::idle::trix_for(session);
    if served {
        return Err(format!("session {session} is running: stop it first (`trix kill -s {session}`), which saves its workspace, then forget that"));
    }
    if holders > 0 {
        let (are, them) = if holders == 1 { ("agent is", "it") } else { ("agents are", "them") };
        return Err(format!("session {session} has {holders} {are} still running from a server that died: `{trix}` picks {them} up, `trix kill -s {session}` stops {them}"));
    }
    let path = path_in(dir, session);
    if !path.exists() {
        return Err(format!("session {session} has no saved workspace"));
    }
    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| std::time::SystemTime::now().duration_since(t).ok());
    let age = age.map(|a| format!(", saved {} ago", crate::idle::coarse(a))).unwrap_or_default();
    let what = match load_from(&path) {
        Some(saved) => {
            let n = saved.agents.len();
            let mut what = format!("session {session}'s saved workspace{age}: {n} agent{}\n", if n == 1 { "" } else { "s" });
            let w = saved.agents.iter().map(|a| a.name.chars().count()).max().unwrap_or(0);
            for a in &saved.agents {
                let gone = if a.cwd.is_dir() { "" } else { " (folder gone)" };
                what.push_str(&format!("  {:<w$}  {:<8}  {}{gone}\n", crate::hooks::printable(&a.name), crate::hooks::printable(&a.kind), crate::hooks::printable(&crate::app::tilde(&a.cwd))));
            }
            what
        }
        None => format!("session {session}'s saved workspace{age}, which this trix can't read\n"),
    };
    if !ask(&what) {
        return Err(format!("kept session {session}'s saved workspace"));
    }
    std::fs::remove_file(&path).map_err(|e| format!("couldn't remove {}: {e}", path.display()))?;
    Ok(format!("forgot session {session}'s saved workspace: `{trix}` now starts it empty"))
}

pub fn forget(session: &str, served: bool, holders: usize, ask: &mut dyn FnMut(&str) -> bool) -> Result<String, String> {
    forget_in(&dir(), session, served, holders, ask)
}

pub(crate) fn saved_workspaces_in(dir: &Path) -> Vec<(String, Saved)> {
    saved_sessions_in(dir).into_iter().filter_map(|s| Some((s.clone(), load_from(&path_in(dir, &s))?))).collect()
}

fn saved_sessions_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let stem = file.strip_suffix(".json")?;
            if stem == "workspace" {
                return Some(crate::session::DEFAULT.to_string());
            }
            let n = stem.strip_prefix("workspace-")?;
            crate::session::check_name(n).is_ok().then(|| n.to_string())
        })
        .collect();
    names.sort_by(|a, b| (a != crate::session::DEFAULT, a).cmp(&(b != crate::session::DEFAULT, b)));
    names
}

fn load_from(path: &Path) -> Option<Saved> {
    let text = std::fs::read_to_string(path).ok()?;
    let saved: Saved = serde_json::from_str(&text).ok()?;
    (saved.version == VERSION && !saved.agents.is_empty()).then_some(saved)
}

/// Write atomically, so a crash mid-write never leaves half a file. An empty
/// workspace removes the file: there is nothing to offer next time.
pub fn store(saved: &Saved) -> std::io::Result<()> {
    // A test's empty workspace would remove the developer's saved one.
    if cfg!(test) {
        return Ok(());
    }
    store_at(&path(), saved)
}

fn store_at(path: &Path, saved: &Saved) -> std::io::Result<()> {
    if saved.agents.is_empty() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    write_atomic(path, &serde_json::to_vec_pretty(saved)?)
}

/// How you like trix to look, whatever the session or workspace. Kept apart
/// from the saved workspace, which is per session, only read when you
/// restore, and gone when the workspace is empty.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Prefs {
    /// alt+m: the narrow sidebar.
    #[serde(default)]
    pub sidebar_mini: bool,
    /// alt+m once more: narrower still, only each agent's number and state.
    #[serde(default)]
    pub sidebar_icons: bool,
    /// alt+c: one-line sidebar cards.
    #[serde(default)]
    pub sidebar_compact: bool,
    /// The kind of agent started last from alt+n, for `[new] agent = "last"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_agent: Option<String>,
    /// The folders agents were started in from alt+n, the latest first: the
    /// form's Folder field proposes them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_dirs: Vec<String>,
    /// Claude context windows learned per model (see usage.rs).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub context_windows: std::collections::BTreeMap<String, u64>,
    /// Update version the user chose to skip from the update prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_update: Option<String>,
}

impl Prefs {
    /// An agent was started in `dir`: it goes to the front of the recent
    /// folders, which keep the last `RECENT_DIRS`.
    pub fn used_dir(&mut self, dir: &Path) {
        const RECENT_DIRS: usize = 12;
        let dir = dir.display().to_string();
        self.recent_dirs.retain(|d| *d != dir);
        self.recent_dirs.insert(0, dir);
        self.recent_dirs.truncate(RECENT_DIRS);
    }
}

fn prefs_path() -> PathBuf {
    dir().join("prefs.json")
}

pub fn load_prefs() -> Prefs {
    // Nor read them: tests start from the defaults, whatever this machine has.
    if cfg!(test) {
        return Prefs::default();
    }
    load_prefs_from(&prefs_path())
}

fn load_prefs_from(path: &Path) -> Prefs {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn store_prefs_at(path: &Path, prefs: &Prefs) -> std::io::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(prefs)?)
}

/// Holds the preferences file lock across threads and sessions until dropped.
struct PrefsLock(std::fs::File);

impl PrefsLock {
    fn take(path: &Path) -> std::io::Result<PrefsLock> {
        use std::os::fd::AsRawFd;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lock_path = path.with_extension("lock");
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(lock_path)?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(PrefsLock(f))
    }
}

impl Drop for PrefsLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Read-modify-write `prefs.json` under an exclusive `flock`, so concurrent
/// updates across threads (e.g. usage context-window learning) and sessions
/// never clobber each other. Skips writing when `f` makes no change.
pub fn update_prefs(f: impl FnOnce(&mut Prefs)) -> std::io::Result<()> {
    if cfg!(test) {
        return Ok(());
    }
    update_prefs_at(&prefs_path(), f)
}

fn update_prefs_at(path: &Path, f: impl FnOnce(&mut Prefs)) -> std::io::Result<()> {
    let _lock = PrefsLock::take(path)?;
    let before = load_prefs_from(path);
    let mut after = before.clone();
    f(&mut after);
    if after == before {
        return Ok(());
    }
    store_prefs_at(path, &after)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn tmp() -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!("trix-test-state-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn forgetting_a_saved_workspace_is_refused_while_it_could_come_back_and_asks_first() {
        let d = tmp();
        let path = path_in(&d, "sidebar");
        store_at(&path, &Saved::new(0, vec![SavedAgent { cwd: d.join("gone/trix-2"), ..agent("claude", "trix-2", None) }])).unwrap();
        let mut never = |_: &str| -> bool { panic!("not asked") };
        assert!(forget_in(&d, "sidebar", true, 0, &mut never).unwrap_err().contains("is running"));
        assert!(forget_in(&d, "sidebar", false, 2, &mut never).unwrap_err().contains("2 agents are still running"));
        assert!(forget_in(&d, "home", false, 0, &mut never).unwrap_err().contains("no saved workspace"));
        assert!(path.exists(), "nothing was dropped");
        let mut shown = String::new();
        let mut no = |what: &str| {
            shown = what.to_string();
            false
        };
        assert!(forget_in(&d, "sidebar", false, 0, &mut no).unwrap_err().starts_with("kept"), "the default is no");
        assert!(shown.starts_with("session sidebar's saved workspace, saved ") && shown.contains("1 agent\n") && shown.contains("trix-2") && shown.contains("(folder gone)"), "{shown}");
        assert!(path.exists());
        // --yes: asked, and yes.
        let said = forget_in(&d, "sidebar", false, 0, &mut |_| true).unwrap();
        assert!(said.contains("`trix -s sidebar` now starts it empty"), "{said}");
        assert!(!path.exists());
        assert!(saved_workspaces_in(&d).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    fn agent(kind: &str, name: &str, session: Option<&str>) -> SavedAgent {
        SavedAgent { kind: kind.into(), name: name.into(), cwd: "/tmp".into(), command: None, session: session.map(Into::into), pinned: false, inherited: Vec::new(), family: None }
    }

    #[test]
    fn summary_counts_agents_and_conversations() {
        assert_eq!(Saved::new(0, vec![agent("shell", "s", None)]).summary(), "1 agent from your last session");
        assert_eq!(
            Saved::new(0, vec![agent("claude", "a", Some("x")), agent("shell", "s", None)]).summary(),
            "2 agents from your last session · 1 conversation resume"
        );
        assert_eq!(
            Saved::new(0, vec![agent("claude", "a", Some("x")), agent("codex", "b", Some("y")), agent("shell", "s", None)]).summary(),
            "3 agents from your last session · 2 conversations resume"
        );
    }

    #[test]
    fn store_then_load() {
        let dir = tmp();
        let path = dir.join("nested/workspace.json");
        let mut custom = agent("custom", "dev", None);
        custom.command = Some("npm run dev".into());
        let mut saved = Saved::new(1, vec![agent("claude", "web", Some("abc")), custom]);
        store_at(&path, &saved).unwrap();
        assert_eq!(load_from(&path), Some(saved.clone()));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("grid"), "focus view: left out");
        saved.grid = true;
        store_at(&path, &saved).unwrap();
        assert_eq!(load_from(&path), Some(saved));
        // Written atomically: no temp file left next to it.
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, ["workspace.json"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_workspace_removes_the_file() {
        let dir = tmp();
        let path = dir.join("workspace.json");
        store_at(&path, &Saved::new(0, vec![agent("shell", "s", None)])).unwrap();
        assert!(path.exists());
        store_at(&path, &Saved::new(0, vec![])).unwrap();
        assert!(!path.exists());
        // And again, with nothing there to remove.
        store_at(&path, &Saved::new(0, vec![])).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unusable_files_load_as_nothing() {
        let dir = tmp();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("workspace.json");
        assert_eq!(load_from(&path), None, "missing");
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(load_from(&path), None, "garbage");
        std::fs::write(&path, r#"{"version":99,"agents":[{"kind":"shell","name":"s","cwd":"/"}]}"#).unwrap();
        assert_eq!(load_from(&path), None, "other version");
        std::fs::write(&path, r#"{"version":1,"agents":[]}"#).unwrap();
        assert_eq!(load_from(&path), None, "no agents");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn write_atomic_leaves_no_temporary_file() {
        let dir = tmp();
        let path = dir.join("sub/file.json");
        write_atomic(&path, b"one").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one", "creates the folder");
        write_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        // Renaming over a non-empty folder fails after the write succeeded.
        let blocked = dir.join("blocked");
        std::fs::create_dir_all(blocked.join("inside")).unwrap();
        assert!(write_atomic(&blocked, b"x").is_err());
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 2, "only sub/ and blocked/: {left:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recent_folders_keep_the_latest_first_and_each_once() {
        let mut prefs = Prefs::default();
        for d in ["/a", "/b", "/a"] {
            prefs.used_dir(Path::new(d));
        }
        assert_eq!(prefs.recent_dirs, ["/a", "/b"]);
        for n in 0..20 {
            prefs.used_dir(Path::new(&format!("/dir{n}")));
        }
        assert_eq!(prefs.recent_dirs.len(), 12, "the oldest drop off");
        assert_eq!(prefs.recent_dirs[0], "/dir19");
    }

    #[test]
    fn prefs_round_trip_and_default() {
        let dir = tmp();
        let path = dir.join("prefs.json");
        assert_eq!(load_prefs_from(&path), Prefs::default(), "no file yet: full sidebar");
        store_prefs_at(&path, &Prefs { sidebar_mini: true, ..Prefs::default() }).unwrap();
        assert!(load_prefs_from(&path).sidebar_mini);
        store_prefs_at(&path, &Prefs { sidebar_mini: false, ..Prefs::default() }).unwrap();
        assert!(!load_prefs_from(&path).sidebar_mini);
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(load_prefs_from(&path), Prefs::default(), "older file without the field");
        std::fs::write(&path, r#"{"sidebar_mini":true,"from_a_newer_trix":1}"#).unwrap();
        assert!(load_prefs_from(&path).sidebar_mini, "unknown fields don't throw the rest away");
        let mut learned = Prefs::default();
        learned.context_windows.insert("claude-opus-5-5".into(), 1_000_000);
        learned.skipped_update = Some("1.9.0".into());
        store_prefs_at(&path, &learned).unwrap();
        assert_eq!(load_prefs_from(&path), learned, "learned context windows and skipped update are kept");
        store_prefs_at(&path, &Prefs::default()).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("context_windows") && !raw.contains("skipped_update"), "and left out when unset");
        std::fs::write(&path, "garbage").unwrap();
        assert_eq!(load_prefs_from(&path), Prefs::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_update_prefs_preserves_all_fields() {
        let dir = tmp();
        let path = dir.join("prefs.json");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let p = path.clone();
                std::thread::spawn(move || {
                    for j in 0..5 {
                        update_prefs_at(&p, |prefs| {
                            prefs.context_windows.insert(format!("model-{i}-{j}"), 200_000 + i * 10 + j);
                            if i == 0 {
                                prefs.sidebar_mini = true;
                            }
                            if i == 1 {
                                prefs.sidebar_compact = true;
                            }
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let got = load_prefs_from(&path);
        assert!(got.sidebar_mini && got.sidebar_compact);
        assert_eq!(got.context_windows.len(), 40, "no concurrent update may be clobbered");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn optional_fields_default() {
        let dir = tmp();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("workspace.json");
        std::fs::write(&path, r#"{"version":1,"agents":[{"kind":"shell","name":"s","cwd":"/"}]}"#).unwrap();
        let saved = load_from(&path).unwrap();
        assert_eq!(saved.focus, 0);
        assert!(!saved.grid, "a file from before the grid was saved");
        assert_eq!(saved.agents[0].command, None);
        assert_eq!(saved.agents[0].session, None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
