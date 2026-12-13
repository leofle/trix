//! Worktree launches share a single preparation queue per workspace. Git,
//! peer queries and setup copies run off the event loop. Only the loop can
//! approve a setup, start a pane or send the caller its final reply.
use super::*;
use crate::control::{self, Reply};
use crate::worktree::{self, RepoConfig};
use std::collections::VecDeque;
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;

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
) -> Result<Outcome, String> {
    let (root, common) = checkout_of(dir).ok_or("not a git repository")?;
    let dest = worktree_path(&root, &slug(name));
    let _ = path.set(dest.clone());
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
    let (path, branch, reused) = make_worktree_in(root, common, &slug(name), base).map_err(|e| e.to_string())?;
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
        let work = move || prepare(&dir, &name, &path, policy, base.as_deref(), &opts);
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
                    Ok(Outcome::Trust(_)) => unreachable!(),
                };
                release_ports &= reply.code != 0;
                control::reply(&mut stream, &reply);
            }
            Origin::Form(mut form, chosen) if matches!(&self.modal, Some(Modal::Preparing(name)) if *name == spec.name) => {
                self.modal = None;
                match result {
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
