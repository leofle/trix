//! Agents that aren't installed yet install in their own pane, then start.
//!
//! When an agent's command isn't on `PATH`, `Agent::spawn_in` runs
//! `trix install <kind> -- <command> <args…>` in the pane instead. That
//! installs the agent with the first tool you have (mise, Homebrew, npm, then
//! the vendor's own install script), with its output on screen, tells the
//! server the install is over, and becomes the agent (`exec`): the same
//! process, with the same arguments the agent would have had.
//!
//! An agent that reads its first prompt from stdin (Amp) starts this way
//! too, installed or not: `--stdin <prompt>` puts the prompt there as trix
//! becomes the agent, with no shell in between.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::agent::Kind;

/// One way to install an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// `mise use -g`, the way Omarchy installs agents.
    Mise(&'static str),
    Brew(&'static str),
    BrewCask(&'static str),
    Npm(&'static str),
    /// The vendor's install script, fetched with curl and run by bash. It
    /// puts the agent in `~/.local/bin`.
    Script(&'static str),
}

impl Via {
    /// What has to be on `PATH` for this way to work.
    fn tools(self) -> &'static [&'static str] {
        match self {
            Via::Mise(_) => &["mise"],
            Via::Brew(_) | Via::BrewCask(_) => &["brew"],
            Via::Npm(_) => &["npm"],
            Via::Script(_) => &["curl", "bash"],
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Via::Mise(_) => "mise",
            Via::Brew(_) | Via::BrewCask(_) => "brew",
            Via::Npm(_) => "npm",
            Via::Script(_) => "its install script",
        }
    }

    fn argv(self) -> Vec<String> {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect();
        match self {
            Via::Mise(p) => v(&["mise", "use", "-g", p]),
            Via::Brew(p) => v(&["brew", "install", p]),
            Via::BrewCask(p) => v(&["brew", "install", "--cask", p]),
            Via::Npm(p) => v(&["npm", "install", "-g", p]),
            Via::Script(url) => vec!["bash".into(), "-c".into(), format!("curl -fsSL {url} | bash")],
        }
    }

    fn command_line(self) -> String {
        match self {
            Via::Script(url) => format!("curl -fsSL {url} | bash"),
            _ => self.argv().join(" "),
        }
    }
}

/// The ways to install each agent, best first. Each is the agent's own
/// package; mise's are the ones Omarchy uses.
fn ways(kind: Kind) -> &'static [Via] {
    match kind {
        Kind::Claude => &[Via::Mise("claude"), Via::BrewCask("claude-code"), Via::Npm("@anthropic-ai/claude-code"), Via::Script("https://claude.ai/install.sh")],
        Kind::Codex => &[Via::Mise("codex"), Via::BrewCask("codex"), Via::Npm("@openai/codex")],
        Kind::OpenCode => &[Via::Mise("opencode"), Via::Brew("opencode"), Via::Npm("opencode-ai")],
        // Homebrew's `grok` is another program (a regex tool).
        Kind::Grok => &[Via::Mise("npm:@xai-official/grok"), Via::Npm("@xai-official/grok")],
        Kind::Cursor => &[Via::BrewCask("cursor-cli"), Via::Script("https://cursor.com/install")],
        Kind::Copilot => &[Via::Mise("npm:@github/copilot"), Via::BrewCask("copilot-cli"), Via::Npm("@github/copilot"), Via::Script("https://gh.io/copilot-install")],
        // Meta ships Muse Code only as its install script: npm's
        // `@muse-code/sdk` is its SDK, not the CLI.
        Kind::Muse => &[Via::Script("https://dev.meta.ai/install.sh")],
        Kind::Gemini => &[Via::Mise("npm:@google/gemini-cli"), Via::Brew("gemini-cli"), Via::Npm("@google/gemini-cli")],
        // Google ships Antigravity CLI only as its install script.
        Kind::Antigravity => &[Via::Script("https://antigravity.google/cli/install.sh")],
        // npm's package was `@sourcegraph/amp` until May 2026. Its install
        // script puts Amp in `~/.amp/bin` and links it into `~/.local/bin`.
        Kind::Amp => &[Via::Mise("npm:@ampcode/cli"), Via::Npm("@ampcode/cli"), Via::Script("https://ampcode.com/install.sh")],
        Kind::Shell | Kind::Custom => &[],
    }
}

/// The first way to install `kind` that this `PATH` has the tools for.
pub fn pick(kind: Kind, path: Option<&OsStr>) -> Option<Via> {
    ways(kind).iter().copied().find(|w| w.tools().iter().all(|t| find(t, path).is_some()))
}

/// What any way of installing `kind` would need, for when there is none:
/// "mise, brew or npm".
pub fn needs(kind: Kind) -> String {
    let mut tools: Vec<&str> = Vec::new();
    for w in ways(kind) {
        let t = w.tools()[0];
        if !tools.contains(&t) {
            tools.push(t);
        }
    }
    match tools.split_last() {
        Some((last, [])) => last.to_string(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => "nothing".into(),
    }
}

/// Where `name` would run from with this `PATH`, as a shell would find it.
pub fn find(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return runnable(&p).then_some(p);
    }
    std::env::split_paths(path?).filter(|d| !d.as_os_str().is_empty()).map(|d| d.join(name)).find(|p| runnable(p))
}

fn runnable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Does `p` look like a mise shim (a symlink to `mise`, or inside `.../mise/shims`)?
fn is_mise_shim(p: &Path) -> bool {
    if std::fs::read_link(p).ok().is_some_and(|t| t.file_name() == Some(OsStr::new("mise"))) {
        return true;
    }
    p.parent().is_some_and(|dir| {
        dir.file_name() == Some(OsStr::new("shims"))
            && dir.parent().is_some_and(|m| m.file_name() == Some(OsStr::new("mise")))
    })
}

/// The `mise` binary to ask about `shim`: `mise` on `path`, or the symlink
/// target itself if `shim` points straight at it.
fn mise_for_shim(shim: &Path, path: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(m) = find("mise", path) {
        return Some(m);
    }
    let target = std::fs::read_link(shim).ok()?;
    let target = if target.is_relative() { shim.parent()?.join(target) } else { target };
    (target.file_name() == Some(OsStr::new("mise")) && runnable(&target)).then_some(target)
}

/// Ask `mise` for the real executable behind `program`, bypassing shims, and
/// confirm that file actually exists and is runnable.
fn mise_which(mise: &Path, program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let mut cmd = Command::new(mise);
    cmd.args(["which", program]);
    if let Some(p) = path {
        cmd.env("PATH", p);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let resolved = PathBuf::from(raw.trim());
    (!resolved.as_os_str().is_empty() && runnable(&resolved)).then_some(resolved)
}

/// `<pkg>@<version>` when mise has an active version for `pkg` (e.g. a
/// half-finished install directory), or bare `pkg` otherwise.
fn mise_reinstall_spec(mise: &Path, pkg: &str, path: Option<&OsStr>) -> String {
    let mut cmd = Command::new(mise);
    cmd.args(["current", pkg]);
    if let Some(p) = path {
        cmd.env("PATH", p);
    }
    if let Ok(out) = cmd.output()
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if let Some(ver) = stdout.split_whitespace().next() {
            return format!("{pkg}@{ver}");
        }
    }
    pkg.to_string()
}

/// Where `program` would run from on `path`, rejecting a mise shim whose
/// underlying tool isn't active or has no runnable executable.
fn usable(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let bin = find(program, path)?;
    if is_mise_shim(&bin)
        && let Some(mise) = mise_for_shim(&bin, path)
        && mise_which(&mise, program, path).is_none()
    {
        return None;
    }
    Some(bin)
}

/// Is `program` missing from trix's own `PATH` (or only a broken mise shim),
/// which its panes inherit?
pub fn missing(program: &str) -> bool {
    usable(program, std::env::var_os("PATH").as_deref()).is_none()
}

/// The pane's command that installs `kind` if it's missing and then runs
/// `program args`, with `stdin`, if any, as what it reads there first.
pub fn wrap(exe: &Path, kind: Kind, stdin: Option<&str>, program: String, args: Vec<String>) -> (String, Vec<String>) {
    let mut all = vec!["install".to_string(), kind.label().into()];
    if let Some(text) = stdin {
        all.extend(["--stdin".into(), text.into()]);
    }
    all.extend(["--".into(), program]);
    all.extend(args);
    (exe.display().to_string(), all)
}

/// `text` as a program's stdin: a pipe holding all of it, its writing end
/// closed, so the program reads the text and then the end. Text too long
/// for a pipe to hold goes in a file with no name left instead.
fn stdin_holding(text: &str) -> std::io::Result<std::fs::File> {
    use std::io::{Seek, Write};
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
        // Owned from here: both close when dropped, and neither is left
        // open in the agent (its stdin is a copy of the reading end).
        let (read, mut write) = unsafe { (std::fs::File::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1])) };
        // Nothing reads yet: a write that would wait for room never ends.
        unsafe {
            libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[1], libc::F_SETFL, libc::O_NONBLOCK);
        }
        if write.write_all(text.as_bytes()).is_ok() {
            return Ok(read);
        }
    }
    use std::os::unix::fs::OpenOptionsExt;
    let path = crate::hooks::runtime_dir().join(format!("stdin-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut f = std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path)?;
    let _ = std::fs::remove_file(&path);
    f.write_all(text.as_bytes())?;
    f.rewind()?;
    Ok(f)
}

/// Give `cmd` the first prompt as its stdin. Without it, the agent still
/// starts, with the terminal as its stdin as usual.
fn feed(cmd: &mut Command, program: &str, text: &str) {
    match stdin_holding(text) {
        Ok(f) => {
            cmd.stdin(f);
        }
        Err(e) => eprintln!("trix: couldn't hand {program} its first prompt ({e}): starting it without."),
    }
}

/// `<kind> [--stdin <text>] -- <command> [args…]`: the kind, what its stdin
/// starts with, its command and arguments.
fn parse(args: &[String]) -> Option<(Kind, Option<&str>, &str, &[String])> {
    let kind = args.first().and_then(|k| Kind::from_label(k)).filter(|k| !ways(*k).is_empty())?;
    let (stdin, rest) = match args.get(1).map(String::as_str) {
        Some("--stdin") => (Some(args.get(2)?.as_str()), &args[3..]),
        _ => (None, &args[1..]),
    };
    let (program, agent_args) = rest.strip_prefix(&["--".to_string()])?.split_first()?;
    Some((kind, stdin, program, agent_args))
}

/// `PATH`, with `extra` (typically `~/.local/bin`, where install scripts put
/// agents) last if it isn't there already.
fn with_dir(path: Option<&OsStr>, extra: Option<&Path>) -> OsString {
    let mut dirs: Vec<PathBuf> = path.map(|p| std::env::split_paths(p).collect()).unwrap_or_default();
    if let Some(dir) = extra {
        let dir = dir.to_path_buf();
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| path.map(OsStr::to_os_string).unwrap_or_default())
}

/// `PATH`, with `~/.local/bin` (where install scripts put agents) last if
/// it isn't there already.
#[cfg(test)]
fn with_local_bin(path: Option<&OsStr>) -> OsString {
    let local = std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/bin"));
    with_dir(path, local.as_deref())
}

/// Hold this while installing `kind`, so two panes starting the same agent
/// don't install it on top of each other: the second waits, then finds it.
fn lock(kind: Kind) -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    let f = std::fs::File::create(crate::hooks::runtime_dir().join(format!("install-{}.lock", kind.label()))).ok()?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        println!("trix: another pane is installing {}; waiting for it…", kind.label());
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return None;
        }
    }
    Some(f)
}

