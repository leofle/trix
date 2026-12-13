//! Agents driving agents.
//!
//! `trix ls --json`, `trix send`, `trix read`, `trix wait`, `trix spawn`,
//! `trix close` and `trix args` let anything with a shell (most usefully, an agent in another
//! pane) work the workspace the way the human does. They talk to the server
//! over the control socket: one `ClientMsg::Control` request, one JSON
//! `Reply` back in a `TEXT` frame, and the client prints it and exits with its
//! code. `wait` is the only one that takes its time: the server keeps the
//! connection and answers from its tick once a target settles.
//!
//! The guard rails live here, server-side, so every client gets them:
//! - `send` never types into an agent that is sitting on a prompt (the Enter
//!   would answer it: approve a `rm -rf`), into a shell (it would run as a
//!   command), or into one still starting (it may be on a trust dialog),
//!   unless `--force` says so.
//! - An agent can't send to, wait on or close itself.
//! - `close` won't stop an agent that is working or needs you without
//!   `--force`.
//! - Agents a client started or prompted show who did it in the sidebar, and
//!   every send is announced with a toast, so the human can tell.

use serde::{Deserialize, Serialize};
use std::io::{self, IsTerminal, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::agent::{Agent, Kind, Spawn, State};
use crate::app::{self, App, ToastKind};
use crate::session::{self, ClientMsg, TEXT};

/// Version of the control requests below: bump it whenever an existing
/// `Request` or `Reply` changes shape. A new variant needs no bump: a server
/// that can't parse a request (older than `ClientMsg::Control`, or than the
/// request's variant) just hangs up, which the client reports, while every
/// other command keeps working with it.
pub const CONTROL: u32 = 2;

/// How long after a `send` an agent that hasn't moved still counts as busy:
/// enough for any agent to show it started, so `send` then `wait` doesn't
/// return before the turn begins, short enough that a prompt that never
/// started a turn doesn't hang `wait`.
const SEND_GRACE: Duration = Duration::from_secs(15);

/// `read` without `--lines`.
const READ_LINES: usize = 60;

/// `wait` without `--timeout`: below the 10-minute ceiling of agents' own
/// shell tools, so a waiting agent gets an answer instead of being killed.
const WAIT_SECS: u64 = 300;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Request {
    List { json: bool },
    /// Worktree safety checks across projects, without listing agents.
    Occupied,
    Send { target: String, text: String, force: bool },
    Read { target: String, lines: usize },
    Wait { targets: Vec<String>, all: bool, timeout_secs: u64 },
    Spawn { kind: String, name: Option<String>, cwd: PathBuf, command: Option<String>, prompt: Option<String>, worktree: bool },
    Close {
        target: String,
        force: bool,
        /// Then remove its worktree, if that's safe (`trix close --clean`).
        #[serde(default)]
        clean: bool,
    },
    /// Show (`set: None`, `clear: false`), replace or clear the extra
    /// arguments an agent starts with next time (`trix args`).
    Args { target: String, set: Option<String>, clear: bool },
    /// The agents open now, as JSON `SavedAgent`s (`trix layout save`).
    Layout,
    /// Start a saved layout's agents (`trix layout open`).
    Open { name: String, agents: Vec<crate::layout::LayoutAgent>, resume: bool },
    /// Follow what these agents (none: all of them) do (`trix events`).
    Events { targets: Vec<String> },
    /// A triage case: a report handed in, or your approval (`case.rs`).
    Case { id: String, op: crate::case::Op },
    Mission(crate::mission::Op),
    /// Whose pane is the process `pid` in? Another session's server asks,
    /// to tell an agent of this session from you (`ask_elsewhere`).
    Whose { pid: u32 },
}

/// Where a process runs, as one session sees it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Pane {
    /// In this agent's pane.
    Agent(String),
    /// In a shell's pane: it's you.
    Shell,
    /// In none of this session's panes.
    Outside,
}

/// What the other sessions said of a process in none of this session's
/// panes: the agent (and its session) it runs under, if one said so,
/// whether one said it's in a shell's pane, and the sessions that didn't
/// answer. `held`: none claimed it, but it runs under a holder all the
/// same (`held_pane`), which is said of it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Elsewhere {
    pub agent: Option<(String, String)>,
    pub shell: bool,
    pub silent: Vec<String>,
    pub held: Option<String>,
}

/// Who's asking, when it isn't you.
#[derive(Debug, Clone, PartialEq)]
pub enum Asker {
    /// An agent, by name (with its session, when it's another's).
    Agent(String),
    /// A pane no server shows (`held_pane`): what runs in it, agent or
    /// shell, nobody can say. How to say which one.
    Held(String),
}

impl Asker {
    /// Its name, to hold against a role's agent's, or say it isn't.
    pub fn name(&self) -> &str {
        match self {
            Asker::Agent(n) | Asker::Held(n) => n,
        }
    }

    /// Who it is, to start a sentence with: "an agent (web)", or "a pane
    /// left running by …".
    pub fn said(&self) -> String {
        match self {
            Asker::Agent(n) => format!("an agent ({n})"),
            Asker::Held(how) => how.clone(),
        }
    }
}

/// How long one session gets to say whose a process is. Asked of every
/// session at once, so this is about the whole wait.
const WHOSE_WAIT: Duration = Duration::from_millis(1000);

#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Reply {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl Reply {
    pub fn ok(out: impl Into<String>) -> Reply {
        Reply { code: 0, out: out.into(), err: String::new() }
    }
    pub(crate) fn fail(err: impl Into<String>) -> Reply {
        Reply { code: 1, out: String::new(), err: err.into() }
    }
}

// ───────────────────────────── client side ─────────────────────────────

pub const COMMANDS: [&str; 7] = ["send", "read", "wait", "spawn", "close", "events", "args"];

/// Flags whose next argument is their value, whatever it looks like.
pub const VALUE_FLAGS: &[&str] = &["--lines", "-n", "--timeout", "-t", "--name", "--cwd", "--prompt", "--args"];

/// Parse `trix <command> …` (session flags already taken out).
pub fn parse(args: &[String], cwd: PathBuf) -> Result<Request, String> {
    let (cmd, rest) = args.split_first().ok_or("no command")?;
    if cmd == "args" {
        return parse_args(rest);
    }
    let mut pos = Vec::new();
    let mut flags: Vec<(String, Option<String>)> = Vec::new();
    let takes_value = |f: &str| VALUE_FLAGS.contains(&f);
    let mut it = rest.iter();
    let mut only_pos = false;
    while let Some(a) = it.next() {
        if only_pos || !a.starts_with('-') || a == "-" {
            pos.push(a.clone());
        } else if a == "--" {
            only_pos = true;
        } else if let Some((f, v)) = a.split_once('=').filter(|_| a.starts_with("--")) {
            flags.push((f.to_string(), Some(v.to_string())));
        } else if takes_value(a) {
            let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
            flags.push((a.clone(), Some(v.clone())));
        } else {
            flags.push((a.clone(), None));
        }
    }
    let allowed: &[&str] = match cmd.as_str() {
        "send" => &["--force", "-f"],
        "read" => &["--lines", "-n"],
        "wait" => &["--all", "--timeout", "-t"],
        "spawn" => &["--name", "--cwd", "--prompt", "--args", "--worktree"],
        "close" => &["--force", "-f", "--clean"],
        "events" => &["--json"],
        other => return Err(format!("unknown command '{other}'")),
    };
    if let Some((f, _)) = flags.iter().find(|(f, _)| !allowed.contains(&f.as_str())) {
        return Err(format!("{cmd}: unknown option '{f}'"));
    }
    if let Some((f, _)) = flags.iter().find(|(f, v)| v.is_some() && ["--force", "--all", "--worktree", "--clean"].contains(&f.as_str())) {
        // `--force=false` would otherwise count as --force.
        return Err(format!("{cmd}: {f} takes no value"));
    }
    let has = |names: &[&str]| flags.iter().any(|(f, _)| names.contains(&f.as_str()));
    let value = |names: &[&str]| flags.iter().rev().find(|(f, _)| names.contains(&f.as_str())).and_then(|(_, v)| v.clone());
    let number = |names: &[&str], default: u64| -> Result<u64, String> {
        match value(names) {
            None => Ok(default),
            Some(v) => v.parse().map_err(|_| format!("{}: '{v}' is not a number", names[0])),
        }
    };
    let one = |what: &str| -> Result<String, String> {
        match pos.as_slice() {
            [t] => Ok(t.clone()),
            [] => Err(format!("{cmd} needs {what}")),
            _ => Err(format!("{cmd} takes one {what}")),
        }
    };
    Ok(match cmd.as_str() {
        "send" => {
            let [target, text @ ..] = pos.as_slice() else { return Err("send needs an agent and a prompt".into()) };
            let text = if text.is_empty() || text == ["-"] {
                if text.is_empty() && io::stdin().is_terminal() {
                    return Err("send needs a prompt: put it after the agent, or pipe it in".into());
                }
                let mut s = String::new();
                io::stdin().read_to_string(&mut s).map_err(|e| format!("reading the prompt from stdin: {e}"))?;
                s
            } else {
                text.join(" ")
            };
            let text = text.trim_end_matches('\n').to_string();
            if text.trim().is_empty() {
                return Err("send: the prompt is empty".into());
            }
            Request::Send { target: target.clone(), text, force: has(&["--force", "-f"]) }
        }
        "read" => Request::Read { target: one("agent")?, lines: number(&["--lines", "-n"], READ_LINES as u64)?.clamp(1, 10_000) as usize },
        "wait" => {
            if pos.is_empty() {
                return Err("wait needs at least one agent".into());
            }
            Request::Wait { targets: pos.clone(), all: has(&["--all"]), timeout_secs: number(&["--timeout", "-t"], WAIT_SECS)? }
        }
        "spawn" => {
            let kind = one("agent kind (claude, codex, grok, opencode, cursor, copilot, muse, gemini, antigravity, amp, shell or custom)")?;
            let cwd = value(&["--cwd"]).map(|d| absolute(app::expand(&d), &cwd)).unwrap_or(cwd);
            Request::Spawn {
                kind,
                name: value(&["--name"]).filter(|n| !n.trim().is_empty()),
                cwd,
                command: value(&["--args"]).filter(|s| !s.trim().is_empty()),
                prompt: value(&["--prompt"]).filter(|s| !s.trim().is_empty()),
                worktree: has(&["--worktree"]),
            }
        }
        "close" => Request::Close { target: one("agent")?, force: has(&["--force", "-f"]), clean: has(&["--clean"]) },
        "events" => Request::Events { targets: pos.clone() },
        _ => unreachable!(),
    })
}

/// `trix args <agent> [--clear | <args…>]`. Everything after the agent is
/// the new arguments, flags included (they are the point: `--model …`), so
/// this doesn't go through the option parser. One word is taken as already
/// written for a shell (`trix args web "--model x --effort high"`); several
/// are quoted back together, so `-- --allow-tool 'shell(trix:*)'` survives.
fn parse_args(rest: &[String]) -> Result<Request, String> {
    let rest = match rest.first() {
        Some(f) if f == "--" => &rest[1..],
        _ => rest,
    };
    let (target, words) = rest.split_first().ok_or("args needs an agent (and the new arguments, or --clear)")?;
    let (words, raw) = match words.first() {
        Some(f) if f == "--" => (&words[1..], true),
        _ => (words, false),
    };
    let (set, clear) = match words {
        [] => (None, false),
        [c] if c == "--clear" && !raw => (None, true),
        [one] => (Some(one.trim().to_string()), false),
        many => (Some(shell_words::join(many)), false),
    };
    if let Some(s) = &set {
        if s.is_empty() {
            return Err("args: the arguments are empty (use --clear to remove them)".into());
        }
        shell_words::split(s).map_err(|e| format!("args: can't split '{s}': {e}"))?;
    }
    Ok(Request::Args { target: target.clone(), set, clear })
}

