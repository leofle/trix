//! End-to-end benchmarks: real trix binaries in throwaway sandboxes, driven
//! through a terminal of our own, with this program as every agent.
//!
//! ```text
//! cargo bench --bench e2e                      # this tree
//! cargo bench --bench e2e -- --only key --rounds 5
//! benches/compare.sh origin/main               # this tree against another, interleaved
//! ```
//!
//! Every sandbox has its own HOME, XDG folders and session name, and an
//! environment started from nothing, so it never meets a workspace you have
//! open. The whole run moves out from under whatever started it first: trix
//! looks at its parents to choose a new server's environment, and a run
//! started from a trix pane must not be taken for that pane's.
//!
//! With several binaries every round runs each of them, in an order that
//! alternates, so a slow spell of the machine hits all of them alike.

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::Processor;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const READY: &str = "@READY@";
const END: &str = "@END@";
const LONG: Duration = Duration::from_secs(120);

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // As the shell of a sandbox that wants to know when its shells came up.
    if std::env::args().next().is_some_and(|me| me.ends_with("/benchsh")) {
        note("up.log", "up");
        return load(&["idle".into()]);
    }
    if args.first().map(String::as_str) == Some("__load") {
        return load(&args[1..]);
    }
    let opts = match Opts::parse(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    check_the_statistics();
    detach();
    std::process::exit(run(&opts));
}

// ───────────────────────────── options ─────────────────────────────

const USAGE: &str = "usage: cargo bench --bench e2e -- [--trix label=path]… [--rounds N] [--only a,b] [--json FILE] [--list]";

struct Opts {
    /// What to measure: (label, binary). The first is what others are compared with.
    bins: Vec<(String, PathBuf)>,
    rounds: Option<usize>,
    only: Vec<String>,
    json: Option<PathBuf>,
    list: bool,
}

impl Opts {
    fn parse(args: &[String]) -> Result<Opts, String> {
        let mut o = Opts { bins: Vec::new(), rounds: None, only: Vec::new(), json: None, list: false };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let mut value = || it.next().cloned().ok_or(format!("{a} takes a value"));
            match a.as_str() {
                // cargo bench passes it.
                "--bench" => {}
                "--trix" => {
                    let v = value()?;
                    let (label, path) = v.split_once('=').ok_or("--trix takes label=path")?;
                    let path = std::fs::canonicalize(path).map_err(|e| format!("{path}: {e}"))?;
                    o.bins.push((label.into(), path));
                }
                "--rounds" => o.rounds = Some(value()?.parse().map_err(|_| "--rounds takes a number")?),
                "--only" => o.only = value()?.split(',').map(String::from).collect(),
                "--json" => o.json = Some(value()?.into()),
                "--list" => o.list = true,
                other => return Err(format!("unknown option '{other}'")),
            }
        }
        if o.bins.is_empty() {
            o.bins.push(("trix".into(), PathBuf::from(env!("CARGO_BIN_EXE_trix"))));
        }
        Ok(o)
    }
}

