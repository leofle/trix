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
    let root = PathBuf::from(format!("/tmp/trix-projects-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let mut w = Workspace { root, servers: Vec::new() };
    fs::create_dir_all(w.root.join(".config/trix")).unwrap();
    fs::write(
        w.root.join(".config/trix/config.toml"),
        "[workspace]\ncheck_updates = false\n[cost]\nlive_prices = false\n",
    )
    .unwrap();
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
