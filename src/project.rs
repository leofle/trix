//! A project binds a dedicated session to a starting folder. The session owns
//! the agents, their numbers, hooks, events and restore file. Keep the binding
//! even with no agents, and never adopt an unrelated session's saved panes.
use std::path::{Path, PathBuf};

use crate::{app, session};

pub mod delete;

fn dir() -> PathBuf {
    crate::worktree::state_dir().join("projects")
}

pub fn is_project(name: &str) -> bool {
    name != session::DEFAULT && dir().join(name).is_symlink()
}

pub fn root(name: &str) -> Result<PathBuf, String> {
    check_name(name)?;
    let path = std::fs::read_link(dir().join(name)).map_err(|_| format!("no project '{name}'"))?;
    if !path.is_absolute() || !path.is_dir() {
        return Err(format!("project folder unavailable: {}", app::tilde(&path)));
    }
    Ok(path)
}

fn check_name(name: &str) -> Result<(), String> {
    if name == session::DEFAULT {
        return Err("default is reserved for the main workspace".into());
    }
    session::check_name(name).map_err(|e| e.replace("session name", "project name"))
}

pub fn list() -> Vec<(String, PathBuf)> {
    let mut items: Vec<_> = std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            check_name(&name).ok()?;
            Some((name, std::fs::read_link(e.path()).ok()?))
        })
        .collect();
    items.sort();
    items
}

pub fn create(name: &str, folder: &Path) -> Result<PathBuf, String> {
    check_name(name)?;
    if folder.as_os_str().is_empty() {
        return Err("choose a folder".into());
    }
    // Hold the session lock through registration so a server cannot start
    // between checking the name and making the project visible.
    let (_locks, served) = session::claim(Some(name));
    if is_project(name) || !served.is_empty() || crate::state::path_for(name).exists() || !crate::holder::discover(name).is_empty() {
        return Err(format!("a session or project named '{name}' already exists"));
    }
    std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", app::tilde(folder)))?;
    let path = folder.canonicalize().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir())
        .and_then(|_| std::os::unix::fs::symlink(&path, dir().join(name)))
        .map_err(|e| format!("can't register project '{name}': {e}"))?;
    Ok(path)
}

/// Layouts and triage cases also contain agent names and conversations.
pub fn scoped(base: PathBuf) -> PathBuf {
    let name = session::name();
    if is_project(name) { base.join("projects").join(name) } else { base }
}

/// Project panes stay in their own session. Ordinary panes can still work
/// with other ordinary sessions. A terminal outside trix can manage them all.
pub fn crosses(from: &str, to: &str) -> bool {
    from != to && (is_project(from) || is_project(to))
}

/// Resolve commands from panes even when the agent drops the Trix variables.
/// The server checks the peer separately, including for older clients.
pub fn caller() -> Option<String> {
    let claimed = std::env::var("TRIX_SESSION")
        .ok()
        .filter(|s| session::check_name(s).is_ok() && std::env::var_os("TRIX_AGENT_ID").is_some());
    if dir().is_dir()
        && let Some(hash) = crate::control::pane_hash(std::process::id())
        && let Some(s) = session::candidates()
            .into_iter()
            .find(|s| crate::hooks::short_hash(s) == hash)
            .or_else(|| list().into_iter().map(|(s, _)| s).find(|s| crate::hooks::short_hash(s) == hash))
    {
        return Some(s);
    }
    claimed
}

/// Use the peer's holder, independent of the client-supplied agent number.
/// Older clients can request other sessions without passing their pane id.
pub fn foreign_peer(pid: u32, target: &str) -> bool {
    if !dir().is_dir() {
        return false;
    }
    if let Some(hash) = crate::control::pane_hash(pid) {
        return hash != crate::hooks::short_hash(target) && (is_project(target) || list().iter().any(|(s, _)| crate::hooks::short_hash(s) == hash));
    }
    // A pane started directly when its holder couldn't start still leads
    // its own process session. Read the original pane environment if available.
    let Some(env) = crate::platform::session_of(pid).and_then(crate::platform::env_of) else {
        return false;
    };
    let local = env
        .iter()
        .any(|(k, v)| k == "TRIX_SOCKET" && Path::new(v).parent().is_some_and(|d| crate::hooks::socket_dirs().iter().any(|p| p == d)));
    local
        && env
            .iter()
            .any(|(k, v)| k == "TRIX_SESSION" && v.to_str().is_some_and(|s| session::check_name(s).is_ok() && crosses(s, target)))
}

/// Handle `trix project …` before selecting the session. Opening continues
/// through the usual attach/start path, including optional agent kinds.
pub fn command(args: &mut Vec<String>) -> Result<Option<String>, String> {
    match args.get(1).map(String::as_str) {
        Some("ls" | "list") if args.len() == 2 => {
            for (name, path) in list() {
                println!("{name}\t{}", crate::hooks::printable(&app::tilde(&path)));
            }
        }
        Some("create") if (3..=4).contains(&args.len()) => {
            let name = &args[2];
            let folder = args.get(3).map_or_else(|| PathBuf::from(name), |s| app::expand(s));
            let path = create(name, &folder)?;
            println!("created {name} in {} · trix project open {name}", app::tilde(&path));
        }
        Some("delete") if args.len() == 3 || (args.len() == 4 && args[3] == "--files") => {
            let mut plan = delete::Plan::new(&args[2])?;
            plan.files = args.len() == 4;
            plan.check()?;
            eprintln!("Delete project '{}' and stop all its agents? This cannot be undone.", plan.name);
            eprintln!("Removes saved agents, missions, layouts, cases and clean project worktrees (including ignored files and merged branches).");
            eprintln!("Dirty or shared worktrees stay. Folder {}", crate::hooks::printable(&plan.folder.display().to_string()));
            if plan.files {
                eprintln!("WARNING! Permanently delete the entire folder, including local Git history and uncommitted files.");
            } else {
                eprintln!("The project folder will be kept.");
            }
            eprintln!("Type '{}' to confirm, anything else to cancel.", plan.confirmation());
            let mut input = String::new();
            std::io::stdin().read_line(&mut input).map_err(|e| e.to_string())?;
            if input.trim_end_matches(['\r', '\n']) != plan.confirmation() {
                return Err("deletion cancelled".into());
            }
            println!("{}", plan.execute()?.message);
        }
        Some("open") if args.len() >= 3 => {
            let name = args[2].clone();
            root(&name)?;
            if args[3..]
                .iter()
                .any(|arg| !matches!(arg.as_str(), "sh" | "agy" | "cursor-agent") && crate::agent::Kind::from_label(arg).is_none())
            {
                return Err("project open takes a project name and optional agent kinds".into());
            }
            args.drain(..3);
            return Ok(Some(name));
        }
        _ => return Err("use trix project create NAME [DIR], trix project open NAME [AGENT…], trix project delete NAME [--files], or trix project ls".into()),
    }
    Ok(None)
}
