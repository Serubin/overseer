//! Cleanup after `sr task done|cancel` (D-12, D-13, D-21): terminals, worktree, build output,
//! branch, trust.

use std::cell::{OnceCell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::done::{self, DoneWhen, Gate, Uncheckable, Verdict};
use crate::orca::Orca;
use crate::procs::{self, Probe, Scan};
use crate::push::StackGate;
use crate::reclaim::{self, Inodes, is_build_output, list_some, nested_repos};
use crate::status::AttemptFacts;
use crate::{durable, git, lean, orca, store, trust};

/// The repo state files that mean a git operation is still in progress in a worktree.
pub(crate) const IN_PROGRESS: [&str; 6] = [
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
];

#[derive(Clone)]
pub struct Options {
    pub keep_worktree: bool,
    /// False when Orca could not be read, so running workers cannot be ruled out.
    pub orca_state_fresh: bool,
    /// `--worker-ended`: the user confirms that a worker Orca no longer reports, or keeps as
    /// `retained`, has ended; sr still requires its terminal to be shown as ended or stale.
    pub worker_ended: bool,
    /// The workspace a rerun must confirm, when the task is in another one (D-11).
    pub rerun_workspace: Option<String>,
    /// Bounds every network and Orca call; set for automatic closes so nothing hangs a command.
    pub deadline: Option<Instant>,
    /// Print step lines to stderr, so a command's own stdout (JSON, say) stays clean.
    pub to_stderr: bool,
    /// The only commit the worktree's HEAD and the branch tip may be at to be removed.
    pub expect_tip: Option<String>,
    /// The process scan shared by every attempt, and by every task of one command (D-27).
    pub scan: ScanCell,
    /// Delete a stack task's merged layer branches on origin (D-28); set only by an explicit
    /// `sr stack cleanup` or `sr task cleanup` of the stack task, never with `--keep-remote`.
    pub remote_layers: bool,
    /// Set by `run_with` for a stack task, so retry hints keep its origin branches (callers
    /// pass false).
    pub stack_task: bool,
}

/// One lazily-made process scan, shared by clones.
#[derive(Clone, Default)]
pub struct ScanCell(Rc<OnceCell<Scan>>);

impl ScanCell {
    fn get(&self) -> &Scan {
        self.0.get_or_init(|| procs::scan(sccache_bin().as_deref()))
    }
}

/// The sccache binary sr injects into Rust workers; its shared server inherits a worker's
/// terminal handle and outlives it, so the probe ignores it.
fn sccache_bin() -> Option<PathBuf> {
    match crate::config::load().ok()?.build.sccache_state() {
        crate::config::Sccache::On { bin, .. } => Some(bin),
        crate::config::Sccache::Off(_) => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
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

/// Why a step kept something: a rule sr honoured (`skipped`), or an error that stopped it
/// deciding (`failed`), which `Uncheckable` says no retry can clear.
#[derive(Debug)]
pub(crate) enum Hold {
    Keep(String),
    Error(String),
    Uncheckable(String, Uncheckable),
}

impl Hold {
    pub(crate) fn outcome(&self) -> Outcome {
        match self {
            Hold::Keep(_) => Outcome::Skipped,
            Hold::Error(_) | Hold::Uncheckable(..) => Outcome::Failed,
        }
    }

    pub(crate) fn why(&self) -> &str {
        match self {
            Hold::Keep(w) | Hold::Error(w) | Hold::Uncheckable(w, _) => w,
        }
    }
}

struct Step<'a> {
    conn: &'a Connection,
    task_id: i64,
    to_stderr: bool,
    failed: RefCell<Vec<String>>,
    uncheckable: RefCell<Option<(Uncheckable, Vec<String>)>>,
    results: RefCell<Vec<StepResult>>,
    terminals_held: std::cell::Cell<bool>,
}

/// One step's outcome, as recorded.
#[derive(Debug, Clone)]
pub struct StepResult {
    pub step: String,
    pub outcome: &'static str,
    pub detail: String,
}

/// What a cleanup run did. A step sr chose not to take (`skipped`: a rule kept the work, or
/// `--keep-worktree`) is not a failure; a step that errored (`failed`) is.
#[must_use]
pub struct Report {
    /// The steps whose outcome was `failed`, in the order they ran.
    pub failed: Vec<String>,
    /// Set when steps failed because the repo's done-when rule cannot be checked for it, with
    /// those steps.
    pub uncheckable: Option<(Uncheckable, Vec<String>)>,
    /// Every step that ran, in order.
    pub steps: Vec<StepResult>,
    /// Set when the terminals step kept everything: a worker may still be running.
    pub terminals_held: bool,
}

impl Report {
    /// What to do before rerunning `rerun`, e.g. `sr task cleanup T-1`.
    pub fn next_step(&self, rerun: &str) -> String {
        let Some((u, steps)) = &self.uncheckable else {
            return format!("fix the cause, then run `{rerun}`");
        };
        let rest = if self.failed.iter().all(|f| steps.contains(f)) {
            ""
        } else {
            " and fix the cause of the other failures"
        };
        format!(
            "done-when {} cannot be checked for this repo, so this fails until the work lands; \
             switch with `sr repo set --done-when {}`{rest}, then run `{rerun}`",
            u.rule.as_str(),
            u.instead.as_str()
        )
    }
}

impl Step<'_> {
    /// `hold`'s outcome and reason for `step`, noting a rule that cannot be checked.
    fn held(&self, step: &str, hold: &Hold) -> Outcome {
        if let Hold::Uncheckable(_, u) = hold {
            let mut slot = self.uncheckable.borrow_mut();
            slot.get_or_insert_with(|| (*u, Vec::new()))
                .1
                .push(step.to_owned());
        }
        hold.outcome()
    }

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
            errln!("sr: warning: could not record {kind}: {e:#}");
        }
        self.results.borrow_mut().push(StepResult {
            step: step.to_owned(),
            outcome: outcome.as_str(),
            detail: detail.to_owned(),
        });
        let line = format!("cleanup  {step:<9} {body}");
        if outcome == Outcome::Failed {
            self.failed.borrow_mut().push(step.to_owned());
            errln!("sr: warning: {line}");
        } else if self.to_stderr {
            errln!("{line}");
        } else {
            outln!("{}", crate::design::escape(&line));
        }
    }
}

/// A task's jj workspace, which only exists in jj mode `workers`.
struct Jj<'a> {
    repo: &'a Path,
    name: String,
}

/// Names of the entries jj itself puts in a workspace's `.jj` folder, as `git status` lists them.
const JJ_OWN: [&str; 3] = [".jj/.gitignore", ".jj/repo", ".jj/working_copy/"];

fn jj_of<'a>(conn: &Connection, id: i64, repo: &'a Path) -> Option<Jj<'a>> {
    matches!(crate::jj::tip_mode(conn, id), Ok(crate::jj::Mode::Workers)).then(|| Jj {
        repo,
        name: crate::jj::workspace_name(id),
    })
}

struct TaskRow {
    kind: String,
    start_sha: Option<String>,
    worktree: Option<String>,
    branch: Option<String>,
    trunk: String,
    repo_path: String,
    remote: Option<String>,
    done_when: Option<String>,
    shared: Vec<String>,
    configs: Vec<String>,
}

