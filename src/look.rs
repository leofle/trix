//! What an agent's card shows of its folder's git: the branch, and the diff
//! against HEAD.
//!
//! It is looked up every few seconds for every folder, so what it costs is
//! mostly git processes started to hear that nothing changed. git answers for
//! the folder, the repository it is in and its branch in one process (`WHERE`);
//! the diff and the untracked files take one each. Nothing here reads git's
//! files, but `WHERE` is three answers in one print, and telling them apart is
//! ours to get right (see `known`). What isn't exactly that print is for
//! `whole`, which asks for each by itself, as it was always asked.
//!
//! Nothing here ever writes the index, or a submodule's (see `DIFF_STAT`).

use std::path::Path;
use std::process::{Command, Stdio};

/// A folder's branch, and its diff against HEAD (files, insertions, deletions).
pub type GitInfo = (Option<String>, Option<Diff>);
type Diff = (u32, u32, u32);

/// The diff against HEAD, as `git diff HEAD --shortstat` counts it (renames
/// too), but read-only. `git diff` rewrites the index whenever files were
/// touched, so every few seconds it would hold `index.lock`, and an agent's
/// own `git add` or `git commit` landing then fails with "index.lock: File
/// exists". `GIT_OPTIONAL_LOCKS=0` doesn't stop `git diff` (git 2.56); plumbing
/// never writes the index of its own repository. But it runs `git status` in
/// each submodule, which refreshes the submodule's index unless told not to:
/// hence the flag, which sets that variable for what it runs.
pub const DIFF_STAT: &[&str] = &["--no-optional-locks", "diff-index", "-M", "--shortstat", "HEAD"];

/// The files git doesn't track yet, which `DIFF_STAT` never counts though the
/// review shows them. Read-only too.
const UNTRACKED: &[&str] = &["ls-files", "--others", "--exclude-standard", "-z"];

/// A folder in a repository's work tree, what its HEAD is, and the work tree's
/// top: "true", a full ref name or (detached) "HEAD", and a path. In that order:
/// git leaves HEAD's line out, and succeeds, if another ref has that name too,
/// and a path starts with a slash, so it's never taken for what HEAD is.
const WHERE: &[&str] = &["rev-parse", "--is-inside-work-tree", "--symbolic-full-name", "HEAD", "--show-toplevel"];

/// How much of the untracked files is read for their lines on each look (it
/// comes every few seconds); past that they're counted, not read.
const UNTRACKED_READ: u64 = 4 << 20;

