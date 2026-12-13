//! Exercise real servers and a real pane, in a private runtime and home.
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use std::{fs, path::PathBuf};

const TRIX: &str = env!("CARGO_BIN_EXE_trix");

struct Workspace {
    root: PathBuf,
    servers: Vec<(String, Child)>,
}

impl Workspace {
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(TRIX);
        cmd.env_clear()
            .current_dir(&self.root)
            .args(args)
            .env("HOME", &self.root)
            .env("PATH", format!("{}/bin:/usr/bin:/bin", self.root.display()))
            .env("SHELL", "/bin/sh")
            .env("XDG_RUNTIME_DIR", &self.root)
            .env("TEST_TRIX", TRIX);
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn start(&mut self, name: &str) {
        let child = self.command(&["-s", name, "server"]).spawn().unwrap();
        self.servers.push((name.into(), child));
        until(|| {
            let out = self.command(&["-s", name, "ls", "--json"]).output().unwrap();
            if !out.status.success() {
                eprintln!("{}", String::from_utf8_lossy(&out.stderr));
            }
            out.status.success()
        });
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        for (name, mut child) in std::mem::take(&mut self.servers) {
            let _ = self.command(&["-s", &name, "kill"]).output();
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn until(mut check: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < end, "timed out waiting for test workspace");
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn project_panes_only_see_their_peers() {
    let mut w = disposable("projects");
    let a = format!("pa{}", std::process::id());
    let b = format!("pb{}", std::process::id());
    w.run(&["project", "create", &a, "one folder"]);
    w.run(&["project", "create", &b]);
    assert!(w.run(&["project", "ls"]).contains("one folder"));
    for name in [&a[..], "default", "../invalid"] {
        assert!(!w.command(&["project", "create", name, "unused"]).output().unwrap().status.success());
    }
    assert!(!w.root.join("unused").exists());
    w.start(&a);
    w.start(&b);
    w.run(&["-s", &a, "spawn", "shell", "--name", "local"]);
    w.run(&["-s", &b, "spawn", "shell", "--name", "remote"]);
    let script = format!(
        r#"
        "$TEST_TRIX" ls --all --json > listing &&
        "$TEST_TRIX" ls --all > plain &&
        ! "$TEST_TRIX" -s {b} read remote &&
        ! "$TEST_TRIX" -s {b} events remote &&
        ! "$TEST_TRIX" -s {b} close remote &&
        "$TEST_TRIX" read local &&
        touch done
    "#
    );
    w.run(&["-s", &a, "spawn", "custom", "--name", "lead", "--args", &script]);
    let folder = w.root.join("one folder");
    until(|| folder.join("done").exists());
    let listed: serde_json::Value = serde_json::from_slice(&fs::read(folder.join("listing")).unwrap()).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["session"], a);
    let agents = listed[0]["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2);
    assert!(agents.iter().any(|v| v["name"] == "lead" && v["you"] == true));
    let plain = fs::read_to_string(folder.join("plain")).unwrap();
    assert!(plain.contains("local") && !plain.contains("remote"), "{plain}");
    assert!(w.run(&["-s", &b, "ls"]).contains("remote"));
}

fn disposable(label: &str) -> Workspace {
    let root = PathBuf::from(format!("/tmp/trix-{label}-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::create_dir_all(root.join(".config/trix")).unwrap();
    fs::write(root.join(".config/trix/config.toml"), "[workspace]\ncheck_updates = false\n[cost]\nlive_prices = false\n").unwrap();
    Workspace { root, servers: Vec::new() }
}

impl Workspace {
    fn delete(&self, name: &str, files: bool, confirmation: &str) -> std::process::Output {
        use std::io::Write;
        use std::process::Stdio;
        let mut cmd = self.command(&["project", "delete", name]);
        if files {
            cmd.arg("--files");
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let written = writeln!(child.stdin.take().unwrap(), "{confirmation}");
        let output = child.wait_with_output().unwrap();
        // A refusal can exit before reading the confirmation.
        if let Err(e) = written {
            assert!(e.kind() == std::io::ErrorKind::BrokenPipe && !output.status.success(), "writing confirmation: {e}");
        }
        output
    }

    fn repo(&self, name: &str) -> PathBuf {
        self.run(&["project", "create", name]);
        let repo = self.root.join(name);
        for args in [&["init", "-b", "main"][..], &["-c", "user.name=Test", "-c", "user.email=t@example.org", "commit", "--allow-empty", "-m", "init"]] {
            let out = Command::new("git").current_dir(&repo).env("HOME", &self.root).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }
        repo
    }
}

#[test]
fn delete_stops_only_the_target_and_cleans_its_worktrees() {
    let mut w = disposable("del");
    let repo = w.repo("shop");
    let trees = repo.join(".trix/worktrees");
    w.run(&["project", "create", "other"]);
    w.start("other");
    w.run(&["-s", "other", "spawn", "shell", "--name", "neighbor"]);
    w.start("shop");
    w.run(&["-s", "shop", "spawn", "custom", "--args", "exit 0", "--worktree", "--name", "done"]);
    for name in ["changes", "shared"] {
        w.run(&["-s", "shop", "spawn", "shell", "--worktree", "--name", name]);
    }
    until(|| w.command(&["-s", "shop", "close", "done"]).output().unwrap().status.success());
    fs::write(trees.join("changes/notes"), "keep").unwrap();
    w.run(&["project", "create", "borrower", "shop/.trix/worktrees/shared"]);
    let data = [w.root.join(".local/state/trix/cases/projects/shop"), w.root.join(".config/trix/layouts/projects/shop")];
    for path in &data {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("data"), "old").unwrap();
    }
    let cancelled = w.delete("shop", false, "no");
    assert!(!cancelled.status.success());
    assert!(w.run(&["-s", "shop", "ls"]).contains("changes"));
    assert!(trees.join("done").exists());
    let out = w.delete("shop", false, "shop");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(report.contains("changes") && report.contains("shared"), "{report}");
    assert!(!trees.join("done").exists(), "{report}");
    assert!(trees.join("changes/notes").exists() && trees.join("shared/.git").exists());
    assert!(data.iter().all(|p| !p.exists()));
    assert!(!w.root.join(".local/state/trix/workspace-shop.json").exists());
    assert!(!w.command(&["-s", "shop", "ls"]).output().unwrap().status.success());
    assert!(w.run(&["-s", "other", "ls"]).contains("neighbor"));
    w.run(&["project", "create", "shop"]);
}

#[test]
fn deleting_files_needs_separate_confirmation_and_protects_other_projects() {
    let w = disposable("files");
    w.run(&["project", "create", "demo"]);
    let folder = w.root.join("demo");
    fs::write(folder.join("work"), "keep").unwrap();
    std::os::unix::fs::symlink(w.root.join(".config"), folder.join("link")).unwrap();
    assert!(!w.delete("demo", true, "demo").status.success());
    assert!(folder.join("work").is_file());
    w.run(&["project", "create", "nested", "demo/child"]);
    assert!(!w.delete("demo", true, "delete demo").status.success());
    assert!(folder.join("work").is_file());
    assert!(w.delete("nested", false, "nested").status.success());
    let out = w.delete("demo", true, "delete demo");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!folder.exists());
    assert!(w.root.join(".config/trix/config.toml").is_file());
    w.run(&["project", "create", "home", "."]);
    assert!(!w.delete("home", true, "delete home").status.success());
    assert!(w.run(&["project", "ls"]).contains("home"));
}

#[test]
fn deleting_a_saved_project_never_recurses_through_a_dirty_worktree() {
    let mut w = disposable("saved");
    let repo = w.repo("saved");
    let note = repo.join(".trix/worktrees/edit/draft");
    w.start("saved");
    w.run(&["-s", "saved", "spawn", "shell", "--worktree", "--name", "edit"]);
    fs::write(&note, "draft").unwrap();
    w.run(&["-s", "saved", "kill"]);
    let snapshot = w.root.join(".local/state/trix/workspace-saved.json");
    assert!(snapshot.exists());
    let refused = w.delete("saved", true, "delete saved");
    assert!(!refused.status.success());
    assert!(snapshot.exists() && note.exists());
    assert!(w.run(&["project", "ls"]).contains("saved"));
    assert!(w.delete("saved", false, "saved").status.success());
    assert!(!snapshot.exists());
    assert_eq!(fs::read_to_string(note).unwrap(), "draft");
}

/// Hold a real checkout at a gate. Success depends on responding before
/// the gate opens, not on the speed of the machine running the suite.
#[test]
fn pending_checkout_does_not_block_requests_or_allow_duplicate_launches() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    let mut w = disposable("pending");
    let repo = w.repo("shop");
    let bin = w.root.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(
        bin.join("git"),
        r#"#!/bin/sh
case "$*" in
  *"worktree add"*)
    touch "$HOME/started"
    n=0
    while [ ! -e "$HOME/go" ]; do
      n=$((n+1))
      [ "$n" -lt 200 ] || exit 1
      sleep 0.05
    done ;;
esac
exec /usr/bin/git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    w.start("shop");
    let args = ["-s", "shop", "spawn", "shell", "--worktree", "--name", "checkout"];
    let mut spawn = w.command(&args).stdout(Stdio::piped()).spawn().unwrap();
    until(|| w.root.join("started").exists());
    let status = w.run(&["-s", "shop", "ls", "--json"]);
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert!(status["agents"].as_array().unwrap().is_empty());
    assert_eq!(status["pending_checkouts"][1]["name"], "checkout");
    assert!(status["pending_checkouts"][1]["cwd"].as_str().unwrap().ends_with("/.trix/worktrees/checkout"));
    let duplicate = w.command(&args).output().unwrap();
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already"));
    assert!(spawn.try_wait().unwrap().is_none());
    fs::write(w.root.join("go"), "").unwrap();
    let out = spawn.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("checkout\t"));
    assert!(repo.join(".trix/worktrees/checkout/.git").is_file());

    // Stopping a session with a checkout in flight must not let its
    // completion start a pane after shutdown.
    fs::remove_file(w.root.join("started")).unwrap();
    fs::remove_file(w.root.join("go")).unwrap();
    let mut args = args;
    args[6] = "cancel";
    let mut pending = w.command(&args).stderr(Stdio::piped()).spawn().unwrap();
    until(|| w.root.join("started").exists());
    let mut stop = w.command(&["-s", "shop", "kill"]).spawn().unwrap();
    until(|| pending.try_wait().unwrap().is_some());
    assert!(!pending.wait().unwrap().success());
    fs::write(w.root.join("go"), "").unwrap();
    assert!(stop.wait().unwrap().success());
    let saved = fs::read_to_string(w.root.join(".local/state/trix/workspace-shop.json")).unwrap();
    assert!(!saved.contains("cancel"));
    assert!(w.delete("shop", false, "shop").status.success());
    assert!(!repo.join(".trix/worktrees/cancel").exists());
}

fn listen(w: &Workspace, name: &str) -> UnixListener {
    let sock = UnixListener::bind(w.root.join(format!("trix/session-{name}.sock"))).unwrap();
    sock.set_nonblocking(true).unwrap();
    sock
}

fn accept(listener: &UnixListener) -> (UnixStream, String) {
    use std::io::Read;
    let mut stream = None;
    until(|| {
        stream = listener.accept().ok();
        stream.is_some()
    });
    let (mut s, _) = stream.unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut header = [0; 5];
    s.read_exact(&mut header).unwrap();
    let mut body = vec![0; u32::from_le_bytes(header[1..].try_into().unwrap()) as usize];
    s.read_exact(&mut body).unwrap();
    (s, String::from_utf8(body).unwrap())
}

fn reply(mut stream: UnixStream, out: &str) {
    use std::io::Write;
    let reply = serde_json::json!({"code":0, "out":out, "err":""}).to_string();
    stream.write_all(&[3]).unwrap();
    stream.write_all(&(reply.len() as u32).to_le_bytes()).unwrap();
    stream.write_all(reply.as_bytes()).unwrap();
}

#[test]
fn cleanup_batches_the_first_check_but_rechecks_each_removal() {
    let mut w = disposable("recheck");
    let trees = w.repo("shop").join(".trix/worktrees");
    w.start("shop");
    let names = ["one", "two", "three"];
    for name in names {
        w.run(&["-s", "shop", "spawn", "shell", "--worktree", "--name", name]);
    }
    w.run(&["-s", "shop", "kill"]);
    let peer = listen(&w, "neighbor");
    let server = std::thread::spawn(move || {
        for i in 0..4 {
            let (stream, request) = accept(&peer);
            assert!(request.contains("Occupied"), "{request}");
            // A peer disconnects just as we check the first removal.
            if i == 1 {
                drop(stream);
                let (retry, request) = accept(&peer);
                assert!(request.contains("List"), "{request}");
                drop(retry);
            } else {
                reply(stream, "[]");
            }
        }
        peer
    });
    let out = w.delete("shop", false, "shop");
    let peer = server.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(peer.accept().is_err(), "expected one batch plus three final checks");
    assert_eq!(names.iter().filter(|name| trees.join(name).exists()).count(), 1);
}

#[test]
fn listing_queries_peers_concurrently_in_session_order() {
    use std::process::Stdio;
    let w = disposable("peers");
    w.run(&["project", "ls"]);
    let (a, b) = (listen(&w, "first"), listen(&w, "last"));
    let list = w.command(&["ls", "--all", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    let (first, _) = accept(&a);
    let (last, _) = accept(&b);
    // Neither session gets a response until both have received requests.
    for (stream, session) in [(last, "last"), (first, "first")] {
        reply(stream, &serde_json::json!({"session":session, "agents":[]}).to_string());
    }
    let result = list.wait_with_output().unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(rows[0]["session"], "first");
    assert_eq!(rows[1]["session"], "last");
}

#[test]
fn unanswered_session_is_not_reported_as_stopped() {
    use std::process::Stdio;
    let w = disposable("silent");
    w.run(&["project", "ls"]);
    let peer = listen(&w, "busy");
    let list = w.command(&["-s", "busy", "ls"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    // Receive both requests but return no listing.
    drop(accept(&peer));
    drop(accept(&peer));
    let result = list.wait_with_output().unwrap();
    let err = String::from_utf8(result.stderr).unwrap();
    assert!(result.status.success(), "{err}");
    assert_eq!(err.trim(), "trix: session 'busy' didn't answer");
    assert!(result.stdout.is_empty());
}

#[test]
fn cleanup_checks_pre_1_8_sessions_that_only_understand_list() {
    let mut w = disposable("legacy");
    let trees = w.repo("shop").join(".trix/worktrees");
    w.start("shop");
    for name in ["free", "busy"] {
        w.run(&["-s", "shop", "spawn", "shell", "--worktree", "--name", name]);
    }
    w.run(&["-s", "shop", "kill"]);
    let peer = listen(&w, "old");
    let listing = serde_json::json!({"agents":[{"name":"private-name", "cwd":trees.join("busy")}]}).to_string();
    let server = std::thread::spawn(move || {
        // Initial batch, then the fresh check for the free tree.
        for _ in 0..2 {
            let (stream, request) = accept(&peer);
            assert!(request.contains("Occupied"), "{request}");
            drop(stream);
            let (stream, request) = accept(&peer);
            assert!(request.contains("List"), "{request}");
            reply(stream, &listing);
        }
    });
    let out = w.delete("shop", false, "shop");
    server.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!trees.join("free").exists() && trees.join("busy/.git").exists());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private-name"));
}

fn fake_codex(w: &Workspace, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let bin = w.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let file = bin.join("codex");
    fs::write(&file, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
}

fn mission(w: &Workspace, id: &str) -> serde_json::Value {
    serde_json::from_str(&w.run(&["-s", "shop", "mission", "show", id, "--json"])).unwrap()
}

#[test]
fn mission_approves_parallel_work_and_verifies_the_final_branch() {
    let mut w = disposable("team");
    let repo = w.repo("shop");
    let plan = r#"
[[task]]
id="api"
prompt="Build API"
[[task]]
id="ui"
prompt="Build UI"
[[task]]
id="final"
prompt="Integrate and verify"
after=["api","ui"]
"#;
    fs::write(w.root.join("plan.toml"), plan).unwrap();
    fake_codex(
        &w,
        r#"
exec >> "$HOME/run.log" 2>&1
for last do :; done
id=${last#*Trix mission }
id=${id%%.*}
key=${TRIX_AGENT_NAME%-*}
echo "$key $PWD"
printf '%s' "$last" > "$HOME/$key.prompt"
mission() { "$TEST_TRIX" mission "$@"; }
git config user.email test@example.org
git config user.name Test
case "$key" in
planner)
  mission plan "$id" < "$HOME/plan.toml"
  if mission approve "$id"; then exit 2; fi
  touch "$HOME/proposed"
  ;;
api|ui)
  touch "$HOME/$key.active"
  while [ ! -f "$HOME/go" ]; do sleep 0.03; done
  echo "$key" > "$key.txt"
  if mission done "$id" "$key" "too soon"; then exit 2; fi
  git add "$key.txt"
  git commit -qm "$key"
  git rev-parse HEAD > "$HOME/$key.sha"
  mission done "$id" "$key" "Finished $key"
  ;;
final)
  test -f api.txt
  if mission done "$id" final "missing UI"; then exit 2; fi
  git merge --no-edit "$(cat "$HOME/ui.sha")"
  test -f ui.txt
  mission done "$id" final "Both files verified"
  touch "$HOME/finished"
  ;;
esac
"#,
    );
    w.start("shop");
    let id = w.run(&["-s", "shop", "mission", "start", "Build widgets", "--agent", "codex"]).trim().to_string();
    until(|| w.root.join("proposed").is_file());
    let proposed = mission(&w, &id);
    assert_eq!(proposed["phase"], "review");
    assert!(proposed["planner"]["name"].as_str().unwrap().starts_with("planner-"));
    assert!(!w.root.join("api.active").exists());
    let exported = w.run(&["-s", "shop", "mission", "export", &id]);
    assert!(exported.contains("Build API"));
    w.run(&["-s", "shop", "mission", "approve", &id]);
    until(|| w.root.join("api.active").exists() && w.root.join("ui.active").exists());
    let active = mission(&w, &id);
    assert_ne!(active["tasks"][0]["folder"], active["tasks"][1]["folder"]);
    assert_eq!(active["tasks"][2]["status"], "waiting");
    assert!(!w.command(&["-s", "shop", "mission", "done", &id, "api", "spoof"]).output().unwrap().status.success());
    w.run(&["-s", "shop", "mission", "pause", &id]);
    fs::write(w.root.join("go"), "").unwrap();
    until(|| mission(&w, &id)["tasks"][1]["status"] == "done");
    assert!(!w.root.join("final.prompt").exists());
    w.run(&["-s", "shop", "mission", "resume", &id]);
    until(|| w.root.join("finished").exists());
    let done = mission(&w, &id);
    assert_eq!(done["phase"], "complete");
    assert_eq!(done["tasks"][2]["report"], "Both files verified");
    let prompt = fs::read_to_string(w.root.join("final.prompt")).unwrap();
    assert!(prompt.contains("Finished api") && prompt.contains("Finished ui"));
    assert!(!repo.join("api.txt").exists() && !repo.join("ui.txt").exists());
    w.run(&["-s", "shop", "kill"]);
    w.start("shop");
    assert_eq!(mission(&w, &id)["phase"], "complete");
    let history = w.root.join(".local/state/trix/missions/projects/shop");
    assert!(history.join("board.json").exists());
    assert!(w.delete("shop", false, "shop").status.success());
    assert!(!history.exists());
}

#[test]
fn mission_workflows_remain_private_and_retries_keep_old_work() {
    let mut w = disposable("retries");
    w.repo("shop");
    w.run(&["project", "create", "other"]);
    w.start("other");
    w.start("shop");
    fs::write(w.root.join("jobs.toml"), "[[task]]\nid='check'\nprompt='Check the feature'\n").unwrap();
    fake_codex(
        &w,
        r#"
for last do :; done
id=${last#*Trix mission }
id=${id%%.*}
if [ ! -e "$HOME/first" ]; then
  touch "$HOME/first"
  echo "draft" > draft.txt
  "$TEST_TRIX" mission fail "$id" check "blocked"
else
  "$TEST_TRIX" mission done "$id" check "ready"
fi
"#,
    );
    let id = w.run(&["-s", "shop", "mission", "start", "Private project work", "--file", "jobs.toml", "--agent", "codex"]).trim().to_string();
    assert_eq!(w.run(&["-s", "other", "mission", "ls", "--json"]).trim(), "[]");
    assert!(!w.command(&["-s", "other", "mission", "approve", &id]).output().unwrap().status.success());
    assert_eq!(mission(&w, &id)["phase"], "review");
    assert!(!w.root.join("first").exists());
    w.run(&["-s", "shop", "mission", "approve", &id]);
    until(|| mission(&w, &id)["tasks"][0]["status"] == "failed");
    let before = mission(&w, &id);
    let first = PathBuf::from(before["tasks"][0]["folder"].as_str().unwrap());
    w.run(&["-s", "shop", "mission", "retry", &id, "check"]);
    until(|| mission(&w, &id)["phase"] == "complete");
    let after = mission(&w, &id);
    for attempt in [&before, &after] {
        let name = attempt["tasks"][0]["name"].as_str().unwrap();
        let suffix = name.strip_prefix("check-").expect("pane name starts with its task ID");
        assert_eq!(suffix.len(), 5);
        assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    assert_ne!(after["tasks"][0]["name"], before["tasks"][0]["name"]);
    assert_ne!(after["tasks"][0]["folder"], before["tasks"][0]["folder"]);
    assert!(first.join("draft.txt").is_file());
    assert!(w.delete("shop", false, "shop").status.success());
    assert!(first.join("draft.txt").is_file());
}

#[test]
fn cancelling_an_inflight_mission_does_not_launch_a_pane() {
    use std::os::unix::fs::PermissionsExt;
    let mut w = disposable("cancel-mission");
    w.repo("shop");
    fake_codex(&w, "touch \"$HOME/launched\"");
    let git = w.root.join("bin/git");
    fs::write(
        &git,
        r#"#!/bin/sh
case "$*" in
  *"worktree add"*)
    touch "$HOME/checkout"
    n=0
    while [ ! -e "$HOME/go" ]; do
      n=$((n+1))
      [ "$n" -lt 200 ] || exit 1
      sleep 0.05
    done ;;
esac
exec /usr/bin/git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(git, fs::Permissions::from_mode(0o755)).unwrap();
    w.start("shop");
    let id = w.run(&["-s", "shop", "mission", "start", "Cancel this", "--agent", "codex"]).trim().to_string();
    until(|| w.root.join("checkout").exists());
    w.run(&["-s", "shop", "mission", "cancel", &id]);
    fs::write(w.root.join("go"), "").unwrap();
    until(|| !w.run(&["-s", "shop", "ls", "--json"]).contains("pending_checkouts"));
    assert!(!w.root.join("launched").exists());
    assert_eq!(mission(&w, &id)["phase"], "cancelled");
    assert!(w.delete("shop", false, "shop").status.success());
}

#[test]
fn mission_warns_when_a_worker_has_no_spend_data_and_keeps_stdout_scriptable() {
    let mut w = disposable("budget");
    w.repo("shop");
    w.start("shop");
    fs::write(w.root.join("jobs.toml"), "[[task]]\nid='check'\nprompt='Check the feature'\nagent='gemini'\n").unwrap();
    let out = w.command(&["-s", "shop", "mission", "start", "Audit", "--file", "jobs.toml", "--agent", "codex", "--budget", "1"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("No spend data"));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let id = stdout.trim();
    assert_eq!(mission(&w, id)["id"], id);
    assert_eq!(mission(&w, id)["spend_warning"], "No spend data for some agents");
    assert!(w.run(&["-s", "shop", "mission", "show", id]).contains("$0.00/$1.00 (No spend data"));
}

#[test]
fn failed_approval_rolls_back_and_can_be_retried_without_restart() {
    let mut w = disposable("rollback");
    w.repo("shop");
    w.start("shop");
    fake_codex(&w, r#"touch "$HOME/launched""#);
    fs::write(w.root.join("jobs.toml"), "[[task]]\nid='check'\nprompt='Check'\n").unwrap();
    let id = w.run(&["-s", "shop", "mission", "start", "Check", "--file", "jobs.toml", "--agent", "codex"]).trim().to_owned();
    let file = w.root.join(".local/state/trix/missions/projects/shop/board.json");
    let saved = file.with_extension("saved");
    fs::rename(&file, &saved).unwrap();
    fs::create_dir(&file).unwrap();
    let approve = ["-s", "shop", "mission", "approve", &id];
    let out = w.command(&approve).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("couldn't save missions"));
    assert_eq!(mission(&w, &id)["phase"], "review");
    assert!(!w.root.join("launched").exists());
    fs::remove_dir(&file).unwrap();
    fs::rename(&saved, &file).unwrap();
    w.run(&approve);
    until(|| w.root.join("launched").exists());
}

#[test]
fn mission_resume_keeps_a_worker_still_in_the_restore_offer() {
    let mut w = disposable("restore-worker");
    w.repo("shop");
    w.start("shop");
    fake_codex(&w, r#"touch "$HOME/working"; exec sleep 30"#);
    fs::write(w.root.join("jobs.toml"), "[[task]]\nid='check'\nprompt='Check'\n").unwrap();
    let id = w.run(&["-s", "shop", "mission", "start", "Check", "--file", "jobs.toml", "--agent", "codex"]).trim().to_owned();
    w.run(&["-s", "shop", "mission", "approve", &id]);
    until(|| w.root.join("working").exists());
    w.run(&["-s", "shop", "kill"]);
    w.start("shop");
    let ls: serde_json::Value = serde_json::from_str(&w.run(&["-s", "shop", "ls", "--json"])).unwrap();
    assert_eq!(ls["pending_restore"][0]["name"], mission(&w, &id)["tasks"][0]["name"]);
    w.run(&["-s", "shop", "mission", "resume", &id]);
    let resumed = mission(&w, &id);
    assert_eq!(resumed["paused"], false);
    assert_eq!(resumed["tasks"][0]["status"], "running");
}