fn absolute(p: PathBuf, cwd: &std::path::Path) -> PathBuf {
    if p.is_absolute() { p } else { cwd.join(p) }
}

/// The pane this process runs in, when it is one of this session's.
pub fn caller() -> Option<u32> {
    if std::env::var("TRIX_SESSION").ok()? != session::name() {
        return None;
    }
    std::env::var("TRIX_AGENT_ID").ok()?.parse().ok()
}

/// Send one request, print the reply, exit with its code.
pub fn run(req: Request) -> ! {
    let wait = match &req {
        Request::Wait { timeout_secs, .. } => Some(*timeout_secs),
        // Making a worktree in a big repo can take a while.
        Request::Spawn { .. } => Some(50),
        // Asks every session and git before it removes anything.
        Request::Close { clean: true, .. } => Some(50),
        _ => None,
    };
    let reply = match session::control(&ClientMsg::Control { protocol: CONTROL, from: caller(), req }, wait) {
        Err(e) => Reply { code: 1, err: e, ..Reply::default() },
        Ok(r) => r,
    };
    print!("{}", reply.out);
    if !reply.err.is_empty() {
        eprintln!("trix: {}", reply.err);
    }
    std::process::exit(reply.code);
}

// ───────────────────────────── server side ─────────────────────────────

/// A `trix wait` that hasn't been answered yet.
pub struct Waiter {
    stream: UnixStream,
    agents: Vec<u32>,
    all: bool,
    deadline: Option<Instant>,
}

pub fn reply(stream: &mut UnixStream, r: &Reply) {
    let json = serde_json::to_vec(r).unwrap_or_default();
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let _ = session::write_frame(stream, TEXT, &json);
}

pub fn handle(app: &mut App, mut stream: UnixStream, from: Option<u32>, req: Request, sandboxed: bool) {
    if sandboxed && let Some(what) = outside_the_sandbox(&req) {
        let err = format!("a command in a sandbox can't {what}: that would run outside the sandbox. Ask the user to do it, or run it outside the sandbox");
        return reply(&mut stream, &Reply::fail(err));
    }
    if let Request::Events { targets } = &req {
        return crate::events::subscribe(app, stream, targets);
    }
    if let Request::Wait { targets, all, timeout_secs } = req {
        match wait(app, from, &targets) {
            Ok(agents) => {
                // Too far off to represent is the same as no deadline.
                let deadline = (timeout_secs > 0).then(|| Instant::now().checked_add(Duration::from_secs(timeout_secs))).flatten();
                app.waiters.push(Waiter { stream, agents, all, deadline });
                poll(app);
            }
            Err(e) => reply(&mut stream, &Reply::fail(e)),
        }
        return;
    }
    // Someone is using the session, if not from a terminal.
    if matches!(req, Request::Send { .. } | Request::Spawn { .. }) {
        app.clock.active(std::time::SystemTime::now());
    }
    if let Request::Mission(op) = &req {
        if op.read_only() {
            let r = mission_request(app, op.clone());
            return reply(&mut stream, &r);
        }
        if op.report() {
            // Bind reports to the actual process, never a claimed TRIX_AGENT_ID.
            let pane = match pane_of(app, crate::platform::peer_pid(&stream)) {
                Pane::Agent(name) => app.agents.iter().find(|a| a.name == name).map(|a| a.id),
                _ => None,
            };
            return app.mission_report(stream, pane, op.clone());
        }
    }
    if matches!(req, Request::Send { .. } | Request::Case { .. } | Request::Mission(_)) {
        // The kernel's word for who's asking, or the pane's own if it names
        // one: either way an agent is never taken for you. In none of this
        // session's panes, it may be in another session's agent's.
        let peer = crate::platform::peer_pid(&stream);
        let asker = match resolve_caller(app, peer, from, &req) {
            Caller::Known(asker) => asker,
            Caller::AskElsewhere(pid) => return ask_elsewhere(app, stream, from, req, pid),
            Caller::Unknown => return reply(&mut stream, &Reply::fail("trix couldn't tell who's asking (no peer pid); try again from your terminal")),
        };
        let r = as_asker(app, from, asker.as_ref(), req);
        return reply(&mut stream, &r);
    }
    let r = match req {
        Request::Occupied => {
            let dirs = app.agents.iter().flat_map(|a| [a.cwd.clone(), a.live_cwd()]).chain(app.saved_unopened().map(|a| a.cwd.clone())).chain(app.pending_dirs().cloned());
            Reply::ok(serde_json::to_string(&crate::worktree::occupied(dirs)).unwrap_or_default())
        }
        Request::List { json: true } => Reply::ok(listing_json(app, from)),
        Request::List { json: false } => Reply::ok(app.listing()),
        Request::Read { target, lines } => read(app, &target, lines),
        Request::Spawn { kind, name, cwd, command, prompt, worktree } => match spawn_spec(app, &kind, name, cwd, command, prompt) {
            Err(e) => e,
            Ok(spec) => {
                let by = caller_name(app, from);
                if worktree {
                    app.queue_checkout(spec, app::checkout::Origin::Cli(stream, by));
                    return;
                }
                start_spawn(app, spec, by, None)
            }
        },
        Request::Close { target, force, clean } => match close(app, from, &target, force, clean) {
            Ok(Closed::Said(r)) => r,
            Ok(Closed::Later(name, left)) => return after_close(stream, name, left, clean),
            Err(r) => r,
        },
        Request::Args { target, set, clear } => extra_args(app, from, &target, set, clear),
        Request::Layout => Reply::ok(serde_json::to_string(&app.open_agents()).unwrap_or_default()),
        Request::Open { name, agents, resume } => crate::layout::open(app, from, &name, agents, resume),
        Request::Whose { pid } => Reply::ok(serde_json::to_string(&pane_of(app, Some(pid))).unwrap_or_default()),
        Request::Wait { .. } | Request::Events { .. } | Request::Send { .. } | Request::Case { .. } | Request::Mission(_) => unreachable!(),
    };
    reply(&mut stream, &r);
}

fn mission_request(app: &mut App, op: crate::mission::Op) -> Reply {
    let start = matches!(op, crate::mission::Op::Start { .. });
    match app.mission_command(op) {
        Ok(text) => {
            let mut reply = Reply::ok(format!("{}\n", text.trim_end()));
            if start && let Some(warning) = app.missions.start_warning(&text) {
                reply.err = format!("{warning}. The budget only counts reported, priced usage.");
            }
            reply
        }
        Err(e) => Reply::fail(e),
    }
}

/// A send or a case request, from `asker` (`None`: you).
fn as_asker(app: &mut App, from: Option<u32>, asker: Option<&Asker>, req: Request) -> Reply {
    match req {
        Request::Send { target, text, force } => send(app, from, asker.map(Asker::name), &target, &text, force),
        Request::Case { id, op } => case_request(app, asker, &id, op),
        Request::Mission(_) if asker.is_some() => Reply::fail("only the user can manage missions"),
        Request::Mission(op) => mission_request(app, op),
        _ => unreachable!(),
    }
}

/// Whose pane the process `peer` is in, by the kernel, or an agent's if the
/// pane it says it's in (`from`) is one.
fn who_asks(app: &App, peer: Option<u32>, from: Option<u32>) -> Pane {
    match pane_of(app, peer) {
        Pane::Agent(name) => Pane::Agent(name),
        here => match caller_name(app, from).filter(|n| app.agents.iter().any(|a| a.name == *n && a.kind != Kind::Shell)) {
            Some(name) => Pane::Agent(name),
            None => here,
        },
    }
}

#[derive(Debug, PartialEq)]
enum Caller {
    Known(Option<Asker>),
    AskElsewhere(u32),
    /// Outside every pane here on a request that must check other sessions,
    /// with no peer pid from the kernel to ask them about: fail closed.
    Unknown,
}

fn resolve_caller(app: &App, peer: Option<u32>, from: Option<u32>, req: &Request) -> Caller {
    match who_asks(app, peer, from) {
        Pane::Agent(name) => Caller::Known(Some(Asker::Agent(name))),
        Pane::Outside if needs_everyone(app, req) => match peer {
            Some(pid) => Caller::AskElsewhere(pid),
            None => Caller::Unknown,
        },
        Pane::Shell | Pane::Outside => Caller::Known(None),
    }
}

/// Does it matter whether a request from outside every pane here is from
/// another session's agent? For a case, and for a send into a case's pane.
fn needs_everyone(app: &App, req: &Request) -> bool {
    match req {
        Request::Case { .. } | Request::Mission(_) => true,
        Request::Send { target, .. } => find(app, target).is_ok_and(|i| is_case_pane(app, &app.agents[i])),
        _ => false,
    }
}

/// Ask every other session, on a thread of its own, whether `pid` is in
/// one of their agents' panes, then answer `req` from the loop
/// (`asked`). `trix -s B case approve` run in session A's agent comes to B
/// from none of B's panes.
fn ask_elsewhere(app: &App, stream: UnixStream, from: Option<u32>, req: Request, pid: u32) {
    let tx = app.sender();
    let me = session::name().to_string();
    let started = std::thread::Builder::new().name("trix-whose".into()).spawn(move || {
        let elsewhere = elsewhere(&me, pid);
        let _ = tx.send(app::AppEvent::Session(session::SessionEvent::Asked { stream, from, req, elsewhere }));
    });
    if started.is_err() {
        eprintln!("trix: couldn't start asking the other sessions who's asking");
    }
}

/// What every other running session says of `pid`, all asked at once.
fn elsewhere(me: &str, pid: u32) -> Elsewhere {
    if cfg!(test) {
        return Elsewhere::default();
    }
    let mut answers: Vec<(String, Option<Pane>)> = Vec::new();
    let mut asks = Vec::new();
    for s in session::candidates().into_iter().filter(|s| s != me) {
        let Some(stream) = session::connect_to(&s) else { continue };
        let name = s.clone();
        match std::thread::Builder::new().name("trix-whose-peer".into()).spawn(move || (s, whose_over(stream, pid, WHOSE_WAIT))) {
            Ok(h) => asks.push((name, h)),
            Err(e) => {
                eprintln!("trix: couldn't ask session {name} who's asking: {e}");
                answers.push((name, None));
            }
        }
    }
    for (name, h) in asks {
        answers.push(h.join().unwrap_or((name, None)));
    }
    let mut known: Vec<String> = session::candidates();
    known.extend(crate::state::saved_workspaces().into_iter().map(|(s, _)| s));
    settle(me, pid, answers, &crate::holder::live_holders(), &known, &|p| crate::platform::args_of(p).is_some_and(|a| trix_host(&a)))
}

