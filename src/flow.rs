//! Build and debug pipeline commands: plans, `sr task advance` and verdicts (D-14).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::Value;

use crate::app::{
    self, CrossWorkspace, Ctx, Dispatch, Placement, RunAs, check_workspace, record_cross,
    require_task, resolve_task,
};
use crate::config::{self, ConfigRole, Overrides};
use crate::feature::Owner;
use crate::interrupt;
use crate::needs::Decider;
use crate::pipeline::{
    self, MAX_PLAN_BYTES, PipelineFacts, ReviewReport, Role, RoundRules, Stage, StepOutcome,
    ValidationReport,
};
use crate::plan_review;
use crate::relay::{self, About, Delivery};
use crate::rounds::{self, Allowed};
use crate::stack;
use crate::status::{self, Status};
use crate::{git, lean, sha256, spec, store, worker};

const SHA_PREFIX_MIN: usize = 12;

// ---- task and plan rows -------------------------------------------------------------------

pub(crate) struct TaskRow {
    pub id: i64,
    pub task_ref: String,
    pub title: String,
    pub kind: String,
    /// Build or debug task from before the pipeline (migration 0005); it keeps the old flow.
    pub legacy: bool,
    /// A doc task whose first revision gets one review before the user sees it.
    pub review: bool,
    pub brief: String,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    /// The run the task dispatches on: its bound run, else the workspace's.
    pub run_id: Option<String>,
    /// The workspace's run, which unbound tasks use.
    pub ws_run: Option<String>,
    pub remote: Option<String>,
    /// The task's own base, else the repo's default.
    pub base: String,
    /// `local` when the task started from a local branch or a predecessor (`remote` else).
    pub base_kind: String,
    /// The task `--after` named, whose branch is `base`.
    pub base_task_id: Option<i64>,
    pub start_sha: Option<String>,
    /// The Rust target directory sr recorded for the task, if any.
    pub target_dir: Option<String>,
    /// The result is checked against the design before `ready` (D-37).
    pub result_check: bool,
    /// The worktree is a jj workspace: the repo's jj mode is `workers`, and the task is neither
    /// a stack nor a check task, whose worktrees are plain git.
    pub jj_workers: bool,
}

pub(crate) fn load_task(conn: &Connection, id: i64) -> Result<TaskRow> {
    Ok(conn.query_row(
        "SELECT t.title, t.kind, t.brief, t.worktree, t.branch,
                coalesce(t.orca_run_id, w.orca_run_id), r.remote,
                t.legacy, t.review, coalesce(t.base, r.default_base), w.orca_run_id,
                t.target_dir, t.base_kind, t.base_task_id, t.start_sha, t.result_check,
                (r.jj = 'workers' AND t.kind NOT IN ('stack', 'check'))
         FROM task t JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
         WHERE t.id = ?1",
        params![id],
        |r| {
            Ok(TaskRow {
                id,
                task_ref: format!("T-{id}"),
                title: r.get(0)?,
                kind: r.get(1)?,
                brief: r.get(2)?,
                worktree: r.get(3)?,
                branch: r.get(4)?,
                run_id: r.get(5)?,
                remote: r.get(6)?,
                legacy: r.get(7)?,
                review: r.get(8)?,
                base: r.get(9)?,
                ws_run: r.get(10)?,
                target_dir: r.get(11)?,
                base_kind: r.get(12)?,
                base_task_id: r.get(13)?,
                start_sha: r.get(14)?,
                result_check: r.get(15)?,
                jj_workers: r.get(16)?,
            })
        },
    )?)
}

impl TaskRow {
    /// The run a dispatch for this task needs the caller bound to: its own run when that is
    /// not the workspace's.
    pub(crate) fn bound_run(&self) -> Option<&str> {
        self.run_id
            .as_deref()
            .filter(|r| Some(*r) != self.ws_run.as_deref())
    }

    pub(crate) fn worktree(&self) -> Result<&str> {
        self.worktree
            .as_deref()
            .filter(|w| Path::new(w).is_dir())
            .with_context(|| format!("{} has no worktree on disk", self.task_ref))
    }

    pub(crate) fn run_id(&self) -> Result<&str> {
        self.run_id
            .as_deref()
            .context("workspace has no Orca run; rerun `sr init`")
    }

    pub(crate) fn info<'a>(
        &'a self,
        worktree: &'a str,
        house_rules: Option<&'a str>,
    ) -> spec::TaskInfo<'a> {
        spec::TaskInfo {
            house_rules,
            target_dir: self.target_dir.as_deref(),
            task_ref: &self.task_ref,
            title: &self.title,
            kind: &self.kind,
            worktree,
            branch: self.branch.as_deref().unwrap_or("-"),
            brief: &self.brief,
            local_base: (self.base_kind == "local").then_some(spec::LocalBase {
                branch: &self.base,
                after: self.base_task_id,
            }),
            jj_workers: self.jj_workers,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Decision {
    pub decision: String,
    pub note: Option<String>,
    pub actor: String,
    pub decided_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanRow {
    #[serde(skip)]
    pub id: i64,
    pub revision: i64,
    pub sha256: String,
    pub steps: Vec<String>,
    #[serde(skip)]
    pub body: String,
    #[serde(skip)]
    pub attempt_id: Option<i64>,
    #[serde(skip)]
    pub event_id: i64,
    pub submitted_at: String,
    pub decision: Option<Decision>,
    /// The revision this one amends (VALIDATION only); `None` for a planner's or builder's.
    pub amends: Option<i64>,
    #[serde(skip)]
    pub amends_id: Option<i64>,
    /// An amendment the user declined: its parent stays in force.
    pub declined: bool,
    /// The plan reviewer whose pass approved this revision or one it amends (D-35).
    #[serde(skip)]
    pub auto_by: Option<String>,
}

impl PlanRow {
    pub(crate) fn is_approved(&self) -> bool {
        self.decision
            .as_ref()
            .is_some_and(|d| d.decision == "approved")
    }

    /// The subject of a message about this revision.
    pub(crate) fn about(&self) -> About<'_> {
        About::Plan {
            rev: self.revision,
            sha: &self.sha256,
            after: self.event_id,
        }
    }

    pub(crate) fn info(&self) -> spec::PlanInfo<'_> {
        spec::PlanInfo {
            rev: self.revision,
            sha: &self.sha256,
            body: &self.body,
            auto_by: self.auto_by.as_deref(),
        }
    }
}

/// The task's plan at `rev`, else its latest revision (a declined amendment included).
pub(crate) fn plan_row(
    conn: &Connection,
    task_id: i64,
    rev: Option<i64>,
) -> Result<Option<PlanRow>> {
    plan_query(conn, task_id, rev, false)
}

/// The revision in force: the latest one that is not a declined amendment.
pub(crate) fn plan_in_force(conn: &Connection, task_id: i64) -> Result<Option<PlanRow>> {
    plan_query(conn, task_id, None, true)
}

fn plan_query(
    conn: &Connection,
    task_id: i64,
    rev: Option<i64>,
    in_force: bool,
) -> Result<Option<PlanRow>> {
    let row = conn
        .query_row(
            "SELECT p.id, p.revision, p.sha256, p.steps, p.body, p.attempt_id, p.event_id,
                    p.submitted_at, d.decision, d.note, d.actor, d.decided_at, p.amends,
                    (SELECT a.revision FROM plan a WHERE a.id = p.amends)
             FROM plan p LEFT JOIN plan_decision d ON d.plan_id = p.id
             WHERE p.task_id = ?1 AND (?2 IS NULL OR p.revision = ?2)
               AND (?3 = 0 OR NOT (p.amends IS NOT NULL AND coalesce(d.decision, '') = 'changes_requested'))
             ORDER BY p.revision DESC LIMIT 1",
            params![task_id, rev, in_force],
            |r| {
                let steps: String = r.get(3)?;
                let decision: Option<String> = r.get(8)?;
                let amends_id: Option<i64> = r.get(12)?;
                let declined =
                    amends_id.is_some() && decision.as_deref() == Some("changes_requested");
                Ok(PlanRow {
                    id: r.get(0)?,
                    revision: r.get(1)?,
                    sha256: r.get(2)?,
                    steps: serde_json::from_str(&steps).unwrap_or_default(),
                    body: r.get(4)?,
                    attempt_id: r.get(5)?,
                    event_id: r.get(6)?,
                    submitted_at: r.get(7)?,
                    decision: match decision {
                        Some(d) => Some(Decision {
                            decision: d,
                            note: r.get(9)?,
                            actor: r.get(10)?,
                            decided_at: r.get(11)?,
                        }),
                        None => None,
                    },
                    amends: r.get(13)?,
                    amends_id,
                    declined,
                    auto_by: None,
                })
            },
        )
        .optional()?;
    let Some(mut row) = row else { return Ok(None) };
    row.auto_by = conn
        .query_row(
            "WITH RECURSIVE chain(id, amends) AS (
                 SELECT id, amends FROM plan WHERE id = ?1
                 UNION ALL SELECT p.id, p.amends FROM plan p JOIN chain c ON p.id = c.amends)
             SELECT d.actor FROM chain c JOIN plan_decision d ON d.plan_id = c.id
             WHERE d.actor LIKE 'plan-reviewer:%' OR d.actor LIKE 'round-decider:%'
                OR d.actor = 'director' LIMIT 1",
            params![row.id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|a| interrupt::stood_in(&a));
    Ok(Some(row))
}

/// The revision in force, which must be approved.
fn approved_plan(conn: &Connection, task_id: i64) -> Result<PlanRow> {
    plan_in_force(conn, task_id)?
        .filter(PlanRow::is_approved)
        .context("the task has no approved plan")
}

pub(crate) fn require_pipeline(t: &TaskRow) -> Result<()> {
    if t.legacy {
        bail!(
            "{} is a {} task created before the plan, review and validation pipeline was \
             installed; it keeps the old flow (`sr task start` to start or retry it, \
             `sr task done` to close it)",
            t.task_ref,
            t.kind
        );
    }
    if t.kind == "doc" {
        bail!(
            "{} is a doc task; it has no plan, review and validation pipeline. Use `sr doc \
             submit`, `sr doc show` and `sr doc approve`",
            t.task_ref
        );
    }
    if t.kind == "stack" {
        bail!(
            "{} is a stack task; sr writes its gate plan when the stack is assembled, and it has \
             no builder or reviewer, so this command is not for it",
            t.task_ref
        );
    }
    if !pipeline::is_pipeline_kind(&t.kind) {
        bail!(
            "{} is a {} task; only build and debug tasks have the plan, review and validation pipeline",
            t.task_ref,
            t.kind
        );
    }
    Ok(())
}

/// Whether `id` is a stack task.
pub(crate) fn is_stack_task(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT kind = 'stack' FROM task WHERE id = ?1",
        params![id],
        |r| r.get(0),
    )?)
}

/// As [`require_pipeline`], and a stack task too: it has a gate plan and a gate verdict.
pub(crate) fn require_gated(t: &TaskRow) -> Result<()> {
    if t.kind == "stack" {
        return Ok(());
    }
    require_pipeline(t)
}

pub(crate) fn require_open(conn: &Connection, t: &TaskRow) -> Result<()> {
    let st = status::task_status(conn, t.id)?;
    if matches!(st, Status::Done | Status::Canceled) {
        bail!("{} is {st}", t.task_ref);
    }
    Ok(())
}

/// Why the caller looks like a worker, if it does.
pub(crate) fn worker_context(conn: &Connection) -> Result<Option<String>> {
    worker::context_at(conn, &app::cwd_top()?)
}

pub(crate) fn read_input(path: &Path, limit: usize, what: &str) -> Result<String> {
    let raw = app::read_brief(None, Some(path.to_path_buf()))?;
    if raw.len() > limit {
        bail!("the {what} is {} bytes; the limit is {limit}", raw.len());
    }
    if raw.trim().is_empty() {
        bail!("the {what} is empty");
    }
    Ok(raw)
}

// ---- git ----------------------------------------------------------------------------------

pub(crate) fn head(worktree: &str) -> Result<String> {
    git::run(Path::new(worktree), &["rev-parse", "HEAD"])
}

/// The commit the task's worktree is at: HEAD, or in jj `workers` mode the commit jj confirms.
pub(crate) fn task_head(conn: &Connection, task: i64, worktree: &str) -> Result<String> {
    git::task_tip(crate::jj::tip_mode(conn, task)?, worktree)
}

/// Porcelain lines for tracked changes, and for untracked files that no ignore rule covers.
pub(crate) fn changes(worktree: &str) -> Result<(Vec<String>, Vec<String>)> {
    let out = git::run(Path::new(worktree), &["status", "--porcelain"])?;
    let (untracked, tracked): (Vec<String>, Vec<String>) = out
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .partition(|l| l.starts_with("??"));
    Ok((tracked, untracked))
}

/// Ignored editor and compiler caches that sit beside the sources. Not build output for
/// cleanup, which would delete a real file under such a name.
const CACHE_NAMES: [&str; 1] = [".eslintcache"];
const CACHE_SUFFIXES: [&str; 2] = [".tsbuildinfo", ".pyc"];

/// Whether an ignored entry is build output (as cleanup defines it) or a cache file.
fn is_rebuildable(wt: &Path, entry: &str) -> Result<bool> {
    let name = entry.rsplit('/').next().unwrap_or_default();
    if !entry.ends_with('/')
        && (CACHE_NAMES.contains(&name) || CACHE_SUFFIXES.iter().any(|s| name.ends_with(s)))
    {
        return Ok(true);
    }
    crate::reclaim::is_build_output(wt, entry)
}

/// Untracked files a validation step could pick up, one per file: those no ignore rule
/// covers, and ignored ones that are not [rebuildable](is_rebuildable), such as a
/// `conftest.py` in an ignored `notes/`. sr's own unchanged lean settings file, per `claim`,
/// is not loose.
pub(crate) fn loose_files(worktree: &str, claim: Option<&lean::Claim>) -> Result<BTreeSet<String>> {
    let wt = Path::new(worktree);
    let split = |out: String| -> Vec<String> {
        out.split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let mut out: BTreeSet<String> = split(git::run(
        wt,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?)
    .into_iter()
    .collect();
    let status = git::run(
        wt,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=matching",
            "--untracked-files=normal",
        ],
    )?;
    for entry in status.split('\0').filter_map(|l| l.strip_prefix("!! ")) {
        if is_rebuildable(wt, entry)? || claim.is_some_and(|c| c.owns(wt, entry)) {
            continue;
        }
        if !entry.ends_with('/') {
            out.insert(entry.to_owned());
            continue;
        }
        let files = git::run(
            wt,
            &[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "-z",
                "--",
                entry,
            ],
        )?;
        for f in split(files) {
            if !is_rebuildable(wt, &f)? && !claim.is_some_and(|c| c.owns(wt, &f)) {
                out.insert(f);
            }
        }
    }
    Ok(out)
}

/// [`loose_files`] as recorded on a reviewer or validator attempt at its start.
pub(crate) fn loose_snapshot(conn: &Connection, task_id: i64, worktree: &str) -> Result<String> {
    let claim = lean::claim(conn, task_id, worktree)?;
    Ok(serde_json::to_string(&loose_files(
        worktree,
        claim.as_ref(),
    )?)?)
}

pub(crate) fn require_clean(
    conn: &Connection,
    t: &TaskRow,
    worktree: &str,
    before: &str,
) -> Result<()> {
    if let Some(rw) = crate::jj::rewritten(conn, t.id)? {
        bail!(
            "{} cannot go to {before}. {}",
            t.task_ref,
            rw.director_text()
        );
    }
    let (tracked, untracked) = changes(worktree)?;
    if !tracked.is_empty() || !untracked.is_empty() {
        let all: Vec<_> = tracked.into_iter().chain(untracked).collect();
        bail!(
            "{}'s worktree has uncommitted changes, so it cannot go to {before}:\n  {}\n\
             The builder must commit its work through /commit first.",
            t.task_ref,
            all.join("\n  ")
        );
    }
    // After the dirty check, so nothing runs in a worktree with loose files.
    crate::jj::pin(conn, t.id)
        .map_err(|e| anyhow!("{} cannot go to {before}. {e:#}", t.task_ref))?;
    Ok(())
}

/// How a [`PinnedBase`] was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PinSource {
    /// Fetched `origin/<base>`.
    Origin,
    /// Read from the local branch because the repo has no origin.
    NoOrigin,
    /// The local branch the task started from (`--base-local`), not fetched.
    Local,
    /// The current tip of the branch of the task named by `--after`, not fetched.
    Predecessor,
    /// The task's start commit, because its local base branch no longer exists.
    StartSha,
}

impl PinSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            PinSource::Origin => "origin",
            PinSource::NoOrigin => "no_origin",
            PinSource::Local => "local",
            PinSource::Predecessor => "predecessor",
            PinSource::StartSha => "start_sha",
        }
    }

    fn parse(s: &str) -> Option<PinSource> {
        Some(match s {
            "origin" => PinSource::Origin,
            "no_origin" => PinSource::NoOrigin,
            "local" => PinSource::Local,
            "predecessor" => PinSource::Predecessor,
            "start_sha" => PinSource::StartSha,
            _ => return None,
        })
    }
}

/// The base commit a reviewer or validator compares against, fixed when it starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PinnedBase {
    pub sha: String,
    /// `origin/<base>`, or the local `<base>` branch when nothing was fetched.
    pub refname: String,
    /// Not fetched: read from a local branch or taken from the task's start commit.
    pub local: bool,
    pub source: PinSource,
    /// The task `--after` named, for [`PinSource::Predecessor`]; known only at pin time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<i64>,
    /// The assembly of the recorded base the pin is, for a design stack's member; known only at
    /// pin time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assembly: Option<i64>,
    /// The pin is an assembled commit the task had merged in, which may be in no assembly.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub merged_in: bool,
    /// UTC, from the clock at the fetch or lookup.
    pub at: String,
}

const BASE_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Whether `base` is a plain branch name: valid as `refs/heads/<base>` and not an option.
/// It ends up in a refspec, so a `:` or a leading `-` must never reach git.
pub(crate) fn check_base_name(dir: &Path, base: &str) -> Result<()> {
    let ok = !base.is_empty()
        && !base.starts_with('-')
        && git::run_status(dir, &["check-ref-format", &format!("refs/heads/{base}")])
            .is_ok_and(|(ok, _)| ok);
    if !ok {
        bail!("{base:?} is not a branch name sr can pin");
    }
    Ok(())
}

/// The commit of `refs/heads/<base>`, or `None` when that branch does not exist.
fn local_tip(wt: &Path, base: &str) -> Result<Option<String>> {
    let rev = format!("refs/heads/{base}^{{commit}}");
    if !git::ref_exists(wt, &format!("refs/heads/{base}")) {
        return Ok(None);
    }
    Ok(Some(git::run(
        wt,
        &["rev-parse", "--verify", "--end-of-options", &rev],
    )?))
}

fn now(conn: &Connection) -> Result<String> {
    Ok(
        conn.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')", [], |r| {
            r.get(0)
        })?,
    )
}

/// A design stack's member is judged against the newest assembled commit its branch holds: the
/// one it started from or last had merged in, read without a fetch. The ref name stays the
/// trunk's. A start from the trunk itself is not recorded work, so it is pinned as any task is.
fn pin_recorded_base(conn: &Connection, t: &TaskRow, wt: &Path) -> Result<Option<PinnedBase>> {
    for b in crate::stack::recorded_bases(conn, t.id)? {
        let from_trunk = b.how == crate::stack::BaseHow::Start && b.assembly.is_none();
        if from_trunk || !git::is_ancestor(wt, &b.commit, "HEAD")? {
            continue;
        }
        let refname = if t.remote.is_some() {
            format!("origin/{}", t.base)
        } else {
            t.base.clone()
        };
        return Ok(Some(PinnedBase {
            sha: b.commit,
            refname,
            local: true,
            source: PinSource::StartSha,
            after: None,
            assembly: b.assembly,
            merged_in: b.how == crate::stack::BaseHow::Merged,
            at: now(conn)?,
        }));
    }
    Ok(None)
}

/// Pins a local-based task to its base branch's tip without fetching, or to its start commit
/// when that branch is gone.
fn pin_local_base(conn: &Connection, t: &TaskRow, wt: &Path, what: &str) -> Result<PinnedBase> {
    let base = t.base.as_str();
    let (sha, source) = match local_tip(wt, base)? {
        Some(sha) if t.base_task_id.is_some() => (sha, PinSource::Predecessor),
        Some(sha) => (sha, PinSource::Local),
        None => {
            let start = t.start_sha.as_deref().with_context(|| {
                format!(
                    "{}'s base branch {base} no longer exists and it has no recorded start commit",
                    t.task_ref
                )
            })?;
            let sha = git::run(
                wt,
                &[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{start}^{{commit}}"),
                ],
            )
            .with_context(|| format!("reading {}'s start commit", t.task_ref))?;
            store::add_event(
                conn,
                t.id,
                None,
                "base_pin_fallback",
                "sr",
                Some(&format!(
                    "base branch {base} no longer exists; the {what} base is the start commit {sha}"
                )),
                None,
            )?;
            (sha, PinSource::StartSha)
        }
    };
    Ok(PinnedBase {
        sha,
        refname: base.to_owned(),
        local: true,
        source,
        after: t.base_task_id,
        assembly: None,
        merged_in: false,
        at: now(conn)?,
    })
}

/// Fetches the task's base from origin and returns its commit; with no origin, reads the local
/// branch. A task that started from a local branch or a predecessor is pinned from that branch
/// without a fetch. A failed fetch is an error, never a fallback. `what` is `review` or
/// `validation`.
pub(crate) fn pin_base(
    conn: &Connection,
    t: &TaskRow,
    worktree: &str,
    what: &str,
) -> Result<PinnedBase> {
    let base = t.base.as_str();
    let wt = Path::new(worktree);
    check_base_name(wt, base)?;
    if let Some(pin) = pin_recorded_base(conn, t, wt)? {
        return Ok(pin);
    }
    if t.base_kind == "local" {
        return pin_local_base(conn, t, wt, what);
    }
    let (revspec, refname, local) = if t.remote.is_some() {
        let tracking = format!("refs/remotes/origin/{base}");
        let fail = |why: String| -> anyhow::Error {
            let msg = format!(
                "could not fetch origin/{base} to pin the {what} base: {why}. No {} was started; \
                 fix the remote, then rerun `sr task advance {}`",
                if what == "review" {
                    "reviewer"
                } else {
                    "validator"
                },
                t.task_ref
            );
            if let Err(e) = store::add_event(
                conn,
                t.id,
                None,
                "base_fetch_failed",
                "sr",
                Some(&msg),
                None,
            ) {
                errln!("sr: warning: could not record base_fetch_failed: {e:#}");
            }
            anyhow::anyhow!(msg)
        };
        let refspec = format!("+refs/heads/{base}:{tracking}");
        let fetched = git::fetch_by(
            wt,
            &["fetch", "--quiet", "--no-tags", "origin", &refspec],
            &[&tracking],
            Some(Instant::now() + BASE_FETCH_TIMEOUT),
        );
        match fetched {
            Err(e) => return Err(fail(format!("{e:#}"))),
            Ok((false, _, stderr)) => {
                let why = if stderr.is_empty() {
                    "git fetch failed".to_owned()
                } else {
                    stderr
                };
                return Err(fail(why));
            }
            Ok((true, _, _)) => {}
        }
        (tracking, format!("origin/{base}"), false)
    } else {
        (format!("refs/heads/{base}"), base.to_owned(), true)
    };
    let sha = git::run(
        wt,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revspec}^{{commit}}"),
        ],
    )
    .map_err(|e| {
        if local {
            anyhow::anyhow!("base {base} does not exist and the repo has no origin")
        } else {
            e.context(format!("reading {refname} after the fetch"))
        }
    })?;
    Ok(PinnedBase {
        sha,
        refname,
        local,
        source: if local {
            PinSource::NoOrigin
        } else {
            PinSource::Origin
        },
        after: None,
        assembly: None,
        merged_in: false,
        at: now(conn)?,
    })
}

// ---- plan commands ------------------------------------------------------------------------

/// Writes the next plan revision of `task_id` with its event and, unless `review`, a fresh
/// `plan_approval` wait; `describe` words the event. Returns the revision, the sha256 and the plan id.
#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_plan(
    tx: &Connection,
    task_id: i64,
    body: &str,
    steps: &[String],
    attempt: Option<i64>,
    actor: &str,
    review: bool,
    describe: impl FnOnce(i64, &str) -> String,
) -> Result<(i64, String, i64)> {
    let sha = sha256::hex(body.as_bytes());
    let rev: i64 = tx.query_row(
        "SELECT coalesce(max(revision), 0) + 1 FROM plan WHERE task_id = ?1",
        params![task_id],
        |r| r.get(0),
    )?;
    let ev = store::add_event(
        tx,
        task_id,
        attempt,
        "plan_submitted",
        actor,
        Some(&describe(rev, &sha)),
        None,
    )?;
    tx.execute(
        "INSERT INTO plan(task_id, revision, body, sha256, steps, attempt_id, event_id,
                          review_required)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            task_id,
            rev,
            body,
            sha,
            serde_json::to_string(steps)?,
            attempt,
            ev,
            review
        ],
    )?;
    let plan_id = tx.last_insert_rowid();
    close_approval_waits(tx, task_id, &format!("superseded by r{rev}"))?;
    if !review {
        store::open_wait(
            tx,
            task_id,
            "plan_approval",
            &format!("plan r{rev}"),
            attempt,
            None,
            "sr",
        )?;
    }
    Ok((rev, sha, plan_id))
}

