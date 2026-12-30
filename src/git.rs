//! Minimal git helpers; nothing here is destructive (cleanup.rs owns the removals).

use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

pub fn run(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// A unified diff of two texts, from `git diff --no-index` on private copies named `from_name`
/// and `to_name`, so no repo config, attribute or external diff driver applies.
pub fn unified_diff(from_name: &str, from: &str, to_name: &str, to: &str) -> Result<String> {
    let dir = tempfile::tempdir().context("creating a temp dir for the diff")?;
    std::fs::write(dir.path().join(from_name), from)?;
    std::fs::write(dir.path().join(to_name), to)?;
    let out = Command::new("git")
        .current_dir(dir.path())
        .args([
            "diff",
            "--no-index",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-prefix",
            "--",
            from_name,
            to_name,
        ])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_EXTERNAL_DIFF")
        .output()
        .context("running git diff")?;
    match out.status.code() {
        Some(0 | 1) => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        _ => bail!(
            "git diff failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Runs git and returns whether it exited 0, with stdout; errors only if git cannot run.
pub fn run_status(dir: &Path, args: &[&str]) -> Result<(bool, String)> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_owned(),
    ))
}

fn try_run(dir: &Path, args: &[&str]) -> Option<String> {
    run(dir, args).ok().filter(|s| !s.is_empty())
}

/// The main checkout of the repo containing `dir`.
pub fn repo_root(dir: &Path) -> Result<String> {
    let common = run(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = Path::new(&common);
    let root = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().context("git dir has no parent")?
    } else {
        common
    };
    Ok(root.to_string_lossy().into_owned())
}

pub fn toplevel(dir: &Path) -> Option<String> {
    try_run(dir, &["rev-parse", "--show-toplevel"])
}

pub fn origin_url(dir: &Path) -> Option<String> {
    try_run(dir, &["remote", "get-url", "origin"])
}

/// origin's HEAD branch, else the first of main/master that exists locally.
pub fn default_base(dir: &Path) -> Option<String> {
    if let Some(h) = try_run(
        dir,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        return Some(h.strip_prefix("origin/").unwrap_or(&h).to_owned());
    }
    ["main", "master"]
        .into_iter()
        .find(|b| ref_exists(dir, &format!("refs/heads/{b}")))
        .map(str::to_owned)
}

/// Whether origin positively reports no branch `name`: `git ls-remote --exit-code` exits 2.
/// A network error, a timeout or any other failure is `false`, so it never reads as "missing".
pub fn origin_lacks_branch(dir: &Path, name: &str, deadline: Instant) -> bool {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(["ls-remote", "--exit-code", "--heads", "origin"])
        .arg(format!("refs/heads/{name}"))
        .env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    output_by(&mut cmd, Some(deadline)).is_ok_and(|o| o.status.code() == Some(2))
}

/// Whether commit `ancestor` is reachable from `of`; a commit the repo does not have is not.
pub fn is_ancestor(dir: &Path, ancestor: &str, of: &str) -> Result<bool> {
    Ok(run_status(
        dir,
        &[
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            ancestor,
            of,
        ],
    )?
    .0)
}

/// One registration from `git worktree list`, joined to git's own admin directory name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Worktree {
    /// The path as git lists it; worker-chosen, so escape it before printing.
    pub path: String,
    pub head: Option<String>,
    /// The full ref checked out; `None` when detached or bare.
    pub branch: Option<String>,
    pub bare: bool,
    /// The lock reason, empty when git gave none.
    pub locked: Option<String>,
    /// Why git calls the registration prunable (its directory is gone).
    pub prunable: Option<String>,
    /// The directory name under `<common>/worktrees/`; `None` for the main worktree.
    pub admin: Option<String>,
}

/// The creation entry of a registration's HEAD reflog: its first line and the second it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    pub line: String,
    pub time: i64,
}