fn load(conn: &Connection, id: i64) -> Result<TaskRow> {
    let (worktree, branch, trunk, repo_path, remote, done_when, ws_id, kind, start_sha) = conn
        .query_row(
        "SELECT t.worktree, t.branch, r.default_base, r.path, r.remote, r.done_when, w.id, t.kind,
                t.start_sha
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
                r.get(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        },
    )?;
    let configs = conn
        .prepare("SELECT path FROM workspace_claude_config WHERE workspace_id = ?1 ORDER BY path")?
        .query_map(params![ws_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let shared = shared_branches(conn, id)?;
    Ok(TaskRow {
        kind,
        start_sha,
        worktree,
        branch,
        trunk,
        repo_path,
        remote,
        done_when,
        shared,
        configs,
    })
}

/// Branches of the task's repo that are never this task's own: the trunk, every task base,
/// every workspace's branch and every other task's branch.
pub(crate) fn shared_branches(conn: &Connection, id: i64) -> Result<Vec<String>> {
    let names = conn
        .prepare(
            "WITH me AS (SELECT w.repo_id FROM task t JOIN workspace w ON w.id = t.workspace_id
                         WHERE t.id = ?1),
                  ws AS (SELECT w.* FROM workspace w JOIN me ON w.repo_id = me.repo_id),
                  ts AS (SELECT t.* FROM task t JOIN ws ON ws.id = t.workspace_id)
             SELECT r.default_base FROM repo r JOIN me ON r.id = me.repo_id
             UNION SELECT base FROM ts WHERE base IS NOT NULL
             UNION SELECT branch FROM ts WHERE branch IS NOT NULL AND id != ?1
             UNION SELECT branch FROM ws WHERE branch IS NOT NULL",
        )?
        .query_map(params![id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names
        .into_iter()
        .map(|b| {
            b.strip_prefix("refs/heads/")
                .map_or(b.clone(), str::to_owned)
        })
        .collect())
}

/// Open tasks of the same repo that started from `branch`, by `--after` this task or by
/// `--base-local` naming it; the branch is their base and a successor's pin and merge need it.
fn open_local_dependents(conn: &Connection, id: i64, branch: &str) -> Result<Vec<i64>> {
    let ids = conn
        .prepare(
            "SELECT t.id FROM task t JOIN workspace w ON w.id = t.workspace_id
             WHERE w.repo_id = (SELECT w2.repo_id FROM task t2
                                JOIN workspace w2 ON w2.id = t2.workspace_id WHERE t2.id = ?1)
               AND t.id != ?1
               AND (t.base_task_id = ?1 OR (t.base_kind = 'local' AND t.base = ?2))
             ORDER BY t.id",
        )?
        .query_map(params![id, branch], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut open = Vec::new();
    for n in ids {
        if !matches!(
            crate::status::task_status(conn, n)?,
            crate::status::Status::Done | crate::status::Status::Canceled
        ) {
            open.push(n);
        }
    }
    Ok(open)
}

/// Runs every cleanup step for a task that has just been closed. A failed step never stops
/// the rest: each step's result, including failures, is recorded as a `cleanup_*` event.
pub fn run(conn: &Connection, orca: &Orca, id: i64, opts: &Options) -> Report {
    run_with(conn, orca, id, opts, None)
}

/// `run`, testing tips with `gate` when given, so fetches it already made are not repeated.
pub fn run_with(
    conn: &Connection,
    orca: &Orca,
    id: i64,
    opts: &Options,
    gate: Option<Gate>,
) -> Report {
    let mut stacked = opts.clone();
    stacked.stack_task = crate::flow::is_stack_task(conn, id).unwrap_or(false);
    let opts = &stacked;
    let step = Step {
        conn,
        task_id: id,
        to_stderr: opts.to_stderr,
        failed: RefCell::new(Vec::new()),
        uncheckable: RefCell::new(None),
        results: RefCell::new(Vec::new()),
        terminals_held: std::cell::Cell::new(false),
    };
    steps(conn, orca, id, opts, gate, &step);
    // A finished cleanup makes the cached list hint stale.
    let _ = conn.execute("DELETE FROM cleanup_hint WHERE task_id = ?1", params![id]);
    Report {
        failed: step.failed.into_inner(),
        uncheckable: step.uncheckable.into_inner(),
        steps: step.results.into_inner(),
        terminals_held: step.terminals_held.get(),
    }
}

fn steps(conn: &Connection, orca: &Orca, id: i64, opts: &Options, gate: Option<Gate>, step: &Step) {
    let t = match load(conn, id) {
        Ok(t) => t,
        Err(e) => {
            step.record("all", Outcome::Failed, &format!("loading the task: {e:#}"));
            return;
        }
    };
    let skip_rest = |why: &str| {
        for s in ["worktree", "build", "branch", "trust"] {
            step.record(s, Outcome::Skipped, why);
        }
        if crate::extras::has_open(conn, id).unwrap_or(false) {
            step.record(EXTRA_STEP, Outcome::Skipped, why);
        }
        if t.kind == "stack" {
            for s in ["remote", "layers"] {
                step.record(s, Outcome::Skipped, why);
            }
        }
    };

    if !opts.orca_state_fresh {
        step.terminals_held.set(true);
        step.record(
            "terminals",
            Outcome::Failed,
            "could not read Orca's worker list, so a running worker cannot be ruled out",
        );
        skip_rest("Orca state unknown");
        return;
    }
    let mut build_only: Option<String> = None;
    match release_terminals(conn, orca, id, opts) {
        Ok(Released::Running { why, error }) => {
            let outcome = if error {
                Outcome::Failed
            } else {
                Outcome::Skipped
            };
            step.terminals_held.set(true);
            step.record("terminals", outcome, &why.join("; "));
            skip_rest("a worker is still running");
            return;
        }
        Ok(Released::Done {
            released,
            failed,
            build_only: kept,
        }) => {
            let mut parts = Vec::new();
            if !released.is_empty() {
                parts.push(format!("released {}", released.join(", ")));
            }
            if !failed.is_empty() {
                parts.push(format!("could not release {}", failed.join("; ")));
            }
            parts.extend(kept.iter().cloned());
            let detail = if parts.is_empty() {
                "no unreleased worker terminals".to_owned()
            } else {
                parts.join("; ")
            };
            let outcome = match (released.is_empty(), failed.is_empty()) {
                (_, false) => Outcome::Failed,
                (false, true) => Outcome::Taken,
                (true, true) => Outcome::Skipped,
            };
            step.record("terminals", outcome, &detail);
            if !kept.is_empty() {
                build_only = Some(format!(
                    "{}; only build output is reclaimed",
                    kept.join("; ")
                ));
            }
        }
        Err(e) => {
            step.terminals_held.set(true);
            step.record("terminals", Outcome::Failed, &format!("{e:#}"));
            skip_rest("releasing terminals failed, so a running worker cannot be ruled out");
            return;
        }
    }

    let Some(worktree) = t.worktree.clone() else {
        skip_rest("the task never had a worktree");
        return;
    };
    let repo = Path::new(&t.repo_path);
    let jj = jj_of(conn, id, repo);
    let gate = match gate {
        _ if opts.keep_worktree => Err(Hold::Keep("--keep-worktree".to_owned())),
        _ if build_only.is_some() => Err(Hold::Keep(build_only.clone().unwrap_or_default())),
        Some(g) => Ok(g),
        None => gate_for(conn, id, repo, &t, opts.deadline),
    };

    let claim = match lean::claim(conn, id, &worktree) {
        Ok(c) => c,
        Err(e) => {
            errln!("sr: warning: could not read the lean record of T-{id}: {e:#}");
            None
        }
    };
    let unknown = |e: &std::io::Error| format!("could not tell whether {worktree} exists ({e})");
    let mut gate_failed_worktree = false;
    let (outcome, detail) = if opts.keep_worktree {
        (Outcome::Skipped, "--keep-worktree".to_owned())
    } else if let Some(why) = &build_only {
        (Outcome::Skipped, why.clone())
    } else if let Err(e) = Path::new(&worktree).try_exists() {
        (Outcome::Failed, unknown(&e))
    } else if !Path::new(&worktree).exists() {
        gone_worktree(repo, &worktree)
    } else {
        match &gate {
            Err(h) => {
                gate_failed_worktree = h.outcome() == Outcome::Failed;
                (h.outcome(), format!("kept {worktree}: {}", h.why()))
            }
            Ok(gate) => match remove_worktree(
                repo,
                &worktree,
                gate,
                opts.expect_tip.as_deref(),
                claim.as_ref(),
                jj.as_ref(),
                &crate::config::load()
                    .map(|c| c.cleanup.durable)
                    .map_err(|e| format!("{e:#}")),
            ) {
                Ok(Ok(d)) => {
                    if let Err(e) = lean::forget(conn, id, &worktree) {
                        errln!("sr: warning: could not clear the lean record of T-{id}: {e:#}");
                    }
                    (Outcome::Taken, d)
                }
                Ok(Err(h)) => {
                    let h = doc_hold(&t, id, h);
                    (
                        step.held("worktree", &h),
                        format!("kept {worktree}: {}", h.why()),
                    )
                }
                Err(e) => (Outcome::Failed, format!("kept {worktree}: {e:#}")),
            },
        }
    };
    step.record("worktree", outcome, &detail);
    let worktree_failed = outcome == Outcome::Failed;
    let worktree_removed = outcome == Outcome::Taken;
    let (worktree_gone, gone_err) = match Path::new(&worktree).try_exists() {
        Ok(exists) => (!exists, None),
        Err(e) => (false, Some(unknown(&e))),
    };

    if let Some(jj) = &jj {
        let (outcome, detail) = if let Some(why) = &gone_err {
            (Outcome::Skipped, why.clone())
        } else if !worktree_gone {
            (Outcome::Skipped, "the worktree remains".to_owned())
        } else {
            forget_jj_workspace(jj)
        };
        step.record(JJ_STEP, outcome, &detail);
    }

    let tree = if let Some(why) = &gone_err {
        (Outcome::Skipped, why.clone())
    } else if worktree_removed {
        (Outcome::Skipped, "the worktree was removed".to_owned())
    } else if worktree_gone {
        (Outcome::Skipped, format!("{worktree} is already gone"))
    } else {
        match managed_by_sr(conn, &t.repo_path, &worktree) {
            Ok(()) => delete_build_output(&worktree),
            Err(why) => (
                Outcome::Skipped,
                format!("kept {worktree}: not a worktree sr manages ({why})"),
            ),
        }
    };
    let (outcome, detail) = with_target_dir(conn, id, tree);
    step.record("build", outcome, &detail);
    reclaim::mark_handled(conn, id);
    extra_worktrees(conn, orca, id, &t, opts, build_only.as_deref(), step);

    let dependents = t
        .branch
        .as_deref()
        .map_or(Ok(Vec::new()), |b| open_local_dependents(conn, id, b));
    let (outcome, detail) = match (&t.branch, &gate, worktree_gone) {
        (None, _, _) => (Outcome::Skipped, "the task has no branch".to_owned()),
        (Some(b), _, _) if let Err(e) = &dependents => {
            (Outcome::Failed, format!("kept {b}: {e:#}"))
        }
        (Some(b), _, _)
            if let Ok(d) = &dependents
                && !d.is_empty() =>
        {
            let names: Vec<String> = d.iter().map(|n| format!("T-{n}")).collect();
            (
                Outcome::Skipped,
                format!("kept {b}: local base of {}", names.join(", ")),
            )
        }
        (Some(_), _, _) if opts.keep_worktree => (Outcome::Skipped, "--keep-worktree".to_owned()),
        // A failure the worktree step already counted is not counted twice.
        (Some(b), _, _) if let Some(why) = &gone_err => (
            if worktree_failed {
                Outcome::Skipped
            } else {
                Outcome::Failed
            },
            format!("kept {b}: {why}"),
        ),
        (Some(b), Err(h), _) if gate_failed_worktree => (
            Outcome::Skipped,
            format!("kept {b}: {} (the worktree step failed on it)", h.why()),
        ),
        (Some(b), Err(h), _) => (h.outcome(), format!("kept {b}: {}", h.why())),
        (Some(b), Ok(_), false) => (Outcome::Skipped, format!("kept {b}: its worktree remains")),
        (Some(b), Ok(gate), true) => match delete_branch(repo, b, gate, opts.expect_tip.as_deref())
        {
            Ok(Ok(d)) => (Outcome::Taken, d),
            Ok(Err(h)) => {
                let h = doc_hold(&t, id, h);
                (step.held("branch", &h), format!("kept {b}: {}", h.why()))
            }
            Err(e) => (Outcome::Failed, format!("kept {b}: {e:#}")),
        },
    };
    step.record("branch", outcome, &detail);
    if let Some(url) = gate.as_ref().ok().and_then(Gate::pr_url)
        && let Err(e) = conn.execute(
            "UPDATE task SET pr_url = ?2 WHERE id = ?1",
            params![id, url],
        )
    {
        errln!("sr: warning: could not record the PR of T-{id}: {e:#}");
    }

    let (outcome, detail) = if opts.keep_worktree {
        (
            Outcome::Skipped,
            "--keep-worktree; the worktree remains".to_owned(),
        )
    } else if let Some(why) = &gone_err {
        (Outcome::Skipped, why.clone())
    } else if let Some(why) = &build_only {
        (Outcome::Skipped, why.clone())
    } else if !worktree_gone {
        (Outcome::Skipped, "the worktree remains".to_owned())
    } else {
        untrust(&t, &worktree)
    };
    step.record("trust", outcome, &detail);

    if t.kind == "stack" {
        let (outcome, detail) =
            crate::stack_cleanup::remote(conn, id, repo, opts.remote_layers, opts.deadline);
        step.record("remote", outcome, &detail);
        let (outcome, detail) = if opts.keep_worktree {
            (Outcome::Skipped, "--keep-worktree".to_owned())
        } else if let Some(why) = &build_only {
            (Outcome::Skipped, why.clone())
        } else {
            crate::stack_cleanup::layers(conn, id, repo, opts.deadline, gate.as_ref().ok())
        };
        step.record("layers", outcome, &detail);
    }
}

const EXTRA_STEP: &str = "extra_worktree";
const JJ_STEP: &str = "jj_workspace";

/// Drops jj's entry for a workspace whose folder is gone, if it is still listed.
fn forget_jj_workspace(jj: &Jj) -> (Outcome, String) {
    match crate::jj::workspace_listed(jj.repo, &jj.name) {
        Ok(false) => (Outcome::Skipped, format!("jj has no workspace {}", jj.name)),
        Ok(true) => match crate::jj::forget_workspace(jj.repo, &jj.name) {
            Ok(()) => (
                Outcome::Taken,
                format!("forgot the jj workspace {}", jj.name),
            ),
            Err(e) => (
                Outcome::Failed,
                format!(
                    "could not forget the jj workspace {}: {e:#}. Run `sr task cleanup` again.",
                    jj.name
                ),
            ),
        },
        Err(e) => (
            Outcome::Failed,
            format!("could not read jj's workspace list: {e:#}"),
        ),
    }
}

/// Settles the worktrees the task's workers made besides its own (D-61), one line each. A task
/// with none records nothing.
fn extra_worktrees(
    conn: &Connection,
    orca: &Orca,
    id: i64,
    t: &TaskRow,
    opts: &Options,
    build_only: Option<&str>,
    step: &Step,
) {
    match crate::extras::has_open(conn, id) {
        Ok(false) => return,
        Ok(true) => {}
        Err(e) => {
            step.record(EXTRA_STEP, Outcome::Failed, &format!("{e:#}"));
            return;
        }
    }
    if opts.keep_worktree {
        step.record(EXTRA_STEP, Outcome::Skipped, "--keep-worktree");
        return;
    }
    if let Some(why) = build_only {
        step.record(EXTRA_STEP, Outcome::Skipped, why);
        return;
    }
    let (paths, runtime) = crate::extras::read_orca(orca, opts.deadline);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let owners = match crate::extras::Owners::load(conn, &t.repo_path, paths, home.as_deref()) {
        Ok(o) => o,
        Err(e) => {
            step.record(EXTRA_STEP, Outcome::Failed, &format!("{e:#}"));
            return;
        }
    };
    let runtime = runtime.or_else(procs::own_runtime);
    let durable = crate::config::load()
        .map(|c| c.cleanup.durable)
        .map_err(|e| format!("{e:#}"));
    let settled = crate::extras::settle(&crate::extras::Settle {
        conn,
        task_id: id,
        repo: Path::new(&t.repo_path),
        owners: &owners,
        scan: opts.scan.get(),
        runtime: runtime.as_deref(),
        durable: &durable,
    });
    match settled {
        Ok(lines) => {
            for l in lines {
                step.record(EXTRA_STEP, l.outcome, &l.detail);
            }
        }
        Err(e) => step.record(EXTRA_STEP, Outcome::Failed, &format!("{e:#}")),
    }
}

/// What cleanup of a closed task would still have to deal with: `worktree` while its directory
/// exists, `branch` while its ref does, `terminals` while an attempt's terminal is unreleased,
/// `extra_worktree` while one of its workers' extra worktrees, or a branch made for one, is
/// unsettled, `jj_workspace` while jj still lists the task's workspace, `layers` while a stack
/// task's layer refs exist.
pub fn leftovers(conn: &Connection, id: i64) -> Result<Vec<&'static str>> {
    let (worktree, branch, repo): (Option<String>, Option<String>, String) = conn.query_row(
        "SELECT t.worktree, t.branch, r.path
         FROM task t JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
         WHERE t.id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut left = Vec::new();
    let had_worktree = worktree.is_some();
    if worktree.is_some_and(|w| std::fs::symlink_metadata(w).is_ok()) {
        left.push("worktree");
    }
    if let Some(b) = branch {
        let b = b.strip_prefix("refs/heads/").unwrap_or(&b);
        if git::ref_exists(Path::new(&repo), &format!("refs/heads/{b}")) {
            left.push("branch");
        }
    }
    if !unreleased_attempts(conn, id)?.is_empty() {
        left.push("terminals");
    }
    if crate::extras::has_open(conn, id)? {
        left.push(EXTRA_STEP);
    }
    // An unreadable list counts as listed: cleanup reports why when it reruns.
    if had_worktree
        && let Some(jj) = jj_of(conn, id, Path::new(&repo))
        && crate::jj::workspace_listed(jj.repo, &jj.name).unwrap_or(true)
    {
        left.push(JJ_STEP);
    }
    if crate::stack_cleanup::layers_remain(conn, id, Path::new(&repo))? {
        left.push("layers");
    }
    Ok(left)
}

/// Attempts that may still have a live terminal sr has not released, with their recorded
/// terminal handle.
fn unreleased_attempts(conn: &Connection, id: i64) -> Result<Vec<(String, Option<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT a.outcome, a.orca_state, a.liveness,
                EXISTS(SELECT 1 FROM task_event e
                       WHERE e.attempt_id = a.id AND e.kind = 'worker_released'),
                EXISTS(SELECT 1 FROM task_event e
                       WHERE e.attempt_id = a.id AND e.kind = 'attempt_failed'),
                a.orca_dispatch_id, a.terminal
         FROM attempt a WHERE a.task_id = ?1 ORDER BY a.id",
    )?;
    let rows = stmt.query_map(params![id], |r| {
        Ok((
            AttemptFacts::from_columns(r, 0)?,
            r.get::<_, bool>(3)?,
            r.get::<_, bool>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<String>>(6)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (facts, released, start_failed, dispatch, terminal) = row?;
        if !released && !start_failed && facts.may_be_live() {
            out.push((dispatch, terminal));
        }
    }
    Ok(out)
}

/// Whether cleanup would now remove a closed task's worktree and branch, judged without
/// network, Orca calls or writes to the worktree (D-27). Advisory: cleanup asks Orca again.
pub fn offline_verdict(conn: &Connection, id: i64, scan: &ScanCell) -> Result<(bool, String)> {
    let t = load(conn, id)?;
    let no = |why: String| Ok((false, why));
    let wt = t.worktree.as_deref().map(Path::new);
    for (dispatch, handle) in unreleased_attempts(conn, id)? {
        let Some(h) = handle else {
            return no(format!(
                "worker {dispatch} has no recorded terminal, so only Orca can say it ended"
            ));
        };
        match scan
            .get()
            .probe(Some(&h), wt, procs::own_runtime().as_deref())
        {
            Probe::NoneFound { .. } => {}
            Probe::Found(found) => {
                let names: Vec<String> = found.iter().map(procs::Match::describe).collect();
                return no(format!(
                    "processes of worker {dispatch} are still running ({})",
                    names.join("; ")
                ));
            }
            Probe::Inconclusive(why) => {
                return no(format!(
                    "cannot tell without Orca whether worker {dispatch} ended: {why}"
                ));
            }
        }
    }
    let repo = Path::new(&t.repo_path);
    let pr_url: Option<String> =
        conn.query_row("SELECT pr_url FROM task WHERE id = ?1", params![id], |r| {
            r.get(0)
        })?;
    let gate = match gate_for(conn, id, repo, &t, None) {
        Ok(g) => g.offline(pr_url),
        Err(h) => return no(h.why().to_owned()),
    };
    if let Some(w) = wt.filter(|w| w.exists()) {
        let claim = lean::claim(conn, id, &w.to_string_lossy()).ok().flatten();
        let durable = crate::config::load()
            .map(|c| c.cleanup.durable)
            .map_err(|e| format!("{e:#}"));
        let jj = jj_of(conn, id, repo);
        match preflight(w, &gate, None, claim.as_ref(), jj.as_ref(), &durable) {
            Ok(Ok(_)) => {}
            Ok(Err(h)) => return no(h.why().to_owned()),
            Err(e) => return no(format!("{e:#}")),
        }
    }
    if let Some(b) = &t.branch
        && let Ok(tip) = raw_commit(repo, &format!("refs/heads/{b}"))
    {
        match gate_says(&gate, &tip) {
            Ok(Ok(_)) => {}
            Ok(Err(h)) => return no(h.why().to_owned()),
            Err(e) => return no(format!("{e:#}")),
        }
    }
    Ok((true, "cleanup would remove it now".to_owned()))
}

/// Whether the task's latest worktree step, or latest extra-worktree step, was skipped because
/// of `--keep-worktree`.
pub fn kept_on_request(conn: &Connection, id: i64) -> Result<bool> {
    for kind in ["cleanup_worktree", "cleanup_extra_worktree"] {
        let body: Option<Option<String>> = conn
            .query_row(
                "SELECT body FROM task_event WHERE task_id = ?1 AND kind = ?2
                 ORDER BY id DESC LIMIT 1",
                params![id, kind],
                |r| r.get(0),
            )
            .optional()?;
        if body
            .flatten()
            .is_some_and(|b| b.starts_with("skipped: --keep-worktree"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A worktree whose directory is gone: drops git's stale registration of that one worktree, so
/// its branch no longer looks checked out there. Other stale registrations are left alone.
fn gone_worktree(repo: &Path, worktree: &str) -> (Outcome, String) {
    let gone = format!("{worktree} is already gone");
    let Ok(list) = git::worktree_list(repo) else {
        return (Outcome::Skipped, gone);
    };
    let Some(ours) = list
        .iter()
        .find(|w| Path::new(&w.path) == Path::new(worktree))
        .filter(|w| w.prunable.is_some())
    else {
        return (Outcome::Skipped, gone);
    };
    if ours.locked.is_some() {
        return (
            Outcome::Skipped,
            format!(
                "{gone}, but git has its registration locked; unlock it with `git worktree unlock {worktree}` to prune it"
            ),
        );
    }
    match git::run(repo, &["worktree", "remove", "--", worktree]) {
        Ok(_) => (
            Outcome::Taken,
            format!("pruned the stale registration of {worktree}"),
        ),
        Err(e) => (
            Outcome::Failed,
            format!("{gone}; git worktree remove: {e:#}"),
        ),
    }
}

/// Whether `worktree` is registered with the task's repo, so a directory that merely sits at
/// the recorded path is never emptied.
fn managed_by_sr(conn: &Connection, repo: &str, worktree: &str) -> Result<(), String> {
    let off_limits = reclaim::off_limits(conn).map_err(|e| format!("{e:#}"))?;
    reclaim::managed(worktree, &reclaim::worktrees_of(repo), &off_limits)
}

/// Adds the task's recorded target directory to the build step: it goes whether or not the
/// worktree does, under the same live-worker rules the terminals step already applied.
fn with_target_dir(conn: &Connection, id: i64, tree: (Outcome, String)) -> (Outcome, String) {
    let found = reclaim::Ground::new(conn)
        .and_then(|g| reclaim::target_output(conn, id, false, &mut Inodes::new(), &g));
    let t = match found {
        Ok(Some(t)) => t,
        Ok(None) => return tree,
        Err(e) => return (Outcome::Failed, format!("{}; target dir: {e:#}", tree.1)),
    };
    let (tree_outcome, tree_detail) = tree;
    let trivial = tree_detail == "no build output"
        || tree_detail == "the worktree was removed"
        || tree_detail.ends_with(" is already gone");
    let mut parts = Vec::new();
    if !trivial {
        parts.push(tree_detail);
    }
    let lead = if t.deleted && tree_outcome != Outcome::Taken {
        "deleted "
    } else {
        ""
    };
    parts.push(format!("{lead}{}", t.describe(false)));
    let outcome = if tree_outcome == Outcome::Failed || t.error.is_some() {
        Outcome::Failed
    } else if tree_outcome == Outcome::Taken || t.deleted {
        Outcome::Taken
    } else {
        Outcome::Skipped
    };
    (outcome, parts.join("; "))
}

/// Deletes the build output of a worktree cleanup kept, whatever the reason.
fn delete_build_output(worktree: &str) -> (Outcome, String) {
    let r = reclaim::build_output(Path::new(worktree), false, &mut Inodes::new());
    let mut parts = Vec::new();
    if !r.deleted.is_empty() {
        parts.push(format!(
            "deleted {} ({} freed)",
            list_some(&r.deleted),
            reclaim::size(r.bytes)
        ));
    }
    if !r.skipped.is_empty() {
        parts.push(format!("kept {}", r.skipped.join("; ")));
    }
    if let Some(e) = r.error {
        parts.push(e);
        return (Outcome::Failed, parts.join("; "));
    }
    match (r.deleted.is_empty(), r.skipped.is_empty()) {
        (true, true) => (Outcome::Skipped, "no build output".to_owned()),
        (true, false) => (Outcome::Skipped, format!("nothing deleted; {}", parts[0])),
        (false, _) => (Outcome::Taken, parts.join("; ")),
    }
}

/// For a doc task, work in its worktree or branch is an error to report, not a rule's keep.
fn doc_hold(t: &TaskRow, id: i64, h: Hold) -> Hold {
    match h {
        Hold::Keep(why)
            if matches!(t.kind.as_str(), "doc" | "check")
                && why != "it no longer exists"
                && why != "another worktree has it checked out" =>
        {
            Hold::Error(format!(
                "a doc task's worktree must carry no work: {why}; nothing was merged; inspect it, \
             then `sr task cleanup T-{id} --keep-worktree` or remove it yourself"
            ))
        }
        h => h,
    }
}

enum Released {
    /// A worker may still be running; `error` when an Orca error, not Orca's answer, says so.
    Running { why: Vec<String>, error: bool },
    Done {
        released: Vec<String>,
        failed: Vec<String>,
        /// Reported workers whose terminal Orca keeps although it has ended; only build output
        /// may go while it stays.
        build_only: Vec<String>,
    },
}

/// Records that attempt `aid` ended without Orca releasing it, so reclaim stops protecting its
/// worktree; returns the note.
fn record_cleared(conn: &Connection, id: i64, aid: i64, c: &Cleared) -> Result<String> {
    let (events, text) = if c.proven {
        (
            [
                ("worker_ended_proven", "sr", c.note.clone()),
                (
                    "worker_released",
                    "sr",
                    format!("{}; nothing to release", c.note),
                ),
            ],
            c.note.clone(),
        )
    } else {
        let confirmed = format!(
            "{}; the Director confirmed it ended (--worker-ended)",
            c.note
        );
        (
            [
                ("worker_ended_confirmed", "coordinator", confirmed.clone()),
                (
                    "worker_released",
                    "sr",
                    format!("{confirmed}; nothing to release"),
                ),
            ],
            confirmed,
        )
    };
    for (kind, actor, body) in events {
        store::add_event(conn, id, Some(aid), kind, actor, Some(&body), None)?;
    }
    Ok(text)
}

/// What became of a worker whose run Orca forgot.
pub(crate) enum Orphan {
    /// The process probe proved it ended; the attempt is now `failed` and released.
    Settled,
    /// Left exactly as it was. `process_found` when a process of the worker was seen.
    Running { process_found: bool },
}

const PROCESS_FOUND: &str = "processes of it are still running";

/// Settles the attempt `aid` (`dispatch` of task `id`) on a forgotten run, through the proof
/// cleanup uses (D-27). Nothing is written unless the probe proves the worker ended.
pub(crate) fn settle_orphan(
    conn: &Connection,
    orca: &Orca,
    id: i64,
    aid: i64,
    dispatch: &str,
    scan: &ScanCell,
) -> Result<Orphan> {
    let (terminal, worktree): (Option<String>, Option<String>) = conn.query_row(
        "SELECT a.terminal, t.worktree FROM attempt a JOIN task t ON t.id = a.task_id
         WHERE a.id = ?1",
        params![aid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let opts = Options {
        keep_worktree: false,
        orca_state_fresh: true,
        worker_ended: false,
        rerun_workspace: None,
        deadline: None,
        to_stderr: false,
        expect_tip: None,
        scan: scan.clone(),
        remote_layers: false,
        stack_task: false,
    };
    let worktree = worktree.map(PathBuf::from);
    match unreported(
        orca,
        id,
        dispatch,
        terminal.as_deref(),
        worktree.as_deref(),
        &opts,
    ) {
        Ok(c) if c.proven => {
            record_cleared(conn, id, aid, &c)?;
            conn.execute(
                "UPDATE attempt SET outcome = 'failed' WHERE id = ?1 AND outcome IS NULL",
                params![aid],
            )?;
            Ok(Orphan::Settled)
        }
        Ok(_) => Ok(Orphan::Running {
            process_found: false,
        }),
        Err(h) => Ok(Orphan::Running {
            process_found: h.why().contains(PROCESS_FOUND),
        }),
    }
}

/// A worker that counts as ended without Orca releasing it.
struct Cleared {
    note: String,
    /// True when the process probe proved it, false when the coordinator confirmed it.
    proven: bool,
}

/// Releases every settled attempt's terminal that sr has not released yet.
fn release_terminals(conn: &Connection, orca: &Orca, id: i64, opts: &Options) -> Result<Released> {
    type Row = (i64, String, AttemptFacts, bool, bool, Option<String>);
    let worktree: Option<PathBuf> = conn
        .query_row(
            "SELECT worktree FROM task WHERE id = ?1",
            params![id],
            |r| r.get::<_, Option<String>>(0),
        )?
        .map(PathBuf::from);
    let wt = worktree.as_deref();
    let attempts: Vec<Row> = conn
        .prepare(
            "SELECT a.id, a.orca_dispatch_id, a.outcome, a.orca_state, a.liveness,
                    EXISTS(SELECT 1 FROM task_event e
                           WHERE e.attempt_id = a.id AND e.kind = 'worker_released'),
                    EXISTS(SELECT 1 FROM task_event e
                           WHERE e.attempt_id = a.id AND e.kind = 'attempt_failed'),
                    a.terminal
             FROM attempt a WHERE a.task_id = ?1 ORDER BY a.id",
        )?
        .query_map(params![id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                AttemptFacts::from_columns(r, 2)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    // A start Orca reported failed never ran the task, so its leftover terminal is releasable.
    let (mut running, mut gone, mut reported) = (Vec::new(), Vec::new(), Vec::new());
    let mut error = false;
    for (aid, dispatch, facts, already, start_failed, terminal) in &attempts {
        if *already || *start_failed || !facts.may_be_live() {
            continue;
        }
        if facts.reported() {
            reported.push((
                *aid,
                dispatch.clone(),
                facts.outcome.clone().unwrap_or_default(),
                terminal.clone(),
            ));
            continue;
        }
        match unreported(orca, id, dispatch, terminal.as_deref(), wt, opts) {
            Ok(c) => gone.push((*aid, c)),
            Err(h) => {
                error |= matches!(h, Hold::Error(_));
                running.push(h.why().to_owned());
            }
        }
    }
    if !running.is_empty() {
        return Ok(Released::Running {
            why: running,
            error,
        });
    }
    let (mut released, mut failed) = (Vec::new(), Vec::new());
    let (mut held, mut held_error) = (Vec::new(), false);
    let mut confirmed_reported = Vec::new();
    let mut confirmed_ids = Vec::new();
    let mut build_only = Vec::new();
    for (aid, dispatch, outcome, terminal) in &reported {
        match release_reported(orca, id, dispatch, outcome, terminal.as_deref(), wt, opts) {
            Ok(Release::Released(note)) => {
                store::add_event(
                    conn,
                    id,
                    Some(*aid),
                    "worker_released",
                    "sr",
                    Some(&note),
                    None,
                )?;
                released.push(dispatch.clone());
            }
            Ok(Release::Confirmed(note)) => confirmed_reported.push((
                *aid,
                Cleared {
                    note,
                    proven: false,
                },
            )),
            Ok(Release::Proven(note)) => {
                confirmed_reported.push((*aid, Cleared { note, proven: true }));
            }
            Ok(Release::BuildOnly(note)) => build_only.push(note),
            Err(h) => {
                held_error |= matches!(h, Hold::Error(_));
                held.push(h.why().to_owned());
            }
        }
    }
    if !held.is_empty() {
        if !released.is_empty() {
            held.push(format!("released {}", released.join(", ")));
        }
        return Ok(Released::Running {
            why: held,
            error: held_error,
        });
    }
    for (aid, c) in gone.into_iter().chain(confirmed_reported) {
        let text = record_cleared(conn, id, aid, &c)?;
        confirmed_ids.push(aid);
        released.push(text);
    }
    let mut blocked = Vec::new();
    for (aid, dispatch, _, already, start_failed, terminal) in &attempts {
        if *already || confirmed_ids.contains(aid) || reported.iter().any(|r| r.0 == *aid) {
            continue;
        }
        let res = orca.run_by(
            [
                "orchestration",
                "worker-release",
                "--dispatch",
                dispatch.as_str(),
                "--json",
            ],
            opts.deadline,
        );
        let note = match &res {
            Ok(_) => {
                released.push(dispatch.clone());
                Some(format!("released the terminal of {dispatch}"))
            }
            Err(e) if orca::failure_code(e) == Some("dispatch_not_found") => {
                let state = if *start_failed {
                    "start failed"
                } else {
                    "exited"
                };
                match forgotten_exited(dispatch, state, terminal.as_deref(), wt, id, opts) {
                    Ok(note) => {
                        released.push(dispatch.clone());
                        Some(note)
                    }
                    Err(text) => {
                        blocked.push(text);
                        continue;
                    }
                }
            }
            Err(e) => {
                failed.push(format!("{dispatch}: {e:#}"));
                None
            }
        };
        if let Some(note) = note {
            store::add_event(
                conn,
                id,
                Some(*aid),
                "worker_released",
                "sr",
                Some(&note),
                None,
            )?;
        }
    }
    if !blocked.is_empty() {
        blocked.extend(failed.iter().map(|f| format!("could not release {f}")));
        if !released.is_empty() {
            blocked.push(format!("released {}", released.join(", ")));
        }
        return Ok(Released::Running {
            why: blocked,
            error: !failed.is_empty(),
        });
    }
    Ok(Released::Done {
        released,
        failed,
        build_only,
    })
}

/// Settles an exited or failed-start attempt Orca answered `dispatch_not_found` for. Orca
/// forgetting it proves nothing (D-62), so a process the probe finds blocks (`Err` is the hold
/// text); an inconclusive probe settles, because Orca recorded the attempt as `state` first.
fn forgotten_exited(
    dispatch: &str,
    state: &str,
    terminal: Option<&str>,
    worktree: Option<&Path>,
    id: i64,
    opts: &Options,
) -> Result<String, String> {
    let probe = opts
        .scan
        .get()
        .probe(terminal, worktree, procs::own_runtime().as_deref());
    let head = format!("worker {dispatch} ({state}) is gone from Orca");
    match probe {
        Probe::Found(found) => Err(format!(
            "{head} but {}",
            process_block(&found, "", &rerun_plain(id, opts))
        )),
        Probe::NoneFound { scanned, .. } => Ok(format!(
            "{head}: Orca no longer knows the dispatch, so there is nothing to release; recorded \
             {state}; no process of it among {scanned} scanned"
        )),
        Probe::Inconclusive(why) => Ok(format!(
            "{head}: Orca no longer knows the dispatch, so there is nothing to release; recorded \
             {state}; sr's process probe was inconclusive ({why})"
        )),
    }
}

/// How a reported worker's terminal was dealt with.
enum Release {
    /// Orca released it.
    Released(String),
    /// `--worker-ended` was given for a terminal Orca keeps (`retained`), cannot resolve or no
    /// longer knows, shown ended or stale, or for an attempt with no recorded handle.
    Confirmed(String),
    /// The terminal shows ended or stale and the process probe found nothing of the worker.
    Proven(String),
    /// Orca keeps it (`retained`) although it shows it ended, for a worker that reported
    /// `succeeded`: its build output may go, nothing else.
    BuildOnly(String),
}

/// What Orca says about a terminal handle.
#[derive(Debug, PartialEq, Eq)]
enum TerminalState {
    /// Disconnected with an exit cause (its kind), or a handle Orca calls stale.
    Ended(String),
    /// Connected.
    Live,
    /// Disconnected with no exit cause, or an answer without a boolean `connected`.
    Detached,
}

const STALE: &str = "stale";

fn terminal_state_of(v: &serde_json::Value) -> TerminalState {
    let t = v.get("terminal").unwrap_or(v);
    match t.get("connected").and_then(serde_json::Value::as_bool) {
        Some(true) => TerminalState::Live,
        Some(false) => match t.get("exitCause").filter(|c| c.is_object()) {
            Some(c) => TerminalState::Ended(
                c.get("kind")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
            ),
            None => TerminalState::Detached,
        },
        None => TerminalState::Detached,
    }
}

/// Asks Orca about terminal `t`. `Err` is any Orca error other than `terminal_handle_stale`.
fn terminal_state(orca: &Orca, t: &str, deadline: Option<Instant>) -> Result<TerminalState> {
    Ok(terminal_show(orca, t, deadline)?.0)
}

/// `terminal_state`, with the Orca runtime id of the answer.
fn terminal_show(
    orca: &Orca,
    t: &str,
    deadline: Option<Instant>,
) -> Result<(TerminalState, Option<String>)> {
    match orca.json_with_runtime_by(["terminal", "show", "--terminal", t, "--json"], deadline) {
        Ok((v, runtime)) => Ok((terminal_state_of(&v), runtime)),
        Err(e) if orca::failure_code(&e) == Some("terminal_handle_stale") => Ok((
            TerminalState::Ended(STALE.to_owned()),
            orca::failure_runtime_id(&e).map(str::to_owned),
        )),
        Err(e) => Err(e),
    }
}

/// `sr task cleanup T-<id>[ --confirm-workspace <w>]`, for a hint.
fn rerun_plain(id: i64, opts: &Options) -> String {
    let confirm = opts
        .rerun_workspace
        .as_deref()
        .map_or_else(String::new, |w| format!(" --confirm-workspace {w}"));
    format!(
        "sr task cleanup T-{id}{}{confirm}",
        keep_remote(opts.stack_task)
    )
}

/// A retry of a stack task's cleanup must not delete branches on origin unasked.
pub(crate) fn keep_remote(stack_task: bool) -> &'static str {
    if stack_task { " --keep-remote" } else { "" }
}

/// `sr task cleanup T-<id> --worker-ended[ --confirm-workspace <w>]`, for a hint.
fn rerun_worker_ended(id: i64, opts: &Options) -> String {
    let confirm = opts
        .rerun_workspace
        .as_deref()
        .map_or_else(String::new, |w| format!(" --confirm-workspace {w}"));
    format!(
        "sr task cleanup T-{id} --worker-ended{}{confirm}",
        keep_remote(opts.stack_task)
    )
}

/// What the terminal's state and the process probe say about whether a worker ended.
enum Evidence {
    /// Orca shows the terminal ended or stale, and no process of the worker is left.
    Ended(String),
    /// A process of the worker exists, so nothing clears it, `--worker-ended` included.
    Block(String),
    /// The evidence cannot decide; the caller applies its `--worker-ended` rules. Carries why
    /// the probe could not, when it could not.
    Undecided(Option<String>),
}

impl Evidence {
    /// Adds the probe's reason to the hold the legacy rules produced.
    fn explain<T>(self, r: Result<T, Hold>) -> Result<T, Hold> {
        match (self, r) {
            (Evidence::Undecided(Some(why)), Err(Hold::Keep(m))) => Err(Hold::Keep(format!(
                "{m}; sr's process probe could not prove it ended: {why}"
            ))),
            (_, r) => r,
        }
    }
}

/// The terminal of `dispatch`: the recorded handle, else the one `worker-show` names.
fn handle_of(
    orca: &Orca,
    dispatch: &str,
    terminal: Option<&str>,
    deadline: Option<Instant>,
) -> Option<String> {
    if let Some(t) = terminal {
        return Some(t.to_owned());
    }
    orca.json_by(
        [
            "orchestration",
            "worker-show",
            "--dispatch",
            dispatch,
            "--json",
        ],
        deadline,
    )
    .ok()?
    .get("terminal")
    .and_then(serde_json::Value::as_str)
    .map(str::to_owned)
}

/// The hold text for processes of a worker that `--worker-ended` does not cover.
fn process_block(found: &[procs::Match], close: &str, rerun: &str) -> String {
    let names: Vec<String> = found.iter().map(procs::Match::describe).collect();
    format!(
        "{PROCESS_FOUND} ({}){close}; stop them, then rerun `{rerun}`; \
         --worker-ended does not cover a process sr can see",
        names.join("; ")
    )
}

/// Decides from Orca's answer about `handle` and a process scan whether the worker's
/// processes are gone (D-27). Any Orca error leaves the decision to the caller's rules.
fn evidence(
    orca: &Orca,
    id: i64,
    handle: Option<&str>,
    worktree: Option<&Path>,
    opts: &Options,
) -> Evidence {
    let Some(h) = handle else {
        // With no runtime id the probe cannot prove absence, but it can still find a process.
        return match worktree.map(|w| opts.scan.get().probe(None, Some(w), None)) {
            Some(Probe::Found(found)) => {
                Evidence::Block(process_block(&found, "", &rerun_worker_ended(id, opts)))
            }
            _ => Evidence::Undecided(None),
        };
    };
    let Ok((state, runtime)) = terminal_show(orca, h, opts.deadline) else {
        return Evidence::Undecided(None);
    };
    let probe = opts.scan.get().probe(Some(h), worktree, runtime.as_deref());
    match (state, probe) {
        (state, Probe::Found(found)) => {
            let close = if state == TerminalState::Live {
                format!(
                    "; close its terminal with `orca terminal close --terminal {h}` if it is \
                     still open"
                )
            } else {
                String::new()
            };
            Evidence::Block(process_block(&found, &close, &rerun_plain(id, opts)))
        }
        (TerminalState::Ended(kind), Probe::NoneFound { scanned, runtime }) => {
            let says = if kind == STALE {
                format!("Orca answers its terminal {h} as stale")
            } else {
                format!("its terminal {h} has ended ({kind})")
            };
            let place =
                worktree.map_or_else(|| "its worktree".to_owned(), |w| w.display().to_string());
            Evidence::Ended(format!(
                "{says}; no process of terminal {h} or in {place} among {scanned} scanned; Orca \
                 runtime {runtime} visible"
            ))
        }
        (TerminalState::Ended(_), Probe::Inconclusive(why)) => Evidence::Undecided(Some(why)),
        (TerminalState::Live | TerminalState::Detached, _) => Evidence::Undecided(None),
    }
}

/// Releases a worker that reported `outcome` but whose terminal may be live. Orca answering
/// `released` or `already_released` ends it. `dispatch_not_found` is judged like an unreported
/// worker Orca forgot (`forgotten`). A `retained` terminal, or one Orca cannot resolve
/// (`release_unknown`), ends when Orca shows it ended or stale and the process probe finds no
/// process of the worker; when the probe cannot tell, only `--worker-ended` ends it, for a
/// terminal Orca shows as ended or stale. `release_pending` and anything else keep it
/// blocking. `Err` says why and how to unblock: `Keep` for Orca's answer, `Error` when a call
/// failed.
fn release_reported(
    orca: &Orca,
    id: i64,
    dispatch: &str,
    outcome: &str,
    terminal: Option<&str>,
    worktree: Option<&Path>,
    opts: &Options,
) -> Result<Release, Hold> {
    let held = |what: String| {
        format!(
            "worker {dispatch} reported {outcome} but {what}; close its terminal or wait for \
             Orca's auto-release, then rerun `sr task cleanup T-{id}{}`",
            keep_remote(opts.stack_task)
        )
    };
    let res = orca.json_by(
        [
            "orchestration",
            "worker-release",
            "--dispatch",
            dispatch,
            "--json",
        ],
        opts.deadline,
    );
    let (v, unresolved) = match res {
        Ok(v) => (v, false),
        Err(e) if orca::failure_code(&e) == Some("release_unknown") => {
            (serde_json::Value::Null, true)
        }
        Err(e) if orca::failure_code(&e) == Some("dispatch_not_found") => {
            let what = format!("Orca no longer reports {dispatch}");
            let still = format!("worker {dispatch} reported {outcome} but may still be running");
            return forgotten(orca, id, &what, &still, terminal, worktree, opts).map(|c| {
                if c.proven {
                    Release::Proven(c.note)
                } else {
                    Release::Confirmed(c.note)
                }
            });
        }
        Err(e) => {
            let rerun = if opts.worker_ended {
                rerun_worker_ended(id, opts)
            } else {
                rerun_plain(id, opts)
            };
            return Err(Hold::Error(format!(
                "worker {dispatch} reported {outcome} but sr could not ask Orca to release its \
                 terminal ({e:#}); retry `{rerun}` once Orca answers"
            )));
        }
    };
    let state = v.get("state").and_then(serde_json::Value::as_str);
    let reason = v.get("reason").and_then(serde_json::Value::as_str);
    match state {
        Some(s @ ("released" | "already_released")) => Ok(Release::Released(format!(
            "released the terminal of {dispatch} ({s}) after it reported {outcome}"
        ))),
        Some("retained") | None if unresolved || state.is_some() => {
            let why = if unresolved {
                "release_unknown: its terminal no longer resolves".to_owned()
            } else {
                reason.map_or_else(|| "retained".to_owned(), |r| format!("retained: {r}"))
            };
            let handle = handle_of(orca, dispatch, terminal, opts.deadline);
            let ev = evidence(orca, id, handle.as_deref(), worktree, opts);
            match (&ev, &handle) {
                (Evidence::Ended(note), Some(h)) => {
                    let listed = if unresolved {
                        String::new()
                    } else {
                        format!(
                            "; Orca still lists terminal {h}; close it with `orca terminal \
                             close --terminal {h}`"
                        )
                    };
                    return Ok(Release::Proven(format!(
                        "worker {dispatch} reported {outcome}; Orca cannot release its \
                         terminal ({why}); {note}{listed}"
                    )));
                }
                (Evidence::Block(text), _) => {
                    return Err(Hold::Keep(format!(
                        "worker {dispatch} reported {outcome} but {text}"
                    )));
                }
                _ => {}
            }
            let legacy = if unresolved || opts.worker_ended || outcome != "succeeded" {
                None
            } else {
                shown_ended(orca, dispatch, terminal, opts)
            };
            if let Some(ended) = legacy {
                return Ok(Release::BuildOnly(format!(
                    "Orca keeps terminal {} of worker {dispatch} ({why}), which reported \
                     succeeded and has ended ({})",
                    ended.0, ended.1
                )));
            }
            let kept = Kept {
                dispatch,
                outcome,
                why,
                unresolved,
                rerun: format!("rerun `{}`", rerun_worker_ended(id, opts)),
            };
            ev.explain(kept.release(orca, terminal, opts))
        }
        other => {
            let reason = reason.map(|r| format!(": {r}")).unwrap_or_default();
            Err(Hold::Keep(held(format!(
                "Orca did not release its terminal ({}{reason})",
                other.unwrap_or("no release state")
            ))))
        }
    }
}

/// The terminal of `dispatch` (recorded, else the one `worker-show` names) and its exit cause,
/// when Orca shows it disconnected with one. A stale handle, a live or detached terminal and any
/// Orca error give `None`, which keeps the blocking hold.
fn shown_ended(
    orca: &Orca,
    dispatch: &str,
    terminal: Option<&str>,
    opts: &Options,
) -> Option<(String, String)> {
    let handle = match terminal {
        Some(t) => t.to_owned(),
        None => orca
            .json_by(
                [
                    "orchestration",
                    "worker-show",
                    "--dispatch",
                    dispatch,
                    "--json",
                ],
                opts.deadline,
            )
            .ok()?
            .get("terminal")
            .and_then(serde_json::Value::as_str)?
            .to_owned(),
    };
    match terminal_state(orca, &handle, opts.deadline) {
        Ok(TerminalState::Ended(kind)) if kind != STALE => Some((handle, kind)),
        _ => None,
    }
}

/// A reported worker whose terminal Orca keeps for the user, or cannot resolve.
struct Kept<'a> {
    dispatch: &'a str,
    outcome: &'a str,
    why: String,
    /// Orca answered `release_unknown`: the terminal is not kept, it is unresolvable.
    unresolved: bool,
    rerun: String,
}

impl Kept<'_> {
    fn head(&self, t: Option<&str>) -> String {
        let t = t.map_or_else(String::new, |t| format!(" {t}"));
        let what = if self.unresolved {
            "Orca cannot resolve"
        } else {
            "Orca keeps"
        };
        format!(
            "worker {} reported {} but {what} its terminal{t} ({})",
            self.dispatch, self.outcome, self.why
        )
    }

    /// What Orca will not do, for the hold.
    fn wont(&self) -> &'static str {
        if self.unresolved {
            "and sr cannot prove its processes are gone"
        } else {
            "and will not release it"
        }
    }

    fn release(
        &self,
        orca: &Orca,
        terminal: Option<&str>,
        opts: &Options,
    ) -> Result<Release, Hold> {
        let (dispatch, rerun) = (self.dispatch, &self.rerun);
        let close = |t: &str| format!("`orca terminal close --terminal {t}`");
        if !opts.worker_ended {
            let wont = self.wont();
            return Err(Hold::Keep(match terminal {
                Some(t) => format!(
                    "{} {wont}; close it with {} if it is still open, then {rerun} to confirm it \
                     has ended",
                    self.head(Some(t)),
                    close(t)
                ),
                None => format!(
                    "{} {wont}; close its terminal in Orca, then {rerun} to confirm it has ended",
                    self.head(None)
                ),
            }));
        }
        let shown;
        let t = if let Some(t) = terminal {
            t
        } else {
            let v = orca
                .json_by(
                    [
                        "orchestration",
                        "worker-show",
                        "--dispatch",
                        dispatch,
                        "--json",
                    ],
                    opts.deadline,
                )
                .map_err(|e| {
                    Hold::Error(format!(
                        "{}: sr has no terminal handle and could not ask Orca for one ({e:#}); \
                         retry once Orca answers",
                        self.head(None)
                    ))
                })?;
            let Some(t) = v.get("terminal").and_then(serde_json::Value::as_str) else {
                return Err(Hold::Keep(format!(
                    "{} and sr has no terminal handle for it, so it cannot tell whether it \
                     ended; close the worker's terminal in Orca, then {rerun} once \
                     `orca orchestration worker-show --dispatch {dispatch}` names its terminal",
                    self.head(None)
                )));
            };
            shown = t.to_owned();
            &shown
        };
        match terminal_state(orca, t, opts.deadline) {
            Ok(TerminalState::Ended(kind)) => Ok(Release::Confirmed(format!(
                "worker {dispatch} reported {}; Orca {} its terminal {t} ({}), which has \
                 ended ({kind})",
                self.outcome,
                if self.unresolved {
                    "cannot resolve"
                } else {
                    "keeps"
                },
                self.why
            ))),
            Ok(TerminalState::Live) => Err(Hold::Keep(format!(
                "{} and it is still live; close it with {}, then {rerun}",
                self.head(Some(t)),
                close(t)
            ))),
            Ok(TerminalState::Detached) => Err(Hold::Keep(format!(
                "{} and Orca does not show it as ended; if it is open, close it with {}, then \
                 {rerun} once Orca shows it ended",
                self.head(Some(t)),
                close(t)
            ))),
            Err(e) => Err(Hold::Error(format!(
                "{}: could not look up the terminal: {e:#}; --worker-ended covers only an ended \
                 or stale terminal, so retry once Orca answers",
                self.head(Some(t))
            ))),
        }
    }
}

/// Whether a worker Orca last saw live may be treated as ended: Orca forgot its dispatch, or
/// reports it `abandoned`. Orca's word proves nothing about the processes, and
/// `terminal_handle_stale` answers any handle this Orca server did not issue, so it ends only
/// when the terminal shows ended or stale and the process probe finds no process of the worker,
/// or with `--worker-ended` for a terminal Orca shows as ended or stale, or an unknown handle.
/// `Err` says why it blocks and how to unblock; `rerun_workspace` goes into that hint as
/// `--confirm-workspace`.
fn unreported(
    orca: &Orca,
    id: i64,
    dispatch: &str,
    terminal: Option<&str>,
    worktree: Option<&Path>,
    opts: &Options,
) -> Result<Cleared, Hold> {
    let still = format!("worker {dispatch} may still be running");
    let shown;
    let (what, terminal) = match orca.json_by(
        [
            "orchestration",
            "worker-show",
            "--dispatch",
            dispatch,
            "--json",
        ],
        opts.deadline,
    ) {
        Ok(v) if v.get("state").and_then(serde_json::Value::as_str) == Some("abandoned") => {
            shown = v
                .get("terminal")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            (
                format!("Orca reports {dispatch} abandoned"),
                terminal.or(shown.as_deref()),
            )
        }
        Ok(_) => {
            return Err(Hold::Keep(format!(
                "worker {dispatch} is still running; stop it first"
            )));
        }
        Err(e) if orca::failure_code(&e) == Some("dispatch_not_found") => {
            (format!("Orca no longer reports {dispatch}"), terminal)
        }
        Err(e) => {
            return Err(Hold::Error(format!(
                "{still}: could not ask Orca about it ({e:#}); retry once Orca answers"
            )));
        }
    };
    forgotten(orca, id, &what, &still, terminal, worktree, opts)
}

/// A worker Orca no longer answers for: ended on the evidence, else on `--worker-ended`'s rules.
fn forgotten(
    orca: &Orca,
    id: i64,
    what: &str,
    still: &str,
    terminal: Option<&str>,
    worktree: Option<&Path>,
    opts: &Options,
) -> Result<Cleared, Hold> {
    let ev = evidence(orca, id, terminal, worktree, opts);
    match &ev {
        Evidence::Ended(note) => {
            return Ok(Cleared {
                note: format!("{what}; {note}"),
                proven: true,
            });
        }
        Evidence::Block(text) => {
            return Err(Hold::Keep(format!("{still}: {what} but {text}")));
        }
        Evidence::Undecided(_) => {}
    }
    let r = unreported_unproven(orca, id, terminal, opts, what, still);
    ev.explain(r)
}

/// `unreported`'s rules when the process probe cannot decide.
fn unreported_unproven(
    orca: &Orca,
    id: i64,
    terminal: Option<&str>,
    opts: &Options,
    what: &str,
    still: &str,
) -> Result<Cleared, Hold> {
    let worker_ended = opts.worker_ended;
    let cleared = |note: String| Cleared {
        note,
        proven: false,
    };
    let rerun = format!("rerun `{}`", rerun_worker_ended(id, opts));
    let Some(t) = terminal else {
        let note = format!("{what} and sr has no terminal handle for it");
        return if worker_ended {
            Ok(cleared(note))
        } else {
            Err(Hold::Keep(format!(
                "{still}: {note}, so its worktree, branch and trust are kept; close the worker's \
                 terminal in Orca if it is open, then {rerun} to confirm it has ended"
            )))
        };
    };
    let close = format!("`orca terminal close --terminal {t}`");
    match terminal_state(orca, t, opts.deadline) {
        Ok(TerminalState::Live) => Err(Hold::Keep(format!(
            "{still}: {what} but its terminal {t} is open; close it with {close}, then {rerun}"
        ))),
        Ok(TerminalState::Ended(kind)) if kind == STALE => {
            if worker_ended {
                Ok(cleared(format!(
                    "{what}, and Orca answers its terminal {t} as stale"
                )))
            } else {
                Err(Hold::Keep(format!(
                    "{still}: {what}, and Orca calling its terminal {t} stale does not prove the \
                     terminal closed; if it is open, close it with {close}, then {rerun} to \
                     confirm the worker has ended"
                )))
            }
        }
        Ok(TerminalState::Ended(kind)) => {
            if worker_ended {
                Ok(cleared(format!(
                    "{what}, and its terminal {t} has ended ({kind})"
                )))
            } else {
                Err(Hold::Keep(format!(
                    "{still}: {what}, and its terminal {t} has ended ({kind}); {rerun} to \
                     confirm the worker has ended"
                )))
            }
        }
        Ok(TerminalState::Detached) => Err(Hold::Keep(format!(
            "{still}: {what}, and Orca does not show its terminal {t} as ended; if it is open, \
             close it with {close}, then {rerun}"
        ))),
        Err(e) => Err(Hold::Error(format!(
            "{still}: {what}, and could not look up its terminal {t}: {e:#}; --worker-ended \
             covers only an ended or stale terminal, so retry once Orca answers"
        ))),
    }
}

/// The gate for the repo's done-when rule; `Err` keeps the work while the rule is unset and
/// fails the step when it does not parse.
fn gate_for(
    conn: &Connection,
    id: i64,
    repo: &Path,
    t: &TaskRow,
    deadline: Option<Instant>,
) -> Result<Gate, Hold> {
    match crate::push::member_gate(conn, id, repo, deadline) {
        Ok(Some(g)) => return Ok(g),
        Ok(None) => {}
        Err(e) => return Err(Hold::Error(format!("{e:#}"))),
    }
    if t.kind == "stack" {
        match crate::push::stack_gate(conn, id, repo, deadline) {
            Ok(Some(StackGate::Ready(g))) => return Ok(*g),
            Ok(Some(StackGate::Keep(why))) => return Err(Hold::Keep(why)),
            Ok(Some(StackGate::NotPushed(why))) => return unpushed_stack_gate(conn, id, repo, why),
            Ok(None) => {}
            Err(e) => return Err(Hold::Error(format!("{e:#}"))),
        }
    }
    // A doc or check task's worktree must carry no work.
    if matches!(t.kind.as_str(), "doc" | "check") {
        let branch = t.branch.as_deref().unwrap_or_default();
        return match &t.start_sha {
            Some(start) => Ok(Gate::unchanged(repo, branch, start)),
            None => Err(Hold::Keep(
                "the task recorded no start commit, so sr cannot tell whether it carries work"
                    .to_owned(),
            )),
        };
    }
    let Some(dw) = t.done_when.as_deref() else {
        return Err(Hold::Keep(format!(
            "done-when is not set for {}; {}",
            t.repo_path,
            done::SET_HINT
        )));
    };
    let dw = DoneWhen::parse(dw).map_err(|e| Hold::Error(format!("{e:#}")))?;
    let branch = t.branch.as_deref().unwrap_or_default();
    Ok(Gate::new(
        repo,
        dw,
        &t.trunk,
        t.remote.is_some(),
        branch,
        t.shared.clone(),
        deadline,
    ))
}

/// The gate of a stack task that never pushed: kept, but a canceled stack's worktree may go at
/// the top layer ref's commit, which the layer refs keep reachable.
fn unpushed_stack_gate(conn: &Connection, id: i64, repo: &Path, why: String) -> Result<Gate, Hold> {
    let canceled = crate::status::task_status(conn, id)
        .map_err(|e| Hold::Error(format!("{e:#}")))?
        == crate::status::Status::Canceled;
    if !canceled {
        return Err(Hold::Keep(why));
    }
    let top = crate::stack::of_carrier(conn, id)
        .and_then(|st| match st {
            Some(st) => Ok(crate::assemble::latest_complete(conn, st.id)?),
            None => Ok(None),
        })
        .map_err(|e| Hold::Error(format!("{e:#}")))?
        .and_then(|c| c.layers.last().map(|l| l.branch.clone()));
    let commit = top.and_then(|b| raw_commit(repo, &format!("refs/heads/{b}")).ok());
    match commit {
        Some(c) => Ok(Gate::at_commit(repo, "", &c, "the top layer commit")),
        None => Err(Hold::Keep(format!(
            "{why}, and no top layer ref holds its commit"
        ))),
    }
}

/// `origin/main` for `refs/remotes/origin/main`, `main` for `refs/heads/main`.
pub(crate) fn short_ref(full: &str) -> &str {
    full.trim_start_matches("refs/remotes/")
        .trim_start_matches("refs/heads/")
}

/// `Ok(None)` when everything `tip` changes is already on `base`, else why not.
///
/// Landed means `tip` is an ancestor of `base`, or merging `tip` into `base` cleanly leaves
/// `base`'s tree unchanged; that covers rebase and squash merges and sees content that only
/// merge commits carry. `git cherry` only counts commits for the message. Every check runs in
/// a scratch repo (`Scratch`), so `repo`'s replace refs, grafts and config cannot sway it; its
/// object store can, so whoever can rewrite `.git/objects` can forge landed (D-12).
pub fn unlanded(repo: &Path, base: &str, tip: &str) -> Result<Option<String>> {
    if !git::ref_exists(repo, base) {
        bail!("base {base} does not exist");
    }
    let base_sha = raw_commit(repo, base)?;
    let tip_sha = raw_commit(repo, tip)?;
    let scratch = Scratch::new(repo)?;
    for sha in [&base_sha, &tip_sha] {
        let (_, kind) = scratch.git(&["cat-file", "-t", sha], &[0])?;
        if kind != "commit" {
            bail!("{sha} is a {kind}, not a commit");
        }
    }
    let (code, _) = scratch.git(
        &["merge-base", "--is-ancestor", &tip_sha, &base_sha],
        &[0, 1],
    )?;
    if code == 0 {
        return Ok(None);
    }
    let short = short_ref(base);
    let version = git::run(repo, &["--version"])?;
    if !supports_isolated_merge(&version) {
        return Ok(Some(format!(
            "{version} is older than 2.40, so a merge into {short} cannot be judged without the \
             repo's merge drivers"
        )));
    }
    let merged = scratch.merge_tree(&base_sha, &tip_sha, None)?;
    let (_, base_tree) = scratch.git(&["rev-parse", &format!("{base_sha}^{{tree}}")], &[0])?;
    if merged.as_deref() == Some(base_tree.as_str()) {
        return Ok(None);
    }
    let (_, cherry) = scratch.git(&["cherry", &base_sha, &tip_sha], &[0])?;
    let pending = cherry.lines().filter(|l| l.starts_with('+')).count();
    Ok(Some(if pending > 0 {
        format!("{pending} commit(s) whose changes are not on {short}")
    } else {
        format!("changes in a merge commit, or reverted on {short}, are not on {short}")
    }))
}

/// `unlanded` for each of a pushed stack's layers, bottom to top, one verdict per layer.
///
/// An intermediate layer's content is often rewritten by the layers above it, so merging it
/// into the trunk can conflict even though it landed. A layer therefore also counts as landed
/// when it is an ancestor of a higher layer that passes `unlanded`; every other layer gets its
/// own `unlanded` run (D-50). An `anchors` layer, one sr already recorded as merged, counts as
/// passed without a run against today's trunk and carries its ancestors the same way (D-51).
pub fn unlanded_stack(
    repo: &Path,
    base: &str,
    layers: &[String],
    anchors: &[bool],
) -> Result<Vec<Option<String>>> {
    let mut verdicts: Vec<Option<String>> = vec![None; layers.len()];
    let mut passed: Vec<String> = Vec::new();
    let scratch = Scratch::new(repo)?;
    for (i, sha) in layers.iter().enumerate().rev() {
        let sha = raw_commit(repo, sha)?;
        if anchors.get(i).copied().unwrap_or(false) {
            passed.push(sha);
            continue;
        }
        let mut carried = false;
        for above in &passed {
            if *above == sha || crate::assemble::is_ancestor_in(&scratch, &sha, above)? {
                carried = true;
                break;
            }
        }
        if carried {
            continue;
        }
        match unlanded(repo, base, &sha)? {
            None => passed.push(sha),
            Some(why) => verdicts[i] = Some(why),
        }
    }
    Ok(verdicts)
}

/// The object id `rev` names, read without replace refs; grafts never change a ref's value.
pub(crate) fn raw_commit(repo: &Path, rev: &str) -> Result<String> {
    git::run(
        repo,
        &[
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            &format!("{rev}^{{commit}}"),
        ],
    )
}

/// Whether `git --version` output is at least 2.40, the first with `--attr-source`.
pub(crate) fn supports_isolated_merge(version: &str) -> bool {
    let mut nums = version
        .trim_start_matches("git version ")
        .split(['.', ' '])
        .map(|n| n.parse::<u32>().ok());
    match (nums.next().flatten(), nums.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= (2, 40),
        _ => false,
    }
}

/// A fresh bare repo: no refs, replace refs, grafts, shallow file, commit-graph, config, merge
/// driver or attribute (`.gitattributes`, `info/attributes`, global or system) of `repo`
/// applies, but its objects are trusted as stored. `new` borrows them through alternates and
/// writes into a tempdir that goes with it; `writing` stores new objects in `repo` itself.
pub(crate) struct Scratch {
    dir: tempfile::TempDir,
    /// `repo`'s object directory when this scratch writes into it.
    objects: Option<String>,
}

/// What `merge-tree --write-tree` made of two commits.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Merged {
    Clean(String),
    /// The paths git reports as conflicted, exactly as git printed them.
    Conflict(Vec<String>),
}

impl Scratch {
    pub(crate) fn new(repo: &Path) -> Result<Self> {
        let objects = Self::common_objects(repo)?;
        let scratch = Self::init(repo)?;
        std::fs::write(
            scratch.dir.path().join("objects/info/alternates"),
            format!("{objects}\n"),
        )
        .context("writing the scratch repo's alternates")?;
        Ok(scratch)
    }

    /// Like `new`, but objects git writes (trees, commits) land in `repo`'s own object
    /// directory, where refs can point at them.
    pub(crate) fn writing(repo: &Path) -> Result<Self> {
        let objects = Self::common_objects(repo)?;
        let mut scratch = Self::init(repo)?;
        scratch.objects = Some(objects);
        Ok(scratch)
    }

    fn common_objects(repo: &Path) -> Result<String> {
        git::run(
            repo,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ],
        )
    }

    fn init(repo: &Path) -> Result<Self> {
        let format = git::run(repo, &["rev-parse", "--show-object-format"])?;
        let scratch = Scratch {
            dir: tempfile::tempdir().context("creating a scratch repo")?,
            objects: None,
        };
        scratch.git(
            &[
                "init",
                "--quiet",
                "--bare",
                &format!("--object-format={format}"),
            ],
            &[0],
        )?;
        Ok(scratch)
    }

    fn command(&self) -> std::process::Command {
        let mut cmd = clean_git_env(std::process::Command::new("git"));
        cmd.arg("-C").arg(self.dir.path()).args([
            "--literal-pathspecs",
            "--no-replace-objects",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "core.commitGraph=false",
        ]);
        if let Some(objects) = &self.objects {
            cmd.env("GIT_OBJECT_DIRECTORY", objects);
        }
        cmd
    }

    /// Runs git in the scratch repo; an exit code outside `ok` is an error.
    pub(crate) fn git(&self, args: &[&str], ok: &[i32]) -> Result<(i32, String)> {
        let (code, out) = self.git_raw(args, &[], None, ok)?;
        Ok((code, out.trim().to_owned()))
    }

    /// Like `git`, with extra environment and stdin, returning stdout untrimmed.
    pub(crate) fn git_raw(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        stdin: Option<&[u8]>,
        ok: &[i32],
    ) -> Result<(i32, String)> {
        use std::io::Write as _;
        use std::process::Stdio;
        let mut cmd = self.command();
        cmd.args(args).envs(env.iter().copied());
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .with_context(|| format!("running git {}", args.join(" ")))?;
        let writer = stdin.map(|bytes| {
            let mut pipe = child.stdin.take().expect("piped stdin");
            let bytes = bytes.to_vec();
            std::thread::spawn(move || {
                let _ = pipe.write_all(&bytes);
            })
        });
        let out = child
            .wait_with_output()
            .with_context(|| format!("running git {}", args.join(" ")))?;
        if let Some(w) = writer {
            let _ = w.join();
        }
        let code = out.status.code().unwrap_or(-1);
        if !ok.contains(&code) {
            bail!(
                "git {} failed in the scratch repo: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok((code, String::from_utf8_lossy(&out.stdout).into_owned()))
    }

    fn empty_tree(&self) -> Result<String> {
        Ok(self
            .git(&["hash-object", "-w", "-t", "tree", "/dev/null"], &[0])?
            .1)
    }

    /// The tree of a clean merge of `theirs` into `ours` (three-way from `merge_base`, else
    /// git's own choice), or `None` on conflict.
    pub(crate) fn merge_tree(
        &self,
        ours: &str,
        theirs: &str,
        merge_base: Option<&str>,
    ) -> Result<Option<String>> {
        let empty = self.empty_tree()?;
        let attr = format!("--attr-source={empty}");
        let mut args = vec![attr.as_str(), "merge-tree", "--write-tree", "--no-messages"];
        let base = merge_base.map(|b| format!("--merge-base={b}"));
        args.extend(base.as_deref());
        args.extend(["--end-of-options", ours, theirs]);
        let (code, out) = self.git(&args, &[0, 1])?;
        Ok((code == 0).then(|| out.lines().next().unwrap_or_default().to_owned()))
    }

    /// `merge_tree`, naming the conflicted paths: `-z --name-only` is NUL-separated, so a path
    /// holding a newline cannot pass for two.
    pub(crate) fn merge_tree_report(
        &self,
        ours: &str,
        theirs: &str,
        merge_base: Option<&str>,
    ) -> Result<Merged> {
        Ok(self.merge_tree_written(ours, theirs, merge_base)?.1)
    }

    /// `merge_tree_report`, also giving the tree git wrote, which holds conflict markers where
    /// the merge conflicted.
    pub(crate) fn merge_tree_written(
        &self,
        ours: &str,
        theirs: &str,
        merge_base: Option<&str>,
    ) -> Result<(String, Merged)> {
        let empty = self.empty_tree()?;
        let attr = format!("--attr-source={empty}");
        let mut args = vec![
            attr.as_str(),
            "merge-tree",
            "--write-tree",
            "-z",
            "--name-only",
            "--no-messages",
        ];
        let base = merge_base.map(|b| format!("--merge-base={b}"));
        args.extend(base.as_deref());
        args.extend(["--end-of-options", ours, theirs]);
        let (code, out) = self.git_raw(&args, &[], None, &[0, 1])?;
        let mut parts = out.split('\0');
        let tree = parts.next().unwrap_or_default().to_owned();
        if code == 0 {
            return Ok((tree.clone(), Merged::Clean(tree)));
        }
        let paths = parts.filter(|p| !p.is_empty()).map(str::to_owned).collect();
        Ok((tree, Merged::Conflict(paths)))
    }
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

/// The detail when a tip meets the gate; `Err` when it does not, or could not be checked.
fn gate_says(gate: &Gate, tip: &str) -> Result<Result<String, Hold>> {
    let rule = gate.rule_name();
    Ok(match gate.check(tip)? {
        Verdict::Met(d) => Ok(d),
        Verdict::Unmet(d) if rule == "unchanged" => Err(Hold::Keep(d)),
        Verdict::Unmet(d) => Err(Hold::Keep(format!("{d} (done when {rule})"))),
        Verdict::Unknown(d) => {
            let why = format!("{d} (done when {rule})");
            Err(match gate.uncheckable() {
                Some(u) => Hold::Uncheckable(why, u),
                None => Hold::Error(why),
            })
        }
    })
}

/// What a worktree's removal preflight found.
struct Preflight {
    /// Why the work meets the gate.
    met: String,
    /// Ignored build output that goes with the worktree.
    output: Vec<String>,
    lean_deleted: bool,
    /// Ignored dirs proven to have a durable copy.
    copies: Vec<durable::Proven>,
}

/// Everything that decides whether a worktree may go, short of removing it: clean tree, no git
/// operation in progress, HEAD meeting the gate, and no ignored file that is not build output.
/// Never writes to the worktree, and never takes git's optional locks, so a listing can run it.
fn preflight(
    wt: &Path,
    gate: &Gate,
    expect: Option<&str>,
    lean: Option<&lean::Claim>,
    jj: Option<&Jj>,
    durable: &Result<Vec<crate::config::Durable>, String>,
) -> Result<Result<Preflight, Hold>> {
    if let Some(jj) = jj {
        match crate::jj::workspace_unsaved(jj.repo, &jj.name) {
            Ok(None) => {}
            Ok(Some(why)) => return Ok(Err(Hold::Keep(why))),
            Err(e) => {
                let why = format!("could not read the jj workspace {}: {e:#}", jj.name);
                return Ok(Err(Hold::Keep(why)));
            }
        }
    }
    if let Err(h) = clean_tree(wt)? {
        return Ok(Err(h));
    }
    let head = raw_commit(wt, "HEAD")?;
    if let Some(why) = not_expected("HEAD", &head, expect) {
        return Ok(Err(Hold::Keep(why)));
    }
    let met = match gate_says(gate, &head)? {
        Ok(d) => d,
        Err(why) => return Ok(Err(why)),
    };
    Ok(
        ignored_files(wt, lean, jj.is_some(), durable)?.map(|mut p| {
            p.met = met;
            p
        }),
    )
}

/// The tree-safety half of [`preflight`], for a worktree with no done-when gate: clean tree, no
/// git operation in progress, no nested repo, and no ignored file that is not build output.
pub(crate) fn tree_checks(
    wt: &Path,
    durable: &Result<Vec<crate::config::Durable>, String>,
) -> Result<Result<(), Hold>> {
    if let Err(h) = clean_tree(wt)? {
        return Ok(Err(h));
    }
    Ok(ignored_files(wt, None, false, durable)?.map(drop))
}

/// No uncommitted or untracked path, and no git operation in progress.
fn clean_tree(wt: &Path) -> Result<Result<(), Hold>> {
    let dirty = git::run(
        wt,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ],
    )?;
    if !dirty.is_empty() {
        let n = dirty.lines().count();
        return Ok(Err(Hold::Keep(format!(
            "{n} uncommitted or untracked path(s)"
        ))));
    }
    for marker in IN_PROGRESS {
        let p = git::run(
            wt,
            &["rev-parse", "--path-format=absolute", "--git-path", marker],
        )?;
        match Path::new(&p).try_exists() {
            Ok(false) => {}
            Ok(true) => {
                let why = format!("a git operation is in progress ({marker})");
                return Ok(Err(Hold::Keep(why)));
            }
            Err(e) => {
                return Ok(Err(Hold::Error(format!(
                    "could not check for {marker}: {e}"
                ))));
            }
        }
    }
    Ok(Ok(()))
}

/// No nested repo under an ignored path, and no ignored file that is neither build output, a
/// file sr's lean settings own, nor a verified durable copy. `met` is left empty.
fn ignored_files(
    wt: &Path,
    lean: Option<&lean::Claim>,
    jj_workspace: bool,
    durable: &Result<Vec<crate::config::Durable>, String>,
) -> Result<Result<Preflight, Hold>> {
    let status = reclaim::ignored(wt)?;
    let ignored: Vec<&str> = status
        .iter()
        .map(String::as_str)
        .filter(|e| !(jj_workspace && JJ_OWN.contains(e)))
        .collect();
    match nested_repos(wt, &ignored) {
        Ok(repos) if repos.is_empty() => {}
        Ok(repos) => {
            return Ok(Err(Hold::Keep(format!(
                "nested git repos under ignored paths, which may hold unpushed work: {}",
                list_some(&repos)
            ))));
        }
        Err(why) => return Ok(Err(Hold::Error(why))),
    }
    let (mut kept, mut output) = (Vec::new(), Vec::new());
    let mut lean_deleted = false;
    for entry in ignored {
        if lean.is_some_and(|c| c.owns(wt, entry)) {
            lean_deleted = true;
        } else if is_build_output(wt, entry)? {
            output.push(entry.to_owned());
        } else {
            kept.push(entry.to_owned());
        }
    }
    let mut copies = Vec::new();
    if !kept.is_empty() {
        let declared = match durable {
            Ok(d) => d.as_slice(),
            Err(e) => {
                return Ok(Err(Hold::Error(format!(
                    "could not load the config to find durable copies: {e}"
                ))));
            }
        };
        let (mut candidates, mut undeclared) = (Vec::new(), Vec::new());
        for entry in &kept {
            match durable::declaring(declared, entry) {
                Some(d) if durable::source_is_eligible(wt, &d.source)? => {
                    candidates.push((d, entry.as_str()));
                }
                _ => undeclared.push(entry.clone()),
            }
        }
        if !undeclared.is_empty() {
            return Ok(Err(Hold::Keep(format!(
                "ignored files that are not build output: {}",
                list_some(&undeclared)
            ))));
        }
        match durable::verify(wt, &candidates) {
            durable::Verdict::Copied(p) => copies = p,
            durable::Verdict::Refused(why) => {
                return Ok(Err(Hold::Keep(format!(
                    "ignored files with no verified durable copy: {}",
                    list_some(&why)
                ))));
            }
            durable::Verdict::Failed(why) => return Ok(Err(Hold::Error(why))),
        }
    }
    Ok(Ok(Preflight {
        met: String::new(),
        output,
        lean_deleted,
        copies,
    }))
}

/// Removes a clean worktree whose work meets the gate. `Ok(Err)` says why it was kept.
fn remove_worktree(
    repo: &Path,
    worktree: &str,
    gate: &Gate,
    expect: Option<&str>,
    lean: Option<&lean::Claim>,
    jj: Option<&Jj>,
    durable: &Result<Vec<crate::config::Durable>, String>,
) -> Result<Result<String, Hold>> {
    let pre = match preflight(Path::new(worktree), gate, expect, lean, jj, durable)? {
        Ok(p) => p,
        Err(h) => return Ok(Err(h)),
    };
    git::run(repo, &["worktree", "remove", worktree])
        .context("git worktree remove (without --force)")?;
    let mut detail = format!("removed {worktree}; {}", pre.met);
    if !pre.output.is_empty() {
        detail.push_str(&format!(
            "; build output deleted: {}",
            list_some(&pre.output)
        ));
    }
    if pre.lean_deleted {
        detail.push_str("; sr lean settings deleted");
    }
    if !pre.copies.is_empty() {
        let parts: Vec<String> = pre.copies.iter().map(durable::Proven::describe).collect();
        detail.push_str(&format!("; durable copies verified: {}", parts.join("; ")));
    }
    Ok(Ok(detail))
}

/// Why `full` is in use by a rebase or bisect in any worktree, which shows it as detached
/// (`Keep`), or why that could not be ruled out (`Error`).
pub(crate) fn branch_in_progress(repo: &Path, full: &str) -> Result<Option<Hold>> {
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
                    Err(e) => return Ok(Some(Hold::Error(unreadable(&linked, &e)))),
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
        Err(e) => return Ok(Some(Hold::Error(unreadable(&linked, &e)))),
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
                        let why = format!("{what} of it is in progress in {label}");
                        return Ok(Some(Hold::Keep(why)));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Ok(Some(Hold::Error(unreadable(&path, &e)))),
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

/// Deletes a branch whose tip meets the gate and that no worktree has checked out or is rebasing.
fn delete_branch(
    repo: &Path,
    branch: &str,
    gate: &Gate,
    expect: Option<&str>,
) -> Result<Result<String, Hold>> {
    let full = format!("refs/heads/{branch}");
    if branch_tip(repo, &full)?.is_none() {
        return Ok(Err(Hold::Keep("it no longer exists".into())));
    }
    let checked_out = git::worktree_list(repo)?
        .iter()
        .any(|w| w.branch.as_deref() == Some(full.as_str()));
    if checked_out {
        return Ok(Err(Hold::Keep(
            "another worktree has it checked out".into(),
        )));
    }
    if let Some(why) = branch_in_progress(repo, &full)? {
        return Ok(Err(why));
    }
    let sha = raw_commit(repo, &full)?;
    if let Some(why) = not_expected("its tip", &sha, expect) {
        return Ok(Err(Hold::Keep(why)));
    }
    if let Err(why) = gate_says(gate, &sha)? {
        return Ok(Err(why));
    }
    delete_if_at(repo, branch, &sha)
}

/// Why `sha` is not the `expect`ed commit, if one is set.
fn not_expected(what: &str, sha: &str, expect: Option<&str>) -> Option<String> {
    expect
        .filter(|e| *e != sha)
        .map(|e| format!("{what} {sha} is not the validated {e}"))
}

/// The commit the ref `full` points at, `None` when there is no such ref. A ref to a missing
/// or non-commit object is an error, not absence.
pub(crate) fn branch_tip(repo: &Path, full: &str) -> Result<Option<String>> {
    let refs = git::run(
        repo,
        &["for-each-ref", "--format=%(refname) %(objectname)", full],
    )?;
    let Some(value) = refs
        .lines()
        .find_map(|l| l.strip_prefix(full)?.strip_prefix(' '))
    else {
        return Ok(None);
    };
    let rev = format!("{full}^{{commit}}");
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            "--quiet",
            &rev,
        ])
        .output()
        .context("running git rev-parse")?;
    match out.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())),
        Some(1) => bail!("{full} points at {value}, which is missing or not a commit"),
        _ => bail!(
            "git rev-parse --verify {rev} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Compare-and-swap delete: the ref goes only if it still points at the tested `sha`.
pub(crate) fn delete_if_at(repo: &Path, branch: &str, sha: &str) -> Result<Result<String, Hold>> {
    let full = format!("refs/heads/{branch}");
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["update-ref", "-d", &full, sha])
        .output()
        .context("running git update-ref")?;
    if out.status.success() {
        return Ok(Ok(format!("deleted {branch} (was {sha})")));
    }
    match branch_tip(repo, &full)? {
        None => Ok(Err(Hold::Keep("it no longer exists".into()))),
        Some(now) if now != sha => Ok(Err(Hold::Keep(format!(
            "it moved after the landed check (tested {sha})"
        )))),
        Some(_) => bail!(
            "git update-ref -d {full} {sha} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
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

    fn state_of(json: &str) -> TerminalState {
        terminal_state_of(&serde_json::from_str::<serde_json::Value>(json).unwrap())
    }

    #[test]
    fn a_stack_tasks_retry_hints_keep_its_branches_on_origin() {
        let opts = |stack_task| Options {
            keep_worktree: false,
            orca_state_fresh: true,
            worker_ended: false,
            rerun_workspace: None,
            deadline: None,
            to_stderr: false,
            expect_tip: None,
            scan: Default::default(),
            remote_layers: false,
            stack_task,
        };
        assert_eq!(
            rerun_plain(3, &opts(true)),
            "sr task cleanup T-3 --keep-remote"
        );
        assert_eq!(rerun_plain(3, &opts(false)), "sr task cleanup T-3");
        assert_eq!(
            rerun_worker_ended(3, &opts(true)),
            "sr task cleanup T-3 --worker-ended --keep-remote"
        );
    }

    #[test]
    fn closed_terminal_answer_is_ended() {
        let closed = r#"{"terminal":{"handle":"term_4cf7","connected":false,"writable":false,
            "orphaned":true,"exitCause":{"kind":"operator_close"}}}"#;
        assert_eq!(
            state_of(closed),
            TerminalState::Ended("operator_close".to_owned())
        );
    }

    #[test]
    fn live_terminal_answer_is_live() {
        assert_eq!(
            state_of(r#"{"terminal":{"handle":"term_w1","connected":true,"writable":true}}"#),
            TerminalState::Live
        );
    }

    #[test]
    fn only_a_disconnected_terminal_with_an_exit_cause_is_ended() {
        let live_with_cause =
            r#"{"terminal":{"connected":true,"exitCause":{"kind":"operator_close"}}}"#;
        assert_eq!(state_of(live_with_cause), TerminalState::Live);
        for detached in [
            r#"{"terminal":{"connected":false}}"#,
            r#"{"terminal":{"connected":false,"exitCause":null}}"#,
            r#"{"terminal":{"connected":false,"exitCause":"operator_close"}}"#,
            r#"{"terminal":{}}"#,
            r#"{"terminal":{"connected":"false","exitCause":{"kind":"x"}}}"#,
            r#"{}"#,
        ] {
            assert_eq!(state_of(detached), TerminalState::Detached, "{detached}");
        }
    }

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
        assert!(
            matches!(&got, Err(Hold::Keep(w)) if w.contains("moved")),
            "{got:?}"
        );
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

    /// `main` has `f`; `low` changes `f` (a review fix) and `up` branched from `main`, so a
    /// merge of `up` into `low` with `main` as the base applies only `up`'s own change.
    fn layered_repo() -> (tempfile::TempDir, String, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_in(repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f"), "a\n").unwrap();
        git_in(repo, &["add", "f"]);
        git_in(repo, &["commit", "-q", "-m", "one"]);
        git_in(repo, &["checkout", "-q", "-b", "low"]);
        std::fs::write(repo.join("f"), "low\n").unwrap();
        git_in(repo, &["commit", "-q", "-am", "low"]);
        git_in(repo, &["checkout", "-q", "-b", "up", "main"]);
        std::fs::write(repo.join("g"), "up\n").unwrap();
        git_in(repo, &["add", "g"]);
        git_in(repo, &["commit", "-q", "-m", "up"]);
        let rev = |r: &str| git_in(repo, &["rev-parse", r]);
        let (main, low, up) = (rev("main"), rev("low"), rev("up"));
        (dir, main, low, up)
    }

    /// The design-t317 case: four stacked layers, each rewriting the line the one below wrote,
    /// each squash-merged onto `main` in order as GitHub does after re-parenting it (a commit
    /// whose tree is the layer's tree and whose parent is the previous squash).
    struct Squashed {
        dir: tempfile::TempDir,
        base: String,
        layers: Vec<String>,
        squashes: Vec<String>,
    }

    impl Squashed {
        fn new(layer_one_adds_file: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path();
            git_in(repo, &["init", "-q", "-b", "main"]);
            std::fs::write(repo.join("f"), "base\n").unwrap();
            git_in(repo, &["add", "f"]);
            git_in(repo, &["commit", "-q", "-m", "base"]);
            let base = git_in(repo, &["rev-parse", "main"]);
            git_in(repo, &["checkout", "-q", "-b", "stack"]);
            let mut layers = Vec::new();
            for n in 1..=4 {
                std::fs::write(repo.join("f"), format!("v{n}\n")).unwrap();
                if n == 1 && layer_one_adds_file {
                    std::fs::write(repo.join("a"), "only layer one\n").unwrap();
                    git_in(repo, &["add", "a"]);
                }
                if n == 4 {
                    std::fs::write(repo.join("t"), "top\n").unwrap();
                    git_in(repo, &["add", "t"]);
                }
                git_in(repo, &["commit", "-q", "-am", &format!("layer {n}")]);
                layers.push(git_in(repo, &["rev-parse", "HEAD"]));
            }
            git_in(repo, &["checkout", "-q", "main"]);
            let mut squashes: Vec<String> = Vec::new();
            for (n, layer) in layers.iter().enumerate() {
                let tree = git_in(repo, &["rev-parse", &format!("{layer}^{{tree}}")]);
                let parent = squashes.last().unwrap_or(&base).clone();
                let msg = format!("squash {} (#{})", n + 1, 38 + n);
                let sq = git_in(repo, &["commit-tree", &tree, "-p", &parent, "-m", &msg]);
                squashes.push(sq);
            }
            git_in(repo, &["reset", "-q", "--hard", squashes.last().unwrap()]);
            Squashed {
                dir,
                base,
                layers,
                squashes,
            }
        }

        fn repo(&self) -> &Path {
            self.dir.path()
        }

        /// A commit on `main` whose tree is `tree`'s, on top of the current `main`.
        fn commit_tree_on_main(&self, tree_of: &str, msg: &str) -> String {
            let repo = self.repo();
            let tree = git_in(repo, &["rev-parse", &format!("{tree_of}^{{tree}}")]);
            let c = git_in(repo, &["commit-tree", &tree, "-p", "main", "-m", msg]);
            git_in(repo, &["reset", "-q", "--hard", &c]);
            c
        }

        fn verdicts(&self) -> Vec<Option<String>> {
            self.verdicts_anchored(&[])
        }

        fn verdicts_anchored(&self, anchors: &[bool]) -> Vec<Option<String>> {
            unlanded_stack(self.repo(), "refs/heads/main", &self.layers, anchors).unwrap()
        }
    }

    fn landed_flags(v: &[Option<String>]) -> Vec<bool> {
        v.iter().map(Option::is_none).collect()
    }

    #[test]
    fn squashed_stack_rebuilds_design_t317() {
        let st = Squashed::new(false);
        let plain = unlanded(st.repo(), "refs/heads/main", &st.layers[0]).unwrap();
        assert!(plain.is_some(), "the single-tip test misses layer 1");
        assert_eq!(landed_flags(&st.verdicts()), [true; 4]);
    }

    #[test]
    fn squashed_stack_with_reverted_top_is_not_all_landed() {
        let st = Squashed::new(false);
        st.commit_tree_on_main(&st.squashes[2], "revert squash 4");
        assert_eq!(
            landed_flags(&st.verdicts()),
            [true, true, true, false],
            "{:?}",
            st.verdicts()
        );
    }

    #[test]
    fn squashed_stack_with_reverted_bottom_is_not_landed() {
        let st = Squashed::new(true);
        assert_eq!(landed_flags(&st.verdicts()), [true; 4]);
        // Squash 1's change to `a` alone, reverted: the file goes, the rest stays.
        let repo = st.repo();
        git_in(repo, &["rm", "-q", "a"]);
        git_in(repo, &["commit", "-q", "-m", "revert squash 1's file"]);
        let v = st.verdicts();
        assert_eq!(landed_flags(&v), [false; 4], "{v:?}");
    }

    #[test]
    fn squashed_stack_fully_reverted_is_not_landed() {
        let st = Squashed::new(false);
        for sq in st.squashes.iter().rev().skip(1) {
            st.commit_tree_on_main(sq, "revert");
        }
        st.commit_tree_on_main(&st.base, "revert squash 1");
        let v = st.verdicts();
        assert_eq!(landed_flags(&v), [false; 4], "{v:?}");
    }

    #[test]
    fn squashed_stack_merge_commit_content_is_not_landed() {
        let st = Squashed::new(false);
        let repo = st.repo();
        // A merge commit whose resolution drops the top's file `t`.
        git_in(repo, &["rm", "-q", "t"]);
        let tree = git_in(repo, &["write-tree"]);
        let m = git_in(
            repo,
            &[
                "commit-tree",
                &tree,
                "-p",
                "main",
                "-p",
                &st.squashes[2],
                "-m",
                "merge",
            ],
        );
        git_in(repo, &["reset", "-q", "--hard", &m]);
        let v = st.verdicts();
        assert_eq!(landed_flags(&v), [false; 4], "{v:?}");
        let top = v[3].as_deref().unwrap();
        assert!(top.contains("merge commit"), "{top}");
    }

    #[test]
    fn squashed_stack_unrelated_branch_does_not_carry() {
        let st = Squashed::new(false);
        // The third squash is on the trunk, but is not a descendant of layers 1 or 2.
        let shas = vec![
            st.layers[0].clone(),
            st.layers[1].clone(),
            st.squashes[2].clone(),
        ];
        let v = unlanded_stack(st.repo(), "refs/heads/main", &shas, &[]).unwrap();
        assert_eq!(landed_flags(&v), [false, false, true], "{v:?}");
    }

    #[test]
    fn squashed_stack_lower_layer_not_carried_gets_its_own_verdict() {
        let st = Squashed::new(false);
        let repo = st.repo();
        git_in(repo, &["checkout", "-q", "-b", "side", &st.base]);
        std::fs::write(repo.join("side"), "x\n").unwrap();
        git_in(repo, &["add", "side"]);
        git_in(repo, &["commit", "-q", "-m", "side"]);
        let side = git_in(repo, &["rev-parse", "HEAD"]);
        git_in(repo, &["checkout", "-q", "main"]);
        let top = st.layers[3].clone();
        let v = unlanded_stack(repo, "refs/heads/main", &[side, top.clone()], &[]).unwrap();
        assert_eq!(landed_flags(&v), [false, true], "{v:?}");
        // A lower layer that landed by itself passes on its own run, not by carry.
        let v =
            unlanded_stack(repo, "refs/heads/main", &[st.squashes[0].clone(), top], &[]).unwrap();
        assert_eq!(landed_flags(&v), [true, true], "{v:?}");
    }

    /// A trunk commit that edits `f` past what the squashes left, so `merge-tree` of any layer
    /// into `main` conflicts on `f`.
    fn edit_f_on_main(st: &Squashed) {
        let repo = st.repo();
        std::fs::write(repo.join("f"), "v5\n").unwrap();
        git_in(repo, &["commit", "-q", "-am", "later edit of f"]);
    }

    #[test]
    fn squashed_stack_recorded_top_carries_after_a_conflicting_commit() {
        let st = Squashed::new(false);
        edit_f_on_main(&st);
        let v = st.verdicts();
        assert_eq!(landed_flags(&v), [false; 4], "no anchor: {v:?}");
        let v = st.verdicts_anchored(&[false, false, false, true]);
        assert_eq!(landed_flags(&v), [true; 4], "{v:?}");
    }

    #[test]
    fn squashed_stack_recorded_layer_does_not_carry_upward() {
        let st = Squashed::new(false);
        st.commit_tree_on_main(&st.squashes[2], "revert squash 4");
        // Layer 2 is recorded: it and layer 1 pass; layer 3 passes its own run, the top does not.
        let v = st.verdicts_anchored(&[false, true, false, false]);
        assert_eq!(landed_flags(&v), [true, true, true, false], "{v:?}");
        // Without layer 3's own pass, a recorded layer 2 still leaves 3 and 4 judged as now.
        edit_f_on_main(&st);
        let v = st.verdicts_anchored(&[false, true, false, false]);
        assert_eq!(landed_flags(&v), [true, true, false, false], "{v:?}");
    }

    #[test]
    fn squashed_stack_anchor_carries_only_its_ancestors() {
        let st = Squashed::new(false);
        let repo = st.repo();
        git_in(repo, &["checkout", "-q", "-b", "side", &st.base]);
        std::fs::write(repo.join("side"), "x\n").unwrap();
        git_in(repo, &["add", "side"]);
        git_in(repo, &["commit", "-q", "-m", "side"]);
        let side = git_in(repo, &["rev-parse", "HEAD"]);
        git_in(repo, &["checkout", "-q", "main"]);
        edit_f_on_main(&st);
        let top = st.layers[3].clone();
        let v = unlanded_stack(
            repo,
            "refs/heads/main",
            &[side, st.layers[0].clone(), top],
            &[false, false, true],
        )
        .unwrap();
        assert_eq!(landed_flags(&v), [false, true, true], "{v:?}");
    }

    #[test]
    fn squashed_stack_recorded_then_reverted_still_landed() {
        let st = Squashed::new(false);
        // The trade-off in D-51: a top sr recorded before the trunk reverted it still counts.
        st.commit_tree_on_main(&st.squashes[2], "revert squash 4");
        let v = st.verdicts_anchored(&[false, false, false, true]);
        assert_eq!(landed_flags(&v), [true; 4], "{v:?}");
    }

    #[test]
    fn merge_tree_with_merge_base_applies_only_the_tip_range() {
        let (dir, main, low, up) = layered_repo();
        let repo = dir.path();
        let s = Scratch::new(repo).unwrap();
        let tree = s.merge_tree(&low, &up, Some(&main)).unwrap().unwrap();
        let listing = s.git(&["ls-tree", "--name-only", &tree], &[0]).unwrap().1;
        assert_eq!(listing, "f\ng");
        let f = s.git(&["show", &format!("{tree}:f")], &[0]).unwrap().1;
        assert_eq!(f, "low", "the lower layer's change to f is kept");
        // Without the base git picks the merge base itself: here the same commit, same tree.
        assert_eq!(s.merge_tree(&low, &up, None).unwrap(), Some(tree.clone()));
        // `other` and `low` both changed `f` since `main`, so the explicit base shows a conflict.
        git_in(repo, &["checkout", "-q", "-b", "other", "main"]);
        std::fs::write(repo.join("f"), "other\n").unwrap();
        git_in(repo, &["commit", "-q", "-am", "other"]);
        let other = git_in(repo, &["rev-parse", "other"]);
        assert_eq!(s.merge_tree(&low, &other, Some(&main)).unwrap(), None);
        assert!(s.merge_tree(&low, &up, Some("not-a-commit")).is_err());
    }

    #[test]
    fn writing_scratch_puts_objects_in_the_real_repo() {
        let (dir, main, low, up) = layered_repo();
        let repo = dir.path();
        let tree = {
            let s = Scratch::writing(repo).unwrap();
            s.merge_tree(&low, &up, Some(&main)).unwrap().unwrap()
        };
        // The scratch repo is gone; the tree it wrote is in the real repo.
        assert_eq!(git_in(repo, &["cat-file", "-t", &tree]), "tree");
        // A read-only scratch leaves nothing behind.
        let before = git_in(repo, &["count-objects", "-v"]);
        let s = Scratch::new(repo).unwrap();
        let again = s.merge_tree(&up, &low, Some(&main)).unwrap().unwrap();
        drop(s);
        assert_eq!(git_in(repo, &["count-objects", "-v"]), before);
        assert_eq!(git_in(repo, &["cat-file", "-t", &again]), "tree");
        // The repo's config and attributes still do not apply in a writing scratch.
        git_in(repo, &["config", "merge.evil.driver", "touch pwned; false"]);
        std::fs::write(repo.join(".git/info/attributes"), "* merge=evil\n").unwrap();
        let s = Scratch::writing(repo).unwrap();
        assert!(s.merge_tree(&low, &up, Some(&main)).unwrap().is_some());
        assert!(!repo.join("pwned").exists());
    }

    #[test]
    fn merge_tree_report_lists_conflicted_paths_nul_safe() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_in(repo, &["init", "-q", "-b", "main"]);
        let tricky = "g\nh";
        for f in ["f", tricky] {
            std::fs::write(repo.join(f), "a\n").unwrap();
        }
        git_in(repo, &["add", "."]);
        git_in(repo, &["commit", "-q", "-m", "base"]);
        let base = git_in(repo, &["rev-parse", "HEAD"]);
        for (branch, text) in [("l", "left\n"), ("r", "right\n")] {
            git_in(repo, &["checkout", "-q", "-b", branch, &base]);
            for f in ["f", tricky] {
                std::fs::write(repo.join(f), text).unwrap();
            }
            git_in(repo, &["commit", "-q", "-am", branch]);
        }
        let (l, r) = (
            git_in(repo, &["rev-parse", "l"]),
            git_in(repo, &["rev-parse", "r"]),
        );
        let s = Scratch::new(repo).unwrap();
        let got = s.merge_tree_report(&l, &r, Some(&base)).unwrap();
        let Merged::Conflict(paths) = got else {
            panic!("{got:?}");
        };
        assert_eq!(paths, ["f", "g\nh"], "one entry per path, newline kept");
        // Clean merges report the tree.
        let Merged::Clean(tree) = s.merge_tree_report(&l, &l, Some(&base)).unwrap() else {
            panic!("expected a clean merge");
        };
        assert_eq!(tree, git_in(repo, &["rev-parse", "l^{tree}"]));
    }

    /// `main` gains `h` and `sr/t-1` adds `g`, so the branch has not landed.
    fn unlanded_branch() -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_in(repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f"), "a\n").unwrap();
        git_in(repo, &["add", "f"]);
        git_in(repo, &["commit", "-q", "-m", "one"]);
        git_in(repo, &["checkout", "-q", "-b", "sr/t-1"]);
        std::fs::write(repo.join("g"), "b\n").unwrap();
        git_in(repo, &["add", "g"]);
        git_in(repo, &["commit", "-q", "-m", "branch"]);
        git_in(repo, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("h"), "c\n").unwrap();
        git_in(repo, &["add", "h"]);
        git_in(repo, &["commit", "-q", "-m", "main"]);
        let main = git_in(repo, &["rev-parse", "main"]);
        let tip = git_in(repo, &["rev-parse", "sr/t-1"]);
        assert!(unlanded(repo, "refs/heads/main", &tip).unwrap().is_some());
        (dir, main, tip)
    }

    #[test]
    fn branch_is_deleted_only_at_the_expected_tip() {
        let (dir, _, tip) = unlanded_branch();
        let repo = dir.path();
        let validated = git_in(repo, &["rev-parse", "sr/t-1~1"]);
        git_in(repo, &["merge", "-q", "--no-edit", "sr/t-1"]);
        let gate = Gate::new(
            repo,
            DoneWhen::Merged,
            "main",
            false,
            "sr/t-1",
            vec![],
            None,
        );
        let got = delete_branch(repo, "sr/t-1", &gate, Some(&validated)).unwrap();
        let want = format!("its tip {tip} is not the validated {validated}");
        assert!(matches!(&got, Err(Hold::Keep(w)) if *w == want), "{got:?}");
        let got = delete_branch(repo, "sr/t-1", &gate, Some(&tip)).unwrap();
        let want = format!("deleted sr/t-1 (was {tip})");
        assert!(matches!(&got, Ok(d) if *d == want), "{got:?}");
    }

    #[test]
    fn replace_ref_carrying_the_merged_tree_is_not_landed() {
        let (dir, main, tip) = unlanded_branch();
        let repo = dir.path();
        let merged = git_in(repo, &["merge-tree", "--write-tree", "main", "sr/t-1"]);
        let fake = git_in(repo, &["commit-tree", &merged, "-p", &main, "-m", "fake"]);
        git_in(repo, &["replace", &main, &fake]);
        let got = unlanded(repo, "refs/heads/main", &tip).unwrap();
        assert!(got.is_some(), "{got:?}");
    }

    #[test]
    fn replace_ref_making_the_tip_an_ancestor_is_not_landed() {
        let (dir, main, tip) = unlanded_branch();
        let repo = dir.path();
        let tree = git_in(repo, &["rev-parse", "main^{tree}"]);
        let fake = git_in(
            repo,
            &[
                "commit-tree",
                &tree,
                "-p",
                "main~1",
                "-p",
                &tip,
                "-m",
                "fake",
            ],
        );
        git_in(repo, &["replace", &main, &fake]);
        let (ancestor, _) =
            git::run_status(repo, &["merge-base", "--is-ancestor", &tip, "main"]).unwrap();
        assert!(ancestor, "the replace ref fools a plain ancestor check");
        let got = unlanded(repo, "refs/heads/main", &tip).unwrap();
        assert!(got.is_some(), "{got:?}");
    }

    #[test]
    fn grafts_do_not_make_the_tip_an_ancestor() {
        let (dir, main, tip) = unlanded_branch();
        let repo = dir.path();
        let parent = git_in(repo, &["rev-parse", "main~1"]);
        std::fs::write(
            repo.join(".git/info/grafts"),
            format!("{main} {parent} {tip}\n"),
        )
        .unwrap();
        let got = unlanded(repo, "refs/heads/main", &tip).unwrap();
        assert!(got.is_some(), "{got:?}");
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
    fn branch_tip_errors_when_git_fails_or_the_ref_dangles() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        assert!(branch_tip(repo, "refs/heads/main").is_err());
        git_in(repo, &["init", "-q", "-b", "main"]);
        git_in(repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let main = git_in(repo, &["rev-parse", "main"]);
        assert_eq!(branch_tip(repo, "refs/heads/main").unwrap(), Some(main));
        assert_eq!(branch_tip(repo, "refs/heads/sr/t-1").unwrap(), None);

        let missing = "1".repeat(40);
        std::fs::create_dir_all(repo.join(".git/refs/heads/sr")).unwrap();
        std::fs::write(repo.join(".git/refs/heads/sr/t-1"), format!("{missing}\n")).unwrap();
        let e = branch_tip(repo, "refs/heads/sr/t-1")
            .unwrap_err()
            .to_string();
        assert!(
            e.contains(&missing) && e.contains("missing or not a commit"),
            "{e}"
        );
    }

    #[test]
    fn a_failed_delete_of_the_tested_tip_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_in(repo, &["init", "-q", "-b", "main"]);
        git_in(repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git_in(repo, &["branch", "sr/t-1"]);
        let tested = git_in(repo, &["rev-parse", "sr/t-1"]);
        let lock = repo.join(".git/refs/heads/sr/t-1.lock");
        std::fs::write(&lock, "").unwrap();
        let e = delete_if_at(repo, "sr/t-1", &tested)
            .unwrap_err()
            .to_string();
        assert!(e.contains("update-ref -d") && e.contains(".lock"), "{e}");
        assert!(git::ref_exists(repo, "refs/heads/sr/t-1"));

        std::fs::remove_file(&lock).unwrap();
        git_in(repo, &["branch", "-D", "sr/t-1"]);
        let got = delete_if_at(repo, "sr/t-1", &tested).unwrap();
        assert!(
            matches!(&got, Err(Hold::Keep(w)) if w == "it no longer exists"),
            "{got:?}"
        );
    }

    #[test]
    fn unreadable_rebase_state_fails_the_branch_step() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git_in(repo, &["init", "-q", "-b", "main"]);
        git_in(repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let full = "refs/heads/sr/t-1";
        assert!(branch_in_progress(repo, full).unwrap().is_none());

        std::fs::create_dir_all(repo.join(".git/rebase-merge/head-name")).unwrap();
        let got = branch_in_progress(repo, full).unwrap();
        assert!(
            matches!(&got, Some(Hold::Error(w)) if w.contains("could not read") && w.contains("head-name")),
            "{got:?}"
        );
        std::fs::remove_dir_all(repo.join(".git/rebase-merge")).unwrap();

        std::fs::create_dir(repo.join(".git/rebase-merge")).unwrap();
        std::fs::write(
            repo.join(".git/rebase-merge/head-name"),
            format!("{full}\n"),
        )
        .unwrap();
        let got = branch_in_progress(repo, full).unwrap();
        assert!(
            matches!(&got, Some(Hold::Keep(w)) if w.contains("a rebase of it")),
            "{got:?}"
        );
        std::fs::remove_dir_all(repo.join(".git/rebase-merge")).unwrap();

        let linked = repo.join(".git/worktrees");
        std::fs::create_dir(&linked).unwrap();
        std::fs::set_permissions(&linked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = branch_in_progress(repo, full);
        std::fs::set_permissions(&linked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let got = got.unwrap();
        assert!(
            matches!(&got, Some(Hold::Error(w)) if w.contains("could not read") && w.contains("worktrees")),
            "{got:?}"
        );
    }

    #[test]
    fn nested_repos_are_found_without_following_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let wt = dir.path();
        std::fs::create_dir_all(outside.path().join("other/.git")).unwrap();
        std::fs::create_dir_all(wt.join("build/_deps/foo/.git")).unwrap();
        std::fs::create_dir_all(wt.join("build/sub")).unwrap();
        std::fs::write(wt.join("build/sub/.git"), "gitdir: /x\n").unwrap();
        std::fs::create_dir_all(wt.join("target/plain")).unwrap();
        std::os::unix::fs::symlink(outside.path(), wt.join("target/link")).unwrap();
        std::os::unix::fs::symlink(outside.path(), wt.join("out")).unwrap();
        let got = nested_repos(wt, &["build/", "target/", "out", "gone/"]).unwrap();
        assert_eq!(got, ["build/_deps/foo", "build/sub"]);
        assert!(nested_repos(wt, &["target/"]).unwrap().is_empty());
    }

    #[test]
    fn nested_repos_include_bare_repos() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path();
        for repo in ["build/mirror.git", "bare.git"] {
            for d in ["objects", "refs"] {
                std::fs::create_dir_all(wt.join(repo).join(d)).unwrap();
            }
            std::fs::write(wt.join(repo).join("HEAD"), "ref: refs/heads/main\n").unwrap();
        }
        std::fs::create_dir_all(wt.join("build/notbare/objects")).unwrap();
        std::fs::create_dir_all(wt.join("build/notbare/refs")).unwrap();
        let got = nested_repos(wt, &["build/", "bare.git/"]).unwrap();
        assert_eq!(got, ["bare.git", "build/mirror.git"]);
    }

    #[test]
    fn nested_repos_match_dot_git_in_any_case() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path();
        std::fs::create_dir_all(wt.join("build/up/.GIT")).unwrap();
        let got = nested_repos(wt, &["build/", "sub/.Git"]).unwrap();
        assert_eq!(got, ["build/up", "sub"]);
    }

    #[test]
    fn build_output_needs_an_ignored_untracked_allowlisted_dir() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path();
        git_in(wt, &["init", "-q", "-b", "main"]);
        std::fs::write(wt.join(".gitignore"), "target/\n/dist/\n*.local\nnotes/\n").unwrap();
        std::fs::create_dir_all(wt.join("dist")).unwrap();
        std::fs::write(wt.join("dist/kept.txt"), "x").unwrap();
        git_in(wt, &["add", ".gitignore"]);
        git_in(wt, &["add", "-f", "dist/kept.txt"]);
        git_in(wt, &["commit", "-q", "-m", "one"]);
        for p in [
            "target/",
            "sub/target/",
            "target/x.local",
            ".DS_Store",
            "a/.DS_Store",
        ] {
            assert!(is_build_output(wt, p).unwrap(), "{p}");
        }
        for p in [
            ".env",
            "build/creds.local",
            "src/build/",
            "notes/",
            "dist/creds.local",
            "src/dist/notes.local",
            "target.local",
            "tsconfig.tsbuildinfo",
            "src/mod.pyc",
            ".eslintcache",
        ] {
            assert!(!is_build_output(wt, p).unwrap(), "{p}");
        }
    }

    struct LeanWorktree {
        _dir: tempfile::TempDir,
        repo: std::path::PathBuf,
        wt: std::path::PathBuf,
        conn: Connection,
    }

    /// A linked worktree whose branch is already on `main`, with sr's lean file written.
    /// `dir_ignored` ignores `.claude/` as a whole, as a global gitignore does.
    fn lean_worktree(dir_ignored: bool) -> LeanWorktree {
        lean_worktree_ignoring(if dir_ignored { ".claude/\n" } else { "" })
    }

    /// As `lean_worktree`, with `gitignore` committed on the base when it is not empty.
    fn lean_worktree_ignoring(gitignore: &str) -> LeanWorktree {
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["config", "core.excludesFile", "/dev/null"]);
        std::fs::write(repo.join("a"), "x").unwrap();
        git_in(&repo, &["add", "a"]);
        if !gitignore.is_empty() {
            std::fs::write(repo.join(".gitignore"), gitignore).unwrap();
            git_in(&repo, &["add", ".gitignore"]);
        }
        git_in(&repo, &["commit", "-q", "-m", "one"]);
        let wt = repo.parent().unwrap().join("wt");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "sr/t-1",
                wt.to_str().unwrap(),
            ],
        );
        let conn = crate::db::open_memory().unwrap();
        for sql in [
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main')",
            "INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r')",
            "INSERT INTO task(workspace_id, title, kind) VALUES (1, 't', 'misc')",
        ] {
            conn.execute(sql, []).unwrap();
        }
        let out = lean::prepare(&wt, &crate::config::Lean::default(), &[], &conn, 1);
        assert_eq!(out, lean::Outcome::Written);
        LeanWorktree {
            _dir: dir,
            repo,
            wt,
            conn,
        }
    }

    fn remove(w: &LeanWorktree) -> Result<Result<String, Hold>> {
        let gate = Gate::new(
            &w.repo,
            DoneWhen::Merged,
            "main",
            false,
            "sr/t-1",
            vec![],
            None,
        );
        let claim = lean::claim(&w.conn, 1, &w.wt.to_string_lossy()).unwrap();
        remove_worktree(
            &w.repo,
            &w.wt.to_string_lossy(),
            &gate,
            None,
            claim.as_ref(),
            None,
            &Ok(Vec::new()),
        )
    }

    #[test]
    fn bazel_links_do_not_hold_the_worktree_but_a_real_bazel_bin_does() {
        let w = lean_worktree_ignoring("/bazel-*\n");
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("payload"), "keep").unwrap();
        for name in ["bazel-bin", "bazel-out", "bazel-testlogs", "bazel-wt"] {
            std::os::unix::fs::symlink(outside.path(), w.wt.join(name)).unwrap();
        }
        let detail = remove(&w).unwrap().unwrap_or_else(|h| panic!("{h:?}"));
        assert!(detail.contains("bazel-bin"), "{detail}");
        assert!(!w.wt.exists());
        assert_eq!(
            std::fs::read_to_string(outside.path().join("payload")).unwrap(),
            "keep"
        );

        let w = lean_worktree_ignoring("/bazel-*\n");
        std::fs::create_dir(w.wt.join("bazel-bin")).unwrap();
        std::fs::write(w.wt.join("bazel-bin/f"), "x").unwrap();
        let Err(Hold::Keep(why)) = remove(&w).unwrap() else {
            panic!("expected a hold");
        };
        assert!(
            why.contains("ignored files that are not build output") && why.contains("bazel-bin/"),
            "{why}"
        );
        assert!(w.wt.join("bazel-bin/f").is_file());
    }

    #[test]
    fn an_unchanged_lean_file_does_not_hold_the_worktree() {
        for dir_ignored in [false, true] {
            let w = lean_worktree(dir_ignored);
            let detail = remove(&w).unwrap().unwrap_or_else(|h| panic!("{h:?}"));
            assert!(detail.contains("sr lean settings deleted"), "{detail}");
            assert!(!w.wt.exists(), "dir_ignored={dir_ignored}");
        }
    }

    #[test]
    fn an_edited_lean_file_holds_the_worktree() {
        for dir_ignored in [false, true] {
            let w = lean_worktree(dir_ignored);
            std::fs::write(w.wt.join(".claude/settings.local.json"), "{}").unwrap();
            let Err(Hold::Keep(why)) = remove(&w).unwrap() else {
                panic!("expected a hold");
            };
            assert!(
                why.contains("ignored files that are not build output"),
                "{why}"
            );
            assert!(w.wt.exists());
        }
    }

    #[test]
    fn another_file_in_claude_holds_the_worktree() {
        for dir_ignored in [false, true] {
            let w = lean_worktree(dir_ignored);
            std::fs::write(w.wt.join(".claude/notes.md"), "keep me").unwrap();
            let Err(Hold::Keep(why)) = remove(&w).unwrap() else {
                panic!("expected a hold");
            };
            // Without a directory rule, git shows the other file as untracked, not ignored.
            let want = if dir_ignored { ".claude/" } else { "untracked" };
            assert!(why.contains(want), "{why}");
            assert!(w.wt.join(".claude/notes.md").exists());
        }
    }

    #[test]
    fn a_worktree_without_a_lean_record_is_held_by_its_file() {
        let w = lean_worktree(false);
        lean::forget(&w.conn, 1, &w.wt.to_string_lossy()).unwrap();
        let Err(Hold::Keep(why)) = remove(&w).unwrap() else {
            panic!("expected a hold");
        };
        assert!(why.contains(".claude/settings.local.json"), "{why}");
    }
}
