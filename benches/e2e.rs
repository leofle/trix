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

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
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
        // `n` lines of scrollback.
        "fill" => {
            say(&text(n));
            say(END);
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
        ];
        let env: Vec<_> = env.map(|(k, v)| (k.to_string(), v)).into();
        let up = Up { trix: trix.to_path_buf(), env, root, run };
        UP.lock().unwrap().push(up.clone());
        Sandbox { up, session, server: None, agents: 0 }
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
        let t = Terminal::spawn(self.cmd(&["attach"]), 160, 45);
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

struct Terminal {
    master: File,
    child: Child,
    seen: Arc<(Mutex<Seen>, Condvar)>,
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
        Terminal { master, child, seen }
    }

    fn send(&self, s: &str) -> Instant {
        let at = Instant::now();
        (&self.master).write_all(s.as_bytes()).unwrap();
        at
    }

    fn resize(&self, cols: u16, rows: u16) -> Instant {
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

    /// When anything came, after byte `from`.
    fn wait_any(&self, from: usize) -> Option<Instant> {
        self.wait_for(from, Duration::from_secs(5), |b| (!b.is_empty()).then_some(1))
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

// ───────────────────────────── the scenarios ─────────────────────────────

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
    Scenario { name: "git-runs", rounds: 2, linux: true, run: git_runs },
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
    let t = Terminal::spawn(sb.cmd(&["shell"]), 160, 45);
    // The agent's card: the window's title, which comes first, has no name in it.
    let first = t.wait(0, "shell").expect("a first frame");
    let prompt = t.wait(0, READY).expect("the shell's prompt");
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
        let t = Terminal::spawn(sb.cmd(&["attach"]), 160, 45);
        let first = t.wait(0, "a1").expect("a frame");
        add(got, "attach: first frame, 8 agents (ms)", ms(first - at));
    }
}

/// 20 saved shells, to all of them back.
fn restore(trix: &Path, got: &mut Got) {
    let sb = Sandbox::new(trix);
    let agents: Vec<_> = (1..=20).map(|i| serde_json::json!({"kind": "shell", "name": format!("s{i}"), "cwd": sb.work()})).collect();
    let saved = serde_json::json!({"version": 1, "focus": 0, "agents": agents});
    std::fs::write(sb.up.root.join(format!("state/trix/workspace-{}.json", sb.session)), saved.to_string()).unwrap();
    let at = Instant::now();
    let t = Terminal::spawn(sb.cmd(&[]), 160, 45);
    let all = t.wait(0, "s7").expect("the agents on screen");
    sb.check();
    add(got, "restore: 20 shells on screen (ms)", ms(all - at));
    assert_eq!(sb.holders().len(), 20, "every agent is back");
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
    sb.start();
    sb.trix(&["ls"]);
    add(got, "reattach: 8 full holders (ms)", ms(at.elapsed()));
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

/// 8 agents whose scrollback is full: searching it, scrolling it, resizing it.
fn scrollback(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.start();
    let w = sb.work();
    let first = sb.attach();
    sb.agents(8, "fill 12000", |_| w.clone());
    drop(first);
    let t = sb.attach();
    t.settle(Duration::from_millis(500));
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(30));
        let from = t.mark();
        let at = t.send("\x1b[5;2~");
        add(got, "scroll: a page back (ms)", ms(t.wait_any(from).expect("a scrolled screen") - at));
    }
    t.send("\x1b[6;2~");
    t.settle(Duration::from_millis(300));
    for (cols, rows) in [(120, 40), (160, 45), (119, 40), (161, 45)] {
        let from = t.mark();
        let at = t.resize(cols, rows);
        // A clear comes first; the screen drawn again is thousands of bytes.
        let drawn = t.wait_for(from, LONG, |b| (b.len() > 2500).then_some(2500)).expect("a resized screen");
        add(got, "resize: 8 full scrollbacks (ms)", ms(drawn - at));
        t.settle(Duration::from_millis(400));
    }
    // Letter by letter it searches at most every 150 ms: one paste, one search.
    for q in ["zzz not there", "passed; 0 failed", "11997"] {
        t.send("\x1bf");
        t.settle(Duration::from_millis(300));
        let from = t.mark();
        let at = t.send(&format!("\x1b[200~{q}\x1b[201~"));
        add(got, "search: 8 full scrollbacks (ms)", ms(t.wait_any(from).expect("what it found") - at));
        t.send("\x1b");
        t.settle(Duration::from_millis(300));
    }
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