/// `git <args>` in `dir`, stdout untrimmed; fails on a nonzero exit.
fn run_raw(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// The repo's common git directory, absolute.
pub fn git_common_dir(repo: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(run(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?))
}

/// Every worktree of the repo at `repo`, from `git worktree list --porcelain -z`, so a newline
/// in a path cannot start a field of its own. Each linked one carries the name of its admin
/// directory, read from git's own `gitdir` files and never from the worktree.
pub fn worktree_list(repo: &Path) -> Result<Vec<Worktree>> {
    let raw = run_raw(repo, &["worktree", "list", "--porcelain", "-z"])?;
    let mut out: Vec<Worktree> = Vec::new();
    let mut cur: Option<Worktree> = None;
    for field in raw.split(|b| *b == 0) {
        let text = String::from_utf8_lossy(field);
        if text.is_empty() {
            out.extend(cur.take());
            continue;
        }
        if let Some(p) = text.strip_prefix("worktree ") {
            out.extend(cur.take());
            cur = Some(Worktree {
                path: p.to_owned(),
                ..Worktree::default()
            });
            continue;
        }
        let Some(w) = cur.as_mut() else { continue };
        if let Some(h) = text.strip_prefix("HEAD ") {
            w.head = Some(h.to_owned());
        } else if let Some(b) = text.strip_prefix("branch ") {
            w.branch = Some(b.to_owned());
        } else if text == "bare" {
            w.bare = true;
        } else if text == "locked" || text.starts_with("locked ") {
            w.locked = Some(text.strip_prefix("locked ").unwrap_or("").to_owned());
        } else if text == "prunable" || text.starts_with("prunable ") {
            w.prunable = Some(text.strip_prefix("prunable ").unwrap_or("").to_owned());
        }
    }
    out.extend(cur.take());
    let admins = admin_dirs(&git_common_dir(repo)?);
    for w in &mut out {
        w.admin = admins
            .iter()
            .find(|(_, p)| *p == w.path)
            .map(|(name, _)| name.clone());
    }
    Ok(out)
}

/// `p` with `.` and `..` resolved lexically; git writes a relative `gitdir` under
/// `worktree.useRelativePaths`.
fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `(admin name, worktree path)` for each directory under `<common>/worktrees/`, from its
/// `gitdir` file with the trailing `/.git` dropped.
fn admin_dirs(common: &Path) -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(common.join("worktrees")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(e.path().join("gitdir")) else {
            continue;
        };
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let dir = text.strip_suffix("/.git").unwrap_or(text);
        let path = if Path::new(dir).is_absolute() {
            dir.to_owned()
        } else {
            lexical(&e.path().join(dir)).to_string_lossy().into_owned()
        };
        out.push((name, path));
    }
    out
}

/// The first line of the HEAD reflog of linked worktree `admin`: the zero-to-HEAD entry git
/// writes when it creates the registration. `None` when there is no such entry.
pub fn creation_stamp(common: &Path, admin: &str) -> Option<Stamp> {
    use std::io::BufRead as _;
    let f = std::fs::File::open(common.join("worktrees").join(admin).join("logs/HEAD")).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(f.take(8192))
        .read_line(&mut line)
        .ok()?;
    let line = line.strip_suffix('\n')?.to_owned();
    let head = line.split('\t').next()?;
    let time = head
        .rsplit_once("> ")?
        .1
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(Stamp { line, time })
}

/// `refs/heads/*` with their tips.
pub fn branch_tips(repo: &Path) -> Result<std::collections::BTreeMap<String, String>> {
    let out = run(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ],
    )?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(r, o)| (r.to_owned(), o.to_owned()))
        .collect())
}

/// How many commits reachable from `commit` no local branch or remote-tracking ref has,
/// ignoring the branch `except` (a short name) when given.
pub fn commits_on_no_other_ref(repo: &Path, commit: &str, except: Option<&str>) -> Result<u64> {
    anyhow::ensure!(
        !commit.is_empty() && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "{commit:?} is not a commit id"
    );
    let mut args = vec!["rev-list", "--count", commit, "--not"];
    let skip = except.map(|b| format!("--exclude={b}"));
    if let Some(s) = &skip {
        args.push(s);
    }
    args.extend(["--branches", "--remotes"]);
    let n = run(repo, &args)?;
    n.parse()
        .with_context(|| format!("git rev-list --count said {n:?}"))
}

/// The commit a task's worktree is at. In jj `workers` mode it is the commit jj says the
/// workspace is at, which must be git's HEAD; see [`crate::jj::workspace_commit`]. Moves nothing.
pub fn task_tip(mode: crate::jj::Mode, worktree: &str) -> Result<String> {
    let head = run(Path::new(worktree), &["rev-parse", "HEAD"])?;
    if mode != crate::jj::Mode::Workers {
        return Ok(head);
    }
    crate::jj::workspace_commit(worktree, &head)
}