/// Move out from under whatever started this: a process of its own, in a
/// session of its own, whose parent is init. The first process waits, passes
/// the exit status on, and when it goes early (ctrl-C) takes the run along.
fn detach() {
    let pipe = || {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
    };
    let (mut status_r, status_w) = pipe();
    let (alive_r, alive_w) = pipe();
    // Safe: nothing has started a thread yet.
    match unsafe { libc::fork() } {
        -1 => panic!("fork failed"),
        0 => {
            drop((status_r, alive_w));
            unsafe { libc::setsid() };
            if unsafe { libc::fork() } != 0 {
                unsafe { libc::_exit(0) };
            }
            for fd in [status_w.as_raw_fd(), alive_r.as_raw_fd()] {
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
            // Wait to be init's.
            let was = std::process::id();
            while unsafe { libc::getsid(0) } as u32 == unsafe { libc::getppid() } as u32 && was != 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            STATUS.set(Mutex::new(status_w)).ok();
            std::thread::spawn(move || {
                let mut alive = alive_r;
                let _ = alive.read(&mut [0]);
                // The one waiting went: stop what's running, then this.
                finish(130);
            });
        }
        pid => {
            drop((status_w, alive_r));
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
            let mut code = [1u8];
            let _ = status_r.read(&mut code);
            std::process::exit(code[0].into());
        }
    }
}

static STATUS: std::sync::OnceLock<Mutex<File>> = std::sync::OnceLock::new();

/// A sandbox that is up, to stop on the way out.
#[derive(Clone)]
struct Up {
    trix: PathBuf,
    env: Vec<(String, String)>,
    root: PathBuf,
    run: PathBuf,
}

static UP: Mutex<Vec<Up>> = Mutex::new(Vec::new());

fn finish(code: u8) -> ! {
    let up = std::mem::take(&mut *UP.lock().unwrap_or_else(|e| e.into_inner()));
    up.iter().for_each(stop);
    if let Some(s) = STATUS.get() {
        let _ = s.lock().unwrap().write_all(&[code]);
    }
    std::process::exit(code.into());
}

fn stop(up: &Up) {
    let mut kill = Command::new(&up.trix);
    kill.args(["-s", &session_of(&up.env), "kill"]).env_clear().envs(up.env.iter().cloned());
    let _ = kill.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    for dir in [&up.root, &up.run] {
        // Only what this made, by its name.
        if dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with("tb-")) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn session_of(env: &[(String, String)]) -> String {
    env.iter().find(|(k, _)| k == "BENCH_SESSION").map(|(_, v)| v.clone()).unwrap()
}

// ───────────────────────────── the agents ─────────────────────────────

/// What this program does as an agent in a pane.
fn load(args: &[String]) {
    let out = std::io::stdout();
    let mut out = out.lock();
    let mut say = |s: &str| {
        out.write_all(s.as_bytes()).unwrap();
        out.flush().unwrap();
    };
    let n: usize = args.get(1).and_then(|n| n.parse().ok()).unwrap_or(0);
    let mut input = std::io::stdin();
    let mut buf = [0u8; 4096];
    raw_mode(0);
    match args[0].as_str() {
        // Sits there.
        "idle" => say(READY),
        // Sends back what it gets, `n` ms after it comes: an agent's TUI takes
        // a few to draw what was typed.
        "echo" => {
            say(READY);
            while let Ok(len) = input.read(&mut buf) {
                if len == 0 {
                    return;
                }
                std::thread::sleep(Duration::from_millis(n as u64));
                out.write_all(&buf[..len]).unwrap();
                out.flush().unwrap();
            }
        }
        // A working agent's status line, redrawn every `n` ms.
        "spin" => {
            say(READY);
            for i in 0..usize::MAX {
                let dot = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"][i % 8];
                say(&format!("\r\x1b[2K\x1b[35m{dot}\x1b[0m Working… ({i} · esc to interrupt)"));
                std::thread::sleep(Duration::from_millis(n as u64));
            }
        }
        // `n` lines of scrollback, and then each size the terminal gets.
        "fill" => {
            say(&text(n));
            say(END);
            extern "C" fn woken(_: libc::c_int) {}
            unsafe {
                // Without SA_RESTART: the read below comes back for it.
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = woken as extern "C" fn(libc::c_int) as usize;
                libc::sigaction(libc::SIGWINCH, &act, std::ptr::null_mut());
            }
            loop {
                let got = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
                if got >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    if got <= 0 {
                        return;
                    }
                    continue;
                }
                let mut size = winsize(0, 0);
                unsafe { libc::ioctl(0, libc::TIOCGWINSZ as _, &raw mut size) };
                note("sizes.log", &size.ws_col.to_string());
            }
        }
        // Once something is typed, `n` MB as fast as they go.
        "flood" => {
            say(READY);
            let _ = input.read(&mut buf);
            let chunk = text(4000);
            let mut left = n << 20;
            while left > 0 {
                let mut cut = left.min(chunk.len());
                while !chunk.is_char_boundary(cut) {
                    cut -= 1;
                }
                say(&chunk[..cut]);
                left = left.saturating_sub(cut.max(1));
            }
            say(&format!("\x1b[0m\r\n{END}"));
        }
        // Once something is typed, `n` frames of a full-screen program.
        "tui" => {
            say(&format!("\x1b[?1049h\x1b[2J\x1b[H{READY}"));
            let _ = input.read(&mut buf);
            for f in 0..n {
                let mut s = String::from("\x1b[?2026h\x1b[H");
                for row in 0..40 {
                    s.push_str(&format!("\x1b[{};1H\x1b[3{}m{:>6}\x1b[0m │ {:-<90}\x1b[K", row + 1, row % 8, f + row, "src/lib.rs "));
                }
                s.push_str("\x1b[?2026l");
                say(&s);
            }
            say(&format!("\x1b[2J\x1b[H{END}"));
        }
        // `n` KB/s of output, for good.
        "stream" => {
            say(READY);
            let chunk = text(200);
            let mut at = 0;
            loop {
                let mut end = (at + (n << 10) / 50).min(chunk.len());
                while !chunk.is_char_boundary(end) {
                    end += 1;
                }
                say(&chunk[at..end]);
                at = if end == chunk.len() { 0 } else { end };
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        other => panic!("no load '{other}'"),
    }
    while input.read(&mut buf).is_ok_and(|n| n > 0) {}
}

/// The clock every process here shares, in ns.
fn mono() -> u64 {
    let mut t: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

/// Leave word, with the time, in a file of the sandbox's home.
fn note(file: &str, what: &str) {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    if let Ok(mut f) = File::options().create(true).append(true).open(home.join(file)) {
        let _ = f.write_all(format!("{what} {}\n", mono()).as_bytes());
    }
}

fn raw_mode(fd: i32) {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) == 0 {
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(fd, libc::TCSANOW, &t);
        }
    }
}

/// `n` lines such as an agent prints: some colored, some wide, some long.
fn text(n: usize) -> String {
    let mut s = String::new();
    for i in 0..n {
        match i % 8 {
            0 => s.push_str(&format!("\x1b[1;32m+{i:>6}\x1b[0m     \x1b[38;5;117mlet\x1b[0m total = items.iter().map(|i| i.len()).sum::<usize>();\r\n")),
            1 => s.push_str(&format!("\x1b[31m-{i:>6}\x1b[0m     let total = 0; // was never right, see the issue\r\n")),
            5 => s.push_str(&format!(" {i:>6} ─── 日本語の行 ✓ done · {} files\r\n", i * 7)),
            7 => s.push_str("\r\n"),
            _ => s.push_str(&format!(" {i:>6} test result: ok. {i} passed; 0 failed; finished in 0.{:02}s in the usual place\r\n", i % 100)),
        }
    }
    s
}

// ───────────────────────────── the sandbox ─────────────────────────────

struct Sandbox {
    up: Up,
    session: String,
    server: Option<Child>,
    agents: usize,
}

impl Sandbox {
    fn new(trix: &Path) -> Sandbox {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("tb-{}-{n}", std::process::id());
        // Saved state on a real disk, sockets where they are in real use.
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(&name);
        let run = Path::new("/tmp").join(&name);
        std::fs::DirBuilder::new().mode(0o700).create(&run).expect("a runtime folder of our own");
        for d in ["home", "config/trix", "state/trix", "cache", "bin", "work"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("config/trix/config.toml"),
            "[notify]\non = []\n[sound]\ndone = \"off\"\nneeds_you = \"off\"\n[workspace]\nrestore = \"always\"\n[cost]\nlive_prices = false\n",
        )
        .unwrap();
        std::fs::write(root.join("home/.gitconfig"), "[user]\nname = bench\nemail = bench@example.com\n[init]\ndefaultBranch = main\n[commit]\ngpgsign = false\n").unwrap();
        let session = format!("b{}n{n}", std::process::id());
        let p = |s: &str| root.join(s).display().to_string();
        let env = [
            ("HOME", p("home")),
            ("PATH", format!("{}:/usr/local/bin:/usr/bin:/bin", p("bin"))),
            ("SHELL", "/bin/sh".into()),
            ("PS1", READY.into()),
            ("LANG", "C.UTF-8".into()),
            ("TERM", "xterm-256color".into()),
            ("XDG_RUNTIME_DIR", run.display().to_string()),
            ("XDG_CONFIG_HOME", p("config")),
            ("XDG_STATE_HOME", p("state")),
            ("XDG_CACHE_HOME", p("cache")),
            ("XDG_DATA_HOME", p("cache")),
            ("BENCH_SESSION", session.clone()),
            // The checkout this is in isn't the sandbox's business.
            ("GIT_CEILING_DIRECTORIES", root.display().to_string()),
        ];
        let env: Vec<_> = env.map(|(k, v)| (k.to_string(), v)).into();
        let up = Up { trix: trix.to_path_buf(), env, root, run };
        UP.lock().unwrap().push(up.clone());
        let sb = Sandbox { up, session, server: None, agents: 0 };
        let mut git = Command::new(real_git());
        git.arg("-C").arg(sb.work()).args(["rev-parse", "--git-dir"]).env_clear().envs(sb.up.env.iter().cloned());
        assert!(!git.stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success(), "a sandbox's work folder is in a git repository");
        sb
    }

    /// What its agents left word of in `file`: what, and when.
    fn notes(&self, file: &str) -> Vec<(String, u64)> {
        let text = std::fs::read_to_string(self.up.root.join("home").join(file)).unwrap_or_default();
        text.lines().filter_map(|l| l.split_once(' ')).filter_map(|(w, at)| Some((w.to_string(), at.parse().ok()?))).collect()
    }

    /// Ask `done` until it says so.
    fn until(&self, what: &str, mut done: impl FnMut() -> bool) -> Instant {
        let since = Instant::now();
        while !done() {
            assert!(since.elapsed() < LONG, "never: {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
        Instant::now()
    }

    /// Every `git` trix runs leaves a byte in `git.log` first.
    fn count_git(&self) {
        let shim = self.up.root.join("bin/git");
        std::fs::write(&shim, format!("#!/bin/sh\nprintf . >> '{}'\nexec {} \"$@\"\n", self.up.root.join("git.log").display(), real_git().display())).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn git_runs(&self) -> u64 {
        std::fs::metadata(self.up.root.join("git.log")).map_or(0, |m| m.len())
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.up.trix);
        c.args(["-s", &self.session]).args(args).env_clear().envs(self.up.env.iter().cloned()).current_dir(self.up.root.join("work")).stdin(Stdio::null());
        c
    }

    fn trix(&self, args: &[&str]) -> String {
        let out = self.cmd(args).output().unwrap();
        assert!(out.status.success(), "trix {args:?}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A server of this sandbox's own, as `trix` starts one.
    fn start(&mut self) -> Duration {
        let log = File::options().create(true).append(true).open(self.up.root.join("server.log")).unwrap();
        let at = Instant::now();
        let mut c = Command::new(&self.up.trix);
        c.arg("server").env_clear().envs(self.up.env.iter().cloned()).env("TRIX_SESSION", &self.session).current_dir(self.up.root.join("work"));
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log).process_group(0);
        self.server = Some(c.spawn().unwrap());
        let up = self.wait_socket(at);
        self.check();
        up
    }

    fn socket(&self) -> PathBuf {
        self.up.run.join(format!("trix/session-{}.sock", self.session))
    }

    fn wait_socket(&self, since: Instant) -> Duration {
        while UnixStream::connect(self.socket()).is_err() {
            assert!(since.elapsed() < Duration::from_secs(20), "the server never came up: {}", std::fs::read_to_string(self.up.root.join("server.log")).unwrap_or_default());
            std::thread::sleep(Duration::from_micros(200));
        }
        since.elapsed()
    }

    /// The server's pid, from the socket it answers on.
    fn server_pid(&self) -> u32 {
        if let Some(c) = &self.server {
            return c.id();
        }
        peer_pid(&UnixStream::connect(self.socket()).expect("the sandbox's server"))
    }

    /// The server is this sandbox's and nothing but: its environment says so.
    fn check(&self) {
        let pid = self.server_pid();
        if let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) {
            let env = String::from_utf8_lossy(&env).into_owned();
            let vars: Vec<&str> = env.split('\0').collect();
            for name in ["HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
                let want = format!("{name}={}", self.up.env.iter().find(|(k, _)| k == name).unwrap().1);
                if !vars.contains(&want.as_str()) {
                    eprintln!("the server isn't in its sandbox ({name}): stopping");
                    finish(1);
                }
            }
        }
    }

    /// `n` agents running this program as `what`, each in `dir(i)`.
    fn agents(&mut self, n: usize, what: &str, dir: impl Fn(usize) -> PathBuf) {
        let me = std::env::current_exe().unwrap();
        for _ in 0..n {
            self.agents += 1;
            let i = self.agents;
            let cwd = dir(i);
            std::fs::create_dir_all(&cwd).unwrap();
            self.trix(&["spawn", "custom", "--name", &format!("a{i}"), "--cwd", cwd.to_str().unwrap(), "--args", &format!("exec '{}' __load {what}", me.display())]);
        }
        let mark = if what.starts_with("fill") { END } else { READY };
        let first = self.agents - n + 1;
        for i in first..=self.agents {
            if what.starts_with("spin") || what.starts_with("stream") {
                continue;
            }
            let at = Instant::now();
            while !self.trix(&["read", &format!("a{i}"), "-n", "50"]).contains(mark) {
                assert!(at.elapsed() < LONG, "agent {i} never got to {mark}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn work(&self) -> PathBuf {
        self.up.root.join("work")
    }

    fn attach(&self) -> Terminal {
        let t = Terminal::spawn(self.cmd(&["attach"]), COLS, ROWS);
        t.wait(0, "trix").expect("the workspace on screen");
        t
    }

    /// A repository of 300 files and a worktree of it for each of `n` agents,
    /// each with 3 files changed and 2 new ones.
    fn worktrees(&self, n: usize) -> Vec<PathBuf> {
        let git = |dir: &Path, args: &[&str]| {
            let out = Command::new(real_git()).arg("-C").arg(dir).args(args).env_clear().envs(self.up.env.iter().cloned()).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let repo = self.up.root.join("repo");
        for i in 0..300 {
            let f = repo.join(format!("src/m{}/f{i}.rs", i % 20));
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text(60)).unwrap();
        }
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "start"]);
        (1..=n)
            .map(|i| {
                let dir = self.up.root.join(format!("wt/w{i}"));
                git(&repo, &["worktree", "add", "-q", "-b", &format!("w{i}"), dir.to_str().unwrap()]);
                for f in 0..3 {
                    std::fs::write(dir.join(format!("src/m{f}/f{f}.rs")), text(50)).unwrap();
                }
                for f in 0..2 {
                    std::fs::write(dir.join(format!("new{f}.txt")), text(40)).unwrap();
                }
                dir
            })
            .collect()
    }

    /// Every process of this sandbox's holders.
    fn holders(&self) -> Vec<u32> {
        let names = std::fs::read_dir(self.up.run.join("trix")).into_iter().flatten().flatten();
        names.filter_map(|e| e.file_name().to_string_lossy().strip_prefix("holder.")?.strip_suffix(".sock")?.rsplit('.').next()?.parse().ok()).collect()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        UP.lock().unwrap().retain(|u| u.root != self.up.root);
        stop(&self.up);
        if let Some(mut c) = self.server.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn real_git() -> PathBuf {
    ["/usr/local/bin/git", "/usr/bin/git", "/bin/git"].iter().map(PathBuf::from).find(|p| p.exists()).expect("git in /usr/local/bin, /usr/bin or /bin")
}

#[cfg(target_os = "linux")]
fn peer_pid(s: &UnixStream) -> u32 {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    cred.pid as u32
}

#[cfg(not(target_os = "linux"))]
fn peer_pid(_: &UnixStream) -> u32 {
    0
}

// ───────────────────────────── the terminal ─────────────────────────────

/// What came from trix: every byte, and when each read got its part.
#[derive(Default)]
struct Seen {
    bytes: Vec<u8>,
    /// (length of `bytes` after this read, when).
    reads: Vec<(usize, Instant)>,
    ended: bool,
}

/// What a terminal that got those bytes shows.
struct Screen {
    term: Term<VoidListener>,
    parser: Processor,
    /// How many of the reads it has had.
    fed: usize,
}

struct Size(u16, u16);

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.1.into()
    }
    fn screen_lines(&self) -> usize {
        self.1.into()
    }
    fn columns(&self) -> usize {
        self.0.into()
    }
}

impl Screen {
    fn new(cols: u16, rows: u16) -> Screen {
        Screen { term: Term::new(Config::default(), &Size(cols, rows), VoidListener), parser: Processor::new(), fed: 0 }
    }

    /// Feed it the next read, if there is one: when that came.
    fn feed(&mut self, seen: &Seen) -> Option<Instant> {
        let (end, at) = *seen.reads.get(self.fed)?;
        let start = if self.fed == 0 { 0 } else { seen.reads[self.fed - 1].0 };
        self.parser.advance(&mut self.term, &seen.bytes[start..end]);
        self.fed += 1;
        Some(at)
    }

    /// Its rows, a column a character (a wide one has a blank after it).
    fn rows(&self) -> Vec<Vec<char>> {
        let g = self.term.grid();
        let cell = |l: usize, c: usize| {
            let c = &g[Line(l as i32)][Column(c)];
            if c.flags.contains(Flags::WIDE_CHAR_SPACER) || c.c == '\0' { ' ' } else { c.c }
        };
        (0..g.screen_lines()).map(|l| (0..g.columns()).map(|c| cell(l, c)).collect()).collect()
    }
}

/// The columns of `rows` from `x`, as text.
fn from_column(rows: &[Vec<char>], x: usize) -> Vec<String> {
    rows.iter().map(|r| r[x.min(r.len())..].iter().collect::<String>().trim_end().to_string()).collect()
}

/// As one text, its wide characters without the blanks after them.
fn joined(rows: &[Vec<char>]) -> String {
    from_column(rows, 0).join("\n")
}

struct Terminal {
    master: File,
    child: Child,
    seen: Arc<(Mutex<Seen>, Condvar)>,
    screen: RefCell<Screen>,
}

impl Terminal {
    fn spawn(mut cmd: Command, cols: u16, rows: u16) -> Terminal {
        let (mut master, mut slave) = (0, 0);
        let size = winsize(cols, rows);
        let ok = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), (&raw const size).cast_mut()) };
        assert_eq!(ok, 0, "openpty");
        for fd in [master, slave] {
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let tty = || Stdio::from(slave.try_clone().unwrap());
        cmd.stdin(tty()).stdout(tty()).stderr(tty());
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        drop(slave);
        let seen: Arc<(Mutex<Seen>, Condvar)> = Default::default();
        let (mut r, mut w, s) = (master.try_clone().unwrap(), master.try_clone().unwrap(), seen.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0; 1 << 16];
            let mut answered = 0;
            loop {
                let n = r.read(&mut buf).unwrap_or(0);
                let at = Instant::now();
                let mut seen = s.0.lock().unwrap();
                if n == 0 {
                    seen.ended = true;
                    s.1.notify_all();
                    return;
                }
                seen.bytes.extend_from_slice(&buf[..n]);
                let len = seen.bytes.len();
                seen.reads.push((len, at));
                // What it asks of a terminal as it starts, answered as one would.
                let asked = find(&seen.bytes[answered..], b"\x1b[c").map(|i| answered + i + 3);
                drop(seen);
                s.1.notify_all();
                if let Some(upto) = asked {
                    answered = upto;
                    let _ = w.write_all(b"\x1b[?0u\x1b[?62;22c");
                }
            }
        });
        Terminal { master, child, seen, screen: RefCell::new(Screen::new(cols, rows)) }
    }

    fn send(&self, s: &str) -> Instant {
        let at = Instant::now();
        (&self.master).write_all(s.as_bytes()).unwrap();
        at
    }

    fn resize(&self, cols: u16, rows: u16) -> Instant {
        self.rows();
        self.screen.borrow_mut().term.resize(Size(cols, rows));
        let at = Instant::now();
        let size = winsize(cols, rows);
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &raw const size) };
        at
    }

    /// How much came so far: where to look from.
    fn mark(&self) -> usize {
        self.seen.0.lock().unwrap().bytes.len()
    }

    /// When `text` came, at or after byte `from`.
    fn wait(&self, from: usize, text: &str) -> Option<Instant> {
        self.wait_for(from, LONG, |b| find(b, text.as_bytes()).map(|i| i + text.len()))
    }

    /// What it shows now.
    fn rows(&self) -> Vec<Vec<char>> {
        let (seen, mut screen) = (self.seen.0.lock().unwrap(), self.screen.borrow_mut());
        while screen.feed(&seen).is_some() {}
        screen.rows()
    }

    /// When, after `at`, the screen came to show what it then showed for
    /// `quiet`: the part of it `part` takes, None while that isn't right yet.
    /// What is right at first and changes again wasn't done, so nothing that
    /// comes later is left out, and what never changes back isn't waited for.
    fn shown(&self, at: Instant, quiet: Duration, part: impl Fn(&[Vec<char>]) -> Option<String>) -> Option<Instant> {
        let until = at + LONG;
        let mut since: Option<(Instant, String)> = None;
        let mut seen = self.seen.0.lock().unwrap();
        loop {
            let mut screen = self.screen.borrow_mut();
            while let Some(read) = screen.feed(&seen) {
                if read < at {
                    continue;
                }
                let now = part(&screen.rows());
                if since.as_ref().map(|(_, was)| was) != now.as_ref() {
                    since = now.map(|text| (read, text));
                }
            }
            drop(screen);
            let now = Instant::now();
            let end = match &since {
                Some((at, _)) if now >= *at + quiet => return Some(*at),
                Some((at, _)) => *at + quiet,
                None if now >= until || seen.ended => return None,
                None => until,
            };
            seen = self.seen.1.wait_timeout(seen, end - now).unwrap().0;
        }
    }

    /// When, after `at`, all of `texts` were on screen.
    fn shows(&self, at: Instant, texts: &[&str]) -> Option<Instant> {
        self.shown(at, Duration::from_millis(100), |rows| {
            let all = joined(rows);
            texts.iter().all(|t| all.contains(t)).then(String::new)
        })
    }

    /// When the part `done` names (bytes after `from`) had all come.
    fn wait_for(&self, from: usize, limit: Duration, done: impl Fn(&[u8]) -> Option<usize>) -> Option<Instant> {
        let until = Instant::now() + limit;
        let mut seen = self.seen.0.lock().unwrap();
        loop {
            if let Some(end) = done(&seen.bytes[from.min(seen.bytes.len())..]) {
                let i = seen.reads.partition_point(|(len, _)| *len < from + end);
                return Some(seen.reads[i].1);
            }
            let now = Instant::now();
            if now >= until || seen.ended {
                return None;
            }
            seen = self.seen.1.wait_timeout(seen, until - now).unwrap().0;
        }
    }

    /// Wait until nothing has come for `quiet`.
    fn settle(&self, quiet: Duration) {
        loop {
            let at = self.mark();
            std::thread::sleep(quiet);
            if self.mark() == at {
                return;
            }
        }
    }

    fn frames(&self) -> usize {
        self.seen.0.lock().unwrap().reads.len()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize { ws_col: cols, ws_row: rows, ws_xpixel: 0, ws_ypixel: 0 }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let first = *needle.first()?;
    let mut at = 0;
    while let Some(i) = hay[at..].iter().position(|&b| b == first) {
        if hay[at + i..].starts_with(needle) {
            return Some(at + i);
        }
        at += i + 1;
    }
    None
}

