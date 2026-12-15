//! What differs between Linux and macOS, in one place: process liveness and
//! working folders, the terminal's foreground job, and the desktop
//! (notifications, sound, clipboard). Everything else in trix is plain Unix.

use std::ffi::OsString;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

/// Is there a process with this pid? (Ours or not: `EPERM` still means it
/// exists.)
pub fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    if pid <= 0 {
        return false;
    }
    let ok = unsafe { libc::kill(pid, 0) } == 0;
    ok || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The process on the other end of a Unix socket, from the kernel: what it
/// says about itself can't be trusted.
#[cfg(target_os = "macos")]
pub fn peer_pid(s: &std::os::unix::net::UnixStream) -> Option<u32> {
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let r = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_LOCAL, libc::LOCAL_PEERPID, (&raw mut pid).cast(), &mut len) };
    (r == 0 && pid > 0).then_some(pid as u32)
}

#[cfg(target_os = "linux")]
pub fn peer_pid(s: &std::os::unix::net::UnixStream) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    (r == 0 && cred.pid > 0).then_some(cred.pid as u32)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn peer_pid(_s: &std::os::unix::net::UnixStream) -> Option<u32> {
    None
}

/// Is `pid` inside a sandbox this process isn't in? Commands an agent runs
/// in its sandbox (Codex's, say) can reach the control socket, and must not
/// use trix to do what the sandbox stops them doing. A sandbox survives fork,
/// exec and being orphaned, so a command can't slip out of this by
/// double-forking. When it can't tell (the process is gone, say) on macOS or
/// Linux, the answer is yes.
#[cfg(target_os = "macos")]
pub fn sandboxed(pid: Option<u32>) -> bool {
    unsafe extern "C" {
        // libsystem_sandbox: with no operation, non-zero when `pid` is
        // sandboxed (and when there's no such process).
        fn sandbox_check(pid: libc::pid_t, operation: *const libc::c_char, kind: libc::c_int, ...) -> libc::c_int;
    }
    let check = |pid: u32| unsafe { sandbox_check(pid as libc::pid_t, std::ptr::null(), 0) } != 0;
    static SELF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // A workspace started inside a sandbox can't tell its own from a pane's.
    if *SELF.get_or_init(|| check(std::process::id())) {
        return false;
    }
    pid.is_none_or(check)
}

/// Linux sandboxes (Landlock, seccomp, bubblewrap) leave marks a process
/// can't take off: no_new_privs, seccomp filters, its own user namespace.
#[cfg(target_os = "linux")]
pub fn sandboxed(pid: Option<u32>) -> bool {
    let Some(pid) = pid else { return true };
    let me = Confinement::of("self");
    match Confinement::of(&pid.to_string()) {
        Some(them) => me.is_some_and(|me| them.tighter_than(&me)),
        None => me.is_some(),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn sandboxed(_pid: Option<u32>) -> bool {
    false
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq)]
struct Confinement {
    no_new_privs: bool,
    seccomp_filters: u32,
    user_ns: Option<PathBuf>,
}

#[cfg(any(target_os = "linux", test))]
impl Confinement {
    #[cfg(target_os = "linux")]
    fn of(pid: &str) -> Option<Confinement> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let user_ns = std::fs::read_link(format!("/proc/{pid}/ns/user")).ok();
        Some(Confinement::parse(&status, user_ns))
    }

    fn parse(status: &str, user_ns: Option<PathBuf>) -> Confinement {
        let field = |name: &str| status.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':')).map(str::trim);
        // Kernels before 5.9 have no count, only the mode (2: filtered).
        let seccomp_filters = field("Seccomp_filters").and_then(|v| v.parse().ok()).unwrap_or(u32::from(field("Seccomp") == Some("2")));
        Confinement { no_new_privs: field("NoNewPrivs") == Some("1"), seccomp_filters, user_ns }
    }

    fn tighter_than(&self, me: &Confinement) -> bool {
        // A namespace we can't read is one we aren't in.
        let other_ns = me.user_ns.is_some() && self.user_ns != me.user_ns;
        (self.no_new_privs && !me.no_new_privs) || self.seccomp_filters > me.seccomp_filters || other_ns
    }
}

/// Open files the server asks for at most. macOS refuses more than 10240
/// (`OPEN_MAX`) however high the hard limit is, and that is about 2000 agents.
const FD_WANTED: libc::rlim_t = 10240;

/// The soft open-file limit to ask for: `FD_WANTED`, kept within the hard
/// limit, and never lower than what is set now.
fn fd_target(soft: libc::rlim_t, hard: libc::rlim_t) -> libc::rlim_t {
    FD_WANTED.min(hard).max(soft)
}

/// Raise the soft limit on open files. Each agent needs about five (the
/// terminal, its pipes, a socket and the log), and a shell inherits the
/// usual macOS default of 256, which runs out at around 50 agents. Returns
/// the limit now in force, or `None` if it can't be read.
pub fn raise_fd_limit() -> Option<libc::rlim_t> {
    let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        return None;
    }
    let want = fd_target(lim.rlim_cur, lim.rlim_max);
    if want > lim.rlim_cur {
        let raised = libc::rlimit { rlim_cur: want, rlim_max: lim.rlim_max };
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
            return Some(want);
        }
    }
    Some(lim.rlim_cur)
}

/// The process group in the foreground of the terminal behind `pty` (the
/// master side), or `None` if it can't be told.
pub fn foreground_group(pty: &impl AsRawFd) -> Option<i32> {
    let g = unsafe { libc::tcgetpgrp(pty.as_raw_fd()) };
    (g > 0).then_some(g)
}

/// The foreground process group of `pid`'s controlling terminal, asked
/// through the process rather than the terminal: for a PTY a holder has.
#[cfg(target_os = "linux")]
pub fn foreground_group_of(pid: u32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `pid (comm) state ppid pgrp session tty_nr tpgid …`
    let g: i32 = stat.rsplit_once(')')?.1.split_whitespace().nth(5)?.parse().ok()?;
    (g > 0).then_some(g)
}