/// `n` agents, each in a worktree of its own: what 12 seconds of them cost.
fn cpu(trix: &Path, got: &mut Got, n: usize, what: &str, attached: bool) {
    const WINDOW: Duration = Duration::from_secs(12);
    let mut sb = Sandbox::new(trix);
    let dirs = sb.worktrees(n);
    sb.start();
    sb.agents(n, what, |i| dirs[i - 1].clone());
    let t = attached.then(|| sb.attach());
    std::thread::sleep(Duration::from_secs(4));
    let (pid, holders) = (sb.server_pid(), sb.holders());
    let total = |pids: &[u32]| pids.iter().map(|&p| used(p).cpu).sum::<f64>();
    let (was, held, frames) = (used(pid), total(&holders), t.as_ref().map_or(0, Terminal::frames));
    std::thread::sleep(WINDOW);
    let u = used(pid) - was;
    let s = WINDOW.as_secs_f64();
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

/// How many `git`s 8 idle agents in worktrees of their own take in 30 seconds.
fn git_runs(trix: &Path, got: &mut Got) {
    let mut sb = Sandbox::new(trix);
    sb.count_git();
    let dirs = sb.worktrees(8);
    sb.start();
    sb.agents(8, "idle", |i| dirs[i - 1].clone());
    let t = sb.attach();
    std::thread::sleep(Duration::from_secs(4));
    let was = sb.git_runs();
    std::thread::sleep(Duration::from_secs(30));
    add(got, "git runs: 8 idle agents, 30 s", (sb.git_runs() - was) as f64);
    drop(t);
}

// ───────────────────────────── running and reporting ─────────────────────────────

/// A benchmark that calls noise a win is worse than none: every run checks
/// that what decides it still tells them apart.
fn check_the_statistics() {
    let a = [10.0, 10.4, 9.7, 10.1, 9.9, 10.3];
    let b = [10.2, 9.8, 10.1, 10.0, 10.5, 9.9];
    assert!(against(&a, &b).ends_with("noise"), "the same thing twice: {}", against(&a, &b));
    assert!(against(&a, &a.map(|x| x * 1.005)).ends_with("noise"), "half a percent");
    assert!(against(&a[..2], &[5.0, 5.0]).ends_with("too few rounds"));
    assert!(against(&a, &[0.0; 6].map(|x| x + 5.0)).ends_with(']'), "half the time");
    assert!(against(&[0.0; 6], &[0.0; 6]).ends_with("noise"), "nothing against nothing");
    assert_eq!((median(&[3.0, 1.0, 2.0]), median(&[4.0, 1.0, 3.0, 2.0])), (2.0, 2.5));
    assert_eq!((quantile(&[1.0, 2.0, 3.0, 4.0], 0.99), quantile(&[1.0, 2.0, 3.0, 4.0], 0.5)), (4.0, 2.0));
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
    println!("machine: {}", machine());
    for (label, path) in &opts.bins {
        println!("{label}: {} bytes", std::fs::metadata(path).map_or(0, |m| m.size()));
    }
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
        }
        eprintln!(" load {}", load_average());
        report(opts, per);
    }
    if let Some(path) = &opts.json {
        let bins: Vec<&String> = opts.bins.iter().map(|(l, _)| l).collect();
        let json = serde_json::json!({"machine": machine(), "bins": bins, "rounds": all});
        std::fs::write(path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    }
    finish(0)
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

/// The 95% interval of `new / old`, as medians of rounds: resampled whole
/// rounds, since samples within one aren't independent.
fn interval(old: &[f64], new: &[f64]) -> (f64, f64) {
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
        median(&drawn)
    };
    let mut ratios: Vec<f64> = (0..2000).map(|_| pick(new) / pick(old)).collect();
    ratios.sort_by(f64::total_cmp);
    (quantile(&ratios, 0.025), quantile(&ratios, 0.975))
}

/// Fewer rounds than this can't show their own spread, so they decide nothing.
const ENOUGH: usize = 5;
/// Two runs of one binary differ by this much for no reason.
const SAME: f64 = 0.02;

/// How `new` compares with `old`, by round.
fn against(old: &[f64], new: &[f64]) -> String {
    let (ratio, (lo, hi)) = (median(new) / median(old), interval(old, new));
    let word = if old.len().min(new.len()) < ENOUGH {
        " too few rounds"
    } else if !(lo.is_finite() && hi.is_finite()) || (lo <= 1.0 && hi >= 1.0) || (ratio - 1.0).abs() < SAME {
        " noise"
    } else {
        ""
    };
    format!("×{ratio:.3} [{lo:.3}, {hi:.3}]{word}")
}

fn report(opts: &Opts, per: &[Vec<Got>]) {
    println!("\n| metric | | median | p99 | spread of rounds | n | against {} |\n|---|---|--:|--:|--:|--:|---|", opts.bins[0].0);
    let metrics: std::collections::BTreeSet<&String> = per.iter().flatten().flat_map(|g| g.keys()).collect();
    for m in metrics {
        let rounds = |b: usize| -> Vec<f64> { per[b].iter().filter_map(|g| g.get(m)).map(|v| median(v)).collect() };
        for (b, (label, _)) in opts.bins.iter().enumerate() {
            let mut pooled: Vec<f64> = per[b].iter().filter_map(|g| g.get(m)).flatten().copied().collect();
            pooled.sort_by(f64::total_cmp);
            let mut by_round = rounds(b);
            by_round.sort_by(f64::total_cmp);
            let against = if b == 0 {
                String::new()
            } else {
                against(&rounds(0), &rounds(b))
            };
            println!(
                "| {} | {label} | {:.3} | {:.3} | {:.3}–{:.3} | {} | {against} |",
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
}