// ───────────────────────────── what a process used ─────────────────────────────

/// A process's use so far, from /proc.
#[derive(Clone, Copy, Default)]
struct Use {
    /// Its own CPU, every thread's, in ms.
    cpu: f64,
    /// Of the children it waited for, in ms.
    children: f64,
    /// Times a thread of it gave the CPU up to wait: its wakeups.
    wakeups: f64,
    /// `read`-like and `write`-like system calls: of the children it waited
    /// for too, as the kernel counts them.
    calls: f64,
}

impl std::ops::Sub for Use {
    type Output = Use;
    fn sub(self, o: Use) -> Use {
        Use { cpu: self.cpu - o.cpu, children: self.children - o.children, wakeups: self.wakeups - o.wakeups, calls: self.calls - o.calls }
    }
}

fn used(pid: u32) -> Use {
    let read = |f: &str| std::fs::read_to_string(format!("/proc/{pid}/{f}")).unwrap_or_default();
    let tick = 1000.0 / unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let stat = read("stat");
    let f: Vec<&str> = stat.rsplit(')').next().unwrap_or("").split_whitespace().collect();
    let field = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    let mut u = Use { children: (field(13) + field(14)) * tick, ..Use::default() };
    for t in std::fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten() {
        let t = t.file_name().to_string_lossy().into_owned();
        // Nanoseconds, where `stat` has only ticks.
        u.cpu += read(&format!("task/{t}/schedstat")).split_whitespace().next().and_then(|n| n.parse::<f64>().ok()).unwrap_or(0.0) / 1e6;
        u.wakeups += read(&format!("task/{t}/status")).lines().find_map(|l| l.strip_prefix("voluntary_ctxt_switches:")?.trim().parse::<f64>().ok()).unwrap_or(0.0);
    }
    u.calls = read("io").lines().filter(|l| l.starts_with("sysc")).filter_map(|l| l.split(' ').nth(1)?.parse::<f64>().ok()).sum();
    u
}

