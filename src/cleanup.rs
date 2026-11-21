//! Cleanup after `sr task done|cancel` (D-4, D-12): terminals, worktree, branch, trust.

use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};

use crate::orca::Orca;
use crate::status::AttemptFacts;
use crate::{git, store, trust};

/// The repo state files that mean a git operation is still in progress in a worktree.
const IN_PROGRESS: [&str; 6] = [
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
];
const IGNORED_SHOWN: usize = 5;

pub struct Options {
    pub keep_worktree: bool,
    /// False when Orca could not be read, so running workers cannot be ruled out.
    pub orca_state_fresh: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Taken,
    Skipped,
    Failed,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Taken => "taken",
            Outcome::Skipped => "skipped",
            Outcome::Failed => "failed",
        }
    }
}

struct Step<'a> {
    conn: &'a Connection,
    task_id: i64,
}

impl Step<'_> {
    /// Records `cleanup_<step>` and prints it; a recording failure is only a warning.
    fn record(&self, step: &str, outcome: Outcome, detail: &str) {
        let body = format!("{}: {detail}", outcome.as_str());
        let kind = format!("cleanup_{step}");
        if let Err(e) = store::add_event(
            self.conn,
            self.task_id,
            None,
            &kind,
            "sr",
            Some(&body),
            None,
        ) {
            eprintln!("sr: warning: could not record {kind}: {e:#}");
        }
        let line = format!("cleanup  {step:<9} {body}");
        if outcome == Outcome::Failed {
            eprintln!("sr: warning: {line}");
        } else {
            println!("{line}");
        }
    }
}

struct TaskRow {
    worktree: Option<String>,
    branch: Option<String>,
    base: String,
    repo_path: String,
    remote: Option<String>,
    configs: Vec<String>,
}