#[cfg(target_os = "macos")]
pub fn foreground_group_of(pid: u32) -> Option<i32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    let g = info.e_tpgid as i32;
    (n == size && g > 0).then_some(g)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn foreground_group_of(_pid: u32) -> Option<i32> {
    None
}

/// A process's current working folder.
#[cfg(target_os = "linux")]
pub fn cwd_of(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "macos")]
pub fn cwd_of(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let n = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut info).cast(), size) };
    if n != size {
        return None;
    }
    let path: Vec<u8> = info.pvi_cdir.vip_path.as_flattened().iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    (!path.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_vec(path)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn cwd_of(_pid: u32) -> Option<PathBuf> {
    None
}

/// The session a process is in: its leader's pid. `None` if it isn't
/// running.
pub fn session_of(pid: u32) -> Option<u32> {
    let sid = unsafe { libc::getsid(pid as libc::pid_t) };
    (sid > 0).then_some(sid as u32)
}

/// A process's parent. `None` if it isn't running, or there's no way to
/// ask here.
#[cfg(target_os = "linux")]
pub fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // `pid (comm) state ppid …`, and the name may hold anything, ")" too.
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(target_os = "macos")]
pub fn parent_of(pid: u32) -> Option<u32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (n == size).then_some(info.pbi_ppid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn parent_of(_pid: u32) -> Option<u32> {
    None
}

/// A process's arguments, its program's name first. `None` if it isn't
/// running, isn't ours to read, or there's no way to ask here.
#[cfg(target_os = "linux")]
pub fn args_of(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args: Vec<String> = raw.split(|&b| b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    (!args.is_empty()).then_some(args)
}

/// The environment a process started with (what its parent gave it, not
/// what it set for itself since). `None` if it isn't running, isn't ours to
/// read, or there's no way to ask here.
#[cfg(target_os = "linux")]
pub fn env_of(pid: u32) -> Option<Vec<(OsString, OsString)>> {
    let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(raw.split(|&b| b == 0).filter_map(env_pair).collect())
}

/// `KERN_PROCARGS2`: the argument count, the executable's path, padding,
/// then the arguments, each ending in a NUL.
#[cfg(target_os = "macos")]
pub fn args_of(pid: u32) -> Option<Vec<String>> {
    procargs(&procargs2(pid)?)
}

#[cfg(target_os = "macos")]
pub fn env_of(pid: u32) -> Option<Vec<(OsString, OsString)>> {
    procenv(&procargs2(pid)?)
}

#[cfg(target_os = "macos")]
fn procargs2(pid: u32) -> Option<Vec<u8>> {
    let mut max: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 2, (&raw mut max).cast(), &mut size, std::ptr::null_mut(), 0) } != 0 || max <= 0 {
        return None;
    }
    let mut buf = vec![0u8; max as usize];
    let mut size = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    buf.truncate(size);
    Some(buf)
}

/// The argument count and the strings after the executable's path and the
/// NULs that pad it: the arguments, then the environment.
#[cfg(any(target_os = "macos", test))]
fn procstrings(buf: &[u8]) -> Option<(usize, &[u8])> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    let rest = buf.get(4..)?;
    let start = rest.iter().position(|&b| b == 0)?;
    let rest = &rest[start..];
    let rest = &rest[rest.iter().position(|&b| b != 0)?..];
    Some((argc, rest))
}

#[cfg(any(target_os = "macos", test))]
fn procargs(buf: &[u8]) -> Option<Vec<String>> {
    let (argc, strings) = procstrings(buf)?;
    let args: Vec<String> = strings.split(|&b| b == 0).take(argc).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    (!args.is_empty()).then_some(args)
}

/// The environment follows the arguments and ends at the first empty
/// string: what comes after the padding there is macOS's own (`ptr_munge=`
/// and the like), not the process's.
#[cfg(any(target_os = "macos", test))]
fn procenv(buf: &[u8]) -> Option<Vec<(OsString, OsString)>> {
    let (argc, strings) = procstrings(buf)?;
    Some(strings.split(|&b| b == 0).skip(argc).take_while(|s| !s.is_empty()).filter_map(env_pair).collect())
}

/// `NAME=value` as a pair. Names may not be empty or hold `=`, so an entry
/// that starts with one isn't a variable.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn env_pair(entry: &[u8]) -> Option<(OsString, OsString)> {
    use std::os::unix::ffi::OsStringExt;
    let eq = entry.iter().position(|&b| b == b'=').filter(|&i| i > 0)?;
    Some((OsString::from_vec(entry[..eq].to_vec()), OsString::from_vec(entry[eq + 1..].to_vec())))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn args_of(_pid: u32) -> Option<Vec<String>> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn env_of(_pid: u32) -> Option<Vec<(OsString, OsString)>> {
    None
}

/// Is `pid` still a child of this process? Once a child is gone and
/// reaped, its pid may go to anything else: this is what makes signalling
/// it safe.
fn ours(pid: u32) -> bool {
    pid != 0 && parent_of(pid) == Some(std::process::id())
}

/// Signal `pid` and, when it leads its own process group (an agent does:
/// its terminal's session), everything in that group.
fn signal(pid: u32, sig: libc::c_int) {
    let Ok(p) = libc::pid_t::try_from(pid) else { return };
    unsafe {
        if libc::getpgid(p) == p {
            libc::kill(-p, sig);
        } else {
            libc::kill(p, sig);
        }
    }
}