/// Resident memory, in MB.
fn rss(pid: u32) -> f64 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    s.lines().find_map(|l| l.strip_prefix("VmRSS:")?.trim().split(' ').next()?.parse::<f64>().ok()).unwrap_or(0.0) / 1024.0
}

/// Asks the server something over and over, as `trix ls` does, and so finds
/// how long its main loop keeps anyone waiting.
struct Probe {
    stop: Arc<std::sync::atomic::AtomicBool>,
    asking: std::thread::JoinHandle<Vec<(Instant, Instant)>>,
}

impl Probe {
    fn start(sb: &Sandbox) -> Probe {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stopped, mut ask) = (stop.clone(), sb.cmd(&["ls", "--json"]));
        ask.stdout(Stdio::null());
        let asking = std::thread::spawn(move || {
            let mut asked = Vec::new();
            while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                let at = Instant::now();
                assert!(ask.status().unwrap().success(), "trix ls");
                asked.push((at, Instant::now()));
            }
            asked
        });
        Probe { stop, asking }
    }

    /// The longest wait of anyone asking after `at`, in ms.
    fn longest(self, at: Instant) -> f64 {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let asked = self.asking.join().unwrap();
        // One that asked just before waited for the same thing.
        asked.iter().filter(|(_, end)| *end > at).map(|(start, end)| ms(*end - (*start).max(at))).fold(0.0, f64::max)
    }
}

// ───────────────────────────── the scenarios ─────────────────────────────

/// How big the terminal is.
const COLS: u16 = 160;
const ROWS: u16 = 45;
/// How long a screen has to stay as it is to be done. Longer than anything
/// trix puts off on purpose.
const DONE: Duration = Duration::from_millis(500);

/// Samples by metric ("name (unit)").
type Got = BTreeMap<String, Vec<f64>>;

struct Scenario {
    name: &'static str,
    /// How many rounds it gets by default.
    rounds: usize,
    /// Reads /proc.
    linux: bool,
    run: fn(&Path, &mut Got),
}

const SCENARIOS: &[Scenario] = &[
    Scenario { name: "start", rounds: 20, linux: false, run: start },
    Scenario { name: "attach", rounds: 10, linux: false, run: attach },
    Scenario { name: "restore", rounds: 10, linux: false, run: restore },
    Scenario { name: "reattach", rounds: 10, linux: false, run: reattach },
    Scenario { name: "key", rounds: 8, linux: false, run: |t, g| key(t, g, 0) },
    Scenario { name: "key-3ms", rounds: 8, linux: false, run: |t, g| key(t, g, 3) },
    Scenario { name: "key-busy", rounds: 8, linux: false, run: key_busy },
    Scenario { name: "flood", rounds: 10, linux: false, run: flood },
    Scenario { name: "tui", rounds: 10, linux: false, run: tui },
    Scenario { name: "scrollback", rounds: 8, linux: false, run: scrollback },
    Scenario { name: "memory", rounds: 5, linux: true, run: memory },
    Scenario { name: "cli", rounds: 8, linux: false, run: cli },
    Scenario { name: "cpu-0", rounds: 5, linux: true, run: |t, g| cpu(t, g, 0, "idle", true) },
    Scenario { name: "cpu-1", rounds: 5, linux: true, run: |t, g| cpu(t, g, 1, "idle", true) },
    Scenario { name: "cpu-8", rounds: 5, linux: true, run: |t, g| cpu(t, g, 8, "idle", true) },
    Scenario { name: "cpu-20", rounds: 5, linux: true, run: |t, g| cpu(t, g, 20, "idle", true) },
    Scenario { name: "cpu-8-detached", rounds: 5, linux: true, run: |t, g| cpu(t, g, 8, "idle", false) },
    Scenario { name: "cpu-8-working", rounds: 5, linux: true, run: |t, g| cpu(t, g, 8, "spin 100", true) },
    Scenario { name: "cpu-20-working", rounds: 5, linux: true, run: |t, g| cpu(t, g, 20, "spin 100", true) },
    Scenario { name: "cpu-stream", rounds: 5, linux: true, run: cpu_stream },
    Scenario { name: "git-runs", rounds: 5, linux: true, run: git_runs },
];

