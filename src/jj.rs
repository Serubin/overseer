//! Optional jj mode (experimental): the per-repo setting, its checks and the checkout guard.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::design::escape;
use crate::done::short;
use crate::{cleanup, git};

/// How long one jj call, or one commit-msg hook run, may take.
const JJ_TIMEOUT: Duration = Duration::from_secs(60);

/// Whether `e` is [`git::output_by`] hitting its deadline.
fn timed_out(e: &anyhow::Error) -> bool {
    e.downcast_ref::<git::TimedOut>().is_some()
}

/// How much of a hook's output a refusal shows.
const HOOK_OUTPUT_MAX: usize = 800;

/// The oldest jj that the checks accept, as (major, minor).
const MIN_VERSION: (u64, u64) = (0, 48);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    /// The user works in jj; sr notices when jj rewrites a task's branch.
    Checkout,
    /// Each task's worktree is a jj workspace; sr moves the task branch when it pins the work.
    Workers,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Checkout => "checkout",
            Mode::Workers => "workers",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        Some(match s {
            "off" => Mode::Off,
            "checkout" => Mode::Checkout,
            "workers" => Mode::Workers,
            _ => return None,
        })
    }
}

pub fn mode_of_repo(conn: &Connection, repo: i64) -> Result<Mode> {
    let s: String = conn.query_row("SELECT jj FROM repo WHERE id = ?1", params![repo], |r| {
        r.get(0)
    })?;
    Mode::parse(&s).ok_or_else(|| anyhow::anyhow!("repo {repo} stores jj mode {s:?}"))
}

pub fn mode_of_task(conn: &Connection, task: i64) -> Result<Mode> {
    let s: String = conn.query_row(
        "SELECT r.jj FROM task t JOIN workspace w ON w.id = t.workspace_id
         JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    Mode::parse(&s).ok_or_else(|| anyhow::anyhow!("task {task} has a repo with jj mode {s:?}"))
}

/// The mode that decides how a task's worktree HEAD is read. A stack or check task has a plain
/// git worktree even in `workers` mode, so it reads as `off`: jj would answer for the user's own
/// workspace there.
pub fn tip_mode(conn: &Connection, task: i64) -> Result<Mode> {
    let mode = mode_of_task(conn, task)?;
    if mode != Mode::Workers {
        return Ok(mode);
    }
    let kind: String =
        conn.query_row("SELECT kind FROM task WHERE id = ?1", params![task], |r| {
            r.get(0)
        })?;
    Ok(if matches!(kind.as_str(), "stack" | "check") {
        Mode::Off
    } else {
        mode
    })
}

/// The jj binary: `$SR_JJ`, else `jj` on the PATH.
pub fn bin() -> OsString {
    std::env::var_os("SR_JJ").unwrap_or_else(|| "jj".into())
}

/// The major and minor version in `jj --version` output such as `jj 0.48.0-abc123`.
fn parse_version(out: &str) -> Option<(u64, u64)> {
    let v = out.split_whitespace().nth(1)?;
    let mut parts = v.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((major, minor))
}

/// What `--jj checkout` and `--jj workers` need: jj on the PATH, version 0.48 or newer, and a
/// colocated repo. Each failure names its check. This is the only place sr runs jj.
pub fn check(repo_path: &str) -> Result<()> {
    let out = match std::process::Command::new(bin()).arg("--version").output() {
        Ok(o) => o,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "jj check failed: jj is not on the PATH. Install jj {}.{} or newer, or use --jj off.",
            MIN_VERSION.0,
            MIN_VERSION.1
        ),
        Err(e) => bail!("jj check failed: could not run jj: {e}. Or use --jj off."),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let text = text.trim();
    let found = out.status.success().then(|| parse_version(text)).flatten();
    match found {
        None => bail!(
            "jj check failed: could not read the jj version. It said: {}",
            crate::design::escape(text)
        ),
        Some(v) if v < MIN_VERSION => bail!(
            "jj check failed: jj is too old. Found {}. Need {}.{} or newer.",
            crate::design::escape(text),
            MIN_VERSION.0,
            MIN_VERSION.1
        ),
        Some(_) => {}
    }
    let root = Path::new(repo_path);
    if !root.join(".jj").is_dir() || !root.join(".git").exists() {
        bail!(
            "jj check failed: this repo is not colocated. Expected a .jj folder next to .git in \
             {repo_path}. Run `jj git init --colocate` there, or use --jj off."
        );
    }
    Ok(())
}

/// A task worktree whose branch jj rewrote from another checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    pub branch: String,
    pub worktree: String,
    pub head: String,
    pub tip: String,
}