/// How to launch `program` once it is verified to be installed and runnable.
#[derive(Debug, PartialEq, Eq)]
enum Launch {
    /// Run this executable directly (with `arg0 = program`).
    Bin(PathBuf),
    /// Run through `mise x <pkg> -- <program>` (mise shims aren't on `PATH`).
    Mise { mise: PathBuf, pkg: &'static str },
}

/// Ensure `program` is installed and resolves to a runnable executable,
/// installing it (and recovering once from a half-finished mise install) if
/// needed. Writes pane-facing status to `out` and errors to `err`.
fn prepare(
    kind: Kind,
    program: &str,
    path: Option<&OsStr>,
    local_bin: Option<&Path>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(Launch, OsString), i32> {
    let launch_path = with_dir(path, local_bin);
    if let Some(bin) = usable(program, Some(&launch_path)) {
        return Ok((Launch::Bin(bin), launch_path));
    }

    let Some(via) = pick(kind, path) else {
        let _ = writeln!(err, "trix: {program} isn't installed, and nothing on your PATH can install it (it needs {}).", needs(kind));
        return Err(127);
    };
    let argv = via.argv();
    let _ = writeln!(out, "\x1b[1mtrix:\x1b[0m {program} isn't installed yet. Installing it with {}:\n  {}\n", via.label(), via.command_line());
    let _ = out.flush();

    let installer = find(&argv[0], path).unwrap_or_else(|| PathBuf::from(&argv[0]));
    // Homebrew 7 asks before it installs (or upgrades a dependency), and
    // a question in a pane that reads as "installing" waits unseen. The
    // variable, not `--yes`: older Homebrew has no such flag.
    let mut cmd = Command::new(&installer);
    cmd.args(&argv[1..]).env("HOMEBREW_NO_ASK", "1");
    if let Some(p) = path {
        cmd.env("PATH", p);
    }
    match cmd.status() {
        Ok(s) if s.success() => {}
        Ok(s) => {
            let _ = writeln!(err, "\ntrix: installing {program} failed ({s}). Press Enter to try again, or install it yourself and then press Enter.");
            return Err(s.code().unwrap_or(1));
        }
        Err(e) => {
            let _ = writeln!(err, "\ntrix: couldn't run {}: {e}", argv[0]);
            return Err(127);
        }
    }

    let launch = match via {
        Via::Mise(pkg) => {
            let mise = find("mise", path).unwrap_or_else(|| PathBuf::from("mise"));
            let mut resolved = mise_which(&mise, program, Some(&launch_path));
            if resolved.is_none() {
                // An earlier interrupted install can leave an empty version
                // directory that `mise use -g` treats as already installed.
                // Force-reinstall that version once before giving up.
                let spec = mise_reinstall_spec(&mise, pkg, Some(&launch_path));
                let _ = writeln!(
                    out,
                    "\n\x1b[1mtrix:\x1b[0m {program} looks incomplete (mise found no runnable {program}). Reinstalling it:\n  mise install --force {spec}\n"
                );
                let _ = out.flush();
                let mut fix = Command::new(&mise);
                fix.args(["install", "--force", &spec]);
                if let Some(p) = path {
                    fix.env("PATH", p);
                }
                match fix.status() {
                    Ok(s) if s.success() => {
                        resolved = mise_which(&mise, program, Some(&launch_path));
                    }
                    Ok(s) => {
                        let _ = writeln!(err, "\ntrix: reinstalling {program} failed ({s}). Fix it with:\n  mise install --force {spec}\nthen press Enter to try again.");
                        return Err(s.code().unwrap_or(1));
                    }
                    Err(e) => {
                        let _ = writeln!(err, "\ntrix: couldn't run mise: {e}");
                        return Err(127);
                    }
                }
                if resolved.is_none() {
                    let _ = writeln!(
                        err,
                        "\ntrix: {program} still has no runnable executable after reinstalling with mise. Fix it with:\n  mise install --force {spec}\nor install {program} another way, then press Enter to try again."
                    );
                    return Err(127);
                }
            }
            if let Some(bin) = find(program, Some(&launch_path)) {
                Launch::Bin(bin)
            } else {
                Launch::Mise { mise, pkg }
            }
        }
        _ => {
            let Some(bin) = usable(program, Some(&launch_path)) else {
                let _ = writeln!(
                    err,
                    "\ntrix: {} finished, but no runnable {program} was found on PATH. Add its folder to PATH or reinstall it with:\n  {}\nThen restart trix or press Enter to try again.",
                    via.label(),
                    via.command_line()
                );
                return Err(127);
            };
            Launch::Bin(bin)
        }
    };

    let _ = writeln!(out, "\n\x1b[1mtrix:\x1b[0m {program} is installed. Starting it…\n");
    let _ = out.flush();
    Ok((launch, launch_path))
}

/// `trix install <kind> [--stdin <text>] -- <command> [args…]`, run as a
/// pane's command. Returns the exit code; on success it never returns: it
/// becomes the agent.
pub fn run(args: &[String]) -> i32 {
    let usage = || {
        eprintln!("usage: trix install <kind> [--stdin <text>] -- <command> [args…]   (internal: trix runs it in a pane)");
        2
    };
    let Some((kind, stdin, program, agent_args)) = parse(args) else { return usage() };

    let path = std::env::var_os("PATH");
    let local_bin = std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/bin"));
    let held = lock(kind);
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let (launch, launch_path) = match prepare(kind, program, path.as_deref(), local_bin.as_deref(), &mut stdout, &mut stderr) {
        Ok(ready) => ready,
        Err(code) => return code,
    };
    drop(held);
    // The pane stops holding at "installing" and starts watching the agent.
    crate::hooks::tell("trix", "Installed");

    let mut cmd = match launch {
        Launch::Bin(bin) => {
            let mut c = Command::new(bin);
            c.arg0(program).args(agent_args);
            c
        }
        Launch::Mise { mise, pkg } => {
            // mise installed it, but its shims aren't on this PATH: run it
            // through mise, as Omarchy's wrappers do.
            let mut c = Command::new(mise);
            c.args(["x", pkg, "--", program]).args(agent_args);
            c
        }
    };
    // The installer above had the terminal: only the agent reads the text.
    if let Some(text) = stdin {
        feed(&mut cmd, program, text);
    }
    let err = cmd.env("PATH", &launch_path).exec();
    eprintln!("trix: couldn't start {program}: {err}");
    126
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of fake programs: `tools` are runnable, `plain` are files
    /// without the execute bit.
    fn bin_dir(tag: &str, tools: &[&str], plain: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("trix-install-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (names, mode) in [(tools, 0o755), (plain, 0o644)] {
            for n in names {
                let p = dir.join(n);
                std::fs::write(&p, "#!/bin/sh\n").unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        }
        dir
    }

    #[test]
    fn find_wants_a_runnable_file() {
        let dir = bin_dir("find", &["grok"], &["opencode"]);
        let path = std::env::join_paths([dir.join("nope"), dir.clone()]).unwrap();
        assert_eq!(find("grok", Some(&path)), Some(dir.join("grok")));
        assert_eq!(find("opencode", Some(&path)), None, "not executable");
        assert_eq!(find("cursor-agent", Some(&path)), None);
        assert_eq!(find("grok", None), None);
        let full = dir.join("grok");
        assert_eq!(find(full.to_str().unwrap(), None), Some(full));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn picks_the_first_way_whose_tools_are_there() {
        let dir = bin_dir("pick", &["brew", "npm", "curl", "bash"], &[]);
        let path = dir.clone().into_os_string();
        let p = Some(path.as_os_str());
        assert_eq!(pick(Kind::OpenCode, p), Some(Via::Brew("opencode")));
        assert_eq!(pick(Kind::Cursor, p), Some(Via::BrewCask("cursor-cli")));
        assert_eq!(pick(Kind::Copilot, p), Some(Via::BrewCask("copilot-cli")));
        assert_eq!(pick(Kind::Muse, p), Some(Via::Script("https://dev.meta.ai/install.sh")));
        // Never Homebrew's grok, which is something else.
        assert_eq!(pick(Kind::Grok, p), Some(Via::Npm("@xai-official/grok")));
        assert_eq!(pick(Kind::Shell, p), None);
        assert_eq!(pick(Kind::Custom, p), None);
        let _ = std::fs::remove_dir_all(dir);

        let dir = bin_dir("pick-mise", &["mise", "brew", "npm"], &[]);
        let path = dir.clone().into_os_string();
        assert_eq!(pick(Kind::Grok, Some(&path)), Some(Via::Mise("npm:@xai-official/grok")));
        assert_eq!(pick(Kind::OpenCode, Some(&path)), Some(Via::Mise("opencode")));
        assert_eq!(pick(Kind::Copilot, Some(&path)), Some(Via::Mise("npm:@github/copilot")));
        assert_eq!(pick(Kind::Amp, Some(&path)), Some(Via::Mise("npm:@ampcode/cli")));
        // Meta's install script is the only Muse Code: no mise, Homebrew or npm package.
        assert_eq!(pick(Kind::Muse, Some(&path)), None);
        // mise has no Cursor of Omarchy's to install.
        assert_eq!(pick(Kind::Cursor, Some(&path)), Some(Via::BrewCask("cursor-cli")));
        let _ = std::fs::remove_dir_all(dir);

        // The install script needs bash as well as curl.
        let dir = bin_dir("pick-curl", &["curl"], &[]);
        let path = dir.clone().into_os_string();
        assert_eq!(pick(Kind::Cursor, Some(&path)), None);
        let _ = std::fs::remove_dir_all(dir);

        let dir = bin_dir("pick-npm", &["npm", "curl", "bash"], &[]);
        let path = dir.clone().into_os_string();
        assert_eq!(pick(Kind::Copilot, Some(&path)), Some(Via::Npm("@github/copilot")));
        assert_eq!(pick(Kind::Amp, Some(&path)), Some(Via::Npm("@ampcode/cli")));
        let _ = std::fs::remove_dir_all(dir);
        let dir = bin_dir("pick-script", &["curl", "bash"], &[]);
        let path = dir.clone().into_os_string();
        assert_eq!(pick(Kind::Copilot, Some(&path)), Some(Via::Script("https://gh.io/copilot-install")));
        assert_eq!(pick(Kind::Muse, Some(&path)), Some(Via::Script("https://dev.meta.ai/install.sh")));
        // Google's install script is the only Antigravity CLI.
        assert_eq!(pick(Kind::Antigravity, Some(&path)), Some(Via::Script("https://antigravity.google/cli/install.sh")));
        assert_eq!(pick(Kind::Amp, Some(&path)), Some(Via::Script("https://ampcode.com/install.sh")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn needs_names_each_tool_once() {
        assert_eq!(needs(Kind::Grok), "mise or npm");
        assert_eq!(needs(Kind::OpenCode), "mise, brew or npm");
        assert_eq!(needs(Kind::Cursor), "brew or curl");
        assert_eq!(needs(Kind::Copilot), "mise, brew, npm or curl");
        assert_eq!(needs(Kind::Muse), "curl");
        assert_eq!(needs(Kind::Antigravity), "curl");
        assert_eq!(needs(Kind::Amp), "mise, npm or curl");
    }

    #[test]
    fn wrap_keeps_the_agents_own_command_line() {
        let (prog, args) = wrap(Path::new("/x/trix"), Kind::Grok, None, "grok".into(), vec!["--session-id".into(), "u".into(), "-- hi".into()]);
        assert_eq!(prog, "/x/trix");
        assert_eq!(args, ["install", "grok", "--", "grok", "--session-id", "u", "-- hi"]);
        // A first prompt for the agent's stdin, whatever it starts with.
        let (_, args) = wrap(Path::new("/x/trix"), Kind::Amp, Some("-- fix\nit"), "amp".into(), vec!["--fast".into()]);
        assert_eq!(args, ["install", "amp", "--stdin", "-- fix\nit", "--", "amp", "--fast"]);
    }

    /// What the agent reads on its stdin: the text, then the end.
    #[test]
    fn stdin_holds_the_prompt_and_ends() {
        use std::io::Read;
        for text in ["fix the login\nthen run the tests", "", &"a long prompt, longer than a pipe holds. ".repeat(40_000)] {
            let mut read = String::new();
            stdin_holding(text).unwrap().read_to_string(&mut read).unwrap();
            assert_eq!(read.len(), text.len());
            assert!(read == text);
        }
    }

    /// The agent `trix install` becomes reads the prompt on its stdin, and
    /// keeps its own arguments.
    #[test]
    fn the_agent_starts_with_its_prompt_on_stdin() {
        let dir = bin_dir("stdin", &[], &[]);
        let out = dir.join("out");
        let script = dir.join("amp");
        std::fs::write(&script, format!("#!/bin/sh\ncat > '{0}'\nprintf ' [%s]' \"$@\" >> '{0}'\n", out.display())).unwrap();
        // Through sh, not exec'd: a child another test is spawning may hold
        // the descriptor it was written with until its own exec, and a file
        // open for writing can't be exec'd (ETXTBSY).
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(&script).args(["--fast", "-x y"]);
        feed(&mut cmd, "amp", "- fix it\nplease");
        assert!(cmd.status().unwrap().success());
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "- fix it\nplease [--fast] [-x y]");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn install_arguments() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let args = v(&["grok", "--", "grok", "--session-id", "u"]);
        assert_eq!(parse(&args), Some((Kind::Grok, None, "grok", &args[3..])));
        // The prompt is one argument, whatever it holds.
        let args = v(&["amp", "--stdin", "-- fix it", "--", "amp", "--fast"]);
        assert_eq!(parse(&args), Some((Kind::Amp, Some("-- fix it"), "amp", &args[5..])));
        let args = v(&["amp", "--stdin", "--", "--", "amp"]);
        assert_eq!(parse(&args), Some((Kind::Amp, Some("--"), "amp", &args[5..])));
        for bad in [&["amp"][..], &["amp", "--"], &["amp", "--stdin"], &["amp", "--stdin", "hi", "amp"], &["shell", "--", "sh"], &["gpt", "--", "gpt"]] {
            assert_eq!(parse(&v(bad)), None, "{bad:?}");
        }
    }

    #[test]
    fn local_bin_is_added_once() {
        let Some(home) = std::env::var_os("HOME") else { return };
        let local = Path::new(&home).join(".local/bin");
        let p = with_local_bin(Some(OsStr::new("/usr/bin")));
        assert_eq!(std::env::split_paths(&p).collect::<Vec<_>>(), [PathBuf::from("/usr/bin"), local.clone()]);
        let again = with_local_bin(Some(&p));
        assert_eq!(again, p);
    }

    /// Write an executable script in a child shell so this test process never
    /// holds a write descriptor that a parallel test's fork could inherit
    /// (which would fail `exec` with `ETXTBSY`).
    fn write_script(path: &Path, body: &str) {
        let status = Command::new("/bin/sh")
            .args(["-c", "printf '%s' \"$1\" > \"$0\" && chmod 755 \"$0\""])
            .arg(path)
            .arg(body)
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Fresh temp directory for one install test.
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("trix-install-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn mise_install_verifies_executable_before_starting() {
        let dir = scratch("mise-ok");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let real = dir.join("real-opencode");
        write_script(&real, "#!/bin/sh\nexit 0\n");
        let log = dir.join("mise.log");
        let mise = bin.join("mise");
        write_script(
            &mise,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$1\" in\n  use) exit 0 ;;\n  which) printf '%s\\n' '{}' ; exit 0 ;;\nesac\nexit 1\n",
                log.display(),
                real.display(),
            ),
        );

        let path = bin.clone().into_os_string();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (launch, _) = prepare(Kind::OpenCode, "opencode", Some(&path), None, &mut out, &mut err).unwrap();
        assert_eq!(launch, Launch::Mise { mise, pkg: "opencode" });
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert!(stdout.contains("opencode is installed. Starting it…"), "stdout: {stdout}");
        assert!(stderr.is_empty(), "stderr: {stderr}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "use -g opencode\nwhich opencode\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mise_recovers_from_half_finished_install_once() {
        let dir = scratch("mise-recover");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let real = dir.join("real-opencode");
        write_script(&real, "#!/bin/sh\nexit 0\n");
        let fixed = dir.join("fixed");
        let log = dir.join("mise.log");
        let mise = bin.join("mise");
        write_script(
            &mise,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{0}'\ncase \"$1\" in\n  use) exit 0 ;;\n  current) printf '2.4.5\\n' ; exit 0 ;;\n  which)\n    if [ -f '{1}' ]; then\n      printf '%s\\n' '{2}'\n      exit 0\n    fi\n    exit 1\n    ;;\n  install)\n    : > '{1}'\n    exit 0\n    ;;\nesac\nexit 1\n",
                log.display(),
                fixed.display(),
                real.display(),
            ),
        );

        let path = bin.clone().into_os_string();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (launch, _) = prepare(Kind::OpenCode, "opencode", Some(&path), None, &mut out, &mut err).unwrap();
        assert_eq!(launch, Launch::Mise { mise, pkg: "opencode" });
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert!(stdout.contains("mise install --force opencode@2.4.5"), "stdout: {stdout}");
        assert!(stdout.contains("opencode is installed. Starting it…"), "stdout: {stdout}");
        assert!(stderr.is_empty(), "stderr: {stderr}");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "use -g opencode\nwhich opencode\ncurrent opencode\ninstall --force opencode@2.4.5\nwhich opencode\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mise_gives_up_after_one_force_reinstall_if_still_missing() {
        let dir = scratch("mise-still-broken");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = dir.join("mise.log");
        let mise = bin.join("mise");
        // `which` returns a file without execute permissions — not runnable.
        let non_exec = dir.join("non-exec-opencode");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_script(
            &mise,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{0}'\ncase \"$1\" in\n  use) exit 0 ;;\n  current) printf '2.4.5\\n' ; exit 0 ;;\n  install) exit 0 ;;\n  which) printf '%s\\n' '{1}' ; exit 0 ;;\nesac\nexit 1\n",
                log.display(),
                non_exec.display(),
            ),
        );

        let path = bin.clone().into_os_string();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let res = prepare(Kind::OpenCode, "opencode", Some(&path), None, &mut out, &mut err);
        assert_eq!(res, Err(127));
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert!(!stdout.contains("is installed. Starting it…"), "must not claim success: {stdout}");
        assert!(stderr.contains("mise install --force opencode@2.4.5"), "stderr: {stderr}");
        // Only one force-reinstall attempt.
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "use -g opencode\nwhich opencode\ncurrent opencode\ninstall --force opencode@2.4.5\nwhich opencode\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mise_reinstall_failure_reports_fix_command() {
        let dir = scratch("mise-reinstall-fail");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = dir.join("mise.log");
        let mise = bin.join("mise");
        write_script(
            &mise,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$1\" in\n  use) exit 0 ;;\n  current) printf '0.174.0\\n' ; exit 0 ;;\n  which) exit 1 ;;\n  install) exit 1 ;;\nesac\nexit 1\n",
                log.display(),
            ),
        );

        let path = bin.clone().into_os_string();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let res = prepare(Kind::Codex, "codex", Some(&path), None, &mut out, &mut err);
        assert_eq!(res, Err(1));
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert!(!stdout.contains("is installed. Starting it…"), "must not claim success: {stdout}");
        assert!(stderr.contains("mise install --force codex@0.174.0"), "stderr: {stderr}");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "use -g codex\nwhich codex\ncurrent codex\ninstall --force codex@0.174.0\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mise_recovery_works_for_scoped_npm_packages_and_missing_current() {
        // Scoped npm package with active version (Grok).
        let dir = scratch("mise-npm-scoped");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let real = dir.join("real-grok");
        write_script(&real, "#!/bin/sh\nexit 0\n");
        let fixed = dir.join("fixed");
        let log = dir.join("mise.log");
        let mise = bin.join("mise");
        write_script(
            &mise,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{0}'\ncase \"$1\" in\n  use) exit 0 ;;\n  current) printf '1.0.104\\n' ; exit 0 ;;\n  which)\n    if [ -f '{1}' ]; then\n      printf '%s\\n' '{2}'\n      exit 0\n    fi\n    exit 1\n    ;;\n  install)\n    : > '{1}'\n    exit 0\n    ;;\nesac\nexit 1\n",
                log.display(),
                fixed.display(),
                real.display(),
            ),
        );
        let path = bin.clone().into_os_string();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (launch, _) = prepare(Kind::Grok, "grok", Some(&path), None, &mut out, &mut err).unwrap();
        assert_eq!(launch, Launch::Mise { mise, pkg: "npm:@xai-official/grok" });
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "use -g npm:@xai-official/grok\nwhich grok\ncurrent npm:@xai-official/grok\ninstall --force npm:@xai-official/grok@1.0.104\nwhich grok\n"
        );
        let _ = std::fs::remove_dir_all(dir);

        // When `mise current` prints nothing, fall back to bare package name (Gemini).
        let dir = scratch("mise-npm-no-current");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let real = dir.join("real-gemini");
        write_script(&real, "#!/bin/sh\nexit 0\n");
        let fixed = dir.join("fixed");
        let log = dir.join("mise.log");
        let mise = bin.join("mise");
        write_script(
            &mise,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{0}'\ncase \"$1\" in\n  use) exit 0 ;;\n  current) exit 0 ;;\n  which)\n    if [ -f '{1}' ]; then\n      printf '%s\\n' '{2}'\n      exit 0\n    fi\n    exit 1\n    ;;\n  install)\n    : > '{1}'\n    exit 0\n    ;;\nesac\nexit 1\n",
                log.display(),
                fixed.display(),
                real.display(),
            ),
        );
        let path = bin.clone().into_os_string();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (launch, _) = prepare(Kind::Gemini, "gemini", Some(&path), None, &mut out, &mut err).unwrap();
        assert_eq!(launch, Launch::Mise { mise, pkg: "npm:@google/gemini-cli" });
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "use -g npm:@google/gemini-cli\nwhich gemini\ncurrent npm:@google/gemini-cli\ninstall --force npm:@google/gemini-cli\nwhich gemini\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn broken_mise_shim_counts_as_missing_and_recovers() {
        let dir = scratch("mise-broken-shim");
        let bin = dir.join("bin");
        let shims = dir.join("mise/shims");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&shims).unwrap();
        let real = dir.join("real-gemini");
        write_script(&real, "#!/bin/sh\nexit 0\n");
        let active = dir.join("active");
        let log = dir.join("mise.log");
        let mise = bin.join("mise");
        write_script(
            &mise,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{0}'\ncase \"$1\" in\n  use)\n    : > '{1}'\n    exit 0\n    ;;\n  which)\n    if [ -f '{1}' ]; then\n      printf '%s\\n' '{2}'\n      exit 0\n    fi\n    exit 1\n    ;;\nesac\nexit 1\n",
                log.display(),
                active.display(),
                real.display(),
            ),
        );
        let shim = shims.join("gemini");
        std::os::unix::fs::symlink(&mise, &shim).unwrap();

        let path = std::env::join_paths([&shims, &bin]).unwrap();
        // Inactive/broken shim must look missing so trix installs/activates it.
        assert_eq!(usable("gemini", Some(&path)), None);

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (launch, _) = prepare(Kind::Gemini, "gemini", Some(&path), None, &mut out, &mut err).unwrap();
        assert_eq!(launch, Launch::Bin(shim.clone()));
        assert!(String::from_utf8(out).unwrap().contains("gemini is installed. Starting it…"));
        assert!(err.is_empty());

        // Now that the shim resolves, `usable` accepts it and `prepare` skips installing.
        assert_eq!(usable("gemini", Some(&path)), Some(shim.clone()));
        let (mut out2, mut err2) = (Vec::new(), Vec::new());
        let (launch2, _) = prepare(Kind::Gemini, "gemini", Some(&path), None, &mut out2, &mut err2).unwrap();
        assert_eq!(launch2, Launch::Bin(shim));
        assert!(out2.is_empty());
        assert!(err2.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn non_mise_install_verifies_binary_before_claiming_installed() {
        // Brew exits 0 without producing `opencode` on PATH.
        let dir = scratch("brew-missing-after");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_script(&bin.join("brew"), "#!/bin/sh\nexit 0\n");

        let path = bin.clone().into_os_string();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let res = prepare(Kind::OpenCode, "opencode", Some(&path), None, &mut out, &mut err);
        assert_eq!(res, Err(127));
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert!(!stdout.contains("is installed. Starting it…"), "must not claim success: {stdout}");
        assert!(stderr.contains("brew install opencode"), "stderr: {stderr}");
        let _ = std::fs::remove_dir_all(dir);

        // Brew exits 0 and puts a runnable `opencode` in `local_bin`.
        let dir = scratch("brew-ok");
        let bin = dir.join("bin");
        let local = dir.join("local");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        let installed = local.join("opencode");
        write_script(
            &bin.join("brew"),
            &format!("#!/bin/sh\nprintf '#!/bin/sh\\n' > '{0}' && PATH=/usr/bin:/bin chmod 755 '{0}'\n", installed.display()),
        );

        let path = bin.clone().into_os_string();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (launch, launch_path) = prepare(Kind::OpenCode, "opencode", Some(&path), Some(&local), &mut out, &mut err).unwrap();
        assert_eq!(launch, Launch::Bin(installed));
        assert!(std::env::split_paths(&launch_path).any(|d| d == local));
        assert!(String::from_utf8(out).unwrap().contains("opencode is installed. Starting it…"));
        assert!(err.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