#[cfg(test)]
thread_local! {
    /// How many git processes this thread has started.
    static RUNS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Run git in `dir`: whether it succeeded, and what it printed.
fn run(dir: &Path, args: &[&str]) -> Option<(bool, String)> {
    #[cfg(test)]
    RUNS.with(|n| n.set(n.get() + 1));
    let out = Command::new("git").arg("-C").arg(dir).args(args).stderr(Stdio::null()).output().ok()?;
    Some((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// What git prints in `dir`, if it succeeds.
pub fn git(dir: &Path, args: &[&str]) -> Option<String> {
    run(dir, args).and_then(|(ok, out)| ok.then(|| out.trim().to_string()))
}

/// What `dir`'s card shows.
pub fn look(dir: &Path) -> GitInfo {
    match run(dir, WHERE) {
        // No git, or it says this is no repository.
        None => (None, None),
        Some((false, out)) if out.is_empty() => (None, None),
        Some((true, out)) => known(dir, &out).unwrap_or_else(|| whole(dir)),
        Some((false, _)) => whole(dir),
    }
}

/// The look `WHERE` printed enough for, if it printed what's expected: its
/// three lines and no more. A top with a line end in it is for `whole`.
fn known(dir: &Path, out: &str) -> Option<GitInfo> {
    let mut lines = out.strip_suffix('\n')?.split('\n');
    let (Some("true"), Some(head), Some(top), None) = (lines.next(), lines.next(), lines.next(), lines.next()) else { return None };
    // As `git` takes it off, so as `whole` would.
    let (top, branch) = (top.trim(), head.strip_prefix("refs/heads/").map(str::trim));
    let branch = match branch {
        Some(b) if !b.is_empty() => b.to_string(),
        // HEAD is at a commit: its short name.
        None if head == "HEAD" => git(dir, &["rev-parse", "--short", "HEAD"])?,
        _ => return None,
    };
    (!top.is_empty()).then(|| (Some(branch), diff_of(Path::new(top))))
}

/// All of it from git, each asked for by itself, as it was before `WHERE`.
fn whole(dir: &Path) -> GitInfo {
    let branch = git(dir, &["branch", "--show-current"]).filter(|b| !b.is_empty()).or_else(|| git(dir, &["rev-parse", "--short", "HEAD"]));
    let diff = branch.as_ref().and_then(|_| {
        let top = git(dir, &["rev-parse", "--show-toplevel"])?;
        diff_of(Path::new(&top))
    });
    (branch, diff)
}

/// What an agent's card shows for the repository whose work tree is at `top`:
/// files changed, lines added, lines removed, against HEAD, untracked files as
/// the review has them. With no HEAD yet (a fresh repository), only untracked
/// files.
fn diff_of(top: &Path) -> Option<Diff> {
    let (mut files, mut added, removed) = git(top, DIFF_STAT).map(|s| parse_shortstat(&s)).unwrap_or_default();
    let mut budget = UNTRACKED_READ;
    let (ok, others) = run(top, UNTRACKED)?;
    if !ok {
        return None;
    }
    for path in others.split('\0').filter(|p| !p.is_empty()) {
        files += 1;
        let full = top.join(path);
        let len = std::fs::metadata(&full).map_or(0, |m| m.len());
        if len <= budget {
            budget -= len;
            added += crate::review::untracked_added(&full);
        }
    }
    Some((files, added, removed))
}

pub fn parse_shortstat(s: &str) -> Diff {
    let mut r = (0, 0, 0);
    for part in s.split(',') {
        let part = part.trim();
        let n: u32 = part.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0);
        if part.contains("file") {
            r.0 = n;
        } else if part.contains("insertion") {
            r.1 = n;
        } else if part.contains("deletion") {
            r.2 = n;
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    #[test]
    fn git_shortstat() {
        assert_eq!(parse_shortstat(" 3 files changed, 10 insertions(+), 2 deletions(-)"), (3, 10, 2));
        assert_eq!(parse_shortstat(" 1 file changed, 1 insertion(+)"), (1, 1, 0));
        assert_eq!(parse_shortstat(" 1 file changed, 4 deletions(-)"), (1, 0, 4));
        assert_eq!(parse_shortstat(""), (0, 0, 0));
    }

    #[test]
    fn the_diff_stat_counts_like_git_diff_but_never_writes_the_index() {
        let dir = std::env::temp_dir().join(format!("trix-test-diffstat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q"]);
        for f in ["touched", "edited", "moved"] {
            std::fs::write(dir.join(f), "1\n2\n3\n").unwrap();
        }
        run(&["add", "."]);
        run(&["commit", "-q", "--no-verify", "-m", "init"]);
        // What an agent at work leaves: a file rewritten as it was (only its
        // stat differs, which is what makes `git diff` refresh the index),
        // one edited, one renamed.
        let later = std::time::SystemTime::now() + Duration::from_secs(10);
        std::fs::File::options().write(true).open(dir.join("touched")).unwrap().set_modified(later).unwrap();
        std::fs::write(dir.join("edited"), "1\n2\n3\n4\n").unwrap();
        run(&["mv", "moved", "renamed"]);
        let index = dir.join(".git/index");
        let before = std::fs::metadata(&index).and_then(|m| m.modified()).unwrap();

        let stat = git(&dir, DIFF_STAT).expect("diff-index runs");
        assert_eq!(parse_shortstat(&stat), (2, 1, 0), "the edit, and the rename as one file: {stat}");
        assert_eq!(std::fs::metadata(&index).and_then(|m| m.modified()).unwrap(), before, "the index is left alone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Its submodules' index too: a touched file in one is enough for a plain
    /// `diff-index` to take that index's lock and write it.
    #[test]
    fn the_diff_stat_never_writes_a_submodules_index() {
        let dir = std::env::temp_dir().join(format!("trix-test-subindex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let git = |at: &str, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.join(at))
                .args(["-c", "protocol.file.allow=always", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git("src", &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("src/f"), "1\n").unwrap();
        git("src", &["add", "-A"]);
        git("src", &["commit", "-qm", "x"]);
        std::fs::create_dir(dir.join("r")).unwrap();
        git("r", &["init", "-q", "-b", "main"]);
        git("r", &["submodule", "add", "-q", dir.join("src").to_str().unwrap(), "sub"]);
        git("r", &["commit", "-qam", "sub"]);
        let index = dir.join("r/.git/modules/sub/index");
        let state = || (std::fs::read(&index).unwrap(), std::fs::metadata(&index).unwrap().modified().unwrap());
        // Same content, other times: what makes `git status` refresh the index.
        let touch = |secs| {
            let t = std::time::SystemTime::now() + std::time::Duration::from_secs(secs);
            std::fs::File::options().write(true).open(dir.join("r/sub/f")).unwrap().set_modified(t).unwrap();
        };
        touch(10);
        let before = state();
        assert_eq!(look(&dir.join("r")).1, Some((0, 0, 0)));
        crate::review::load(&dir.join("r")).expect("a review of it");
        assert!(state() == before, "a look and a review leave the submodule's index alone");
        // It can tell: without the flag, diff-index writes it.
        touch(20);
        git("r", &["diff-index", "-M", "--shortstat", "HEAD"]);
        assert!(state() != before, "the control");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cards_diff_counts_new_files_as_the_review_does() {
        let dir = std::env::temp_dir().join(format!("trix-test-carddiff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join("new.rs"), "a\nb\nc\n").unwrap();
        assert_eq!(diff_of(&dir), Some((1, 3, 0)), "no HEAD yet: the untracked file alone");

        std::fs::write(dir.join(".gitignore"), "ignored/\n").unwrap();
        std::fs::write(dir.join("kept"), "1\n2\n").unwrap();
        run(&["add", ".gitignore", "kept"]);
        run(&["commit", "-q", "--no-verify", "-m", "init"]);
        std::fs::write(dir.join("kept"), "1\n").unwrap();
        std::fs::write(dir.join("sub/deep.txt"), "x\ny").unwrap();
        std::fs::write(dir.join("blob.bin"), [1, 0, 2]).unwrap();
        std::fs::create_dir_all(dir.join("ignored")).unwrap();
        std::fs::write(dir.join("ignored/out.log"), "1\n2\n3\n4\n").unwrap();

        let want = (4, 5, 1);
        assert_eq!(look(&dir).1, Some(want), "the edit, new.rs, sub/deep.txt and blob.bin (no lines); not what's ignored");
        assert_eq!(look(&dir.join("sub")).1, Some(want), "the whole repository's, from a folder in it");
        let (files, _) = crate::review::load(&dir).unwrap();
        let review = files.iter().fold((files.len() as u32, 0, 0), |(n, a, r), f| (n, a + f.added, r + f.removed));
        assert_eq!(review, want, "what the review shows");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scratch folder with repositories in it.
    struct Lab(PathBuf);

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Lab {
        fn new(name: &str) -> Lab {
            let dir = std::env::temp_dir().join(format!("trix-test-look-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Lab(dir.canonicalize().unwrap())
        }

        fn at(&self, p: &str) -> PathBuf {
            self.0.join(p)
        }

        fn write(&self, p: &str, text: &str) {
            let p = self.at(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }

        /// git in `dir`, and whether it did it.
        fn git(&self, dir: &str, args: &[&str]) -> bool {
            let set = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "protocol.file.allow=always", "-c", "core.hooksPath=/dev/null"];
            let mut cmd = Command::new("git");
            cmd.arg("-C").arg(self.at(dir)).args(set).args(args).stdout(Stdio::null()).stderr(Stdio::null());
            cmd.status().is_ok_and(|s| s.success())
        }

        /// A repository with a commit.
        fn repo(&self, dir: &str) {
            self.write(&format!("{dir}/a.txt"), "1\n2\n3\n");
            self.write(&format!("{dir}/in/b.txt"), "1\n");
            assert!(self.git(dir, &["init", "-q", "-b", "main"]) && self.git(dir, &["add", "-A"]) && self.git(dir, &["commit", "-qm", "x"]), "a repository in {dir}");
        }
    }

    /// Processes `f` started.
    fn runs<T>(f: impl FnOnce() -> T) -> (u32, T) {
        let before = RUNS.with(|n| n.get());
        let t = f();
        (RUNS.with(|n| n.get()) - before, t)
    }

    /// What a look was before it asked git for all of it in one process, as it
    /// was written: main's own code.
    /// (But for the trim that cost the first file's name a leading space.)
    fn before(dir: &Path) -> GitInfo {
        let run = |dir: &Path, args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(dir).args(args).stderr(Stdio::null()).output().ok()?;
            out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let git = |dir: &Path, args: &[&str]| run(dir, args).map(|s| s.trim().to_string());
        let diff_of = |dir: &Path| {
            let top = PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?);
            let (mut files, mut added, removed) = git(&top, &["diff-index", "-M", "--shortstat", "HEAD"]).map(|s| parse_shortstat(&s)).unwrap_or_default();
            let mut budget = 4 << 20;
            for path in run(&top, &["ls-files", "--others", "--exclude-standard", "-z"])?.split('\0').filter(|p| !p.is_empty()) {
                files += 1;
                let full = top.join(path);
                let len = std::fs::metadata(&full).map_or(0, |m| m.len());
                if len <= budget {
                    budget -= len;
                    added += crate::review::untracked_added(&full);
                }
            }
            Some((files, added, removed))
        };
        let branch = git(dir, &["branch", "--show-current"]).filter(|b| !b.is_empty()).or_else(|| git(dir, &["rev-parse", "--short", "HEAD"]));
        let diff = branch.as_ref().and_then(|_| diff_of(dir));
        (branch, diff)
    }

    /// A look sees what it did before, whichever way it goes about it.
    #[track_caller]
    fn same(dir: &Path, what: &str) -> GitInfo {
        let want = before(dir);
        assert_eq!(look(dir), want, "{what}");
        assert_eq!(whole(dir), want, "{what}, all of it from git");
        want
    }

    #[test]
    fn a_look_starts_few_processes() {
        let lab = Lab::new("runs");
        std::fs::create_dir_all(lab.at("plain/in")).unwrap();
        // The temp folder could be in a repository: then it isn't none.
        if before(&lab.at("plain/in")) == (None, None) {
            assert_eq!(runs(|| look(&lab.at("plain/in"))), (1, (None, None)), "no repository: git says so");
        }
        lab.repo("r");
        let r = lab.at("r");
        let main = |diff| (Some("main".to_string()), Some(diff));
        assert_eq!(runs(|| whole(&r)).0, 4, "what it was");
        assert_eq!(runs(|| look(&r)), (3, main((0, 0, 0))), "nothing changed");
        assert_eq!(runs(|| look(&lab.at("r/in"))), (3, main((0, 0, 0))), "from a folder in it");
        lab.write("r/new.txt", "x\n");
        lab.write("r/a.txt", "1\n");
        assert_eq!(runs(|| look(&r)), (3, main((2, 1, 2))), "an edit and a new file");
        assert_eq!(runs(|| look(&lab.at("r/in"))), (3, main((2, 1, 2))), "and from a folder in it");
        assert!(lab.git("r", &["worktree", "add", "-q", "../w", "-b", "worktree=x"]));
        assert_eq!(runs(|| look(&lab.at("w"))).0, 3, "a worktree is a folder like any other");
        assert!(lab.git("r", &["config", "extensions.worktreeConfig", "true"]) && lab.git("r", &["config", "branch.worktree.remote", "x"]));
        assert_eq!(runs(|| look(&lab.at("w"))).0, 3, "a config that only speaks of worktrees");
        assert!(lab.git("r", &["checkout", "-qf", "--detach"]));
        assert_eq!(runs(|| look(&r)).0, 4, "detached: its commit's short name is git's to say");
    }

    /// The look a child process makes, with variables of its own: the ones a
    /// git hook or an agent's shell may have left.
    #[test]
    fn a_look_under_a_variable_is_as_before() {
        let Some(dir) = std::env::var_os("TRIX_TEST_LOOK_DIR") else { return };
        let dir = Path::new(&dir);
        assert_eq!(look(dir), before(dir));
    }

    #[test]
    fn a_look_agrees_whatever_the_environment() {
        let lab = Lab::new("env");
        lab.repo("r");
        lab.write("r/a.txt", "changed\n");
        lab.write("r/u.txt", "x\n");
        lab.repo("other");
        lab.write("other/new.txt", "x\n");
        std::fs::create_dir_all(lab.at("plain")).unwrap();
        let there = |p: &str| lab.at(p).display().to_string();
        let sets: Vec<(&str, String)> = vec![
            ("GIT_LITERAL_PATHSPECS", "1".into()),
            ("GIT_GLOB_PATHSPECS", "1".into()),
            ("GIT_NOGLOB_PATHSPECS", "1".into()),
            ("GIT_ICASE_PATHSPECS", "1".into()),
            ("GIT_DIR", there("other/.git")),
            ("GIT_WORK_TREE", there("other")),
            ("GIT_COMMON_DIR", there("other/.git")),
            ("GIT_OBJECT_DIRECTORY", there("other/.git/objects")),
            ("GIT_INDEX_FILE", there("other/.git/index")),
            ("GIT_REFERENCE_BACKEND", format!("files://{}", there("other/.git"))),
            ("GIT_CEILING_DIRECTORIES", there("r")),
            ("GIT_DISCOVERY_ACROSS_FILESYSTEM", "1".into()),
            ("GIT_CONFIG_GLOBAL", "/dev/null".into()),
            ("GIT_OPTIONAL_LOCKS", "1".into()),
        ];
        for (var, value) in sets {
            for sub in ["r", "r/in", "other", "plain"] {
                let dir = lab.at(sub);
                let out = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "look::tests::a_look_under_a_variable_is_as_before", "--test-threads=1"])
                    .env(var, &value)
                    .env("TRIX_TEST_LOOK_DIR", &dir)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{var}={value} at {sub}: {}", String::from_utf8_lossy(&out.stdout));
            }
        }
    }

    #[test]
    fn a_look_never_writes_the_index() {
        for cache in ["false", "true"] {
            let lab = Lab::new(&format!("index-{cache}"));
            lab.repo("r");
            assert!(lab.git("r", &["config", "core.untrackedCache", cache]));
            let touch = |secs| {
                let t = SystemTime::now() + Duration::from_secs(secs);
                std::fs::File::options().write(true).open(lab.at("r/a.txt")).unwrap().set_modified(t).unwrap();
            };
            touch(10);
            lab.write("r/new/u.txt", "x\n");
            let index = || {
                let m = std::fs::metadata(lab.at("r/.git/index")).unwrap();
                (std::os::unix::fs::MetadataExt::ino(&m), m.modified().unwrap(), std::fs::read(lab.at("r/.git/index")).unwrap())
            };
            let before = index();
            for _ in 0..3 {
                assert_eq!(look(&lab.at("r")).1, Some((1, 1, 0)));
            }
            lab.write("r/in/b.txt", "2\n");
            for _ in 0..3 {
                assert_eq!(look(&lab.at("r")).1, Some((2, 2, 1)));
            }
            assert!(index() == before, "left alone");
            // With another git holding the lock, a look is the same.
            lab.write("r/.git/index.lock", "");
            assert_eq!(look(&lab.at("r")).1, Some((2, 2, 1)));
            assert_eq!(std::fs::read(lab.at("r/.git/index.lock")).unwrap(), b"");
            std::fs::remove_file(lab.at("r/.git/index.lock")).unwrap();
            // A plain status would have written it: this can tell.
            touch(20);
            assert!(lab.git("r", &["status"]));
            assert!(index() != before, "the control");
        }
    }

    #[test]
    fn a_folder_starts_and_stops_being_a_repository() {
        let lab = Lab::new("comes");
        let (out, inner) = (lab.at("r"), lab.at("r/in"));
        std::fs::create_dir_all(&inner).unwrap();
        same(&inner, "no repository");
        lab.repo("r");
        assert_eq!(same(&inner, "it's in one").0.as_deref(), Some("main"));
        lab.repo("r/in");
        assert!(lab.git("r/in", &["checkout", "-qb", "nested"]));
        assert_eq!(same(&inner, "it's one itself").0.as_deref(), Some("nested"));
        same(&out, "with one in it");
        std::fs::rename(lab.at("r/in/.git"), lab.at("away")).unwrap();
        assert_eq!(same(&inner, "not anymore").0.as_deref(), Some("main"));
        std::fs::create_dir(lab.at("r/in/.git")).unwrap();
        assert_eq!(same(&inner, "an empty .git, which git looks past").0.as_deref(), Some("main"));
        std::fs::remove_dir(lab.at("r/in/.git")).unwrap();
        lab.write("r/in/.git", "gitdir: ../../away\n");
        assert_eq!(same(&inner, "a .git file").0.as_deref(), Some("nested"));
        lab.write("r/in/.git", "gitdir: nowhere\n");
        same(&inner, "a .git file that leads nowhere");
        lab.write("r/in/.git", "nothing like it\n");
        same(&inner, "a .git file that isn't one");
        std::fs::remove_file(lab.at("r/in/.git")).unwrap();
        std::fs::rename(lab.at("away"), lab.at("r/in/.git")).unwrap();
        assert_eq!(same(&inner, "its own again").0.as_deref(), Some("nested"));
        for part in ["objects", "refs", "HEAD"] {
            std::fs::rename(lab.at("r/in/.git").join(part), lab.at("part")).unwrap();
            assert_eq!(same(&inner, &format!("without its {part}")).0.as_deref(), Some("main"));
            std::fs::rename(lab.at("part"), lab.at("r/in/.git").join(part)).unwrap();
            assert_eq!(same(&inner, &format!("with its {part}")).0.as_deref(), Some("nested"));
        }
        std::fs::remove_dir_all(&inner).unwrap();
        assert_eq!(same(&inner, "no folder"), (None, None));
        std::fs::rename(lab.at("r/.git"), lab.at("r/gone")).unwrap();
        same(&out, "no repository again");
        std::fs::rename(lab.at("r/gone"), lab.at("r/.git")).unwrap();
        std::os::unix::fs::symlink(lab.at("r"), lab.at("link")).unwrap();
        same(&lab.at("link"), "through a link");
        std::fs::remove_file(lab.at("link")).unwrap();
        lab.repo("other");
        assert!(lab.git("other", &["checkout", "-qb", "elsewhere"]));
        std::os::unix::fs::symlink(lab.at("other/in"), lab.at("link")).unwrap();
        assert_eq!(same(&lab.at("link"), "the link leads elsewhere").0.as_deref(), Some("elsewhere"));
        same(&lab.at("other/.git"), "inside a .git");
        same(&lab.at("other/.git/refs"), "further inside");
        lab.write("r/more.txt", "1\n2\n3\n");
        same(&lab.at("other"), "its files are here");
        assert!(lab.git("other", &["config", "core.worktree", lab.at("r").to_str().unwrap()]));
        same(&lab.at("other"), "its files are elsewhere");
        assert!(lab.git("other", &["config", "--unset", "core.worktree"]));
        let config = std::fs::read_to_string(lab.at("other/.git/config")).unwrap();
        lab.write("other/.git/config", &format!("{config}[core] WorkTree={}\n", lab.at("r").display()));
        same(&lab.at("other"), "elsewhere, in one line with its section");
        lab.write("other/.git/config", &format!("{config}[extensions]\nworktreeConfig = true\n"));
        lab.write("other/.git/config.worktree", &format!("[core]\nworktree = {}\n", lab.at("r").display()));
        same(&lab.at("other"), "elsewhere, in the worktree's own config");
        std::fs::remove_file(lab.at("other/.git/config.worktree")).unwrap();
        lab.write("other/.git/config", &config.replace("repositoryformatversion = 0", "repositoryformatversion = 99"));
        assert_eq!(same(&lab.at("other"), "a format git doesn't know"), (None, None));
        lab.write("other/.git/config", &config);
        same(&lab.at("other"), "and here again");
        assert!(lab.git("other", &["init", "-q", "--bare", "../bare"]));
        same(&lab.at("bare"), "a bare one");
        assert!(lab.git("other", &["config", "core.bare", "true"]));
        same(&lab.at("other"), "it says it's bare");
    }

    #[test]
    fn the_branch_is_what_git_calls_it() {
        let lab = Lab::new("branch");
        let r = lab.at("r");
        std::fs::create_dir_all(&r).unwrap();
        assert!(lab.git("r", &["init", "-q", "-b", "first"]));
        assert_eq!(same(&r, "no HEAD yet"), (Some("first".into()), Some((0, 0, 0))));
        lab.write("r/n", "x\n");
        assert_eq!(same(&r, "no HEAD yet, a file").1, Some((1, 1, 0)));
        assert!(lab.git("r", &["add", "n"]));
        assert_eq!(same(&r, "no HEAD yet, staged").1, Some((0, 0, 0)));
        assert!(lab.git("r", &["commit", "-qm", "x"]));
        for b in ["trix/a-b", "é/ü", "a.b", "v1.0/x_y", "(detached)", "HEAD2", "x@y"] {
            assert!(lab.git("r", &["checkout", "-qb", b]), "{b}");
            assert_eq!(same(&r, b).0.as_deref(), Some(b));
        }
        assert!(lab.git("r", &["pack-refs", "--all"]));
        assert_eq!(same(&r, "packed").0.as_deref(), Some("x@y"));
        assert!(lab.git("r", &["symbolic-ref", "refs/heads/alias", "refs/heads/first"]));
        assert!(lab.git("r", &["symbolic-ref", "HEAD", "refs/heads/alias"]));
        same(&r, "a branch that stands for another");
        // Its file is as long as a commit's hash.
        let long = "a-name-of-24-characters-";
        assert!(lab.git("r", &["branch", long]) && lab.git("r", &["symbolic-ref", "refs/heads/alias", &format!("refs/heads/{long}")]));
        assert_eq!(std::fs::read(lab.at("r/.git/refs/heads/alias")).unwrap().trim_ascii().len(), 40);
        same(&r, "for one with that name");
        assert!(lab.git("r", &["symbolic-ref", "HEAD", "refs/elsewhere/x"]));
        same(&r, "not a branch");
        assert!(lab.git("r", &["symbolic-ref", "HEAD", "refs/heads/first"]));
        assert!(lab.git("r", &["checkout", "-q", "--detach"]));
        assert_eq!(same(&r, "detached").0.map(|b| b.len() >= 7), Some(true));
        assert!(lab.git("r", &["checkout", "-q", "first"]));
        assert!(lab.git("r", &["worktree", "add", "-q", "../w", "-b", "wt"]));
        lab.write("w/n", "x\ny\n");
        assert_eq!(same(&lab.at("w"), "a worktree"), (Some("wt".into()), Some((1, 1, 0))));
        std::fs::create_dir(lab.at("w/deep")).unwrap();
        same(&lab.at("w/deep"), "a folder in it");
        assert!(lab.git("r", &["worktree", "remove", "--force", "../w"]));
        same(&lab.at("w"), "removed");
        for (name, head) in [("empty", ""), ("cut short", "ref: refs/heads/"), ("odd", "ref: refs/heads/a..b\n"), ("hidden", "ref: refs/heads/.a\n"), ("a lock", "ref: refs/heads/a.lock\n"), ("spaced", "ref:   refs/heads/first \n"), ("no commit", "0123\n")] {
            let kept = std::fs::read(lab.at("r/.git/HEAD")).unwrap();
            std::fs::write(lab.at("r/.git/HEAD"), head).unwrap();
            same(&r, &format!("a HEAD that's {name}"));
            std::fs::write(lab.at("r/.git/HEAD"), kept).unwrap();
        }
        assert!(lab.git("r", &["sparse-checkout", "set", "in"]));
        lab.write("r/in/b.txt", "changed\n");
        lab.write("r/out-of-it/u.txt", "x\n");
        same(&r, "a sparse checkout");
        same(&lab.at("r/out-of-it"), "from outside its cone");
        // Only newer gits have it.
        std::fs::create_dir(lab.at("t")).unwrap();
        if lab.git("t", &["init", "-q", "-b", "tab", "--ref-format=reftable"]) {
            lab.write("t/n", "x\n");
            assert_eq!(same(&lab.at("t"), "a reftable").0.as_deref(), Some("tab"));
        }
    }

    /// A branch name that ends in space git takes for part of it, and a folder
    /// that does: `trim` takes it off, as before.
    #[test]
    fn unicode_space_is_taken_off_as_before() {
        let lab = Lab::new("space");
        lab.repo("r");
        for name in ["a\u{a0}", "\u{2003}b", "\u{a0}c\u{a0}"] {
            assert!(lab.git("r", &["branch", name]) && lab.git("r", &["symbolic-ref", "HEAD", &format!("refs/heads/{name}")]));
            assert_eq!(same(&lab.at("r"), name).0.as_deref(), Some(name.trim()), "{name:?}");
        }
        lab.repo("r ");
        lab.write("r /new.txt", "x\n");
        same(&lab.at("r "), "a folder whose name ends in a space");
    }

    /// A folder's name may hold a line end, and git prints it as it is. With
    /// another ref named HEAD it can't tell which one is meant: it prints no
    /// line for HEAD and calls that a success, so what's after the line end in
    /// the folder's name comes where HEAD's line would be.
    #[test]
    fn a_folders_name_is_never_read_as_its_branch() {
        let lab = Lab::new("lines");
        let refs = [None, Some("refs/tags/HEAD"), Some("refs/heads/HEAD"), Some("refs/HEAD"), Some("refs/remotes/HEAD"), Some("refs/remotes/HEAD/HEAD")];
        for (n, named) in refs.into_iter().enumerate() {
            for name in ["plain", "x\nHEAD", "x\nrefs/heads/y", "x\ny\nHEAD", "x\nHEAD\nrefs/heads/y", "x\n", "HEAD", "x\nrefs/heads", "x\ntrue"] {
                for detached in [false, true] {
                    let dir = format!("{n}{detached}/{name}");
                    lab.repo(&dir);
                    lab.write(&format!("{dir}/new.txt"), "x\n");
                    assert!(named.is_none_or(|r| lab.git(&dir, &["update-ref", r, "HEAD"])));
                    assert!(!detached || lab.git(&dir, &["checkout", "-q", "--detach"]));
                    let top = lab.at(&dir);
                    let (branch, diff) = same(&top, &format!("{dir:?} with {named:?}"));
                    same(&top.join("in"), &format!("{dir:?} with {named:?}, from a folder in it"));
                    if name != "x\n" {
                        assert_eq!(diff, Some((1, 1, 0)), "{dir:?} with {named:?}");
                    }
                    assert!(detached || branch.as_deref() == Some("main"), "{dir:?} with {named:?}");
                }
            }
        }
    }

    /// git's error is no diff, not an empty one.
    #[test]
    fn an_index_git_cannot_read_has_no_diff() {
        let lab = Lab::new("index-bad");
        lab.repo("r");
        std::fs::write(lab.at("r/.git/index"), "not an index").unwrap();
        assert_eq!(same(&lab.at("r"), "a corrupt index").1, None);
    }

    #[test]
    fn a_file_git_cannot_get_at_counts_as_it_did() {
        use std::os::unix::fs::PermissionsExt;
        let lab = Lab::new("shut");
        lab.repo("r");
        let (r, inside) = (lab.at("r"), lab.at("r/in"));
        same(&r, "open");
        for mode in [0o644, 0o000, 0o311] {
            std::fs::set_permissions(&inside, std::fs::Permissions::from_mode(mode)).unwrap();
            let (want, got) = (before(&r), look(&r));
            std::fs::set_permissions(&inside, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(got, want, "its folder is {mode:o}");
            same(&r, "open again");
        }
    }

    #[test]
    fn a_submodule_counts_as_git_counts_it() {
        let lab = Lab::new("sub");
        lab.repo("s");
        lab.repo("r");
        let r = lab.at("r");
        if !lab.git("r", &["submodule", "add", "-q", "../s", "sub"]) {
            return;
        }
        same(&r, "added");
        assert!(lab.git("r", &["commit", "-qm", "sub"]));
        same(&r, "clean");
        same(&lab.at("r/sub"), "the submodule itself");
        lab.write("r/sub/u.txt", "x\n");
        same(&r, "a new file in it");
        lab.write("r/sub/a.txt", "other\n");
        same(&r, "an edit in it");
        assert!(lab.git("r/sub", &["add", "-A"]) && lab.git("r/sub", &["commit", "-qm", "on"]));
        same(&r, "it moved on");
        lab.repo("r/embedded");
        same(&r, "a repository inside, untracked");
        assert!(lab.git("r", &["add", "embedded"]));
        same(&r, "and as a link");
    }

    /// The same as before whatever happens to a repository, in any order. The
    /// choices are the same every time; `TRIX_TEST_LOOKS` makes it more.
    #[test]
    fn a_look_agrees_with_git_whatever_happens() {
        let steps: u32 = std::env::var("TRIX_TEST_LOOKS").ok().and_then(|n| n.parse().ok()).unwrap_or(60);
        let lab = Lab::new("any");
        lab.repo("r");
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut pick = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for step in 0..steps {
            let file = format!("r/{}", ["a.txt", "in/b.txt", "c.txt", "in/d/e.txt", "in", " lead", "é.txt", "z.log"][pick(8) as usize]);
            let name = &file[2..];
            let what = pick(19);
            let did = match what {
                0..=3 => {
                    let p = lab.at(&file);
                    if p.is_dir() {
                        let _ = std::fs::remove_dir_all(&p);
                    }
                    let text: String = (0..pick(6)).map(|i| format!("{}\n", pick(4) + i)).collect();
                    let _ = std::fs::create_dir_all(p.parent().unwrap());
                    let _ = std::fs::write(&p, text);
                    "write"
                }
                4 => {
                    let _ = std::fs::remove_file(lab.at(&file));
                    "delete"
                }
                5 | 6 => {
                    lab.git("r", &["add", "-A"]);
                    "add all"
                }
                7 => {
                    lab.git("r", &["add", "-N", name]);
                    "intend to add"
                }
                8 | 9 => {
                    lab.git("r", &["commit", "-qam", "x"]);
                    "commit"
                }
                10 => {
                    lab.git("r", &["mv", name, &format!("m{}", pick(3))]);
                    "rename"
                }
                11 => {
                    lab.git("r", &["rm", "-q", "--cached", name]);
                    "untrack"
                }
                12 => {
                    lab.git("r", &["checkout", "-q", "-B", &format!("b{}", pick(3))]);
                    "branch"
                }
                13 => {
                    lab.git("r", &["checkout", "-q", "--detach"]);
                    "detach"
                }
                14 => {
                    lab.git("r", &["reset", "-q", ["--soft", "--mixed", "--hard"][pick(3) as usize], "HEAD~1"]);
                    "reset"
                }
                15 => {
                    std::fs::write(lab.at("r/.gitignore"), ["*.log\n", "in/\n", ""][pick(3) as usize]).unwrap();
                    "ignore"
                }
                16 => {
                    lab.git("r", &["merge", "-q", &format!("b{}", pick(3))]);
                    "merge"
                }
                17 => {
                    lab.git("r", &["config", "core.autocrlf", ["true", "false"][pick(2) as usize]]);
                    "line endings"
                }
                _ => {
                    let p = lab.at(&file);
                    if let Ok(m) = std::fs::metadata(&p).and_then(|m| if m.is_file() { Ok(m) } else { Err(std::io::ErrorKind::IsADirectory.into()) }) {
                        let mut mode = m.permissions();
                        std::os::unix::fs::PermissionsExt::set_mode(&mut mode, [0o644, 0o755][pick(2) as usize]);
                        let _ = std::fs::set_permissions(&p, mode);
                    }
                    "mode"
                }
            };
            // From its top, and from a folder in it while there is one.
            for dir in [lab.at("r"), lab.at("r/in")].iter().filter(|d| d.is_dir()) {
                assert_eq!(look(dir), before(dir), "step {step}: {did} {name:?}, seen from {dir:?}");
            }
        }
    }
}