/// `Some` when the repo is in `checkout` mode and the task's worktree sits on a detached HEAD
/// that nothing in git explains. Every other case returns `None` and runs no git: other modes,
/// no worktree or branch, a stack or check task (detached by design), a rebase or bisect in
/// progress, or an attached HEAD.
pub fn rewritten(conn: &Connection, task: i64) -> Result<Option<Rewrite>> {
    let row: Option<(String, String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT r.jj, t.kind, t.worktree, t.branch
             FROM task t JOIN workspace w ON w.id = t.workspace_id
             JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
            params![task],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((jj, kind, Some(worktree), Some(branch))) = row else {
        return Ok(None);
    };
    if jj != Mode::Checkout.as_str() || matches!(kind.as_str(), "stack" | "check") {
        return Ok(None);
    }
    let wt = Path::new(&worktree);
    if !wt.is_dir() {
        return Ok(None);
    }
    let (attached, _) = git::run_status(wt, &["symbolic-ref", "--quiet", "HEAD"])?;
    if attached {
        return Ok(None);
    }
    let git_dir = git::run(wt, &["rev-parse", "--absolute-git-dir"])?;
    if cleanup::IN_PROGRESS
        .iter()
        .any(|m| Path::new(&git_dir).join(m).exists())
    {
        return Ok(None);
    }
    let (found, tip) = git::run_status(
        wt,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )?;
    if !found {
        return Ok(None);
    }
    let head = git::run(wt, &["rev-parse", "HEAD"])?;
    Ok(Some(Rewrite {
        branch,
        worktree,
        head,
        tip,
    }))
}

/// `path` quoted for a shell, only when it needs it.
fn quoted(path: &str) -> String {
    let plain = !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+'));
    if plain {
        path.to_owned()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

impl Rewrite {
    /// For the worker, who runs in the task worktree.
    pub fn worker_text(&self) -> String {
        format!(
            "Your branch was rewritten from another checkout. Check `git log`, then run `git \
             checkout {}`.",
            self.branch
        )
    }

    /// For the Director, whose own checkout must not move onto the task branch.
    pub fn director_text(&self) -> String {
        let wt = quoted(&self.worktree);
        format!(
            "{} was rewritten from another checkout. Its worktree is at {} but the branch is at \
             {}. Check `git -C {wt} log`, then run `git -C {wt} checkout {}`.",
            self.branch,
            crate::done::short(&self.head),
            crate::done::short(&self.tip),
            self.branch
        )
    }
}

/// Why the commit a `workers` workspace is at cannot be confirmed.
#[derive(Debug)]
pub enum Unconfirmed {
    /// jj's view of the workspace is not git's HEAD.
    Stale(String),
    /// The commit has more than one parent.
    Merge(String),
}

impl std::fmt::Display for Unconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unconfirmed::Stale(wt) => write!(
                f,
                "This jj workspace is stale. Run `jj workspace update-stale` in {}, then try again.",
                quoted(wt)
            ),
            Unconfirmed::Merge(sha) => write!(
                f,
                "{} is a merge commit. jj worker mode does not pin merge commits.",
                short(sha)
            ),
        }
    }
}

impl std::error::Error for Unconfirmed {}

/// The `(commit, parent count)` of each line of `jj log -T 'commit_id ++ " " ++ parents.len()'`.
fn parse_commits(out: &str) -> Option<Vec<(String, usize)>> {
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let (sha, n) = l.trim().split_once(' ')?;
            let hex = sha.bytes().all(|b| b.is_ascii_hexdigit());
            (hex && !sha.is_empty()).then_some(())?;
            Some((sha.to_owned(), n.trim().parse().ok()?))
        })
        .collect()
}

