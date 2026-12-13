//! Exercise real servers and a real pane, in a private runtime and home.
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
            .env("PATH", "/usr/bin:/bin")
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
        writeln!(child.stdin.take().unwrap(), "{confirmation}").unwrap();
        child.wait_with_output().unwrap()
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