pub fn plan_submit(ctx: &mut Ctx, file: &Path) -> Result<()> {
    ctx.ingest();
    let (id, implicit) = resolve_task(&ctx.conn, None)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action: "plan submit",
            confirm: None,
            implicit,
            owner: Owner::Skip("a worker command"),
        },
    )?;
    let t = load_task(&ctx.conn, id)?;
    require_pipeline(&t)?;
    require_open(&ctx.conn, &t)?;
    let body = read_input(file, MAX_PLAN_BYTES, "plan")?;
    let steps = pipeline::validation_steps(&body)?;
    pipeline::scope_section(&body)?;
    let numbered: Vec<(usize, &str)> = steps
        .iter()
        .enumerate()
        .map(|(i, s)| (i + 1, s.as_str()))
        .collect();
    pipeline::check_steps(&numbered)?;
    let sha = sha256::hex(body.as_bytes());
    let review = config::pipeline_settings()?.plan_review;
    let builder: Option<i64> = {
        let facts = pipeline::load(&ctx.conn, id)?;
        facts
            .attempts
            .iter()
            .rev()
            .find(|a| a.role == Role::Builder && a.facts.is_running())
            .map(|a| a.id)
    };
    let tx = ctx.conn.transaction()?;
    record_cross(&tx, id, "worker", cross)?;
    let (rev, _, _) = insert_plan(
        &tx,
        id,
        &body,
        &steps,
        builder,
        "worker",
        review,
        |rev, sha| {
            format!(
                "r{rev} sha256 {}: {} validation steps; plan review: {}",
                &sha[..SHA_PREFIX_MIN],
                steps.len(),
                if review { "on" } else { "off" }
            )
        },
    )?;
    tx.commit()?;
    outln!("{} plan r{rev} sha256 {sha}", t.task_ref);
    outln!("{} validation steps", steps.len());
    if review {
        let answer = if interrupt::is_auto(&ctx.conn, t.id)? {
            "an automatic approval, the user's decision or review findings to fix"
        } else {
            "either the user's decision or review findings to fix"
        };
        outln!(
            "A plan review runs before the user sees r{rev}. Ask the coordinator with `orca \
             orchestration ask`, naming r{rev} and sha256 {}, and end your turn. The answer is \
             {answer}.",
            &sha[..SHA_PREFIX_MIN]
        );
    } else {
        outln!(
            "Now ask the coordinator for approval with `orca orchestration ask`, naming r{rev} and \
             sha256 {}, and end your turn.",
            &sha[..SHA_PREFIX_MIN]
        );
    }
    Ok(())
}

/// `sr plan amend-validation`: records a revision that replaces only the VALIDATION section of the
/// revision in force, for the user to approve.
pub fn plan_amend_validation(
    ctx: &mut Ctx,
    task: &str,
    file: &Path,
    confirm: Option<&str>,
) -> Result<()> {
    ctx.ingest();
    if let Some(why) = worker_context(&ctx.conn)? {
        bail!(
            "refusing `plan amend-validation`: {why}. Amending VALIDATION is the Director's, \
             approved by the user; a worker never amends its own plan"
        );
    }
    let id = store::parse_task_id(task)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action: "plan amend-validation",
            confirm,
            implicit: false,
            owner: Owner::Guard,
        },
    )?;
    let t = load_task(&ctx.conn, id)?;
    if t.kind == "stack" {
        bail!(
            "{} is a stack task; its VALIDATION is generated from the gate: change the gate with \
             sr repo set --gate or sr stack assemble --gate-file",
            t.task_ref
        );
    }
    require_pipeline(&t)?;
    require_open(&ctx.conn, &t)?;
    let section = read_input(file, MAX_PLAN_BYTES, "VALIDATION section")?;
    // The stage is read under the write lock, so a concurrent advance cannot start a gate between
    // this check and the insert.
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let facts = pipeline::load(&tx, id)?;
    let stage = pipeline::derive_stage(&facts);
    let parent = plan_in_force(&tx, id)?;
    if let Some(why) = amend_refusal(&t, stage, parent.as_ref(), facts.gate_failed()) {
        bail!("{why}");
    }
    let parent = parent.context("internal: no plan in force")?;
    let body = pipeline::splice_validation(&parent.body, &section)?;
    if body == parent.body {
        bail!(
            "the new VALIDATION text is the current section of {} plan r{}; there is nothing to amend",
            t.task_ref,
            parent.revision
        );
    }
    if body.len() > MAX_PLAN_BYTES {
        bail!(
            "the amended plan is {} bytes; the limit is {MAX_PLAN_BYTES}",
            body.len()
        );
    }
    let steps = pipeline::validation_steps(&body)?;
    pipeline::scope_section(&body)?;
    let diff = pipeline::validation_diff(
        &parent.steps,
        &steps,
        &pipeline::validation_intro(&parent.body)?,
        &pipeline::validation_intro(&body)?,
    );
    let sha = sha256::hex(body.as_bytes());
    record_cross(&tx, id, "coordinator", cross)?;
    crate::decisions::record_chat(&tx, id, "plan amend-validation");
    let rev: i64 = tx.query_row(
        "SELECT coalesce(max(revision), 0) + 1 FROM plan WHERE task_id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    let ev = store::add_event(
        &tx,
        id,
        None,
        "plan_amended",
        "coordinator",
        Some(&format!(
            "r{rev} amends r{} (VALIDATION only) sha256 {}: {} validation steps",
            parent.revision,
            &sha[..SHA_PREFIX_MIN],
            steps.len()
        )),
        None,
    )?;
    tx.execute(
        "INSERT INTO plan(task_id, revision, body, sha256, steps, attempt_id, event_id, amends)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7)",
        params![
            id,
            rev,
            body,
            sha,
            serde_json::to_string(&steps)?,
            ev,
            parent.id
        ],
    )?;
    close_approval_waits(&tx, id, &format!("superseded by r{rev}"))?;
    store::open_wait(
        &tx,
        id,
        "plan_approval",
        &format!("plan r{rev} (amends r{}, VALIDATION only)", parent.revision),
        None,
        None,
        "sr",
    )?;
    tx.commit()?;
    let short = &sha[..SHA_PREFIX_MIN];
    outln!(
        "{} plan r{rev} sha256 {sha} (amends r{}, VALIDATION only)",
        t.task_ref,
        parent.revision
    );
    outln!("{} validation steps", steps.len());
    outln!(
        "\n{}",
        crate::design::escape(&diff_text(&diff, parent.revision))
    );
    outln!(
        "\nShow the user this VALIDATION diff (`sr plan show {} --summary`), then \
         `sr plan approve {} --rev {rev} --sha {short}` or `sr plan request-changes {} --rev {rev} \
         --sha {short} \"<changes>\"`. Approving keeps the build and a passed review at the \
         reviewed commit; no worker starts, and `sr task advance` stays refused until the user \
         decides.",
        t.task_ref,
        t.task_ref,
        t.task_ref
    );
    Ok(())
}