/// The commit jj says `worktree` is at, from jj's own view and without touching the files.
/// It must be the one commit `head` (git's HEAD) and have one parent; otherwise the error is
/// an [`Unconfirmed`].
pub fn workspace_commit(worktree: &str, head: &str) -> Result<String> {
    let mut cmd = Command::new(bin());
    cmd.current_dir(worktree).args([
        "--ignore-working-copy",
        "--color",
        "never",
        "log",
        "--no-graph",
        "-r",
        "@-",
        "-T",
        r#"commit_id ++ " " ++ parents.len() ++ "\n""#,
    ]);
    let out = git::output_by(&mut cmd, Some(Instant::now() + JJ_TIMEOUT)).map_err(|e| {
        if timed_out(&e) {
            anyhow!(
                "jj did not answer within {} seconds in {worktree}. Try again.",
                JJ_TIMEOUT.as_secs()
            )
        } else {
            anyhow!("could not run jj in {worktree}: {e:#}")
        }
    })?;
    if !out.status.success() {
        bail!(
            "jj failed in {worktree}: {}",
            escape(String::from_utf8_lossy(&out.stderr).trim())
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let commits = parse_commits(&text)
        .with_context(|| format!("could not read jj's answer: {}", escape(text.trim())))?;
    match commits.as_slice() {
        [(sha, parents)] if sha == head => {
            if *parents == 1 {
                Ok(sha.clone())
            } else {
                Err(Unconfirmed::Merge(sha.clone()).into())
            }
        }
        _ => Err(Unconfirmed::Stale(worktree.to_owned()).into()),
    }
}

/// Whether a path's last part is named like a secret: `.env*`, `*.pem`, `*.key`, `id_*` or
/// `*.p12`, in any letter case.
fn secret_name(path: &[u8]) -> bool {
    let name = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
    let name = name.to_ascii_lowercase();
    name.starts_with(b".env")
        || name.starts_with(b"id_")
        || [&b".pem"[..], b".key", b".p12"]
            .iter()
            .any(|ext| name.ends_with(ext))
}

/// Refuses a new commit that adds a file named like a secret. Never reads the file.
fn check_secret_names(root: &Path, commit: &str) -> Result<()> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff-tree", "-r", "-z", "--root", "--no-commit-id"])
        .args(["--name-only", "--diff-filter=A", commit])
        .output()
        .context("running git diff-tree")?;
    if !out.status.success() {
        bail!(
            "git diff-tree failed: {}",
            escape(String::from_utf8_lossy(&out.stderr).trim())
        );
    }
    for path in out.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        if secret_name(path) {
            bail!(
                "{} adds {}, which is named like a secret. A later commit that deletes it is \
                 still refused. Rewrite the commit that added it, for example with `jj squash` \
                 or `jj edit`. sr did not read it.",
                short(commit),
                escape(&String::from_utf8_lossy(path))
            );
        }
    }
    Ok(())
}

/// The repo's own commit-msg hook, if it has an executable one. It is found from the main
/// checkout, so the commit being checked cannot pick the script.
fn commit_msg_hook(root: &Path) -> Result<Option<PathBuf>> {
    let (set, configured) = git::run_status(root, &["config", "--get", "core.hooksPath"])?;
    let dir = if set && !configured.is_empty() {
        match configured.strip_prefix("~/") {
            Some(rest) => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest),
            None => root.join(&configured),
        }
    } else {
        git::git_common_dir(root)?.join("hooks")
    };
    let hook = dir.join("commit-msg");
    let runnable = std::fs::metadata(&hook).is_ok_and(|m| {
        use std::os::unix::fs::PermissionsExt as _;
        m.is_file() && m.permissions().mode() & 0o111 != 0
    });
    Ok(runnable.then_some(hook))
}

/// Runs `hook` on `commit`'s message, from a temp file. Only its exit status counts.
fn run_commit_msg_hook(root: &Path, hook: &Path, commit: &str) -> Result<()> {
    let raw = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["cat-file", "commit", commit])
        .output()
        .context("running git cat-file")?;
    if !raw.status.success() {
        bail!("git cat-file failed for {}", short(commit));
    }
    let message = raw
        .stdout
        .windows(2)
        .position(|w| w == b"\n\n")
        .map_or(&[][..], |at| &raw.stdout[at + 2..]);
    let mut file = tempfile::NamedTempFile::new().context("making a temp file for the message")?;
    std::io::Write::write_all(&mut file, message)?;
    let mut cmd = Command::new(hook);
    cmd.arg(file.path()).current_dir(root);
    let out = git::output_by(&mut cmd, Some(Instant::now() + JJ_TIMEOUT)).map_err(|e| {
        if timed_out(&e) {
            anyhow!(
                "The repo's commit-msg hook did not finish within {} seconds for {}. sr stopped it.",
                JJ_TIMEOUT.as_secs(),
                short(commit)
            )
        } else {
            anyhow!("Could not run the repo's commit-msg hook for {}: {e:#}", short(commit))
        }
    })?;
    if out.status.success() {
        return Ok(());
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let shown: String = text.trim().chars().take(HOOK_OUTPUT_MAX).collect();
    bail!(
        "The repo's commit-msg hook refused the message of {}. It said:\n{}",
        short(commit),
        escape(&shown)
    );
}

