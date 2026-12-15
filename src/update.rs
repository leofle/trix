//! Update checks and one-click upgrades in a separate OS terminal window.
//!
//! - Once a day (and at startup when the cache is a day old), a background
//!   thread checks GitHub's latest release redirect with `curl` (no TLS crate,
//!   no REST API rate limit) and caches the result in
//!   `$XDG_CACHE_HOME/trix/update.json`.
//! - When a newer release exists, trix detects how this binary was installed
//!   (Homebrew, pacman on Arch/Omarchy, or a release tarball) and prepares the
//!   upgrade command so clicking the top-bar badge opens a confirmation modal
//!   showing what will run.
//! - Confirming writes a self-cleaning script and launches it in a separate OS
//!   terminal window (Terminal / iTerm2 on macOS; `xdg-terminal-exec`,
//!   `$TERMINAL`, or an installed terminal emulator on Linux), leaving the
//!   running workspace untouched until the user chooses to restart.

use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::app::AppEvent;

pub const RELEASE_URL: &str = "https://github.com/leofle/trix/releases/latest";
const RELEASES_DOWNLOAD: &str = "https://github.com/leofle/trix/releases/download";
const BREW_FORMULA: &str = "leofle/trix/trix";

/// How old the cached release check may get before checking again.
const DAY: u64 = 24 * 60 * 60;
/// How soon to try again after a check failed.
const RETRY: u64 = 60 * 60;
/// How long the release check may take.
const TIMEOUT: u64 = 15;

/// Cached latest release check in `$XDG_CACHE_HOME/trix/update.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cached {
    pub latest: String,
    /// Unix seconds.
    pub checked_at: u64,
}

/// What the checker knows, sent to `App`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Feed {
    pub latest: Option<String>,
    pub plan: Option<Plan>,
    pub error: Option<String>,
}

/// Whether to check for updates: kept in sync with `[workspace] check_updates`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    MacOs,
    Linux,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") { Os::MacOs } else { Os::Linux }
    }
}

/// How this machine should update trix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Method {
    /// Homebrew owns the running binary.
    Brew,
    /// Arch / Omarchy Linux pacman owns the running binary.
    Pacman,
    /// Prebuilt release tarball replacing `dest`.
    Tarball { dest: PathBuf },
}

impl Method {
    pub fn label(&self) -> &'static str {
        match self {
            Method::Brew => "Homebrew",
            Method::Pacman => "pacman",
            Method::Tarball { .. } => "release binary",
        }
    }
}

/// A ready-to-run update plan for a specific release version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub version: String,
    pub method: Method,
    /// Lines shown to the user in the confirmation modal and run in order.
    pub commands: Vec<String>,
}

impl Plan {
    pub fn for_method(version: &str, method: Method, os: Os) -> Self {
        let commands = match &method {
            Method::Brew => vec![format!("brew update && brew upgrade {BREW_FORMULA}")],
            Method::Pacman => {
                let base = format!("{RELEASES_DOWNLOAD}/v{version}");
                vec![
                    "tmp=$(mktemp -d) && trap 'rm -rf \"$tmp\"' EXIT".into(),
                    "arch=$(uname -m)".into(),
                    format!("curl -fL \"{base}/trix-$arch.pkg.tar.zst\" -o \"$tmp/trix-$arch.pkg.tar.zst\""),
                    format!("curl -fL \"{base}/trix-$arch.pkg.tar.zst.sha256\" -o \"$tmp/trix-$arch.pkg.tar.zst.sha256\""),
                    "(cd \"$tmp\" && sha256sum -c \"trix-$arch.pkg.tar.zst.sha256\")".into(),
                    "sudo pacman -U \"$tmp/trix-$arch.pkg.tar.zst\"".into(),
                ]
            }
            Method::Tarball { dest } => {
                let base = format!("{RELEASES_DOWNLOAD}/v{version}");
                let (os_triple, verify) = match os {
                    Os::MacOs => ("apple-darwin", "shasum -a 256 -c"),
                    Os::Linux => ("unknown-linux-gnu", "sha256sum -c"),
                };
                let dest_dir = dest.parent().unwrap_or_else(|| Path::new("."));
                let dir_q = shell_quote(&dest_dir.display().to_string());
                let dest_q = shell_quote(&dest.display().to_string());
                vec![
                    "tmp=$(mktemp -d) && trap 'rm -rf \"$tmp\"' EXIT".into(),
                    format!("target=$(uname -m | sed 's/arm64/aarch64/')-{os_triple}"),
                    format!("curl -fL \"{base}/trix-$target.tar.gz\" -o \"$tmp/trix-$target.tar.gz\""),
                    format!("curl -fL \"{base}/trix-$target.tar.gz.sha256\" -o \"$tmp/trix-$target.tar.gz.sha256\""),
                    format!("(cd \"$tmp\" && {verify} \"trix-$target.tar.gz.sha256\")"),
                    "tar -xzf \"$tmp/trix-$target.tar.gz\" -C \"$tmp\"".into(),
                    format!("mkdir -p {dir_q} && install -m 755 \"$tmp/trix-$target/trix\" {dest_q}"),
                ]
            }
        };
        Plan { version: version.to_string(), method, commands }
    }