/// What the sessions' answers come to. A process with no trix holder or
/// server among its forebears is in no session's pane: it's you, though a
/// session didn't answer (it can't be hiding an agent there). One under a
/// holder no answering session claims is held, or, if the holder is a
/// silent session's, left to what's said of silence. `is_host`: a process
/// that is a trix holder or server, by what it runs.
fn settle(me: &str, pid: u32, answers: Vec<(String, Option<Pane>)>, holders: &[(String, u32)], known: &[String], is_host: &dyn Fn(u32) -> bool) -> Elsewhere {
    // Those that answered, or at least took the call, have a server.
    let running: Vec<String> = std::iter::once(me.to_string()).chain(answers.iter().map(|(s, _)| s.clone())).collect();
    let mut out = from_answers(answers);
    if out.agent.is_some() || out.shell {
        return out;
    }
    let forebears = ancestry(pid);
    if !forebears.iter().any(|&p| holders.iter().any(|(_, h)| *h == p) || is_host(p)) {
        out.silent.clear();
        return out;
    }
    let silent = |hash: &str| out.silent.iter().any(|s| crate::hooks::short_hash(s) == hash);
    out.held = held_pane(&forebears, holders).filter(|hash| !silent(hash)).map(|hash| held_by(&hash, known, &running));
    out
}

/// `pid` and its parents, then its session's leader (the program a holder
/// started, for a process that left its pane) and that one's parents.
fn ancestry(pid: u32) -> Vec<u32> {
    let chain = |from: u32| {
        let mut out = vec![from];
        while out.len() < 64 {
            match out.last().and_then(|&p| crate::platform::parent_of(p)).filter(|&p| p > 1) {
                Some(p) => out.push(p),
                None => break,
            }
        }
        out
    };
    let mine = crate::platform::session_of(std::process::id());
    let leader = crate::platform::session_of(pid).filter(|&sid| sid > 1 && Some(sid) != mine);
    chain(pid).into_iter().chain(leader.map(chain).into_iter().flatten()).collect()
}

pub(crate) fn pane_hash(pid: u32) -> Option<String> {
    held_pane(&ancestry(pid), &crate::holder::live_holders())
}

/// Is this a trix holder or server, by its arguments: `trix holder`,
/// `trix server`, or the same after `-s <session>`. A pane's program runs
/// under one of them (under the server when its holder couldn't start).
pub(crate) fn trix_host(args: &[String]) -> bool {
    let named_trix = args.first().and_then(|a| std::path::Path::new(a).file_name()).is_some_and(|n| n.to_string_lossy().starts_with("trix"));
    let what = match args.get(1).map(String::as_str) {
        Some("-s" | "--session") => args.get(3),
        _ => args.get(1),
    };
    named_trix && what.is_some_and(|w| w == "holder" || w == "server")
}

/// The session (by hash) of the holder among `forebears` (`ancestry`), if
/// there's one. Asked only of a process no server claimed: a holder whose
/// server is gone, or doesn't show it (one newer than it). No one types
/// into such a pane (keys reach a pane only through a server), so what
/// runs there was started by its program: never you.
fn held_pane(forebears: &[u32], holders: &[(String, u32)]) -> Option<String> {
    forebears.iter().find_map(|&p| holders.iter().find(|(_, h)| *h == p).map(|(hash, _)| hash.clone()))
}

/// Who a held pane of the session hashed `hash` is, said for an error:
/// `known` sessions name the hash, `running` ones have a server.
fn held_by(hash: &str, known: &[String], running: &[String]) -> String {
    match known.iter().chain(running).find(|s| crate::hooks::short_hash(s) == hash) {
        Some(s) if running.contains(s) => format!("a pane of session {s} that its server doesn't show"),
        Some(s) => format!("a pane left running by session {s}'s stopped server"),
        None => "a pane left running by a stopped trix server".to_string(),
    }
}

/// Ask the server at the end of `stream` whose `pid` is. `None`: it didn't
/// say, in time or at all (an older server hangs up on a request it
/// doesn't know).
fn whose_over(mut stream: UnixStream, pid: u32, wait: Duration) -> Option<Pane> {
    let ask = ClientMsg::Control { protocol: CONTROL, from: None, req: Request::Whose { pid } };
    let _ = stream.set_write_timeout(Some(wait));
    session::send_msg(&mut stream, &ask).ok()?;
    let _ = stream.set_read_timeout(Some(wait));
    let (TEXT, p) = session::read_frame(&mut stream).ok()? else { return None };
    let r: Reply = serde_json::from_slice(&p).ok()?;
    if r.code != 0 {
        return None;
    }
    serde_json::from_str(&r.out).ok()
}

/// The sessions' answers, `None` for one that didn't give one.
fn from_answers(answers: impl IntoIterator<Item = (String, Option<Pane>)>) -> Elsewhere {
    let mut out = Elsewhere::default();
    for (s, answer) in answers {
        match answer {
            Some(Pane::Agent(name)) if out.agent.is_none() => out.agent = Some((name, s)),
            Some(Pane::Shell) => out.shell = true,
            None => out.silent.push(s),
            _ => {}
        }
    }
    out
}

/// Who's asking, now that the other sessions had their say: an agent of
/// one of them (named with its session), a held pane no server shows
/// (never you, and never a role's agent, which its case's server sees), or
/// you. A session that didn't answer might have been an agent's: only the
/// user approves, aborts, answers or types into a case's pane, so those
/// are refused. A report still has its role's check, which you pass.
fn asker_elsewhere(elsewhere: &Elsewhere, req: &Request) -> Result<Option<Asker>, String> {
    if let Some((name, s)) = &elsewhere.agent {
        return Ok(Some(Asker::Agent(format!("{name}, session {s}"))));
    }
    if let Some(held) = &elsewhere.held {
        return Ok(Some(Asker::Held(held.clone())));
    }
    let what = match req {
        Request::Case { op: crate::case::Op::Submit { .. }, .. } => return Ok(None),
        Request::Case { .. } => "approve, abort or answer a case",
        Request::Mission(_) => "manage missions",
        _ => "type into a triage case's pane",
    };
    match elsewhere.silent.as_slice() {
        [] => Ok(None),
        silent => {
            let (sessions, it) = if silent.len() == 1 { (format!("session {}", silent[0]), "it") } else { (format!("sessions {}", silent.join(", ")), "they") };
            Err(format!(
                "only the user may {what}, and trix can't tell this is you: this runs in a trix pane, and {sessions} didn't say whether it's one of {} agents' ({it} may be busy, or from an older trix). Try again, restart {sessions} on this trix, or run it from a terminal outside trix",
                if silent.len() == 1 { "its" } else { "their" }
            ))
        }
    }
}

/// `req`, once `ask_elsewhere` heard back.
pub fn asked(app: &mut App, mut stream: UnixStream, from: Option<u32>, req: Request, elsewhere: Elsewhere) {
    let r = match asker_elsewhere(&elsewhere, &req) {
        Ok(asker) => as_asker(app, from, asker.as_ref(), req),
        Err(e) => Reply::fail(e),
    };
    reply(&mut stream, &r);
}

/// The pane the process `pid` runs in: its parents, up to an agent's
/// program or holder. A shell's pane is yours, and so is a process outside
/// trix (as far as this session knows).
/// A process that left its pane on purpose (forked twice, so its parent is
/// init) is still found by its session: each agent leads its own, and the
/// orphan keeps it unless it starts another. Best effort against one that
/// does that too.
fn pane_of(app: &App, pid: Option<u32>) -> Pane {
    let Some(peer) = pid else { return Pane::Outside };
    let pane = |p: u32| app.agents.iter().find(|a| a.pid == p || a.holder == Some(p));
    let mut pid = peer;
    let mut found = None;
    for _ in 0..64 {
        if let Some(a) = pane(pid) {
            found = Some(a);
            break;
        }
        match crate::platform::parent_of(pid).filter(|&p| p > 1) {
            Some(p) => pid = p,
            None => break,
        }
    }
    match found.or_else(|| crate::platform::session_of(peer).filter(|&sid| sid > 1 && Some(sid) != crate::platform::session_of(std::process::id())).and_then(pane)) {
        None => Pane::Outside,
        Some(a) if a.kind == Kind::Shell => Pane::Shell,
        Some(a) => Pane::Agent(a.name.clone()),
    }
}

/// The pane a triage case runs in (`trix case run <id>`), by its command:
/// it takes stdin lines as your answers, so no agent may type into it.
pub(crate) fn is_case_pane(app: &App, a: &crate::agent::Agent) -> bool {
    let words = app.specs.get(&a.id).and_then(|s| s.command.as_deref()).and_then(|c| shell_words::split(c).ok()).unwrap_or_default();
    a.kind == Kind::Custom && (matches!(words.as_slice(), [.., c, r, _] if c == "case" && r == "run") || a.command_line.contains(" case run "))
}

/// `trix case …` in the server. An approve or abort is typed into the
/// case's pane, where the runner takes its answers.
fn case_request(app: &mut App, agent: Option<&Asker>, id: &str, op: crate::case::Op) -> Reply {
    match crate::case::handle(&crate::case::root(), agent, id, op) {
        Err(e) => Reply::fail(e),
        Ok((out, None)) => Reply::ok(out),
        Ok((out, Some(key))) => match app.agents.iter_mut().find(|a| a.name == id && a.state != State::Exited) {
            Some(pane) => {
                pane.submit(vec![key as u8]);
                Reply::ok(out)
            }
            None => Reply::fail(format!("case {id}'s pane isn't running: it comes back when the workspace is restored")),
        },
    }
}

pub(crate) fn caller_name(app: &App, from: Option<u32>) -> Option<String> {
    let id = from?;
    app.agents.iter().find(|a| a.id == id).map(|a| a.name.clone())
}

/// An agent by exact name, or by its bound number.
pub fn resolve_numbered<'a>(agents: impl ExactSizeIterator<Item = (&'a str, usize)> + Clone, target: &str) -> Result<usize, String> {
    let exact: Vec<usize> = agents.clone().enumerate().filter(|(_, (n, _))| *n == target).map(|(i, _)| i).collect();
    match exact.as_slice() {
        [i] => return Ok(*i),
        [] => {}
        _ => return Err(format!("{} agents are named '{target}' — rename one (alt+r), or use its number", exact.len())),
    }
    if let Ok(n) = target.parse::<usize>()
        && n > 0
        && let Some(i) = agents.clone().position(|(_, num)| num == n)
    {
        return Ok(i);
    }
    if agents.len() == 0 {
        return Err(format!("no agent '{target}': the workspace is empty"));
    }
    let have: Vec<&str> = agents.map(|(n, _)| n).collect();
    Err(format!("no agent '{target}' (agents: {})", have.join(", ")))
}

fn find(app: &App, target: &str) -> Result<usize, String> {
    resolve_numbered(app.agents.iter().enumerate().map(|(i, a)| (a.name.as_str(), app.agent_number(i))), target)
}

fn not_self(a: &Agent, from: Option<u32>, what: &str) -> Result<(), String> {
    if from == Some(a.id) { Err(format!("'{}' is you — an agent can't {what} itself", a.name)) } else { Ok(()) }
}

