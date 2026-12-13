//! Project deletion shares the normal server shutdown and worktree cleanup
//! paths. A project's starting directory alone never establishes ownership.
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::{app, holder, hooks, offer, session, state, worktree};

type Identity = (u64, u64);

fn identity(path: &Path) -> Option<Identity> {
    let m = fs::symlink_metadata(path).ok()?;
    Some((m.dev(), m.ino()))
}

fn stamp(path: &Path) -> Option<(Identity, i64, i64)> {
    let m = fs::symlink_metadata(path).ok()?;
    Some(((m.dev(), m.ino()), m.ctime(), m.ctime_nsec()))
}

fn trees(name: &str) -> PathBuf {
    worktree::state_dir().join("project-worktrees").join(name)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Tree {
    path: PathBuf,
    id: Identity,
    git: (Identity, i64, i64),
}

/// Record only freshly created worktrees, including those outside the project
/// folder. Closing the last agent must not lose this association.
pub fn track_tree(path: &Path) {
    let name = session::name();
    if !super::is_project(name) {
        return;
    }
    let (Some(id), Some(git)) = (identity(path), stamp(&path.join(".git"))) else { return };
    let file = trees(name).join(format!("{}.json", hooks::short_hash(&path.to_string_lossy())));
    let tree = Tree { path: path.to_owned(), id, git };
    if let Err(e) = serde_json::to_vec(&tree).map_err(std::io::Error::other).and_then(|bytes| state::write_atomic(&file, &bytes)) {
        eprintln!("trix: couldn't record project worktree {}: {e}", path.display());
    }
}

fn occupancy(name: &str) -> impl Fn(&Path) -> bool {
    let roots = super::list();
    let occupied = worktree::occupancy_except(name);
    move |path| roots.iter().any(|(other, p)| other != name && p.starts_with(path)) || occupied(path)
}

impl Tree {
    fn remove(&self, project: &Plan, occupied: &dyn Fn(&Path) -> bool) -> Result<(), String> {
        let path = &self.path;
        if !path.try_exists().map_err(|e| e.to_string())? {
            return Ok(());
        }
        let unchanged = || identity(path) == Some(self.id) && stamp(&path.join(".git")) == Some(self.git) && path.canonicalize().is_ok_and(|p| p == *path);
        if !unchanged() || project.folder.starts_with(path) || !app::is_git_worktree(path) {
            return Err("changed or used as the project folder".into());
        }
        let users = |in_use| if in_use { vec!["another workspace".into()] } else { Vec::new() };
        let found = offer::look(path, || users(occupied(path))).ok_or("unrecognized checkout")?;
        if path.parent() != Some(found.main.join(".trix/worktrees").as_path()) || !unchanged() {
            return Err("worktree moved".into());
        }
        if let offer::Verdict::Stays(why) = found.verdict {
            return Err(why);
        }
        // The batch can be stale. Check the tree and other sessions again
        // just before removing this one, even if the first pass was clear.
        offer::remove(&found, || users(occupancy(&project.name)(path) || !unchanged())).map(|_| ())
    }
}

pub struct Plan {
    pub name: String,
    pub folder: PathBuf,
    pub files: bool,
    link: (Identity, i64, i64),
    folder_id: Option<Identity>,
}

pub struct Report {
    pub message: String,
    pub kept: bool,
}

impl Plan {
    pub fn confirmation(&self) -> String {
        if self.files { format!("delete {}", self.name) } else { self.name.clone() }
    }

    pub fn new(name: &str) -> Result<Self, String> {
        super::check_name(name)?;
        let path = super::dir().join(name);
        let link = stamp(&path).ok_or_else(|| format!("no project '{name}'"))?;
        let folder = fs::read_link(path).map_err(|_| "invalid project registration")?;
        Ok(Self { name: name.into(), files: false, link, folder_id: identity(&folder), folder })
    }

    pub fn check(&self) -> Result<(), String> {
        let now = Self::new(&self.name)?;
        if now.link != self.link || now.folder != self.folder {
            return Err("project changed, reopen the project list".into());
        }
        if self.files {
            self.check_folder()?;
        }
        Ok(())
    }

    fn check_folder(&self) -> Result<(), String> {
        let root = &self.folder;
        let home = std::env::var_os("HOME").map(PathBuf::from).ok_or("no home directory")?.canonicalize().map_err(|e| e.to_string())?;
        let m = fs::symlink_metadata(root).map_err(|e| e.to_string())?;
        let internal = [worktree::state_dir(), state::xdg_dir("XDG_CONFIG_HOME", ".config").join("trix"), hooks::runtime_dir()];
        let protected = [home, std::env::temp_dir()];
        if !m.is_dir()
            || m.uid() != unsafe { libc::getuid() }
            || root.parent().and_then(Path::parent).is_none()
            || Some((m.dev(), m.ino())) != self.folder_id
            || root.canonicalize().as_ref().ok() != Some(root)
            || protected.iter().any(|p| p.starts_with(root) || p.canonicalize().is_ok_and(|p| p.starts_with(root)))
            || internal.iter().any(|p| {
                let p = p.canonicalize().unwrap_or_else(|_| p.clone());
                p.starts_with(root) || root.starts_with(p)
            })
            || worktree::managed_root(root).is_some()
            || root.join(".git").is_file()
            || root.components().any(|c| c.as_os_str() == ".git")
        {
            return Err("protected or changed project folder, choose Keep files".into());
        }
        Ok(())
    }

    /// CLI or a different project's server. Wait for the target's usual kill
    /// handshake, then take its lock before touching the restore file.
    pub fn execute(&self) -> Result<Report, String> {
        let _guard = self.begin()?;
        session::send_once(&self.name, &session::ClientMsg::Kill)?;
        holder::kill_orphans(Some(&self.name));
        let (_locks, served) = session::claim(Some(&self.name));
        if !served.is_empty() {
            return Err("project still running, try again".into());
        }
        self.finish()
    }

    pub fn begin(&self) -> Result<fs::File, String> {
        let guard = session::lock_at(&hooks::runtime_dir().join(format!("delete-{}.lock", self.name)))
            .map_err(|e| e.to_string())?
            .ok_or("project deletion already in progress")?;
        self.check()?;
        if self.files && occupancy(&self.name)(&self.folder) {
            return Err("folder in use by another workspace, choose Keep files".into());
        }
        Ok(guard)
    }

    /// The caller holds the session lock and all agents have stopped.
    pub fn finish(&self) -> Result<Report, String> {
        self.check()?;
        let name = &self.name;
        if !holder::discover(name).is_empty() {
            return Err("some agents are still stopping, try again".into());
        }
        let state = worktree::state_dir();
        let data =
            [crate::mission::dir(name), state.join("cases/projects").join(name), state::xdg_dir("XDG_CONFIG_HOME", ".config").join("trix/layouts/projects").join(name), trees(name)];
        for path in &data {
            if path.ancestors().take(3).any(Path::is_symlink) {
                return Err(format!("unexpected symlink at {}", path.display()));
            }
        }

        let mut kept = Vec::new();
        let records = trees(name);
        if records.try_exists().map_err(|e| e.to_string())? {
            let occupied = occupancy(name);
            for entry in fs::read_dir(&records).map_err(|e| e.to_string())? {
                let file = entry.map_err(|e| e.to_string())?.path();
                if file.extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                let tree: Tree = serde_json::from_slice(&fs::read(file).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                if let Err(why) = tree.remove(self, &occupied) {
                    kept.push(format!("{} ({why})", app::tilde(&tree.path)));
                }
            }
        }
        if self.files {
            if !kept.is_empty() {
                return Err(format!("project kept, check worktree {}", kept[0]));
            }
            self.check()?;
            if occupancy(name)(&self.folder) {
                return Err("project kept, folder in use".into());
            }
            // Never let recursive deletion bypass git's refusal to remove a
            // worktree, or strand a linked checkout in another directory.
            check_contents(&self.folder).map_err(|e| format!("project kept, {e}"))?;
            self.check()?;
            fs::remove_dir_all(&self.folder).map_err(|e| format!("removing project files: {e}"))?;
        }
        for path in &data {
            if let Err(e) = fs::remove_dir_all(path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(format!("{}: {e}", path.display()));
            }
        }
        if let Err(e) = fs::remove_file(state::path_for(name))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("removing saved agents: {e}"));
        }
        worktree::release_session(name);
        let _ = fs::remove_file(hooks::runtime_dir().join(format!("server-{name}.log")));
        fs::remove_file(super::dir().join(name)).map_err(|e| e.to_string())?;
        let message = if kept.is_empty() {
            format!("deleted project {name}")
        } else {
            format!("deleted {name} · kept {} worktree(s) · {}", kept.len(), kept.join(", "))
        };
        Ok(Report { message: hooks::printable(&message), kept: !kept.is_empty() })
    }
}

/// Check real directories only. Symlinks are removed as links.
fn check_contents(root: &Path) -> std::io::Result<()> {
    let device = root.parent().unwrap().metadata()?.dev();
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        if dir.symlink_metadata()?.dev() != device {
            return Err(std::io::Error::other("folder contains a mount point"));
        }
        for e in fs::read_dir(&dir)? {
            let e = e?;
            let path = e.path();
            let kind = e.file_type()?;
            if (e.file_name() == ".git" && (dir != root || !kind.is_dir()))
                || ((path.ends_with(".git/worktrees") || path.ends_with(".trix/worktrees")) && (!kind.is_dir() || fs::read_dir(&path)?.next().is_some()))
            {
                return Err(std::io::Error::other("folder contains another repository or linked worktree"));
            }
            if kind.is_dir() {
                todo.push(path);
            }
        }
    }
    Ok(())
}
