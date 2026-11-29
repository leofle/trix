//! What an agent's card shows of its folder's git: the branch, and the diff
//! against HEAD.
//!
//! It is looked up every few seconds for every folder, so what it costs is
//! mostly git processes started to hear that nothing changed. `whole` asks git
//! for each piece: four of them. `quick` finds the repository and reads the
//! branch from its files, and asks git only for what takes git: two. Nothing is
//! remembered from one look to the next, and wherever only git can tell (a
//! detached HEAD, a reftable, a `core.worktree`, anything odd) it's `whole`.
//!
//! Nothing here ever writes the index (see `DIFF_STAT`).

use std::path::Path;
use std::process::{Command, Stdio};

/// A folder's branch, and its diff against HEAD (files, insertions, deletions).
pub type GitInfo = (Option<String>, Option<Diff>);
type Diff = (u32, u32, u32);

/// The diff against HEAD, as `git diff HEAD --shortstat` counts it (renames
/// too), but read-only. `git diff` rewrites the index whenever files were
/// touched, so every few seconds it would hold `index.lock`, and an agent's
/// own `git add` or `git commit` landing then fails with "index.lock: File
/// exists". `GIT_OPTIONAL_LOCKS=0` doesn't stop it (git 2.56); plumbing
/// never writes the index.
pub const DIFF_STAT: &[&str] = &["diff-index", "-M", "--shortstat", "HEAD"];

/// The files git doesn't track yet, which `DIFF_STAT` never counts though the
/// review shows them: the whole repository's, named from the folder it's asked
/// in. Read-only too.
const UNTRACKED: &[&str] = &["ls-files", "--others", "--exclude-standard", "-z", ":/"];

/// How much of the untracked files is read for their lines on each look (it
/// comes every few seconds); past that they're counted, not read.
const UNTRACKED_READ: u64 = 4 << 20;

/// Variables that make git look somewhere else, or `:/` a name to it.
const ELSEWHERE: [&str; 4] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_LITERAL_PATHSPECS"];