fn add(got: &mut Got, metric: &str, v: f64) {
    got.entry(metric.into()).or_default().push(v);
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// No server yet: `trix shell` to the shell's prompt, and to the first thing drawn.
fn start(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    let at = Instant::now();
    let t = Terminal::spawn(sb.cmd(&["shell"]), COLS, ROWS);
    // The agent's card.
    let first = t.shows(at, &["shell"]).expect("a first frame");
    let t2 = t.wait(0, READY).expect("the shell's prompt");
    let prompt = if joined(&t.rows()).contains(READY) { t2 } else { t.shows(at, &[READY]).expect("the prompt on screen") };
    sb.check();
    add(got, "start: first frame (ms)", ms(first - at));
    add(got, "start: shell prompt (ms)", ms(prompt - at));
    drop(t);
    drop(sb);
    sb = Sandbox::new(trix);
    let up = sb.start();
    add(got, "start: server answers (ms)", ms(up));
}

/// A workspace with 8 agents: `trix attach` to the first frame.
fn attach(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    let w = sb.work();
    sb.agents(8, "idle", |_| w.clone());
    for _ in 0..5 {
        let at = Instant::now();
        let t = Terminal::spawn(sb.cmd(&["attach"]), COLS, ROWS);
        // The cards, and what the one in front has in its pane.
        let first = t.shows(at, &["a1", "a5", READY]).expect("a frame");
        add(got, "attach: first frame, 8 agents (ms)", ms(first - at));
    }
}

/// 20 saved shells, to all of them back.
fn restore(trix: &Path, got: &mut Got) {
    let sb = Sandbox::new(trix);
    let agents: Vec<_> = (1..=20).map(|i| serde_json::json!({"kind": "shell", "name": format!("s{i}"), "cwd": sb.work()})).collect();
    let saved = serde_json::json!({"version": 1, "focus": 0, "agents": agents});
    std::fs::write(sb.up.root.join(format!("state/trix/workspace-{}.json", sb.session)), saved.to_string()).unwrap();
    // Each shell says when it came up.
    let shell = sb.up.root.join("bin/benchsh");
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &shell).unwrap();
    let mut open = sb.cmd(&[]);
    open.env("SHELL", shell);
    let (at, began) = (Instant::now(), mono());
    let t = Terminal::spawn(open, COLS, ROWS);
    let seen = t.shows(at, &["s1", "s2", "s3", "s4", "s5", READY]).expect("the agents on screen");
    sb.check();
    let up = || sb.notes("up.log");
    sb.until("all 20 shells up", || up().len() >= 20);
    for i in 1..=20 {
        sb.until("a shell's prompt", || sb.trix(&["read", &format!("s{i}"), "-n", "5"]).contains(READY));
    }
    let ready = at.elapsed();
    add(got, "restore: 20 shells on screen (ms)", ms(seen - at));
    add(got, "restore: the last of 20 shells up (ms)", up().iter().map(|(_, t)| (t - began) as f64 / 1e6).fold(0.0, f64::max));
    add(got, "restore: every prompt there to read (ms)", ms(ready));
    assert_eq!((sb.holders().len(), up().len()), (20, 20), "every agent is back, once");
}

/// The server is killed with 8 agents whose holders have all they keep: a new
/// one, to its first frame.
fn reattach(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    let w = sb.work();
    // About 5 MB each: more than a holder keeps.
    sb.agents(8, "fill 80000", |_| w.clone());
    let mut old = sb.server.take().unwrap();
    old.kill().unwrap();
    old.wait().unwrap();
    let at = Instant::now();
    add(got, "reattach: server answers (ms)", ms(sb.start()));
    // The last line of each, and one far back in what it printed.
    for i in 1..=8 {
        sb.until("an agent's last line", || sb.trix(&["read", &format!("a{i}"), "-n", "2"]).contains(END));
    }
    add(got, "reattach: 8 full holders, every last line back (ms)", ms(at.elapsed()));
    for i in 1..=8 {
        let all = sb.trix(&["read", &format!("a{i}"), "-n", "9000"]);
        assert!(all.contains("ok. 79998 passed") && all.contains("ok. 76002 passed"), "a{i} has its scrollback back");
    }
    assert_eq!(sb.holders().len(), 8, "every agent is back, once");
}

/// Time `n` keys from being typed to their echo on screen.
fn keys(t: &Terminal, n: usize, got: &mut Got, metric: &str) {
    // Letters trix's own screen never shows.
    let letters: Vec<char> = ('Ѐ'..='ӿ').filter(|c| c.is_alphabetic()).collect();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut missed = 0;
    for i in 0..n {
        // Uneven gaps, as typing has: never in step with any timer.
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        std::thread::sleep(Duration::from_micros(25_000 + seed % 45_000));
        let key = letters[i % letters.len()].to_string();
        let from = t.mark();
        let at = t.send(&key);
        match t.wait_for(from, Duration::from_secs(2), |b| find(b, key.as_bytes()).map(|i| i + key.len())) {
            Some(seen) => add(got, metric, ms(seen - at)),
            None => missed += 1,
        }
    }
    assert!(missed * 20 < n, "{missed} of {n} keys never showed");
    // Keys answered at once come in two kinds, those that wait for the next
    // frame and those that don't, and a median is only ever one of them.
    let name = metric.trim_end_matches(" (ms)");
    let all = got[metric].clone();
    add(got, &format!("{name}: mean of a round (ms)"), all.iter().sum::<f64>() / all.len() as f64);
    add(got, &format!("{name}: over 8 ms (%)"), 100.0 * all.iter().filter(|t| **t > 8.0).count() as f64 / all.len() as f64);
}

/// Typing into an agent that takes `delay` ms to answer, nothing else going on.
fn key(trix: &Path, got: &mut Got, delay: u64) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    let w = sb.work();
    sb.agents(1, &format!("echo {delay}"), |_| w.clone());
    let t = sb.attach();
    t.settle(Duration::from_millis(700));
    keys(&t, 250, got, &format!("key to screen, agent answers in {delay} ms (ms)"));
}

/// Typing into an agent while 7 others work, one of them printing 2 MB/s.
fn key_busy(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    let w = sb.work();
    sb.agents(6, "spin 100", |_| w.clone());
    sb.agents(1, "stream 2048", |_| w.clone());
    sb.agents(1, "echo", |_| w.clone());
    let t = sb.attach();
    // To the last one, the echo.
    t.send("\x1b8");
    std::thread::sleep(Duration::from_millis(700));
    keys(&t, 250, got, "key to screen, 7 others busy (ms)");
}

/// An agent in front prints 32 MB: how long until the last of it is on screen.
fn flood(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    let w = sb.work();
    sb.agents(1, "flood 32", |_| w.clone());
    let t = sb.attach();
    t.settle(Duration::from_millis(300));
    let (pid, holder) = (sb.server_pid(), sb.holders()[0]);
    let (was, held) = (used(pid), used(holder));
    let from = t.mark();
    let at = t.send("x");
    let end = t.wait(from, END).expect("the end of the flood");
    add(got, "flood: 32 MB of text (ms)", ms(end - at));
    if cfg!(target_os = "linux") {
        add(got, "flood: server CPU (ms)", (used(pid) - was).cpu);
        add(got, "flood: holder CPU (ms)", (used(holder) - held).cpu);
    }
}

/// A full-screen program in front draws 4000 frames as fast as they go.
fn tui(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    let w = sb.work();
    sb.agents(1, "tui 4000", |_| w.clone());
    let t = sb.attach();
    t.settle(Duration::from_millis(300));
    let pid = sb.server_pid();
    let was = used(pid);
    let from = t.mark();
    let at = t.send("x");
    let end = t.wait(from, END).expect("the last frame");
    add(got, "tui: 4000 full-screen updates (ms)", ms(end - at));
    if cfg!(target_os = "linux") {
        add(got, "tui: server CPU (ms)", (used(pid) - was).cpu);
    }
}

/// What the pane in front shows, inside its border. (Its top and bottom have
/// the title and how long the agent has been idle, which change by themselves.)
fn pane(rows: &[Vec<char>]) -> Vec<String> {
    let inside = rows.iter().filter(|r| r.get(SIDEBAR).is_some_and(|c| *c == '│'));
    inside.map(|r| r[SIDEBAR + 1..r.len() - EDGE].iter().collect::<String>().trim_end().to_string()).collect()
}

/// The column of its left border, and its right one's from the end.
const SIDEBAR: usize = 37;
const EDGE: usize = 2;

/// The numbers of `fill`'s lines that show: the `test result` ones.
fn numbers(pane: &[String]) -> Vec<usize> {
    pane.iter().filter_map(|l| l.split_once("ok. ")?.1.split_once(" passed")?.0.parse().ok()).collect()
}