/// Why `send` won't type into this agent, if it won't.
pub fn send_refusal(a: &Agent) -> Option<String> {
    if !a.kind.is_agent() {
        return Some(format!("'{}' is a shell: the prompt would run as a command (--force to type it anyway)", a.name));
    }
    match a.state {
        State::Idle | State::Working | State::Done => {
            // Hooked agents report turn ends via hooks, so `Done` (and `Idle`
            // after a turn) are back at the input prompt. Still inspect the
            // live dialog region at the bottom while `Working` (hook lag,
            // parallel tools, or screen-only approvals), before the first turn
            // (`SessionStart` arrives before startup trust dialogs), or for
            // unhooked agents.
            let check_screen = match a.state {
                State::Working => true,
                State::Idle => !a.hooked || !a.turn_seen,
                State::Done => !a.hooked,
                _ => false,
            };
            if check_screen && a.screen_live_prompt() {
                Some(format!(
                    "'{}' has a prompt on screen: Enter would answer it — leave it to the human, or --force",
                    a.name
                ))
            } else {
                None
            }
        }
        State::Blocked => Some(format!(
            "'{}' needs you ({}): Enter would answer that prompt — leave it to the human, or --force",
            a.name,
            crate::hooks::one_line(&a.activity, 60)
        )),
        State::Starting => Some(match &a.installing {
            Some(what) => format!("'{}' is still {what} — `trix wait` for it first", a.name),
            None => format!("'{}' is still starting (it may be on a trust dialog) — `trix wait` for it first", a.name),
        }),
        State::Exited => Some(format!("'{}' has exited", a.name)),
    }
}

fn send(app: &mut App, from: Option<u32>, asker: Option<&str>, target: &str, text: &str, force: bool) -> Reply {
    let i = match find(app, target) {
        Ok(i) => i,
        Err(e) => return Reply::fail(e),
    };
    // What's typed there is your answer: a merge, an abort. Not even --force.
    if let Some(who) = asker
        && is_case_pane(app, &app.agents[i])
    {
        return Reply::fail(format!("'{}' is a triage case's pane: only the user answers it, not {who}", app.agents[i].name));
    }
    if let Err(e) = not_self(&app.agents[i], from, "send to") {
        return Reply::fail(e);
    }
    let a = &app.agents[i];
    if let Some(why) = send_refusal(a)
        && (!force || a.state == State::Exited)
    {
        return Reply::fail(why);
    }
    let by = caller_name(app, from);
    let a = &mut app.agents[i];
    let mode = *a.term.lock().mode();
    a.submit(crate::input::encode_paste(text, mode));
    a.prompted = Some(Instant::now());
    if by.is_some() {
        a.managed_by = by.clone();
    }
    let name = a.name.clone();
    let who = by.unwrap_or_else(|| "trix send".into());
    app.toast(format!("{who} → {name}: {}", crate::hooks::one_line(text, 50)), ToastKind::Info);
    Reply::ok(format!("sent to {name}\n"))
}

fn read(app: &App, target: &str, lines: usize) -> Reply {
    match find(app, target) {
        Ok(i) => {
            let a = &app.agents[i];
            let mut text = crate::search::tail(&a.term.lock(), lines).join("\n");
            text.push('\n');
            Reply::ok(text)
        }
        Err(e) => Reply::fail(e),
    }
}

fn wait(app: &App, from: Option<u32>, targets: &[String]) -> Result<Vec<u32>, String> {
    let mut ids = Vec::new();
    for t in targets {
        let a = &app.agents[find(app, t)?];
        not_self(a, from, "wait for")?;
        if !ids.contains(&a.id) {
            ids.push(a.id);
        }
    }
    Ok(ids)
}

/// Has this agent stopped working, for `wait`? A prompt just sent counts as
/// work until the agent shows it started (or clearly never will).
pub fn settled(a: &Agent, now: Instant) -> bool {
    if a.state == State::Exited {
        return true;
    }
    if !matches!(a.state, State::Idle | State::Done | State::Blocked) {
        return false;
    }
    let since = a.prompted.map(|t| now.saturating_duration_since(t));
    // A shell is done when it is back at its prompt; give a typed command a
    // moment to start first.
    if a.kind == Kind::Shell {
        return since.is_none_or(|s| s > Duration::from_millis(500)) && !a.running_command();
    }
    let Some(since) = since else { return true };
    if a.hooked || a.reported {
        // It will say when its turn starts.
        return since > SEND_GRACE;
    }
    // Nothing reports for it: done once its output has settled.
    since > Duration::from_secs(2) && now.saturating_duration_since(a.last_output) > Duration::from_secs(2)
}

fn status_line(a: &Agent) -> String {
    let state = match a.state {
        State::Blocked => "needs-you",
        s => s.label(),
    };
    format!("{}\t{state}\t{}\n", a.name, crate::hooks::one_line(&a.activity, 80))
}

/// Answer every `wait` whose agents have settled, timed out or gone away.
pub fn poll(app: &mut App) {
    if app.waiters.is_empty() {
        return;
    }
    let now = Instant::now();
    let waiters = std::mem::take(&mut app.waiters);
    for mut w in waiters {
        let present: Vec<&Agent> = w.agents.iter().filter_map(|id| app.agents.iter().find(|a| a.id == *id)).collect();
        let gone = w.agents.len() - present.len();
        let done: Vec<&Agent> = present.iter().copied().filter(|a| settled(a, now)).collect();
        // Without --all, a target closed while waited on has stopped too.
        let finished = if w.all { done.len() == present.len() } else { !done.is_empty() || gone > 0 };
        if finished {
            let out: String = (if w.all { &present } else { &done }).iter().map(|a| status_line(a)).collect();
            let r = match gone {
                0 => Reply::ok(out),
                n => Reply { code: 1, out, err: format!("{n} of the agents waited for {} closed", if n == 1 { "was" } else { "were" }) },
            };
            reply(&mut w.stream, &r);
        } else if w.deadline.is_some_and(|d| now >= d) {
            let out: String = present.iter().map(|a| status_line(a)).collect();
            let busy: Vec<&str> = present.iter().filter(|a| !settled(a, now)).map(|a| a.name.as_str()).collect();
            let err = format!("timed out with {} still working — wait again", busy.join(", "));
            reply(&mut w.stream, &Reply { code: 124, out, err });
        } else if hung_up(&w.stream) {
            // The waiting client gave up (^C, its tool timed out).
        } else {
            app.waiters.push(w);
        }
    }
}

/// The workspace is going away: let every waiting client know why.
pub fn stop_all(app: &mut App, why: &str) {
    for mut w in std::mem::take(&mut app.waiters) {
        reply(&mut w.stream, &Reply::fail(why));
    }
    crate::events::stop_all(app);
}

/// Did the other end close? (EOF on a peek; a waiting client never writes.)
pub(crate) fn hung_up(s: &UnixStream) -> bool {
    let mut b = [0u8; 1];
    let n = unsafe { libc::recv(s.as_raw_fd(), b.as_mut_ptr().cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    n == 0 || (n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock)
}

/// What a command inside an agent's sandbox may not ask trix for, because
/// trix would do it outside the sandbox: run a shell or any command, type
/// into a permission prompt, change how agents start, take over or stop the
/// workspace. Reading, waiting, sending prompts and starting agents as they
/// normally start stay open, so sandboxed agents can still work with others.
fn outside_the_sandbox(req: &Request) -> Option<&'static str> {
    match req {
        Request::Mission(op) if !op.report() && !op.read_only() => Some("manage missions"),
        Request::Send { force: true, .. } => Some("send --force (it could answer another agent's permission prompt)"),
        Request::Spawn { kind, .. } if matches!(kind_of(kind), Some(Kind::Shell | Kind::Custom)) => Some("start a shell or a custom command"),
        Request::Spawn { command: Some(c), .. } if !c.trim().is_empty() => Some("start an agent with --args"),
        Request::Close { force: true, .. } => Some("close --force"),
        Request::Close { clean: true, .. } => Some("close --clean (it removes a worktree and its branch)"),
        Request::Args { set, clear, .. } if set.is_some() || *clear => Some("change the arguments an agent starts with"),
        Request::Open { .. } => Some("open a layout (its agents can have any arguments and commands)"),
        Request::Case { op: crate::case::Op::Approve | crate::case::Op::Abort | crate::case::Op::Answer { .. }, .. } => Some("approve, abort or answer a triage case"),
        _ => None,
    }
}

fn kind_of(label: &str) -> Option<Kind> {
    Kind::from_label(label).or(match label {
        "sh" => Some(Kind::Shell),
        "cursor-agent" => Some(Kind::Cursor),
        "agy" => Some(Kind::Antigravity),
        _ => None,
    })
}

fn spawn_spec(app: &App, kind: &str, name: Option<String>, cwd: PathBuf, command: Option<String>, prompt: Option<String>) -> Result<Spawn, Reply> {
    let Some(kind) = kind_of(kind) else {
        return Err(Reply::fail(format!("unknown agent kind '{kind}' (claude, codex, grok, opencode, cursor, copilot, muse, gemini, antigravity, amp, shell or custom)")));
    };
    if !cwd.is_dir() {
        return Err(Reply::fail(format!("folder not found: {}", app::tilde(&cwd))));
    }
    if kind == Kind::Custom && command.is_none() {
        return Err(Reply::fail("custom agents need a command: --args '<command>'"));
    }
    if prompt.is_some() && !kind.is_agent() {
        return Err(Reply::fail("a shell takes no prompt (start it, then `trix send --force`)"));
    }
    if prompt.is_some() && kind == Kind::Custom {
        return Err(Reply::fail("a custom command takes no prompt: put it in --args, or start it and `trix send` it"));
    }
    let name = match name {
        Some(n) => {
            let n = n.trim().to_string();
            if app::only_digits(&n) {
                return Err(Reply::fail(format!("'{n}' can't be a name: a number means the agent at that position in `trix ls`")));
            }
            if app.pending_name(&n) || app.agents.iter().any(|a| a.name == n) {
                return Err(Reply::fail(format!("there is already an agent named '{n}'")));
            }
            n
        }
        None => {
            let base = cwd.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| kind.label().into());
            app.unique_name(&app::slug(&base))
        }
    };
    Ok(Spawn { kind, name, cwd, command, prompt, branch_note: None, resume: None, fork: false, runtime: Default::default() })
}

pub(crate) fn start_spawn(app: &mut App, spec: Spawn, by: Option<String>, warning: Option<String>) -> Reply {
    let (name, cwd, kind) = (spec.name.clone(), spec.cwd.clone(), spec.kind);
    let warning = warning.unwrap_or_default();
    if !warning.is_empty() {
        app.toast(format!("{name}: {warning}"), ToastKind::Bad);
    }
    match app.spawn_quiet(spec) {
        Ok(id) => {
            if let Some(a) = app.agents.iter_mut().find(|a| a.id == id) {
                a.managed_by = by.clone();
            }
            let who = by.unwrap_or_else(|| "trix spawn".into());
            app.toast(format!("{who} started {name}"), ToastKind::Info);
            Reply { err: warning, ..Reply::ok(format!("{name}\t{}\n", app::tilde(&cwd))) }
        }
        Err(e) => Reply::fail(format!("could not start {}: {e}", kind.label())),
    }
}

/// What `trix close` came to: said now, or (`--clean`) the worktrees to
/// look at and remove off this thread first.
enum Closed {
    Said(Reply),
    Later(String, Vec<(PathBuf, crate::app::Users)>),
}

fn close(app: &mut App, from: Option<u32>, target: &str, force: bool, clean: bool) -> Result<Closed, Reply> {
    let i = find(app, target).map_err(Reply::fail)?;
    let a = &app.agents[i];
    not_self(a, from, "close").map_err(Reply::fail)?;
    if !force && matches!(a.state, State::Working | State::Blocked | State::Starting) {
        let what = if a.state == State::Blocked { "needs you" } else { &format!("is {}", a.state.label()) };
        return Err(Reply::fail(format!("'{}' {what} — --force to stop it anyway", a.name)));
    }
    let (id, name) = (a.id, a.name.clone());
    let left = app.close_leaving(id);
    if !left.is_empty() {
        return Ok(Closed::Later(name, left));
    }
    let mut r = Reply::ok(format!("closed {name}\n"));
    if clean {
        r.err = format!("{name} wasn't the last agent in a worktree of trix's: nothing to clean up");
    }
    Ok(Closed::Said(r))
}