/// See that `pids`, our children that were just hung up on, stop: a program
/// that ignores the hang-up (OpenCode 2 does) gets SIGTERM after `grace`,
/// and SIGKILL after another. Blocks until they're gone or killed, at most
/// about twice `grace`.
pub fn stop(pids: &[u32], grace: std::time::Duration) {
    let gone_by = |deadline: std::time::Instant| loop {
        if !pids.iter().any(|&p| ours(p)) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    for sig in [libc::SIGTERM, libc::SIGKILL] {
        if gone_by(std::time::Instant::now() + grace) {
            return;
        }
        for &p in pids.iter().filter(|&&p| ours(p)) {
            signal(p, sig);
        }
    }
}

/// Wait for a short-lived helper off the main thread, so it can't linger as
/// a zombie.
pub fn reap(mut child: Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdout(Stdio::null()).stderr(Stdio::null())
}

/// Run `cmd` with `input` on its stdin, in the background.
fn feed(cmd: &mut Command, input: Vec<u8>) {
    let Ok(mut child) = quiet(cmd).stdin(Stdio::piped()).spawn() else { return };
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    reap(child);
}

/// A desktop notification with trix's icon. `urgent` ones should stay until
/// seen. `clicked` runs, on a thread of its own, when you click it: on Linux
/// with a `notify-send` that takes actions (libnotify 0.7.10 and later);
/// elsewhere a click does what it did before. A clickable one comes back as
/// a `Notice`, to stop waiting for its click.
pub fn notify(title: &str, body: &str, urgent: bool, clicked: Option<Box<dyn FnOnce() + Send>>) -> Option<Notice> {
    // Tests notify too: never on the desktop of the person running them.
    if cfg!(test) {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (urgent, clicked);
        let (title, body) = (title.to_string(), body.to_string());
        // From trix.app, which may need making first, so off the main thread.
        let _ = std::thread::Builder::new().name("trix-notify".into()).spawn(move || {
            if !crate::notifier::post(&title, &body) {
                osascript_notify(&title, &body);
            }
        });
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        let notice = clicked.is_some().then(Notice::default);
        let waiting = notice.clone();
        let (title, body) = (title.to_string(), body.to_string());
        // Off the main loop: the first one asks notify-send what it takes,
        // and a clickable one waits for as long as its card is up.
        let started = std::thread::Builder::new().name("trix-notify".into()).spawn(move || send_notification(&title, &body, urgent, clicked, waiting));
        // No thread, nothing to wait for: it would only hold a slot.
        notice.filter(|_| started.is_ok())
    }
}

/// `notify` on Linux, on its own thread.
#[cfg(not(target_os = "macos"))]
fn send_notification(title: &str, body: &str, urgent: bool, clicked: Option<Box<dyn FnOnce() + Send>>, notice: Option<Notice>) {
    let mut cmd = Command::new("notify-send");
    cmd.args(["-a", "trix", "-u", if urgent { "critical" } else { "normal" }]);
    if let Some(icon) = notify_icon() {
        cmd.arg("-i").arg(icon);
    }
    let actions = takes_actions();
    if !actions && let Some(n) = &notice {
        // Sent without a click to wait for.
        n.lock().done = true;
    }
    let click = clicked.zip(notice).filter(|_| actions);
    if click.is_some() {
        // The notification's default action, the one a click on it runs:
        // notify-send waits for it and prints its name.
        cmd.arg(format!("--action={CLICK}=Open"));
    }
    // A body starting with "-" is still the body.
    cmd.arg("--").args([title, body]);
    let Some((clicked, notice)) = click else {
        if let Ok(mut c) = quiet(&mut cmd).stdin(Stdio::null()).spawn() {
            let _ = c.wait();
        }
        return;
    };
    let mut out = {
        let mut w = notice.lock();
        // Withdrawn before it was even sent.
        if w.done {
            return;
        }
        die_with_trix(&mut cmd);
        let Ok(mut c) = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
            w.done = true;
            return;
        };
        let Some(out) = c.stdout.take() else {
            let _ = c.kill();
            let _ = c.wait();
            w.done = true;
            return;
        };
        w.child = Some(c);
        out
    };
    // Until it's clicked, closed, or withdrawn (which kills notify-send).
    // Not under the lock, so `withdraw` can get in.
    let mut said = String::new();
    let _ = std::io::Read::read_to_string(&mut out, &mut said);
    let (child, withdrawn) = {
        let mut w = notice.lock();
        let withdrawn = w.done;
        w.done = true;
        (w.child.take(), withdrawn)
    };
    // Reaped only now, under no lock but after `done`: `withdraw` never
    // signals a pid that could be someone else's by then.
    if let Some(mut c) = child {
        let _ = c.wait();
    }
    if !withdrawn && said.trim() == CLICK {
        clicked();
    }
}

/// trix's icon as a file, which is what notify-send takes: written next to
/// the sockets once, however many notifications come at the same time.
#[cfg(not(target_os = "macos"))]
fn notify_icon() -> Option<&'static std::path::Path> {
    const ICON: &[u8] = include_bytes!("../assets/trix.png");
    static ICON_FILE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    ICON_FILE
        .get_or_init(|| {
            let icon = crate::hooks::runtime_dir().join("trix.png");
            if std::fs::metadata(&icon).map(|m| m.len()).ok() != Some(ICON.len() as u64) {
                // Whole or not at all: another trix may be reading it.
                let tmp = icon.with_extension(format!("png.{}", std::process::id()));
                if std::fs::write(&tmp, ICON).and_then(|()| std::fs::rename(&tmp, &icon)).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
            icon.is_file().then_some(icon)
        })
        .as_deref()
}

