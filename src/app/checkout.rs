//! Worktree launches share a single preparation queue per workspace. Git,
//! peer queries and setup copies run off the event loop. Only the loop can
//! approve a setup, start a pane or send the caller its final reply.
use super::*;
use crate::control::{self, Reply};
use crate::worktree::{self, RepoConfig};
use std::collections::VecDeque;
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;

#[derive(Clone, PartialEq)]
pub(crate) enum Destination {
    Direct(PathBuf),
    Worktree { path: PathBuf, branch: String, reused: bool },
}

fn inspect(root: &Path, name: &str) -> Result<Destination, String> {
    let (path, mut branch) = worktree_target(root, name);
    let reused = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("Cannot check destination: {e}")),
        Ok(meta) => {
            if !meta.is_dir() || !is_git_worktree(&path) || main_checkout(&path).as_deref() != Some(root) {
                return Err("Destination is not a worktree of this repo · pick another name".into());
            }
            // The user may have switched branches since creating this tree.
            branch = git(&path, &["symbolic-ref", "--short", "-q", "HEAD"])
                .or_else(|| git(&path, &["rev-parse", "--short", "HEAD"]).map(|id| format!("detached at {id}")))
                .ok_or("Cannot read the existing checkout's branch")?;
            true
        }
    };
    Ok(Destination::Worktree { path, branch, reused })
}

/// Keep one Git lookup in flight per form. Its result belongs to these
/// inputs only, even if a paste, click or resize beats the next frame.
pub(super) struct Preview {
    dir: PathBuf,
    name: Option<String>,
    result: Arc<OnceLock<Result<Destination, String>>>,
}

impl NewForm {
    fn preview_key(&self) -> (PathBuf, Option<String>) {
        (self.folders.resolve(&self.dir.text), self.worktree.then(|| slug(self.name.text.trim())))
    }

    pub(crate) fn destination(&self) -> Option<&Result<Destination, String>> {
        let p = self.preview.as_ref()?;
        let (dir, name) = self.preview_key();
        if p.dir != dir || p.name != name {
            return None;
        }
        p.result.get()
    }
}

impl App {
    pub(crate) fn refresh_preview(&mut self) {
        let Some(Modal::New(form)) = &mut self.modal else { return };
        let (dir, name) = form.preview_key();
        if form.preview.as_ref().is_some_and(|p| p.result.get().is_none() || (p.dir == dir && p.name == name)) {
            return;
        }
        let result = Arc::new(OnceLock::new());
        form.preview = Some(Box::new(Preview { dir: dir.clone(), name: name.clone(), result: result.clone() }));
        let Some(name) = name else {
            let _ = result.set(Ok(Destination::Direct(dir)));
            return;
        };
        let lookup = move || {
            let dir = if dir.is_dir() { dir } else { worktree_repo(&dir).ok_or("Worktree needs an existing Git folder")? };
            inspect(&main_checkout(&dir).ok_or("Worktree needs a Git repository")?, &name)
        };
        if cfg!(test) {
            let _ = result.set(lookup());
            return;
        }
        let tx = self.sender();
        let ready = result.clone();
        if let Err(e) = std::thread::Builder::new().name("trix-preview".into()).spawn(move || {
            let _ = ready.set(lookup());
            let _ = tx.send(AppEvent::PreviewReady);
        }) {
            let _ = result.set(Err(format!("Cannot check destination: {e}")));
        }
    }
}

pub(crate) enum Origin {
    Form(Box<NewForm>, PathBuf),
    Cli(UnixStream, Option<String>),
    Mission(crate::mission::Launch),
}

struct Job {
    spec: Spawn,
    origin: Origin,
    path: Arc<OnceLock<PathBuf>>,
}

#[derive(Default)]
pub(super) struct Queue {
    jobs: VecDeque<Job>,
    worker: Option<std::thread::JoinHandle<()>>,
}

pub(crate) enum Outcome {
    Trust(RepoConfig),
    Changed,
    Ready { path: PathBuf, branch: String, reused: bool, setup: worktree::Prepared },
}

#[derive(PartialEq)]
enum Setup {
    Ask,
    Skip,
    TrustedOnly,
}