fn load(conn: &Connection, id: i64) -> Result<TaskRow> {
    let (worktree, branch, base, repo_path, remote, ws_id) = conn.query_row(
        "SELECT t.worktree, t.branch, coalesce(t.base, r.default_base), r.path, r.remote, w.id
         FROM task t JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
         WHERE t.id = ?1",
        params![id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get::<_, i64>(5)?,
            ))
        },
    )?;
    let configs = conn
        .prepare("SELECT path FROM workspace_claude_config WHERE workspace_id = ?1 ORDER BY path")?
        .query_map(params![ws_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(TaskRow {
        worktree,
        branch,
        base,
        repo_path,
        remote,
        configs,
    })
}

/// Runs every cleanup step for a task that has just been closed. Never fails the close:
/// each step's result, including failures, is recorded as a `cleanup_*` event.
pub fn run(conn: &Connection, orca: &Orca, id: i64, opts: &Options) {
    let step = Step { conn, task_id: id };
    let t = match load(conn, id) {
        Ok(t) => t,
        Err(e) => {
            step.record("all", Outcome::Failed, &format!("loading the task: {e:#}"));
            return;
        }
    };
    let skip_rest = |why: &str| {
        for s in ["worktree", "branch", "trust"] {
            step.record(s, Outcome::Skipped, why);
        }
    };

    if !opts.orca_state_fresh {
        step.record(
            "terminals",
            Outcome::Skipped,
            "could not read Orca's worker list, so a running worker cannot be ruled out",
        );
        skip_rest("Orca state unknown");
        return;
    }
    match release_terminals(conn, orca, id) {
        Ok(Released::Running(d)) => {
            step.record(
                "terminals",
                Outcome::Skipped,
                &format!("worker {} is still running; stop it first", d.join(", ")),
            );
            skip_rest("a worker is still running");
            return;
        }
        Ok(Released::Done { released, failed }) => {
            let detail = match (released.is_empty(), failed.is_empty()) {
                (true, true) => "no unreleased worker terminals".to_owned(),
                _ => {
                    let mut parts = Vec::new();
                    if !released.is_empty() {
                        parts.push(format!("released {}", released.join(", ")));
                    }
                    if !failed.is_empty() {
                        parts.push(format!("could not release {}", failed.join("; ")));
                    }
                    parts.join("; ")
                }
            };
            let outcome = match (released.is_empty(), failed.is_empty()) {
                (_, false) => Outcome::Failed,
                (false, true) => Outcome::Taken,
                (true, true) => Outcome::Skipped,
            };
            step.record("terminals", outcome, &detail);
        }
        Err(e) => step.record("terminals", Outcome::Failed, &format!("{e:#}")),
    }

    let Some(worktree) = t.worktree.clone() else {
        skip_rest("the task never had a worktree");
        return;
    };
    let repo = Path::new(&t.repo_path);
    let base = if opts.keep_worktree {
        Err("--keep-worktree".to_owned())
    } else {
        base_ref(repo, &t)
    };

    let (outcome, detail) = if opts.keep_worktree {
        (Outcome::Skipped, "--keep-worktree".to_owned())
    } else if !Path::new(&worktree).exists() {
        (Outcome::Skipped, format!("{worktree} is already gone"))
    } else {
        match &base {
            Err(why) => (Outcome::Skipped, format!("kept {worktree}: {why}")),
            Ok(base) => match remove_worktree(repo, &worktree, base) {
                Ok(Ok(d)) => (Outcome::Taken, d),
                Ok(Err(why)) => (Outcome::Skipped, format!("kept {worktree}: {why}")),
                Err(e) => (Outcome::Failed, format!("kept {worktree}: {e:#}")),
            },
        }
    };
    step.record("worktree", outcome, &detail);
    let worktree_gone = !Path::new(&worktree).exists();

    let (outcome, detail) = match (&t.branch, &base, worktree_gone) {
        (None, _, _) => (Outcome::Skipped, "the task has no branch".to_owned()),
        (Some(_), _, _) if opts.keep_worktree => (Outcome::Skipped, "--keep-worktree".to_owned()),
        (Some(b), Err(why), _) => (Outcome::Skipped, format!("kept {b}: {why}")),
        (Some(b), Ok(_), false) => (Outcome::Skipped, format!("kept {b}: its worktree remains")),
        (Some(b), Ok(base), true) => match delete_branch(repo, b, base) {
            Ok(Ok(d)) => (Outcome::Taken, d),
            Ok(Err(why)) => (Outcome::Skipped, format!("kept {b}: {why}")),
            Err(e) => (Outcome::Failed, format!("kept {b}: {e:#}")),
        },
    };
    step.record("branch", outcome, &detail);

    let (outcome, detail) = if opts.keep_worktree {
        (
            Outcome::Skipped,
            "--keep-worktree; the worktree remains".to_owned(),
        )
    } else if !worktree_gone {
        (Outcome::Skipped, "the worktree remains".to_owned())
    } else {
        untrust(&t, &worktree)
    };
    step.record("trust", outcome, &detail);
}

enum Released {
    Running(Vec<String>),
    Done {
        released: Vec<String>,
        failed: Vec<String>,
    },
}

/// Releases every settled attempt's terminal that sr has not released yet.
fn release_terminals(conn: &Connection, orca: &Orca, id: i64) -> Result<Released> {
    let attempts: Vec<(i64, String, AttemptFacts, bool, bool)> = conn
        .prepare(
            "SELECT a.id, a.orca_dispatch_id, a.outcome, a.orca_state, a.liveness,
                    EXISTS(SELECT 1 FROM task_event e
                           WHERE e.attempt_id = a.id AND e.kind = 'worker_released'),
                    EXISTS(SELECT 1 FROM task_event e
                           WHERE e.attempt_id = a.id AND e.kind = 'attempt_failed')
             FROM attempt a WHERE a.task_id = ?1 ORDER BY a.id",
        )?
        .query_map(params![id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                AttemptFacts::from_columns(r, 2)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    // A start Orca reported failed never ran the task, so its leftover terminal is releasable.
    let running: Vec<String> = attempts
        .iter()
        .filter(|a| !a.4 && a.2.may_be_live())
        .map(|a| a.1.clone())
        .collect();
    if !running.is_empty() {
        return Ok(Released::Running(running));
    }
    let (mut released, mut failed) = (Vec::new(), Vec::new());
    for (aid, dispatch, _, already, _) in attempts {
        if already {
            continue;
        }
        let res = orca.run([
            "orchestration",
            "worker-release",
            "--dispatch",
            dispatch.as_str(),
            "--json",
        ]);
        let note = match &res {
            Ok(_) => {
                released.push(dispatch.clone());
                format!("released the terminal of {dispatch}")
            }
            Err(e) => {
                failed.push(format!("{dispatch}: {e:#}"));
                format!("worker-release {dispatch} failed: {e:#}")
            }
        };
        if res.is_ok() {
            store::add_event(
                conn,
                id,
                Some(aid),
                "worker_released",
                "sr",
                Some(&note),
                None,
            )?;
        }
    }
    Ok(Released::Done { released, failed })
}

/// The ref work must have landed on: `origin/<base>` freshly fetched when there is a remote.
/// `Err(why)` when the fetch failed, since a stale `origin/<base>` cannot prove anything.
fn base_ref(repo: &Path, t: &TaskRow) -> Result<String, String> {
    if t.remote.is_none() {
        return Ok(format!("refs/heads/{}", t.base));
    }
    match git::run(repo, &["fetch", "--quiet", "origin", &t.base]) {
        Ok(_) => Ok(format!("refs/remotes/origin/{}", t.base)),
        Err(e) => Err(format!(
            "could not fetch origin/{}, so landed cannot be judged: {e:#}",
            t.base
        )),
    }
}

/// `Ok(None)` when everything `tip` changes is already on `base`, else why not.
///
/// Landed means `tip` is an ancestor of `base`, or merging `tip` into `base` cleanly leaves
/// `base`'s tree unchanged; that covers rebase and squash merges and sees content that only
/// merge commits carry. `git cherry` only counts commits for the message.
pub fn unlanded(repo: &Path, base: &str, tip: &str) -> Result<Option<String>> {
    if !git::ref_exists(repo, base) {
        bail!("base {base} does not exist");
    }
    let (is_ancestor, _) = git::run_status(repo, &["merge-base", "--is-ancestor", tip, base])?;
    if is_ancestor {
        return Ok(None);
    }
    let short = base
        .trim_start_matches("refs/remotes/")
        .trim_start_matches("refs/heads/");
    let version = git::run(repo, &["--version"])?;
    if !supports_isolated_merge(&version) {
        return Ok(Some(format!(
            "{version} is older than 2.40, so a merge into {short} cannot be judged without the \
             repo's merge drivers"
        )));
    }
    let base_sha = git::run(
        repo,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )?;
    let tip_sha = git::run(
        repo,
        &["rev-parse", "--verify", &format!("{tip}^{{commit}}")],
    )?;
    let merged = isolated_merge_tree(repo, &base_sha, &tip_sha)?;
    let base_tree = git::run(repo, &["rev-parse", &format!("{base_sha}^{{tree}}")])?;
    if merged.as_deref() == Some(base_tree.as_str()) {
        return Ok(None);
    }
    let pending = git::run(repo, &["cherry", base, tip])?
        .lines()
        .filter(|l| l.starts_with('+'))
        .count();
    Ok(Some(if pending > 0 {
        format!("{pending} commit(s) whose changes are not on {short}")
    } else {
        format!("changes in a merge commit, or reverted on {short}, are not on {short}")
    }))
}

/// Whether `git --version` output is at least 2.40, the first with `--attr-source`.
fn supports_isolated_merge(version: &str) -> bool {
    let mut nums = version
        .trim_start_matches("git version ")
        .split(['.', ' '])
        .map(|n| n.parse::<u32>().ok());
    match (nums.next().flatten(), nums.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= (2, 40),
        _ => false,
    }
}

/// The tree of a clean merge of `tip` into `base`, or `None` on conflict, judged by content
/// alone: it runs in a scratch repo borrowing `repo`'s objects, so no config, merge driver or
/// attribute (`.gitattributes`, `info/attributes`, global or system) of `repo` applies.
fn isolated_merge_tree(repo: &Path, base: &str, tip: &str) -> Result<Option<String>> {
    let objects = git::run(
        repo,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )?;
    let format = git::run(repo, &["rev-parse", "--show-object-format"])?;
    let scratch = tempfile::tempdir().context("creating a scratch repo for the merge")?;
    let dir = scratch.path();
    let git_in = |args: &[&str]| -> Result<(bool, String)> {
        let out = clean_git_env(std::process::Command::new("git"))
            .arg("-C")
            .arg(dir)
            .args(["-c", "core.attributesFile=/dev/null"])
            .args(args)
            .output()
            .with_context(|| format!("running git {}", args.join(" ")))?;
        let conflicted = args.contains(&"merge-tree") && out.status.code() == Some(1);
        if !out.status.success() && !conflicted {
            bail!(
                "git {} failed in the scratch repo: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        ))
    };
    git_in(&[
        "init",
        "--quiet",
        "--bare",
        &format!("--object-format={format}"),
    ])?;
    std::fs::write(dir.join("objects/info/alternates"), format!("{objects}\n"))
        .context("writing the scratch repo's alternates")?;
    let (_, empty) = git_in(&["hash-object", "-w", "-t", "tree", "/dev/null"])?;
    let (clean, out) = git_in(&[
        &format!("--attr-source={empty}"),
        "merge-tree",
        "--write-tree",
        "--no-messages",
        base,
        tip,
    ])?;
    Ok(clean.then(|| out.lines().next().unwrap_or_default().to_owned()))
}

/// Strips every environment variable that could point git at another repo or inject config.
fn clean_git_env(mut cmd: std::process::Command) -> std::process::Command {
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(|k| k.starts_with("GIT_")) {
            cmd.env_remove(k);
        }
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1");
    cmd
}

/// Directory names whose ignored contents count as rebuildable build output.
const BUILD_OUTPUT: [&str; 15] = [
    "target",
    "node_modules",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".next",
    ".turbo",
    ".gradle",
    ".tox",
    "coverage",
];
const IGNORED_JUNK: [&str; 1] = [".DS_Store"];

/// Whether an ignored path from `git status` is build output: a wholly ignored directory
/// (listed with a trailing `/`) with an allowlisted name, or a junk file.
fn is_build_output(path: &str) -> bool {
    let name = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if path.ends_with('/') {
        BUILD_OUTPUT.contains(&name)
    } else {
        IGNORED_JUNK.contains(&name)
    }
}

fn list_some(paths: &[String]) -> String {
    let more = paths.len().saturating_sub(IGNORED_SHOWN);
    let mut s = paths[..paths.len().min(IGNORED_SHOWN)].join(", ");
    if more > 0 {
        s.push_str(&format!(" and {more} more"));
    }
    s
}

/// Removes a clean, landed worktree. `Ok(Err(why))` means it was kept on purpose.
fn remove_worktree(repo: &Path, worktree: &str, base: &str) -> Result<Result<String, String>> {
    let wt = Path::new(worktree);
    let dirty = git::run(wt, &["status", "--porcelain=v1", "--untracked-files=all"])?;
    if !dirty.is_empty() {
        let n = dirty.lines().count();
        return Ok(Err(format!("{n} uncommitted or untracked path(s)")));
    }
    for marker in IN_PROGRESS {
        let p = git::run(
            wt,
            &["rev-parse", "--path-format=absolute", "--git-path", marker],
        )?;
        match Path::new(&p).try_exists() {
            Ok(false) => {}
            Ok(true) => return Ok(Err(format!("a git operation is in progress ({marker})"))),
            Err(e) => return Ok(Err(format!("could not check for {marker}: {e}"))),
        }
    }
    let head = git::run(wt, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    if let Some(why) = unlanded(repo, base, &head)? {
        return Ok(Err(why));
    }
    let (kept, output): (Vec<String>, Vec<String>) = git::run(
        wt,
        &[
            "status",
            "--porcelain=v1",
            "--ignored",
            "--untracked-files=normal",
        ],
    )?
    .lines()
    .filter_map(|l| l.strip_prefix("!! "))
    .map(str::to_owned)
    .partition(|p| !is_build_output(p));
    if !kept.is_empty() {
        return Ok(Err(format!(
            "ignored files that are not build output: {}",
            list_some(&kept)
        )));
    }
    git::run(repo, &["worktree", "remove", worktree])
        .context("git worktree remove (without --force)")?;
    let mut detail = format!("removed {worktree}; its work is on the base");
    if !output.is_empty() {
        detail.push_str(&format!("; build output deleted: {}", list_some(&output)));
    }
    Ok(Ok(detail))
}

/// Why `full` is in use by a rebase or bisect in any worktree, which shows it as detached,
/// or why that could not be ruled out.
fn branch_in_progress(repo: &Path, full: &str) -> Result<Option<String>> {
    let common = git::run(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = Path::new(&common);
    let mut gitdirs = vec![(common.to_owned(), repo.display().to_string())];
    let linked = common.join("worktrees");
    match std::fs::read_dir(&linked) {
        Ok(entries) => {
            for e in entries {
                let d = match e {
                    Ok(e) => e.path(),
                    Err(e) => return Ok(Some(unreadable(&linked, &e))),
                };
                let label = std::fs::read_to_string(d.join("gitdir"))
                    .ok()
                    .and_then(|g| {
                        Path::new(g.trim())
                            .parent()
                            .map(|p| p.display().to_string())
                    })
                    .unwrap_or_else(|| d.display().to_string());
                gitdirs.push((d, label));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Ok(Some(unreadable(&linked, &e))),
    }
    let short = full.trim_start_matches("refs/heads/");
    let update_ref = format!("update-ref {full}");
    let checks = [
        ("rebase-merge/head-name", false, full, "a rebase"),
        ("rebase-apply/head-name", false, full, "a rebase"),
        (
            "rebase-merge/update-refs",
            true,
            full,
            "a rebase --update-refs",
        ),
        (
            "rebase-merge/git-rebase-todo",
            true,
            &update_ref,
            "a rebase --update-refs",
        ),
        ("BISECT_START", false, short, "a bisect"),
    ];
    for (d, label) in gitdirs {
        for (file, any_line, want, what) in checks {
            let path = d.join(file);
            match std::fs::read_to_string(&path) {
                Ok(s) => {
                    let hit = if any_line {
                        s.lines().any(|l| l.trim() == want)
                    } else {
                        s.trim() == want
                    };
                    if hit {
                        return Ok(Some(format!("{what} of it is in progress in {label}")));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Ok(Some(unreadable(&path, &e))),
            }
        }
    }
    Ok(None)
}

fn unreadable(path: &Path, e: &std::io::Error) -> String {
    format!(
        "could not read {} ({e}), so a rebase or bisect of it cannot be ruled out",
        path.display()
    )
}

/// Deletes a landed branch that no worktree has checked out or is rebasing.
fn delete_branch(repo: &Path, branch: &str, base: &str) -> Result<Result<String, String>> {
    let full = format!("refs/heads/{branch}");
    if !git::ref_exists(repo, &full) {
        return Ok(Err("it no longer exists".into()));
    }
    let checked_out = git::run(repo, &["worktree", "list", "--porcelain"])?
        .lines()
        .any(|l| l.strip_prefix("branch ") == Some(full.as_str()));
    if checked_out {
        return Ok(Err("another worktree has it checked out".into()));
    }
    if let Some(why) = branch_in_progress(repo, &full)? {
        return Ok(Err(why));
    }
    let sha = git::run(
        repo,
        &["rev-parse", "--verify", &format!("{full}^{{commit}}")],
    )?;
    if let Some(why) = unlanded(repo, base, &sha)? {
        return Ok(Err(why));
    }
    delete_if_at(repo, branch, &sha)
}

/// Compare-and-swap delete: the ref goes only if it still points at the tested `sha`.
fn delete_if_at(repo: &Path, branch: &str, sha: &str) -> Result<Result<String, String>> {
    let full = format!("refs/heads/{branch}");
    let (deleted, _) = git::run_status(repo, &["update-ref", "-d", &full, sha])?;
    if deleted {
        return Ok(Ok(format!("deleted {branch} (was {sha})")));
    }
    if git::ref_exists(repo, &full) {
        return Ok(Err(format!(
            "it moved after the landed check (tested {sha})"
        )));
    }
    bail!("git update-ref -d {full} {sha} failed")
}

fn untrust(t: &TaskRow, worktree: &str) -> (Outcome, String) {
    if t.configs.is_empty() {
        return (Outcome::Skipped, "no Claude configs recorded".into());
    }
    let (mut removed, mut absent, mut failed) = (Vec::new(), Vec::new(), Vec::new());
    for c in &t.configs {
        match trust::untrust_worktree(Path::new(c), &t.repo_path, worktree) {
            Ok(trust::Untrusted::Removed) => removed.push(c.clone()),
            Ok(trust::Untrusted::NotPresent) => absent.push(c.clone()),
            Err(e) => failed.push(format!("{c}: {e:#}")),
        }
    }
    let mut parts = Vec::new();
    if !removed.is_empty() {
        parts.push(format!("removed {worktree} from {}", removed.join(", ")));
    }
    if !absent.is_empty() {
        parts.push(format!("not trusted in {}", absent.join(", ")));
    }
    if !failed.is_empty() {
        parts.push(format!("could not update {}", failed.join("; ")));
    }
    let outcome = if !failed.is_empty() {
        Outcome::Failed
    } else if removed.is_empty() {
        Outcome::Skipped
    } else {
        Outcome::Taken
    };
    (outcome, parts.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git_in(dir: &Path, args: &[&str]) -> String {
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
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn branch_that_moved_after_the_check_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_in(repo, &["init", "-q", "-b", "main"]);
        git_in(repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git_in(repo, &["branch", "sr/t-1"]);
        let tested = git_in(repo, &["rev-parse", "sr/t-1"]);
        git_in(repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
        git_in(repo, &["branch", "-f", "sr/t-1", "main"]);

        let got = delete_if_at(repo, "sr/t-1", &tested).unwrap();
        assert!(got.as_ref().is_err_and(|w| w.contains("moved")), "{got:?}");
        assert!(git::ref_exists(repo, "refs/heads/sr/t-1"));

        let now = git_in(repo, &["rev-parse", "sr/t-1"]);
        assert!(delete_if_at(repo, "sr/t-1", &now).unwrap().is_ok());
        assert!(!git::ref_exists(repo, "refs/heads/sr/t-1"));
    }

    /// `main` and `sr/t-1` both edit `lock` from "a\nb\n": main to `on_main`, the branch to
    /// `on_branch`. Returns the repo with `main` checked out.
    fn diverged_lock(on_main: &str, on_branch: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_in(repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("lock"), "a\nb\n").unwrap();
        git_in(repo, &["add", "lock"]);
        git_in(repo, &["commit", "-q", "-m", "one"]);
        git_in(repo, &["branch", "sr/t-1"]);
        std::fs::write(repo.join("lock"), on_main).unwrap();
        git_in(repo, &["commit", "-q", "-am", "main"]);
        git_in(repo, &["checkout", "-q", "sr/t-1"]);
        std::fs::write(repo.join("lock"), on_branch).unwrap();
        git_in(repo, &["commit", "-q", "-am", "branch"]);
        git_in(repo, &["checkout", "-q", "main"]);
        dir
    }

    #[test]
    fn repo_merge_drivers_do_not_decide_landed() {
        let dir = diverged_lock("a\nc\n", "a\nd\n");
        let repo = dir.path();
        git_in(repo, &["config", "merge.ours.driver", "true"]);
        std::fs::write(repo.join(".gitattributes"), "lock merge=ours\n").unwrap();
        git_in(repo, &["add", ".gitattributes"]);
        git_in(repo, &["commit", "-q", "-m", "attrs"]);
        let (ok, _) = git::run_status(
            repo,
            &[
                "merge-tree",
                "--write-tree",
                "--no-messages",
                "main",
                "sr/t-1",
            ],
        )
        .unwrap();
        assert!(
            ok,
            "the ours driver hides the branch's change from a plain merge-tree"
        );
        let got = unlanded(repo, "refs/heads/main", "sr/t-1").unwrap();
        assert!(got.is_some(), "{got:?}");
    }

    #[test]
    fn info_attributes_do_not_decide_landed() {
        let dir = diverged_lock("a\nc\n", "a\n");
        let repo = dir.path();
        std::fs::write(repo.join(".git/info/attributes"), "lock merge=union\n").unwrap();
        let got = unlanded(repo, "refs/heads/main", "sr/t-1").unwrap();
        assert!(got.is_some(), "{got:?}");
    }

    #[test]
    fn squashed_branch_is_landed() {
        let dir = diverged_lock("a\nc\n", "a\nc\n");
        assert_eq!(
            unlanded(dir.path(), "refs/heads/main", "sr/t-1").unwrap(),
            None
        );
    }

    #[test]
    fn isolated_merge_needs_git_2_40() {
        for v in [
            "git version 2.40.0",
            "git version 2.56.1",
            "git version 3.0.0",
        ] {
            assert!(supports_isolated_merge(v), "{v}");
        }
        for v in [
            "git version 2.39.5 (Apple Git-154)",
            "git version 1.99.9",
            "nonsense",
        ] {
            assert!(!supports_isolated_merge(v), "{v}");
        }
    }

    #[test]
    fn unreadable_rebase_state_keeps_the_branch() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_in(repo, &["init", "-q", "-b", "main"]);
        git_in(repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let full = "refs/heads/sr/t-1";
        assert_eq!(branch_in_progress(repo, full).unwrap(), None);

        std::fs::create_dir_all(repo.join(".git/rebase-merge/head-name")).unwrap();
        let got = branch_in_progress(repo, full).unwrap().unwrap();
        assert!(
            got.contains("could not read") && got.contains("head-name"),
            "{got}"
        );
        std::fs::remove_dir_all(repo.join(".git/rebase-merge")).unwrap();

        let linked = repo.join(".git/worktrees");
        std::fs::create_dir(&linked).unwrap();
        std::fs::set_permissions(&linked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = branch_in_progress(repo, full);
        std::fs::set_permissions(&linked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let got = got.unwrap().unwrap();
        assert!(
            got.contains("could not read") && got.contains("worktrees"),
            "{got}"
        );
    }

    #[test]
    fn build_output_allowlist() {
        for p in [
            "target/",
            "sub/node_modules/",
            "src/build/",
            ".DS_Store",
            "a/.DS_Store",
        ] {
            assert!(is_build_output(p), "{p}");
        }
        for p in [
            ".env",
            "config/local.toml",
            "target",
            "notes/",
            "target.txt",
            "build/x.log",
            "build/creds.local",
            "src/dist/notes.local",
            "dist/sub/",
            "node_modules/x/cache/",
        ] {
            assert!(!is_build_output(p), "{p}");
        }
    }
}
