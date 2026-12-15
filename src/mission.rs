//! A mission belongs to one server. The planner proposes a graph, the user
//! approves it, and only the assigned pane can report a task's result.
use crate::agent::{Kind, Spawn, State};
use crate::app::{App, AppEvent, ToastKind, checkout::Origin};
use crate::control::{self, Reply};
use crate::{session, state};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;

mod cli;
pub use cli::run;
pub mod panel;

const MAX_TASKS: usize = 24;
const MAX_PARALLEL: usize = 8;
const PLANNER: &str = "planner";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Op {
    Start { goal: String, agent: String, budget: f64, parallel: usize, cwd: PathBuf, workflow: Option<String> },
    List(bool),
    Show(String, bool),
    Export(String),
    Approve(String),
    Pause(String),
    Resume(String),
    Cancel(String),
    Budget(String, f64),
    Retry(String, String),
    Plan(String, String),
    Done(String, String, String),
    Fail(String, String, String),
}

impl Op {
    pub fn read_only(&self) -> bool {
        matches!(self, Op::List(_) | Op::Show(..) | Op::Export(_))
    }
    pub fn report(&self) -> bool {
        matches!(self, Op::Plan(..) | Op::Done(..) | Op::Fail(..))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    id: String,
    prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    after: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Workflow {
    task: Vec<Step>,
}

fn default_agent() -> String {
    crate::config::load().ok().and_then(|config| config.new.agent).filter(|kind| kind.takes_prompts()).unwrap_or(Kind::Claude).label().into()
}

fn provider(name: &str) -> Result<Kind, String> {
    Kind::from_label(name).filter(|k| k.takes_prompts()).ok_or_else(|| format!("choose a coding agent, not '{name}'"))
}

fn no_spend_data(name: &str) -> bool {
    provider(name).is_ok_and(|k| !matches!(k, Kind::Claude | Kind::Codex | Kind::Antigravity))
}

const MISSING_SPEND: &str = "No spend data for some agents";

fn message(text: &str, what: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() || text.len() > 4096 || text.chars().any(|c| c.is_control() && !c.is_whitespace()) {
        return Err(format!("{what} must contain 1–4096 bytes of text"));
    }
    Ok(text.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn parse_plan(text: &str) -> Result<Vec<Task>, String> {
    if text.len() > 65536 {
        return Err("plan exceeds 64 KiB".into());
    }
    let Workflow { mut task } = toml::from_str(text).map_err(|e| format!("invalid workflow: {e}"))?;
    if !(1..=MAX_TASKS).contains(&task.len()) {
        return Err(format!("use 1–{MAX_TASKS} tasks"));
    }
    let mut ids = HashSet::new();
    for step in &mut task {
        if step.id == PLANNER || session::check_name(&step.id).is_err() || !ids.insert(step.id.clone()) {
            return Err(format!("invalid, reserved or duplicate task ID '{}'", step.id));
        }
        step.prompt = message(&step.prompt, "task prompt")?;
        if let Some(agent) = &step.agent {
            provider(agent)?;
        }
    }
    let mut parents = HashSet::new();
    for step in &task {
        let mut unique = HashSet::new();
        for dep in &step.after {
            if !ids.contains(dep) || !unique.insert(dep) {
                return Err(format!("{} has an unknown or repeated dependency '{dep}'", step.id));
            }
            parents.insert(dep);
        }
    }
    // Resolve in waves so file order never changes the meaning of the graph.
    let mut ready = HashSet::new();
    while ready.len() < task.len() {
        let before = ready.len();
        for step in &task {
            if step.after.iter().all(|id| ready.contains(id)) {
                ready.insert(step.id.clone());
            }
        }
        if ready.len() == before {
            return Err("the plan has a dependency cycle".into());
        }
    }
    if parents.len() + 1 != task.len() {
        return Err("add one final task that depends on all remaining branches of work".into());
    }
    Ok(task.into_iter().map(Task::new).collect())
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Waiting,
    Queued,
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Task {
    #[serde(flatten)]
    step: Step,
    status: Status,
    name: String,
    folder: Option<PathBuf>,
    report: String,
    commit: Option<String>,
    spent: f64,
    #[serde(skip)]
    pane: Option<u32>,
    #[serde(skip)]
    checking: bool,
}

impl Task {
    fn new(step: Step) -> Self {
        Self {
            step,
            status: Status::Waiting,
            name: String::new(),
            folder: None,
            report: String::new(),
            commit: None,
            spent: 0.0,
            pane: None,
            checking: false,
        }
    }
    fn fail(&mut self, why: String) {
        self.status = Status::Failed;
        self.report = why;
        self.checking = false;
    }
    fn label(&self) -> &'static str {
        match self.status {
            Status::Waiting => "waiting",
            Status::Queued => "starting",
            Status::Running if self.checking => "checking",
            Status::Running => "working",
            Status::Done => "done",
            Status::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Planning,
    Review,
    Running,
    Complete,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mission {
    id: String,
    goal: String,
    agent: String,
    root: PathBuf,
    base: String,
    budget: f64,
    parallel: usize,
    phase: Phase,
    paused: bool,
    planner: Option<Task>,
    tasks: Vec<Task>,
    previous_spend: f64,
    #[serde(default)]
    unpriced: bool,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git").arg("-C").arg(dir).arg("--no-optional-locks").args(args).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn sequence() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    crate::hooks::short_hash(&format!("{}-{}", now.as_nanos(), std::process::id())).chars().take(8).collect()
}

impl Mission {
    fn all(&self) -> impl Iterator<Item = &Task> {
        self.planner.iter().chain(&self.tasks)
    }
    fn all_mut(&mut self) -> impl Iterator<Item = &mut Task> {
        self.planner.iter_mut().chain(&mut self.tasks)
    }
    fn task(&self, id: &str) -> Option<&Task> {
        self.all().find(|t| t.step.id == id)
    }
    fn task_mut(&mut self, id: &str) -> Option<&mut Task> {
        self.all_mut().find(|t| t.step.id == id)
    }
    fn spent(&self) -> f64 {
        self.previous_spend + self.all().map(|t| t.spent).sum::<f64>()
    }
    fn spend_warning(&self) -> Option<&'static str> {
        let missing = self.all().any(|t| no_spend_data(t.step.agent.as_ref().unwrap_or(&self.agent)));
        match (missing, self.unpriced) {
            (true, true) => Some("Missing spend data and unpriced tokens"),
            (true, false) => Some(MISSING_SPEND),
            (false, true) => Some("Budget excludes unpriced tokens"),
            _ => None,
        }
    }
    fn done(&self) -> usize {
        self.tasks.iter().filter(|t| t.status == Status::Done).count()
    }
    fn over(&self) -> bool {
        matches!(self.phase, Phase::Complete | Phase::Cancelled)
    }
    fn active(&self) -> bool {
        matches!(self.phase, Phase::Planning | Phase::Running) && !self.paused && self.spent() < self.budget
    }
    fn label(&self) -> &'static str {
        match self.phase {
            Phase::Complete => "complete",
            Phase::Cancelled => "cancelled",
            Phase::Review => "review plan",
            _ if self.spent() >= self.budget => "budget reached",
            _ if self.paused => "paused",
            _ if self.all().any(|t| t.status == Status::Failed) => "needs retry",
            Phase::Planning => "planning",
            Phase::Running => "running",
        }
    }
    fn summary(&self) -> String {
        let warning = self.spend_warning().map(|s| format!(" ({s})")).unwrap_or_default();
        format!(
            "{}  {}  {}/{}  ${:.2}/${:.2}{warning}  {}",
            self.id,
            self.label(),
            self.done(),
            self.tasks.len(),
            self.spent(),
            self.budget,
            self.goal
        )
    }
    /// Graph validation guarantees one task contains the whole result.
    fn result(&self) -> Option<&Task> {
        self.tasks.iter().find(|t| !self.tasks.iter().any(|other| other.step.after.contains(&t.step.id)))
    }
    fn detail(&self) -> String {
        let mut lines = vec![self.summary(), format!("{} at {} · up to {} workers", self.root.display(), self.base, self.parallel)];
        if self.phase == Phase::Complete
            && let Some(t) = self.result()
        {
            lines.push(format!("Review the final result with git diff {}...trix/{}", self.base, t.name));
        }
        for task in self.all() {
            let step = &task.step;
            lines.push(format!("{}  {}  {}  {}  {}", step.id, task.label(), step.agent.as_ref().unwrap_or(&self.agent), task.name, step.prompt));
            if !step.after.is_empty() {
                lines.push(format!("  after {}", step.after.join(", ")));
            }
            if let Some(commit) = &task.commit {
                lines.push(format!("  trix/{}  {commit}", task.name));
            }
            if !task.report.is_empty() {
                lines.push(format!("  {}", task.report));
            }
        }
        if self.phase == Phase::Review {
            lines.push(format!("Review the tasks, then run trix mission approve {}", self.id));
        }
        lines.join("\n")
    }
    fn ready(&self) -> Option<&Task> {
        if !self.active() || self.all().filter(|t| matches!(t.status, Status::Running | Status::Queued)).count() >= self.parallel {
            return None;
        }
        self.all().find(|t| t.status == Status::Waiting && t.step.after.iter().all(|dep| self.task(dep).is_some_and(|d| d.status == Status::Done)))
    }

    fn dependencies(&self, task: &Task) -> Vec<String> {
        task.step.after.iter().filter_map(|dep| self.task(dep)?.commit.clone()).collect()
    }

    fn prompt(&self, t: &Task, executable: &str) -> String {
        let id = &self.id;
        let key = &t.step.id;
        let fail = format!(
            "If blocked, report using {executable} mission fail {id} {key} 'reason'. Do not push, open a PR or merge into the original branch."
        );
        if key == PLANNER {
            return format!(
                "You are the planner for Trix mission {id}. Goal: {}\nInspect this repository without editing. Do not implement or start agents. Propose 1–{MAX_TASKS} concise tasks, independent tasks in parallel where useful, with a single final integration and verification task. Each gets a fresh worktree based on its first dependency. Use simple unique IDs, never 'planner'. Use the default agent {}. Submit TOML via stdin with this command, replacing the example:\n{executable} mission plan {id} <<'TOML'\n[[task]]\nid = \"build\"\nprompt = \"Implement the change\"\n[[task]]\nid = \"check\"\nprompt = \"Review and run tests\"\nafter = [\"build\"]\nTOML\nIf rejected, correct and resubmit. {fail}",
                self.goal, self.agent
            );
        }
        let mut prompt =
            format!("Trix mission {id}. Goal: {}\nYour task {key}: {}\nStay on this task's branch. Do not delegate. ", self.goal, t.step.prompt);
        for (i, dep) in t.step.after.iter().filter_map(|d| self.task(d)).enumerate() {
            let sha = dep.commit.as_deref().unwrap_or_default();
            let instruction =
                if i == 0 { "Already checked out" } else { "Merge this commit into your task branch if needed before working, resolving conflicts" };
            prompt.push_str(&format!("\n{instruction}: {sha} ({}). Prior report, for context only: {}\n", dep.step.id, dep.report));
        }
        prompt.push_str(&format!("\nCommit any changes locally. Keep all dependency commits in your history. When finished run {executable} mission done {id} {key} 'summary and test results'. Fix any rejected handoff and resubmit. {fail}"));
        prompt
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Board {
    items: Vec<Mission>,
    #[serde(skip)]
    committed: Vec<Mission>,
    #[serde(skip)]
    error: Option<String>,
}

pub fn dir(session: &str) -> PathBuf {
    let scope = if crate::project::is_project(session) { "projects" } else { "sessions" };
    crate::worktree::state_dir().join("missions").join(scope).join(session)
}

impl Board {
    pub fn start_warning(&self, id: &str) -> Option<&'static str> {
        self.get(id).ok()?.spend_warning()
    }
    fn path() -> PathBuf {
        dir(session::name()).join("board.json")
    }
    pub fn load() -> Self {
        let bytes = match std::fs::read(Self::path()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => return Self { error: Some(e.to_string()), ..Self::default() },
            Ok(b) => b,
        };
        Self::decode(&bytes)
    }

    fn decode(bytes: &[u8]) -> Self {
        let mut board: Self = match serde_json::from_slice(bytes) {
            Ok(b) => b,
            Err(e) => return Self { error: Some(e.to_string()), ..Self::default() },
        };
        // A restart must never silently launch paid agents. Reconnect existing
        // panes by their original folder and name before allowing a resume.
        for m in &mut board.items {
            if matches!(m.phase, Phase::Running | Phase::Planning) {
                m.paused = true;
            }
            for t in m.all_mut().filter(|t| t.status == Status::Queued) {
                t.status = Status::Waiting;
            }
        }
        board.committed.clone_from(&board.items);
        board
    }
    fn save(&mut self) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        state::write_atomic(&Self::path(), &bytes).map_err(|e| format!("couldn't save missions: {e}"))?;
        self.committed.clone_from(&self.items);
        Ok(())
    }
    fn rollback(&mut self) {
        // Pane assignments and in-flight verifications are runtime state.
        // Keep them for the same attempt, including a check that just ended.
        for (saved, live) in self.committed.iter_mut().zip(&self.items) {
            for (old, current) in saved.all_mut().zip(live.all()) {
                // A completed checkout is no longer queued. A later tick
                // can schedule a new attempt once saves work again.
                if old.status == Status::Queued && current.status != Status::Queued {
                    old.status = Status::Waiting;
                }
                if old.name == current.name {
                    old.pane = current.pane;
                    old.checking = current.checking;
                }
            }
        }
        self.items.clone_from(&self.committed);
    }
    fn get(&self, id: &str) -> Result<&Mission, String> {
        self.items.iter().find(|m| m.id == id).ok_or_else(|| format!("no mission '{id}' here"))
    }
    fn get_mut(&mut self, id: &str) -> Result<&mut Mission, String> {
        self.items.iter_mut().find(|m| m.id == id).ok_or_else(|| format!("no mission '{id}' here"))
    }
}

fn valid_budget(usd: f64) -> Result<(), String> {
    if !usd.is_finite() || usd <= 0.0 {
        return Err("budget must be a positive amount in USD".into());
    }
    Ok(())
}

fn validate_start(goal: &str, agent: &str, budget: f64, parallel: usize) -> Result<String, String> {
    let goal = message(goal, "goal")?;
    provider(agent)?;
    valid_budget(budget)?;
    if !(1..=MAX_PARALLEL).contains(&parallel) {
        return Err(format!("parallel must be 1–{MAX_PARALLEL}"));
    }
    Ok(goal)
}

pub fn folder(cwd: PathBuf) -> Result<PathBuf, String> {
    if crate::project::is_project(session::name()) { crate::project::root(session::name()) } else { Ok(cwd) }
}

impl Board {
    // Return before any mutation on errors. The caller persists the change
    // before waking the scheduler or acknowledging a handoff.
    fn apply(&mut self, op: Op) -> Result<String, String> {
        match op {
            Op::List(true) => serde_json::to_string_pretty(&self.items).map_err(|e| e.to_string()),
            Op::List(false) => Ok(if self.items.is_empty() {
                "No missions yet. Use trix mission start \"goal\"".into()
            } else {
                self.items.iter().rev().map(Mission::summary).collect::<Vec<_>>().join("\n")
            }),
            Op::Show(id, json) => {
                let m = self.get(&id)?;
                if json {
                    let mut details = serde_json::to_value(m).map_err(|e| e.to_string())?;
                    details["spend_warning"] = m.spend_warning().into();
                    serde_json::to_string_pretty(&details).map_err(|e| e.to_string())
                } else {
                    Ok(m.detail())
                }
            }
            Op::Export(id) => {
                let m = self.get(&id)?;
                if m.tasks.is_empty() {
                    return Err("no plan to export yet".into());
                }
                toml::to_string_pretty(&Workflow { task: m.tasks.iter().map(|t| t.step.clone()).collect() }).map_err(|e| e.to_string())
            }
            Op::Start { goal, agent, budget, parallel, cwd, workflow } => {
                let goal = validate_start(&goal, &agent, budget, parallel)?;
                let root = folder(cwd)?;
                if !root.is_absolute() {
                    return Err("expected an absolute folder".into());
                }
                let revision =
                    git(&root, &["rev-parse", "--show-toplevel", "--verify", "HEAD"]).map_err(|_| "missions need a Git checkout with a commit")?;
                let (_, base) = revision.rsplit_once('\n').ok_or("cannot determine the starting commit")?;
                let base = base.to_owned();
                let (phase, planner, tasks) = match workflow {
                    Some(plan) => (Phase::Review, None, parse_plan(&plan)?),
                    None => (
                        Phase::Planning,
                        Some(Task::new(Step { id: PLANNER.into(), prompt: "Propose the task plan".into(), after: vec![], agent: None })),
                        vec![],
                    ),
                };
                let id = format!("m{}", sequence());
                if self.items.iter().any(|m| m.id == id) {
                    return Err("mission ID collision, please try again".into());
                }
                self.items.push(Mission {
                    id: id.clone(),
                    goal,
                    agent,
                    root,
                    base,
                    budget,
                    parallel,
                    phase,
                    paused: false,
                    planner,
                    tasks,
                    previous_spend: 0.0,
                    unpriced: false,
                });
                Ok(id)
            }
            Op::Plan(..) | Op::Done(..) | Op::Fail(..) => Err("only the assigned pane can report".into()),
            other => {
                let id = match &other {
                    Op::Approve(id) | Op::Pause(id) | Op::Resume(id) | Op::Cancel(id) | Op::Budget(id, _) | Op::Retry(id, _) => id,
                    _ => unreachable!(),
                };
                let m = self.get_mut(id)?;
                if m.over() {
                    return Err(format!("mission is already {}", m.label()));
                }
                match other {
                    Op::Cancel(_) => m.phase = Phase::Cancelled,
                    Op::Budget(_, usd) => {
                        valid_budget(usd)?;
                        m.budget = usd;
                    }
                    Op::Approve(_) if m.phase == Phase::Review => {
                        if m.spent() >= m.budget {
                            return Err("raise the budget before approving".into());
                        }
                        m.phase = Phase::Running;
                        m.paused = false;
                    }
                    Op::Pause(_) if m.phase != Phase::Review => m.paused = true,
                    Op::Resume(_) if m.paused => {
                        if m.spent() >= m.budget {
                            return Err("raise the budget before resuming".into());
                        }
                        m.paused = false;
                    }
                    Op::Retry(_, key) => {
                        let t = m.task_mut(&key).ok_or("unknown task")?;
                        if t.status != Status::Failed {
                            return Err("only a failed task can be retried".into());
                        }
                        let spent = t.spent;
                        *t = Task::new(t.step.clone());
                        m.previous_spend += spent;
                    }
                    _ => return Err(format!("cannot do that while mission is {}", m.label())),
                }
                Ok(m.summary())
            }
        }
    }
}

pub struct Launch {
    id: String,
    task: String,
    pub base: String,
}

impl Launch {
    fn task_mut<'a>(&self, board: &'a mut Board) -> Option<&'a mut Task> {
        board.get_mut(&self.id).ok()?.task_mut(&self.task)
    }

    pub fn allowed(&self, app: &App, name: &str) -> bool {
        app.missions.get(&self.id).is_ok_and(|m| m.active() && m.task(&self.task).is_some_and(|t| t.status == Status::Queued && t.name == name))
    }
}

impl App {
    pub fn mission_command(&mut self, op: Op) -> Result<String, String> {
        if let Some(e) = &self.missions.error {
            return Err(format!("missions unavailable: {e}"));
        }
        let write = !op.read_only();
        let result = self.missions.apply(op)?;
        if write {
            self.save_missions()?;
            self.drive_missions();
        }
        Ok(result)
    }

    fn save_missions(&mut self) -> Result<(), String> {
        self.dirty = true;
        if let Err(e) = self.missions.save() {
            self.missions.rollback();
            self.toast(e.clone(), ToastKind::Bad);
            return Err(e);
        }
        Ok(())
    }

    pub fn drive_missions(&mut self) {
        if self.missions.items.is_empty() || self.missions.error.is_some() {
            return;
        }
        let mut changed = false;
        let mut launches = Vec::new();
        let mut notices = Vec::new();
        // Compute live spend before choosing more tasks so a handoff cannot
        // launch the next wave past the recorded budget.
        let mut board = std::mem::take(&mut self.missions);
        for m in &mut board.items {
            let paused = m.paused;
            let over = m.over();
            let mut unpriced = m.unpriced;
            for t in m.all_mut().filter(|t| t.folder.is_some()) {
                let live = self.agents.iter().find(|a| match t.pane {
                    Some(id) => a.id == id,
                    None => a.name == t.name && Some(&a.cwd) == t.folder.as_ref(),
                });
                if let Some(a) = live {
                    t.pane = Some(a.id);
                    let cost = self.cost_of(&a.spend);
                    unpriced |= cost.unpriced > 0;
                    if cost.usd > t.spent {
                        t.spent = cost.usd;
                        changed = true;
                    }
                }
                if !over
                    && t.status == Status::Running
                    && !t.checking
                    && (!paused || t.pane.is_some())
                    && live.is_none_or(|a| a.state == State::Exited)
                    && !self.saved_unopened().any(|a| a.name == t.name && Some(&a.cwd) == t.folder.as_ref())
                {
                    t.fail("Pane closed before reporting. Retry to start a fresh attempt.".into());
                    notices.push(format!("{} exited before reporting", t.name));
                    changed = true;
                }
            }
            if unpriced != m.unpriced {
                m.unpriced = unpriced;
                changed = true;
            }
            if over {
                continue;
            }
            if !m.paused && m.spent() >= m.budget {
                m.paused = true;
                changed = true;
                notices.push(format!("{} reached its budget · no new launches", m.id));
            }
            while let Some(t) = m.ready() {
                let task = t.step.id.clone();
                let name = format!("{}-{}", crate::app::slug(&task), &sequence()[..5]);
                let base = m.dependencies(t).into_iter().next().unwrap_or_else(|| m.base.clone());
                let kind = match provider(t.step.agent.as_ref().unwrap_or(&m.agent)) {
                    Ok(k) => k,
                    Err(e) => {
                        m.task_mut(&task).unwrap().fail(e);
                        changed = true;
                        break;
                    }
                };
                let spec = Spawn {
                    kind,
                    name: name.clone(),
                    cwd: m.root.clone(),
                    command: None,
                    prompt: Some(m.prompt(t, &shell_words::quote(&self.binary().0.to_string_lossy()))),
                    branch_note: None,
                    resume: None,
                    fork: false,
                    runtime: Default::default(),
                };
                let id = m.id.clone();
                let t = m.task_mut(&task).unwrap();
                t.name = name;
                t.status = Status::Queued;
                launches.push((spec, Origin::Mission(Launch { id, task, base })));
                changed = true;
            }
        }
        self.missions = board;
        if changed && self.save_missions().is_err() {
            return;
        }
        for msg in notices {
            self.toast(msg, ToastKind::Bad);
        }
        for (spec, origin) in launches {
            self.queue_checkout(spec, origin);
        }
    }

    pub fn mission_launch(&mut self, launch: Launch, spec: Spawn, result: Result<(), String>) -> bool {
        let allowed = launch.allowed(self, &spec.name) && self.missions.error.is_none();
        let Some(t) = launch.task_mut(&mut self.missions) else { return false };
        let start = allowed && result.is_ok();
        if !allowed {
            t.status = Status::Waiting;
        } else if let Err(e) = result {
            t.fail(e.clone());
            self.toast(e, ToastKind::Bad);
        } else {
            t.folder = Some(spec.cwd.clone());
            t.status = Status::Running;
        }
        // Persist the assignment before starting a paid agent.
        if self.save_missions().is_err() {
            return false;
        }
        if !start {
            return false;
        }
        match self.spawn_quiet(spec) {
            Ok(id) => {
                launch.task_mut(&mut self.missions).unwrap().pane = Some(id);
                true
            }
            Err(e) => {
                launch.task_mut(&mut self.missions).unwrap().fail(e.to_string());
                self.toast(e.to_string(), ToastKind::Bad);
                let _ = self.save_missions();
                false
            }
        }
    }
}

struct Handoff {
    id: String,
    task: String,
    summary: String,
    folder: PathBuf,
    name: String,
    parents: Vec<String>,
}

pub struct Checked {
    stream: UnixStream,
    id: String,
    task: String,
    name: String,
    summary: String,
    result: Result<String, String>,
}

fn verify(folder: &Path, name: &str, ancestors: &[String]) -> Result<String, String> {
    if git(folder, &["branch", "--show-current"])? != format!("trix/{name}") {
        return Err("return to the assigned task branch".into());
    }
    if !git(folder, &["status", "--porcelain", "--untracked-files=normal"])?.is_empty() {
        return Err("commit or resolve outstanding changes before reporting".into());
    }
    let head = git(folder, &["rev-parse", "--verify", "HEAD"])?;
    for sha in ancestors {
        git(folder, &["merge-base", "--is-ancestor", sha, &head]).map_err(|_| format!("task branch must include dependency {sha}"))?;
    }
    Ok(head)
}

impl App {
    fn assigned(&mut self, id: &str, key: &str, pane: Option<u32>) -> Result<&mut Mission, String> {
        if self.missions.error.is_some() {
            return Err("missions unavailable".into());
        }
        let m = self.missions.get_mut(id)?;
        if m.over() {
            return Err("mission is over".into());
        }
        let t = m.task(key).ok_or("unknown task")?;
        if t.status != Status::Running || pane.is_none() || t.pane != pane {
            return Err("only the assigned agent can report this task".into());
        }
        if t.checking {
            return Err("task is already being verified".into());
        }
        Ok(m)
    }

    pub fn mission_report(&mut self, mut stream: UnixStream, pane: Option<u32>, op: Op) {
        let result = (|| -> Result<Option<Handoff>, String> {
            match op {
                Op::Plan(id, text) => {
                    let m = self.assigned(&id, PLANNER, pane)?;
                    m.tasks = parse_plan(&text)?;
                    m.phase = Phase::Review;
                    let planner = m.planner.as_mut().unwrap();
                    planner.status = Status::Done;
                    planner.report = format!("{} tasks proposed", m.tasks.len());
                    self.save_missions()?;
                    self.toast(format!("Mission {id} · review the plan in {}", self.key(crate::config::Action::Missions)), ToastKind::Good);
                }
                Op::Fail(id, key, why) => {
                    self.assigned(&id, &key, pane)?.task_mut(&key).unwrap().fail(message(&why, "reason")?);
                    self.save_missions()?;
                    self.toast(format!("Mission {id} · {key} failed"), ToastKind::Bad);
                }
                Op::Done(id, key, summary) => {
                    let summary = message(&summary, "summary")?;
                    let m = self.assigned(&id, &key, pane)?;
                    if key == PLANNER {
                        return Err("submit the plan using trix mission plan".into());
                    }
                    let mut parents = m.dependencies(m.task(&key).unwrap());
                    parents.push(m.base.clone());
                    let t = m.task_mut(&key).unwrap();
                    let folder = t.folder.clone().ok_or("task folder not found")?;
                    t.checking = true;
                    return Ok(Some(Handoff { id, task: key, summary, folder, name: t.name.clone(), parents }));
                }
                _ => return Err("expected a mission report".into()),
            }
            Ok(None)
        })();
        match result {
            Ok(Some(Handoff { id, task, summary, folder, name, parents })) => {
                let tx = self.sender();
                std::thread::spawn(move || {
                    let result = verify(&folder, &name, &parents);
                    let _ = tx.send(AppEvent::MissionChecked(Box::new(Checked { stream, id, task, name, summary, result })));
                });
            }
            Ok(None) => control::reply(&mut stream, &Reply::ok("report received\n")),
            Err(e) => control::reply(&mut stream, &Reply::fail(e)),
        }
    }

    pub fn mission_checked(&mut self, checked: Checked) {
        let Checked { mut stream, id, task, name, summary, result } = checked;
        let finish = (|| -> Result<(), String> {
            let m = self.missions.get_mut(&id)?;
            if m.over() {
                return Err("mission is over".into());
            }
            let t = m.task_mut(&task).ok_or("unknown task")?;
            if t.name != name || !t.checking {
                return Err("task changed during verification".into());
            }
            t.checking = false;
            t.commit = Some(result?);
            t.report = summary;
            t.status = Status::Done;
            let complete = m.done() == m.tasks.len();
            if complete {
                m.phase = Phase::Complete;
            }
            self.save_missions()?;
            if complete {
                self.toast(format!("Mission {id} complete · review trix/{name}"), ToastKind::Good);
            }
            self.drive_missions();
            Ok(())
        })();
        control::reply(
            &mut stream,
            &match finish {
                Ok(()) => Reply::ok("task complete\n"),
                Err(e) => Reply::fail(e),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PLAN: &str = r#"
[[task]]
id="integration"
prompt="Test both"
after=["a","b"]
[[task]]
id="a"
prompt="Build A"
[[task]]
id="b"
agent="codex"
prompt="Build B"
"#;

    fn board() -> Board {
        let mut board = Board::default();
        board.items.push(Mission {
            id: "m".into(),
            goal: "ship".into(),
            agent: "claude".into(),
            budget: 10.0,
            parallel: 2,
            root: "/repo".into(),
            base: "abc".into(),
            phase: Phase::Review,
            paused: false,
            planner: None,
            tasks: parse_plan(PLAN).unwrap(),
            previous_spend: 0.0,
            unpriced: false,
        });
        board
    }

    fn test_app() -> App {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), session::Out::default());
        app.pending_restore = None;
        app.missions = board();
        app
    }

    #[test]
    fn review_precedes_planning_and_escape_preserves_the_goal() {
        use crossterm::event::KeyCode as K;
        let mut app = test_app();
        app.missions.items.clear();
        app.start_dir = "/srv/atlas".into();
        app.open_missions();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
        let mut draw = |app: &mut App| {
            term.draw(|f| crate::ui::draw(f, app)).unwrap();
            term.backend().buffer().content().iter().map(|cell| cell.symbol()).collect::<String>()
        };
        let form = draw(&mut app);
        assert!(form.contains("Only new launches pause") && form.contains("Running work continues"), "{form}");
        app.missions_key(K::Enter.into());
        assert!(draw(&mut app).contains("goal must contain"));
        app.handle(crate::app::AppEvent::Paste("Build a report".into()));
        app.missions_key(K::Enter.into());
        app.missions_key(K::Char('s').into());
        let preview = draw(&mut app);
        for label in ["Review mission", "Build a report", "/srv/atlas", "Planner", "2 workers", "$15", "exceed the budget", "s start planner"] {
            assert!(preview.contains(label), "{label} missing in {preview}");
        }
        app.missions_key(K::Enter.into());
        assert!(app.missions.items.is_empty());
        app.missions_key(K::Esc.into());
        assert!(draw(&mut app).contains("Build a report"));
        app.handle(crate::app::AppEvent::Paste(" longer".repeat(220)));
        app.missions_key(K::Enter.into());
        let first = draw(&mut app);
        assert!(first.contains("↓ more") && !first.contains("s start planner"));
        app.missions_key(K::Char('s').into());
        assert!(app.missions.items.is_empty());
        for _ in 0..4 {
            app.missions_key(K::PageDown.into());
            draw(&mut app);
        }
        assert!(draw(&mut app).contains("s start planner"));
    }

    #[test]
    fn planner_preview_advances_only_over_drawn_lines_and_restarts_on_reflow() {
        use crossterm::event::KeyCode as K;
        let mut app = test_app();
        app.missions.items.clear();
        // A missing Git folder lets us observe submission without running a planner.
        app.start_dir = "/nonexistent/trix-preview".into();
        app.open_missions();
        let draw = |app: &mut App, width| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 19)).unwrap();
            term.draw(|f| crate::ui::draw(f, app)).unwrap();
            term.backend().buffer().content().iter().map(|cell| cell.symbol()).collect::<String>()
        };
        app.handle(AppEvent::Paste("review this goal ".repeat(200)));
        app.missions_key(K::Enter.into());
        assert!(draw(&mut app, 80).contains("lines 1–13"));
        for _ in 0..10 {
            app.missions_key(K::PageDown.into());
        }
        let second = draw(&mut app, 80);
        assert!(second.contains("lines 14–26") && !second.contains("s start planner"), "{second}");
        app.missions_key(K::Char('s').into());
        assert!(draw(&mut app, 80).contains("Review mission"));
        assert!(draw(&mut app, 60).contains("lines 1–13"));
        for _ in 0..10 {
            app.missions_key(K::Down.into());
            if draw(&mut app, 60).contains("s start planner") {
                break;
            }
        }
        assert!(draw(&mut app, 60).contains("s start planner"));
        app.missions_key(K::PageUp.into());
        app.missions_key(K::Char('s').into());
        assert!(draw(&mut app, 60).contains("↓ more"), "stale start key must not submit");
        app.missions_key(K::PageDown.into());
        assert!(draw(&mut app, 60).contains("s start planner"));
        app.handle(AppEvent::Resize);
        app.missions_key(K::Char('s').into());
        assert!(draw(&mut app, 60).contains("s start planner"));
        let mut held: crossterm::event::KeyEvent = K::Char('s').into();
        held.kind = crossterm::event::KeyEventKind::Repeat;
        app.handle(AppEvent::Key(held));
        assert!(draw(&mut app, 60).contains("s start planner"), "a held key cannot start the planner");
        app.missions_key(K::Char('s').into());
        assert!(draw(&mut app, 60).contains("missions need a Git checkout"), "the displayed start action submits");
    }

    #[test]
    fn approval_waits_for_every_line_of_every_task_to_be_drawn() {
        use crossterm::event::KeyCode as K;
        let mut app = test_app();
        app.missions.items[0].tasks[0].step.prompt = "Implement export. ".repeat(205) + "FINAL_INSTRUCTION";
        app.open_missions();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        let mut draw = |app: &mut App| {
            term.draw(|f| crate::ui::draw(f, app)).unwrap();
            term.backend().buffer().content().iter().map(|cell| cell.symbol()).collect::<String>()
        };
        let first = draw(&mut app);
        assert!(first.contains("lines 1-") && first.contains("more ↓") && !first.contains("FINAL_INSTRUCTION"), "{first}");
        app.missions_key(K::PageDown.into());
        app.missions_key(K::PageDown.into());
        draw(&mut app);
        app.missions_key(K::Char('a').into());
        let next = draw(&mut app);
        assert!(!next.contains("enter confirm"));
        app.missions_key(K::PageDown.into());
        let last = draw(&mut app);
        assert!(last.contains("FINAL_INSTRUCTION"), "{last}");
        for prompt in ["Build A", "Build B"] {
            app.missions_key(K::Char('a').into());
            let page = draw(&mut app);
            assert!(page.contains(prompt) && !page.contains("enter confirm"));
        }
        app.missions_key(K::Up.into());
        app.missions_key(K::Up.into());
        draw(&mut app);
        let mut held: crossterm::event::KeyEvent = K::Char('a').into();
        held.kind = crossterm::event::KeyEventKind::Repeat;
        app.handle(AppEvent::Key(held));
        assert!(!draw(&mut app).contains("enter confirm"), "a held approval key cannot advance to confirmation");
        app.missions_key(K::Char('a').into());
        let confirm = draw(&mut app);
        assert!(confirm.contains("enter confirm") && confirm.contains("more ↓"), "{confirm}");
        held.code = K::Enter;
        app.handle(AppEvent::Key(held));
        assert!(draw(&mut app).contains("enter confirm"));
        assert_eq!(app.missions.items[0].phase, Phase::Review);
    }

    #[test]
    fn plans_require_one_result_and_a_valid_dependency_graph() {
        for plan in [
            PLAN.replace("after=[\"a\",\"b\"]", "after=[\"a\"]"),
            PLAN.replace("after=[\"a\",\"b\"]", "after=[\"a\",\"missing\"]"),
            PLAN.replace("after=[\"a\",\"b\"]", "after=[\"b\",\"a\",\"a\"]"),
            PLAN.replace("id=\"b\"", "id=\"a\""),
            PLAN.replace("id=\"a\"", "id=\"planner\""),
            PLAN.replace("id=\"a\"", "id=\"../a\""),
            PLAN.replace("id=\"b\"", "id=\"b\"\nafter=[\"integration\"]"),
            PLAN.replace("agent=\"codex\"", "agent=\"shell\""),
            PLAN.replace("agent=\"codex\"", "agent=\"custom\""),
            PLAN.replace("agent=\"codex\"", "agent=\"codex\"\nargs=[\"unwanted\"]"),
        ] {
            assert!(parse_plan(&plan).is_err(), "{plan}");
        }
        let exported = board().apply(Op::Export("m".into())).unwrap();
        assert_eq!(parse_plan(&exported).unwrap().len(), 3);
    }

    #[test]
    fn parallel_limit_approval_pause_and_dependency_order() {
        let mut board = board();
        assert!(board.items[0].ready().is_none());
        assert!(board.apply(Op::Resume("m".into())).is_err());
        board.apply(Op::Approve("m".into())).unwrap();
        let m = &mut board.items[0];
        assert_eq!(m.ready().unwrap().step.id, "a");
        m.task_mut("a").unwrap().status = Status::Queued;
        m.parallel = 1;
        assert!(m.ready().is_none());
        m.parallel = 2;
        assert_eq!(m.ready().unwrap().step.id, "b");
        m.task_mut("b").unwrap().status = Status::Done;
        assert!(m.ready().is_none());
        m.task_mut("a").unwrap().status = Status::Done;
        board.apply(Op::Pause("m".into())).unwrap();
        assert!(board.items[0].ready().is_none());
        board.apply(Op::Resume("m".into())).unwrap();
        assert_eq!(board.items[0].ready().unwrap().step.id, "integration");
        board.apply(Op::Cancel("m".into())).unwrap();
        assert!(board.items[0].ready().is_none());
        assert!(board.apply(Op::Resume("m".into())).is_err());
    }

    #[test]
    fn restart_pauses_work_and_discards_transient_queue_and_pane_ids() {
        let mut board = board();
        board.apply(Op::Approve("m".into())).unwrap();
        let m = &mut board.items[0];
        m.tasks[1].status = Status::Queued;
        m.tasks[2].status = Status::Running;
        m.tasks[2].pane = Some(123);
        let restored = Board::decode(&serde_json::to_vec(&board).unwrap());
        let m = &restored.items[0];
        assert!(m.paused && m.ready().is_none());
        assert_eq!(m.tasks[1].status, Status::Waiting);
        assert_eq!(m.tasks[2].pane, None);
        assert_eq!(m.result().unwrap().step.id, "integration");
        assert!(Board::decode(b"invalid").error.is_some());
    }

    #[test]
    fn a_retry_cannot_reset_the_budget() {
        let mut board = board();
        board.apply(Op::Approve("m".into())).unwrap();
        let task = board.items[0].task_mut("a").unwrap();
        task.spent = 10.0;
        task.fail("blocked".into());
        board.apply(Op::Retry("m".into(), "a".into())).unwrap();
        assert_eq!(board.items[0].spent(), 10.0);
        assert!(board.items[0].ready().is_none());
        for budget in [f64::NAN, f64::INFINITY, -1.0, 0.0] {
            assert!(board.apply(Op::Budget("m".into(), budget)).is_err());
        }
        board.apply(Op::Budget("m".into(), 15.0)).unwrap();
        assert_eq!(board.items[0].ready().unwrap().step.id, "a");
    }
}