/// 8 agents whose scrollback is full: searching it, scrolling it, resizing it.
fn scrollback(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    let w = sb.work();
    let first = sb.attach();
    sb.agents(8, "fill 12000", |_| w.clone());
    drop(first);
    let t = sb.attach();
    t.settle(DONE);
    let top = || numbers(&pane(&t.rows())).first().copied().expect("the scrollback on screen");
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(10));
        let (was, at) = (top(), t.send("\x1b[5;2~"));
        let done = t.shown(at, Duration::from_millis(30), |rows| {
            let pane = pane(rows);
            // Every line between the top and the bottom one is there.
            let n = numbers(&pane);
            let whole = n.windows(2).all(|w| w[1] > w[0] && w[1] - w[0] <= 4);
            (n.first().is_some_and(|n| *n < was) && whole).then(|| pane.join("\n"))
        });
        add(got, "scroll: a page back (ms)", ms(done.expect("a scrolled screen") - at));
    }
    for _ in 0..50 {
        t.send("\x1b[6;2~");
    }
    t.settle(DONE);
    for (cols, rows) in [(120, 40), (160, 45), (119, 40), (161, 45)] {
        let told = sb.notes("sizes.log").len();
        let probe = Probe::start(&sb);
        std::thread::sleep(Duration::from_millis(30));
        let began = mono();
        let at = t.resize(cols, rows);
        let done = t.shown(at, DONE, |screen| {
            let pane = pane(screen);
            // The border at the new width, all the way down, and the last
            // lines whole again, whatever rows they take now.
            let edge = screen.iter().filter(|r| r[r.len() - EDGE] == '│').count() == pane.len() && pane.len() + 4 >= rows as usize;
            let text: String = pane.iter().flat_map(|l| l.chars()).filter(|c| !c.is_whitespace()).collect();
            let last = [11990usize, 11994, 11996, 11998].iter().all(|i| text.contains(&format!("{i}testresult:ok.{i}passed;0failed;finishedin0.{:02}sintheusualplace", i % 100)));
            (edge && last && text.contains(END)).then(|| pane.join("\n"))
        });
        let done = done.unwrap_or_else(|| panic!("never right at {cols} columns:\n{}", joined(&t.rows())));
        add(got, "resize: 8 full scrollbacks (ms)", ms(done - at));
        std::thread::sleep(DONE);
        add(got, "resize: longest wait for the server (ms)", probe.longest(at));
        // Every agent has been told, the ones that don't show too.
        let sizes = sb.notes("sizes.log").split_off(told);
        let last = sizes.last().expect("the agents heard of it").0.clone();
        assert!(sizes.len() >= 8 && sizes.iter().filter(|(c, _)| *c == last).count() >= 8, "all 8 agents got the new size: {sizes:?}");
        add(got, "resize: the last of 8 agents told (ms)", sizes.iter().map(|(_, at)| (at - began) as f64 / 1e6).fold(0.0, f64::max));
    }
    // Letter by letter it searches at most every 150 ms: one paste, one search.
    let mut search = |metric: &str, paste: &str, count: &str, row: &str, rows: usize| {
        let probe = Probe::start(&sb);
        std::thread::sleep(Duration::from_millis(30));
        let at = t.send(&format!("\x1b[200~{paste}\x1b[201~"));
        let done = t.shown(at, DONE, |screen| {
            let box_ = search_box(screen)?;
            (box_.contains(count) && (rows == 0 || box_.matches(row).count() >= rows)).then_some(box_)
        });
        let done = done.unwrap_or_else(|| panic!("never found {paste}:\n{}", joined(&t.rows())));
        add(got, metric, ms(done - at));
        std::thread::sleep(DONE);
        add(got, "search: longest wait for the server (ms)", probe.longest(at));
    };
    for i in [8002, 10004] {
        t.send("\x1bf");
        t.settle(Duration::from_millis(300));
        let q = format!("ok. {i} passed");
        // Once in the query, and in the row of each agent.
        search("search: 8 full scrollbacks, found (ms)", &q, "8 lines · 8 agents", &q, 9);
        // No hits is what a search that hasn't run shows too: only after one
        // that had some does it say anything.
        search("search: 8 full scrollbacks, nothing found (ms)", " zzz", "no matches", "", 0);
        t.send("\x1b");
        t.settle(Duration::from_millis(300));
    }
    t.send("\x1bf");
    t.settle(Duration::from_millis(300));
    search("search: 8 full scrollbacks, too many (ms)", "passed; 0 failed", "1600+ lines · 8 agents", "passed; 0 failed", 10);
}

/// What the search box shows, if it's open.
fn search_box(rows: &[Vec<char>]) -> Option<String> {
    let at = |text: &str| rows.iter().position(|r| r.iter().collect::<String>().contains(text));
    let (top, end) = (at("Search every agent")?, at("esc close")?);
    let left = rows[top].iter().collect::<String>().split("Search every agent").next()?.chars().count();
    Some(from_column(rows.get(top..=end)?, left.saturating_sub(3)).join("\n"))
}

/// What 8 agents with a full scrollback take up.
fn memory(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    add(got, "memory: empty server (MB)", rss(sb.server_pid()));
    let w = sb.work();
    let t = sb.attach();
    sb.agents(8, "fill 80000", |_| w.clone());
    std::thread::sleep(Duration::from_millis(500));
    add(got, "memory: server, 8 full scrollbacks (MB)", rss(sb.server_pid()));
    let held: Vec<f64> = sb.holders().into_iter().map(rss).collect();
    add(got, "memory: one holder, full (MB)", held.iter().sum::<f64>() / held.len() as f64);
    drop(t);
}

