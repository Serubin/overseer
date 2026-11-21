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
    let base_ref = base_ref(repo, &t);

    let (outcome, detail) = if opts.keep_worktree {
        (Outcome::Skipped, "--keep-worktree".to_owned())
    } else if !Path::new(&worktree).exists() {
        (Outcome::Skipped, format!("{worktree} is already gone"))
    } else {
        match remove_worktree(repo, &worktree, &base_ref) {
            Ok(Ok(d)) => (Outcome::Taken, d),
            Ok(Err(why)) => (Outcome::Skipped, format!("kept {worktree}: {why}")),
            Err(e) => (Outcome::Failed, format!("kept {worktree}: {e:#}")),
        }
    };
    step.record("worktree", outcome, &detail);
    let worktree_gone = !Path::new(&worktree).exists();

    let (outcome, detail) = match (&t.branch, opts.keep_worktree, worktree_gone) {
        (None, _, _) => (Outcome::Skipped, "the task has no branch".to_owned()),
        (_, true, _) => (Outcome::Skipped, "--keep-worktree".to_owned()),
        (Some(b), false, false) => (Outcome::Skipped, format!("kept {b}: its worktree remains")),
        (Some(b), false, true) => match delete_branch(repo, b, &base_ref) {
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
    let attempts: Vec<(i64, String, AttemptFacts, bool)> = conn
        .prepare(
            "SELECT a.id, a.orca_dispatch_id, a.outcome, a.orca_state, a.liveness,
                    EXISTS(SELECT 1 FROM task_event e
                           WHERE e.attempt_id = a.id AND e.kind = 'worker_released')
             FROM attempt a WHERE a.task_id = ?1 ORDER BY a.id",
        )?
        .query_map(params![id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                AttemptFacts::from_columns(r, 2)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let running: Vec<String> = attempts
        .iter()
        .filter(|a| a.2.is_running())
        .map(|a| a.1.clone())
        .collect();
    if !running.is_empty() {
        return Ok(Released::Running(running));
    }
    let (mut released, mut failed) = (Vec::new(), Vec::new());
    for (aid, dispatch, _, already) in attempts {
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
fn base_ref(repo: &Path, t: &TaskRow) -> String {
    if t.remote.is_some() {
        if let Err(e) = git::run(repo, &["fetch", "--quiet", "origin", &t.base]) {
            eprintln!(
                "sr: warning: {e:#}; judging against the last fetched origin/{}",
                t.base
            );
        }
        format!("refs/remotes/origin/{}", t.base)
    } else {
        format!("refs/heads/{}", t.base)
    }
}

/// `Ok(None)` when everything `tip` changes is already on `base`, else why not.
///
/// Patch-id matching (`git cherry`) covers rebases; a merge of `tip` into `base` that leaves
/// `base`'s tree unchanged covers squash merges. SHAs alone would miss both.
pub fn unlanded(repo: &Path, base: &str, tip: &str) -> Result<Option<String>> {
    if !git::ref_exists(repo, base) {
        bail!("base {base} does not exist");
    }
    let (is_ancestor, _) = git::run_status(repo, &["merge-base", "--is-ancestor", tip, base])?;
    if is_ancestor {
        return Ok(None);
    }
    let cherry = git::run(repo, &["cherry", base, tip])?;
    let pending = cherry.lines().filter(|l| l.starts_with('+')).count();
    if pending == 0 {
        return Ok(None);
    }
    let (clean, out) = git::run_status(
        repo,
        &["merge-tree", "--write-tree", "--no-messages", base, tip],
    )?;
    let merged_tree = out.lines().next().unwrap_or_default();
    let base_tree = git::run(repo, &["rev-parse", &format!("{base}^{{tree}}")])?;
    if clean && merged_tree == base_tree {
        return Ok(None);
    }
    let short = base
        .trim_start_matches("refs/remotes/")
        .trim_start_matches("refs/heads/");
    Ok(Some(format!(
        "{pending} commit(s) whose changes are not on {short}"
    )))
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
        if Path::new(&p).exists() {
            return Ok(Err(format!("a git operation is in progress ({marker})")));
        }
    }
    let head = git::run(wt, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    if let Some(why) = unlanded(repo, base, &head)? {
        return Ok(Err(why));
    }
    let ignored: Vec<String> = git::run(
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
    .collect();
    git::run(repo, &["worktree", "remove", worktree])
        .context("git worktree remove (without --force)")?;
    let mut detail = format!("removed {worktree}; its work is on the base");
    if !ignored.is_empty() {
        let more = ignored.len().saturating_sub(IGNORED_SHOWN);
        detail.push_str(&format!(
            "; ignored files deleted: {}{}",
            ignored[..ignored.len().min(IGNORED_SHOWN)].join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        ));
    }
    Ok(Ok(detail))
}

/// Deletes a landed branch that no worktree has checked out. The delete is a compare-and-swap
/// on the tested SHA, so a branch that moved after the check is kept.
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
    let sha = git::run(
        repo,
        &["rev-parse", "--verify", &format!("{full}^{{commit}}")],
    )?;
    if let Some(why) = unlanded(repo, base, &sha)? {
        return Ok(Err(why));
    }
    git::run(repo, &["update-ref", "-d", &full, &sha])?;
    Ok(Ok(format!("deleted {branch} (was {sha})")))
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