    /// Lines describing the plan for the confirmation modal.
    pub fn describe(&self, current: &str) -> Vec<String> {
        let mut lines = vec![
            format!("trix v{current} → v{} is available.", self.version),
            String::new(),
            format!("Via {} — opens a new terminal window and runs:", self.method.label()),
        ];
        for cmd in &self.commands {
            lines.push(format!("  {cmd}"));
        }
        lines.push(String::new());
        lines.push("This workspace stays on the active version during installation.".into());
        lines.push("Quit stops all agents. Finish work, then quit and reopen trix.".into());
        lines
    }
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+')) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ───────────────────────────── versions ─────────────────────────────

/// Parse a stable semver `major.minor.patch` (with optional leading `v`).
/// Pre-releases (`1.8.0-rc.1`) return `None` so users aren't nagged for them.
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim();
    let s = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
    if s.contains('-') || s.contains('+') {
        return None;
    }
    let mut parts = s.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// True when `latest` and `current` are both valid stable semvers and
/// `latest > current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Extract the version number from a GitHub release redirect URL such as
/// `https://github.com/leofle/trix/releases/tag/v1.8.0`.
pub fn extract_tag(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let (_, tag) = url.rsplit_once("/releases/tag/")?;
    let tag = tag.split(['?', '#']).next()?;
    let (maj, min, pat) = parse_version(tag)?;
    Some(format!("{maj}.{min}.{pat}"))
}

// ───────────────────────────── detection ─────────────────────────────

/// Signals gathered from the system to pick the right upgrade method.
#[derive(Clone, Debug, Default)]
pub struct Probe {
    pub os: Option<Os>,
    pub exe: PathBuf,
    pub home: PathBuf,
    pub has_brew: bool,
    pub brew_owns_trix: bool,
    pub has_pacman: bool,
    pub pacman_owns_trix: bool,
}

/// Decide the upgrade plan from `probe`:
/// 1. If Homebrew is available and owns the running binary, upgrade via brew.
/// 2. On Linux, if `pacman` is available and owns the running binary, upgrade via pacman.
/// 3. Otherwise, replace the running binary (or `~/.local/bin/trix` for dev
///    builds) from the verified GitHub release tarball so we never install a
///    second shadowed copy.
pub fn plan_from(probe: &Probe, version: &str) -> Plan {
    let os = probe.os.unwrap_or_else(Os::current);
    let in_brew = exe_in_homebrew(&probe.exe);
    let method = if probe.has_brew && (in_brew || probe.brew_owns_trix) {
        Method::Brew
    } else if os == Os::Linux && probe.has_pacman && probe.pacman_owns_trix {
        Method::Pacman
    } else {
        Method::Tarball { dest: tarball_dest(&probe.exe, &probe.home) }
    };
    Plan::for_method(version, method, os)
}

fn exe_in_homebrew(exe: &Path) -> bool {
    let s = exe.to_string_lossy();
    s.contains("/Cellar/trix/") || s.contains("/opt/homebrew/") || s.contains("/home/linuxbrew/") || s.contains("/.linuxbrew/")
}

fn tarball_dest(exe: &Path, home: &Path) -> PathBuf {
    let s = exe.to_string_lossy();
    let dev_build = s.contains("/target/debug/") || s.contains("/target/release/");
    if !dev_build && exe.is_absolute() && exe.file_name().is_some() {
        exe.to_path_buf()
    } else if !home.as_os_str().is_empty() {
        home.join(".local/bin/trix")
    } else {
        PathBuf::from("/usr/local/bin/trix")
    }
}

/// Find `brew` on `PATH` or in standard Homebrew locations (detached servers
/// sometimes start with a minimal `PATH`).
fn find_brew(path: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(p) = crate::install::find("brew", path) {
        return Some(p);
    }
    ["/opt/homebrew/bin/brew", "/usr/local/bin/brew", "/home/linuxbrew/.linuxbrew/bin/brew"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

fn command_ok(program: &Path, args: &[&OsStr]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Probe the running system and build an update plan for `version`.
/// May run `pacman -Qo`, so call off the UI thread.
pub fn detect(exe: &Path, version: &str) -> Plan {
    let os = Os::current();
    let canonical = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let path = std::env::var_os("PATH");
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let brew = find_brew(path.as_deref());
    let has_brew = brew.is_some();
    let brew_prefix = brew.as_deref().and_then(|b| b.parent()).and_then(|bin| bin.parent());
    let brew_owns_trix = exe_in_homebrew(&canonical)
        || exe_in_homebrew(exe)
        || brew_prefix.is_some_and(|prefix| canonical.starts_with(prefix) && canonical.to_string_lossy().contains("Cellar"));
    let pacman = (os == Os::Linux).then(|| crate::install::find("pacman", path.as_deref())).flatten();
    let has_pacman = pacman.is_some();
    let pacman_owns_trix = !brew_owns_trix
        && pacman
            .as_deref()
            .is_some_and(|p| command_ok(p, &[OsStr::new("-Qo"), exe.as_os_str()]) || command_ok(p, &[OsStr::new("-Qo"), canonical.as_os_str()]));
    plan_from(
        &Probe { os: Some(os), exe: canonical, home, has_brew, brew_owns_trix, has_pacman, pacman_owns_trix },
        version,
    )
}

// ───────────────────────────── cache & fetcher ─────────────────────────────

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn cache_path() -> PathBuf {
    crate::state::xdg_dir("XDG_CACHE_HOME", ".cache").join("trix/update.json")
}

pub fn load(path: &Path) -> Option<Cached> {
    let mut c: Cached = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let (maj, min, pat) = parse_version(&c.latest)?;
    c.latest = format!("{maj}.{min}.{pat}");
    Some(c)
}

fn store(path: &Path, cached: &Cached) -> Result<(), String> {
    let dir = path.parent().ok_or("no folder for the cache")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = path.with_extension(format!("json.{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(cached).unwrap_or_default()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Time to check: no cache or one a day old, but not within an hour of a
/// failed try.
pub fn due(cached: Option<&Cached>, now: u64, tried: Option<u64>) -> bool {
    let stale = cached.is_none_or(|c| now.saturating_sub(c.checked_at) >= DAY);
    stale && tried.is_none_or(|at| now.saturating_sub(at) >= RETRY)
}

pub fn refresh(path: &Path, now: u64, fetch: impl Fn(&str) -> Result<String, String>) -> Result<Cached, String> {
    let url = fetch(RELEASE_URL)?;
    let latest = extract_tag(&url).ok_or_else(|| format!("unexpected release redirect: {url}"))?;
    let cached = Cached { latest, checked_at: now };
    store(path, &cached)?;
    Ok(cached)
}

/// Ask GitHub where `/releases/latest` redirects via `HEAD` requests.
fn curl_latest(url: &str) -> Result<String, String> {
    let out = Command::new("curl")
        .args(["-fsSLI", "--proto", "=https,http", "--max-time", &TIMEOUT.to_string(), "-o", "/dev/null", "-w", "%{url_effective}", "--", url])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if why.is_empty() { format!("curl exited with {}", out.status) } else { why });
    }
    let effective = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if effective.is_empty() {
        return Err("empty release redirect".into());
    }
    Ok(effective)
}

fn build_feed(cached: Option<&Cached>, exe: &Path, error: Option<String>) -> Feed {
    let latest = cached.map(|c| c.latest.clone());
    let plan = latest.as_deref().filter(|v| is_newer(v, env!("CARGO_PKG_VERSION"))).map(|v| detect(exe, v));
    Feed { latest, plan, error }
}

/// Read the cached check, then refresh daily on a background thread; tell the
/// app whenever the latest known release or plan changes.
pub fn spawn_checker(settings: Arc<Mutex<Settings>>, exe: PathBuf, tx: Sender<AppEvent>) {
    let _ = std::thread::Builder::new().name("trix-update".into()).spawn(move || {
        let path = cache_path();
        let mut cached = load(&path);
        if cached.is_some() && tx.send(AppEvent::Update(build_feed(cached.as_ref(), &exe, None))).is_err() {
            return;
        }
        let mut tried: Option<u64> = None;
        loop {
            let enabled = settings.lock().unwrap().enabled;
            if enabled && due(cached.as_ref(), now(), tried) {
                tried = Some(now());
                let feed = match refresh(&path, now(), curl_latest) {
                    Ok(c) => {
                        cached = Some(c);
                        build_feed(cached.as_ref(), &exe, None)
                    }
                    Err(e) => build_feed(cached.as_ref(), &exe, Some(e)),
                };
                if tx.send(AppEvent::Update(feed)).is_err() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_secs(60));
        }
    });
}

// ───────────────────────────── terminal launcher ─────────────────────────────

/// Contents of the temporary self-cleaning script launched in a separate OS
/// terminal window.
pub fn script_contents(plan: &Plan) -> String {
    let mut s = String::new();
    s.push_str("#!/usr/bin/env sh\n");
    s.push_str(&format!("# trix update to v{} ({})\n", plan.version, plan.method.label()));
    s.push_str("rm -f \"$0\"\n");
    s.push_str(&format!("echo \"Updating trix to v{} via {}...\"\n", plan.version, plan.method.label()));
    s.push_str("echo \"\"\n");
    s.push_str("(\n  set -e\n");
    for cmd in &plan.commands {
        s.push_str("  ");
        s.push_str(cmd);
        s.push('\n');
    }
    s.push_str(")\n");
    s.push_str("status=$?\n");
    s.push_str("echo \"\"\n");
    s.push_str("if [ \"$status\" -eq 0 ]; then\n");
    s.push_str(&format!("  echo \"trix v{} is installed! Restart trix (alt+q, then run trix) when your agents are idle.\"\n", plan.version));
    s.push_str("else\n");
    s.push_str("  echo \"Update failed (exit $status).\"\n");
    s.push_str("fi\n");
    s.push_str("printf \"Press Enter to close...\"\n");
    s.push_str("read _\n");
    s
}

/// Environment snapshot for choosing a separate OS terminal window.
#[derive(Clone, Debug, Default)]
pub struct TermEnv {
    pub os: Option<Os>,
    pub path: Option<OsString>,
    pub term_program: Option<String>,
    pub terminal: Option<String>,
    pub has_display: bool,
    pub iterm_installed: bool,
}

impl TermEnv {
    pub fn current() -> Self {
        TermEnv {
            os: Some(Os::current()),
            path: std::env::var_os("PATH"),
            term_program: std::env::var("TERM_PROGRAM").ok(),
            terminal: std::env::var("TERMINAL").ok(),
            has_display: std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
                || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()),
            iterm_installed: Path::new("/Applications/iTerm.app").exists(),
        }
    }
}

/// Pick `(display_name, program, args)` to run `script` in a separate OS
/// terminal window.
pub fn terminal_command(script: &Path, env: &TermEnv) -> Result<(String, String, Vec<String>), String> {
    let os = env.os.unwrap_or_else(Os::current);
    let script_str = script.display().to_string();
    match os {
        Os::MacOs => {
            if env.term_program.as_deref() == Some("iTerm.app") && env.iterm_installed {
                Ok(("iTerm".into(), "open".into(), vec!["-a".into(), "iTerm".into(), script_str]))
            } else {
                Ok(("Terminal".into(), "open".into(), vec!["-a".into(), "Terminal".into(), script_str]))
            }
        }
        Os::Linux => {
            if !env.has_display {
                return Err("no graphical display ($DISPLAY or $WAYLAND_DISPLAY)".into());
            }
            let path = env.path.as_deref();
            if let Some(p) = crate::install::find("xdg-terminal-exec", path) {
                return Ok(("terminal".into(), p.display().to_string(), vec![script_str]));
            }
            if let Some(term) = env.terminal.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && let Some(p) = crate::install::find(term, path)
            {
                let name = p.file_name().and_then(OsStr::to_str).unwrap_or(term).to_string();
                let args = linux_term_args(&name, &script_str);
                return Ok((name, p.display().to_string(), args));
            }
            for candidate in ["ghostty", "alacritty", "kitty", "wezterm", "foot", "konsole", "gnome-terminal", "xfce4-terminal", "xterm"] {
                if let Some(p) = crate::install::find(candidate, path) {
                    let args = linux_term_args(candidate, &script_str);
                    return Ok((candidate.into(), p.display().to_string(), args));
                }
            }
            Err("no terminal emulator found (tried xdg-terminal-exec, $TERMINAL, ghostty, alacritty, kitty, wezterm, foot, konsole, gnome-terminal, xfce4-terminal, xterm)".into())
        }
    }
}

fn linux_term_args(term: &str, script: &str) -> Vec<String> {
    match term {
        "wezterm" => vec!["start".into(), "--".into(), script.into()],
        "gnome-terminal" | "kitty" => vec!["--".into(), script.into()],
        "foot" => vec![script.into()],
        _ => vec!["-e".into(), script.into()],
    }
}

/// Create the update script atomically with mode `0700` without following
/// symlinks, failing if the path already exists.
fn write_script(path: &Path, contents: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(path)
        .map_err(|e| format!("create update script: {e}"))?;
    if let Err(e) = file.write_all(contents.as_bytes()) {
        let _ = std::fs::remove_file(path);
        return Err(format!("write update script: {e}"));
    }
    Ok(())
}

/// Write a temporary executable script and launch it in a separate OS terminal
/// window. Returns the terminal's human-readable name on success.
pub fn launch_in_terminal(plan: &Plan) -> Result<String, String> {
    let env = TermEnv::current();
    let ext = if env.os == Some(Os::MacOs) { "command" } else { "sh" };
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let script_path = std::env::temp_dir().join(format!("trix-update-{}-{nanos}.{ext}", std::process::id()));
    let (name, program, args) = terminal_command(&script_path, &env)?;
    write_script(&script_path, &script_contents(plan))?;
    let mut cmd = Command::new(&program);
    cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(name)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&script_path);
            Err(format!("{program}: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!("trix-test-update-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn bin_dir(tag: &str, tools: &[&str]) -> PathBuf {
        let dir = tmp(tag);
        for t in tools {
            let p = dir.join(t);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    }

    #[test]
    fn parses_and_compares_stable_versions() {
        assert_eq!(parse_version("1.7.18"), Some((1, 7, 18)));
        assert_eq!(parse_version("v1.8.0"), Some((1, 8, 0)));
        assert_eq!(parse_version("1.8.0-rc.1"), None);
        assert_eq!(parse_version("1.8"), None);
        assert!(is_newer("1.8.0", "1.7.18"));
        assert!(is_newer("1.10.0", "1.9.9"));
        assert!(!is_newer("1.7.18", "1.7.18"));
        assert!(!is_newer("1.7.17", "1.7.18"));
        assert!(!is_newer("1.8.0-beta.1", "1.7.18"));
    }

    #[test]
    fn extracts_tag_from_github_redirect() {
        assert_eq!(extract_tag("https://github.com/leofle/trix/releases/tag/v1.8.0"), Some("1.8.0".into()));
        assert_eq!(extract_tag("https://github.com/leofle/trix/releases/tag/v2.0.1/\n"), Some("2.0.1".into()));
        assert_eq!(extract_tag("https://github.com/leofle/trix/releases/tag/v1.8.0-rc.1"), None);
        assert_eq!(extract_tag("https://github.com/leofle/trix/releases"), None);
    }

    #[test]
    fn cache_round_trip_and_due_rules() {
        let dir = tmp("cache");
        let path = dir.join("update.json");
        assert!(due(None, 1000, None));
        let c = refresh(&path, 1000, |_| Ok("https://github.com/leofle/trix/releases/tag/v1.9.0".into())).unwrap();
        assert_eq!(c, Cached { latest: "1.9.0".into(), checked_at: 1000 });
        assert_eq!(load(&path), Some(c.clone()));
        assert!(!due(Some(&c), 1000 + DAY - 1, None));
        assert!(due(Some(&c), 1000 + DAY, None));
        assert!(!due(Some(&c), 1000 + DAY + 100, Some(1000 + DAY)));
        assert!(due(Some(&c), 1000 + DAY + RETRY, Some(1000 + DAY)));
        // Hand-edited cache with whitespace or a leading `v` is normalized on load.
        std::fs::write(&path, r#"{"latest":"  v2.1.3 \n","checked_at":2000}"#).unwrap();
        assert_eq!(load(&path), Some(Cached { latest: "2.1.3".into(), checked_at: 2000 }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn picks_brew_pacman_or_tarball_by_system_and_install() {
        let home = PathBuf::from("/Users/dev");
        // macOS with Homebrew owning trix.
        let p = plan_from(
            &Probe {
                os: Some(Os::MacOs),
                exe: PathBuf::from("/opt/homebrew/Cellar/trix/1.7.18/bin/trix"),
                home: home.clone(),
                has_brew: true,
                brew_owns_trix: true,
                has_pacman: false,
                pacman_owns_trix: false,
            },
            "1.8.0",
        );
        assert_eq!(p.method, Method::Brew);
        assert_eq!(p.commands, vec!["brew update && brew upgrade leofle/trix/trix"]);

        // macOS with Homebrew installed, but running a tarball in ~/.local/bin -> replace it, don't install a second copy.
        let p = plan_from(
            &Probe {
                os: Some(Os::MacOs),
                exe: PathBuf::from("/Users/dev/.local/bin/trix"),
                home: home.clone(),
                has_brew: true,
                brew_owns_trix: false,
                has_pacman: false,
                pacman_owns_trix: false,
            },
            "1.8.0",
        );
        assert_eq!(p.method, Method::Tarball { dest: PathBuf::from("/Users/dev/.local/bin/trix") });
        assert!(p.commands.iter().any(|c| c.contains("apple-darwin")));
        assert!(p.commands.iter().any(|c| c.contains("shasum -a 256 -c")));

        // macOS without Homebrew -> tarball replacing running exe.
        let p = plan_from(
            &Probe {
                os: Some(Os::MacOs),
                exe: PathBuf::from("/usr/local/bin/trix"),
                home: home.clone(),
                has_brew: false,
                brew_owns_trix: false,
                has_pacman: false,
                pacman_owns_trix: false,
            },
            "1.8.0",
        );
        assert_eq!(p.method, Method::Tarball { dest: PathBuf::from("/usr/local/bin/trix") });

        // Arch/Omarchy Linux where pacman owns trix (even if brew is also installed).
        let p = plan_from(
            &Probe {
                os: Some(Os::Linux),
                exe: PathBuf::from("/usr/bin/trix"),
                home: PathBuf::from("/home/dev"),
                has_brew: true,
                brew_owns_trix: false,
                has_pacman: true,
                pacman_owns_trix: true,
            },
            "1.8.0",
        );
        assert_eq!(p.method, Method::Pacman);
        assert!(p.commands.iter().any(|c| c.contains("sudo pacman -U")));
        assert!(p.commands.iter().any(|c| c.contains("sha256sum -c")));

        // Linux with Linuxbrew owning trix (even if pacman is present).
        let p = plan_from(
            &Probe {
                os: Some(Os::Linux),
                exe: PathBuf::from("/home/linuxbrew/.linuxbrew/Cellar/trix/1.7.18/bin/trix"),
                home: PathBuf::from("/home/dev"),
                has_brew: true,
                brew_owns_trix: true,
                has_pacman: true,
                pacman_owns_trix: false,
            },
            "1.8.0",
        );
        assert_eq!(p.method, Method::Brew);

        // Linux with pacman installed, but running a tarball in ~/.local/bin -> replace it, don't install a second copy.
        let p = plan_from(
            &Probe {
                os: Some(Os::Linux),
                exe: PathBuf::from("/home/dev/.local/bin/trix"),
                home: PathBuf::from("/home/dev"),
                has_brew: false,
                brew_owns_trix: false,
                has_pacman: true,
                pacman_owns_trix: false,
            },
            "1.8.0",
        );
        assert_eq!(p.method, Method::Tarball { dest: PathBuf::from("/home/dev/.local/bin/trix") });
        assert!(p.commands.iter().any(|c| c.contains("unknown-linux-gnu")));
        assert!(p.commands.iter().any(|c| c.contains("sha256sum -c")));

        // Dev build (target/release) falls back to ~/.local/bin/trix.
        let p = plan_from(
            &Probe {
                os: Some(Os::Linux),
                exe: PathBuf::from("/home/dev/code/trix/target/release/trix"),
                home: PathBuf::from("/home/dev"),
                has_brew: false,
                brew_owns_trix: false,
                has_pacman: false,
                pacman_owns_trix: false,
            },
            "1.8.0",
        );
        assert_eq!(p.method, Method::Tarball { dest: PathBuf::from("/home/dev/.local/bin/trix") });
    }

    #[test]
    fn picks_os_terminal_launcher() {
        let script = Path::new("/tmp/trix-update.command");
        let (name, prog, args) = terminal_command(
            script,
            &TermEnv { os: Some(Os::MacOs), term_program: Some("ghostty".into()), iterm_installed: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!((name.as_str(), prog.as_str()), ("Terminal", "open"));
        assert_eq!(args, ["-a", "Terminal", "/tmp/trix-update.command"]);

        let (name, prog, args) = terminal_command(
            script,
            &TermEnv { os: Some(Os::MacOs), term_program: Some("iTerm.app".into()), iterm_installed: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!((name.as_str(), prog.as_str()), ("iTerm", "open"));
        assert_eq!(args, ["-a", "iTerm", "/tmp/trix-update.command"]);

        // Linux: xdg-terminal-exec wins, then $TERMINAL, then known emulators.
        let d = bin_dir("linux-xdg", &["xdg-terminal-exec", "ghostty"]);
        let (name, prog, args) = terminal_command(
            Path::new("/tmp/u.sh"),
            &TermEnv { os: Some(Os::Linux), path: Some(d.as_os_str().to_os_string()), has_display: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(name, "terminal");
        assert!(prog.ends_with("xdg-terminal-exec"));
        assert_eq!(args, vec!["/tmp/u.sh"]);
        let _ = std::fs::remove_dir_all(&d);

        let d = bin_dir("linux-term", &["wezterm", "xterm"]);
        let (name, prog, args) = terminal_command(
            Path::new("/tmp/u.sh"),
            &TermEnv { os: Some(Os::Linux), path: Some(d.as_os_str().to_os_string()), terminal: Some("wezterm".into()), has_display: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(name, "wezterm");
        assert!(prog.ends_with("wezterm"));
        assert_eq!(args, vec!["start", "--", "/tmp/u.sh"]);
        let _ = std::fs::remove_dir_all(&d);

        // Linux without display fails cleanly instead of silently dying.
        let err = terminal_command(Path::new("/tmp/u.sh"), &TermEnv { os: Some(Os::Linux), has_display: false, ..Default::default() }).unwrap_err();
        assert!(err.contains("DISPLAY"));
    }

    #[test]
    fn script_self_cleans_and_waits_for_enter() {
        let plan = Plan::for_method("1.8.0", Method::Brew, Os::MacOs);
        let script = script_contents(&plan);
        assert!(script.starts_with("#!/usr/bin/env sh\n"));
        assert!(script.contains("rm -f \"$0\""));
        assert!(script.contains("set -e"));
        assert!(script.contains("brew update && brew upgrade leofle/trix/trix"));
        assert!(script.contains("Press Enter to close"));
    }

    #[test]
    fn write_script_uses_mode_0700_and_refuses_existing_or_symlink() {
        let dir = tmp("write-script");
        let path = dir.join("update.sh");
        write_script(&path, "#!/bin/sh\necho ok\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(write_script(&path, "overwrite").is_err(), "must fail if file exists");
        let link = dir.join("link.sh");
        std::os::unix::fs::symlink(dir.join("target.sh"), &link).unwrap();
        assert!(write_script(&link, "through-symlink").is_err(), "must not follow symlink");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