/// Makes the task's colocated jj workspace and its branch `branch` at `start`, in place of
/// `git worktree add -b`. If jj fails, removes what it made without forcing anything, and names
/// anything it could not remove.
pub fn add_workspace(
    repo: &Path,
    name: &str,
    branch: &str,
    worktree: &Path,
    start: &str,
) -> Result<()> {
    if let Some(parent) = worktree.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("making {}", parent.display()))?;
    }
    let branch_ref = format!("refs/heads/{branch}");
    git::run(repo, &["update-ref", &branch_ref, start, ""])?;
    // Per call, so the user's untracked files stay untracked; nothing is written to jj config.
    let jj = |args: &[&str]| -> Result<std::process::Output> {
        let mut cmd = Command::new(bin());
        cmd.current_dir(repo)
            .args(["--config", "snapshot.auto-track=none()", "--color", "never"])
            .args(args);
        git::output_by(&mut cmd, Some(Instant::now() + JJ_TIMEOUT))
    };
    let made = jj(&[
        "workspace",
        "add",
        "--colocate",
        "--name",
        name,
        "-r",
        start,
        &worktree.to_string_lossy(),
    ]);
    let why = match made {
        Ok(out) if out.status.success() => return Ok(()),
        Ok(out) => escape(String::from_utf8_lossy(&out.stderr).trim()),
        Err(e) if timed_out(&e) => format!(
            "jj did not answer within {} seconds. sr stopped it.",
            JJ_TIMEOUT.as_secs()
        ),
        Err(e) => format!("{e:#}"),
    };
    let mut left = Vec::new();
    let _ = jj(&["workspace", "forget", name]);
    if worktree.exists() {
        let path = worktree.to_string_lossy();
        if git::run(repo, &["worktree", "remove", &path]).is_err() {
            left.push(format!("the folder {path}"));
        }
    }
    // With the folder still there the branch stays too, and is named.
    if !left.is_empty() || git::run(repo, &["update-ref", "-d", &branch_ref, start]).is_err() {
        left.push(format!("the branch {branch}"));
    }
    if left.is_empty() {
        bail!("jj could not make the workspace {name}: {why}");
    }
    bail!(
        "jj could not make the workspace {name}: {why}\nsr could not remove {}. Remove it by hand.",
        left.join(" and ")
    );
}

/// Stacks and design stacks need git worktrees and assembly, which jj worker mode does not do.
const STACKS_REFUSED: &str =
    "jj worker mode does not support stacks yet; set `--jj checkout` or `--jj off` for this repo.";

/// Refuses stack work in a repo in `workers` mode. Writes nothing.
pub fn refuse_stacks_in_workers(conn: &Connection, repo: i64) -> Result<()> {
    if mode_of_repo(conn, repo)? == Mode::Workers {
        bail!("{STACKS_REFUSED}");
    }
    Ok(())
}

/// [`refuse_stacks_in_workers`] for the repo of workspace `ws`.
pub fn refuse_stacks_in_workspace(conn: &Connection, ws: i64) -> Result<()> {
    let repo: i64 = conn.query_row(
        "SELECT repo_id FROM workspace WHERE id = ?1",
        params![ws],
        |r| r.get(0),
    )?;
    refuse_stacks_in_workers(conn, repo)
}

/// Refuses a worker that is not Claude for `task` in `workers` mode: only Claude runs sr's hooks,
/// which are what deny the forbidden commands and pin the work.
pub fn refuse_agent_in_workers(conn: &Connection, task: i64, agent: &str) -> Result<()> {
    if agent != "claude" && mode_of_task(conn, task)? == Mode::Workers {
        bail!(
            "jj worker mode does not support `{}` workers yet; set `--jj checkout` or `--jj off` \
             for this repo.",
            escape(agent)
        );
    }
    Ok(())
}