pub fn ref_exists(dir: &Path, r: &str) -> bool {
    run(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{r}^{{commit}}"),
        ],
    )
    .is_ok()
}

/// Runs `cmd` to completion, or stops its process group at `deadline` and fails with
/// [`TimedOut`]: SIGTERM, then SIGKILL for whatever outlives [`GRACE`]. Without a deadline it
/// is `Command::output`. Stdin is closed either way, so nothing waits on a prompt.
pub fn output_by(cmd: &mut Command, deadline: Option<Instant>) -> Result<Output> {
    cmd.stdin(Stdio::null());
    let Some(deadline) = deadline else {
        return Ok(cmd.output()?);
    };
    if Instant::now() >= deadline {
        return Err(TimedOut { forced: false }.into());
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let out = Pipe::read(child.stdout.take().map(|p| Box::new(p) as _));
    let err = Pipe::read(child.stderr.take().map(|p| Box::new(p) as _));
    loop {
        if let Some(status) = child.try_wait()? {
            // A grandchild (an ssh ControlPersist master) may hold the pipes open long after exit.
            let until =
                Instant::now() + DRAIN.min(deadline.saturating_duration_since(Instant::now()));
            return Ok(Output {
                status,
                stdout: out.take_by(until),
                stderr: err.take_by(until),
            });
        }
        if Instant::now() >= deadline {
            let forced = stop_group(&mut child);
            return Err(TimedOut { forced }.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How long output may keep draining after the child exits, within the deadline.
const DRAIN: Duration = Duration::from_millis(250);

/// How long a timed-out process group has after SIGTERM before SIGKILL; git removes its own
/// lock files on SIGTERM.
pub const GRACE: Duration = Duration::from_millis(500);

/// `output_by` hit its deadline. `forced` when something in the group needed SIGKILL, so it
/// may have left a lock file behind.
#[derive(Debug)]
pub struct TimedOut {
    pub forced: bool,
}

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("timed out (sr gives network checks a fixed time budget)")
    }
}

impl std::error::Error for TimedOut {}

/// Sends the child's process group SIGTERM, waits up to [`GRACE`] for the whole group to
/// exit, then SIGKILLs what is left. Returns whether SIGKILL was needed.
fn stop_group(child: &mut std::process::Child) -> bool {
    let group = format!("-{}", child.id());
    // Children such as ssh share the group and would otherwise keep the pipes open.
    let signal = |sig: &str| {
        Command::new("kill")
            .args([sig, "--", &group])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    signal("-TERM");
    let until = Instant::now() + GRACE;
    let mut reaped = false;
    let forced = loop {
        reaped = reaped || matches!(child.try_wait(), Ok(Some(_)));
        // The group id stays reserved while any member lives, so `kill -0` cannot hit a stranger.
        if reaped && !signal("-0") {
            break false;
        }
        if Instant::now() >= until {
            break true;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if forced {
        signal("-KILL");
        let _ = child.kill();
    }
    let _ = child.wait();
    forced
}

/// A pipe read on its own thread into a shared buffer, so a reader blocked by a pipe that
/// never closes can be abandoned with what it has read so far.
struct Pipe {
    buf: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl Pipe {
    fn read(r: Option<Box<dyn std::io::Read + Send>>) -> Pipe {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let (tx, done) = mpsc::channel();
        let shared = Arc::clone(&buf);
        std::thread::spawn(move || {
            if let Some(mut r) = r {
                let mut chunk = [0u8; 8192];
                while let Ok(n @ 1..) = r.read(&mut chunk) {
                    shared
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .extend_from_slice(&chunk[..n]);
                }
            }
            let _ = tx.send(());
        });
        Pipe { buf, done }
    }

    fn take_by(&self, until: Instant) -> Vec<u8> {
        let _ = self
            .done
            .recv_timeout(until.saturating_duration_since(Instant::now()));
        std::mem::take(&mut *self.buf.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// `git fetch` (`args`) under `deadline`. sr never removes a lock file: a fetch stopped at the
/// deadline gets SIGTERM first so git removes its own. When SIGKILL was needed, each lock for
/// `refs` that did not exist before the fetch is reported as possibly stale.
pub fn fetch_by(
    dir: &Path,
    args: &[&str],
    refs: &[&str],
    deadline: Option<Instant>,
) -> Result<(bool, String, String)> {
    let Some(common) = deadline.and_then(|_| common_dir(dir)) else {
        return run_by(dir, args, deadline);
    };
    let (res, stale) = reporting_new_locks(&common, refs, || run_by(dir, args, deadline));
    for lock in stale {
        errln!(
            "sr: warning: {} may be stale (sr had to kill a git fetch); remove it if no git process is using {}",
            lock.display(),
            dir.display()
        );
    }
    res
}

fn common_dir(dir: &Path) -> Option<PathBuf> {
    try_run(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map(PathBuf::from)
}

/// Runs `f`; if it was killed past its grace period, returns each `<ref>.lock` under `git_dir`
/// that appeared while it ran. Nothing is removed: another git process may own the lock.
fn reporting_new_locks<T>(
    git_dir: &Path,
    refs: &[&str],
    f: impl FnOnce() -> Result<T>,
) -> (Result<T>, Vec<PathBuf>) {
    let fresh: Vec<PathBuf> = refs
        .iter()
        .map(|r| git_dir.join(format!("{r}.lock")))
        .filter(|p| !p.exists())
        .collect();
    let res = f();
    let forced = res
        .as_ref()
        .err()
        .and_then(|e| e.chain().find_map(|c| c.downcast_ref::<TimedOut>()))
        .is_some_and(|t| t.forced);
    let stale = if forced {
        fresh.into_iter().filter(|p| p.exists()).collect()
    } else {
        Vec::new()
    };
    (res, stale)
}

/// `git <args>` in `dir` under `deadline`; with one, prompts are disabled (`GIT_TERMINAL_PROMPT=0`,
/// and ssh in batch mode unless the user set `GIT_SSH_COMMAND`). Returns success, stdout, stderr.
pub fn run_by(
    dir: &Path,
    args: &[&str],
    deadline: Option<Instant>,
) -> Result<(bool, String, String)> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    if deadline.is_some() {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        if std::env::var_os("GIT_SSH_COMMAND").is_none() {
            cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
        }
    }
    let out =
        output_by(&mut cmd, deadline).with_context(|| format!("running git {}", args.join(" ")))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        String::from_utf8_lossy(&out.stderr).trim().to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_in(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    }

    #[test]
    fn extra_worktree_list_reads_a_hostile_path_whole() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let evil = root.join("a\nlocked forged\nprunable x\nworktree /etc\u{202e}");
        git_in(
            &repo,
            &["worktree", "add", "-q", "--detach", evil.to_str().unwrap()],
        );
        let plain = root.join("plain");
        git_in(
            &repo,
            &["worktree", "add", "-q", "-b", "br", plain.to_str().unwrap()],
        );
        let list = worktree_list(&repo).unwrap();
        assert_eq!(list.len(), 3, "{list:?}");
        assert_eq!(list[0].admin, None);
        let e = list
            .iter()
            .find(|w| w.path == evil.to_str().unwrap())
            .unwrap();
        assert!(e.locked.is_none() && e.prunable.is_none() && e.branch.is_none());
        assert!(e.admin.is_some(), "{e:?}");
        let p = list
            .iter()
            .find(|w| w.path == plain.to_str().unwrap())
            .unwrap();
        assert_eq!(p.branch.as_deref(), Some("refs/heads/br"));
        assert_eq!(p.admin.as_deref(), Some("plain"));
        let common = git_common_dir(&repo).unwrap();
        let stamp = creation_stamp(&common, "plain").unwrap();
        assert!(stamp.line.starts_with(&"0".repeat(40)) && stamp.time > 1_600_000_000);
        assert!(creation_stamp(&common, "missing").is_none());
    }

    #[test]
    fn extra_worktree_list_joins_admin_ids_when_git_writes_relative_gitdirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let rel = root.join("rel");
        git_in(
            &repo,
            &[
                "-c",
                "worktree.useRelativePaths=true",
                "worktree",
                "add",
                "-q",
                "--detach",
                rel.to_str().unwrap(),
            ],
        );
        let gitdir = std::fs::read_to_string(repo.join(".git/worktrees/rel/gitdir")).unwrap();
        // Older git writes an absolute path; the join must hold either way.
        let list = worktree_list(&repo).unwrap();
        let w = list
            .iter()
            .find(|w| w.path == rel.to_str().unwrap())
            .unwrap();
        assert_eq!(w.admin.as_deref(), Some("rel"), "gitdir was {gitdir:?}");
    }

    #[test]
    fn extra_worktree_counts_commits_no_other_ref_has() {
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git_in(&repo, &["checkout", "-q", "-b", "feat"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "three"]);
        let tip = run(&repo, &["rev-parse", "feat"]).unwrap();
        assert_eq!(commits_on_no_other_ref(&repo, &tip, None).unwrap(), 0);
        assert_eq!(
            commits_on_no_other_ref(&repo, &tip, Some("feat")).unwrap(),
            2
        );
        assert!(commits_on_no_other_ref(&repo, "--all", None).is_err());
    }

    #[test]
    fn output_by_kills_at_the_deadline() {
        let t = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 5 & sleep 5"]);
        let err = output_by(&mut cmd, Some(t + Duration::from_millis(200))).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo hi; echo oops >&2; exit 3"]);
        let out = output_by(&mut cmd, Some(Instant::now() + Duration::from_secs(5))).unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"hi\n");
        assert_eq!(out.stderr, b"oops\n");
    }

    #[test]
    fn output_by_does_not_wait_on_a_grandchild_holding_the_pipes() {
        let t = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo hi; (sleep 5 &); exit 0"]);
        let out = output_by(&mut cmd, Some(t + Duration::from_secs(4))).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"hi\n");
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    #[test]
    fn output_by_does_not_start_the_child_past_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let mut cmd = Command::new("touch");
        cmd.arg(&ran);
        let err = output_by(&mut cmd, Some(Instant::now())).unwrap_err();
        assert!(!err.downcast_ref::<TimedOut>().expect("a TimedOut").forced);
        assert!(!ran.exists(), "the child was started");
    }

    #[test]
    fn output_by_lets_the_child_clean_up_on_sigterm() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("main.lock");
        let script = format!(
            "trap 'rm -f {0}; exit 143' TERM; : > {0}; sleep 5 & wait",
            lock.display()
        );
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        let t = Instant::now();
        let err = output_by(&mut cmd, Some(t + Duration::from_millis(300))).unwrap_err();
        let timed_out = err.downcast_ref::<TimedOut>().expect("a TimedOut");
        assert!(
            !timed_out.forced,
            "the child exited within the grace period"
        );
        assert!(!lock.exists(), "the child's own handler removed its lock");

        let script = format!("trap '' TERM; : > {}; sleep 5", lock.display());
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        let t = Instant::now();
        let err = output_by(&mut cmd, Some(t + Duration::from_millis(300))).unwrap_err();
        assert!(err.downcast_ref::<TimedOut>().expect("a TimedOut").forced);
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        assert!(lock.exists(), "sr does not remove a lock");
    }

    #[test]
    fn locks_are_never_removed_and_reported_only_after_sigkill() {
        let dir = tempfile::tempdir().unwrap();
        let refs = dir.path().join("refs/remotes/origin");
        std::fs::create_dir_all(refs.join("sr")).unwrap();
        let old = refs.join("main.lock");
        let new = refs.join("sr/t-1.lock");
        std::fs::write(&old, "").unwrap();
        let names = ["refs/remotes/origin/main", "refs/remotes/origin/sr/t-1"];
        for forced in [false, true] {
            // Another process (a user's `git fetch`) takes the lock while sr's fetch runs.
            let (res, stale): (Result<()>, _) = reporting_new_locks(dir.path(), &names, || {
                std::fs::write(&new, "").unwrap();
                Err(anyhow::Error::from(TimedOut { forced }).context("running git fetch"))
            });
            assert!(res.is_err());
            assert!(
                old.exists() && new.exists(),
                "forced={forced}: a lock was removed"
            );
            let want: &[PathBuf] = if forced {
                std::slice::from_ref(&new)
            } else {
                &[]
            };
            assert_eq!(stale, want, "forced={forced}");
            std::fs::remove_file(&new).unwrap();
        }
        let (res, stale): (Result<()>, _) = reporting_new_locks(dir.path(), &names, || {
            std::fs::write(&new, "").unwrap();
            bail!("couldn't find remote ref")
        });
        assert!(res.is_err() && stale.is_empty() && new.exists());
    }
}