/// `trix close`'s second half, on its own thread, for the worktrees the
/// agent left: each is looked at (who uses it, what it holds). A plain
/// close says on stderr that each was kept, and what would remove it or why
/// it stays. `--clean` removes each that nothing keeps, by the same checks
/// and `cleanup::remove` as the review's X; one that stays is a failure,
/// with why.
fn after_close(mut stream: UnixStream, name: String, left: Vec<(PathBuf, crate::app::Users)>, clean: bool) {
    let started = std::thread::Builder::new().name("trix-close-after".into()).spawn(move || {
        let mut r = Reply::ok(format!("closed {name}\n"));
        let mut errs = Vec::new();
        for (tree, users) in left {
            let users = users();
            let again = users.clone();
            let found = crate::offer::look(&tree, move || users);
            if !clean {
                errs.extend(found.map(|f| crate::offer::kept(&f, crate::offer::Told::Cli)));
                continue;
            }
            let done = match found {
                None => Err(format!("kept {}: it isn't a git worktree any more", crate::app::tilde(&tree))),
                Some(f) if !f.removable() => Err(crate::offer::kept(&f, crate::offer::Told::Cli)),
                Some(f) => crate::offer::remove(&f, move || again),
            };
            match done {
                Ok(said) => r.out.push_str(&format!("{said}\n")),
                Err(e) => errs.push(e),
            }
        }
        if clean && !errs.is_empty() {
            r.code = 1;
        }
        r.err = errs.join("\n");
        reply(&mut stream, &r);
    });
    if started.is_err() {
        eprintln!("trix: couldn't start cleaning up after closing an agent");
    }
}

/// Show or change the extra arguments an agent starts with. A change is
/// saved with the workspace and used the next time trix starts the agent
/// (a restore, or `trix layout save`); the agent running now keeps the ones
/// it started with. An agent may change its own: fixing your own launch
/// flags is the main use.
fn extra_args(app: &mut App, from: Option<u32>, target: &str, set: Option<String>, clear: bool) -> Reply {
    let i = match find(app, target) {
        Ok(i) => i,
        Err(e) => return Reply::fail(e),
    };
    let (id, name, kind) = (app.agents[i].id, app.agents[i].name.clone(), app.agents[i].kind);
    if kind == Kind::Shell {
        return Reply::fail(format!("'{name}' is a shell: shells take no extra arguments"));
    }
    if kind == Kind::Custom && clear {
        return Reply::fail(format!("'{name}' is a custom command: its arguments are the command, so it can't go without"));
    }
    let Some(args) = app.extra_args_mut(id) else {
        return Reply::fail(format!("'{name}' has no saved launch to change"));
    };
    if set.is_none() && !clear {
        return Reply::ok(args.as_deref().map(|a| format!("{a}\n")).unwrap_or_default());
    }
    let old = std::mem::replace(args, set.clone());
    let what = set.as_deref().unwrap_or("no extra arguments");
    let was = old.map(|o| format!(" (was: {o})")).unwrap_or_default();
    if from != Some(id) {
        let who = caller_name(app, from).unwrap_or_else(|| "trix args".into());
        app.toast(format!("{who} → {name}: args {what}"), ToastKind::Info);
    }
    Reply::ok(format!("{name} will start with: {what}{was}\n"))
}

#[derive(Serialize)]
struct JsonAgent<'a> {
    id: u32,
    number: usize,
    name: &'a str,
    kind: &'a str,
    state: &'static str,
    activity: &'a str,
    seconds_in_state: u64,
    unseen: bool,
    focused: bool,
    you: bool,
    cwd: String,
    /// Where it is now: a shell that cd'd elsewhere, or an agent that did.
    live_cwd: String,
    branch: Option<&'a str>,
    diff: Option<JsonDiff>,
    last_prompt: Option<&'a str>,
    exit_code: Option<i32>,
    managed_by: Option<&'a str>,
    /// How full its context window is (Claude and Codex), when known.
    context: Option<JsonContext>,
    /// Its tokens and what they cost (Claude and Codex), once it has used any.
    spend: Option<JsonSpend>,
}

#[derive(Serialize)]
struct JsonPrices {
    /// "live": the fetched list, ahead of trix's own; "built-in": trix's
    /// own only. `[cost.prices]` in config.toml comes first either way.
    source: &'static str,
    /// The list is fetched (`[cost] live_prices`).
    fetching: bool,
    url: String,
    /// When the list in use was fetched (Unix seconds), and how long ago.
    fetched_at: Option<u64>,
    age_seconds: Option<u64>,
    models: Option<usize>,
    /// The last fetch's failure, until one succeeds; the last good list stays in use.
    last_error: Option<String>,
}

impl JsonPrices {
    fn new(app: &App) -> JsonPrices {
        let c = &app.config.cost;
        let live = app.live_prices();
        JsonPrices {
            source: if live.is_some() { "live" } else { "built-in" },
            fetching: c.live_prices,
            url: live.map_or(c.prices_url.clone(), |l| l.url.clone()),
            fetched_at: live.map(|l| l.fetched_at),
            age_seconds: live.map(|l| crate::prices::now().saturating_sub(l.fetched_at)),
            models: live.map(|l| l.models.len()),
            last_error: app.price_feed.error.clone().filter(|_| c.live_prices),
        }
    }
}

#[derive(Serialize)]
struct JsonSpend {
    input_tokens: u64,
    cache_write_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    /// At list prices; for a subscription, what the same work would cost.
    cost_usd: f64,
    /// False when some tokens are from a model with no price: they're
    /// counted, and left out of the cost.
    cost_complete: bool,
    budget_usd: Option<f64>,
    over_budget: bool,
}

impl JsonSpend {
    fn new(app: &App, spend: &crate::usage::Spend, budget: Option<f64>) -> JsonSpend {
        let t = crate::usage::total(spend);
        let c = app.cost_of(spend);
        JsonSpend {
            input_tokens: t.input,
            cache_write_tokens: t.cache_write(),
            cache_read_tokens: t.cache_read,
            output_tokens: t.output,
            total_tokens: t.total(),
            cost_usd: (c.usd * 10_000.0).round() / 10_000.0,
            cost_complete: c.unpriced == 0,
            budget_usd: budget,
            over_budget: budget.is_some_and(|b| c.usd >= b),
        }
    }
}

#[derive(Serialize)]
struct JsonContext {
    used: u64,
    window: u64,
    left: u64,
    used_percent: u8,
    /// The window size came from the agent (Codex) or TRIX_CLAUDE_CONTEXT,
    /// rather than being inferred.
    window_exact: bool,
}

#[derive(Serialize)]
struct JsonDiff {
    files: u32,
    added: u32,
    removed: u32,
}

#[derive(Serialize)]
struct JsonList<'a> {
    session: &'a str,
    /// The trix this session's server runs, and from where (symlinks
    /// resolved). It keeps it until the server stops, whatever is installed
    /// since: `trix ls` tells you when it isn't the trix you ran.
    version: &'static str,
    exe: String,
    /// The file at `exe` was replaced or removed since the server started,
    /// so what runs is no longer what's there (same version or not).
    exe_replaced: bool,
    viewers: usize,
    /// A terminal is in control: someone is there, so it's never idle.
    attached: bool,
    /// Since the controller left; null while one is attached, or if none ever was.
    detached_seconds: Option<u64>,
    /// Since anyone was there or anything happened; null while attached.
    idle_seconds: Option<u64>,
    started_seconds: u64,
    /// Every agent's spend added up, agents closed since the server started too.
    totals: JsonSpend,
    /// This month's spend, every session's (`trix spend --json`).
    month: crate::ledger::Summary,
    /// Where model prices come from.
    prices: JsonPrices,
    agents: Vec<JsonAgent<'a>>,
    /// The restore offer nobody has answered yet: what this session would
    /// bring back, and so what it still uses.
    pending_restore: Vec<JsonPending<'a>>,
    /// Source and destination folders reserved by worktree launches.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_checkouts: Vec<JsonPending<'a>>,
}

#[derive(Serialize)]
struct JsonPending<'a> {
    name: &'a str,
    cwd: String,
}