/// The name of task `id`'s jj workspace.
pub fn workspace_name(id: i64) -> String {
    format!("t-{id}")
}

/// One jj call from the repo root that never snapshots or updates a working copy, so cleanup
/// cannot touch the user's own checkout. Nothing is written to jj config.
fn run_unsnapshotted(repo: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new(bin());
    cmd.current_dir(repo)
        .args([
            "--ignore-working-copy",
            "--config",
            "snapshot.auto-track=none()",
            "--color",
            "never",
        ])
        .args(args);
    let out = git::output_by(&mut cmd, Some(Instant::now() + JJ_TIMEOUT)).map_err(|e| {
        if timed_out(&e) {
            anyhow!("jj did not answer within {} seconds", JJ_TIMEOUT.as_secs())
        } else {
            anyhow!("could not run jj: {e:#}")
        }
    })?;
    if !out.status.success() {
        bail!("{}", escape(String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Why the jj workspace `name` holds work that only jj has: its working-copy commit is not empty
/// or has a description. `Err` when jj cannot say, which also keeps the workspace.
pub fn workspace_unsaved(repo: &Path, name: &str) -> Result<Option<String>> {
    let out = run_unsnapshotted(
        repo,
        &[
            "log",
            "--no-graph",
            "-r",
            &format!("{name}@"),
            "-T",
            r#"empty ++ " " ++ description.len() ++ "\n""#,
        ],
    )?;
    let (empty, described) = out
        .trim()
        .split_once(' ')
        .with_context(|| format!("could not read jj's answer: {}", escape(out.trim())))?;
    Ok(match (empty, described) {
        ("true", "0") => None,
        ("true", _) => Some(format!(
            "the jj workspace {name} has unsaved work: its working-copy commit has a description"
        )),
        ("false", _) => Some(format!(
            "the jj workspace {name} has unsaved work: its working-copy commit is not empty"
        )),
        _ => bail!("could not read jj's answer: {}", escape(out.trim())),
    })
}

/// The names jj's workspace list holds.
fn workspace_names(repo: &Path) -> Result<Vec<String>> {
    let out = run_unsnapshotted(repo, &["workspace", "list", "-T", r#"name ++ "\n""#])?;
    Ok(out.lines().map(str::to_owned).collect())
}

/// Whether jj's workspace list still names `name`.
pub fn workspace_listed(repo: &Path, name: &str) -> Result<bool> {
    Ok(workspace_names(repo)?.iter().any(|n| n == name))
}

/// Refuses to switch a repo into or out of `workers` mode while tasks still hold what the other
/// mode would misread: a worktree on disk, an open stack, and, on the way out, a workspace jj
/// still lists. A list sr cannot read also refuses.
pub fn refuse_switch(conn: &Connection, repo: i64, repo_path: &str, leaving: bool) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.worktree FROM task t JOIN workspace w ON w.id = t.workspace_id
         WHERE w.repo_id = ?1 AND t.worktree IS NOT NULL ORDER BY t.id",
    )?;
    let tasks: Vec<(i64, String)> = stmt
        .query_map(params![repo], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let names = |ids: &[i64]| {
        ids.iter()
            .map(|t| format!("T-{t}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut holding = Vec::new();
    for (id, worktree) in &tasks {
        if std::fs::symlink_metadata(worktree).is_ok() {
            holding.push(*id);
        }
    }
    let mut stacked = Vec::new();
    let mut all = conn.prepare(
        "SELECT t.id FROM task t JOIN workspace w ON w.id = t.workspace_id
         WHERE w.repo_id = ?1 ORDER BY t.id",
    )?;
    for id in all.query_map(params![repo], |r| r.get::<_, i64>(0))? {
        let id = id?;
        if crate::stack::open_membership(conn, id)?.is_some() {
            stacked.push(id);
        }
    }
    if !holding.is_empty() || !stacked.is_empty() {
        let mut parts = Vec::new();
        if !holding.is_empty() {
            parts.push(format!(
                "these tasks still have a worktree: {}",
                names(&holding)
            ));
        }
        if !stacked.is_empty() {
            parts.push(format!(
                "these tasks are in an open stack: {}",
                names(&stacked)
            ));
        }
        bail!(
            "sr cannot switch jj worker mode yet: {}. Finish these tasks and run \
             `sr task cleanup` on them, then try again.",
            parts.join("; ")
        );
    }
    if !leaving || tasks.is_empty() {
        return Ok(());
    }
    let listed = workspace_names(Path::new(repo_path)).map_err(|e| {
        anyhow!(
            "sr cannot switch jj worker mode: it cannot read jj's workspace list, so it cannot \
             tell whether tasks still have jj workspaces. {e:#}. Fix jj, then try again."
        )
    })?;
    let left: Vec<i64> = tasks
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| listed.contains(&workspace_name(*id)))
        .collect();
    if !left.is_empty() {
        bail!(
            "sr cannot leave jj worker mode yet: jj still lists a workspace for {}. Run `sr task \
             cleanup` on them, then try again.",
            names(&left)
        );
    }
    Ok(())
}

/// Drops jj's entry for the workspace `name`. The folder is not touched.
pub fn forget_workspace(repo: &Path, name: &str) -> Result<()> {
    run_unsnapshotted(repo, &["workspace", "forget", name]).map(drop)
}

/// In `workers` mode, checks the work done since the last pin and moves the task branch to the
/// commit jj has the workspace at; returns that commit. Other modes return `None` and run
/// nothing. A stale workspace, a merge commit, a secret-named file or a message the repo's hook
/// rejects refuses the pin and moves nothing.
pub fn pin(conn: &Connection, task: i64) -> Result<Option<String>> {
    /// The mode, worktree, branch, start commit and last pinned commit.
    type Row = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = conn
        .query_row(
            "SELECT r.jj, t.worktree, t.branch, t.start_sha, t.pinned_sha
             FROM task t JOIN workspace w ON w.id = t.workspace_id
             JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
            params![task],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((jj, Some(worktree), Some(branch), Some(start), pinned)) = row else {
        return Ok(None);
    };
    if jj != Mode::Workers.as_str() {
        return Ok(None);
    }
    // New commits can arrive with a rebase onto a newer base, and are checked like the rest.
    let rebase = |e: anyhow::Error| {
        anyhow!(
            "{e:#}\nIf this commit is not yours, it came in with a rebase onto a newer base. \
             Rebase onto {} again.",
            short(&start)
        )
    };
    let commit = git::task_tip(Mode::Workers, &worktree).map_err(|e| {
        if matches!(e.downcast_ref::<Unconfirmed>(), Some(Unconfirmed::Merge(_))) {
            rebase(e)
        } else {
            e
        }
    })?;
    let root = git::repo_root(Path::new(&worktree))?;
    let root = Path::new(&root);
    // Only shas sr recorded: a live ref such as the branch or the base can be moved by jj.
    let mut range = vec![commit.clone(), format!("^{start}")];
    if let Some(p) = pinned.as_deref().filter(|p| *p != start) {
        range.push(format!("^{p}"));
    }
    let list = |extra: &[&str]| -> Result<Vec<String>> {
        let mut args = vec!["rev-list"];
        args.extend(extra);
        args.extend(range.iter().map(String::as_str));
        Ok(git::run(root, &args)?.lines().map(str::to_owned).collect())
    };
    if let Some(merge) = list(&["--min-parents=2"])?.first() {
        return Err(rebase(Unconfirmed::Merge(merge.clone()).into()));
    }
    let new = list(&[])?;
    for c in &new {
        check_secret_names(root, c).map_err(rebase)?;
    }
    if !new.is_empty()
        && let Some(hook) = commit_msg_hook(root)?
    {
        for c in &new {
            run_commit_msg_hook(root, &hook, c).map_err(rebase)?;
        }
    }
    let (found, live) = git::run_status(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )?;
    if !found {
        bail!("The branch {branch} is gone, so sr cannot pin this task.");
    }
    if live != commit {
        git::run(
            root,
            &[
                "update-ref",
                "-m",
                &format!("sr pin T-{task}"),
                &format!("refs/heads/{branch}"),
                &commit,
                &live,
            ],
        )
        .map_err(|e| {
            anyhow!("The branch {branch} moved while sr was pinning it. Try again. ({e:#})")
        })?;
    }
    conn.execute(
        "UPDATE task SET pinned_sha = ?2 WHERE id = ?1",
        params![task, commit],
    )?;
    Ok(Some(commit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_version() {
        assert_eq!(parse_version("jj 0.48.0"), Some((0, 48)));
        assert_eq!(parse_version("jj 0.48.0-abc123"), Some((0, 48)));
        assert_eq!(parse_version("jj 1.2.3"), Some((1, 2)));
        assert_eq!(parse_version("jj 0.9"), Some((0, 9)));
        assert_eq!(parse_version("jj"), None);
        assert_eq!(parse_version("jj x.y"), None);
    }

    #[test]
    fn versions_order_by_minor() {
        assert!(parse_version("jj 0.47.9").unwrap() < MIN_VERSION);
        assert!(parse_version("jj 0.100.0").unwrap() > MIN_VERSION);
    }

    #[test]
    fn secret_names_match_the_last_part() {
        for yes in [
            ".env",
            ".env.local",
            "a/b/.env.production",
            "tls/server.pem",
            "k.KEY",
            "id_rsa",
            "ssh/id_ed25519",
            "store.p12",
        ] {
            assert!(secret_name(yes.as_bytes()), "{yes}");
        }
        for no in [
            "environment.rs",
            "id.rs",
            "a.env/readme.md",
            "idea_notes.txt",
            "keys.txt",
            "monkey",
            "pem",
        ] {
            assert!(!secret_name(no.as_bytes()), "{no}");
        }
        assert!(!secret_name(b""));
        assert!(secret_name(b"d\xffir/.env"));
    }

    #[test]
    fn reads_jj_log_lines() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        assert_eq!(
            parse_commits(&format!("{a} 1\n")),
            Some(vec![(a.clone(), 1)])
        );
        assert_eq!(
            parse_commits(&format!("{a} 1\n{b} 2\n")),
            Some(vec![(a, 1), (b, 2)])
        );
        assert_eq!(parse_commits(""), Some(vec![]));
        assert_eq!(parse_commits("nonsense\n"), None);
        assert_eq!(parse_commits("abc\n"), None);
        assert_eq!(parse_commits("abc x\n"), None);
    }

    /// A check task's plain git worktree sits under the repo; jj would answer for the user's own
    /// workspace there. Skips when there is no jj.
    #[test]
    fn jj_check_task_reads_its_plain_worktree_in_workers_mode() {
        if Command::new(bin()).arg("--version").output().is_err() {
            assert!(
                std::env::var("SR_JJ_TESTS").as_deref() != Ok("require"),
                "SR_JJ_TESTS=require, but there is no jj at {:?}",
                bin()
            );
            crate::errln!("skipped: no jj at {:?}", bin());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let config = dir.path().join("jj-config.toml");
        std::fs::write(
            &config,
            "[user]\nname = \"T\"\nemail = \"t@example.invalid\"\n",
        )
        .unwrap();
        let sh = |prog: &std::ffi::OsStr, args: &[&str]| {
            let out = Command::new(prog)
                .current_dir(&repo)
                .args(args)
                .env("JJ_CONFIG", &config)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let git = |args: &[&str]| sh("git".as_ref(), args);
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let first = git(&["rev-parse", "HEAD"]);
        git(&["commit", "-q", "--allow-empty", "-m", "two"]);
        sh(&bin(), &["git", "init", "--colocate"]);
        let wt = repo.join(".claude/worktrees/t-2");
        let wt_s = wt.to_string_lossy().into_owned();
        git(&["worktree", "add", "-q", "--detach", &wt_s, &first]);

        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base, jj) VALUES ('/r', 'main', 'workers');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'build', 'build');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'check', 'check');",
        )
        .unwrap();
        assert_eq!(tip_mode(&conn, 1).unwrap(), Mode::Workers);
        assert_eq!(tip_mode(&conn, 2).unwrap(), Mode::Off);
        assert_eq!(
            git::task_tip(tip_mode(&conn, 2).unwrap(), &wt_s).unwrap(),
            first
        );
        let err = git::task_tip(Mode::Workers, &wt_s).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<Unconfirmed>(),
            Some(Unconfirmed::Stale(_))
        ));
    }

    #[test]
    fn quotes_only_what_needs_it() {
        assert_eq!(quoted("/a/b-c_d.e"), "/a/b-c_d.e");
        assert_eq!(quoted("/a b"), "'/a b'");
        assert_eq!(quoted("/a'b"), "'/a'\\''b'");
    }
}