/// A notify-send waiting for a click goes when trix does, even when trix
/// dies without `shutdown_all` (a signal, a panic). Linux's parent-death
/// signal follows the thread that started it, and that thread waits for it
/// to end, so it comes only when trix goes.
#[cfg(target_os = "linux")]
fn die_with_trix(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    let parent = std::process::id() as libc::pid_t;
    // Between fork and exec: only async-signal-safe calls.
    unsafe {
        cmd.pre_exec(move || {
            // Variadic: glibc reads each argument as an unsigned long.
            let (none, term) = (0 as libc::c_ulong, libc::SIGTERM as libc::c_ulong);
            if libc::prctl(libc::PR_SET_PDEATHSIG, term, none, none, none) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // trix went before the signal was asked for: it never comes.
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn die_with_trix(_cmd: &mut Command) {}

/// A clickable notification, while trix waits for its click. Clones share
/// it.
#[derive(Clone, Default)]
pub struct Notice(std::sync::Arc<std::sync::Mutex<Waiting>>);

#[derive(Default)]
struct Waiting {
    /// The `notify-send` waiting, until it's been reaped.
    child: Option<Child>,
    /// Clicked, closed or withdrawn: nothing to wait for any more.
    done: bool,
}

impl Notice {
    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stop waiting for its click: its `notify-send` is ended, and one not
    /// sent yet never is. A card still on screen stays there, but a click on
    /// it no longer reaches trix.
    pub fn withdraw(&self) {
        let mut w = self.lock();
        w.done = true;
        if let Some(c) = w.child.as_mut() {
            let _ = c.kill();
        }
    }

    /// Still waiting for a click.
    pub fn waiting(&self) -> bool {
        !self.lock().done
    }
}

/// The name of the action a click on a notification runs, by the
/// notification spec.
#[cfg(not(target_os = "macos"))]
const CLICK: &str = "default";

/// Does this `notify-send` take named actions? An older one refuses the
/// whole notification over `--action`. Asked once, off the main loop.
#[cfg(not(target_os = "macos"))]
fn takes_actions() -> bool {
    static TAKES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TAKES.get_or_init(|| {
        Command::new("notify-send")
            .arg("--help")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| names_actions(&String::from_utf8_lossy(&o.stdout)))
    })
}

/// libnotify's help for an `--action` that takes a name, as the click's
/// `default` needs: `-A, --action=[NAME=]Text...`.
#[cfg(any(not(target_os = "macos"), test))]
fn names_actions(help: &str) -> bool {
    help.lines().any(|l| l.trim_start().starts_with("-A, --action=[NAME=]"))
}

/// Bring the terminal window that `client` (the attached trix) runs in to
/// the front, switching to its workspace first: on Hyprland, the window of
/// the nearest of its ancestors that has one. `own` says which of several
/// windows of one process is this session's. Blocking: it runs `hyprctl`.
/// False when there's no such window, or no Hyprland where `client` is.
pub fn raise_window(client: u32, own: &OwnTitle) -> bool {
    if cfg!(test) {
        return false;
    }
    let chain = ancestors(client);
    if chain.is_empty() {
        return false;
    }
    // The client's Hyprland, not the server's: a server started over SSH
    // has none, and one that outlived a Hyprland restart has an old one.
    let Some(env) = hypr_env(env_of(client), std::env::vars_os().collect()) else { return false };
    let hyprctl = |args: &[&str]| {
        let mut c = Command::new("hyprctl");
        c.args(args).env_remove("HYPRLAND_INSTANCE_SIGNATURE").envs(env.iter().cloned()).stdin(Stdio::null()).stderr(Stdio::null());
        c
    };
    let Some(windows) = hyprctl(&["clients", "-j"]).output().ok().filter(|o| o.status.success()) else { return false };
    let Some(address) = window_for(&String::from_utf8_lossy(&windows.stdout), &chain, own) else { return false };
    let Some(tries) = focus_dispatches(&address) else { return false };
    // An older Hyprland may answer the Lua form with an error and still
    // exit 0: only "ok" means it was done.
    tries.iter().any(|args| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        hyprctl(&args).output().is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "ok")
    })
}

/// `hyprctl`'s arguments to focus the window at `address`, in the order to
/// try them. Hyprland 0.57 reads a dispatch as Lua (`hl.dispatch(…)`), so
/// `focuswindow address:…` is a syntax error there and it takes
/// `hl.dsp.focus({ window = "address:…" })`; an older one only knows
/// `focuswindow`. Omarchy's own scripts do the same. `None` for an address
/// that isn't `0x<hex>`: it goes inside a Lua string.
fn focus_dispatches(address: &str) -> Option<[Vec<String>; 2]> {
    let hex = address.strip_prefix("0x")?;
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let target = format!("address:{address}");
    Some([
        vec!["dispatch".into(), format!("hl.dsp.focus({{ window = \"{target}\" }})")],
        vec!["dispatch".into(), "focuswindow".into(), target],
    ])
}

/// What `hyprctl` needs to reach the Hyprland the client is in: its
/// `HYPRLAND_INSTANCE_SIGNATURE`, and `XDG_RUNTIME_DIR` (the client's, else
/// the server's). From the server's own only when the client's environment
/// can't be read. `None`: no Hyprland there.
fn hypr_env(client: Option<Vec<(OsString, OsString)>>, server: Vec<(OsString, OsString)>) -> Option<Vec<(OsString, OsString)>> {
    const SIGNATURE: &str = "HYPRLAND_INSTANCE_SIGNATURE";
    const RUNTIME: &str = "XDG_RUNTIME_DIR";
    let get = |vars: &[(OsString, OsString)], key: &str| vars.iter().find(|(k, v)| k == key && !v.is_empty()).map(|(_, v)| v.clone());
    let (signature, runtime) = match &client {
        Some(c) => (get(c, SIGNATURE)?, get(c, RUNTIME).or_else(|| get(&server, RUNTIME))),
        None => (get(&server, SIGNATURE)?, get(&server, RUNTIME)),
    };
    let mut env = vec![(SIGNATURE.into(), signature)];
    env.extend(runtime.map(|r| (RUNTIME.into(), r)));
    Some(env)
}

/// `pid` and its parents, nearest first, up to (not counting) init. Empty
/// when `pid` is gone: there's nothing of it to raise.
fn ancestors(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    if parent_of(pid).is_none() {
        return out;
    }
    let mut at = pid;
    while at > 1 && out.len() < 64 && !out.contains(&at) {
        out.push(at);
        match parent_of(at) {
            Some(p) => at = p,
            None => break,
        }
    }
    out
}

/// How this session titles its terminal, to tell its window from another
/// session's in the same terminal process.
#[derive(Clone, Debug, Default)]
pub struct OwnTitle {
    /// The title last set (`App::last_title`); empty if none yet.
    pub exact: String,
    /// The session's name; `None` for the default session.
    pub session: Option<String>,
}

impl OwnTitle {
    /// How well `title` says it's this session's window: 3 its exact
    /// title, 2 its session's, 1 some trix session's, 0 none.
    fn rank(&self, title: &str) -> u8 {
        let any = title == "trix" || title.starts_with("trix · ");
        if !self.exact.is_empty() && title == self.exact {
            3
        } else if any && self.ours(title) {
            2
        } else {
            u8::from(any)
        }
    }

    /// `trix · <name>` or `trix · <name> · …` for a named session; `trix`,
    /// `trix · <n> working` or `trix · <n> need(s) you` for the default, as
    /// `App::update_title` puts them. Not just a number after `trix · `: a
    /// session may be named `2`.
    fn ours(&self, title: &str) -> bool {
        match &self.session {
            Some(name) => {
                let base = format!("trix · {name}");
                title == base || title.starts_with(&format!("{base} · "))
            }
            None => {
                title == "trix"
                    || title.strip_prefix("trix · ").and_then(|r| r.split_once(' ')).is_some_and(|(n, what)| {
                        !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && matches!(what, "working" | "need you" | "needs you")
                    })
            }
        }
    }
}

/// The address of trix's window in `hyprctl clients -j`'s list: one of the
/// nearest of `chain` (nearest first) to have any. A terminal that runs all
/// its windows in one process (`foot --server`, Ghostty, kitty
/// `--single-instance`) has them all on one pid: then the one titled as this
/// session titles it, else another trix session's, else the first.
fn window_for(clients: &str, chain: &[u32], own: &OwnTitle) -> Option<String> {
    let list: Vec<serde_json::Value> = serde_json::from_str(clients).ok()?;
    let of = |pid: u32| list.iter().filter(move |c| c["pid"].as_u64() == Some(pid as u64) && c["address"].as_str().is_some_and(|a| !a.is_empty()));
    let pid = chain.iter().copied().find(|&p| of(p).next().is_some())?;
    let rank = |c: &serde_json::Value| own.rank(c["title"].as_str().unwrap_or(""));
    // The best rank, and of those the first listed.
    let w = of(pid).fold(None::<&serde_json::Value>, |best, c| match best {
        Some(b) if rank(b) >= rank(c) => Some(b),
        _ => Some(c),
    })?;
    w["address"].as_str().map(String::from)
}

/// A notification from Script Editor, when trix.app can't post it.
#[cfg(target_os = "macos")]
fn osascript_notify(title: &str, body: &str) {
    // Title and body go in as arguments, never into the script's text.
    let script = "on run argv\ndisplay notification (item 2 of argv) with title (item 1 of argv)\nend run";
    if let Ok(mut c) = quiet(Command::new("osascript").args(["-e", script, "--", title, body])).spawn() {
        let _ = c.wait();
    }
}

/// Play a WAV file's bytes once, in the background. `name` names its copy
/// on macOS, so each sound needs its own.
pub fn play(name: &'static str, wav: &'static [u8]) {
    if cfg!(target_os = "macos") {
        // afplay only reads files: keep a copy of each next to the sockets.
        std::thread::spawn(move || {
            let path = crate::hooks::runtime_dir().join(format!("{name}.wav"));
            if std::fs::metadata(&path).map(|m| m.len()).ok() != Some(wav.len() as u64) && std::fs::write(&path, wav).is_err() {
                return;
            }
            if let Ok(mut c) = quiet(Command::new("afplay").arg(&path)).spawn() {
                let _ = c.wait();
            }
        });
        return;
    }
    feed(Command::new("pw-play").args(["--media-role", "Notification", "-"]), wav.to_vec());
}

/// Play a sound file once, in the background: anything `pw-play` (wav, flac,
/// ogg) or `afplay` (also mp3, m4a) can play.
pub fn play_file(path: &std::path::Path) {
    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("afplay")
    } else {
        let mut c = Command::new("pw-play");
        c.args(["--media-role", "Notification"]);
        c
    };
    if let Ok(c) = quiet(cmd.arg(path).stdin(Stdio::null())).spawn() {
        reap(c);
    }
}