/// Commands from a shell, with 8 agents running.
fn cli(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    let w = sb.work();
    sb.agents(7, "idle", |_| w.clone());
    sb.agents(1, "fill 12000", |_| w.clone());
    let time = |got: &mut Got, metric: &str, args: &[&str]| {
        for _ in 0..25 {
            let mut c = sb.cmd(args);
            c.stdout(Stdio::null());
            let at = Instant::now();
            assert!(c.status().unwrap().success(), "{args:?}");
            add(got, metric, ms(at.elapsed()));
        }
    };
    time(got, "cli: --version (ms)", &["--version"]);
    time(got, "cli: ls (ms)", &["ls"]);
    time(got, "cli: ls --json (ms)", &["ls", "--json"]);
    time(got, "cli: read -n 60 (ms)", &["read", "a8", "-n", "60"]);
    time(got, "cli: send (ms)", &["send", "a1", "hello", "--force"]);
    // What runs at every tool call of every agent.
    let pane = [("TRIX_SOCKET", sb.up.run.join(format!("trix/hooks-{}.sock", sb.session))), ("TRIX_AGENT_ID", "1".into())];
    for _ in 0..25 {
        let mut c = Command::new(&sb.up.trix);
        c.args(["hook", "claude"]).env_clear().envs(sb.up.env.iter().cloned()).envs(pane.iter().cloned()).stdin(Stdio::piped()).stdout(Stdio::null());
        let at = Instant::now();
        let mut child = c.spawn().unwrap();
        child.stdin.take().unwrap().write_all(br#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"ls"}}"#).unwrap();
        assert!(child.wait().unwrap().success());
        add(got, "cli: hook (ms)", ms(at.elapsed()));
    }
}

/// `n` agents, each in a worktree of its own: what 12 seconds of them cost, or
/// with nobody attached 40, which is two of the looks git gets then.
fn cpu(trix: &Path, got: &mut Got, n: usize, what: &str, attached: bool) {
    let window = Duration::from_secs(if attached { 12 } else { 40 });
    let mut sb = Sandbox::new(trix);
    let dirs = sb.worktrees(n);
    sb.start();
    sb.agents(n, what, |i| dirs[i - 1].clone());
    let t = attached.then(|| sb.attach());
    std::thread::sleep(Duration::from_secs(4));
    let (pid, holders) = (sb.server_pid(), sb.holders());
    let total = |pids: &[u32]| pids.iter().map(|&p| used(p).cpu).sum::<f64>();
    let (was, held, frames) = (used(pid), total(&holders), t.as_ref().map_or(0, Terminal::frames));
    std::thread::sleep(window);
    let u = used(pid) - was;
    let s = window.as_secs_f64();
    let what = if what == "idle" { "idle" } else { "working" };
    let who = format!("cpu: {n} {what}{}", if attached { "" } else { ", detached" });
    add(got, &format!("{who}: server (ms/s)"), u.cpu / s);
    add(got, &format!("{who}: its children (ms/s)"), u.children / s);
    add(got, &format!("{who}: holders (ms/s)"), (total(&holders) - held) / s);
    add(got, &format!("{who}: server wakeups (/s)"), u.wakeups / s);
    add(got, &format!("{who}: reads+writes, its children too (/s)"), u.calls / s);
    if let Some(t) = &t {
        add(got, &format!("{who}: frames (/s)"), (t.frames() - frames) as f64 / s);
    }
}

/// An agent in front that prints 200 KB/s, as a chatty build does.
fn cpu_stream(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    let w = sb.work();
    sb.agents(1, "stream 200", |_| w.clone());
    let t = sb.attach();
    std::thread::sleep(Duration::from_secs(2));
    let (pid, holder) = (sb.server_pid(), sb.holders()[0]);
    let (was, held, frames) = (used(pid), used(holder), t.frames());
    std::thread::sleep(Duration::from_secs(8));
    let u = used(pid) - was;
    add(got, "cpu: 200 KB/s in front: server (ms/s)", u.cpu / 8.0);
    add(got, "cpu: 200 KB/s in front: holder (ms/s)", (used(holder) - held).cpu / 8.0);
    add(got, "cpu: 200 KB/s in front: server wakeups (/s)", u.wakeups / 8.0);
    add(got, "cpu: 200 KB/s in front: frames (/s)", (t.frames() - frames) as f64 / 8.0);
}

/// How many `git`s 8 idle agents in worktrees of their own take in 15 seconds.
fn git_runs(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.count_git();
    let dirs = sb.worktrees(8);
    sb.start();
    sb.agents(8, "idle", |i| dirs[i - 1].clone());
    let t = sb.attach();
    std::thread::sleep(Duration::from_secs(4));
    let was = sb.git_runs();
    std::thread::sleep(Duration::from_secs(15));
    add(got, "git runs: 8 idle agents, 15 s", (sb.git_runs() - was) as f64);
    drop(t);
}

// ───────────────────────────── running and reporting ─────────────────────────────

/// A benchmark that calls noise a win is worse than none, and so is one that
/// calls a loss noise: every run checks that what decides it still can.
fn check_the_statistics() {
    use Word::*;
    let a = [10.0, 10.4, 9.7, 10.1, 9.9, 10.3];
    let b = [10.2, 9.8, 10.1, 10.0, 10.5, 9.9];
    let word = |a: &[f64], b: &[f64]| compare(a, b, false).word;
    assert_eq!(word(&a, &b), Noise, "the same thing twice");
    assert_eq!(word(&a, &a.map(|x| x * 1.005)), Noise, "half a percent");
    assert_eq!(word(&a[..2], &[5.0, 5.0]), Few);
    assert_eq!((word(&a, &[5.0; 6]), word(&[5.0; 6], &a)), (Better, Worse), "half the time");
    assert_eq!(word(&[0.0; 6], &[0.0; 6]), Noise, "nothing against nothing");
    assert_eq!(compare(&[0.0; 6], &[30.0; 6], true).word, Worse, "a share from nothing");
    assert_eq!(compare(&[30.0; 6], &[30.5, 29.0, 31.0, 30.0, 29.5, 30.2], true).word, Noise, "a share that wobbles");
    assert_eq!((median(&[3.0, 1.0, 2.0]), median(&[4.0, 1.0, 3.0, 2.0])), (2.0, 2.5));
    assert_eq!((quantile(&[1.0, 2.0, 3.0, 4.0], 0.99), quantile(&[1.0, 2.0, 3.0, 4.0], 0.5)), (4.0, 2.0));
    // A battery that fills is nothing, one that's low or takes over is.
    let on = |source: &str, percent| Power { source: source.into(), percent, speed: "governor x".into() };
    let wrong = |seen: &[Power], end: Power| Power::warnings(&on("mains", Some(50)), seen, &end).len();
    assert_eq!(wrong(&[on("mains", Some(55))], on("mains", Some(60))), 0);
    assert_eq!(wrong(&[on("battery", Some(50))], on("mains", Some(50))), 1, "taken over, and back by the end");
    assert_eq!(wrong(&[], Power { speed: "governor y".into(), ..on("mains", Some(50)) }), 1);
    assert_eq!(wrong(&[on("mains", Some(19))], on("mains", Some(25))), 1);
    assert_eq!(wrong(&[], on("mains", None)), 0, "no battery");
    // Rounds of 250 samples: one in 33 of them 30 ms late moves no median.
    let round = |seed: usize, late: bool| -> Vec<f64> { (0..250).map(|i| 9.0 + ((i * 7 + seed) % 11) as f64 * 0.05 + if late && i % 33 == 5 { 30.0 } else { 0.0 }).collect() };
    let rounds = |late: bool| -> Vec<Vec<f64>> { (0..8).map(|r| round(r, late)).collect() };
    assert_eq!(judge("x (ms)", &rounds(false), &rounds(false)).1, "noise");
    assert!(judge("x (ms)", &rounds(false), &rounds(true)).1.starts_with("WORSE"), "a tail that got longer");
    // Better in the middle, worse at the end: no win.
    let faster: Vec<Vec<f64>> = rounds(true).into_iter().map(|r| r.into_iter().map(|x| x * 0.5).collect()).collect();
    assert!(judge("x (ms)", &rounds(false), &faster).1.starts_with("WORSE"), "half the median, a longer tail");
    // Two kinds of sample: which one is the median is chance.
    let two = |odd: usize| -> Vec<Vec<f64>> { (0..8).map(|r| (0..250).map(|i| if i % 2 == 0 || (i + r) % odd == 0 { 1.0 } else { 8.5 } + if r % 2 == 0 { 0.0 } else { 7.5 }).collect()).collect() };
    assert!(judge("x (ms)", &two(7), &two(9)).1.contains("unsteady"), "{:?}", judge("x (ms)", &two(7), &two(9)));
}

fn run(opts: &Opts) -> i32 {
    if opts.list {
        for s in SCENARIOS {
            println!("{}", s.name);
        }
        finish(0);
    }
    for o in &opts.only {
        if !SCENARIOS.iter().any(|s| s.name == o) {
            eprintln!("no scenario '{o}' (--list)");
            finish(2);
        }
    }
    std::panic::set_hook(Box::new(|p| {
        eprintln!("{p}");
        finish(1);
    }));
    let power = Power::now();
    println!("machine: {}", machine());
    println!("power at the start: {power}");
    let mut sums: Vec<u64> = Vec::new();
    for (label, path) in &opts.bins {
        let bytes = std::fs::read(path).unwrap();
        // FNV-1a: to see which build it was, and that it wasn't another's.
        let sum = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3));
        println!("{label}: {} bytes, {sum:016x}{}", bytes.len(), if sums.contains(&sum) { ", the SAME binary as one before: every verdict on it is chance" } else { "" });
        sums.push(sum);
    }
    let (mut verdicts, mut seen) = (Vec::new(), Vec::new());
    let mut all: BTreeMap<&str, Vec<Vec<Got>>> = BTreeMap::new();
    for s in SCENARIOS.iter().filter(|s| opts.only.is_empty() || opts.only.iter().any(|o| o == s.name)) {
        if s.linux && !cfg!(target_os = "linux") {
            println!("{}: needs /proc, skipped", s.name);
            continue;
        }
        let rounds = opts.rounds.unwrap_or(s.rounds);
        let per = all.entry(s.name).or_insert_with(|| vec![Vec::new(); opts.bins.len()]);
        eprint!("{}", s.name);
        for r in 0..rounds {
            for k in 0..opts.bins.len() {
                let b = (k + r) % opts.bins.len();
                let mut got = Got::new();
                (s.run)(&opts.bins[b].1, &mut got);
                per[b].push(got);
            }
            eprint!(".");
            seen.push(Power::now());
        }
        eprintln!(" load {}", load_average());
        verdicts.extend(report(opts, per));
    }
    if !verdicts.is_empty() {
        println!("not noise, if a second run says the same:");
        verdicts.iter().for_each(|v| println!("- {v}"));
    }
    let end = Power::now();
    println!("power at the end: {end}");
    let warnings = Power::warnings(&power, &seen, &end);
    for w in &warnings {
        println!("WARNING: {w}");
    }
    if let Some(path) = &opts.json {
        let bins: Vec<&String> = opts.bins.iter().map(|(l, _)| l).collect();
        let json = serde_json::json!({"machine": machine(), "power": {"start": power.to_string(), "end": end.to_string(), "warnings": warnings}, "bins": bins, "rounds": all});
        std::fs::write(path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    }
    finish(0)
}

/// What the machine runs on, and how fast it's set to go: numbers from two
/// settings of it can't be compared.
#[derive(Clone, PartialEq)]
struct Power {
    /// Of the kernel's: "mains" or "battery".
    source: String,
    percent: Option<u32>,
    /// The governor, its preference, and the platform's profile.
    speed: String,
}

/// A battery this low may slow the machine down by itself.
const LOW: u32 = 20;

impl Power {
    fn now() -> Power {
        let read = |p: &Path| std::fs::read_to_string(p).ok().map(|s| s.trim().to_string());
        let (mut mains, mut percent, mut charging) = (None, None, None);
        for s in std::fs::read_dir("/sys/class/power_supply").into_iter().flatten().flatten().map(|e| e.path()) {
            // A mouse has a battery too, and a port says it has power.
            if read(&s.join("scope")).is_some_and(|s| s == "Device") {
                continue;
            }
            match read(&s.join("type")).as_deref() {
                Some("Mains") => mains = Some(mains == Some(true) || read(&s.join("online")).is_some_and(|o| o == "1")),
                Some("Battery") => {
                    percent = read(&s.join("capacity")).and_then(|c| c.parse().ok()).or(percent);
                    charging = read(&s.join("status")).map(|s| s != "Discharging").or(charging);
                }
                _ => {}
            }
        }
        let source = match mains.or(charging) {
            Some(true) => "mains",
            Some(false) => "battery",
            None => "power unknown",
        };
        let cpu = Path::new("/sys/devices/system/cpu/cpu0/cpufreq");
        let speed = [cpu.join("scaling_governor"), cpu.join("energy_performance_preference"), "/sys/firmware/acpi/platform_profile".into()];
        let speed: Vec<String> = speed.iter().zip(["governor", "preference", "profile"]).filter_map(|(p, n)| Some(format!("{n} {}", read(p)?))).collect();
        Power { source: source.into(), percent, speed: if speed.is_empty() { "speed settings unknown".into() } else { speed.join(", ") } }
    }