fn listing_json(app: &App, from: Option<u32>) -> String {
    let agents = app
        .agents
        .iter()
        .enumerate()
        .map(|(i, a)| JsonAgent {
            id: a.id,
            number: app.agent_number(i),
            name: &a.name,
            kind: a.kind.label(),
            state: match a.state {
                State::Blocked => "needs-you",
                s => s.label(),
            },
            activity: &a.activity,
            seconds_in_state: a.state_since.elapsed().as_secs(),
            unseen: a.unseen,
            focused: i == app.focus,
            you: from == Some(a.id),
            cwd: a.cwd.display().to_string(),
            live_cwd: a.live_cwd().display().to_string(),
            branch: a.branch.as_deref(),
            diff: a.diff.map(|(files, added, removed)| JsonDiff { files, added, removed }),
            last_prompt: a.last_prompt.as_deref(),
            exit_code: a.exit_code,
            managed_by: a.managed_by.as_deref(),
            context: a.context.map(|c| JsonContext { used: c.used, window: c.window, left: c.left(), used_percent: c.used_percent(), window_exact: c.exact }),
            spend: (crate::usage::total(&a.spend).total() > 0).then(|| JsonSpend::new(app, &a.spend, app.config.cost.agent_budget)),
        })
        .collect();
    let totals = JsonSpend::new(app, &app.totals(), app.config.cost.budget);
    let prices = JsonPrices::new(app);
    let pending_restore = app.saved_unopened().map(|a| JsonPending { name: &a.name, cwd: a.cwd.display().to_string() }).collect();
    let now = std::time::SystemTime::now();
    let (idle, detached) = app.left_alone(now);
    let list = JsonList {
        session: session::name(),
        version: env!("CARGO_PKG_VERSION"),
        exe: app.binary().0.display().to_string(),
        exe_replaced: app.binary().1,
        viewers: app.viewers,
        attached: app.controlled(),
        detached_seconds: detached.map(|d| d.as_secs()),
        idle_seconds: idle.map(|d| d.as_secs()),
        started_seconds: app.clock.started_for(now).as_secs(),
        totals,
        month: crate::ledger::summary(&app.month.1, app.month.0, &|s| app.cost_of(s), app.config.cost.monthly_budget),
        prices,
        agents,
        pending_restore,
        pending_checkouts: app.pending_checkouts().map(|(name, path)| JsonPending { name, cwd: path.display().to_string() }).collect(),
    };
    let mut s = serde_json::to_string_pretty(&list).unwrap_or_default();
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::test_agent;

    #[test]
    fn ls_json_has_spend_and_totals() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        app.config.cost.budget = Some(5.0);
        for (id, model) in [(1, "claude-opus-5-5"), (2, "gpt-6.1-sol"), (3, "")] {
            let mut a = test_agent(Kind::Claude);
            a.id = id;
            if !model.is_empty() {
                let b = crate::usage::Bucket { model: model.into(), fast: false, prompt: 0 };
                a.spend.insert(b, crate::usage::Tokens { input: 1_000_000, cache_read: 500_000, cache_write_1h: 10_000, output: 100_000, ..Default::default() });
            }
            app.agents.push(a);
        }
        let v: serde_json::Value = serde_json::from_str(&listing_json(&app, None)).unwrap();
        let s = &v["agents"][0]["spend"];
        // 4 + 0.1 + 0.08 + 2.
        assert_eq!(s["cost_usd"], 6.18);
        assert_eq!((s["input_tokens"].as_u64(), s["cache_read_tokens"].as_u64(), s["cache_write_tokens"].as_u64(), s["output_tokens"].as_u64()), (Some(1_000_000), Some(500_000), Some(10_000), Some(100_000)));
        assert_eq!((s["total_tokens"].as_u64(), s["cost_complete"].as_bool(), s["budget_usd"].is_null()), (Some(1_610_000), Some(true), true));
        assert_eq!(v["agents"][1]["spend"]["cost_complete"], false, "no price for its model");
        assert!(v["agents"][2]["spend"].is_null(), "nothing spent yet");
        assert_eq!((v["attached"].as_bool(), v["detached_seconds"].is_null()), (Some(false), true), "nobody ever attached");
        assert!(v["idle_seconds"].as_u64().is_some() && v["started_seconds"].as_u64().is_some());
        assert_eq!(v["version"].as_str(), Some(env!("CARGO_PKG_VERSION")), "what trix ls compares with the trix you ran");
        assert!(v["exe"].is_string() && v["exe_replaced"] == false, "{v}");
        assert_eq!(v["pending_restore"], serde_json::json!([]));
        assert_eq!((v["month"]["month"].as_str(), v["month"]["models"].as_array().map(Vec::len)), (Some(crate::ledger::Ym::now().key().as_str()), Some(0)), "nothing recorded");
        app.config.cost.monthly_budget = Some(100.0);
        let opus = crate::usage::Spend::from([(crate::usage::Bucket { model: "claude-opus-5-5".into(), fast: false, prompt: 0 }, crate::usage::Tokens { input: 1_000_000, ..Default::default() })]);
        app.month = (crate::ledger::Ym::now(), crate::ledger::Month { days: [(1, opus)].into() });
        let m: serde_json::Value = serde_json::from_str(&listing_json(&app, None)).unwrap();
        let m = &m["month"];
        assert_eq!((m["cost_usd"].as_f64(), m["budget_usd"].as_f64(), m["over_budget"].as_bool(), m["models"][0]["model"].as_str()), (Some(4.0), Some(100.0), Some(false), Some("claude-opus-5-5")));
        app.config.cost.monthly_budget = None;
        app.month.1 = Default::default();
        let t = &v["totals"];
        assert_eq!((t["total_tokens"].as_u64(), t["cost_usd"].as_f64()), (Some(3_220_000), Some(6.18)));
        assert_eq!((t["cost_complete"].as_bool(), t["budget_usd"].as_f64(), t["over_budget"].as_bool()), (Some(false), Some(5.0), Some(true)));
        let p = &v["prices"];
        assert_eq!((p["source"].as_str(), p["fetching"].as_bool(), p["fetched_at"].is_null()), (Some("built-in"), Some(true), true), "nothing fetched yet");
        // A list arrives: gpt-6.1-sol gets its price, and the source says so.
        let sol = crate::cost::Tiered { base: crate::cost::Price::openai(2.0, 10.0, 0.1), above: vec![] };
        let fetched = crate::prices::now() - 3600;
        let live = crate::prices::Live::from_models("https://example.com/p.json", fetched, [("gpt-6.1-sol".to_string(), sol)]);
        app.handle(crate::app::AppEvent::Prices(crate::prices::Feed { live: Some(std::sync::Arc::new(live)), error: Some("curl: (6) Could not resolve host".into()) }));
        let v: serde_json::Value = serde_json::from_str(&listing_json(&app, None)).unwrap();
        let p = &v["prices"];
        assert_eq!((p["source"].as_str(), p["url"].as_str(), p["fetched_at"].as_u64(), p["models"].as_u64()), (Some("live"), Some("https://example.com/p.json"), Some(fetched), Some(1)));
        assert!(p["age_seconds"].as_u64().is_some_and(|a| (3600..3700).contains(&a)), "{p}");
        assert_eq!(p["last_error"], "curl: (6) Could not resolve host", "the last good list stays in use");
        // 2 + 0.05 + 0.02 + 1.
        assert_eq!((v["agents"][1]["spend"]["cost_usd"].as_f64(), v["agents"][1]["spend"]["cost_complete"].as_bool()), (Some(3.07), Some(true)));
        // Turned off: trix's own prices only.
        app.config.cost.live_prices = false;
        let v: serde_json::Value = serde_json::from_str(&listing_json(&app, None)).unwrap();
        assert_eq!((v["prices"]["source"].as_str(), v["prices"]["fetching"].as_bool(), v["prices"]["last_error"].is_null()), (Some("built-in"), Some(false), true));
        assert_eq!(v["agents"][1]["spend"]["cost_complete"], false);
    }

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }
    fn p(s: &[&str]) -> Result<Request, String> {
        parse(&args(s), PathBuf::from("/work"))
    }

    #[test]
    fn the_kernel_says_which_agent_is_asking() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.name = "triage-12-fix".into();
        a.pid = std::process::id();
        app.agents.push(a);
        // A process this agent started, whatever its environment says.
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        assert_eq!(pane_of(&app, Some(child.id())), Pane::Agent("triage-12-fix".into()));
        assert_eq!(pane_of(&app, Some(1)), Pane::Outside, "outside every pane");
        // A shell's pane is yours.
        app.agents[0].kind = Kind::Shell;
        assert_eq!(pane_of(&app, Some(child.id())), Pane::Shell);
        let _ = child.kill();
        let _ = child.wait();
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn no_agent_types_into_a_cases_pane() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        let mut pane = crate::agent::test_agent(Kind::Custom);
        pane.name = "triage-12".into();
        pane.command_line = "/bin/sh -c \"/usr/local/bin/trix case run triage-12\"".into();
        pane.set_state(State::Blocked, false);
        let mut other = crate::agent::test_agent(Kind::Custom);
        other.name = "server".into();
        other.command_line = "/bin/sh -c \"npm run dev\"".into();
        app.agents.push(pane);
        app.agents.push(other);
        assert!(is_case_pane(&app, &app.agents[0]) && !is_case_pane(&app, &app.agents[1]));
        // The fixer's `trix send triage-12 y`, forced or not, is refused.
        for force in [false, true] {
            let r = send(&mut app, None, Some("triage-12-fix"), "triage-12", "y", force);
            assert!(r.code == 1 && r.err.contains("only the user answers it, not triage-12-fix"), "{}", r.err);
        }
        // Yours, from a shell pane or a terminal, goes through (it needs you: --force).
        assert_eq!(send(&mut app, None, None, "triage-12", "y", true).code, 0);
        for a in &app.agents {
            a.shutdown();
        }
    }

    /// The other end of a socket, played as a server: answers a `Whose`
    /// with `answer`, or hangs up (`None`).
    fn server_saying(answer: Option<Pane>) -> (UnixStream, std::thread::JoinHandle<()>) {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let (_, p) = session::read_frame(&mut theirs).unwrap();
            let msg: ClientMsg = serde_json::from_slice(&p).unwrap();
            assert!(matches!(msg, ClientMsg::Control { req: Request::Whose { pid: 4242 }, .. }));
            if let Some(a) = answer {
                reply(&mut theirs, &Reply::ok(serde_json::to_string(&a).unwrap()));
            }
        });
        (ours, t)
    }

    #[test]
    fn another_session_says_whose_pane_a_process_is_in() {
        let wait = Duration::from_millis(300);
        for said in [Pane::Agent("alpha dog".into()), Pane::Shell, Pane::Outside] {
            let (s, t) = server_saying(Some(said.clone()));
            assert_eq!(whose_over(s, 4242, wait), Some(said));
            t.join().unwrap();
        }
        // An older server hangs up on a request it can't read.
        let (s, t) = server_saying(None);
        assert_eq!(whose_over(s, 4242, wait), None);
        t.join().unwrap();
        // One that never answers is given up on.
        let (s, _theirs) = UnixStream::pair().unwrap();
        let at = Instant::now();
        assert_eq!(whose_over(s, 4242, wait), None);
        assert!(at.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn only_you_approve_from_any_session() {
        let approve = Request::Case { id: "triage-8".into(), op: crate::case::Op::Approve };
        let answer = Request::Case { id: "triage-8".into(), op: crate::case::Op::Answer { key: 'm' } };
        let submit = Request::Case { id: "triage-8".into(), op: crate::case::Op::Submit { role: crate::case::Role::Fixer, report: "{}".into() } };
        // An agent known only to another session is that session's agent, named so.
        let agent = from_answers([("triage-170".to_string(), Some(Pane::Outside)), ("default".to_string(), Some(Pane::Agent("alpha dog".into())))]);
        for req in [&approve, &answer, &submit] {
            assert_eq!(asker_elsewhere(&agent, req), Ok(Some(Asker::Agent("alpha dog, session default".into()))));
        }
        // A shell pane in another session is you.
        let shell = from_answers([("default".to_string(), Some(Pane::Shell))]);
        assert_eq!(shell, Elsewhere { shell: true, ..Elsewhere::default() });
        assert_eq!(asker_elsewhere(&shell, &approve), Ok(None));
        // A session that didn't answer might be hiding an agent: refused,
        // saying why. A report still gets its role's check.
        let silent = from_answers([("default".to_string(), Some(Pane::Shell)), ("work".to_string(), None)]);
        for req in [&approve, &answer] {
            let e = asker_elsewhere(&silent, req).unwrap_err();
            assert!(e.contains("only the user may approve") && e.contains("session work didn't say"), "{e}");
        }
        assert_eq!(asker_elsewhere(&silent, &submit), Ok(None));
    }

    #[test]
    fn a_pane_no_server_shows_is_never_you() {
        // A process under a holder (this test's own process stands in for it).
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        let holders = [("0123456789ab".to_string(), 1), ("feedfacecafe".to_string(), std::process::id())];
        assert_eq!(held_pane(&ancestry(child.id()), &holders).as_deref(), Some("feedfacecafe"));
        assert_eq!(held_pane(&ancestry(child.id()), &holders[..1]), None, "under no holder");
        let _ = child.kill();
        let _ = child.wait();
        let work = crate::hooks::short_hash("work");
        let known = ["default".to_string(), "work".to_string()];
        assert_eq!(held_by(&work, &known, &["default".to_string()]), "a pane left running by session work's stopped server");
        assert_eq!(held_by(&work, &known, &known), "a pane of session work that its server doesn't show");
        assert_eq!(held_by("000000000000", &known, &known), "a pane left running by a stopped trix server");
        // Refused for everything, a report too: no role's agent is in one.
        let held = Elsewhere { held: Some("a pane left running by session work's stopped server".into()), ..Elsewhere::default() };
        for op in [crate::case::Op::Approve, crate::case::Op::Answer { key: 'm' }, crate::case::Op::Submit { role: crate::case::Role::Fixer, report: "{}".into() }] {
            assert_eq!(asker_elsewhere(&held, &Request::Case { id: "triage-8".into(), op }), Ok(Some(Asker::Held("a pane left running by session work's stopped server".into()))));
        }
        // Said as what it is: it may be a shell's pane, not an agent's.
        assert_eq!(Asker::Held("a pane left running by session work's stopped server".into()).said(), "a pane left running by session work's stopped server");
        assert_eq!(Asker::Agent("web".into()).said(), "an agent (web)");
    }

    #[test]
    fn a_process_in_no_pane_is_you_though_a_session_is_silent() {
        // The user's terminal: a login shell, then trix. Nothing above it
        // is a trix holder or server (this test's own forebears may be, so
        // what counts as one is played here).
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        let silent = || vec![("default".to_string(), None)];
        let nobody = |_: u32| false;
        let outside = settle("triage-live", child.id(), silent(), &[], &[], &nobody);
        assert_eq!(outside, Elsewhere::default());
        for op in [crate::case::Op::Approve, crate::case::Op::Answer { key: 'r' }] {
            assert_eq!(asker_elsewhere(&outside, &Request::Case { id: "triage-8".into(), op }), Ok(None));
        }
        // Under a holder of that silent session (a shell pane of an old
        // server, say): it might be an agent's, so refused, saying what to do.
        let mine = std::process::id();
        let held = settle("triage-live", child.id(), silent(), &[(crate::hooks::short_hash("default"), mine)], &["default".to_string()], &nobody);
        assert_eq!((held.silent.clone(), held.held.clone()), (vec!["default".to_string()], None));
        let e = asker_elsewhere(&held, &Request::Case { id: "triage-8".into(), op: crate::case::Op::Approve }).unwrap_err();
        assert!(e.contains("restart session default on this trix, or run it from a terminal outside trix"), "{e}");
        // Under a trix server or holder known by what it runs: the same.
        let hosted = settle("triage-live", child.id(), silent(), &[], &[], &|p| p == mine);
        assert_eq!(hosted.silent, vec!["default".to_string()]);
        // Under an unclaimed holder of a session that answered: held.
        let answered = vec![("default".to_string(), Some(Pane::Outside))];
        let work = crate::hooks::short_hash("work");
        let held = settle("triage-live", child.id(), answered, &[(work, mine)], &["work".to_string()], &nobody);
        assert_eq!(held.held.as_deref(), Some("a pane left running by session work's stopped server"));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn trix_holders_and_servers_are_known_by_what_they_run() {
        let a = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(trix_host(&a(&["/opt/homebrew/bin/trix", "holder"])) && trix_host(&a(&["trix", "server"])));
        assert!(trix_host(&a(&["/home/x/.local/share/trix-triage-live/bin/trix", "-s", "work", "server"])));
        // The user's own trix, and a session named like one, are neither.
        assert!(!trix_host(&a(&["trix"])) && !trix_host(&a(&["trix", "-s", "server", "case", "approve", "triage-1"])));
        assert!(!trix_host(&a(&["trix", "case", "run", "triage-1"])) && !trix_host(&a(&["/bin/zsh", "-l"])) && !trix_host(&a(&["holder"])));
    }

    #[test]
    fn a_send_into_a_cases_pane_asks_every_session() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        let mut pane = crate::agent::test_agent(Kind::Custom);
        pane.name = "triage-8".into();
        pane.command_line = "/bin/sh -c \"/usr/local/bin/trix case run triage-8\"".into();
        let mut other = crate::agent::test_agent(Kind::Claude);
        other.name = "web".into();
        app.agents.push(pane);
        app.agents.push(other);
        let send_to = |t: &str| Request::Send { target: t.into(), text: "m".into(), force: true };
        assert!(needs_everyone(&app, &send_to("triage-8")) && !needs_everyone(&app, &send_to("web")));
        let mut answer = |elsewhere: Elsewhere| {
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            asked(&mut app, ours, None, send_to("triage-8"), elsewhere);
            let (_, p) = session::read_frame(&mut theirs).unwrap();
            serde_json::from_slice::<Reply>(&p).unwrap()
        };
        let r = answer(from_answers([("default".to_string(), Some(Pane::Agent("alpha dog".into())))]));
        assert!(r.code == 1 && r.err.contains("only the user answers it, not alpha dog, session default"), "{}", r.err);
        let r = answer(from_answers([("default".to_string(), None)]));
        assert!(r.code == 1 && r.err.contains("only the user may type into a triage case's pane"), "{}", r.err);
        assert_eq!(answer(from_answers([("default".to_string(), Some(Pane::Shell))])).code, 0, "{}", "a shell pane elsewhere is you");
        let approve = Request::Case { id: "triage-8".into(), op: crate::case::Op::Approve };
        let submit = Request::Case { id: "triage-8".into(), op: crate::case::Op::Submit { role: crate::case::Role::Fixer, report: "{}".into() } };
        for req in [&approve, &submit, &send_to("triage-8")] {
            assert_eq!(resolve_caller(&app, None, None, req), Caller::Unknown, "missing peer pid must fail closed");
            assert_eq!(resolve_caller(&app, Some(999_999), None, req), Caller::AskElsewhere(999_999));
        }
        assert_eq!(resolve_caller(&app, None, None, &send_to("web")), Caller::Known(None));
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn a_process_that_left_its_pane_is_still_its_agents() {
        use std::os::unix::process::CommandExt;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        // An agent leading its own session leaves a process behind, orphaned.
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "(sleep 5 >/dev/null 2>&1 & echo $!)"]).stdout(std::process::Stdio::piped());
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let leader = cmd.spawn().unwrap();
        let leader_pid = leader.id();
        let out = leader.wait_with_output().unwrap();
        let orphan: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        let mut a = crate::agent::test_agent(Kind::Claude);
        a.name = "triage-12-fix".into();
        a.pid = leader_pid;
        app.agents.push(a);
        assert_eq!(pane_of(&app, Some(orphan)), Pane::Agent("triage-12-fix".into()), "found by its session");
        unsafe { libc::kill(orphan as i32, libc::SIGKILL) };
        for a in &app.agents {
            a.shutdown();
        }
    }

    #[test]
    fn what_a_sandbox_may_ask_for() {
        let open = |a: &[&str]| outside_the_sandbox(&p(a).unwrap()).is_none();
        assert!(outside_the_sandbox(&Request::List { json: true }).is_none());
        // An agent hands in its triage report from its sandbox; only you approve.
        let case = |op| Request::Case { id: "triage-1".into(), op };
        assert!(outside_the_sandbox(&case(crate::case::Op::Submit { role: crate::case::Role::Gatekeeper, report: "{}".into() })).is_none());
        assert!(outside_the_sandbox(&case(crate::case::Op::Approve)).is_some() && outside_the_sandbox(&case(crate::case::Op::Abort)).is_some());
        assert!(outside_the_sandbox(&case(crate::case::Op::Answer { key: 'n' })).is_some());
        for ok in [&["send", "web", "hi"][..], &["read", "web"], &["wait", "web"], &["events"], &["args", "web"], &["close", "web"],
                   &["spawn", "claude"], &["spawn", "codex", "--prompt", "fix it", "--worktree"], &["spawn", "claude", "--args", " "]] {
            assert!(open(ok), "{ok:?} stays open");
        }
        for no in [&["send", "-f", "web", "y"][..], &["spawn", "shell"], &["spawn", "sh"], &["spawn", "custom", "--args", "id"],
                   &["spawn", "claude", "--args", "--dangerously-skip-permissions"], &["close", "--force", "web"], &["close", "--clean", "web"],
                   &["args", "web", "--", "--yolo"], &["args", "web", "--clear"]] {
            assert!(!open(no), "{no:?} is refused");
        }
        assert!(outside_the_sandbox(&Request::Open { name: "work".into(), agents: vec![], resume: false }).is_some());
    }

    #[test]
    fn parses_commands() {
        assert_eq!(p(&["send", "web", "fix", "the", "tests"]), Ok(Request::Send { target: "web".into(), text: "fix the tests".into(), force: false }));
        assert_eq!(p(&["send", "-f", "web", "--", "--help me"]), Ok(Request::Send { target: "web".into(), text: "--help me".into(), force: true }));
        assert_eq!(p(&["read", "web"]), Ok(Request::Read { target: "web".into(), lines: READ_LINES }));
        assert_eq!(p(&["read", "-n", "5", "web"]), Ok(Request::Read { target: "web".into(), lines: 5 }));
        assert_eq!(p(&["read", "--lines=0", "web"]), Ok(Request::Read { target: "web".into(), lines: 1 }), "at least one line");
        assert_eq!(p(&["wait", "a", "b", "--all", "-t", "0"]), Ok(Request::Wait { targets: args(&["a", "b"]), all: true, timeout_secs: 0 }));
        assert_eq!(p(&["wait", "a"]), Ok(Request::Wait { targets: args(&["a"]), all: false, timeout_secs: WAIT_SECS }));
        assert_eq!(p(&["close", "--force", "a"]), Ok(Request::Close { target: "a".into(), force: true, clean: false }));
        assert_eq!(
            p(&["spawn", "claude", "--name", "api", "--cwd", "sub", "--worktree", "--prompt=hi there"]),
            Ok(Request::Spawn {
                kind: "claude".into(),
                name: Some("api".into()),
                cwd: "/work/sub".into(),
                command: None,
                prompt: Some("hi there".into()),
                worktree: true
            })
        );
        assert_eq!(
            p(&["spawn", "shell"]),
            Ok(Request::Spawn { kind: "shell".into(), name: None, cwd: "/work".into(), command: None, prompt: None, worktree: false })
        );
    }

    #[test]
    fn a_spawn_into_an_untrusted_repo_warns_and_runs_nothing() {
        let dir = std::env::temp_dir().join(format!("trix-control-untrusted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join(".gitignore"), ".env\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join(".env"), "A=1\n").unwrap();
        std::fs::write(dir.join(".trix.toml"), "[worktree]\nsetup = 'touch ran'\ncopy = ['.env']\n").unwrap();

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(tx, "/nonexistent.sock".into(), Default::default(), "/bin/true".into(), crate::session::Out::default());
        app.pending_restore = None;
        let (mut client, stream) = UnixStream::pair().unwrap();
        let req = Request::Spawn { kind: "custom".into(), name: Some("w".into()), cwd: dir.clone(), command: Some("exec sleep 60".into()), prompt: None, worktree: true };
        handle(&mut app, stream, None, req, false);
        let (_, bytes) = session::read_frame(&mut client).unwrap();
        let r: Reply = serde_json::from_slice(&bytes).unwrap();
        assert!(r.err.contains("isn't trusted"), "{}", r.err);
        assert!(app.agents[0].installing.is_none(), "no setup is held in front of it");
        assert!(!dir.join(".trix/worktrees/w/.env").exists());
        app.agents[0].shutdown();
    }

    #[test]
    fn rejects_bad_commands() {
        assert!(p(&["send", "web", "--force-it", "x"]).unwrap_err().contains("unknown option"));
        assert!(p(&["read"]).unwrap_err().contains("needs"));
        for bad in [&["close", "web", "--force=false"][..], &["wait", "a", "--all=0"], &["spawn", "shell", "--worktree=no"]] {
            assert!(p(bad).unwrap_err().contains("takes no value"), "{bad:?}");
        }
        assert!(p(&["wait", "a", "--timeout=5"]).is_ok(), "value flags keep their =value");
        assert!(p(&["read", "a", "b"]).unwrap_err().contains("one"));
        assert!(p(&["read", "-n", "lots", "a"]).unwrap_err().contains("not a number"));
        assert!(p(&["read", "a", "-n"]).unwrap_err().contains("needs a value"));
        assert!(p(&["wait"]).is_err());
        assert!(p(&["wait", "--all", "a"]).is_ok());
        assert!(p(&["close", "--all"]).is_err());
        assert!(p(&["send", "web", "   "]).unwrap_err().contains("empty"));
    }

    #[test]
    fn parses_args_with_their_flags() {
        let args = |t: &str, set: Option<&str>, clear| Ok(Request::Args { target: t.into(), set: set.map(String::from), clear });
        assert_eq!(p(&["args", "web"]), args("web", None, false), "no arguments: show them");
        assert_eq!(p(&["args", "web", "--clear"]), args("web", None, true));
        assert_eq!(p(&["args", "web", "--model claude-opus-5-5 --effort xhigh"]), args("web", Some("--model claude-opus-5-5 --effort xhigh"), false), "one word is taken as written");
        assert_eq!(p(&["args", "alpha dog", "--model", "x"]), args("alpha dog", Some("--model x"), false), "flags are the arguments, not trix's options");
        assert_eq!(p(&["args", "web", "--", "--allow-tool", "shell(trix:*)"]), args("web", Some("--allow-tool 'shell(trix:*)'"), false), "quoted back together");
        assert_eq!(p(&["args", "web", "--", "--clear"]), args("web", Some("--clear"), false), "after --, --clear is an argument");
        assert!(p(&["args"]).unwrap_err().contains("needs an agent"));
        assert!(p(&["args", "web", "  "]).unwrap_err().contains("empty"));
        assert!(p(&["args", "web", "--append-system-prompt \"unclosed"]).unwrap_err().contains("can't split"));
    }

    #[test]
    fn resolves_names_then_numbers() {
        let resolve = |ns: &[&str], t: &str| resolve_numbered(ns.iter().enumerate().map(|(i, &n)| (n, i + 1)), t);
        let names = ["web", "api", "2", "api-2"];
        let r = |t: &str| resolve(&names, t);
        assert_eq!(r("api"), Ok(1));
        assert_eq!(r("2"), Ok(2), "a name wins over a number");
        assert_eq!(r("4"), Ok(3));
        assert_eq!(r("1"), Ok(0));
        assert!(r("5").unwrap_err().contains("agents: web, api, 2, api-2"));
        assert!(r("0").is_err());
        assert!(r("ap").is_err(), "no prefix matching");
        let twins = ["x", "x"];
        assert!(resolve(&twins, "x").unwrap_err().contains("2 agents"));
        assert!(resolve(&[], "x").unwrap_err().contains("empty"));
    }

    #[test]
    fn resolves_by_bound_number_after_reorder() {
        let agents = [("codex", 3), ("claude", 1), ("gemini", 2)];
        let r = |t: &str| resolve_numbered(agents.into_iter(), t);
        assert_eq!(r("3"), Ok(0), "bound number finds codex at index 0");
        assert_eq!(r("1"), Ok(1));
        assert_eq!(r("2"), Ok(2));
        // A gap from a closed agent doesn't match by position.
        let gapped = [("codex", 3), ("claude", 1)];
        assert!(resolve_numbered(gapped.into_iter(), "2").is_err());
    }

    #[test]
    fn send_never_answers_a_prompt() {
        let mut a = test_agent(Kind::Claude);
        for (s, ok) in [
            (State::Starting, false),
            (State::Idle, true),
            (State::Working, true),
            (State::Blocked, false),
            (State::Done, true),
            (State::Exited, false),
        ] {
            a.set_state(s, true);
            assert_eq!(send_refusal(&a).is_none(), ok, "{s:?}");
        }
        a.set_state(State::Idle, true);
        a.kind = Kind::Shell;
        assert!(send_refusal(&a).unwrap().contains("shell"));
        a.shutdown();
    }

    #[test]
    fn send_refuses_when_screen_shows_a_prompt() {
        let mut a = test_agent(Kind::Claude);
        let mut p: alacritty_terminal::vte::ansi::Processor = Default::default();
        p.advance(&mut *a.term.lock(), b"Do you want to proceed?\r\n1. Yes\r\n2. No\r\n");
        a.last_output = Instant::now();
        for s in [State::Idle, State::Working, State::Done] {
            a.set_state(s, true);
            let why = send_refusal(&a).expect("prompt on screen should refuse send");
            assert!(why.contains("prompt on screen"), "{s:?}: {why}");
        }
        a.shutdown();
    }

    #[test]
    fn send_allows_quoted_prompt_in_output_and_scrollback() {
        let mut a = test_agent(Kind::Antigravity);
        let mut p: alacritty_terminal::vte::ansi::Processor = Default::default();
        // Quoted prompt wording in a message (even while Working or unhooked).
        p.advance(
            &mut *a.term.lock(),
            b"Fixed the bug where \"Do you trust this folder? / Yes, I trust this folder\" tripped the guard.\r\n",
        );
        a.last_output = Instant::now();
        for s in [State::Idle, State::Working, State::Done] {
            a.set_state(s, true);
            assert_eq!(send_refusal(&a), None, "quoted prompt in prose must not block in {s:?}");
        }

        // Quoted multiline dialog in earlier output above a normal input composer.
        p.advance(
            &mut *a.term.lock(),
            concat!(
                "\x1b[2J\x1b[H",
                "Here is the dialog from the logs:\r\n",
                "Do you trust the files in this folder?\r\n",
                "\u{25cf} 1. Trust folder (demo)\r\n",
                "  2. Trust parent folder (work)\r\n",
                "  3. Don't trust\r\n",
                "\r\n",
                "Fixed and all tests pass.\r\n",
                "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\r\n",
                "\u{276f} \r\n",
                "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\r\n",
                "  bypass permissions on\r\n",
            )
            .as_bytes(),
        );
        a.last_output = Instant::now();
        for s in [State::Idle, State::Working, State::Done] {
            a.set_state(s, true);
            assert_eq!(send_refusal(&a), None, "quoted dialog above composer must not block in {s:?}");
        }

        // Even a verbatim dialog followed by ordinary output (no composer drawn).
        p.advance(
            &mut *a.term.lock(),
            concat!(
                "\x1b[2J\x1b[H",
                "Do you trust this folder?\r\n",
                "\u{276f} 1. Yes, I trust this folder\r\n",
                "  2. No, exit\r\n",
                "Enter to confirm \u{00b7} Esc to cancel\r\n",
                "That was the old dialog; finished the fix.\r\n",
            )
            .as_bytes(),
        );
        a.last_output = Instant::now();
        assert_eq!(send_refusal(&a), None, "dialog followed by ordinary prose must not block");

        // A hooked agent in Done is back at its prompt even if its last lines
        // printed a verbatim dialog from another pane.
        let mut hooked = test_agent(Kind::Claude);
        hooked.hooked = true;
        hooked.turn_seen = true;
        hooked.set_state(State::Done, true);
        p.advance(&mut *hooked.term.lock(), b"Do you want to proceed?\r\n1. Yes\r\n2. No\r\n");
        hooked.last_output = Instant::now();
        assert_eq!(send_refusal(&hooked), None, "hooked agent in Done must not block");
        // While Working (or Idle before first turn), a real prompt still blocks.
        hooked.set_state(State::Working, true);
        assert!(send_refusal(&hooked).is_some(), "hooked agent in Working with live prompt must block");
        hooked.turn_seen = false;
        hooked.set_state(State::Idle, true);
        assert!(send_refusal(&hooked).is_some(), "hooked agent before first turn on trust dialog must block");

        a.shutdown();
        hooked.shutdown();
    }

    #[test]
    fn send_refuses_real_trust_and_permission_dialogs() {
        let mut p: alacritty_terminal::vte::ansi::Processor = Default::default();
        let cases: &[(Kind, &str, &str)] = &[
            (
                Kind::Claude,
                "claude trust dialog",
                " Quick safety check: Is this a project you trust?\r\n \u{276f} No, exit\r\n   Yes, I trust this folder\r\n Enter to confirm \u{00b7} Esc to cancel\r\n",
            ),
            (
                Kind::Gemini,
                "gemini trust dialog in box",
                "\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}\r\n\u{2502} Do you trust the files in this folder? \u{2502}\r\n\u{2502} \u{25cf} 1. Trust folder (demo)               \u{2502}\r\n\u{2502}   2. Trust parent folder (work)        \u{2502}\r\n\u{2502}   3. Don't trust                       \u{2502}\r\n\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}\r\n",
            ),
            (
                Kind::Antigravity,
                "antigravity trust dialog",
                "Do you trust the contents of this project?\r\n\r\n\u{276f} Yes, I trust this folder\r\n  No, exit\r\n",
            ),
            (
                Kind::Antigravity,
                "antigravity command approval",
                "Requesting permission for:\r\n   curl -sI https://example.com\r\n\r\nRun this command?\r\n> 1. Yes, run command\r\n  4. No, cancel\r\n\r\n  \u{2191}/\u{2193} Navigate \u{00b7} tab Amend\r\n",
            ),
            (
                Kind::Codex,
                "codex trust dialog",
                "  Your trust decision will be saved.\r\n\u{203a} 1. Trust and continue\r\n  2. Back to Agent Command Center\r\n  enter continue \u{00b7} esc back\r\n",
            ),
            (
                Kind::Claude,
                "inline y/n prompt",
                "Allow command `rm -rf dist`? (y/N)\r\n",
            ),
        ];
        for &(kind, label, screen) in cases {
            let mut a = test_agent(kind);
            a.set_state(State::Idle, true);
            p.advance(&mut *a.term.lock(), screen.as_bytes());
            a.last_output = Instant::now();
            let why = send_refusal(&a).unwrap_or_else(|| panic!("{label} should refuse send"));
            assert!(why.contains("prompt on screen"), "{label}: {why}");
            a.shutdown();
        }
    }

    #[test]
    fn a_sent_prompt_counts_as_work_until_it_starts() {
        let mut a = test_agent(Kind::Claude);
        a.hooked = true;
        a.set_state(State::Done, true);
        let now = Instant::now();
        assert!(settled(&a, now));
        a.prompted = Some(now);
        assert!(!settled(&a, now), "still Done from the last turn");
        assert!(settled(&a, now + SEND_GRACE + Duration::from_secs(1)), "never started: don't hang");
        a.set_state(State::Idle, true);
        assert!(!settled(&a, now), "idle (SessionStart) is not the turn");
        a.set_state(State::Working, true);
        assert!(!settled(&a, Instant::now()));
        a.set_state(State::Blocked, true);
        assert!(settled(&a, Instant::now()), "needing you ends a wait");
        a.set_state(State::Done, true);
        assert!(settled(&a, Instant::now()));
        a.shutdown();
    }

    #[test]
    fn unreported_agents_settle_when_output_does() {
        let mut a = test_agent(Kind::Custom);
        a.set_state(State::Idle, true);
        let now = Instant::now();
        a.prompted = Some(now);
        a.last_output = now;
        assert!(!settled(&a, now + Duration::from_secs(1)), "too soon after the send");
        assert!(settled(&a, now + Duration::from_secs(3)), "quiet since");
        a.last_output = now + Duration::from_secs(2);
        assert!(!settled(&a, now + Duration::from_secs(3)), "output a second ago");
        a.shutdown();
    }

    #[test]
    fn shells_settle_at_their_prompt() {
        let mut a = test_agent(Kind::Shell);
        a.set_state(State::Idle, true);
        let now = Instant::now();
        assert!(settled(&a, now));
        a.prompted = Some(now);
        assert!(!settled(&a, now), "give the command a moment to start");
        assert!(settled(&a, now + Duration::from_secs(1)));
        a.shutdown();
    }

    #[test]
    fn replies_round_trip() {
        let r = Reply { code: 124, out: "a\tworking\n".into(), err: "timed out".into() };
        let back: Reply = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
        assert_eq!(back, r);
    }
}