/// Run a user's command (an argv, no shell) with `input` on its stdin and
/// `env` added, in the background. Only starting it can fail here.
pub fn run(argv: &[String], env: &[(&str, String)], input: Vec<u8>) -> std::io::Result<()> {
    let (prog, args) = argv.split_first().ok_or_else(|| std::io::Error::other("empty command"))?;
    let mut cmd = Command::new(prog);
    cmd.args(args).envs(env.iter().map(|(k, v)| (*k, v.as_str())));
    if let Some(home) = std::env::var_os("HOME") {
        cmd.current_dir(home);
    }
    let mut child = quiet(&mut cmd).stdin(Stdio::piped()).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    reap(child);
    Ok(())
}

/// Hand a confirmed web link to the desktop as one argument, without a shell.
pub fn open_url(url: &str) -> std::io::Result<()> {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    run(&[opener.into(), url.into()], &[], Vec::new())
}

/// Put text on the system clipboard, for terminals that ignore OSC 52.
pub fn copy(text: &str) {
    // Tests copy too: never over what the person running them copied.
    if cfg!(test) {
        return;
    }
    if cfg!(target_os = "macos") {
        feed(&mut Command::new("pbcopy"), text.as_bytes().to_vec());
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        feed(&mut Command::new("wl-copy"), text.as_bytes().to_vec());
    }
}

/// This trix, by a path that outlives an upgrade, for what it hands on: the
/// server it starts, agents' hooks and plugins, holders, case panes. On Linux
/// `current_exe` is the binary itself, Homebrew's `Cellar/trix/<version>/
/// bin/trix`, which `brew upgrade` deletes from under everything still
/// launching it. The path trix was started by (`bin/trix`, a link to the
/// latest) stays. Without one that leads to this same binary, `current_exe`.
pub fn trix_exe() -> std::io::Result<PathBuf> {
    let real = std::env::current_exe()?;
    let alias = std::env::args_os().next().and_then(|arg0| {
        let cwd = std::env::current_dir().ok()?;
        stable_alias(&arg0, std::env::var_os("PATH").as_deref(), &cwd, &real)
    });
    Ok(alias.unwrap_or(real))
}