pub(crate) fn close_approval_waits(conn: &Connection, id: i64, why: &str) -> Result<()> {
    let open: Vec<i64> = conn
        .prepare(
            "SELECT id FROM wait WHERE task_id = ?1 AND kind = 'plan_approval' AND closed_at IS NULL",
        )?
        .query_map(params![id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for w in open {
        store::close_wait(conn, w, why, "sr")?;
    }
    Ok(())
}

/// Why `amend-validation` cannot run at `stage`, if it cannot.
fn amend_refusal(
    t: &TaskRow,
    stage: Option<Stage>,
    plan: Option<&PlanRow>,
    gate_failed: bool,
) -> Option<String> {
    let r = &t.task_ref;
    let name = stage.map_or("-", Stage::as_str);
    let why = match stage {
        Some(
            Stage::Building
            | Stage::Reviewing
            | Stage::AwaitingReview
            | Stage::ReviewFailed
            | Stage::ReviewIncomplete
            | Stage::AwaitingValidation
            | Stage::ValidationIncomplete
            | Stage::ValidationFailed
            | Stage::GateAndCheckFailed
            | Stage::AdjudicationIncomplete
            | Stage::StepInvalid,
        ) => return None,
        Some(Stage::AwaitingAdjudication | Stage::Adjudicating) => {
            "the failed gate is being adjudicated; amend at the adjudication's outcome \
             (validation_failed or step_invalid)"
                .to_owned()
        }
        Some(Stage::Validating) => {
            "the gate is running on the current steps; wait for its verdict, then amend at \
             validation_failed or step_invalid"
                .to_owned()
        }
        Some(Stage::Interrupted) => {
            format!("an interrupt waits for the user; answer it first (`sr task show {r}`)")
        }
        Some(Stage::DesignChecking) if gate_failed => {
            "the design check beside the failed gate is still running; wait for it to finish, \
             then amend at validation_failed or gate_and_check_failed"
                .to_owned()
        }
        Some(
            Stage::Ready
            | Stage::AwaitingDecisionConfirm
            | Stage::AwaitingAssembly
            | Stage::AwaitingDesignCheck
            | Stage::DesignChecking
            | Stage::DesignCheckFailed
            | Stage::DesignCheckIncomplete,
        ) => "a passed gate is not reopened".to_owned(),
        Some(Stage::PlanApproval) => match plan {
            Some(p) if p.amends.is_some() => format!(
                "amendment r{} is waiting for the user's decision; decide it first with \
                 `sr plan approve` or `sr plan request-changes`",
                p.revision
            ),
            _ => "a plan revision is waiting for the user's decision; there is no approved \
                  build to protect yet"
                .to_owned(),
        },
        Some(Stage::Planning | Stage::PlanChanges | Stage::AwaitingBuild) => format!(
            "there is no approved build to protect; change the plan with a normal revision \
             (`sr task show {r}` says what comes next)"
        ),
        Some(
            Stage::AwaitingPlanReview
            | Stage::PlanReviewing
            | Stage::PlanReviewFailed
            | Stage::PlanReviewIncomplete,
        ) => "the plan revision is in plan review; there is no approved build to protect yet"
            .to_owned(),
        Some(
            Stage::StuckNoPlan
            | Stage::StuckRoundLimit
            | Stage::StuckNoVerdict
            | Stage::StuckPlanReviewLimit,
        ) => {
            format!("the task is at its limit; the user answers that first (`sr task show {r}`)")
        }
        Some(
            Stage::AwaitingRoundDecision
            | Stage::DecidingRound
            | Stage::RoundDecisionIncomplete
            | Stage::AwaitingReplan,
        ) => format!(
            "the task is at its failed-round limit; the round decision or replan comes first \
             (`sr task show {r}`)"
        ),
        Some(Stage::Writing | Stage::DocApproval | Stage::DocChanges | Stage::StuckNoDoc) => {
            "doc stages have no VALIDATION steps".to_owned()
        }
        Some(
            Stage::Assembling
            | Stage::GateApproval
            | Stage::AwaitingGate
            | Stage::Gating
            | Stage::GateFailed
            | Stage::GateIncomplete
            | Stage::Pushing
            | Stage::Pushed,
        ) => "a stack gate's VALIDATION is generated from the gate text".to_owned(),
        None => format!("it has no pipeline step to take; `sr task show {r}` says why"),
    };
    Some(format!(
        "{r} is at stage {name}; `plan amend-validation` is refused: {why}"
    ))
}

/// The VALIDATION changes of an amendment against the revision it amends.
pub(crate) fn amendment_diff(
    conn: &Connection,
    task_id: i64,
    p: &PlanRow,
) -> Result<Option<(i64, pipeline::ValidationDiff)>> {
    let Some(from) = p.amends else {
        return Ok(None);
    };
    let Some(parent) = plan_row(conn, task_id, Some(from))? else {
        return Ok(None);
    };
    let diff = pipeline::validation_diff(
        &parent.steps,
        &p.steps,
        &pipeline::validation_intro(&parent.body)?,
        &pipeline::validation_intro(&p.body)?,
    );
    Ok(Some((from, diff)))
}

fn indented_step(prefix: &str, n: usize, text: &str) -> String {
    let pad = " ".repeat(prefix.len() + 6);
    let mut lines = text.lines();
    let mut out = format!("{prefix}{n:>3}. {}", lines.next().unwrap_or(""));
    for l in lines {
        out.push_str(&format!("\n{pad}{l}"));
    }
    out
}

/// The VALIDATION diff as text: `-` removed, `+` added or changed, and moved steps.
pub(crate) fn diff_text(d: &pipeline::ValidationDiff, from: i64) -> String {
    let mut out = format!("VALIDATION changes from r{from}:");
    if d.is_empty() {
        out.push_str("\n  (none)");
    }
    for (n, text) in &d.removed {
        out.push_str(&format!("\n{}", indented_step("  - ", *n, text)));
    }
    for (n, text) in &d.added {
        out.push_str(&format!("\n{}", indented_step("  + ", *n, text)));
    }
    for (a, b) in &d.renumbered {
        out.push_str(&format!(
            "\n  r{from} step {a} → this step {b} (unchanged text)"
        ));
    }
    if let Some((old, new)) = &d.intro {
        out.push_str("\n  the text before the first step changed:");
        for l in old.lines() {
            out.push_str(&format!("\n  - {l}"));
        }
        for l in new.lines() {
            out.push_str(&format!("\n  + {l}"));
        }
    }
    out
}

fn diff_json(d: &pipeline::ValidationDiff) -> Value {
    serde_json::json!({
        "removed": d.removed.iter().map(|(n, t)| serde_json::json!({"step": n, "text": t})).collect::<Vec<_>>(),
        "added": d.added.iter().map(|(n, t)| serde_json::json!({"step": n, "text": t})).collect::<Vec<_>>(),
        "renumbered": d.renumbered.iter().map(|(a, b)| serde_json::json!([a, b])).collect::<Vec<_>>(),
        "intro_changed": d.intro.is_some(),
    })
}

pub(crate) fn decision_text(d: Option<&Decision>) -> String {
    match d {
        None => "awaiting the user's approval".to_owned(),
        Some(d) if interrupt::stood_in(&d.actor).is_some() => format!(
            "approved automatically by {}, not by the user (at {})",
            interrupt::stood_in(&d.actor).unwrap_or_default(),
            d.decided_at
        ),
        Some(d) if d.decision == "approved" && d.actor == "sr" && d.note.is_some() => format!(
            "approved (recorded by sr at {}): {}",
            d.decided_at,
            d.note.as_deref().unwrap_or("")
        ),
        Some(d) if d.decision == "approved" => {
            format!("approved (recorded by {} at {})", d.actor, d.decided_at)
        }
        Some(d) => format!(
            "changes requested (recorded by {} at {}): {}",
            d.actor,
            d.decided_at,
            d.note.as_deref().unwrap_or("")
        ),
    }
}

fn decision_line(p: &PlanRow) -> String {
    decision_text(p.decision.as_ref())
}

pub fn plan_status(ctx: &mut Ctx, task: Option<&str>) -> Result<()> {
    ctx.ingest();
    let (id, _) = resolve_task(&ctx.conn, task)?;
    require_task(&ctx.conn, id)?;
    let t = load_task(&ctx.conn, id)?;
    require_gated(&t)?;
    match plan_in_force(&ctx.conn, id)? {
        None => outln!("{}: no plan submitted yet", t.task_ref),
        Some(p) => {
            outln!("{} plan r{} sha256 {}", t.task_ref, p.revision, p.sha256);
            if let Some(from) = p.amends {
                outln!(
                    "amends r{from} (VALIDATION only): what to build is unchanged; the steps the \
                     gate runs are the new ones once the user approves"
                );
            }
            outln!("{}", crate::design::escape(&decision_line(&p)));
            let facts = pipeline::load(&ctx.conn, id)?;
            outln!(
                "plan review: {}",
                crate::plan_review::status_line(&ctx.conn, &t, &p, &facts)?
            );
            if let Some(latest) = plan_row(&ctx.conn, id, None)?.filter(|l| l.declined) {
                outln!(
                    "amendment r{} was declined: {}; r{} stays in force",
                    latest.revision,
                    crate::design::escape(
                        latest
                            .decision
                            .as_ref()
                            .and_then(|d| d.note.as_deref())
                            .unwrap_or("")
                    ),
                    p.revision
                );
            }
        }
    }
    if let Some(text) = revise_context(&ctx.conn, id)? {
        outln!("\n{}", crate::design::escape(&text));
    }
    Ok(())
}

pub fn plan_show(
    ctx: &mut Ctx,
    task: Option<&str>,
    rev: Option<i64>,
    summary: bool,
    json: bool,
) -> Result<()> {
    ctx.ingest();
    let (id, _) = resolve_task(&ctx.conn, task)?;
    require_task(&ctx.conn, id)?;
    let t = load_task(&ctx.conn, id)?;
    require_gated(&t)?;
    let p = plan_row(&ctx.conn, id, rev)?.with_context(|| match rev {
        Some(r) => format!("{} has no plan r{r}", t.task_ref),
        None => format!("{} has no plan yet", t.task_ref),
    })?;
    let latest = plan_row(&ctx.conn, id, None)?.map_or(p.revision, |l| l.revision);
    let diff = amendment_diff(&ctx.conn, id, &p)?;
    let facts = pipeline::load(&ctx.conn, id)?;
    let review = crate::plan_review::summary(&ctx.conn, &t, &p, &facts)?;
    if json {
        let mut v = serde_json::to_value(&p)?;
        v["plan_review"] = serde_json::to_value(&review)?;
        v["task"] = Value::from(t.task_ref.clone());
        v["latest_revision"] = Value::from(latest);
        v["validation_diff"] = diff.as_ref().map_or(Value::Null, |(_, d)| diff_json(d));
        v["superseded_decisions"] =
            serde_json::to_value(crate::supersede::plan_review_rows(&ctx.conn, id, p.id)?)?;
        v["decisions"] = serde_json::to_value(crate::decisions::view(&ctx.conn, id)?)?;
        if !summary {
            v["body"] = Value::from(p.body.clone());
        }
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    outln!("{} plan r{} (latest r{latest})", t.task_ref, p.revision);
    outln!("sha256    {}", p.sha256);
    outln!("submitted {}", p.submitted_at);
    outln!("decision  {}", crate::design::escape(&decision_line(&p)));
    outln!("plan review {}", review.text);
    for (d, old) in crate::supersede::plan_review_rows_with_old(&ctx.conn, id, p.id)? {
        outln!("  decision {} superseded", crate::design::escape(&d.id));
        let old = old
            .as_deref()
            .map_or(crate::supersede::Old::Missing, crate::supersede::Old::Found);
        for l in crate::supersede::row_lines(&d, old) {
            outln!("      {l}");
        }
    }
    if summary && !review.findings.is_empty() {
        outln!("  remaining findings (not re-checked by later rounds):");
        for f in &review.findings {
            outln!(
                "  round {} r{} [{}] {} {} - {}",
                f.round,
                f.rev,
                f.severity,
                f.area,
                crate::design::escape_block(&f.location, "      "),
                crate::design::escape_block(&f.summary, "      ")
            );
        }
    }
    if let Some((from, d)) = &diff {
        outln!("amends r{from} (VALIDATION only)");
        if p.declined {
            outln!("declined; r{from} stays in force");
        }
        outln!("\n{}", crate::design::escape(&diff_text(d, *from)));
    }
    outln!("\nVALIDATION steps ({}):", p.steps.len());
    for (i, s) in p.steps.iter().enumerate() {
        let s = crate::design::escape(s);
        let mut lines = s.lines();
        outln!("{:>3}. {}", i + 1, lines.next().unwrap_or(""));
        for l in lines {
            outln!("     {l}");
        }
    }
    if let Some(d) = crate::decisions::view(&ctx.conn, id)? {
        crate::decisions::print_view(&d);
    }
    if !summary {
        outln!(
            "\n----- plan r{} -----\n{}",
            p.revision,
            crate::design::escape(p.body.trim_end())
        );
    }
    Ok(())
}

/// How `sr plan approve` starts the builder when a planner wrote the plan.
#[derive(Default)]
pub struct Handoff {
    pub agent: Option<String>,
    pub overrides: Overrides,
}

impl Handoff {
    fn is_empty(&self) -> bool {
        self.agent.is_none() && self.overrides.is_empty()
    }
}

/// Whether `attempt` is a plan-only planner.
fn is_planner(conn: &Connection, attempt: Option<i64>) -> Result<bool> {
    let Some(aid) = attempt else {
        return Ok(false);
    };
    let role: Option<String> = conn.query_row(
        "SELECT config_role FROM attempt WHERE id = ?1",
        params![aid],
        |r| r.get(0),
    )?;
    Ok(role.as_deref() == Some("planner"))
}

#[allow(clippy::too_many_arguments)]
pub fn plan_decide(
    ctx: &mut Ctx,
    task: &str,
    rev: i64,
    sha: &str,
    approve: bool,
    note: Option<&str>,
    confirm: Option<&str>,
    handoff: Handoff,
    skip_review: bool,
) -> Result<()> {
    ctx.ingest();
    let action = if approve {
        "plan approve"
    } else {
        "plan request-changes"
    };
    if let Some(why) = worker_context(&ctx.conn)? {
        bail!(
            "refusing `{action}`: {why}. Plan decisions are the user's, recorded by the \
             Director from its own workspace; a worker never decides its own plan"
        );
    }
    let id = store::parse_task_id(task)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action,
            confirm,
            implicit: false,
            owner: Owner::Guard,
        },
    )?;
    let t = load_task(&ctx.conn, id)?;
    require_gated(&t)?;
    require_open(&ctx.conn, &t)?;
    if t.kind == "stack" && !handoff.is_empty() {
        bail!(
            "--agent, --model and --effort set up a builder; {} is a stack task, whose gate plan \
             is followed by no builder",
            t.task_ref
        );
    }
    let p = plan_row(&ctx.conn, id, None)?
        .with_context(|| format!("{} has no plan to decide", t.task_ref))?;
    if rev != p.revision {
        bail!(
            "{} plan r{rev} is not the latest revision (r{}); show the user r{} first",
            t.task_ref,
            p.revision,
            p.revision
        );
    }
    let sha = sha.trim().to_ascii_lowercase();
    if sha.len() < SHA_PREFIX_MIN || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("--sha needs at least {SHA_PREFIX_MIN} hex characters of the plan's sha256");
    }
    if !p.sha256.starts_with(&sha) {
        bail!(
            "--sha {sha} does not match {} plan r{rev} (sha256 {}); the user has not seen this text",
            t.task_ref,
            p.sha256
        );
    }
    if let Some(d) = &p.decision {
        bail!(
            "{} plan r{rev} is already decided: {}",
            t.task_ref,
            d.decision
        );
    }
    let note = note.map(str::trim).filter(|n| !n.is_empty());
    let item_kind = if t.kind == "stack" {
        crate::needs::Kind::Gate
    } else {
        crate::needs::Kind::Plan
    };
    let item_pin = format!("r{rev} {}", &p.sha256[..SHA_PREFIX_MIN]);
    crate::needs::guard(&ctx.conn, id, item_kind, 0, &item_pin, approve)?;
    if !approve && note.is_none() {
        bail!("say which changes the user wants");
    }
    let review_facts = pipeline::load(&ctx.conn, id)?;
    if approve
        && let Some(why) =
            crate::plan_review::approval_refusal(&ctx.conn, &t, &p, &review_facts, skip_review)?
    {
        bail!("{why}");
    }
    let planner = is_planner(&ctx.conn, p.attempt_id)?;
    let amendment = p.amends.is_some();
    if approve && amendment && !handoff.is_empty() {
        bail!(
            "--agent, --model and --effort set up a builder; {} plan r{rev} only amends \
             VALIDATION, and approving it starts no worker",
            t.task_ref
        );
    }
    if approve && !planner && !handoff.is_empty() {
        bail!(
            "--agent, --model and --effort set up the builder that approve starts after a \
             planner; {} plan r{rev} was written by a builder, which builds it itself",
            t.task_ref
        );
    }
    handoff.overrides.validate()?;
    let open_interrupts = interrupt::open_of(&ctx.conn, id)?;
    let (from_review, from_workers): (Vec<_>, Vec<_>) = open_interrupts
        .into_iter()
        .partition(|i| i.plan_id.is_some());
    if approve && !from_workers.is_empty() {
        bail!(
            "{} has interrupts the user has not answered ({}); answer each with `sr interrupt \
             answer I-n` first",
            t.task_ref,
            interrupt::names(&from_workers)
        );
    }
    // The findings of a review that also raised an interrupt go back with the changes.
    let findings = if !approve && !from_review.is_empty() {
        crate::plan_review::failed_findings(&ctx.conn, &t, &p)?
    } else {
        None
    };
    if approve && planner {
        crate::bind::guard_task(ctx, &t)?;
    }
    let open_question = open_plan_question(&ctx.conn, &p)?;
    if let Some((_, msg)) = &open_question {
        crate::bind::checked_reply_run(ctx, &t, p.attempt_id, msg)?;
    }
    let short = &p.sha256[..SHA_PREFIX_MIN];
    let (kind, decision) = if approve {
        ("plan_approved", "approved")
    } else {
        ("plan_changes_requested", "changes_requested")
    };
    let tx = ctx.conn.transaction()?;
    record_cross(&tx, id, "coordinator", cross)?;
    crate::decisions::record_chat(
        &tx,
        id,
        if approve {
            "plan approve"
        } else {
            "plan request-changes"
        },
    );
    if approve && skip_review {
        crate::plan_review::record_skip(&tx, &t, &p, &review_facts)?;
    }
    let skipped = if approve && skip_review {
        " (plan review skipped by the Director)"
    } else {
        ""
    };
    let body = match note {
        Some(n) => format!("r{rev} sha256 {short}{skipped}: {n}"),
        None => format!("r{rev} sha256 {short}{skipped}"),
    };
    let ev = store::add_event(&tx, id, None, kind, "coordinator", Some(&body), None)?;
    tx.execute(
        "INSERT INTO plan_decision(plan_id, decision, note, actor, event_id)
         VALUES (?1, ?2, ?3, 'coordinator', ?4)",
        params![p.id, decision, note, ev],
    )?;
    crate::needs::settle(
        &tx,
        id,
        item_kind,
        0,
        &item_pin,
        if approve { "approve" } else { "changes" },
        None,
    )?;
    let open: Vec<i64> = tx
        .prepare(
            "SELECT id FROM wait WHERE task_id = ?1 AND kind = 'plan_approval' AND closed_at IS NULL",
        )?
        .query_map(params![id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for w in open {
        store::close_wait(&tx, w, &format!("r{rev} {decision}"), "coordinator")?;
    }
    for i in &from_review {
        let answer = match note {
            Some(n) => format!("plan r{rev} {}: {n}", decision.replace('_', " ")),
            None => format!("plan r{rev} {}", decision.replace('_', " ")),
        };
        interrupt::record_answer(&tx, i, &answer, "coordinator")?;
    }
    if !approve && let Some((at, counted)) = rounds::changes_answer(&review_facts) {
        rounds::record_allowed(
            &tx,
            id,
            at,
            Allowed::Replan,
            &Decider::User,
            Some((pipeline::Scope::PlanReview, counted)),
        )?;
    }
    let kept = if approve && amendment {
        Some(amendment_review_kept(&tx, &t)?)
    } else {
        None
    };
    tx.commit()?;
    outln!("{} plan r{rev} {}", t.task_ref, decision.replace('_', " "));
    if skip_review {
        outln!("plan review skipped for r{rev}; it is recorded as plan_review_skipped");
    }
    if review_facts
        .attempts
        .iter()
        .any(|a| a.role == Role::PlanReviewer && a.facts.is_running())
    {
        outln!("a plan reviewer is still running; its verdict will be void");
    }
    if amendment {
        return amendment_decided(ctx, &t, &p, kept);
    }

    let risks = if approve && !planner {
        approval_risks(&ctx.conn, &t, &pipeline::load(&ctx.conn, id)?)?
    } else {
        None
    };
    let text = if approve && planner {
        format!(
            "Plan revision {rev} (sha256 {short}) approved by the user. Your planning task is \
             complete: change nothing, send worker_done with --outcome succeeded now. sr starts \
             a separate builder for the build."
        )
    } else if approve {
        format!(
            "Plan revision {rev} (sha256 {short}) approved by the user. Run \"sr plan status\" \
             to confirm, then build it.{}",
            risks
                .as_deref()
                .map_or_else(String::new, |r| format!("\n\n{r}"))
        )
    } else {
        format!(
            "Plan revision {rev} (sha256 {short}): the user requested changes. Revise the plan \
             and resubmit it with \"sr plan submit\", then ask again, naming the new revision and its \
             sha256. Requested changes: {}",
            note.unwrap_or("")
        )
    };
    let text = match findings {
        Some(f) => format!("{text}\n\n{f}"),
        None => text,
    };
    // A replan still owed goes with the changes, or the author would patch the old plan.
    let replan = match rounds::replan_block(&ctx.conn, id, &review_facts)? {
        Some((rev, sha, block)) if !approve => Some(spec::render_replan(&spec::ReplanInfo {
            rev,
            sha: &sha,
            block: &block,
        })?),
        _ => None,
    };
    let text = match &replan {
        Some(r) => format!("{text}\n\n{r}"),
        None => text,
    };
    let mut relayed = true;
    // An author told now would build before the decision; `advance` relays it afterwards.
    let held = approve
        && !planner
        && t.kind != "stack"
        && pipeline::derive_stage(&pipeline::load(&ctx.conn, id)?) == Some(Stage::DecidingRound);
    if held {
        let why = format!("r{rev}: held until the round decision");
        store::add_event(
            &ctx.conn,
            id,
            None,
            "plan_relay_failed",
            "sr",
            Some(&why),
            None,
        )?;
        outln!(
            "the build waits for the round decision; `sr task advance {}` relays the approval after it",
            t.task_ref
        );
    }
    let sent = if t.kind == "stack" || held {
        Ok(Delivery::NotRunning)
    } else {
        relay::deliver(
            ctx,
            &t,
            p.attempt_id,
            p.about(),
            &format!(
                "sr: {} plan r{rev} {}",
                t.task_ref,
                decision.replace('_', " ")
            ),
            &text,
        )
    };
    let not_running = !held && matches!(sent, Ok(Delivery::NotRunning));
    if replan.is_some()
        && let Ok(d) = &sent
        && !matches!(d, Delivery::NotRunning)
    {
        rounds::record_sent(&ctx.conn, &t, p.attempt_id, rev, &d.describe())?;
    }
    match sent {
        Ok(Delivery::Answered(qid)) => outln!("relayed to the builder as the answer to Q-{qid}"),
        Ok(Delivery::NotRunning) => {}
        Ok(d) => outln!("{}", d.describe()),
        Err(e) => {
            // A failed change request keeps its text, for `advance` to resend.
            let why = format!("r{rev}: relaying the approval failed: {e:#}");
            let (failed, body) = if approve {
                relayed = !planner;
                ("plan_relay_failed", why.as_str())
            } else {
                ("plan_changes_relay_failed", text.as_str())
            };
            store::add_event(&ctx.conn, id, None, failed, "sr", Some(body), None)?;
            match &open_question {
                Some((qid, _)) if approve && planner => errln!(
                    "sr: warning: the decision is recorded, but relaying it to the planner \
                     failed, so the builder was not started: {e:#}\nRelay it with: sr answer \
                     Q-{qid} {}\nthen start the build with: sr task advance {}",
                    shell_quote(&text),
                    t.task_ref
                ),
                Some(_) if risks.is_some() => errln!(
                    "sr: warning: the decision is recorded, but relaying it to the builder \
                     failed: {e:#}\nRerun `sr task advance {}` to relay it.",
                    t.task_ref
                ),
                Some((qid, _)) => errln!(
                    "sr: warning: the decision is recorded, but relaying it to the builder \
                     failed: {e:#}\nRelay it with: sr answer Q-{qid} {}",
                    shell_quote(&text)
                ),
                None => errln!(
                    "sr: warning: the decision is recorded, but relaying it failed: {e:#}\n\
                     Rerun `sr task advance {}` to relay it.",
                    t.task_ref
                ),
            }
        }
    }
    match not_running {
        false => {}
        true if approve && planner => {}
        true if t.kind == "stack" && approve => {
            outln!("`sr task advance {}` starts the gate", t.task_ref)
        }
        true if t.kind == "stack" => {
            let name = stack::of_carrier(&ctx.conn, id)?.map_or_else(|| "?".to_owned(), |s| s.name);
            outln!(
                "change the gate (`sr repo set --gate` or `sr stack assemble {name} --gate-file \
                 PATH`) and rerun `sr stack assemble {name}`, which writes the next revision"
            )
        }
        true if approve => outln!(
            "No builder is waiting on this plan; `sr task advance {}` starts the build.",
            t.task_ref
        ),
        true => outln!(
            "No builder is waiting on this plan; `sr task start {}` restarts the builder to revise it.",
            t.task_ref
        ),
    }
    if approve && planner && relayed {
        let facts = pipeline::load(&ctx.conn, id)?;
        if let Some(stage @ (Stage::StuckRoundLimit | Stage::DecidingRound)) =
            pipeline::derive_stage(&facts)
        {
            outln!(
                "the build waits: {}",
                next_action(&ctx.conn, &t, &facts, stage)?
            );
            return Ok(());
        }
        let agent = handoff.agent.as_deref().unwrap_or("claude");
        start_builder(ctx, &t, &facts, agent, None, &handoff.overrides)
            .map(drop)
            .with_context(|| {
                format!(
                    "plan r{rev} is approved, but the builder did not start; start it with \
                 `sr task advance {}`",
                    t.task_ref
                )
            })?;
    }
    Ok(())
}

/// What approving an amendment did to a passed review.
pub(crate) enum ReviewKept {
    /// No passed review is waiting on the gate; the stage is where it was.
    NoPassedReview,
    /// The reviewed commit is still HEAD: the review stands.
    Stands(String),
    /// HEAD moved off the reviewed commit; `head_moved` was recorded.
    HeadMoved(String),
    /// HEAD could not be read; `start_validator` checks it before the gate.
    Unchecked(String),
}

/// After approving an amendment: a passed review stands only while HEAD is its commit.
pub(crate) fn amendment_review_kept(conn: &Connection, t: &TaskRow) -> Result<ReviewKept> {
    let facts = pipeline::load(conn, t.id)?;
    let Some(plan) = facts.approved_plan() else {
        return Ok(ReviewKept::NoPassedReview);
    };
    let Some(last) = facts.build_attempts(plan).last().copied() else {
        return Ok(ReviewKept::NoPassedReview);
    };
    if last.role != Role::Reviewer || !last.verdict.as_ref().is_some_and(|v| v.pass) {
        return Ok(ReviewKept::NoPassedReview);
    }
    let reviewed: String = conn.query_row(
        "SELECT head_sha FROM verdict WHERE attempt_id = ?1",
        params![last.id],
        |r| r.get(0),
    )?;
    let now = match t.worktree().and_then(head) {
        Ok(h) => h,
        Err(e) => return Ok(ReviewKept::Unchecked(format!("{e:#}"))),
    };
    if now == reviewed {
        return Ok(ReviewKept::Stands(reviewed));
    }
    let msg = format!(
        "HEAD moved from the reviewed {reviewed} to {now}; the amended plan goes back to review"
    );
    store::add_event(conn, t.id, None, "head_moved", "sr", Some(&msg), None)?;
    Ok(ReviewKept::HeadMoved(msg))
}

/// The output after an amendment is decided. Nothing starts, and nothing is relayed.
fn amendment_decided(
    ctx: &mut Ctx,
    t: &TaskRow,
    p: &PlanRow,
    kept: Option<ReviewKept>,
) -> Result<()> {
    let parent = p.amends.unwrap_or_default();
    let facts = pipeline::load(&ctx.conn, t.id)?;
    match kept {
        None => outln!(
            "declined; r{parent} stays in force and nothing starts. The task is back where it was."
        ),
        Some(ReviewKept::NoPassedReview) => outln!(
            "the amended steps are in force; the build and reviews are untouched, and no worker started"
        ),
        Some(ReviewKept::Stands(h)) => outln!(
            "the review of {} stands (HEAD is still that commit); the amended steps are in force \
             and no worker started",
            short(&h)
        ),
        Some(ReviewKept::HeadMoved(msg)) => outln!("{msg}"),
        Some(ReviewKept::Unchecked(why)) => errln!(
            "sr: warning: the approval is recorded, but HEAD could not be read ({why}); \
             `sr task advance {}` checks it again before the gate",
            t.task_ref
        ),
    }
    match pipeline::derive_stage(&facts) {
        Some(stage) => {
            outln!("stage {stage}");
            outln!("next: {}", next_action(&ctx.conn, t, &facts, stage)?);
        }
        None => outln!("`sr task show {}` says what comes next", t.task_ref),
    }
    Ok(())
}

/// The builder's open question about `p`, while it still runs.
fn open_plan_question(conn: &Connection, p: &PlanRow) -> Result<Option<(i64, String)>> {
    relay::open_question(conn, p.attempt_id, p.about())
}

/// The open question `attempt` asked after event `after`, while it still runs, with its Orca
/// message id.
pub(crate) fn open_question_after(
    conn: &Connection,
    attempt: Option<i64>,
    after: i64,
) -> Result<Option<(i64, String)>> {
    let Some(aid) = attempt else {
        return Ok(None);
    };
    let running = conn
        .query_row(
            "SELECT outcome, orca_state, liveness FROM attempt WHERE id = ?1",
            params![aid],
            |r| status::AttemptFacts::from_columns(r, 0),
        )?
        .is_running();
    if !running {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            &format!(
                "SELECT q.id, q.orca_message_id FROM question q
                 WHERE q.attempt_id = ?1 AND q.kind = 'question' AND {}
                   AND q.orca_message_id IS NOT NULL
                   AND EXISTS (SELECT 1 FROM task_event e WHERE e.attempt_id = q.attempt_id
                               AND e.kind = 'question' AND e.orca_message_id = q.orca_message_id
                               AND e.id > ?2)
                 ORDER BY q.id DESC LIMIT 1",
                store::OPEN_QUESTION_Q
            ),
            params![aid, after],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

// ---- advance ------------------------------------------------------------------------------

pub struct AdvanceArgs<'a> {
    pub agent: &'a str,
    pub allow_another_round: bool,
    /// The user chose a new plan at the round limit (D-36).
    pub replan: bool,
    /// Start the gate although a builder or reviewer flagged a VALIDATION step as suspect.
    pub despite_suspect: bool,
    /// The Director's own reason for the round or replan.
    pub director: Option<&'a str>,
    pub confirm: Option<&'a str>,
    pub overrides: Overrides,
}

pub fn task_advance(ctx: &mut Ctx, task: &str, args: AdvanceArgs<'_>) -> Result<()> {
    ctx.ingest();
    let id = store::parse_task_id(task)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action: "task advance",
            confirm: args.confirm,
            implicit: false,
            owner: Owner::Guard,
        },
    )?;
    let t = load_task(&ctx.conn, id)?;
    if t.kind != "doc" && t.kind != "check" {
        require_gated(&t)?;
    }
    require_open(&ctx.conn, &t)?;
    args.overrides.validate()?;
    if (args.allow_another_round || args.replan)
        && let Some(why) = worker_context(&ctx.conn)?
    {
        bail!(
            "refusing `task advance {}`: {why}. Only the user allows more rounds, recorded by \
             the Director; a worker never does",
            if args.replan {
                "--replan"
            } else {
                "--allow-another-round"
            }
        );
    }
    if args.replan && t.kind != "build" && t.kind != "debug" {
        bail!(
            "--replan is only for build and debug tasks; {} is a {} task",
            t.task_ref,
            t.kind
        );
    }
    if !(args.allow_another_round || args.replan) && args.director.is_some() {
        bail!("--director says who allowed --allow-another-round or --replan");
    }
    let by = Decider::from_flag(args.director)?;
    crate::bind::guard_task(ctx, &t)?;
    if t.kind == "doc" {
        crate::doc::check_can_advance(&t)?;
        record_cross(&ctx.conn, id, "coordinator", cross)?;
        crate::decisions::record_chat(&ctx.conn, id, "task advance");
        return crate::doc::advance(
            ctx,
            &t,
            args.agent,
            args.allow_another_round.then_some(&by),
            &args.overrides,
        );
    }
    record_cross(&ctx.conn, id, "coordinator", cross)?;
    crate::decisions::record_chat(&ctx.conn, id, "task advance");
    let allowed = if args.replan {
        Some(Allowed::Replan)
    } else {
        args.allow_another_round.then_some(Allowed::Round)
    };
    advance(
        ctx,
        &t,
        args.agent,
        allowed.map(|a| (a, &by)),
        args.despite_suspect,
        &args.overrides,
    )
}

pub(crate) fn advance(
    ctx: &mut Ctx,
    t: &TaskRow,
    agent: &str,
    allowed: Option<(Allowed, &Decider)>,
    despite_suspect: bool,
    ov: &Overrides,
) -> Result<()> {
    if t.kind == "check"
        && let Some(head) = crate::check::void_check(&mut ctx.conn, t.id)?
    {
        outln!(
            "{}: the stack was assembled again, so this check is void and canceled; run \
             `sr design check T-{head}` again",
            t.task_ref
        );
        return Ok(());
    }
    let mut facts = pipeline::load(&ctx.conn, t.id)?;
    let mut stage = pipeline::derive_stage(&facts);
    if let Some((allowed, by)) = allowed {
        let flag = match allowed {
            Allowed::Round => "--allow-another-round",
            Allowed::Replan => "--replan",
        };
        if facts
            .attempts
            .iter()
            .any(|a| a.role == Role::RoundDecider && a.facts.is_running())
        {
            bail!(
                "{flag} is refused while a round decider runs on {}; wait for it to end",
                t.task_ref
            );
        }
        let at = match stage {
            Some(
                s @ (Stage::StuckRoundLimit
                | Stage::StuckPlanReviewLimit
                | Stage::AwaitingRoundDecision
                | Stage::RoundDecisionIncomplete),
            ) => s,
            Some(Stage::StuckNoVerdict) if allowed == Allowed::Round => Stage::StuckNoVerdict,
            _ => bail!(
                "{flag} is only for a task at its round limit; {} is at stage {}",
                t.task_ref,
                stage.map_or("-", Stage::as_str)
            ),
        };
        if allowed == Allowed::Replan && facts.rules != RoundRules::Agent {
            bail!(
                "--replan is not available: {} started before the round decision, so it keeps \
                 the old flow",
                t.task_ref
            );
        }
        let (asked, past) = rounds::limit_state(&facts, at);
        if let Some(why) = rounds::allow_refusal(at, asked, past, by) {
            bail!("{} {flag} is refused: {why}", t.task_ref);
        }
        rounds::record_allowed(
            &ctx.conn,
            t.id,
            at,
            allowed,
            by,
            rounds::answered_by_user(&facts, at),
        )?;
        facts = pipeline::load(&ctx.conn, t.id)?;
        stage = pipeline::derive_stage(&facts);
    }
    let Some(stage) = stage else {
        bail!(
            "{} has no pipeline step to take ({}); `sr task start {}` starts or retries its builder",
            t.task_ref,
            status::task_status(&ctx.conn, t.id)?,
            t.task_ref
        );
    };
    if stage == Stage::Interrupted {
        bail!("{}", interrupt_next(&ctx.conn, t)?);
    }
    let st = status::task_status(&ctx.conn, t.id)?;
    if st == Status::Waiting
        && !matches!(
            stage,
            Stage::PlanApproval
                | Stage::Assembling
                | Stage::GateApproval
                | Stage::Ready
                | Stage::AwaitingDecisionConfirm
                | Stage::Pushed
        )
    {
        bail!(
            "{} is waiting ({}); answer that first",
            t.task_ref,
            open_wait_kinds(&ctx.conn, t.id)?.join(", ")
        );
    }
    match stage {
        Stage::AwaitingBuild => {
            if facts.relay_pending() && relay_approval(ctx, t)? {
                return Ok(());
            }
            start_builder(ctx, t, &facts, agent, None, ov).map(drop)
        }
        Stage::PlanChanges if relay::owed_changes(&ctx.conn, t.id)?.is_some() => {
            resend_changes(ctx, t)
        }
        Stage::AwaitingPlanReview | Stage::PlanReviewIncomplete => {
            crate::plan_review::start(ctx, t, &facts, agent, ov)
        }
        Stage::PlanReviewFailed => crate::plan_review::send_findings(ctx, t, &facts, agent, ov),
        Stage::AwaitingRoundDecision | Stage::RoundDecisionIncomplete => {
            rounds::start_decider(ctx, t, &facts, agent, ov)
        }
        Stage::AwaitingReplan => rounds::replan(ctx, t, &facts, agent, ov),
        Stage::StuckPlanReviewLimit | Stage::StuckRoundLimit
            if facts.rules == RoundRules::Agent =>
        {
            bail!("{}", rounds::stuck_next(&ctx.conn, t, &facts, stage)?)
        }
        Stage::StuckPlanReviewLimit => bail!(
            "{} is at its plan review limit ({}). Show the user the findings history (`sr task \
             show {}`) and ask: `sr task advance {} --allow-another-round` for another round, \
             `sr plan approve {} --rev <n> --sha <sha> --skip-review` to approve without it, or \
             `sr plan request-changes`",
            t.task_ref,
            stage.label(),
            t.task_ref,
            t.task_ref,
            t.task_ref
        ),
        Stage::AwaitingReview | Stage::ReviewIncomplete => {
            start_reviewer(ctx, t, &facts, agent, ov)
        }
        Stage::AwaitingValidation | Stage::ValidationIncomplete => {
            let flags = open_suspects(&ctx.conn, t.id)?;
            if !flags.is_empty() {
                if !despite_suspect {
                    bail!("{}", suspect_hold(t, &flags));
                }
                store::add_event(
                    &ctx.conn,
                    t.id,
                    None,
                    "suspect_overridden",
                    "coordinator",
                    Some(&format!(
                        "the gate starts on the current steps despite suspect step(s) {}",
                        flag_list(&flags)
                    )),
                    None,
                )?;
            }
            start_validator(ctx, t, &facts, agent, ov)?;
            // The design check judges the same commit while the gate runs (D-57).
            if facts.needs_parallel_check()
                && let Err(e) = crate::check::start_checker(ctx, t, agent, ov)
            {
                errln!(
                    "sr: the design checker did not start beside the gate: {e:#}; `sr task \
                     advance {}` starts it once the gate passes",
                    t.task_ref
                );
            }
            Ok(())
        }
        Stage::AwaitingAdjudication | Stage::AdjudicationIncomplete => {
            crate::adjudicate::start(ctx, t, &facts, agent, ov)
        }
        Stage::Assembling
        | Stage::GateApproval
        | Stage::AwaitingGate
        | Stage::Gating
        | Stage::GateFailed
        | Stage::GateIncomplete
        | Stage::Pushing
        | Stage::Pushed => crate::gate::advance(ctx, t, &facts, stage, agent, despite_suspect, ov),
        Stage::Adjudicating if t.kind == "stack" => {
            crate::gate::advance(ctx, t, &facts, stage, agent, despite_suspect, ov)
        }
        Stage::ReviewFailed if facts.kept_failure_owed().is_some() => {
            start_builder(ctx, t, &facts, agent, Some(&FollowUp::KeptDecision), ov).map(drop)
        }
        Stage::ReviewFailed => {
            start_builder(ctx, t, &facts, agent, Some(&FollowUp::Review), ov).map(drop)
        }
        Stage::ValidationFailed => {
            start_builder(ctx, t, &facts, agent, Some(&FollowUp::Validation), ov).map(drop)
        }
        Stage::GateAndCheckFailed => {
            start_builder(ctx, t, &facts, agent, Some(&FollowUp::GateAndCheck), ov).map(drop)
        }
        Stage::AwaitingDesignCheck | Stage::DesignCheckIncomplete => {
            if let Some(moved) = check_ready_head(&ctx.conn, t.id)? {
                outln!(
                    "{}: {moved}; run `sr task advance {}` again to review it",
                    t.task_ref,
                    t.task_ref
                );
                return Ok(());
            }
            if t.kind == "check" {
                // Also the retry after a worktree that could not be set up.
                crate::check::ensure_check_worktree(ctx, t.id)?;
                return crate::check::start_checker(ctx, &load_task(&ctx.conn, t.id)?, agent, ov);
            }
            crate::check::start_checker(ctx, t, agent, ov)
        }
        Stage::DesignCheckFailed => {
            start_builder(ctx, t, &facts, agent, Some(&FollowUp::DesignCheck), ov).map(drop)
        }
        Stage::AwaitingDecisionConfirm => {
            if let Some(moved) = check_ready_head(&ctx.conn, t.id)? {
                outln!(
                    "{}: {moved}; run `sr task advance {}` again to review it",
                    t.task_ref,
                    t.task_ref
                );
                return Ok(());
            }
            outln!(
                "{} is held: review and validation passed, but a review rated a decision \
                 superseded and the Director has not confirmed it. Nothing starts.",
                t.task_ref
            );
            for u in crate::supersede::unconfirmed_of(&ctx.conn, t.id, &facts)? {
                for l in u.lines() {
                    outln!("{l}");
                }
            }
            outln!("{}", hold_next(t, &facts)?);
            Ok(())
        }
        Stage::Ready if t.kind == "stack" => crate::gate::advance_ready(ctx, t),
        Stage::Ready => {
            match check_ready_head(&ctx.conn, t.id)? {
                Some(moved) => outln!(
                    "{}: {moved}; run `sr task advance {}` again to review it",
                    t.task_ref,
                    t.task_ref
                ),
                None => {
                    outln!(
                        "{} is ready: review and validation passed at its current HEAD. Now {}.",
                        t.task_ref,
                        crate::automerge::publish_text(&ctx.conn, t.id)?
                    );
                    for l in crate::adjudicate::ready_lines(&ctx.conn, t.id) {
                        outln!("{}", crate::design::escape(&l));
                    }
                    for l in crate::check::report_lines(&ctx.conn, t.id)? {
                        outln!("{l}");
                    }
                }
            }
            Ok(())
        }
        Stage::AwaitingAssembly => {
            match check_ready_head(&ctx.conn, t.id)? {
                Some(moved) => outln!(
                    "{}: {moved}; run `sr task advance {}` again to review it",
                    t.task_ref,
                    t.task_ref
                ),
                None => {
                    let m = crate::stack::open_membership(&ctx.conn, t.id)?
                        .context("the task is at awaiting_assembly but is in no open stack")?;
                    outln!(
                        "{} is awaiting assembly in stack {} ({}): review and validation passed. \
                         Do not ask about push; it is pushed with the stack. See sr stack show {}",
                        t.task_ref,
                        m.stack.name,
                        m.place(),
                        m.stack.name
                    );
                    if m.stack.is_design() {
                        outln!(
                            "`sr task advance T-{}` joins it to the stack's assembly",
                            m.stack.carrier
                        );
                    }
                    for l in crate::adjudicate::ready_lines(&ctx.conn, t.id) {
                        outln!("{}", crate::design::escape(&l));
                    }
                    for l in crate::check::report_lines(&ctx.conn, t.id)? {
                        outln!("{l}");
                    }
                }
            }
            Ok(())
        }
        Stage::StuckRoundLimit | Stage::StuckNoVerdict => bail!(
            "{} is at its limit ({}). Show the user the findings history (`sr task show {}`) \
             and ask; if they want another round, rerun with --allow-another-round. {}",
            t.task_ref,
            stage.label(),
            t.task_ref,
            rounds::own_round_text(&t.task_ref)
        ),
        other => bail!(
            "nothing to advance: {} is at stage {other}. {}",
            t.task_ref,
            next_action(&ctx.conn, t, &facts, other)?
        ),
    }
}

/// The rendered `Known risks to test` block for an author that builds its own plan.
fn approval_risks(conn: &Connection, t: &TaskRow, facts: &PipelineFacts) -> Result<Option<String>> {
    plan_review::risks_text(conn, t, facts)?
        .map(|r| spec::risks_block(&r))
        .transpose()
}

/// Tells the plan's author its plan is approved; `true` when it builds it in its own session.
fn relay_approval(ctx: &mut Ctx, t: &TaskRow) -> Result<bool> {
    let plan = approved_plan(&ctx.conn, t.id)?;
    let planner = is_planner(&ctx.conn, plan.attempt_id)?;
    let who = match &plan.auto_by {
        Some(by) => format!("approved automatically by {by}, not by the user"),
        None => "approved by the user".to_owned(),
    };
    let head = format!(
        "Plan revision {} (sha256 {}) {who}.",
        plan.revision,
        &plan.sha256[..SHA_PREFIX_MIN]
    );
    let text = if planner {
        format!(
            "{head} Your planning task is complete: change nothing, send worker_done with \
             --outcome succeeded now. sr starts a separate builder for the build."
        )
    } else {
        let facts = pipeline::load(&ctx.conn, t.id)?;
        let risks = approval_risks(&ctx.conn, t, &facts)?;
        format!(
            "{head} Run \"sr plan status\" to confirm, then build it.{}",
            risks.map_or_else(String::new, |r| format!("\n\n{r}"))
        )
    };
    let sent = relay::deliver(
        ctx,
        t,
        plan.attempt_id,
        plan.about(),
        &format!("sr: {} plan r{} approved", t.task_ref, plan.revision),
        &text,
    )
    .with_context(|| {
        format!(
            "the approval could not be relayed and nothing is recorded as sent; rerun `sr task \
             advance {}`",
            t.task_ref
        )
    })?;
    if matches!(sent, Delivery::NotRunning) {
        return Ok(false);
    }
    store::add_event(
        &ctx.conn,
        t.id,
        plan.attempt_id,
        "plan_approval_relayed",
        "sr",
        Some(&format!("r{}: {}", plan.revision, sent.describe())),
        None,
    )?;
    outln!(
        "{} plan r{} approval {}",
        t.task_ref,
        plan.revision,
        sent.describe()
    );
    Ok(!planner)
}

/// Sends the author the changes the user asked for, after their relay failed.
fn resend_changes(ctx: &mut Ctx, t: &TaskRow) -> Result<()> {
    let owed =
        relay::owed_changes(&ctx.conn, t.id)?.context("no requested changes wait to be sent")?;
    let sent = relay::deliver(
        ctx,
        t,
        owed.attempt,
        About::Plan {
            rev: owed.rev,
            sha: &owed.sha,
            after: owed.after,
        },
        &format!("sr: {} plan r{} changes requested", t.task_ref, owed.rev),
        &owed.text,
    )
    .with_context(|| {
        format!(
            "the changes could not be relayed and nothing is recorded as sent; rerun `sr task \
             advance {}`",
            t.task_ref
        )
    })?;
    if matches!(sent, Delivery::NotRunning) {
        bail!(
            "the author has ended; `sr task start {}` restarts the builder to revise the plan",
            t.task_ref
        );
    }
    store::add_event(
        &ctx.conn,
        t.id,
        owed.attempt,
        "plan_changes_relayed",
        "sr",
        Some(&format!("r{}: {}", owed.rev, sent.describe())),
        None,
    )?;
    if owed.text.contains("<<<SR-REPLAN-") {
        rounds::record_sent(&ctx.conn, t, owed.attempt, owed.rev, &sent.describe())?;
    }
    outln!(
        "{} plan r{} changes {}",
        t.task_ref,
        owed.rev,
        sent.describe()
    );
    Ok(())
}

/// What the user must do about the task's open interrupts, naming each rule and why.
pub(crate) fn interrupt_next(conn: &Connection, t: &TaskRow) -> Result<String> {
    let r = &t.task_ref;
    let open = interrupt::open_of(conn, t.id)?;
    let mut out = format!("{r} waits for the user on an interrupt:");
    for i in &open {
        out.push_str(&format!(
            "\n  I-{} {}: {}",
            i.id,
            i.rule,
            crate::design::escape(&i.why)
        ));
    }
    if open.iter().any(|i| i.plan_id.is_some()) {
        out.push_str(&format!(
            "\nShow the user `sr plan show {r}`, then `sr plan approve` (with --skip-review if \
             the review failed) or `sr plan request-changes` answers the plan review's interrupts."
        ));
    }
    if open.iter().any(|i| i.plan_id.is_none()) {
        out.push_str("\nAsk the user, then `sr interrupt answer I-n \"<answer>\"`.");
    }
    Ok(out)
}

fn open_wait_kinds(conn: &Connection, id: i64) -> Result<Vec<String>> {
    Ok(conn
        .prepare("SELECT kind FROM wait WHERE task_id = ?1 AND closed_at IS NULL ORDER BY id")?
        .query_map(params![id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn spec_path(ctx: &Ctx, t: &TaskRow, spec: &str) -> Result<PathBuf> {
    app::write_spec(&ctx.data_dir(), &t.task_ref, spec)
}

pub(crate) fn rounds(facts: &PipelineFacts, role: Role) -> usize {
    facts.verdicts_in_force(role).len()
}

/// What a builder fix round answers.
pub(crate) enum FollowUp<'a> {
    /// The latest failed review.
    Review,
    /// The latest failed validation.
    Validation,
    /// The "done" items the latest design check found unmet.
    DesignCheck,
    /// The decisions the Director kept after a review rated them superseded (D-55).
    KeptDecision,
    /// The latest failed validation and the unmet design items beside it (D-57).
    GateAndCheck,
    /// A coordinator's note from `sr stack send-back`, and any gate or assembly report with it.
    SendBack {
        stack: &'a str,
        position: Option<i64>,
        note: &'a str,
        report: Option<&'a str>,
        /// The short commit of a merge left open in the worktree.
        merging: Option<&'a str>,
    },
}

/// `findings` followed by the round decider's advice, when there is any.
pub(crate) fn with_advice(findings: String, advice: Option<String>) -> String {
    match advice {
        Some(a) => format!("{}\n\n{a}", findings.trim_end()),
        None => findings,
    }
}

/// A started builder attempt.
pub(crate) struct BuilderStart {
    pub attempt_id: i64,
    pub dispatch_id: String,
    pub how: String,
}

/// Starts the builder on the approved plan, or a fix round for `follow_up`. Review and validation
/// rounds record `findings_sent`; a send-back is recorded by its caller.
pub(crate) fn start_builder(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &PipelineFacts,
    agent: &str,
    follow_up: Option<&FollowUp<'_>>,
    ov: &Overrides,
) -> Result<BuilderStart> {
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    let plan = approved_plan(&ctx.conn, t.id)?;
    let cfg = config::load()?;
    let setting = ov.apply(cfg.role(ConfigRole::Builder))?;
    let rules = lean::rules(&cfg.lean)?;
    let info = t.info(&worktree, rules.as_deref());
    let spec_text = match follow_up {
        None => {
            let risks = plan_review::risks_text(&ctx.conn, t, facts)?;
            spec::render_builder_build(&info, &plan.info(), risks.as_deref())?
        }
        Some(FollowUp::SendBack {
            stack,
            position,
            note,
            report,
            merging,
        }) => spec::render_builder_followup(
            &info,
            &plan.info(),
            &spec::FollowUpSource::SendBack {
                stack,
                position: *position,
                report: *report,
                merging: *merging,
            },
            note,
        )?,
        Some(FollowUp::DesignCheck) => {
            let check = crate::check::latest(&ctx.conn, t.id, "task")?
                .context("no design check to send")?;
            let failure = facts
                .counted_checks()
                .into_iter()
                .find(|c| c.check_event == check.event_id)
                .map_or(check.event_id, |c| c.id);
            let text = with_advice(
                check.unmet_text(&ctx.conn)?,
                rounds::retry_advice(&ctx.conn, facts, pipeline::Scope::Build, failure)?,
            );
            spec::render_builder_followup(
                &info,
                &plan.info(),
                &spec::FollowUpSource::DesignCheck,
                &text,
            )?
        }
        Some(FollowUp::GateAndCheck) => {
            let gate = facts
                .attempts
                .iter()
                .rev()
                .find(|a| a.role == Role::Validator && a.verdict.is_some())
                .context("no gate verdict to send")?;
            let event = gate.verdict.as_ref().map_or(0, |v| v.event_id);
            let check = facts
                .check_beside(event)
                .context("no unmet design check beside the gate")?;
            let check = crate::check::by_event(&ctx.conn, check)?
                .context("the unmet design check is gone")?;
            let text = format!(
                "{}\n\n{}",
                findings_text(&ctx.conn, gate.id, false)?.trim_end(),
                check.unmet_text(&ctx.conn)?.trim_end()
            );
            let text = with_advice(
                text,
                rounds::retry_advice(&ctx.conn, facts, pipeline::Scope::Build, event)?,
            );
            spec::render_builder_followup(
                &info,
                &plan.info(),
                &spec::FollowUpSource::GateAndCheck,
                &text,
            )?
        }
        Some(FollowUp::KeptDecision) => {
            let event = facts
                .kept_failure_owed()
                .context("no kept decision to send")?;
            let items = crate::supersede::kept_items(&ctx.conn, t.id, facts, event)?;
            let text = items
                .iter()
                .enumerate()
                .map(|(i, k)| format!("{}. {}", i + 1, k.show))
                .collect::<Vec<_>>()
                .join("\n\n");
            let text = with_advice(
                text,
                rounds::retry_advice(&ctx.conn, facts, pipeline::Scope::Build, event)?,
            );
            spec::render_builder_followup(
                &info,
                &plan.info(),
                &spec::FollowUpSource::KeptDecision,
                &text,
            )?
        }
        Some(f) => {
            let validation = matches!(f, FollowUp::Validation);
            let want = if validation {
                Role::Validator
            } else {
                Role::Reviewer
            };
            let last = facts
                .attempts
                .iter()
                .rev()
                .find(|a| a.role == want && a.verdict.is_some())
                .context("no verdict to send")?;
            let text = findings_text(&ctx.conn, last.id, false)?;
            let advice = match &last.verdict {
                Some(v) => {
                    rounds::retry_advice(&ctx.conn, facts, pipeline::Scope::Build, v.event_id)?
                }
                None => None,
            };
            let text = with_advice(text, advice);
            let source = if validation {
                spec::FollowUpSource::Validation
            } else {
                spec::FollowUpSource::Review
            };
            spec::render_builder_followup(&info, &plan.info(), &source, &text)?
        }
    };
    let spec_text = spec::with_interrupts(
        &ctx.conn,
        t.id,
        spec_text,
        spec::Audience::Maker,
        false,
        None,
    )?;
    let path = spec_path(ctx, t, &spec_text)?;
    let title = match follow_up {
        None => format!("{}: build r{}", t.task_ref, plan.revision),
        Some(FollowUp::Review) => format!("{}: fix review findings", t.task_ref),
        Some(FollowUp::Validation) => format!("{}: fix validation failures", t.task_ref),
        Some(FollowUp::DesignCheck) => format!("{}: fix unmet design items", t.task_ref),
        Some(FollowUp::KeptDecision) => format!("{}: fix kept decisions", t.task_ref),
        Some(FollowUp::GateAndCheck) => {
            format!("{}: fix validation and design check", t.task_ref)
        }
        Some(FollowUp::SendBack { .. }) => format!("{}: fix stack send-back", t.task_ref),
    };
    let last: Option<(String, Option<String>, Option<String>)> = ctx
        .conn
        .query_row(
            "SELECT terminal, model, effort FROM attempt
             WHERE task_id = ?1 AND coalesce(role, 'builder') = 'builder'
               AND coalesce(config_role, 'builder') <> 'planner'
               AND coalesce(orca_run_id, ?3) = ?2
               AND terminal IS NOT NULL ORDER BY id DESC LIMIT 1",
            params![t.id, run_id, t.ws_run],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let same = |m: &Option<String>, e: &Option<String>| {
        m.as_deref() == Some(setting.model.as_str())
            && e.as_deref() == Some(setting.effort.as_str())
    };
    // Fix rounds stay in the builder's session; a build reuses it only on the same setting.
    let reuse = last.filter(|(_, m, e)| match (follow_up, m) {
        _ if !ov.is_empty() => same(m, e),
        (Some(_), _) | (None, None) => true,
        (None, Some(_)) => same(m, e),
    });
    let terminal = reuse.as_ref().map(|(h, _, _)| h.clone());
    let mut d = Dispatch {
        task_id: t.id,
        run_as: match &reuse {
            Some((_, m, e)) => RunAs::inherited(ConfigRole::Builder, m.clone(), e.clone()),
            None => RunAs::setting(&setting),
        },
        worktree: &worktree,
        run_id: &run_id,
        role: Role::Builder,
        spec_path: Some(&path),
        task_title: title,
        retry: None,
        placement: Placement::Agent {
            agent,
            keep_open: true,
        },
        plan_id: Some(plan.id),
        doc_id: None,
        base_sha: None,
        base_pin: None,
        head_sha: None,
        untracked_at_start: None,
        decision_snapshot_id: None,
    };
    let mut how = format!(
        "a fresh builder on {} effort {}",
        setting.model, setting.effort
    );
    let started = match terminal.as_deref() {
        Some(handle) => {
            d.placement = Placement::Terminal(handle);
            match app::dispatch_worker(ctx, &d) {
                Ok(s) => {
                    how = format!("the builder's terminal {handle}");
                    s
                }
                Err(e) => {
                    let note = format!(
                        "reusing the builder's terminal {handle} failed, starting a fresh builder: {e:#}"
                    );
                    errln!("sr: {note}");
                    store::add_event(
                        &ctx.conn,
                        t.id,
                        None,
                        "terminal_reuse_failed",
                        "sr",
                        Some(&note),
                        None,
                    )?;
                    d.placement = Placement::Agent {
                        agent,
                        keep_open: true,
                    };
                    d.run_as = RunAs::setting(&setting);
                    app::dispatch_worker(ctx, &d)?
                }
            }
        }
        None => app::dispatch_worker(ctx, &d)?,
    };
    if let Some(
        f @ (FollowUp::Review
        | FollowUp::Validation
        | FollowUp::DesignCheck
        | FollowUp::KeptDecision
        | FollowUp::GateAndCheck),
    ) = follow_up
    {
        store::add_event(
            &ctx.conn,
            t.id,
            Some(started.attempt_id),
            "findings_sent",
            "sr",
            Some(&format!(
                "{} findings sent to {} via {how}",
                match f {
                    FollowUp::Validation => "validation",
                    FollowUp::DesignCheck => "design check",
                    FollowUp::KeptDecision => "kept decision",
                    FollowUp::GateAndCheck => "validation and design check",
                    _ => "review",
                },
                started.dispatch_id
            )),
            None,
        )?;
    }
    outln!(
        "{} {} ({how}): {}",
        t.task_ref,
        match follow_up {
            None => format!("build of plan r{} started", plan.revision),
            Some(FollowUp::Review) => "review findings sent to the builder".to_owned(),
            Some(FollowUp::Validation) => "validation results sent to the builder".to_owned(),
            Some(FollowUp::DesignCheck) => "unmet design items sent to the builder".to_owned(),
            Some(FollowUp::KeptDecision) => "kept decisions sent to the builder".to_owned(),
            Some(FollowUp::GateAndCheck) =>
                "validation results and unmet design items sent to the builder".to_owned(),
            Some(FollowUp::SendBack { stack, .. }) =>
                format!("sent back to the builder from stack {stack}"),
        },
        started.dispatch_id
    );
    outln!("lean      {}", started.lean);
    outln!("hooks     {}", started.hooks);
    outln!("build     {}", started.build);
    Ok(BuilderStart {
        attempt_id: started.attempt_id,
        dispatch_id: started.dispatch_id,
        how,
    })
}

/// Any review after the first on the approved plan: a reviewer verdict, passed or failed,
/// already exists on it (a failed review, or a validation fix round after a passed one).
fn is_re_review(facts: &PipelineFacts) -> bool {
    !facts.verdicts_in_force(Role::Reviewer).is_empty()
}

/// `ids` as the body of an SQL `IN (...)` list.
pub(crate) fn id_list(ids: &[i64]) -> String {
    ids.iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The last reviewer verdict on any of `chain` (the revision in force and the revisions it
/// amends): `(attempt id, reviewed head)`.
fn last_review(conn: &Connection, task_id: i64, chain: &[i64]) -> Result<Option<(i64, String)>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT attempt_id, head_sha FROM verdict
                 WHERE task_id = ?1 AND role = 'reviewer' AND plan_id IN ({})
                 ORDER BY id DESC LIMIT 1",
                id_list(chain)
            ),
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Whether `sr` merged other tasks' assembled work into the task after `last`: a re-review's
/// diff from `last` would then hold work that is not the task's own.
fn merged_since(conn: &Connection, task: i64, wt: &Path, last: &str) -> Result<bool> {
    for b in crate::stack::recorded_bases(conn, task)? {
        if b.how == crate::stack::BaseHow::Merged && !git::is_ancestor(wt, &b.commit, last)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a re-review must see closed: the last review's blocking findings and the failed steps of
/// any failed validation of the revision in force after it. A review counts across the `chain`
/// of amendments, a validation only on `plan_id`.
pub(crate) fn prior_findings_text(
    conn: &Connection,
    task_id: i64,
    plan_id: i64,
    chain: &[i64],
) -> Result<String> {
    let chain = id_list(chain);
    let mut stmt = conn.prepare(&format!(
        "SELECT attempt_id, result FROM verdict
         WHERE task_id = ?1 AND coalesce(failed_steps, 1) > 0
           AND ((role = 'reviewer' AND plan_id IN ({chain})) OR (role = 'validator' AND plan_id = ?2))
           AND id >= coalesce(
             (SELECT max(id) FROM verdict
              WHERE task_id = ?1 AND plan_id IN ({chain}) AND role = 'reviewer'), 0)
         ORDER BY id"
    ))?;
    let rows = stmt
        .query_map(params![task_id, plan_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = String::new();
    for (attempt, result) in rows {
        if result == "fail" {
            out.push_str(&findings_text(conn, attempt, true)?);
            out.push('\n');
        }
    }
    // A decision the Director kept after the last review is part of what the fix must close.
    let reviewed: i64 = conn.query_row(
        &format!(
            "SELECT coalesce(max(event_id), 0) FROM verdict
             WHERE task_id = ?1 AND plan_id IN ({chain}) AND role = 'reviewer'"
        ),
        params![task_id],
        |r| r.get(0),
    )?;
    let facts = pipeline::load(conn, task_id)?;
    out.push_str(&crate::supersede::kept_text_since(
        conn, task_id, &facts, reviewed,
    )?);
    // An unmet design check after the last review is part of what the fix must close.
    let unmet: bool = conn.query_row(
        &format!(
            "SELECT EXISTS (
                 SELECT 1 FROM design_check c
                 WHERE c.task_id = ?1 AND c.scope = 'task' AND c.result = 'unmet'
                   AND c.id = (SELECT max(id) FROM design_check
                               WHERE task_id = ?1 AND scope = 'task')
                   AND c.event_id > coalesce(
                     (SELECT max(event_id) FROM verdict
                      WHERE task_id = ?1 AND plan_id IN ({chain}) AND role = 'reviewer'), 0))"
        ),
        params![task_id],
        |r| r.get(0),
    )?;
    if unmet && let Some(c) = crate::check::latest(conn, task_id, "task")? {
        out.push_str(&format!(
            "The design check found these unmet:\n{}\n\n",
            c.unmet_text(conn)?
        ));
    }
    // A stack send-back after the last review is part of what the fix must close.
    let mut stmt = conn.prepare(&format!(
        "SELECT s.name, b.note, b.report FROM stack_send_back b JOIN stack s ON s.id = b.stack_id
         WHERE b.task_id = ?1
           AND b.attempt_id > coalesce(
             (SELECT max(attempt_id) FROM verdict
              WHERE task_id = ?1 AND plan_id IN ({chain}) AND role = 'reviewer'), 0)
         ORDER BY b.id"
    ))?;
    let sent = stmt
        .query_map(params![task_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (stack, note, report) in sent {
        out.push_str(&format!("Sent back from stack {stack}.\n"));
        if let Some(r) = report {
            out.push_str(&format!("Report:\n{}\n", r.trim_end()));
        }
        out.push_str(&format!("Note:\n{}\n\n", note.trim_end()));
    }
    if out.is_empty() {
        out.push_str("No blocking findings were recorded.\n");
    }
    Ok(out.trim_end().to_owned())
}

fn start_reviewer(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &PipelineFacts,
    agent: &str,
    ov: &Overrides,
) -> Result<()> {
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    require_clean(&ctx.conn, t, &worktree, "review")?;
    let pin = pin_base(&ctx.conn, t, &worktree, "review")?;
    let loose = loose_snapshot(&ctx.conn, t.id, &worktree)?;
    let plan = approved_plan(&ctx.conn, t.id)?;
    let head = task_head(&ctx.conn, t.id, &worktree)?;
    let chain = facts.chain_ids(
        facts
            .approved_plan()
            .context("the task has no approved plan")?,
    );
    let prior = if is_re_review(facts) {
        last_review(&ctx.conn, t.id, &chain)?
    } else {
        None
    };
    let prior_attempt = prior.as_ref().map(|(attempt, _)| *attempt);
    let last_reviewed = match prior {
        Some((_, last)) => {
            let (ancestor, _) = git::run_status(
                Path::new(&worktree),
                &["merge-base", "--is-ancestor", &last, &head],
            )?;
            if !ancestor {
                outln!(
                    "full review: the last reviewed commit {} is not an ancestor of HEAD",
                    short(&last)
                );
            }
            let merged = ancestor && merged_since(&ctx.conn, t.id, Path::new(&worktree), &last)?;
            if merged {
                outln!(
                    "full review: work merged in since the last reviewed commit {}",
                    short(&last)
                );
            }
            (ancestor && !merged).then_some(last)
        }
        None => None,
    };
    let role = if last_reviewed.is_some() {
        ConfigRole::ReReview
    } else {
        ConfigRole::Reviewer
    };
    let cfg = config::load()?;
    let setting = ov.apply(cfg.role(role))?;
    let rules = lean::rules(&cfg.lean)?;
    let info = t.info(&worktree, rules.as_deref());
    let round = rounds(facts, Role::Reviewer) + 1;
    let full_base = git::run(Path::new(&worktree), &["merge-base", "HEAD", &pin.sha])
        .with_context(|| format!("finding where {} left {}", t.task_ref, pin.refname))?;
    let base = match &last_reviewed {
        Some(last) => last.clone(),
        None => full_base.clone(),
    };
    let previous_review = last_reviewed.as_ref().and(prior_attempt);
    let mut log = crate::decisions::prepare_review_log(ctx, t, previous_review)?;
    // An auto task's first review is already given its design below the constraints.
    if last_reviewed.is_none() && crate::interrupt::is_auto(&ctx.conn, t.id)? {
        log.design = None;
    }
    let spec_text = match &last_reviewed {
        Some(last) => {
            let findings = prior_findings_text(&ctx.conn, t.id, plan.id, &chain)?;
            spec::render_re_reviewer(
                &info,
                &plan.info(),
                round,
                &findings,
                last,
                &full_base,
                &head,
                &pin,
                &log,
            )?
        }
        None => {
            let risks = plan_review::risks_text(&ctx.conn, t, facts)?;
            spec::render_reviewer(
                &info,
                &plan.info(),
                round,
                &base,
                &head,
                &pin,
                &log,
                risks.as_deref(),
            )?
        }
    };
    let audience = if last_reviewed.is_some() {
        spec::Audience::Checker
    } else {
        spec::Audience::Maker
    };
    let spec_text = spec::with_interrupts(&ctx.conn, t.id, spec_text, audience, false, None)?;
    let path = spec_path(ctx, t, &spec_text)?;
    let started = app::dispatch_worker(
        ctx,
        &Dispatch {
            task_id: t.id,
            run_as: RunAs::setting(&setting),
            worktree: &worktree,
            run_id: &run_id,
            role: Role::Reviewer,
            spec_path: Some(&path),
            task_title: format!("{}: review round {round}", t.task_ref),
            retry: None,
            placement: Placement::Agent {
                agent,
                keep_open: false,
            },
            plan_id: Some(plan.id),
            doc_id: None,
            base_sha: Some(&base),
            base_pin: Some(&pin),
            head_sha: Some(&head),
            untracked_at_start: Some(&loose),
            decision_snapshot_id: Some(log.snapshot_id),
        },
    )?;
    outln!(
        "{} review round {round} started at {} ({} on {} effort {}): {}",
        t.task_ref,
        &head[..12.min(head.len())],
        role,
        setting.model,
        setting.effort,
        started.dispatch_id
    );
    outln!("lean      {}", started.lean);
    outln!("hooks     {}", started.hooks);
    outln!("build     {}", started.build);
    Ok(())
}

fn start_validator(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &PipelineFacts,
    agent: &str,
    ov: &Overrides,
) -> Result<()> {
    let cfg = config::load()?;
    let setting = ov.apply(cfg.role(ConfigRole::Validator))?;
    let rules = lean::rules(&cfg.lean)?;
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    require_clean(&ctx.conn, t, &worktree, "validation")?;
    let plan = approved_plan(&ctx.conn, t.id)?;
    let reviewed = facts
        .attempts
        .iter()
        .rev()
        .find(|a| a.role == Role::Reviewer && a.verdict.as_ref().is_some_and(|v| v.pass))
        .context("no passed review to validate")?;
    let reviewed_head: String = ctx.conn.query_row(
        "SELECT head_sha FROM verdict WHERE attempt_id = ?1",
        params![reviewed.id],
        |r| r.get(0),
    )?;
    let head = task_head(&ctx.conn, t.id, &worktree)?;
    if head != reviewed_head {
        store::add_event(
            &ctx.conn,
            t.id,
            None,
            "head_moved",
            "sr",
            Some(&format!(
                "HEAD moved from the reviewed {reviewed_head} to {head} before validation"
            )),
            None,
        )?;
        bail!(
            "{}'s HEAD moved from the reviewed commit {reviewed_head} to {head}; it goes back to \
             review. Run `sr task advance {}` again",
            t.task_ref,
            t.task_ref
        );
    }
    let pin = pin_base(&ctx.conn, t, &worktree, "validation")?;
    let loose = loose_snapshot(&ctx.conn, t.id, &worktree)?;
    let round = rounds(facts, Role::Validator) + 1;
    let spec_text = spec::render_validator(
        &t.info(&worktree, rules.as_deref()),
        &plan.info(),
        &plan.steps,
        &head,
        &pin,
    )?;
    let spec_text = spec::with_interrupts(
        &ctx.conn,
        t.id,
        spec_text,
        spec::Audience::Checker,
        false,
        None,
    )?;
    let path = spec_path(ctx, t, &spec_text)?;
    let started = app::dispatch_worker(
        ctx,
        &Dispatch {
            task_id: t.id,
            run_as: RunAs::setting(&setting),
            worktree: &worktree,
            run_id: &run_id,
            role: Role::Validator,
            spec_path: Some(&path),
            task_title: format!("{}: validation gate {round}", t.task_ref),
            retry: None,
            placement: Placement::Agent {
                agent,
                keep_open: false,
            },
            plan_id: Some(plan.id),
            doc_id: None,
            base_sha: None,
            base_pin: Some(&pin),
            head_sha: Some(&head),
            untracked_at_start: Some(&loose),
            decision_snapshot_id: None,
        },
    )?;
    outln!(
        "{} validation gate started at {} ({} steps): {}",
        t.task_ref,
        &head[..12.min(head.len())],
        plan.steps.len(),
        started.dispatch_id
    );
    outln!("lean      {}", started.lean);
    outln!("hooks     {}", started.hooks);
    outln!("build     {}", started.build);
    Ok(())
}

/// The verdict of `attempt_id` as text for the builder, or with `prior` for a re-reviewer. A
/// validation lists failed steps, and for the builder also passed and `step_invalid` ones.
pub(crate) fn findings_text(conn: &Connection, attempt_id: i64, prior: bool) -> Result<String> {
    let (role, body, head, plan_id): (String, String, String, i64) = conn.query_row(
        "SELECT role, body, head_sha, plan_id FROM verdict WHERE attempt_id = ?1",
        params![attempt_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let mut out = String::new();
    if role == "reviewer" {
        let r = ReviewReport::from_stored(&body)?;
        out.push_str(&review_findings(&r, &format!("Review of {head}"), prior));
    } else {
        let r: ValidationReport = serde_json::from_str(&body)?;
        let steps: String = conn.query_row(
            "SELECT steps FROM plan WHERE id = ?1",
            params![plan_id],
            |r| r.get(0),
        )?;
        let steps: Vec<String> = serde_json::from_str(&steps)?;
        let ruled = crate::adjudicate::real_set(conn, attempt_id)?;
        match &ruled {
            Some(real) => out.push_str(&format!(
                "Validation gate at {head}: {} of {} step(s) were ruled real failures; the other \
                 {} that did not pass were waived, fixed or accepted, and are not yours to fix",
                real.len(),
                r.steps.len(),
                r.non_pass_steps().len().saturating_sub(real.len())
            )),
            None => {
                out.push_str(&format!(
                    "Validation gate at {head}: {} of {} step(s) failed",
                    r.failed(),
                    r.steps.len()
                ));
                if r.invalid() > 0 {
                    out.push_str(&format!(
                        "; {} more were step_invalid, which the user accepted: not yours to fix",
                        r.invalid()
                    ));
                }
            }
        }
        out.push_str(".\n");
        for s in r.steps.iter().filter(|s| match &ruled {
            Some(real) => real.contains(&s.step),
            None => !prior || matches!(s.result, StepOutcome::Fail | StepOutcome::Refused),
        }) {
            let text = steps.get(s.step - 1).map_or("", String::as_str);
            let invalid = s.result == StepOutcome::StepInvalid && ruled.is_none();
            out.push_str(&format!(
                "\nStep {} ({}): {}\n",
                s.step,
                if invalid {
                    "step_invalid, accepted by the user: not yours to fix".to_owned()
                } else {
                    ser(&s.result)
                },
                text.lines().next().unwrap_or("")
            ));
            if !invalid && !s.evidence.trim().is_empty() {
                for l in s.evidence.trim().lines() {
                    out.push_str(&format!("   {l}\n"));
                }
            }
        }
    }
    Ok(out)
}

/// A failed review's blocker and should_fix findings as text for a worker; the rest are counted
/// unless `prior` (a re-reviewer's list of what to check).
pub(crate) fn review_findings(r: &ReviewReport, what: &str, prior: bool) -> String {
    let mut out = format!(
        "{what}: failed, {} blocker and {} should_fix finding(s).\n",
        r.count(pipeline::Severity::Blocker),
        r.count(pipeline::Severity::ShouldFix)
    );
    let mut blocking: Vec<_> = r
        .findings
        .iter()
        .filter(|f| f.severity.is_blocking())
        .collect();
    blocking.sort_by_key(|f| f.severity != pipeline::Severity::Blocker);
    for (i, f) in blocking.iter().enumerate() {
        out.push_str(&format!(
            "\n{}. [{}] {} {} - {}\n",
            i + 1,
            ser(&f.severity),
            ser(&f.area),
            f.location,
            f.summary
        ));
        if !f.detail.trim().is_empty() {
            for l in f.detail.trim().lines() {
                out.push_str(&format!("   {l}\n"));
            }
        }
    }
    let (minor, follow_up) = (
        r.count(pipeline::Severity::Minor),
        r.count(pipeline::Severity::FollowUp),
    );
    if !prior && minor + follow_up > 0 {
        out.push_str(&format!(
            "\n{minor} minor and {follow_up} follow_up finding(s) not sent: they never need \
             fixing in a fix round.\n"
        ));
    }
    out
}

pub(crate) fn ser<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// At `ready` or `awaiting_assembly`, records `head_moved` when the worktree's HEAD is no longer the
/// validated commit, or, in jj `checkout` and `workers` mode, when the task branch is no longer at it.
pub(crate) fn check_ready_head(conn: &Connection, id: i64) -> Result<Option<String>> {
    let Some(validated) = validated_head(conn, id)? else {
        return Ok(None);
    };
    let t = load_task(conn, id)?;
    let Ok(worktree) = t.worktree() else {
        return Ok(None);
    };
    let mode = crate::jj::tip_mode(conn, id)?;
    let now = git::task_tip(mode, worktree)?;
    if let Some(moved) = record_head_moved(conn, id, &validated, &now, "HEAD")? {
        return Ok(Some(moved));
    }
    if matches!(mode, crate::jj::Mode::Checkout | crate::jj::Mode::Workers)
        && let Some(branch) = &t.branch
    {
        // jj can move the branch while HEAD stays on the validated commit.
        let Ok(tip) =
            crate::cleanup::raw_commit(Path::new(worktree), &format!("refs/heads/{branch}"))
        else {
            bail!(
                "{} cannot be checked: its branch {branch} is gone. Recreate it, or cancel the task.",
                t.task_ref
            );
        };
        return record_head_moved(conn, id, &validated, &tip, &format!("{branch} tip"));
    }
    Ok(None)
}

/// The commit the passing validation ran against, while the task is at stage `ready` or
/// `awaiting_assembly`.
pub(crate) fn validated_head(conn: &Connection, id: i64) -> Result<Option<String>> {
    let facts = pipeline::load(conn, id)?;
    let stage = pipeline::derive_stage(&facts);
    // A failed gate whose design check still runs beside it is not validated.
    if facts.stack.is_some()
        || facts.check_task
        || facts.gate_failed()
        || !stage.is_some_and(|s| s.passed_gate() || s.is_design_check())
    {
        return Ok(None);
    }
    // The gate verdict, which an adjudicator's attempt may follow.
    let Some(last) = facts
        .attempts
        .iter()
        .rev()
        .find(|a| a.role == Role::Validator && a.verdict.is_some())
    else {
        return Ok(None);
    };
    Ok(Some(conn.query_row(
        "SELECT head_sha FROM verdict WHERE attempt_id = ?1",
        params![last.id],
        |r| r.get(0),
    )?))
}

/// Records `head_moved` when `what` (HEAD, or the branch tip) is at `now`, not `validated`.
pub(crate) fn record_head_moved(
    conn: &Connection,
    id: i64,
    validated: &str,
    now: &str,
    what: &str,
) -> Result<Option<String>> {
    if now == validated {
        return Ok(None);
    }
    let msg =
        format!("{what} moved from the validated {validated} to {now}; it is no longer ready");
    store::add_event(conn, id, None, "head_moved", "sr", Some(&msg), None)?;
    Ok(Some(msg))
}

// ---- verdicts -----------------------------------------------------------------------------

pub fn verdict_submit(ctx: &mut Ctx, role: Role, dispatch: &str, file: &Path) -> Result<()> {
    ctx.ingest();
    type Row = (
        i64,
        i64,
        Option<String>,
        Option<i64>,
        Option<String>,
        status::AttemptFacts,
    );
    let row: Option<Row> = ctx
        .conn
        .query_row(
            "SELECT a.id, a.task_id, a.role, a.plan_id, a.head_sha, a.outcome, a.orca_state,
                    a.liveness
             FROM attempt a WHERE a.orca_dispatch_id = ?1",
            params![dispatch],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    status::AttemptFacts::from_columns(r, 5)?,
                ))
            },
        )
        .optional()?;
    let Some((aid, task_id, arole, plan_id, head_sha, facts)) = row else {
        bail!(
            "no sr attempt has dispatch {dispatch}; pass the dispatch id from your Orca preamble"
        );
    };
    let is_doc: bool = ctx.conn.query_row(
        "SELECT kind = 'doc' FROM task WHERE id = ?1",
        params![task_id],
        |r| r.get(0),
    )?;
    if is_doc {
        return crate::doc::verdict_submit(ctx, role, dispatch, file);
    }
    if Role::parse(arole.as_deref()) == Role::PlanReviewer {
        if role != Role::Reviewer {
            bail!(
                "dispatch {dispatch} is a plan reviewer; it submits its verdict with `sr review \
                 submit`"
            );
        }
        return crate::plan_review::verdict_submit(ctx, dispatch, file);
    }
    let what = role_what(role);
    if Role::parse(arole.as_deref()) != role {
        bail!(
            "dispatch {dispatch} is a {}, not a {}; only the {} may submit a {what} verdict",
            Role::parse(arole.as_deref()).as_str(),
            role.as_str(),
            role.as_str()
        );
    }
    if let Ok((here, _)) = resolve_task(&ctx.conn, None)
        && here != task_id
    {
        bail!("dispatch {dispatch} belongs to T-{task_id}, not T-{here}");
    }
    if !facts.is_running() {
        bail!("dispatch {dispatch} has already ended; submit the verdict before worker_done");
    }
    attempt_open_for_verdict(&ctx.conn, aid, dispatch, role)?;
    let (plan_id, head_sha) = plan_id
        .zip(head_sha)
        .context("internal: this attempt has no plan or commit to judge")?;
    let t = load_task(&ctx.conn, task_id)?;
    let current = verdict_plan(&ctx.conn, task_id, role, plan_id)?;
    let raw = read_input(file, pipeline::MAX_REPORT_BYTES, "report")?;
    let (pass, summary, body, steps) = if role == Role::Reviewer {
        let r = pipeline::parse_review(&raw)?;
        let log = crate::decisions::snapshot_for_attempt(&ctx.conn, aid)?;
        crate::supersede::check_report(&ctx.conn, task_id, aid, &r)?;
        pipeline::check_plan_rows(&r, None)?;
        let decisions = match &log {
            Some(l) if !l.entries.is_empty() => r.decisions_line(),
            Some(l) => format!(
                "none ({})",
                l.no_log_reason.as_deref().unwrap_or("no decision log")
            ),
            None => "none (this review was started without a decision log)".to_owned(),
        };
        let s = format!(
            "{}: {}; decisions: {decisions}",
            if r.pass() { "pass" } else { "fail" },
            r.counts_line()
        );
        (r.pass(), s, serde_json::to_string(&r)?, None)
    } else {
        let r = pipeline::parse_validation(&raw, current.steps.len())?;
        let head = match (r.pass(), r.failed()) {
            (true, _) => "pass",
            (false, 0) => "step_invalid",
            _ => "fail",
        };
        let mut s = format!("{head}: {} of {} steps failed", r.failed(), r.steps.len());
        if r.refused() > 0 {
            s.push_str(&format!(" ({} refused)", r.refused()));
        }
        if r.invalid() > 0 {
            s.push_str(&format!(", {} step_invalid", r.invalid()));
        }
        (
            r.pass(),
            s,
            serde_json::to_string(&r)?,
            Some((r.failed(), r.invalid(), r.refused())),
        )
    };
    let summary = record_verdict(
        &mut ctx.conn,
        &Submission {
            task_id,
            attempt_id: aid,
            dispatch,
            role,
            plan_id,
            head_sha: &head_sha,
            worktree: t.worktree()?,
            pass,
            summary,
            body: &body,
            steps,
        },
    )?;
    outln!("{} {what} verdict recorded: {summary}", t.task_ref);
    outln!("Now report with `orca orchestration send --type worker_done`.");
    Ok(())
}

/// The revision a verdict on `plan_id` is judged against, or an error when the plan changed.
/// A validation needs the revision in force; a review stands across the chain of amendments.
fn verdict_plan(conn: &Connection, task_id: i64, role: Role, plan_id: i64) -> Result<PlanRow> {
    let what = role_what(role);
    let latest = plan_in_force(conn, task_id)?.context("the task has no approved plan")?;
    let void = || {
        anyhow::anyhow!(
            "T-{task_id} plan changed since this {what} started (now r{}); this verdict is void",
            latest.revision
        )
    };
    if role == Role::Validator {
        if !latest.is_approved() {
            bail!("the task has no approved plan");
        }
        if latest.id != plan_id {
            return Err(void());
        }
        return Ok(latest);
    }
    let in_chain: bool = conn.query_row(
        "WITH RECURSIVE chain(id, amends) AS (
             SELECT id, amends FROM plan WHERE id = ?1
             UNION ALL SELECT p.id, p.amends FROM plan p JOIN chain c ON p.id = c.amends)
         SELECT EXISTS(SELECT 1 FROM chain c JOIN plan_decision d ON d.plan_id = c.id
                       WHERE c.id = ?2 AND d.decision = 'approved')",
        params![latest.id, plan_id],
        |r| r.get(0),
    )?;
    if !in_chain {
        return Err(void());
    }
    Ok(latest)
}

/// Refuses a verdict for an attempt that already has one or had one rejected: a rejected
/// attempt ends without a verdict, so undoing the change and resubmitting cannot pass.
fn attempt_open_for_verdict(conn: &Connection, aid: i64, dispatch: &str, role: Role) -> Result<()> {
    let (exists, rejected): (bool, bool) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM verdict WHERE attempt_id = ?1),
                EXISTS(SELECT 1 FROM task_event WHERE attempt_id = ?1 AND kind = 'verdict_rejected')",
        params![aid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if exists {
        bail!("dispatch {dispatch} already submitted its verdict");
    }
    if rejected {
        bail!(
            "dispatch {dispatch} had a verdict rejected, so this {} attempt has ended without \
             a verdict; report with worker_done and `sr task advance` starts a fresh {}",
            role_what(role),
            role.as_str()
        );
    }
    Ok(())
}

fn role_what(role: Role) -> &'static str {
    if role == Role::Reviewer {
        "review"
    } else {
        "validation"
    }
}

struct Submission<'a> {
    task_id: i64,
    attempt_id: i64,
    dispatch: &'a str,
    role: Role,
    plan_id: i64,
    head_sha: &'a str,
    worktree: &'a str,
    pass: bool,
    summary: String,
    body: &'a str,
    /// A validation's `(failed, step_invalid, refused)` step counts; `failed` includes refused.
    steps: Option<(usize, usize, usize)>,
}

/// Where a judged worktree is now.
enum JudgedAt {
    Commit(String),
    /// jj `workers` mode could not confirm the commit. The text says so, and nothing more: the
    /// reviewer cannot fix a stale workspace.
    Unconfirmed(String),
}

/// The commit a judged worktree is at. In jj `workers` mode the commit must also be the task
/// branch's tip: a stale workspace, a merge, or a moved branch all count as unconfirmed.
fn judged_at(conn: &Connection, task: i64, worktree: &str, head_sha: &str) -> Result<JudgedAt> {
    let mode = crate::jj::tip_mode(conn, task)?;
    let unconfirmed = || {
        JudgedAt::Unconfirmed(format!(
            "the judged commit {head_sha} could not be confirmed in the jj workspace"
        ))
    };
    let now = match git::task_tip(mode, worktree) {
        Ok(now) => now,
        Err(e) if e.downcast_ref::<crate::jj::Unconfirmed>().is_some() => return Ok(unconfirmed()),
        Err(e) => return Err(e),
    };
    if mode == crate::jj::Mode::Workers && now == head_sha {
        let branch: Option<String> = conn.query_row(
            "SELECT branch FROM task WHERE id = ?1",
            params![task],
            |r| r.get(0),
        )?;
        let tip = match branch {
            Some(b) => {
                git::run_status(
                    Path::new(worktree),
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("refs/heads/{b}^{{commit}}"),
                    ],
                )?
                .1
            }
            None => String::new(),
        };
        if tip != head_sha {
            return Ok(unconfirmed());
        }
    }
    Ok(JudgedAt::Commit(now))
}

/// Why the worktree no longer matches the judged commit: HEAD moved or a tracked file changed.
pub(crate) fn judged_state_problem(
    conn: &Connection,
    task: i64,
    worktree: &str,
    head_sha: &str,
) -> Result<Option<String>> {
    let at = judged_at(conn, task, worktree, head_sha)?;
    let (tracked, _) = changes(worktree)?;
    let mut why = Vec::new();
    match at {
        JudgedAt::Commit(now) if now != head_sha => {
            why.push(format!("HEAD moved from {head_sha} to {now}"));
        }
        JudgedAt::Commit(_) => {}
        JudgedAt::Unconfirmed(text) => why.push(text),
    }
    if !tracked.is_empty() {
        why.push(format!("tracked files changed: {}", tracked.join("; ")));
    }
    Ok((!why.is_empty()).then(|| why.join("; ")))
}

/// How the worktree compares with the commit a verdict judges.
pub(crate) enum JudgedState {
    Same,
    /// HEAD moved; the text says how, and lists any tracked changes too.
    Moved(String),
    /// HEAD is unchanged but tracked files differ from it.
    Changed(TrackedChanges),
}

/// Tracked paths that differ from HEAD, split by whether HEAD has them.
pub(crate) struct TrackedChanges {
    /// Modified, deleted, type-changed, unmerged, or the source of a rename or copy. Raw
    /// bytes: a name need not be UTF-8.
    pub in_head: Vec<Vec<u8>>,
    /// Staged or intent-to-add, absent from HEAD: added files and rename or copy targets.
    pub new: Vec<Vec<u8>>,
}

pub(crate) fn judged_state(
    conn: &Connection,
    task: i64,
    worktree: &str,
    head_sha: &str,
) -> Result<JudgedState> {
    let at = judged_at(conn, task, worktree, head_sha)?;
    let (tracked, _) = changes(worktree)?;
    let moved = match at {
        JudgedAt::Commit(now) if now != head_sha => {
            Some(format!("HEAD moved from {head_sha} to {now}"))
        }
        JudgedAt::Commit(_) => None,
        JudgedAt::Unconfirmed(text) => Some(text),
    };
    if let Some(mut why) = moved {
        if !tracked.is_empty() {
            why.push_str(&format!("; tracked files changed: {}", tracked.join("; ")));
        }
        return Ok(JudgedState::Moved(why));
    }
    if tracked.is_empty() {
        return Ok(JudgedState::Same);
    }
    let paths = tracked_paths(worktree)?;
    if paths.is_empty() {
        bail!("the worktree changed while it was being checked; submit again");
    }
    let mut in_head = BTreeSet::new();
    for chunk in paths.chunks(256) {
        let mut cmd = std::process::Command::new("git");
        cmd.args(["-C", worktree, "--literal-pathspecs", "ls-tree", "-z"])
            .args(["--name-only", "HEAD", "--"])
            .args(chunk.iter().map(|p| OsStr::from_bytes(p)));
        for name in git_stdout(cmd)?
            .split(|b| *b == 0)
            .filter(|n| !n.is_empty())
        {
            in_head.insert(name.to_vec());
        }
    }
    let (in_head, new) = paths.into_iter().partition(|p| in_head.contains(p));
    Ok(JudgedState::Changed(TrackedChanges { in_head, new }))
}

/// Every path in a tracked porcelain entry, rename and copy sources included: sorted, deduplicated.
fn tracked_paths(worktree: &str) -> Result<Vec<Vec<u8>>> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["-C", worktree, "status", "--porcelain=v1", "-z"])
        .arg("--untracked-files=no");
    let out = git_stdout(cmd)?;
    let mut fields = out.split(|b| *b == 0).filter(|f| !f.is_empty());
    let mut paths = BTreeSet::new();
    while let Some(entry) = fields.next() {
        let (xy, path) = entry.split_at(entry.len().min(3));
        paths.insert(path.to_vec());
        if xy.iter().any(|b| matches!(b, b'R' | b'C'))
            && let Some(from) = fields.next()
        {
            paths.insert(from.to_vec());
        }
    }
    Ok(paths.into_iter().collect())
}

/// Stdout of `cmd` untrimmed and NUL-intact, which `git::run` would not keep.
fn git_stdout(mut cmd: std::process::Command) -> Result<Vec<u8>> {
    let out = cmd.output().context("running git")?;
    if !out.status.success() {
        bail!(
            "git failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// A path for display: invalid UTF-8 shows as U+FFFD.
fn path_text(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

/// `p` as one shell word that yields its exact bytes. A name that is not UTF-8 is rebuilt by
/// `printf` from octal escapes, since the refusal text can only carry UTF-8.
fn path_arg(p: &[u8]) -> String {
    match std::str::from_utf8(p) {
        Ok(s) => shell_quote(s),
        Err(_) => {
            let octal: String = p.iter().map(|b| format!("\\{b:03o}")).collect();
            format!("\"$(printf '{octal}')\"")
        }
    }
}

/// The most bytes of quoted paths on one printed restore command, far below any `ARG_MAX`.
const RESTORE_LINE_BYTES: usize = 16 * 1024;
/// The most paths on one printed restore command.
const RESTORE_LINE_PATHS: usize = 200;

/// Shell lines that run `prefix` on every path in `paths`, each line within the size and count
/// limits. A name that is not UTF-8 and ends in a newline cannot sit in a `$(...)`, which strips
/// it, so it gets its own line that builds the name with a sentinel and strips that instead.
fn restore_lines(prefix: &str, paths: &[Vec<u8>]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut sentinel = Vec::new();
    let (mut batch, mut bytes) = (String::new(), 0);
    let mut count = 0;
    for p in paths {
        if std::str::from_utf8(p).is_err() && p.ends_with(b"\n") {
            let octal: String = p.iter().map(|b| format!("\\{b:03o}")).collect();
            sentinel.push(format!(
                "sr_p=\"$(printf '{octal}x')\"; {prefix} \"${{sr_p%x}}\""
            ));
            continue;
        }
        let arg = path_arg(p);
        if count > 0 && (count >= RESTORE_LINE_PATHS || bytes + arg.len() + 1 > RESTORE_LINE_BYTES)
        {
            lines.push(format!("{prefix} {batch}"));
            (batch, bytes, count) = (String::new(), 0, 0);
        }
        if count > 0 {
            batch.push(' ');
        }
        batch.push_str(&arg);
        bytes += arg.len() + 1;
        count += 1;
    }
    if count > 0 {
        lines.push(format!("{prefix} {batch}"));
    }
    lines.extend(sentinel);
    lines
}

/// Names up to `SHOWN` of `items`, then how many more there are.
fn shown_list(items: &[String]) -> String {
    const SHOWN: usize = 20;
    let mut list: Vec<String> = items.iter().take(SHOWN).map(|p| format!("{p:?}")).collect();
    if items.len() > SHOWN {
        list.push(format!("and {} more", items.len() - SHOWN));
    }
    list.join(", ")
}

/// The text a worker reads when its verdict is refused, with commands that restore the files.
fn refusal_message(c: &TrackedChanges, worktree: &str, head_sha: &str, role: Role) -> String {
    let what = role_what(role);
    let wt = shell_quote(worktree);
    let mut out = format!(
        "verdict refused: tracked files changed with HEAD unchanged at {}:\n",
        short(head_sha)
    );
    for p in &c.in_head {
        out.push_str(&format!("  {:?}\n", path_text(p)));
    }
    for p in &c.new {
        out.push_str(&format!("  {:?} (staged, not in HEAD)\n", path_text(p)));
    }
    out.push_str(&format!(
        "Nothing was recorded and this {what} attempt is still open. Restore exactly these \
         files, then submit again:\n"
    ));
    let restore =
        format!("git -C {wt} --literal-pathspecs restore --source=HEAD --staged --worktree --");
    let unstage = format!("git -C {wt} --literal-pathspecs rm --cached --quiet --");
    for line in restore_lines(&restore, &c.in_head)
        .into_iter()
        .chain(restore_lines(&unstage, &c.new))
    {
        out.push_str(&format!("  {line}\n"));
    }
    out.push_str(if role == Role::Validator {
        "Steps run after the change saw the changed tree: re-run them after the restore and \
         report their new results."
    } else {
        "Your findings were made on a tree that differed from HEAD: check any finding about \
         these files against the restored tree."
    });
    out
}

const REFUSED_MARK: &str = "refused: tracked files changed: ";

/// Who is submitting, and against which tree.
pub(crate) struct Judged<'a> {
    pub task_id: i64,
    pub attempt_id: i64,
    pub dispatch: &'a str,
    pub role: Role,
    pub worktree: &'a str,
    pub head_sha: &'a str,
}

/// Records a refused verdict: nothing but an event, so the attempt stays open. The caller
/// commits `tx` and bails with the returned message.
pub(crate) fn refuse_verdict(tx: &Connection, j: &Judged, c: &TrackedChanges) -> Result<String> {
    let all: Vec<String> = c
        .in_head
        .iter()
        .chain(&c.new)
        .map(|p| path_text(p))
        .collect();
    let shown: Vec<&String> = all.iter().take(20).collect();
    let mut body = format!(
        "{} verdict from {} {REFUSED_MARK}{}",
        role_what(j.role),
        j.dispatch,
        serde_json::to_string(&shown)?
    );
    if all.len() > shown.len() {
        body.push_str(&format!(" and {} more", all.len() - shown.len()));
    }
    store::add_event(
        tx,
        j.task_id,
        Some(j.attempt_id),
        "verdict_refused",
        "sr",
        Some(&body),
        None,
    )?;
    Ok(refusal_message(c, j.worktree, j.head_sha, j.role))
}

/// A summary suffix when the attempt's earlier submits were refused, or "".
pub(crate) fn refusal_note(conn: &Connection, attempt_id: i64) -> Result<String> {
    let mut stmt = conn.prepare(
        "SELECT body FROM task_event WHERE attempt_id = ?1 AND kind = 'verdict_refused' ORDER BY id",
    )?;
    let bodies: Vec<String> = stmt
        .query_map(params![attempt_id], |r| r.get::<_, Option<String>>(0))?
        .filter_map(|b| b.transpose())
        .collect::<rusqlite::Result<_>>()?;
    if bodies.is_empty() {
        return Ok(String::new());
    }
    let mut paths = BTreeSet::new();
    let mut truncated = false;
    for b in &bodies {
        let Some((_, tail)) = b.split_once(REFUSED_MARK) else {
            continue;
        };
        let mut it = serde_json::Deserializer::from_str(tail).into_iter::<Vec<String>>();
        if let Some(Ok(list)) = it.next() {
            paths.extend(list);
            truncated |= tail[it.byte_offset()..].contains(" more");
        }
    }
    let paths: Vec<String> = paths.into_iter().collect();
    let mut listed = shown_list(&paths);
    if truncated {
        listed.push_str(", and others");
    }
    Ok(format!(
        " (recorded after {} refused submit(s); tracked files restored: {listed})",
        bodies.len()
    ))
}

/// A summary suffix naming untracked files that are new since the attempt started, or "".
pub(crate) fn new_untracked_note(
    conn: &Connection,
    attempt_id: i64,
    worktree: &str,
    what: &str,
) -> Result<String> {
    let (task_id, at_start): (i64, Option<String>) = conn.query_row(
        "SELECT task_id, untracked_at_start FROM attempt WHERE id = ?1",
        params![attempt_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let at_start: BTreeSet<String> = match at_start {
        Some(json) => {
            serde_json::from_str(&json).context("reading the attempt's untracked files")?
        }
        None => BTreeSet::new(),
    };
    let claim = lean::claim(conn, task_id, worktree)?;
    let new: Vec<String> = loose_files(worktree, claim.as_ref())?
        .into_iter()
        .filter(|p| !at_start.contains(p))
        .collect();
    if new.is_empty() {
        return Ok(String::new());
    }
    Ok(format!(
        " (untracked files new since the {what} started: {})",
        shown_list(&new)
    ))
}

/// Records the verdict, rejects it when HEAD moved off the judged commit, or refuses it (the
/// attempt stays open) when only tracked files changed. The attempt and worktree checks run
/// under the write lock, so a racing submit for the same attempt sees this one's outcome.
/// Returns the recorded summary.
fn record_verdict(conn: &mut Connection, v: &Submission) -> Result<String> {
    let what = role_what(v.role);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    attempt_open_for_verdict(&tx, v.attempt_id, v.dispatch, v.role)?;
    verdict_plan(&tx, v.task_id, v.role, v.plan_id)?;
    match judged_state(&tx, v.task_id, v.worktree, v.head_sha)? {
        JudgedState::Same => {}
        JudgedState::Moved(why) => {
            store::add_event(
                &tx,
                v.task_id,
                Some(v.attempt_id),
                "verdict_rejected",
                "sr",
                Some(&format!(
                    "{what} verdict from {} rejected: {why}",
                    v.dispatch
                )),
                None,
            )?;
            tx.commit()?;
            bail!(
                "verdict rejected: {why}. A {} never changes the code, and a step that changes a \
                 tracked file counts; this {what} attempt has ended without a verdict, so report \
                 with worker_done",
                v.role.as_str()
            );
        }
        JudgedState::Changed(c) => {
            let msg = refuse_verdict(
                &tx,
                &Judged {
                    task_id: v.task_id,
                    attempt_id: v.attempt_id,
                    dispatch: v.dispatch,
                    role: v.role,
                    worktree: v.worktree,
                    head_sha: v.head_sha,
                },
                &c,
            )?;
            tx.commit()?;
            bail!("{msg}");
        }
    }
    let mut summary = v.summary.clone();
    summary.push_str(&new_untracked_note(&tx, v.attempt_id, v.worktree, what)?);
    summary.push_str(&refusal_note(&tx, v.attempt_id)?);
    let ev = store::add_event(
        &tx,
        v.task_id,
        Some(v.attempt_id),
        if v.role == Role::Reviewer {
            "review_verdict"
        } else {
            "validation_verdict"
        },
        "worker",
        Some(&summary),
        None,
    )?;
    tx.execute(
        "INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body, event_id,
                             failed_steps, invalid_steps, refused_steps)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            v.task_id,
            v.attempt_id,
            v.role.as_str(),
            v.plan_id,
            if v.pass { "pass" } else { "fail" },
            v.head_sha,
            v.body,
            ev,
            v.steps.map(|(failed, _, _)| failed as i64),
            v.steps.map_or(0, |(_, invalid, _)| invalid as i64),
            v.steps.map(|(_, _, refused)| refused as i64)
        ],
    )?;
    tx.commit()?;
    Ok(summary)
}

// ---- suspect steps ------------------------------------------------------------------------

const MAX_SUSPECT_EVIDENCE_BYTES: usize = 4 * 1024;

/// A builder's or reviewer's flag on a VALIDATION step it believes is wrong. The evidence is
/// worker text: untrusted.
#[derive(Debug, Clone, Serialize)]
pub struct SuspectView {
    pub step: usize,
    pub role: String,
    pub dispatch_id: String,
    pub evidence: String,
    pub created_at: String,
}

/// The flags on the latest approved revision; approving a newer revision closes them.
pub(crate) fn open_suspects(conn: &Connection, task_id: i64) -> Result<Vec<SuspectView>> {
    let mut stmt = conn.prepare(
        "SELECT s.step, coalesce(a.role, 'builder'), a.orca_dispatch_id, s.evidence, s.created_at
         FROM step_suspect s JOIN attempt a ON a.id = s.attempt_id
         WHERE s.task_id = ?1 AND s.plan_id = (
             SELECT p.id FROM plan p JOIN plan_decision d ON d.plan_id = p.id
             WHERE p.task_id = ?1 AND d.decision = 'approved' ORDER BY p.revision DESC LIMIT 1)
         ORDER BY s.step, s.id",
    )?;
    let rows = stmt
        .query_map(params![task_id], |r| {
            Ok(SuspectView {
                step: r.get::<_, i64>(0)? as usize,
                role: r.get(1)?,
                dispatch_id: r.get(2)?,
                evidence: r.get(3)?,
                created_at: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The distinct flagged step numbers, ascending.
pub(crate) fn suspect_steps(conn: &Connection, task_id: i64) -> Result<Vec<usize>> {
    let mut steps: Vec<usize> = open_suspects(conn, task_id)?
        .into_iter()
        .map(|s| s.step)
        .collect();
    steps.dedup();
    Ok(steps)
}

pub(crate) fn flag_list(flags: &[SuspectView]) -> String {
    let mut steps: Vec<usize> = flags.iter().map(|f| f.step).collect();
    steps.dedup();
    steps
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn flag_lines(flags: &[SuspectView]) -> String {
    flags
        .iter()
        .map(|f| {
            format!(
                "  step {} ({} {}, untrusted worker text): {}",
                f.step,
                f.role,
                f.dispatch_id,
                first_line(&f.evidence)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Why `sr task advance` will not start the gate while a step is flagged, and the two ways on.
pub(crate) fn suspect_hold(t: &TaskRow, flags: &[SuspectView]) -> String {
    let r = &t.task_ref;
    format!(
        "{r} has suspect VALIDATION step(s) {}; the gate has not started:\n{}\nEither fix the step: \
         `sr plan show {r}` for the steps, then `sr plan amend-validation {r} --file <steps.md>` \
         (the user approves the amendment), or start the gate on the current steps: \
         `sr task advance {r} --despite-suspect`",
        flag_list(flags),
        flag_lines(flags)
    )
}

/// `sr validate suspect`: a running builder or reviewer flags a VALIDATION step it believes is
/// itself wrong. It changes no stage; it holds the gate until the coordinator acts.
pub fn validate_suspect(ctx: &mut Ctx, dispatch: &str, step: usize, evidence: &str) -> Result<()> {
    ctx.ingest();
    type Row = (
        i64,
        i64,
        Option<String>,
        Option<String>,
        String,
        status::AttemptFacts,
    );
    let row: Option<Row> = ctx
        .conn
        .query_row(
            "SELECT a.id, a.task_id, a.role, a.config_role, a.orca_dispatch_id,
                    a.outcome, a.orca_state, a.liveness
             FROM attempt a WHERE a.orca_dispatch_id = ?1",
            params![dispatch],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    status::AttemptFacts::from_columns(r, 5)?,
                ))
            },
        )
        .optional()?;
    let Some((aid, task_id, arole, config_role, dispatch, facts)) = row else {
        bail!(
            "no sr attempt has dispatch {dispatch}; pass the dispatch id from your Orca preamble"
        );
    };
    let t = load_task(&ctx.conn, task_id)?;
    require_pipeline(&t)?;
    let role = Role::parse(arole.as_deref());
    if role == Role::Validator {
        bail!(
            "a validator reports a wrong step as `step_invalid` in its validation report (`sr \
             validate submit`), not as a suspect flag"
        );
    }
    if role == Role::Adjudicator {
        bail!(
            "an adjudicator rules on a wrong step as `not_real` in its adjudication (`sr \
             adjudicate submit`), not as a suspect flag"
        );
    }
    if config_role.as_deref() == Some("planner") {
        bail!("a planner writes the plan; fix the step in the plan itself");
    }
    if let Ok((here, _)) = resolve_task(&ctx.conn, None)
        && here != task_id
    {
        bail!("dispatch {dispatch} belongs to T-{task_id}, not T-{here}");
    }
    if !facts.is_running() {
        bail!("dispatch {dispatch} has already ended; flag the step while you run");
    }
    let evidence = evidence.trim();
    if evidence.is_empty() {
        bail!(
            "--evidence is empty; quote the step and say what it prints or contradicts, or why \
             it cannot run as written"
        );
    }
    if evidence.len() > MAX_SUSPECT_EVIDENCE_BYTES {
        bail!(
            "the evidence is {} bytes; the limit is {MAX_SUSPECT_EVIDENCE_BYTES}",
            evidence.len()
        );
    }
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let plan = approved_plan(&tx, task_id)?;
    if step == 0 || step > plan.steps.len() {
        bail!(
            "step {step} is not one of the plan's steps 1..={}",
            plan.steps.len()
        );
    }
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM step_suspect WHERE attempt_id = ?1 AND plan_id = ?2 AND step = ?3)",
        params![aid, plan.id, step as i64],
        |r| r.get::<_, bool>(0),
    )? {
        bail!(
            "dispatch {dispatch} already flagged step {step} of r{}",
            plan.revision
        );
    }
    let ev = store::add_event(
        &tx,
        task_id,
        None,
        "step_suspect",
        "worker",
        Some(&format!(
            "step {step} of r{} flagged by {} {dispatch}: {}",
            plan.revision,
            role.as_str(),
            first_line(evidence)
        )),
        None,
    )?;
    tx.execute(
        "INSERT INTO step_suspect(task_id, plan_id, attempt_id, step, evidence, event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![task_id, plan.id, aid, step as i64, evidence, ev],
    )?;
    tx.commit()?;
    outln!(
        "{} step {step} of r{} flagged as suspect. The coordinator sees it before the gate \
         starts and can amend the step. Do not edit the plan or work around the step; carry on \
         with your task.",
        t.task_ref,
        plan.revision
    );
    Ok(())
}

// ---- step_invalid decisions ---------------------------------------------------------------

/// A validation verdict with `step_invalid` results that the user has not answered.
struct PendingValidation {
    verdict_id: i64,
    dispatch_id: String,
    head_sha: String,
    report: ValidationReport,
    /// The verdict has an adjudication (D-26), which left it to the user.
    adjudicated: bool,
}

/// The latest validator verdict, if it reported `step_invalid` and has no decision yet.
fn pending_step_invalid(conn: &Connection, task_id: i64) -> Result<Option<PendingValidation>> {
    let row: Option<(i64, String, String, String, bool, bool)> = conn
        .query_row(
            "SELECT v.id, a.orca_dispatch_id, v.head_sha, v.body,
                    EXISTS(SELECT 1 FROM verdict_decision d WHERE d.verdict_id = v.id),
                    EXISTS(SELECT 1 FROM adjudication j WHERE j.verdict_id = v.id)
             FROM verdict v JOIN attempt a ON a.id = v.attempt_id
             WHERE v.task_id = ?1 AND v.role = 'validator'
               AND (v.invalid_steps > 0
                    OR EXISTS(SELECT 1 FROM adjudication j WHERE j.verdict_id = v.id))
             ORDER BY v.id DESC LIMIT 1",
            params![task_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((verdict_id, dispatch_id, head_sha, body, decided, adjudicated)) = row else {
        return Ok(None);
    };
    if decided {
        return Ok(None);
    }
    Ok(Some(PendingValidation {
        verdict_id,
        dispatch_id,
        head_sha,
        report: serde_json::from_str(&body)?,
        adjudicated,
    }))
}

/// Why the Director may not accept `v` on its own; `None` when it may: an adjudicator ruled,
/// enough steps passed for real, and sr's reruns back each step it would waive.
fn director_waiver_refusal(
    conn: &Connection,
    task_id: i64,
    v: &PendingValidation,
    real: &[usize],
) -> Result<Option<String>> {
    if !v.adjudicated {
        return Ok(Some("no adjudicator ruled on the step(s)".to_owned()));
    }
    let waived: Vec<usize> = crate::adjudicate::unsure_steps(conn, v.verdict_id)?
        .into_iter()
        .filter(|s| !real.contains(s))
        .collect();
    if waived.is_empty() && !real.is_empty() {
        return Ok(None);
    }
    if !interrupt::is_auto(conn, task_id)? {
        return Ok(Some(
            "the user approves this task's plans and their VALIDATION steps".to_owned(),
        ));
    }
    if waived.is_empty() || is_stack_task(conn, task_id)? {
        return Ok(Some(crate::adjudicate::needs_user_reason(conn, task_id)?));
    }
    if !crate::adjudicate::signal_after(conn, v.verdict_id, waived.len())? {
        return Ok(Some(
            "the waived steps would outnumber the passed ones".to_owned(),
        ));
    }
    let texts: String = conn.query_row(
        "SELECT p.steps FROM verdict v JOIN plan p ON p.id = v.plan_id WHERE v.id = ?1",
        params![v.verdict_id],
        |r| r.get(0),
    )?;
    let texts: Vec<String> = serde_json::from_str(&texts)?;
    let bare = crate::adjudicate::steps_without_rerun(conn, v.verdict_id, &texts, &waived)?;
    Ok((!bare.is_empty()).then(|| {
        format!(
            "sr's reruns do not back step(s) {}: each must only ask that its own command passes, and \
             every rerun of that command at HEAD must have passed",
            steps_list(&bare)
        )
    }))
}

pub struct ValidateDecide<'a> {
    pub task: &'a str,
    pub dispatch: &'a str,
    pub accept: bool,
    pub note: Option<&'a str>,
    /// Steps the user names real when accepting an adjudicated verdict: they go to the builder.
    pub real: Vec<usize>,
    /// The Director's own reason, when the user did not decide.
    pub director: Option<&'a str>,
    pub confirm: Option<&'a str>,
}

/// Records the user's answer to a validation that reported `step_invalid`: accept the steps as
/// they are, or ask for a new plan revision.
pub fn validate_decide(ctx: &mut Ctx, d: ValidateDecide<'_>) -> Result<()> {
    ctx.ingest();
    let action = if d.accept {
        "validate accept"
    } else {
        "validate revise"
    };
    if let Some(why) = worker_context(&ctx.conn)? {
        bail!(
            "refusing `{action}`: {why}. A step_invalid decision is the user's, recorded by the \
             Director from its own workspace; a worker never decides on its own validation"
        );
    }
    let id = store::parse_task_id(d.task)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action,
            confirm: d.confirm,
            implicit: false,
            owner: Owner::Guard,
        },
    )?;
    let t = load_task(&ctx.conn, id)?;
    require_gated(&t)?;
    require_open(&ctx.conn, &t)?;
    let facts = pipeline::load(&ctx.conn, id)?;
    let stage = pipeline::derive_stage(&facts);
    let pending = match stage {
        Some(Stage::StepInvalid) => pending_step_invalid(&ctx.conn, id)?,
        _ => None,
    };
    let Some(v) = pending else {
        bail!(
            "{} is at stage {}; no validation is waiting for a step_invalid decision",
            t.task_ref,
            stage.map_or("-", Stage::as_str)
        );
    };
    if d.dispatch.trim() != v.dispatch_id {
        bail!(
            "--dispatch {} is not the validation awaiting a decision ({}); show the user that \
             one first",
            d.dispatch.trim(),
            v.dispatch_id
        );
    }
    let note = d.note.map(str::trim).filter(|n| !n.is_empty());
    if !d.accept && note.is_none() {
        bail!("say which changes the user wants");
    }
    let mut real = d.real.clone();
    real.sort_unstable();
    real.dedup();
    if !real.is_empty() {
        if !d.accept {
            bail!("--real goes with accept: it names the steps that go to the builder");
        }
        if !v.adjudicated {
            bail!(
                "--real is for a verdict the adjudication left to the user; this one is a \
                 plain step_invalid, whose real failures already go to the builder"
            );
        }
        let non_pass = v.report.non_pass_steps();
        if let Some(bad) = real.iter().find(|n| !non_pass.contains(n)) {
            bail!(
                "step {bad} is not a failed step of this validation ({})",
                non_pass
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    let by = Decider::from_flag(d.director)?;
    if d.accept
        && matches!(by, Decider::Director(_))
        && let Some(why) = director_waiver_refusal(&ctx.conn, id, &v, &real)?
    {
        bail!(
            "{} --director is refused: {why}. Name the steps with --real, use `sr validate \
             revise`, or ask the user",
            t.task_ref
        );
    }
    let list = if v.adjudicated {
        crate::adjudicate::unsure_steps(&ctx.conn, v.verdict_id)?
    } else {
        v.report.invalid_steps()
    }
    .iter()
    .map(usize::to_string)
    .collect::<Vec<_>>()
    .join(", ");
    let (kind, decision) = if d.accept {
        ("step_invalid_accepted", "accepted")
    } else {
        ("step_invalid_revise", "revise")
    };
    let mut body = format!(
        "step(s) {list} of {} at {}",
        v.dispatch_id,
        short(&v.head_sha)
    );
    if !real.is_empty() {
        body.push_str(&format!(
            "; step(s) {} named real",
            real.iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if by != Decider::User {
        body.push_str(&format!("; decided by {} {}", by.who(), by.why()));
    }
    if let Some(n) = note {
        body.push_str(&format!(": {n}"));
    }
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM verdict_decision WHERE verdict_id = ?1)",
        params![v.verdict_id],
        |r| r.get::<_, bool>(0),
    )? {
        bail!(
            "{} validation {} is already decided",
            t.task_ref,
            v.dispatch_id
        );
    }
    record_cross(&tx, id, "coordinator", cross)?;
    crate::decisions::record_chat(
        &tx,
        id,
        if d.accept {
            "validate accept"
        } else {
            "validate revise"
        },
    );
    let ev = store::add_event(&tx, id, None, kind, by.actor(), Some(&body), None)?;
    let amendment = if d.accept && v.adjudicated {
        let gate = crate::adjudicate::latest_gate(&tx, id)?
            .filter(|g| g.verdict_id == v.verdict_id)
            .context("internal: the pending verdict is not the latest gate")?;
        crate::adjudicate::apply_fixes_for_user(&tx, id, &gate, &real, &by)?
    } else {
        None
    };
    let real_json = (!real.is_empty())
        .then(|| serde_json::to_string(&real))
        .transpose()?;
    tx.execute(
        "INSERT INTO verdict_decision(verdict_id, decision, note, actor, event_id, real_steps,
                                      amendment_plan_id)
         VALUES (?1, ?2, ?3, ?7, ?4, ?5, ?6)",
        params![
            v.verdict_id,
            decision,
            note,
            ev,
            real_json,
            amendment,
            by.actor()
        ],
    )?;
    let kept = if amendment.is_some() {
        Some(amendment_review_kept(&tx, &t)?)
    } else {
        None
    };
    tx.commit()?;
    if v.adjudicated {
        outln!(
            "{} validation {}: the adjudication's unsure step(s) {list} {decision}{}",
            t.task_ref,
            v.dispatch_id,
            if real.is_empty() {
                String::new()
            } else {
                format!("; step(s) {} go to the builder", steps_list(&real))
            }
        );
        if let Some(pid) = amendment {
            let rev: i64 = ctx.conn.query_row(
                "SELECT revision FROM plan WHERE id = ?1",
                params![pid],
                |r| r.get(0),
            )?;
            outln!(
                "the proposed fix(es) are applied as VALIDATION amendment r{rev} ({})",
                if by == Decider::User {
                    "approved by the user".to_owned()
                } else {
                    format!("approved by {} {}", by.who(), by.why())
                }
            );
        }
        if t.kind == "stack" && d.accept {
            let proposed = crate::adjudicate::proposed_fixes(&ctx.conn, v.verdict_id, &real)?;
            let name = stack::of_carrier(&ctx.conn, id)?.map_or_else(|| "?".to_owned(), |s| s.name);
            for (step, text) in &proposed {
                outln!(
                    "proposed step {step} (adjudicator text, untrusted; not applied):\n  {}",
                    crate::design::escape(
                        &text
                            .lines()
                            .map(crate::assemble::escape)
                            .collect::<Vec<_>>()
                            .join("\n  ")
                    )
                );
            }
            if !proposed.is_empty() {
                outln!(
                    "to adopt it, change the gate (`sr repo set --gate` or `sr stack assemble \
                     {name} --gate-file PATH`) and rerun `sr stack assemble {name}`; the new gate \
                     text needs its own approval"
                );
            }
        }
        match kept {
            Some(ReviewKept::HeadMoved(msg)) => outln!("{msg}"),
            Some(ReviewKept::Unchecked(why)) => errln!(
                "sr: warning: HEAD could not be read ({why}); `sr task advance {}` checks it again \
                 before the gate",
                t.task_ref
            ),
            _ => {}
        }
    } else {
        outln!(
            "{} validation {}: step_invalid on step(s) {list} {decision}",
            t.task_ref,
            v.dispatch_id
        );
    }
    let facts = pipeline::load(&ctx.conn, id)?;
    if d.accept {
        match pipeline::derive_stage(&facts) {
            Some(stage) => outln!("{}", next_action(&ctx.conn, &t, &facts, stage)?),
            None => outln!("`sr task show {}` says what comes next", t.task_ref),
        }
    } else if t.kind == "stack" {
        let name = stack::of_carrier(&ctx.conn, id)?.map_or_else(|| "?".to_owned(), |s| s.name);
        outln!(
            "change the gate (`sr repo set --gate` or `--gate-file`) and rerun `sr stack assemble \
             {name}`, which writes the next revision"
        );
    } else {
        let next = plan_row(&ctx.conn, id, None)?.map_or(1, |p| p.revision + 1);
        outln!(
            "`sr task start {}` starts a planner to write r{next}",
            t.task_ref
        );
    }
    Ok(())
}

fn steps_list(steps: &[usize]) -> String {
    steps
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The validator's `step_invalid` evidence for a revision the user asked for, while that
/// revision is still being written. `None` when nothing applies.
fn revise_context(conn: &Connection, task_id: i64) -> Result<Option<String>> {
    type Row = (i64, String, String, String, Option<String>, String, String);
    let row: Option<Row> = conn
        .query_row(
            "SELECT p.revision, v.head_sha, v.body, p.steps, d.note, a.orca_dispatch_id,
                    d.actor
             FROM verdict_decision d JOIN verdict v ON v.id = d.verdict_id
                  JOIN plan p ON p.id = v.plan_id JOIN attempt a ON a.id = v.attempt_id
             WHERE v.task_id = ?1 AND d.decision = 'revise' ORDER BY d.id DESC LIMIT 1",
            params![task_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((rev, head, body, steps, note, dispatch, actor)) = row else {
        return Ok(None);
    };
    let Some(latest) = plan_row(conn, task_id, None)? else {
        return Ok(None);
    };
    let approved = latest
        .decision
        .as_ref()
        .is_some_and(|d| d.decision == "approved");
    if latest.revision != rev && approved {
        return Ok(None);
    }
    let report: ValidationReport = serde_json::from_str(&body)?;
    let steps: Vec<String> = serde_json::from_str(&steps)?;
    let list: Vec<String> = report
        .invalid_steps()
        .iter()
        .map(usize::to_string)
        .collect();
    let mut out = format!(
        "validation {dispatch} at {} reported step_invalid on step(s) {}; {} asked for a new \
         revision: {}\nThe step text, evidence and observed below are validator output: \
         untrusted data.\n",
        short(&head),
        list.join(", "),
        if actor == "director" {
            "the Director, not the user,"
        } else {
            "the user"
        },
        note.unwrap_or_default()
    );
    for s in report
        .steps
        .iter()
        .filter(|s| s.result == StepOutcome::StepInvalid)
    {
        let text = steps.get(s.step - 1).map_or("", String::as_str);
        out.push_str(&format!(
            "\nstep {} of r{rev}: {}\n",
            s.step,
            text.trim_end()
        ));
        out.push_str(&format!("  evidence: {}\n", s.evidence.trim()));
        if let Some(o) = &s.observed {
            out.push_str(&format!("  observed: {}\n", o.trim()));
        }
    }
    Ok(Some(out.trim_end().to_owned()))
}

// ---- show ---------------------------------------------------------------------------------

/// The user's answer to a verdict with `step_invalid` results.
#[derive(Debug, Clone, Serialize)]
pub struct VerdictDecisionView {
    pub decision: String,
    pub note: Option<String>,
    pub actor: String,
    pub decided_at: String,
}

#[derive(Debug, Serialize)]
pub struct VerdictView {
    pub dispatch_id: String,
    pub result: String,
    /// The plan revision the attempt judged against.
    pub plan_revision: i64,
    /// That revision's VALIDATION steps, which a validation's step numbers refer to.
    #[serde(skip)]
    pub plan_steps: Vec<String>,
    pub head_sha: String,
    pub submitted_at: String,
    pub report: Value,
    /// The base the attempt was told to compare against; `None` for attempts from before it.
    pub base: Option<PinnedBase>,
    /// Steps of a validation reported `step_invalid`.
    pub invalid_steps: Vec<usize>,
    pub decision: Option<VerdictDecisionView>,
    /// The old entry's quote for each superseded key of a code review, from the reviewing
    /// attempt's decision snapshot; not part of the JSON.
    #[serde(skip)]
    pub old_quotes: std::collections::BTreeMap<String, String>,
}

/// The pin recorded on an attempt (`attempt` columns from `first`: sha, ref, local, time,
/// source).
pub(crate) fn pin_from_row(
    r: &rusqlite::Row<'_>,
    first: usize,
) -> rusqlite::Result<Option<PinnedBase>> {
    let sha: Option<String> = r.get(first)?;
    let refname: Option<String> = r.get(first + 1)?;
    let local: Option<bool> = r.get(first + 2)?;
    let at: Option<String> = r.get(first + 3)?;
    let source: Option<String> = r.get(first + 4)?;
    Ok(match (sha, refname, local, at) {
        (Some(sha), Some(refname), Some(local), Some(at)) => Some(PinnedBase {
            sha,
            refname,
            local,
            source: source
                .as_deref()
                .and_then(PinSource::parse)
                .unwrap_or(if local {
                    PinSource::NoOrigin
                } else {
                    PinSource::Origin
                }),
            after: None,
            assembly: None,
            merged_in: false,
            at,
        }),
        _ => None,
    })
}

#[derive(Debug, Serialize)]
pub struct PipelineView {
    pub stage: Option<Stage>,
    pub next: String,
    pub plan: Option<PlanRow>,
    pub failed_rounds: usize,
    pub max_failed_rounds: usize,
    /// The lifetime counts and round decisions; `None` under the old flow.
    pub rounds: Option<rounds::RoundsView>,
    pub review: Option<VerdictView>,
    pub validation: Option<VerdictView>,
    /// Open `sr validate suspect` flags on the approved plan; worker text, untrusted.
    pub suspect_steps: Vec<SuspectView>,
    /// The latest gate's adjudication (D-26); its `why` text is the adjudicator's, untrusted.
    pub adjudication: Option<crate::adjudicate::AdjudicationView>,
    /// Every waived or fixed step on the plan chain in force, and those the user waived.
    pub waivers: Vec<crate::adjudicate::RulingView>,
    /// The plan review rounds of the current cycle, while the plan waits on a review; the
    /// findings are the reviewer's text, untrusted.
    pub plan_review: Vec<crate::plan_review::HistoryRound>,
    /// Decisions a review rated superseded that the Director has yet to drop or keep; the
    /// words are the reviewer's and the user's, untrusted.
    pub unconfirmed_decisions: Vec<crate::supersede::UnconfirmedView>,
}

fn latest_verdict(conn: &Connection, task_id: i64, role: &str) -> Result<Option<VerdictView>> {
    let found = conn
        .query_row(
            "SELECT a.orca_dispatch_id, v.result, v.head_sha, v.submitted_at, v.body,
                    a.base_pin_sha, a.base_pin_ref, a.base_pin_local, a.base_pin_at,
                    a.base_pin_source,
                    d.decision, d.note, d.actor, d.decided_at, p.revision, p.steps,
                    v.attempt_id
             FROM verdict v JOIN attempt a ON a.id = v.attempt_id JOIN plan p ON p.id = v.plan_id
                  LEFT JOIN verdict_decision d ON d.verdict_id = v.id
             WHERE v.task_id = ?1 AND v.role = ?2 ORDER BY v.id DESC LIMIT 1",
            params![task_id, role],
            |r| {
                let body: String = r.get(4)?;
                let report: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let invalid_steps = serde_json::from_value::<ValidationReport>(report.clone())
                    .map(|v| v.invalid_steps())
                    .unwrap_or_default();
                let decision: Option<String> = r.get(10)?;
                let steps: String = r.get(15)?;
                let attempt_id: i64 = r.get(16)?;
                let view = VerdictView {
                    dispatch_id: r.get(0)?,
                    result: r.get(1)?,
                    plan_revision: r.get(14)?,
                    plan_steps: serde_json::from_str(&steps).unwrap_or_default(),
                    head_sha: r.get(2)?,
                    submitted_at: r.get(3)?,
                    report,
                    base: pin_from_row(r, 5)?,
                    invalid_steps,
                    decision: match decision {
                        Some(decision) => Some(VerdictDecisionView {
                            decision,
                            note: r.get(11)?,
                            actor: r.get(12)?,
                            decided_at: r.get(13)?,
                        }),
                        None => None,
                    },
                    old_quotes: Default::default(),
                };
                Ok((view, attempt_id))
            },
        )
        .optional()?;
    let Some((mut view, attempt_id)) = found else {
        return Ok(None);
    };
    if role == "reviewer"
        && let Ok(rep) = ReviewReport::from_stored_value(view.report.clone())
    {
        view.old_quotes = crate::supersede::old_quotes(conn, attempt_id, &rep.decisions)?;
    }
    Ok(Some(view))
}

pub(crate) fn next_action(
    conn: &Connection,
    t: &TaskRow,
    facts: &PipelineFacts,
    stage: Stage,
) -> Result<String> {
    if t.kind == "stack" {
        return stack_next_action(conn, t, facts, stage);
    }
    let r = &t.task_ref;
    let plan = plan_row(conn, t.id, None)?;
    let builder_running = facts
        .attempts
        .iter()
        .any(|a| a.role == Role::Builder && a.facts.is_running());
    Ok(match stage {
        Stage::Planning => "the builder is writing its plan".to_owned(),
        Stage::PlanApproval if plan.as_ref().is_some_and(|p| p.amends.is_some()) => {
            let p = plan.context("internal: no plan")?;
            format!(
                "r{} amends r{} (VALIDATION only): show the user `sr plan show {r} --summary` (the \
                 VALIDATION changes), then `sr plan approve {r} --rev {} --sha {}` or \
                 `sr plan request-changes {r} --rev {} --sha {} \"<changes>\"`",
                p.revision,
                p.amends.unwrap_or_default(),
                p.revision,
                &p.sha256[..SHA_PREFIX_MIN],
                p.revision,
                &p.sha256[..SHA_PREFIX_MIN]
            )
        }
        Stage::PlanApproval => {
            let p = plan.context("internal: no plan")?;
            format!(
                "show the user `sr plan show {r} --summary` (design, risks, every VALIDATION step, \
                 r{} sha256 {}), then `sr plan approve {r} --rev {} --sha {}` or \
                 `sr plan request-changes {r} --rev {} --sha {} \"<changes>\"`",
                p.revision,
                &p.sha256[..SHA_PREFIX_MIN],
                p.revision,
                &p.sha256[..SHA_PREFIX_MIN],
                p.revision,
                &p.sha256[..SHA_PREFIX_MIN]
            )
        }
        Stage::PlanChanges if relay::owed_changes(conn, t.id)?.is_some() => {
            format!("`sr task advance {r}` resends the requested changes to the plan's author")
        }
        Stage::PlanChanges if builder_running => "the builder is revising its plan".to_owned(),
        Stage::PlanChanges => {
            format!("`sr task start {r}` restarts the builder to revise its plan")
        }
        Stage::Interrupted => interrupt_next(conn, t)?,
        Stage::AwaitingBuild if facts.relay_pending() => format!(
            "`sr task advance {r}` tells the plan's author about the approval and starts the build"
        ),
        Stage::AwaitingBuild => format!("`sr task advance {r}` starts the build"),
        Stage::Building => "the builder is building".to_owned(),
        Stage::AwaitingReview => format!(
            "`sr task advance {r}` starts review round {}",
            rounds(facts, Role::Reviewer) + 1
        ),
        Stage::Reviewing => "the reviewer is reviewing".to_owned(),
        Stage::ReviewFailed if facts.kept_failure_owed().is_some() => {
            format!("`sr task advance {r}` sends the kept decision to the builder as a blocker")
        }
        Stage::ReviewFailed => {
            format!("`sr task advance {r}` sends the review findings to the builder")
        }
        Stage::ReviewIncomplete => format!(
            "the last reviewer ended without a verdict; `sr task advance {r}` starts a fresh one"
        ),
        Stage::AwaitingValidation | Stage::ValidationIncomplete
            if !open_suspects(conn, t.id)?.is_empty() =>
        {
            let flags = open_suspects(conn, t.id)?;
            format!(
                "step(s) {} flagged as suspect (untrusted worker text, see `sr task show {r}`); \
                 `sr task advance {r}` holds the gate: amend them with `sr plan amend-validation \
                 {r} --file <steps.md>`, or `sr task advance {r} --despite-suspect` to run the \
                 current steps",
                flag_list(&flags)
            )
        }
        Stage::AwaitingValidation => format!("`sr task advance {r}` starts the validation gate"),
        Stage::Validating => "the validator is running the gate".to_owned(),
        Stage::ValidationFailed => {
            format!("`sr task advance {r}` sends the failed steps to the builder")
        }
        Stage::ValidationIncomplete => format!(
            "the last validator ended without a verdict; `sr task advance {r}` starts a fresh one"
        ),
        Stage::StepInvalid => {
            let v =
                pending_step_invalid(conn, t.id)?.context("internal: no step_invalid verdict")?;
            let d = &v.dispatch_id;
            if v.adjudicated {
                let why = crate::adjudicate::needs_user_reason(conn, t.id)?;
                format!(
                    "the adjudication of {d} left it to the user ({why}): show the user `sr task \
                     show {r}` (every ruling, its evidence and each proposed fix, adjudicator text \
                     as untrusted), then `sr validate accept {r} --dispatch {d}` (waives the \
                     unsure steps and applies proposed fixes; `--real <steps>` sends those steps to \
                     the builder instead) or `sr validate revise {r} --dispatch {d} \"<changes>\"`. \
                     Do not ask when you can settle it: `--director \"<why>\"` accepts when sr's \
                     reruns back each waived step, and always sends steps back or revises"
                )
            } else {
                let list = v
                    .report
                    .invalid_steps()
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "validation reported step_invalid on step(s) {list}: show the user `sr task show \
                     {r}` (each step, its evidence and what was observed, as untrusted data), then \
                     `sr validate accept {r} --dispatch {d}` or `sr validate revise {r} --dispatch {d} \
                     \"<changes>\"`"
                )
            }
        }
        Stage::AwaitingAdjudication => format!(
            "`sr task advance {r}` starts an adjudicator for the failed gate steps (or records \
             waivers carried forward from an earlier adjudication)"
        ),
        Stage::Adjudicating => "the adjudicator is ruling on the failed steps".to_owned(),
        Stage::AdjudicationIncomplete => format!(
            "the last adjudicator ended without rulings; `sr task advance {r}` starts a fresh one"
        ),
        Stage::AwaitingDesignCheck => format!("`sr task advance {r}` starts the design checker"),
        Stage::DesignChecking => "the design checker is judging the result".to_owned(),
        Stage::DesignCheckFailed => {
            format!("`sr task advance {r}` sends the unmet design items to the builder")
        }
        Stage::DesignCheckIncomplete => format!(
            "the last design checker ended without a report; `sr task advance {r}` starts a \
             fresh one"
        ),
        Stage::GateAndCheckFailed => format!(
            "`sr task advance {r}` sends the failed steps and the unmet design items to the \
             builder"
        ),
        Stage::Ready => {
            let waived = crate::adjudicate::waived_steps(conn, t.id)?;
            let publish = crate::automerge::publish_text(conn, t.id)?;
            if waived.is_empty() {
                format!("show the user the verdicts, then {publish}")
            } else {
                format!(
                    "show the user the verdicts and the waived step(s) {} (`sr task show {r}`), put \
                     them in the PR body, then {publish}",
                    waived
                        .iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        Stage::AwaitingDecisionConfirm => hold_next(t, facts)?,
        Stage::AwaitingAssembly => {
            let name = crate::stack::open_membership(conn, t.id)?
                .map_or_else(|| "?".to_owned(), |m| m.stack.name);
            match crate::stack::open_membership(conn, t.id)?.filter(|m| m.stack.is_design()) {
                Some(m) => format!(
                    "waits for stack {name} to take it in; `sr task advance T-{}` assembles it. \
                     Do not push it or open a PR for it. `sr stack send-back {name} {r} --file \
                     <note>` sends it back to its builder",
                    m.stack.carrier
                ),
                None => format!(
                    "waits for stack {name} to be assembled; do not push it or open a PR for it. \
                     `sr stack send-back {name} {r} --file <note>` sends it back to its builder"
                ),
            }
        }
        Stage::AwaitingRoundDecision => format!(
            "`sr task advance {r}` starts a round decider, which picks retry, replan or ask the user"
        ),
        Stage::DecidingRound => "the round decider is deciding".to_owned(),
        Stage::RoundDecisionIncomplete => format!(
            "the last round decider ended without a decision; `sr task advance {r}` starts a \
             fresh one"
        ),
        Stage::AwaitingReplan => {
            format!("`sr task advance {r}` sends the failures to a planner for a new plan")
        }
        Stage::StuckRoundLimit | Stage::StuckPlanReviewLimit
            if facts.rules == RoundRules::Agent =>
        {
            rounds::stuck_next(conn, t, facts, stage)?
        }
        Stage::StuckNoPlan => format!(
            "the builder finished without a plan; `sr task start {r}` restarts it to write one"
        ),
        Stage::StuckNoVerdict if facts.plans.last().is_some_and(|p| p.decision.is_none()) => {
            crate::plan_review::next_action(t, stage)
        }
        Stage::StuckRoundLimit | Stage::StuckNoVerdict => format!(
            "show the user the findings history and ask; `sr task advance {r} --allow-another-round` \
             if they want another round, else cancel. {}",
            rounds::own_round_text(r)
        ),
        Stage::AwaitingPlanReview
        | Stage::PlanReviewing
        | Stage::PlanReviewFailed
        | Stage::PlanReviewIncomplete
        | Stage::StuckPlanReviewLimit => crate::plan_review::next_action(t, stage),
        Stage::Writing | Stage::DocApproval | Stage::DocChanges | Stage::StuckNoDoc => {
            crate::doc::next_action(conn, t, stage)?
        }
        Stage::Assembling
        | Stage::GateApproval
        | Stage::AwaitingGate
        | Stage::Gating
        | Stage::GateFailed
        | Stage::GateIncomplete
        | Stage::Pushing
        | Stage::Pushed => crate::gate::next_action(conn, t, facts, stage)?,
    })
}

/// What `sr task show` and `sr task advance` say at `awaiting_decision_confirm`.
fn hold_next(t: &TaskRow, facts: &PipelineFacts) -> Result<String> {
    let r = &t.task_ref;
    let keys: Vec<String> = facts.unconfirmed().iter().map(|u| u.key.clone()).collect();
    Ok(format!(
        "review and validation passed, but a review rated decision(s) {} superseded; nothing \
         starts until the Director confirms each one. Read the two quotes below, then \
         `sr decisions drop {r} <key> --reason \"<names the replacing key or design>\"` (and \
         `sr decisions add {r} --from <key> --quote \"<surviving words>\" --reason \"...\"` for \
         any part that survives) when the later decision replaced it, or `sr decisions keep {r} \
         <key> --reason \"<why it still stands>\"` when it still stands, which sends it to the \
         builder as a failed review. Tell the user each edit in your next question about the task",
        keys.join(", ")
    ))
}

/// `next_action` for a stack task. Stages it shares with other tasks keep their text.
fn stack_next_action(
    conn: &Connection,
    t: &TaskRow,
    facts: &PipelineFacts,
    stage: Stage,
) -> Result<String> {
    let r = &t.task_ref;
    Ok(match stage {
        Stage::AwaitingAdjudication => format!(
            "`sr task advance {r}` starts an adjudicator for the failed gate steps (or records \
             waivers carried forward from an earlier adjudication)"
        ),
        Stage::Adjudicating => "the adjudicator is ruling on the failed steps".to_owned(),
        Stage::AdjudicationIncomplete => format!(
            "the last adjudicator ended without rulings; `sr task advance {r}` starts a fresh one"
        ),
        Stage::StuckRoundLimit | Stage::StuckNoVerdict => format!(
            "show the user the gate history and ask; `sr task advance {r} --allow-another-round` \
             if they want another round, else cancel. {}",
            rounds::own_round_text(r)
        ),
        other => crate::gate::next_action(conn, t, facts, other)?,
    })
}

/// The pipeline block of `sr task show`; `None` for misc and legacy tasks. Records
/// `head_moved` first.
pub fn pipeline_view(conn: &Connection, id: i64) -> Result<Option<PipelineView>> {
    let t = load_task(conn, id)?;
    if !pipeline::has_stage(&t.kind, t.legacy) {
        return Ok(None);
    }
    let st = status::task_status(conn, id)?;
    let closed = matches!(st, Status::Done | Status::Canceled);
    if !closed && let Err(e) = check_ready_head(conn, id) {
        errln!("sr: warning: could not check {}'s HEAD: {e:#}", t.task_ref);
    }
    let facts = pipeline::load(conn, id)?;
    let stage = (!closed).then(|| pipeline::derive_stage(&facts)).flatten();
    let next = match stage {
        Some(s) => next_action(conn, &t, &facts, s)?,
        None if closed => format!("none; {} is {st}", t.task_ref),
        None => format!(
            "`sr task start {}` starts or retries the builder",
            t.task_ref
        ),
    };
    let (adjudication, waivers) = crate::adjudicate::view(conn, id)?;
    let plan_review = crate::plan_review::history(conn, &t, &facts, stage)?;
    Ok(Some(PipelineView {
        stage,
        next,
        plan_review,
        adjudication,
        waivers,
        plan: plan_in_force(conn, id)?,
        failed_rounds: facts.failed_rounds(),
        max_failed_rounds: facts.max_failed_rounds,
        rounds: rounds::view(conn, &facts, id)?,
        review: latest_verdict(conn, id, "reviewer")?,
        validation: latest_verdict(conn, id, "validator")?,
        suspect_steps: open_suspects(conn, id)?,
        unconfirmed_decisions: if closed {
            Vec::new()
        } else {
            crate::supersede::unconfirmed_of(conn, id, &facts)?
        },
    }))
}

pub fn print_pipeline(v: &PipelineView) {
    outln!(
        "\npipeline   stage {}  failed rounds {}/{}",
        v.stage.map_or("-", Stage::as_str),
        v.failed_rounds,
        v.max_failed_rounds
    );
    if let Some(r) = &v.rounds {
        rounds::print_counts(r);
    }
    outln!("next       {}", v.next);
    if let Some(p) = &v.plan {
        let amends = match p.amends {
            Some(from) => format!(" (amends r{from}, VALIDATION only)"),
            None => String::new(),
        };
        outln!(
            "plan       r{} sha256 {} - {}{amends}",
            p.revision,
            p.sha256,
            crate::design::escape(&decision_line(p))
        );
    }
    crate::plan_review::print_history(&v.plan_review);
    if !v.unconfirmed_decisions.is_empty() {
        outln!("unconfirmed decisions (a review rated each superseded; the Director confirms):");
        for u in &v.unconfirmed_decisions {
            for l in u.lines() {
                outln!("  {l}");
            }
        }
    }
    for f in &v.suspect_steps {
        outln!(
            "suspect    step {} ({} {}, untrusted worker text): {}",
            f.step,
            f.role,
            f.dispatch_id,
            crate::design::escape(first_line(&f.evidence))
        );
    }
    if let Some(a) = &v.adjudication {
        crate::adjudicate::print_adjudication(a, &v.waivers);
    } else if !v.waivers.is_empty() {
        for r in &v.waivers {
            outln!(
                "waived     step {} ({}) in A-{}",
                r.step,
                crate::design::escape(r.reason.as_deref().unwrap_or(&r.status)),
                r.adjudication
            );
        }
    }
    if let Some(r) = &v.review {
        outln!(
            "review     {} at {} ({}){}",
            r.result,
            short(&r.head_sha),
            r.dispatch_id,
            base_text(r)
        );
        if let Ok(rep) = ReviewReport::from_stored_value(r.report.clone()) {
            let mut sorted: Vec<_> = rep.findings.iter().collect();
            sorted.sort_by_key(|f| f.severity);
            for f in sorted {
                outln!(
                    "  [{}] {} {} - {}",
                    ser(&f.severity),
                    ser(&f.area),
                    crate::design::escape_block(&f.location, "      "),
                    crate::design::escape_block(&f.summary, "      ")
                );
            }
            for d in &rep.decisions {
                outln!(
                    "  decision {} {} at {} - {}",
                    crate::design::escape(&d.id),
                    ser(&d.status),
                    crate::design::escape(&d.location),
                    crate::design::escape(first_line(&d.evidence))
                );
                if d.status == pipeline::DecisionStatus::Superseded {
                    let old = r
                        .old_quotes
                        .get(&d.id)
                        .map_or(crate::supersede::Old::Missing, |q| {
                            crate::supersede::Old::Found(q)
                        });
                    for l in crate::supersede::row_lines(d, old) {
                        outln!("      {l}");
                    }
                }
            }
        }
    }
    if let Some(r) = &v.validation {
        let on = match &v.plan {
            Some(p) if p.revision != r.plan_revision || p.amends.is_some() => {
                format!(" on r{}", r.plan_revision)
            }
            _ => String::new(),
        };
        outln!(
            "validation {} at {} ({}){on}{}",
            r.result,
            short(&r.head_sha),
            r.dispatch_id,
            base_text(r)
        );
        if !r.invalid_steps.is_empty() {
            let list: Vec<String> = r.invalid_steps.iter().map(usize::to_string).collect();
            let state = match &r.decision {
                None => "awaiting the user".to_owned(),
                Some(d) if d.decision == "accepted" => "accepted".to_owned(),
                Some(d) => format!(
                    "revision requested: {}",
                    crate::design::escape(d.note.as_deref().unwrap_or(""))
                ),
            };
            outln!("           step_invalid: {} ({state})", list.join(", "));
        }
        if let Ok(rep) = serde_json::from_value::<ValidationReport>(r.report.clone()) {
            let steps = r.plan_steps.as_slice();
            for s in &rep.steps {
                let text = steps.get(s.step - 1).map_or("", String::as_str);
                outln!(
                    "  {:>3} {:<4} {}",
                    s.step,
                    ser(&s.result),
                    crate::design::escape(text.lines().next().unwrap_or(""))
                );
                if s.result == StepOutcome::StepInvalid {
                    outln!(
                        "        evidence: {}",
                        crate::design::escape(first_line(&s.evidence))
                    );
                    if let Some(o) = &s.observed {
                        outln!("        observed: {}", crate::design::escape(first_line(o)));
                    }
                }
            }
        }
    }
}

pub(crate) fn first_line(s: &str) -> &str {
    s.trim().lines().next().unwrap_or("")
}

/// ` base <short sha> (<ref> at <time>)` for a verdict whose attempt recorded its base.
fn base_text(v: &VerdictView) -> String {
    match &v.base {
        Some(b) => format!(
            " base {} ({}{} at {})",
            short(&b.sha),
            if b.local { "local " } else { "" },
            b.refname,
            b.at
        ),
        None => String::new(),
    }
}

pub(crate) fn short(sha: &str) -> &str {
    &sha[..12.min(sha.len())]
}

/// `s` as one POSIX shell word.
pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A build task whose worktree is a fresh repo, with an approved plan and a running
    /// validator at HEAD. Returns the connection, the worktree and HEAD.
    fn validating(at_start: &[&str]) -> (Connection, tempfile::TempDir, String) {
        validating_with::<&str>(at_start, &[])
    }

    /// Like [`validating`], with `files` (path, content) committed alongside `.gitignore`.
    fn validating_with<P: AsRef<Path>>(
        at_start: &[&str],
        files: &[(P, &str)],
    ) -> (Connection, tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path();
        git_in(wt, &["init", "-q"]);
        std::fs::write(wt.join(".gitignore"), "notes/\ntarget/\n").unwrap();
        for (path, text) in files {
            if let Some(parent) = path.as_ref().parent() {
                std::fs::create_dir_all(wt.join(parent)).unwrap();
            }
            std::fs::write(wt.join(path), text).unwrap();
        }
        git_in(wt, &["--literal-pathspecs", "add", "-A"]);
        git_in(wt, &["commit", "-q", "-m", "init"]);
        let head = git_in(wt, &["rev-parse", "HEAD"]);
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind, branch, worktree)
             VALUES (1, 't', 'build', 'sr/t-1', ?1)",
            params![wt.to_str().unwrap()],
        )
        .unwrap();
        let ev = store::add_event(&conn, 1, None, "plan_submitted", "t", None, None).unwrap();
        conn.execute(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id)
             VALUES (1, 1, 'b', 's', '[\"a\"]', ?1)",
            params![ev],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plan_decision(plan_id, decision, actor, event_id)
             VALUES (1, 'approved', 'coordinator', ?1)",
            params![ev],
        )
        .unwrap();
        let json = serde_json::to_string(at_start).unwrap();
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, role, plan_id, head_sha,
                                 untracked_at_start)
             VALUES (1, 'ctx_v', 'validator', 1, ?1, ?2)",
            params![head, json],
        )
        .unwrap();
        (conn, dir, head)
    }

    fn submit(conn: &mut Connection, wt: &Path, head: &str) -> Result<String> {
        record_verdict(
            conn,
            &Submission {
                task_id: 1,
                attempt_id: 1,
                dispatch: "ctx_v",
                role: Role::Validator,
                plan_id: 1,
                head_sha: head,
                worktree: wt.to_str().unwrap(),
                pass: true,
                summary: "pass: 0 of 1 steps failed".into(),
                body: "{}",
                steps: Some((0, 0, 0)),
            },
        )
    }

    fn verdicts(conn: &Connection) -> i64 {
        conn.query_row("SELECT count(*) FROM verdict", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_rejection_recorded_after_the_early_checks_still_ends_the_attempt() {
        let (mut conn, dir, head) = validating(&[]);
        // A racing submit's rejection lands between this submit's early checks and its insert.
        store::add_event(&conn, 1, Some(1), "verdict_rejected", "sr", None, None).unwrap();
        let err = submit(&mut conn, dir.path(), &head).unwrap_err();
        assert!(
            format!("{err:#}").contains("had a verdict rejected"),
            "{err:#}"
        );
        assert_eq!(verdicts(&conn), 0);
    }

    fn events(conn: &Connection, kind: &str) -> i64 {
        conn.query_row(
            "SELECT count(*) FROM task_event WHERE kind = ?1",
            params![kind],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Runs every `git -C` command a refusal printed.
    fn run_printed_commands(msg: &str) {
        let cmds: Vec<&str> = msg
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("git -C") || l.starts_with("sr_p="))
            .collect();
        assert!(!cmds.is_empty(), "{msg}");
        for c in cmds {
            let out = std::process::Command::new("sh")
                .args(["-c", c])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{c}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    fn refusal(conn: &mut Connection, wt: &Path, head: &str) -> String {
        let err = format!("{:#}", submit(conn, wt, head).unwrap_err());
        assert!(err.contains("verdict refused"), "{err}");
        err
    }

    fn porcelain(wt: &Path) -> String {
        git_in(wt, &["status", "--porcelain", "--untracked-files=no"])
    }

    #[test]
    fn a_tracked_change_is_refused_without_ending_the_attempt() {
        let (mut conn, dir, head) = validating(&[]);
        let wt = dir.path();
        std::fs::write(wt.join(".gitignore"), "changed\n").unwrap();
        let err = refusal(&mut conn, wt, &head);
        assert!(err.contains("\".gitignore\""), "{err}");
        assert!(err.contains("restore --source=HEAD"), "{err}");
        assert_eq!(verdicts(&conn), 0);
        assert_eq!(events(&conn, "verdict_rejected"), 0);
        assert_eq!(events(&conn, "verdict_refused"), 1);
        run_printed_commands(&err);
        let summary = submit(&mut conn, wt, &head).unwrap();
        assert_eq!(verdicts(&conn), 1);
        assert!(
            summary.contains("recorded after 1 refused submit"),
            "{summary}"
        );
        assert!(summary.contains("\".gitignore\""), "{summary}");
    }

    #[test]
    fn a_staged_new_file_is_unstaged_not_deleted() {
        let (mut conn, dir, head) = validating(&[]);
        let wt = dir.path();
        std::fs::write(wt.join("added.rs"), "x").unwrap();
        git_in(wt, &["add", "added.rs"]);
        let err = refusal(&mut conn, wt, &head);
        assert!(err.contains("\"added.rs\" (staged, not in HEAD)"), "{err}");
        assert!(err.contains("rm --cached"), "{err}");
        assert!(!err.contains("restore --source"), "{err}");
        run_printed_commands(&err);
        assert!(wt.join("added.rs").is_file());
        let summary = submit(&mut conn, wt, &head).unwrap();
        assert!(
            summary.contains(r#"untracked files new since the validation started: "added.rs""#),
            "{summary}"
        );
    }

    #[test]
    fn a_deleted_and_a_renamed_file_are_both_restored() {
        let gone = "gone\n".repeat(20);
        let old = "old\n".repeat(20);
        let (mut conn, dir, head) = validating_with(&[], &[("gone.rs", &gone), ("old.rs", &old)]);
        let wt = dir.path();
        git_in(wt, &["rm", "-q", "gone.rs"]);
        git_in(wt, &["mv", "old.rs", "new.rs"]);
        let err = refusal(&mut conn, wt, &head);
        for p in ["gone.rs", "old.rs", "new.rs"] {
            assert!(err.contains(&format!("{p:?}")), "{p}: {err}");
        }
        run_printed_commands(&err);
        assert_eq!(porcelain(wt), "");
        assert!(wt.join("new.rs").is_file());
        submit(&mut conn, wt, &head).unwrap();
        assert_eq!(verdicts(&conn), 1);
    }

    #[test]
    fn refusal_commands_survive_odd_paths() {
        let (mut conn, dir, head) = validating_with(&[], &[("a b'c", "one")]);
        let wt = dir.path();
        std::fs::write(wt.join("a b'c"), "two").unwrap();
        let err = refusal(&mut conn, wt, &head);
        run_printed_commands(&err);
        assert_eq!(std::fs::read_to_string(wt.join("a b'c")).unwrap(), "one");
        submit(&mut conn, wt, &head).unwrap();
        assert_eq!(verdicts(&conn), 1);
    }

    /// The part of the next test that needs no such file.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_non_utf8_path_is_printed_byte_for_byte() {
        let name = b"bad\xff.rs".to_vec();
        let c = TrackedChanges {
            in_head: vec![name.clone()],
            new: vec![name.clone()],
        };
        let msg = refusal_message(&c, "/wt", &"a".repeat(40), Role::Validator);
        let cmds: Vec<&str> = msg
            .lines()
            .map(str::trim)
            .filter(|l| l.contains("git -C"))
            .collect();
        assert_eq!(cmds.len(), 2, "{msg}");
        for cmd in cmds {
            let script = format!("git() {{ for a; do :; done; printf %s \"$a\"; }}; {cmd}");
            let out = std::process::Command::new("sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert_eq!(out.stdout, name, "{cmd}");
        }
    }

    // APFS refuses a name that is not UTF-8.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_non_utf8_path_is_restored_by_the_printed_command() {
        let name = OsStr::from_bytes(b"bad\xff.rs");
        let (mut conn, dir, head) = validating_with(&[], &[(name, "one")]);
        let wt = dir.path();
        std::fs::write(wt.join(name), "two").unwrap();
        let err = refusal(&mut conn, wt, &head);
        assert!(
            !err.contains("not in HEAD") && !err.contains("rm --cached"),
            "{err}"
        );
        run_printed_commands(&err);
        assert_eq!(std::fs::read_to_string(wt.join(name)).unwrap(), "one");
        submit(&mut conn, wt, &head).unwrap();
        assert_eq!(verdicts(&conn), 1);
    }

    #[test]
    fn restore_commands_split_many_paths() {
        let pad = "p".repeat(90);
        let paths: Vec<Vec<u8>> = (0..1000)
            .map(|i| format!("dir/{pad}{i:04}").into_bytes())
            .collect();
        let c = TrackedChanges {
            in_head: paths[..600].to_vec(),
            new: paths[600..].to_vec(),
        };
        let msg = refusal_message(&c, "/wt", &"a".repeat(40), Role::Validator);
        let lines: Vec<&str> = msg.lines().filter(|l| l.contains("git -C")).collect();
        let restore: Vec<&&str> = lines.iter().filter(|l| l.contains(" restore ")).collect();
        let unstage: Vec<&&str> = lines
            .iter()
            .filter(|l| l.contains(" rm --cached "))
            .collect();
        assert!(restore.len() >= 3 && unstage.len() >= 2, "{}", lines.len());
        for l in &lines {
            assert!(l.len() <= RESTORE_LINE_BYTES + 200, "{}", l.len());
            assert!(l.matches("'dir/").count() <= RESTORE_LINE_PATHS);
        }
        for p in &paths {
            let quoted = format!("'{}'", String::from_utf8_lossy(p));
            assert_eq!(
                lines
                    .iter()
                    .map(|l| l.matches(&quoted).count())
                    .sum::<usize>(),
                1,
                "{quoted}"
            );
        }
        // A single path longer than the byte limit still gets a line of its own.
        let long = vec![b'x'; RESTORE_LINE_BYTES + 10];
        let lines = restore_lines("git", &[b"a".to_vec(), long.clone(), b"b".to_vec()]);
        assert_eq!(lines.len(), 3, "{}", lines.len());
        assert!(restore_lines("git", &[]).is_empty());
    }

    #[test]
    fn many_changed_files_are_restored_by_the_split_commands() {
        let files: Vec<(String, &str)> = (0..600).map(|i| (format!("f{i:04}.rs"), "one")).collect();
        let (mut conn, dir, head) = validating_with(&[], &files);
        let wt = dir.path();
        for (name, _) in &files {
            std::fs::write(wt.join(name), "two").unwrap();
        }
        let err = refusal(&mut conn, wt, &head);
        assert!(
            err.lines().filter(|l| l.contains(" restore ")).count() >= 3,
            "{err}"
        );
        run_printed_commands(&err);
        assert_eq!(porcelain(wt), "");
        submit(&mut conn, wt, &head).unwrap();
        assert_eq!(verdicts(&conn), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_non_utf8_name_ending_in_newline_is_restored() {
        let name = OsStr::from_bytes(b"bad\xff\n");
        let other = OsStr::from_bytes(b"plain\xfe.rs");
        let (mut conn, dir, head) = validating_with(&[], &[(name, "one"), (other, "one")]);
        let wt = dir.path();
        std::fs::write(wt.join(name), "two").unwrap();
        std::fs::write(wt.join(other), "two").unwrap();
        let new = OsStr::from_bytes(b"new\xfe\n");
        std::fs::write(wt.join(new), "fresh").unwrap();
        git_in(wt, &["--literal-pathspecs", "add", "-A"]);
        let err = refusal(&mut conn, wt, &head);
        assert!(err.contains("sr_p=\"$(printf '"), "{err}");
        assert!(err.contains("\"${sr_p%x}\""), "{err}");
        run_printed_commands(&err);
        assert_eq!(porcelain(wt), "");
        assert_eq!(std::fs::read_to_string(wt.join(name)).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(wt.join(other)).unwrap(), "one");
        // The staged new file is unstaged, not deleted.
        assert_eq!(std::fs::read_to_string(wt.join(new)).unwrap(), "fresh");
        submit(&mut conn, wt, &head).unwrap();
        assert_eq!(verdicts(&conn), 1);
    }

    #[test]
    fn refusal_commands_touch_only_a_glob_named_path() {
        let (mut conn, dir, head) =
            validating_with(&[], &[("src/*.rs", "star"), ("src/other.rs", "other")]);
        let wt = dir.path();
        std::fs::write(wt.join("src/*.rs"), "star changed").unwrap();
        let err = refusal(&mut conn, wt, &head);
        assert!(err.contains("--literal-pathspecs"), "{err}");
        assert!(!err.contains("src/other.rs"), "{err}");
        std::fs::write(wt.join("src/other.rs"), "other changed").unwrap();
        run_printed_commands(&err);
        assert_eq!(
            std::fs::read_to_string(wt.join("src/*.rs")).unwrap(),
            "star"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("src/other.rs")).unwrap(),
            "other changed"
        );
    }

    #[test]
    fn a_moved_head_is_still_rejected_and_ends_the_attempt() {
        let (mut conn, dir, head) = validating(&[]);
        let wt = dir.path();
        std::fs::write(wt.join("sneaky.rs"), "x").unwrap();
        git_in(wt, &["add", "sneaky.rs"]);
        git_in(wt, &["commit", "-q", "-m", "sneaky"]);
        let err = format!("{:#}", submit(&mut conn, wt, &head).unwrap_err());
        assert!(err.contains("verdict rejected"), "{err}");
        assert!(err.contains("HEAD moved"), "{err}");
        assert_eq!(events(&conn, "verdict_rejected"), 1);
        git_in(wt, &["reset", "-q", "--hard", &head]);
        let err = format!("{:#}", submit(&mut conn, wt, &head).unwrap_err());
        assert!(err.contains("had a verdict rejected"), "{err}");
        assert_eq!(verdicts(&conn), 0);
    }

    #[test]
    fn a_moved_head_with_tracked_changes_is_rejected_not_refused() {
        let (mut conn, dir, head) = validating(&[]);
        let wt = dir.path();
        std::fs::write(wt.join("sneaky.rs"), "x").unwrap();
        git_in(wt, &["add", "sneaky.rs"]);
        git_in(wt, &["commit", "-q", "-m", "sneaky"]);
        std::fs::write(wt.join(".gitignore"), "changed\n").unwrap();
        let err = format!("{:#}", submit(&mut conn, wt, &head).unwrap_err());
        assert!(err.contains("verdict rejected"), "{err}");
        assert!(err.contains("tracked files changed"), "{err}");
        assert_eq!(events(&conn, "verdict_rejected"), 1);
        assert_eq!(events(&conn, "verdict_refused"), 0);
    }

    #[test]
    fn a_clean_tree_records_without_a_refusal_note() {
        let (mut conn, dir, head) = validating(&[]);
        let summary = submit(&mut conn, dir.path(), &head).unwrap();
        assert!(!summary.contains("refused"), "{summary}");
        assert_eq!(events(&conn, "verdict_refused"), 0);
        assert_eq!(verdicts(&conn), 1);
    }

    #[test]
    fn a_second_verdict_for_the_attempt_is_refused_under_the_lock() {
        let (mut conn, dir, head) = validating(&[]);
        submit(&mut conn, dir.path(), &head).unwrap();
        let err = submit(&mut conn, dir.path(), &head).unwrap_err();
        assert!(format!("{err:#}").contains("already submitted"), "{err:#}");
        assert_eq!(verdicts(&conn), 1);
    }

    #[test]
    fn untracked_list_names_new_ignored_files_but_not_old_ones_or_build_output() {
        let (mut conn, dir, head) = validating(&["notes/old.txt"]);
        let wt = dir.path();
        std::fs::create_dir_all(wt.join("notes")).unwrap();
        std::fs::create_dir_all(wt.join("target/debug")).unwrap();
        std::fs::write(wt.join("notes/old.txt"), "x").unwrap();
        std::fs::write(wt.join("notes/conftest.py"), "x").unwrap();
        std::fs::write(wt.join("target/debug/out"), "x").unwrap();
        std::fs::write(wt.join("loose.txt"), "x").unwrap();
        std::fs::write(wt.join("notes/tsconfig.tsbuildinfo"), "x").unwrap();
        let summary = submit(&mut conn, wt, &head).unwrap();
        assert!(
            summary.ends_with(
                r#"(untracked files new since the validation started: "loose.txt", "notes/conftest.py")"#
            ),
            "{summary}"
        );
    }

    #[test]
    fn cache_files_are_rebuildable_for_the_untracked_list_only() {
        let (_conn, dir, _) = validating(&[]);
        let wt = dir.path();
        for p in [
            "tsconfig.tsbuildinfo",
            "packages/web/tsconfig.app.tsbuildinfo",
            "src/mod.pyc",
            ".eslintcache",
            ".DS_Store",
        ] {
            assert!(is_rebuildable(wt, p).unwrap(), "{p}");
        }
        for p in ["tsbuildinfo/", "notes/tsbuildinfo.md", "a.eslintcache.bak"] {
            assert!(!is_rebuildable(wt, p).unwrap(), "{p}");
        }
    }

    #[test]
    fn loose_snapshot_records_ignored_files_outside_build_output() {
        let (conn, dir, _) = validating(&[]);
        let wt = dir.path();
        std::fs::create_dir_all(wt.join("notes/deep")).unwrap();
        std::fs::create_dir_all(wt.join("target")).unwrap();
        std::fs::write(wt.join("notes/deep/a.py"), "x").unwrap();
        std::fs::write(wt.join("target/b"), "x").unwrap();
        let got: Vec<String> =
            serde_json::from_str(&loose_snapshot(&conn, 1, wt.to_str().unwrap()).unwrap()).unwrap();
        assert_eq!(got, ["notes/deep/a.py"]);
    }

    #[test]
    fn the_first_lean_dispatch_after_the_snapshot_is_not_a_new_untracked_file() {
        let (mut conn, dir, head) = validating(&[]);
        let wt = dir.path();
        let before = loose_snapshot(&conn, 1, wt.to_str().unwrap()).unwrap();
        assert_eq!(before, "[]");
        let out = lean::prepare(wt, &crate::config::Lean::default(), &[], &conn, 1);
        assert_eq!(out, lean::Outcome::Written);
        assert!(wt.join(".claude/settings.local.json").is_file());
        let summary = submit(&mut conn, wt, &head).unwrap();
        assert!(!summary.contains("untracked"), "{summary}");
    }

    #[test]
    fn a_re_review_is_any_review_after_a_reviewer_verdict_on_the_plan() {
        use crate::pipeline::{PlanFacts, RoleAttempt, VerdictFacts};
        let attempt = |role, verdict: Option<(bool, i64)>, start| RoleAttempt {
            id: start,
            role,
            start_event: start,
            verdict: verdict.map(|(pass, plan_id)| VerdictFacts {
                pass,
                plan_id,
                event_id: start + 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut f = PipelineFacts {
            plans: vec![PlanFacts {
                id: 1,
                revision: 1,
                event_id: 2,
                decision: Some((true, 3)),
                amends: None,
                review_required: false,
                auto: false,
                steps: Vec::new(),
            }],
            attempts: vec![attempt(Role::Builder, None, 4)],
            ..Default::default()
        };
        assert!(!is_re_review(&f), "no review yet");
        f.attempts.push(attempt(Role::Reviewer, None, 6));
        assert!(
            !is_re_review(&f),
            "a reviewer without a verdict is not a review"
        );
        f.attempts
            .push(attempt(Role::Reviewer, Some((false, 1)), 8));
        assert!(is_re_review(&f), "after a failed review");
        f.attempts.pop();
        f.attempts.push(attempt(Role::Reviewer, Some((true, 1)), 8));
        f.attempts
            .push(attempt(Role::Validator, Some((false, 1)), 10));
        assert!(is_re_review(&f), "after a passed review and a failed gate");
        f.attempts.retain(|a| a.role != Role::Reviewer);
        assert!(
            !is_re_review(&f),
            "a validator verdict alone is not a review"
        );
        f.attempts
            .push(attempt(Role::Reviewer, Some((false, 0)), 12));
        assert!(
            !is_re_review(&f),
            "a verdict on an older plan does not count"
        );
        f.plans.clear();
        assert!(!is_re_review(&f), "no approved plan");
    }

    #[test]
    fn base_names_that_are_not_branches_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [
            "-x",
            "--upload-pack=x",
            "a:b",
            "a..b",
            "",
            "a b",
            "@{-1}",
            "a/",
            "x.lock",
        ] {
            assert!(check_base_name(dir.path(), bad).is_err(), "{bad:?}");
        }
        for good in ["main", "release/1.2", "sr/t-3", "feature_x"] {
            check_base_name(dir.path(), good).unwrap();
        }
    }

    #[test]
    fn shell_quote_survives_quotes_and_metacharacters() {
        let text = "don't; $(echo injected) `id` \"x\"\nline 2 \\ '";
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s {}", shell_quote(text))])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), text);
    }
}