    /// The same setting: a battery fills and empties meanwhile.
    fn like(&self, o: &Power) -> bool {
        (&self.source, &self.speed) == (&o.source, &o.speed)
    }

    /// What's wrong with the numbers of a run from `start` to `end`, between
    /// which it was also seen as `seen`.
    fn warnings(start: &Power, seen: &[Power], end: &Power) -> Vec<String> {
        let mut w = Vec::new();
        for p in seen.iter().chain([end]).filter(|p| !p.like(start)).take(1) {
            w.push(format!("the power changed during the run, from {start} to {p}: its numbers are not all of one kind"));
        }
        if let Some(low) = seen.iter().chain([start, end]).filter_map(|p| p.percent).min().filter(|p| *p < LOW) {
            w.push(format!("the battery was down to {low}%: under {LOW}% the machine may slow itself down"));
        }
        w
    }
}

impl std::fmt::Display for Power {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.source)?;
        if let Some(p) = self.percent {
            write!(f, ", battery {p}%")?;
        }
        write!(f, ", {}", self.speed)
    }
}

fn load_average() -> String {
    std::fs::read_to_string("/proc/loadavg").unwrap_or_default().split(' ').next().unwrap_or("?").into()
}

fn machine() -> String {
    let cpu = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let model = cpu.lines().find_map(|l| l.strip_prefix("model name")?.split_once(':').map(|x| x.1.trim().to_string()));
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    unsafe { libc::uname(&mut u) };
    let s = |c: &[libc::c_char]| CString::new(c.iter().take_while(|&&b| b != 0).map(|&b| b as u8).collect::<Vec<_>>()).unwrap().into_string().unwrap_or_default();
    format!("{}, {} threads, {} {}, load {}", model.unwrap_or_else(|| s(&u.machine)), std::thread::available_parallelism().map_or(0, |n| n.get()), s(&u.sysname), s(&u.release), load_average())
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    sorted[((sorted.len() as f64 * q).ceil() as usize).clamp(1, sorted.len()) - 1]
}

fn median(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    if v.len().is_multiple_of(2) && !v.is_empty() { (v[v.len() / 2 - 1] + v[v.len() / 2]) / 2.0 } else { quantile(&v, 0.5) }
}

/// `new / old` (for a share, `new - old`), as medians of rounds (for a share,
/// means), and its 95% interval: resampled whole rounds, since samples within
/// one aren't independent.
fn interval(old: &[f64], new: &[f64], share: bool) -> (f64, (f64, f64)) {
    let mid = |v: &[f64]| if share { v.iter().sum::<f64>() / v.len() as f64 } else { median(v) };
    let by = |old: f64, new: f64| if share { new - old } else { new / old };
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut pick = |v: &[f64]| {
        let drawn: Vec<f64> = v
            .iter()
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                v[(seed % v.len() as u64) as usize]
            })
            .collect();
        mid(&drawn)
    };
    let mut drawn: Vec<f64> = (0..2000).map(|_| by(pick(old), pick(new))).collect();
    drawn.sort_by(f64::total_cmp);
    (by(mid(old), mid(new)), (quantile(&drawn, 0.025), quantile(&drawn, 0.975)))
}

/// Fewer rounds than this can't show their own spread, so they decide nothing.
const ENOUGH: usize = 5;
/// Two runs of one binary differ by this much for no reason: 2%, and 2
/// points of a share.
const SAME: f64 = 0.02;
/// A round has a p99 of its own from so many samples.
const TAIL: usize = 100;
/// When one round's median is this many times another's, there are two kinds
/// of sample in them and a median says nothing.
const UNSTEADY: f64 = 3.0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Word {
    Few,
    Noise,
    Better,
    Worse,
}

#[derive(Debug)]
struct Compared {
    text: String,
    word: Word,
}

/// How `new` compares with `old`, a number a round: as a ratio, or for a share
/// of something, which can be nothing at all, as a difference.
fn compare(old: &[f64], new: &[f64], share: bool) -> Compared {
    let (by, (lo, hi)) = interval(old, new, share);
    let none = if share { 0.0 } else { 1.0 };
    let same = if share { 100.0 * SAME } else { SAME };
    let word = if old.len().min(new.len()) < ENOUGH {
        Word::Few
    } else if !(lo.is_finite() && hi.is_finite()) {
        // From nothing: a ratio with it is none.
        if median(new) > median(old) { Word::Worse } else { Word::Noise }
    } else if (lo <= none && hi >= none) || (by - none).abs() < same {
        Word::Noise
    } else if by < none {
        Word::Better
    } else {
        Word::Worse
    };
    let text = if share { format!("{by:+.1} [{lo:+.1}, {hi:+.1}]") } else { format!("×{by:.3} [{lo:.3}, {hi:.3}]") };
    Compared { text, word }
}

/// What `new` is against `old`, both as rounds of samples: the numbers, and
/// the verdict in words. Every metric here is one to have less of.
fn judge(metric: &str, old: &[Vec<f64>], new: &[Vec<f64>]) -> (String, String) {
    let share = metric.ends_with("(%)");
    let medians = |v: &[Vec<f64>]| -> Vec<f64> { v.iter().map(|r| median(r)).collect() };
    let mid = compare(&medians(old), &medians(new), share);
    let unsteady = [old, new].iter().any(|v| {
        let m = medians(v);
        let (lo, hi) = (m.iter().copied().fold(f64::INFINITY, f64::min), m.iter().copied().fold(0.0, f64::max));
        v.iter().all(|r| r.len() >= TAIL) && hi > lo * UNSTEADY
    });
    let p99 = |v: &[Vec<f64>]| -> Vec<f64> {
        let of = |r: &Vec<f64>| {
            let mut r = r.clone();
            r.sort_by(f64::total_cmp);
            quantile(&r, 0.99)
        };
        v.iter().map(of).collect()
    };
    let tail = old.iter().chain(new).all(|r| r.len() >= TAIL).then(|| compare(&p99(old), &p99(new), false));
    let numbers = match &tail {
        Some(t) => format!("{} · p99 {}", mid.text, t.text),
        None => mid.text.clone(),
    };
    let mid = if unsteady { None } else { Some(mid.word) };
    let word = match (mid, tail.map(|t| t.word)) {
        (_, Some(Word::Worse)) => "WORSE (p99)",
        (Some(Word::Worse), _) => "WORSE",
        (Some(Word::Few), _) => "too few rounds",
        (Some(Word::Better), _) => "better",
        (_, Some(Word::Better)) => "better (p99)",
        (None, _) => "unsteady median: no verdict on it",
        _ => "noise",
    };
    // Fewer frames may be fewer drawn, or fewer seen: neither good nor bad.
    let word = if metric.contains("frames") && word != "noise" && word != "too few rounds" { "differs" } else { word };
    (numbers, word.into())
}

fn report(opts: &Opts, per: &[Vec<Got>]) -> Vec<String> {
    let mut verdicts = Vec::new();
    println!("\n| metric | | median | p99 | spread of rounds | n | against {} | |\n|---|---|--:|--:|--:|--:|---|---|", opts.bins[0].0);
    let metrics: std::collections::BTreeSet<&String> = per.iter().flatten().flat_map(|g| g.keys()).collect();
    for m in metrics {
        let rounds = |b: usize| -> Vec<Vec<f64>> { per[b].iter().filter_map(|g| g.get(m)).cloned().collect() };
        for (b, (label, _)) in opts.bins.iter().enumerate() {
            let mut pooled: Vec<f64> = rounds(b).concat();
            pooled.sort_by(f64::total_cmp);
            let mut by_round: Vec<f64> = rounds(b).iter().map(|r| median(r)).collect();
            by_round.sort_by(f64::total_cmp);
            let (numbers, word) = if b == 0 { Default::default() } else { judge(m, &rounds(0), &rounds(b)) };
            if b > 0 && word != "noise" && !word.starts_with("unsteady") {
                verdicts.push(format!("{label}: {m}: {word}, {numbers}"));
            }
            println!(
                "| {} | {label} | {:.3} | {:.3} | {:.3}–{:.3} | {} | {numbers} | {word} |",
                if b == 0 { m } else { "" },
                median(&pooled),
                quantile(&pooled, 0.99),
                quantile(&by_round, 0.0),
                quantile(&by_round, 1.0),
                pooled.len()
            );
        }
    }
    println!();
    verdicts
}