#[cfg(test)]
thread_local! {
    /// How many git processes this thread has started.
    static RUNS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn output(dir: &Path, args: &[&str]) -> Option<String> {
    #[cfg(test)]
    RUNS.with(|n| n.set(n.get() + 1));
    let out = Command::new("git").arg("-C").arg(dir).args(args).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn git(dir: &Path, args: &[&str]) -> Option<String> {
    output(dir, args).map(|s| s.trim().to_string())
}

/// What `dir`'s card shows.
pub fn look(dir: &Path) -> GitInfo {
    quick(dir, |v| std::env::var_os(v).is_some()).unwrap_or_else(|| whole(dir))
}

/// All of it from git.
fn whole(dir: &Path) -> GitInfo {
    let branch = git(dir, &["branch", "--show-current"]).filter(|b| !b.is_empty()).or_else(|| git(dir, &["rev-parse", "--short", "HEAD"]));
    let top = branch.as_ref().and_then(|_| git(dir, &["rev-parse", "--show-toplevel"]));
    let diff = top.and_then(|top| diff_of(Path::new(&top)));
    (branch, diff)
}

/// The same, or None when only git can say. `set` tells which environment
/// variables are.
fn quick(dir: &Path, set: impl Fn(&str) -> bool) -> Option<GitInfo> {
    if ELSEWHERE.iter().any(|v| set(v)) {
        return None;
    }
    let Some(branch) = branch_of(dir)? else { return Some((None, None)) };
    Some((Some(branch), Some(diff_of(dir)?)))
}

/// What an agent's card shows for the repository `dir` is in: files changed,
/// lines added, lines removed, against HEAD, untracked files as the review
/// has them. With no HEAD yet (a fresh repository), only untracked files.
fn diff_of(dir: &Path) -> Option<Diff> {
    let (mut files, mut added, removed) = git(dir, DIFF_STAT).map(|s| parse_shortstat(&s)).unwrap_or_default();
    let mut budget = UNTRACKED_READ;
    for path in output(dir, UNTRACKED)?.split('\0').filter(|p| !p.is_empty()) {
        files += 1;
        let full = dir.join(path);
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

/// The branch of the repository `dir` is in, read from its files: None when
/// only git can say, Some(None) when it's in none.
fn branch_of(dir: &Path) -> Option<Option<String>> {
    // git goes by the real path, so a link's parents aren't its own.
    let dir = dir.canonicalize().ok()?;
    for top in dir.ancestors() {
        match read(&top.join(".git"))? {
            // The inside of a `.git`, or a bare repository.
            Found::Nothing if !matches!(read(&top.join("HEAD"))?, Found::Nothing) => return None,
            Found::Nothing => {}
            Found::Dir => return head_of(&top.join(".git")).map(Some),
            // A worktree's or a submodule's.
            Found::Text(at) => return head_of(&top.join(at.strip_prefix("gitdir: ")?)).map(Some),
        }
    }
    Some(None)
}

/// The branch HEAD is on, in the repository (or the worktree's part of it) at
/// `git`: None when only git can say, which may not even take it for one.
fn head_of(git: &Path) -> Option<String> {
    let common = match read(&git.join("commondir"))? {
        Found::Nothing => git.to_path_buf(),
        Found::Text(at) => git.join(at),
        Found::Dir => return None,
    };
    // Without these it's none, and git looks further up.
    if !common.join("objects").is_dir() || !common.join("refs").is_dir() {
        return None;
    }
    // Its files may be elsewhere (`core.worktree`), and `dir` outside them.
    let moves = |line: &str| {
        let line = line.trim_start();
        let key = if line.starts_with('[') { line.split_once(']').map_or("", |(_, k)| k) } else { line };
        key.split('=').next().is_some_and(|k| k.trim().eq_ignore_ascii_case("worktree"))
    };
    for config in [common.join("config"), git.join("config.worktree")] {
        if matches!(read(&config)?, Found::Text(c) if c.lines().any(moves)) {
            return None;
        }
    }
    let Found::Text(head) = read(&git.join("HEAD"))? else { return None };
    let branch = head.strip_prefix("ref: refs/heads/")?;
    // A name git wouldn't have. `.invalid` is what a reftable's HEAD says, too.
    let odd = |part: &str| part.is_empty() || part.starts_with('.') || part.ends_with('.') || part.ends_with(".lock");
    if branch.contains("..") || branch.contains("@{") || branch.contains(|c: char| c.is_control() || " ~^:?*[\\".contains(c)) || branch.split('/').any(odd) {
        return None;
    }
    // A branch can stand for another one, whose name git gives then.
    match read(&common.join("refs/heads").join(branch))? {
        Found::Nothing => Some(branch.to_string()),
        Found::Text(oid) if [40, 64].contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit()) => Some(branch.to_string()),
        _ => None,
    }
}

enum Found {
    Nothing,
    Dir,
    /// A file, without its line end.
    Text(String),
}

/// What is at `path`, unless it can't be told, or is a link, or is something
/// that reading could wait on.
fn read(path: &Path) -> Option<Found> {
    let meta = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Found::Nothing),
        Err(_) => return None,
    };
    if meta.is_dir() {
        return Some(Found::Dir);
    }
    if !meta.is_file() {
        return None;
    }
    Some(Found::Text(std::fs::read_to_string(path).ok()?.trim_end_matches(['\r', '\n']).to_string()))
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
        assert_eq!(diff_of(&dir), Some(want), "the edit, new.rs, sub/deep.txt and blob.bin (no lines); not what's ignored");
        assert_eq!(diff_of(&dir.join("sub")), Some(want), "the whole repository's, from a folder in it");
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

    /// What a look was before there was a `quick` one, as it was written.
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
            assert_eq!(runs(|| look(&lab.at("plain/in"))), (0, (None, None)), "no repository");
        }
        lab.repo("r");
        let r = lab.at("r");
        let main = |diff| (Some("main".to_string()), Some(diff));
        assert_eq!(runs(|| whole(&r)).0, 4, "what it was");
        assert!(ELSEWHERE.iter().all(|v| quick(&r, |set| set == *v).is_none()) && quick(&r, |_| false).is_some(), "git is told to look elsewhere");
        assert_eq!(runs(|| look(&r)), (2, main((0, 0, 0))), "nothing changed");
        assert_eq!(runs(|| look(&lab.at("r/in"))), (2, main((0, 0, 0))), "from a folder in it");
        lab.write("r/new.txt", "x\n");
        lab.write("r/a.txt", "1\n");
        assert_eq!(runs(|| look(&r)), (2, main((2, 1, 2))), "an edit and a new file");
        assert_eq!(runs(|| look(&lab.at("r/in"))), (2, main((2, 1, 2))), "and from a folder in it");
        assert!(lab.git("r", &["worktree", "add", "-q", "../w", "-b", "worktree=x"]));
        assert_eq!(runs(|| look(&lab.at("w"))).0, 2, "a worktree is a folder like any other");
        assert!(lab.git("r", &["config", "extensions.worktreeConfig", "true"]) && lab.git("r", &["config", "branch.worktree.remote", "x"]));
        assert_eq!(runs(|| look(&lab.at("w"))).0, 2, "a config that only speaks of worktrees");
        assert!(lab.git("r", &["checkout", "-qf", "--detach"]));
        assert_eq!(runs(|| look(&r)).0, 5, "detached: its commit's short name is git's to say");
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

    /// Reading a pipe would wait for a writer that never comes, and the
    /// watcher with it.
    #[test]
    fn a_pipe_where_git_would_be_never_holds_up_a_look() {
        let lab = Lab::new("pipe");
        for at in [".git", "HEAD", ".git/HEAD", ".git/config", ".git/commondir", ".git/refs/heads/main"] {
            let dir = lab.at("p").join(at.replace('/', "-"));
            lab.write(&format!("p/{}/.git/objects/x", at.replace('/', "-")), "");
            let pipe = dir.join(at);
            if !at.starts_with(".git/") {
                std::fs::remove_dir_all(dir.join(".git")).unwrap();
            } else {
                std::fs::create_dir_all(dir.join(".git/refs/heads")).unwrap();
                std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
            }
            let _ = std::fs::remove_file(&pipe);
            if !Command::new("mkfifo").arg(&pipe).status().is_ok_and(|s| s.success()) {
                eprintln!("no mkfifo here");
                return;
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let d = dir.clone();
            std::thread::spawn(move || tx.send(quick(&d, |_| false)));
            assert!(rx.recv_timeout(Duration::from_secs(10)).is_ok(), "{at} is a pipe, and the look waits on it");
        }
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