/// The path `arg0` names (found on `path` when it's a bare name), when it
/// goes through a link and still leads to `real`.
fn stable_alias(arg0: &std::ffi::OsStr, path: Option<&std::ffi::OsStr>, cwd: &std::path::Path, real: &std::path::Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let named = std::path::Path::new(arg0);
    let candidate = if arg0.as_bytes().contains(&b'/') {
        std::path::absolute(cwd.join(named)).ok()?
    } else {
        std::env::split_paths(path?).filter(|d| d.is_absolute()).map(|d| d.join(named)).find(|p| p.is_file())?
    };
    let resolved = std::fs::canonicalize(&candidate).ok()?;
    // `real` itself is no better than `real`, even when a folder on the way is
    // a link (macOS's /var is /private/var).
    (resolved == std::fs::canonicalize(real).ok()? && candidate != resolved && candidate != real).then_some(candidate)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// Homebrew's layout: `bin/trix`, a link to `Cellar/trix/1.0/bin/trix`.
    #[test]
    fn trix_is_named_by_the_link_that_outlives_an_upgrade() {
        use super::stable_alias;
        use std::ffi::OsStr;
        let root = std::env::temp_dir().join(format!("trix-stable-exe-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cellar = root.join("Cellar/trix/1.0/bin");
        let (bin, other) = (root.join("bin"), root.join("other"));
        for d in [&cellar, &bin, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let real = cellar.join("trix");
        std::fs::write(&real, b"trix 1.0").unwrap();
        std::os::unix::fs::symlink("../Cellar/trix/1.0/bin/trix", bin.join("trix")).unwrap();
        std::fs::write(other.join("trix"), b"another trix").unwrap();
        let link = bin.join("trix");
        let path = |dirs: &[&std::path::Path]| std::env::join_paths(dirs).unwrap();

        assert_eq!(stable_alias(link.as_os_str(), None, &root, &real), Some(link.clone()), "started by the link");
        assert_eq!(stable_alias(OsStr::new("bin/trix"), None, &root, &real), Some(link.clone()), "a relative link, made absolute");
        assert_eq!(stable_alias(OsStr::new("./bin/trix"), None, &root, &real), Some(link.clone()), "without its ./");
        assert_eq!(stable_alias(OsStr::new("trix"), Some(&path(&[Path::new("rel"), &bin])), &root, &real), Some(link.clone()), "found on PATH, skipping a relative entry");
        assert_eq!(stable_alias(real.as_os_str(), None, &root, &real), None, "started by the binary itself: nothing better than it");
        assert_eq!(stable_alias(OsStr::new("trix"), Some(&path(&[&other, &bin])), &root, &real), None, "PATH's first trix is another one");
        assert_eq!(stable_alias(OsStr::new("trix"), None, &root, &real), None, "a bare name and no PATH");
        assert_eq!(stable_alias(OsStr::new("gone/trix"), None, &root, &real), None);

        // `brew upgrade`: 1.1 in, 1.0 out, the link moved. What 1.0 handed on
        // is the link, which still starts a trix.
        std::fs::create_dir_all(root.join("Cellar/trix/1.1/bin")).unwrap();
        std::fs::write(root.join("Cellar/trix/1.1/bin/trix"), b"trix 1.1").unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("../Cellar/trix/1.1/bin/trix", &link).unwrap();
        std::fs::remove_dir_all(root.join("Cellar/trix/1.0")).unwrap();
        assert!(!real.exists() && std::fs::read(&link).unwrap() == b"trix 1.1");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_processes_arguments_are_read() {
        let mut child = std::process::Command::new("sleep").arg("7").spawn().unwrap();
        let mut args = None;
        for _ in 0..50 {
            args = super::args_of(child.id()).filter(|a| a.len() == 2);
            if args.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        let args = args.expect("sleep's arguments");
        assert!(args[0].ends_with("sleep") && args[1] == "7", "{args:?}");
        assert_eq!(super::args_of(u32::MAX >> 2), None, "no such process");
    }

    #[test]
    fn procargs_skips_the_path_and_its_padding() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/local/bin/trix\0\0\0\0trix\0holder\0TRIX_SESSION=x\0");
        assert_eq!(super::procargs(&buf), Some(vec!["trix".to_string(), "holder".to_string()]));
    }

    #[test]
    fn procenv_is_what_follows_the_arguments_up_to_macos_own_strings() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/local/bin/trix\0\0\0trix\0holder\0HOME=/h\0EMPTY=\0A=b=c\0\0\0\0ptr_munge=\0main_stack=\0");
        let env = super::procenv(&buf).unwrap();
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.to_str().unwrap(), v.to_str().unwrap())).collect();
        assert_eq!(env, [("HOME", "/h"), ("EMPTY", ""), ("A", "b=c")]);
        assert_eq!(super::env_pair(b"=x"), None);
        assert_eq!(super::env_pair(b"junk"), None);
    }

    /// Something to read the environment of. Not `sleep`: macOS keeps its own
    /// programs' environment to themselves, as it doesn't a trix holder's.
    #[test]
    #[ignore = "run by env_of_reads_what_a_child_started_with"]
    fn sleeper() {
        std::thread::sleep(std::time::Duration::from_secs(5));
    }

    #[test]
    fn env_of_reads_what_a_child_started_with() {
        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(exe).args(["--exact", "platform::tests::sleeper", "--ignored"]).env("TRIX_ENV_OF_TEST", "yes").stdout(Stdio::null()).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let env = env_of(child.id());
        let _ = child.kill();
        let _ = child.wait();
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            let env = env.expect("our own child's environment is ours to read");
            assert!(env.iter().any(|(k, v)| k == "TRIX_ENV_OF_TEST" && v == "yes"));
        }
    }

    use super::*;

    #[test]
    fn the_window_is_the_nearest_ancestor_hyprland_lists() {
        let clients = r#"[{"pid": 900, "address": "0xa", "title": "~"}, {"pid": 50, "address": "0xb", "title": "x"}, {"pid": 700, "address": "0xc", "title": "vim"}]"#;
        let own = OwnTitle::default();
        assert_eq!(window_for(clients, &[1234, 1200, 700, 650, 900], &own).as_deref(), Some("0xc"), "the terminal, not a window further up");
        assert_eq!(window_for(clients, &[1234, 1200], &own), None, "over SSH or in tmux: no window of its own");
        assert_eq!(window_for("not json", &[700], &own), None);
    }

    #[test]
    fn of_one_terminal_process_s_windows_trix_s_is_the_one() {
        // foot --server, Ghostty, kitty --single-instance: one pid, many windows.
        let one = |titles: &[&str]| {
            let list: Vec<String> = titles.iter().enumerate().map(|(i, t)| format!(r#"{{"pid": 77, "address": "0x{i}", "title": "{t}"}}"#)).collect();
            format!("[{}]", list.join(","))
        };
        let own = OwnTitle { exact: String::new(), session: None };
        assert_eq!(window_for(&one(&["~/code", "trix · 2 working", "htop"]), &[5, 77], &own).as_deref(), Some("0x1"));
        assert_eq!(window_for(&one(&["~/code", "trix"]), &[77], &own).as_deref(), Some("0x1"));
        assert_eq!(window_for(&one(&["~/code", "trixie notes"]), &[77], &own).as_deref(), Some("0x0"), "none is trix's: the first");
        assert_eq!(window_for(r#"[{"pid": 77, "title": "trix"}]"#, &[77], &own), None, "no address, nothing to focus");
    }

    #[test]
    fn focusing_tries_hyprland_s_lua_dispatch_then_the_old_one() {
        let [lua, old] = focus_dispatches("0xaaab7374f790").unwrap();
        assert_eq!(lua, ["dispatch", r#"hl.dsp.focus({ window = "address:0xaaab7374f790" })"#], "Hyprland 0.57");
        assert_eq!(old, ["dispatch", "focuswindow", "address:0xaaab7374f790"], "before it");
        assert!(focus_dispatches("0xABCdef0").is_some());
        for bad in ["", "0x", "aaab7374f790", "0xzz", "0x1\" }) os.execute(\"x", "0x1 2", "0x12\n"] {
            assert_eq!(focus_dispatches(bad), None, "{bad:?} never goes into the Lua string");
        }
    }

    #[test]
    fn two_sessions_in_one_terminal_process_each_raise_their_own() {
        let both = r#"[{"pid": 77, "address": "0xd", "title": "trix · 1 needs you"}, {"pid": 77, "address": "0xw", "title": "trix · work · 2 working"}, {"pid": 77, "address": "0xh", "title": "trix · home"}]"#;
        let work = |exact: &str| OwnTitle { exact: exact.into(), session: Some("work".into()) };
        assert_eq!(window_for(both, &[77], &work("trix · work · 2 working")).as_deref(), Some("0xw"), "its exact title");
        assert_eq!(window_for(both, &[77], &work("trix · work · 1 working")).as_deref(), Some("0xw"), "a title since: still its session's");
        assert_eq!(window_for(both, &[77], &work("")).as_deref(), Some("0xw"));
        let default = OwnTitle { exact: "trix · 1 needs you".into(), session: None };
        assert_eq!(window_for(both, &[77], &default).as_deref(), Some("0xd"));
        let default = OwnTitle { exact: String::new(), session: None };
        assert_eq!(window_for(both, &[77], &default).as_deref(), Some("0xd"), "`trix · <count>` is the default session's, `trix · work` isn't");
        let gone = OwnTitle { exact: String::new(), session: Some("gone".into()) };
        assert_eq!(window_for(both, &[77], &gone).as_deref(), Some("0xd"), "none is its own: the first trix window");
        let home = OwnTitle { exact: String::new(), session: Some("home".into()) };
        assert_eq!(window_for(both, &[77], &home).as_deref(), Some("0xh"));

        // `trix -s 2` titles itself "trix · 2": a number, but not a count.
        let two_first = r#"[{"pid": 77, "address": "0x2", "title": "trix · 2"}, {"pid": 77, "address": "0xd", "title": "trix · 3 working"}]"#;
        let default = OwnTitle { exact: String::new(), session: None };
        assert_eq!(window_for(two_first, &[77], &default).as_deref(), Some("0xd"), "the default's, though -s 2 is listed first");
        let two = OwnTitle { exact: String::new(), session: Some("2".into()) };
        assert_eq!(window_for(two_first, &[77], &two).as_deref(), Some("0x2"));
        let busy_two = r#"[{"pid": 77, "address": "0x2", "title": "trix · 2 · 1 needs you"}, {"pid": 77, "address": "0xd", "title": "trix · 1 need you"}]"#;
        assert_eq!(window_for(busy_two, &[77], &default).as_deref(), Some("0xd"));
        assert_eq!(window_for(busy_two, &[77], &two).as_deref(), Some("0x2"));
    }

    #[test]
    fn hyprland_is_the_client_s_not_the_server_s() {
        let vars = |v: &[(&str, &str)]| v.iter().map(|(k, v)| (OsString::from(k), OsString::from(v))).collect::<Vec<_>>();
        let server = vars(&[("HYPRLAND_INSTANCE_SIGNATURE", "old"), ("XDG_RUNTIME_DIR", "/run/user/1000")]);
        assert_eq!(hypr_env(Some(vars(&[("HYPRLAND_INSTANCE_SIGNATURE", "new"), ("XDG_RUNTIME_DIR", "/run/c")])), server.clone()), Some(vars(&[("HYPRLAND_INSTANCE_SIGNATURE", "new"), ("XDG_RUNTIME_DIR", "/run/c")])), "a server from before a Hyprland restart");
        assert_eq!(hypr_env(Some(vars(&[("HYPRLAND_INSTANCE_SIGNATURE", "new")])), server.clone()), Some(vars(&[("HYPRLAND_INSTANCE_SIGNATURE", "new"), ("XDG_RUNTIME_DIR", "/run/user/1000")])));
        assert_eq!(hypr_env(Some(vars(&[("TERM", "xterm")])), server.clone()), None, "attached over SSH: no Hyprland there");
        assert_eq!(hypr_env(None, server.clone()), Some(server), "can't read the client's: the server's");
        assert_eq!(hypr_env(None, vars(&[("XDG_RUNTIME_DIR", "/run/user/1000")])), None);
    }

    #[test]
    fn only_a_notify_send_that_names_actions_gets_one() {
        assert!(names_actions("Application Options:\n  -A, --action=[NAME=]Text...       Specifies the actions to display to the user.\n"));
        assert!(!names_actions("Application Options:\n  -h, --hint=TYPE:NAME:VALUE\n"), "0.7.9 and older");
        assert!(!names_actions("  --no-action-icons\n  -A, --actions=TEXT\n"), "not the named form");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ancestors_start_with_the_process_and_climb() {
        let me = std::process::id();
        let chain = ancestors(me);
        assert_eq!(chain.first(), Some(&me));
        assert_eq!(chain.get(1).copied(), parent_of(me));
        assert!(!chain.contains(&1), "init has no window");
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        let pid = gone.id();
        gone.wait().unwrap();
        assert_eq!(ancestors(pid), Vec::<u32>::new(), "a client that's gone: nothing to raise");
    }

    #[test]
    fn peer_is_the_connecting_process() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(peer_pid(&a), Some(std::process::id()));
        assert!(!sandboxed(Some(std::process::id())), "we aren't in a sandbox of our own");
    }

    /// The real thing, as Codex's commands run on macOS: sandbox-exec.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_process_is_seen_as_one() {
        let mut free = Command::new("sleep").arg("5").spawn().unwrap();
        let mut boxed = Command::new("/usr/bin/sandbox-exec").args(["-p", "(version 1)(allow default)", "sleep", "5"]).spawn().unwrap();
        // sandbox-exec applies the profile, then execs sleep.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!sandboxed(Some(free.id())));
        assert!(sandboxed(Some(boxed.id())));
        assert!(sandboxed(None), "can't tell: assume the worst");
        for c in [&mut free, &mut boxed] {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_without_new_privileges_is_seen_as_sandboxed() {
        assert!(sandboxed(None), "can't tell: assume the worst");
        let Ok(mut c) = Command::new("setpriv").args(["--no-new-privs", "sleep", "5"]).spawn() else { return };
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(sandboxed(Some(c.id())));
        let _ = c.kill();
        let _ = c.wait();
    }

    #[test]
    fn confinement_from_proc_status() {
        let ns = |s: &str| Some(PathBuf::from(s));
        let me = Confinement::parse("Name:\ttrix\nNoNewPrivs:\t0\nSeccomp:\t0\nSeccomp_filters:\t0\n", ns("user:[1]"));
        assert_eq!(me, Confinement { no_new_privs: false, seccomp_filters: 0, user_ns: ns("user:[1]") });
        let same = Confinement::parse("NoNewPrivs:\t0\nSeccomp:\t0\n", ns("user:[1]"));
        assert!(!same.tighter_than(&me));
        assert!(Confinement::parse("NoNewPrivs:\t1\n", ns("user:[1]")).tighter_than(&me));
        assert!(Confinement::parse("Seccomp:\t2\n", ns("user:[1]")).tighter_than(&me), "old kernels: mode only");
        assert!(Confinement::parse("Seccomp:\t2\nSeccomp_filters:\t3\n", ns("user:[1]")).tighter_than(&me));
        assert!(Confinement::parse("", ns("user:[9]")).tighter_than(&Confinement::parse("", ns("user:[1]"))), "its own user namespace");
        assert!(Confinement::parse("", None).tighter_than(&Confinement::parse("", ns("user:[1]"))), "a namespace we can't read");
        // In a container everything has filters: only more than ours counts.
        let boxed_me = Confinement::parse("NoNewPrivs:\t1\nSeccomp_filters:\t1\n", ns("user:[1]"));
        assert!(!Confinement::parse("NoNewPrivs:\t1\nSeccomp_filters:\t1\n", ns("user:[1]")).tighter_than(&boxed_me));
    }

    #[test]
    fn liveness() {
        assert!(alive(std::process::id()));
        assert!(alive(1), "init exists, even though it isn't ours");
        assert!(!alive(0), "0 would mean our own process group");
        assert!(!alive(u32::MAX));
        let mut c = Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        assert!(!alive(pid), "reaped");
    }

    #[test]
    fn own_working_folder() {
        assert_eq!(cwd_of(std::process::id()), std::env::current_dir().ok());
    }

    #[test]
    fn fd_limit_target() {
        assert_eq!(fd_target(256, libc::RLIM_INFINITY), FD_WANTED, "the macOS default is raised");
        assert_eq!(fd_target(256, 1024), 1024, "never past the hard limit");
        assert_eq!(fd_target(1_048_576, libc::RLIM_INFINITY), 1_048_576, "never lowered");
        assert_eq!(fd_target(256, 256), 256);
    }

    #[test]
    fn raising_the_fd_limit_sticks() {
        let mut before = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) };
        let now = raise_fd_limit().expect("readable");
        assert!(now >= before.rlim_cur);
        let mut after = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut after) };
        assert_eq!(after.rlim_cur, now);
    }

    #[test]
    fn only_our_own_children_are_ours() {
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        assert!(ours(child.id()));
        assert!(!ours(std::process::id()), "ourselves");
        assert!(!ours(1), "launchd / init");
        assert!(!ours(0));
        let _ = child.kill();
        let _ = child.wait();
        assert!(!ours(child.id()), "reaped: its pid may be anyone's now");
    }
}