fn prepare(
    dir: &Path,
    name: &str,
    path: &OnceLock<PathBuf>,
    policy: Setup,
    base: Option<&str>,
    opts: &crate::config::WorktreeOpts,
    expected: Option<&Destination>,
) -> Result<Outcome, String> {
    let (root, common) = checkout_of(dir).ok_or("not a git repository")?;
    let dest = worktree_path(&root, &slug(name));
    let _ = path.set(dest.clone());
    if let Some(shown) = expected
        && inspect(&root, &slug(name))? != *shown
    {
        return Ok(Outcome::Changed);
    }
    if base.is_some() && (dest.exists() || git(&root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/trix/{name}")]).is_some()) {
        return Err("mission checkout already exists, retry with a fresh branch".into());
    }
    let repo = RepoConfig::at(&root)?;
    if policy == Setup::Ask
        && !dest.exists()
        && let Some(r) = repo.as_ref()
        && !r.trusted()
    {
        return Ok(Outcome::Trust(r.clone()));
    }
    let (path, mut branch, reused) = make_worktree_in(root, common, &slug(name), base).map_err(|e| e.to_string())?;
    if let Some(Destination::Worktree { branch: shown, reused: was_present, .. }) = expected {
        if reused != *was_present {
            return Ok(Outcome::Changed);
        }
        branch = shown.clone();
    }
    if base.is_some() && reused {
        return Err("mission checkout was taken, retry".into());
    }
    if reused
        && let Some(why) = taken_elsewhere(&path, &branch, if policy == Setup::TrustedOnly { "pick another --name" } else { "pick another name" })
    {
        return Err(why);
    }
    let setup = worktree::prepare(&path, repo.as_ref(), reused, policy == Setup::Skip, opts);
    Ok(Outcome::Ready { path, branch, reused, setup })
}

impl App {
    pub(super) fn pending_names(&self) -> Vec<String> {
        self.checkouts.jobs.iter().map(|j| j.spec.name.clone()).collect()
    }

    pub(crate) fn pending_name(&self, name: &str) -> bool {
        self.checkouts.jobs.iter().any(|j| j.spec.name == name)
    }

    pub(crate) fn pending_checkouts(&self) -> impl Iterator<Item = (&str, &PathBuf)> {
        self.checkouts.jobs.iter().flat_map(|j| std::iter::once(&j.spec.cwd).chain(j.path.get()).map(|p| (j.spec.name.as_str(), p)))
    }

    pub(crate) fn pending_dirs(&self) -> impl Iterator<Item = &PathBuf> {
        self.pending_checkouts().map(|(_, p)| p)
    }

    pub(crate) fn queue_checkout(&mut self, spec: Spawn, origin: Origin) {
        let start = self.checkouts.jobs.is_empty();
        self.checkouts.jobs.push_back(Job { spec, origin, path: Arc::default() });
        if start {
            self.next_checkout();
        }
    }

    fn next_checkout(&mut self) {
        let Some(job) = self.checkouts.jobs.front() else { return };
        let policy = match &job.origin {
            Origin::Form(f, _) => {
                if !matches!(&self.modal, Some(Modal::Preparing(name)) if *name == job.spec.name) {
                    self.checkout_done(Err("cancelled".into()));
                    return;
                }
                if f.skip_setup { Setup::Skip } else { Setup::Ask }
            }
            Origin::Cli(..) | Origin::Mission(_) => Setup::TrustedOnly,
        };
        let (dir, name, path) = (job.spec.cwd.clone(), job.spec.name.clone(), job.path.clone());
        let base = match &job.origin {
            Origin::Mission(launch) if launch.allowed(self, &name) => Some(launch.base.clone()),
            Origin::Mission(_) => {
                self.checkout_done(Err("mission paused or cancelled".into()));
                return;
            }
            _ => None,
        };
        let opts = self.config.worktree.clone();
        let expected = match &job.origin {
            Origin::Form(f, _) => f.destination().and_then(|d| d.as_ref().ok()).cloned(),
            _ => None,
        };
        let work = move || prepare(&dir, &name, &path, policy, base.as_deref(), &opts, expected.as_ref());
        // Unit tests use thread-local sessions and port ledgers. Integration
        // tests exercise the actual server and background worker.
        if cfg!(test) {
            self.checkout_done(work());
            return;
        }
        let tx = self.sender();
        match std::thread::Builder::new().name("trix-checkout".into()).spawn(move || {
            let _ = tx.send(AppEvent::CheckoutReady(Box::new(work())));
        }) {
            Ok(worker) => self.checkouts.worker = Some(worker),
            Err(e) => self.checkout_done(Err(format!("couldn't start worktree creation: {e}"))),
        }
    }

    pub(super) fn checkout_done(&mut self, result: Result<Outcome, String>) {
        self.checkouts.worker = None;
        let Some(Job { mut spec, origin, .. }) = self.checkouts.jobs.pop_front() else { return };
        let mut release_ports = matches!(&result, Ok(Outcome::Ready { setup, .. }) if setup.runtime.ports.is_some());
        let mut result = result.and_then(|result| {
            if self.agents.iter().any(|a| a.name == spec.name) {
                return Err(format!("there is already an agent named '{}'", spec.name));
            }
            if let Outcome::Ready { path, branch, .. } = &result {
                if let Some(other) = self.agents.iter().find(|a| a.cwd == *path) {
                    let pick = if matches!(origin, Origin::Form(..)) { "name" } else { "--name" };
                    return Err(format!("{branch} is already {}'s worktree — pick another {pick}", other.name));
                }
                if !path.is_dir() {
                    return Err("worktree disappeared while preparing it".into());
                }
            }
            Ok(result)
        });
        let mut warning = None;
        if let Ok(Outcome::Ready { path, branch, reused, setup }) = &mut result {
            let made = format!("{} worktree on {branch}", if *reused { "reusing" } else { "new" });
            spec.cwd = path.clone();
            spec.branch_note = Some(match &setup.note {
                Some(note) => format!("{made} · {note}"),
                None => made,
            });
            spec.runtime = std::mem::take(&mut setup.runtime);
            warning = setup.warning.take();
        }
        match origin {
            Origin::Mission(launch) => {
                if self.mission_launch(launch, spec, result.map(|_| ())) {
                    release_ports = false;
                    if let Some(w) = warning {
                        self.toast(w, ToastKind::Bad);
                    }
                }
            }
            Origin::Cli(mut stream, by) => {
                let reply = match result {
                    Ok(Outcome::Ready { .. }) => control::start_spawn(self, spec, by, warning),
                    Err(e) => Reply::fail(e),
                    Ok(Outcome::Trust(_) | Outcome::Changed) => unreachable!(),
                };
                release_ports &= reply.code != 0;
                control::reply(&mut stream, &reply);
            }
            Origin::Form(mut form, chosen) if matches!(&self.modal, Some(Modal::Preparing(name)) if *name == spec.name) => {
                self.modal = None;
                match result {
                    Ok(Outcome::Changed) => {
                        form.review = Some(DestinationChange::CheckoutChanged);
                        form.preview = None;
                        form.field = 2;
                        self.modal = Some(Modal::New(*form));
                        self.dialog_hidden.set(true);
                    }
                    Ok(Outcome::Trust(repo)) => {
                        self.modal = Some(Modal::TrustSetup(Box::new(TrustAsk { form: *form, repo, sel: 1 })));
                        self.dialog_hidden.set(true);
                    }
                    Ok(Outcome::Ready { .. }) => {
                        if self.start_form(spec, &chosen, warning) {
                            release_ports = false;
                        }
                    }
                    Err(e) => {
                        form.error = Some(e);
                        form.field = 2;
                        form.preview = None;
                        self.dialog_hidden.set(true);
                        self.modal = Some(Modal::New(*form));
                    }
                }
            }
            Origin::Form(..) => {} // Esc or detach cancelled the launch.
        }
        if release_ports {
            self.release_unheld_ports();
        }
        self.dirty = true;
        self.next_checkout();
    }

    /// Never let a checkout outlive the session lock, or start a pane after
    /// shutdown. Any unclaimed ports are released by release_unsaved_ports.
    pub fn stop_checkouts(&mut self) {
        for job in self.checkouts.jobs.drain(..) {
            if let Origin::Cli(mut stream, _) = job.origin {
                control::reply(&mut stream, &Reply::fail("workspace stopped during checkout"));
            }
        }
        if let Some(worker) = self.checkouts.worker.take() {
            let _ = worker.join();
        }
    }
}
