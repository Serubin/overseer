//! Build and debug pipeline commands: plans, `sr task advance` and verdicts (D-14).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;

use crate::app::{
    self, CrossWorkspace, Ctx, Dispatch, Placement, check_workspace, record_cross, require_task,
    resolve_task,
};
use crate::pipeline::{
    self, MAX_FAILED_ROUNDS, MAX_PLAN_BYTES, PipelineFacts, ReviewReport, Role, Stage,
    ValidationReport,
};
use crate::status::{self, Status};
use crate::{git, sha256, spec, store};

const SHA_PREFIX_MIN: usize = 12;

// ---- task and plan rows -------------------------------------------------------------------

pub(crate) struct TaskRow {
    pub id: i64,
    pub task_ref: String,
    pub title: String,
    pub kind: String,
    pub brief: String,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub run_id: Option<String>,
    pub remote: Option<String>,
    pub default_base: String,
}

pub(crate) fn load_task(conn: &Connection, id: i64) -> Result<TaskRow> {
    Ok(conn.query_row(
        "SELECT t.title, t.kind, t.brief, t.worktree, t.branch, w.orca_run_id, r.remote,
                r.default_base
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
                default_base: r.get(7)?,
            })
        },
    )?)
}

impl TaskRow {
    fn worktree(&self) -> Result<&str> {
        self.worktree
            .as_deref()
            .filter(|w| Path::new(w).is_dir())
            .with_context(|| format!("{} has no worktree on disk", self.task_ref))
    }

    fn run_id(&self) -> Result<&str> {
        self.run_id
            .as_deref()
            .context("workspace has no Orca run; rerun `sr init`")
    }

    fn info<'a>(&'a self, worktree: &'a str) -> spec::TaskInfo<'a> {
        spec::TaskInfo {
            task_ref: &self.task_ref,
            title: &self.title,
            kind: &self.kind,
            worktree,
            branch: self.branch.as_deref().unwrap_or("-"),
            brief: &self.brief,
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
}

impl PlanRow {
    fn info(&self) -> spec::PlanInfo<'_> {
        spec::PlanInfo {
            rev: self.revision,
            sha: &self.sha256,
            body: &self.body,
        }
    }
}

/// The task's plan at `rev`, else its latest revision.
pub(crate) fn plan_row(
    conn: &Connection,
    task_id: i64,
    rev: Option<i64>,
) -> Result<Option<PlanRow>> {
    let row = conn
        .query_row(
            "SELECT p.id, p.revision, p.sha256, p.steps, p.body, p.attempt_id, p.event_id,
                    p.submitted_at, d.decision, d.note, d.actor, d.decided_at
             FROM plan p LEFT JOIN plan_decision d ON d.plan_id = p.id
             WHERE p.task_id = ?1 AND (?2 IS NULL OR p.revision = ?2)
             ORDER BY p.revision DESC LIMIT 1",
            params![task_id, rev],
            |r| {
                let steps: String = r.get(3)?;
                let decision: Option<String> = r.get(8)?;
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
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn approved_plan(conn: &Connection, task_id: i64) -> Result<PlanRow> {
    plan_row(conn, task_id, None)?
        .filter(|p| {
            p.decision
                .as_ref()
                .is_some_and(|d| d.decision == "approved")
        })
        .context("the task has no approved plan")
}

fn require_pipeline(t: &TaskRow) -> Result<()> {
    if !pipeline::is_pipeline_kind(&t.kind) {
        bail!(
            "{} is a {} task; only build and debug tasks have the plan, review and validation pipeline",
            t.task_ref,
            t.kind
        );
    }
    Ok(())
}

fn require_open(conn: &Connection, t: &TaskRow) -> Result<()> {
    let st = status::task_status(conn, t.id)?;
    if matches!(st, Status::Done | Status::Canceled) {
        bail!("{} is {st}", t.task_ref);
    }
    Ok(())
}

/// Why the caller looks like a worker, if it does.
fn worker_context(conn: &Connection) -> Result<Option<String>> {
    worker_context_at(conn, &app::cwd_top()?)
}

/// Why a command run from `cwd_top` looks like a worker: `SR_TASK`, a cwd or Orca worktree
/// (`$ORCA_WORKTREE_ID`) that is a task worktree, or an Orca terminal an attempt ran in.
pub(crate) fn worker_context_at(conn: &Connection, cwd_top: &str) -> Result<Option<String>> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(t) = env("SR_TASK") {
        return Ok(Some(format!("SR_TASK={t} is set")));
    }
    if let Some(t) = task_at_worktree(conn, cwd_top)? {
        return Ok(Some(format!("{cwd_top} is the worktree of T-{t}")));
    }
    if let Some(id) = env("ORCA_WORKTREE_ID") {
        let path = id.split_once("::").map_or(id.as_str(), |(_, p)| p);
        if let Some(t) = task_at_worktree(conn, path)? {
            return Ok(Some(format!(
                "ORCA_WORKTREE_ID names {path}, the worktree of T-{t}"
            )));
        }
    }
    if let Some(term) = env("ORCA_TERMINAL_HANDLE") {
        let task: Option<i64> = conn
            .query_row(
                "SELECT task_id FROM attempt WHERE terminal = ?1 LIMIT 1",
                params![term],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(t) = task {
            return Ok(Some(format!(
                "ORCA_TERMINAL_HANDLE={term} is a worker terminal of T-{t}"
            )));
        }
    }
    Ok(None)
}

/// The task whose worktree is `path`, compared after resolving symlinks on both sides.
fn task_at_worktree(conn: &Connection, path: &str) -> Result<Option<i64>> {
    let real = |p: &str| std::fs::canonicalize(p).ok();
    let want = real(path);
    let mut stmt =
        conn.prepare_cached("SELECT id, worktree FROM task WHERE worktree IS NOT NULL")?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .find(|(_, wt)| wt == path || (want.is_some() && real(wt) == want))
        .map(|(id, _)| id))
}

fn read_input(path: &Path, limit: usize, what: &str) -> Result<String> {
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

fn head(worktree: &str) -> Result<String> {
    git::run(Path::new(worktree), &["rev-parse", "HEAD"])
}

/// Porcelain lines for tracked changes, and for untracked files that no ignore rule covers.
fn changes(worktree: &str) -> Result<(Vec<String>, Vec<String>)> {
    let out = git::run(Path::new(worktree), &["status", "--porcelain"])?;
    let (untracked, tracked): (Vec<String>, Vec<String>) = out
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .partition(|l| l.starts_with("??"));
    Ok((tracked, untracked))
}

/// Every untracked path no ignore rule covers, one per file rather than per directory.
fn untracked_files(worktree: &str) -> Result<Vec<String>> {
    let out = git::run(
        Path::new(worktree),
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    Ok(out
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect())
}

fn require_clean(t: &TaskRow, worktree: &str, before: &str) -> Result<()> {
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
    Ok(())
}

fn trunk_base(t: &TaskRow, worktree: &str) -> Result<String> {
    let trunk = if t.remote.is_some() {
        format!("origin/{}", t.default_base)
    } else {
        t.default_base.clone()
    };
    git::run(Path::new(worktree), &["merge-base", "HEAD", &trunk])
        .with_context(|| format!("finding where {} left {trunk}", t.task_ref))
}

// ---- plan commands ------------------------------------------------------------------------

pub fn plan_submit(ctx: &mut Ctx, file: &Path) -> Result<()> {
    ctx.ingest();
    let (id, implicit) = resolve_task(&ctx.conn, None)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        &ctx.conn,
        id,
        &CrossWorkspace {
            action: "plan submit",
            confirm: None,
            implicit,
        },
    )?;
    let t = load_task(&ctx.conn, id)?;
    require_pipeline(&t)?;
    require_open(&ctx.conn, &t)?;
    let body = read_input(file, MAX_PLAN_BYTES, "plan")?;
    let steps = pipeline::validation_steps(&body)?;
    let sha = sha256::hex(body.as_bytes());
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
    let rev: i64 = tx.query_row(
        "SELECT coalesce(max(revision), 0) + 1 FROM plan WHERE task_id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    let ev = store::add_event(
        &tx,
        id,
        builder,
        "plan_submitted",
        "worker",
        Some(&format!(
            "r{rev} sha256 {}: {} validation steps",
            &sha[..SHA_PREFIX_MIN],
            steps.len()
        )),
        None,
    )?;
    tx.execute(
        "INSERT INTO plan(task_id, revision, body, sha256, steps, attempt_id, event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            id,
            rev,
            body,
            sha,
            serde_json::to_string(&steps)?,
            builder,
            ev
        ],
    )?;
    let open: Vec<i64> = tx
        .prepare(
            "SELECT id FROM wait WHERE task_id = ?1 AND kind = 'plan_approval' AND closed_at IS NULL",
        )?
        .query_map(params![id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for w in open {
        store::close_wait(&tx, w, &format!("superseded by r{rev}"), "sr")?;
    }
    store::open_wait(
        &tx,
        id,
        "plan_approval",
        &format!("plan r{rev}"),
        builder,
        None,
        "sr",
    )?;
    tx.commit()?;
    println!("{} plan r{rev} sha256 {sha}", t.task_ref);
    println!("{} validation steps", steps.len());
    println!(
        "Now ask the coordinator for approval with `orca orchestration ask`, naming r{rev} and \
         sha256 {}, and end your turn.",
        &sha[..SHA_PREFIX_MIN]
    );
    Ok(())
}

fn decision_line(p: &PlanRow) -> String {
    match &p.decision {
        None => "awaiting the user's approval".to_owned(),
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

pub fn plan_status(ctx: &mut Ctx, task: Option<&str>) -> Result<()> {
    ctx.ingest();
    let (id, _) = resolve_task(&ctx.conn, task)?;
    require_task(&ctx.conn, id)?;
    let t = load_task(&ctx.conn, id)?;
    require_pipeline(&t)?;
    match plan_row(&ctx.conn, id, None)? {
        None => println!("{}: no plan submitted yet", t.task_ref),
        Some(p) => {
            println!("{} plan r{} sha256 {}", t.task_ref, p.revision, p.sha256);
            println!("{}", decision_line(&p));
        }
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
    require_pipeline(&t)?;
    let p = plan_row(&ctx.conn, id, rev)?.with_context(|| match rev {
        Some(r) => format!("{} has no plan r{r}", t.task_ref),
        None => format!("{} has no plan yet", t.task_ref),
    })?;
    let latest = plan_row(&ctx.conn, id, None)?.map_or(p.revision, |l| l.revision);
    if json {
        let mut v = serde_json::to_value(&p)?;
        v["task"] = Value::from(t.task_ref.clone());
        v["latest_revision"] = Value::from(latest);
        if !summary {
            v["body"] = Value::from(p.body.clone());
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    println!("{} plan r{} (latest r{latest})", t.task_ref, p.revision);
    println!("sha256    {}", p.sha256);
    println!("submitted {}", p.submitted_at);
    println!("decision  {}", decision_line(&p));
    println!("\nVALIDATION steps ({}):", p.steps.len());
    for (i, s) in p.steps.iter().enumerate() {
        let mut lines = s.lines();
        println!("{:>3}. {}", i + 1, lines.next().unwrap_or(""));
        for l in lines {
            println!("     {l}");
        }
    }
    if !summary {
        println!("\n----- plan r{} -----\n{}", p.revision, p.body.trim_end());
    }
    Ok(())
}

pub fn plan_decide(
    ctx: &mut Ctx,
    task: &str,
    rev: i64,
    sha: &str,
    approve: bool,
    note: Option<&str>,
    confirm: Option<&str>,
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
             coordinator from its own workspace; a worker never decides its own plan"
        );
    }
    let id = store::parse_task_id(task)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        &ctx.conn,
        id,
        &CrossWorkspace {
            action,
            confirm,
            implicit: false,
        },
    )?;
    let t = load_task(&ctx.conn, id)?;
    require_pipeline(&t)?;
    require_open(&ctx.conn, &t)?;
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
    if !approve && note.is_none() {
        bail!("say which changes the user wants");
    }
    let short = &p.sha256[..SHA_PREFIX_MIN];
    let (kind, decision) = if approve {
        ("plan_approved", "approved")
    } else {
        ("plan_changes_requested", "changes_requested")
    };
    let tx = ctx.conn.transaction()?;
    record_cross(&tx, id, "coordinator", cross)?;
    let body = match note {
        Some(n) => format!("r{rev} sha256 {short}: {n}"),
        None => format!("r{rev} sha256 {short}"),
    };
    let ev = store::add_event(&tx, id, None, kind, "coordinator", Some(&body), None)?;
    tx.execute(
        "INSERT INTO plan_decision(plan_id, decision, note, actor, event_id)
         VALUES (?1, ?2, ?3, 'coordinator', ?4)",
        params![p.id, decision, note, ev],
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
    tx.commit()?;
    println!("{} plan r{rev} {}", t.task_ref, decision.replace('_', " "));

    let text = if approve {
        format!(
            "Plan revision {rev} (sha256 {short}) approved by the user. Run \"sr plan status\" \
             to confirm, then build it."
        )
    } else {
        format!(
            "Plan revision {rev} (sha256 {short}): the user requested changes. Revise the plan \
             and resubmit it with \"sr plan submit\", then ask again. Requested changes: {}",
            note.unwrap_or("")
        )
    };
    match open_plan_question(&ctx.conn, &p)? {
        Some((qid, msg)) => {
            let mut cmd = vec![
                "orchestration",
                "reply",
                "--id",
                msg.as_str(),
                "--body",
                text.as_str(),
                "--json",
            ];
            if let Some(r) = t.run_id.as_deref() {
                cmd.extend(["--run", r]);
            }
            match ctx.orca.run(&cmd) {
                Ok(_) => {
                    store::record_answer(&ctx.conn, qid, &text, "coordinator")?;
                    println!("relayed to the builder as the answer to Q-{qid}");
                }
                Err(e) => {
                    eprintln!(
                        "sr: warning: the decision is recorded, but relaying it to the builder \
                         failed: {e:#}\nRelay it with: sr answer Q-{qid} {}",
                        shell_quote(&text)
                    );
                }
            }
        }
        None if approve => println!(
            "No builder is waiting on this plan; `sr task advance {}` starts the build.",
            t.task_ref
        ),
        None => println!(
            "No builder is waiting on this plan; `sr task start {}` restarts the builder to revise it.",
            t.task_ref
        ),
    }
    Ok(())
}

/// The builder's open question asked after it submitted `p`, while it still runs.
fn open_plan_question(conn: &Connection, p: &PlanRow) -> Result<Option<(i64, String)>> {
    let Some(aid) = p.attempt_id else {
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
            "SELECT q.id, q.orca_message_id FROM question q
             WHERE q.attempt_id = ?1 AND q.kind = 'question' AND q.answer IS NULL
               AND q.orca_message_id IS NOT NULL
               AND EXISTS (SELECT 1 FROM task_event e WHERE e.attempt_id = q.attempt_id
                           AND e.kind = 'question' AND e.orca_message_id = q.orca_message_id
                           AND e.id > ?2)
             ORDER BY q.id DESC LIMIT 1",
            params![aid, p.event_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

// ---- advance ------------------------------------------------------------------------------

pub struct AdvanceArgs<'a> {
    pub agent: &'a str,
    pub allow_another_round: bool,
    pub confirm: Option<&'a str>,
}

pub fn task_advance(ctx: &mut Ctx, task: &str, args: AdvanceArgs<'_>) -> Result<()> {
    ctx.ingest();
    let id = store::parse_task_id(task)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        &ctx.conn,
        id,
        &CrossWorkspace {
            action: "task advance",
            confirm: args.confirm,
            implicit: false,
        },
    )?;
    let t = load_task(&ctx.conn, id)?;
    require_pipeline(&t)?;
    require_open(&ctx.conn, &t)?;
    record_cross(&ctx.conn, id, "coordinator", cross)?;
    advance(ctx, &t, args.agent, args.allow_another_round)
}

pub(crate) fn advance(
    ctx: &mut Ctx,
    t: &TaskRow,
    agent: &str,
    allow_another_round: bool,
) -> Result<()> {
    let mut facts = pipeline::load(&ctx.conn, t.id)?;
    let mut stage = pipeline::derive_stage(&facts);
    if allow_another_round {
        if !matches!(stage, Some(Stage::StuckRoundLimit | Stage::StuckNoVerdict)) {
            bail!(
                "--allow-another-round is only for a task at its round limit; {} is at stage {}",
                t.task_ref,
                stage.map_or("-", Stage::as_str)
            );
        }
        store::add_event(
            &ctx.conn,
            t.id,
            None,
            "round_limit_override",
            "coordinator",
            Some(&format!(
                "the user allowed another round at {}",
                stage.map_or("-", Stage::as_str)
            )),
            None,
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
    let st = status::task_status(&ctx.conn, t.id)?;
    if st == Status::Waiting && stage != Stage::PlanApproval {
        bail!(
            "{} is waiting ({}); answer that first",
            t.task_ref,
            open_wait_kinds(&ctx.conn, t.id)?.join(", ")
        );
    }
    match stage {
        Stage::AwaitingBuild => start_builder(ctx, t, &facts, agent, None),
        Stage::AwaitingReview | Stage::ReviewIncomplete => start_reviewer(ctx, t, &facts, agent),
        Stage::AwaitingValidation | Stage::ValidationIncomplete => {
            start_validator(ctx, t, &facts, agent)
        }
        Stage::ReviewFailed => start_builder(ctx, t, &facts, agent, Some(false)),
        Stage::ValidationFailed => start_builder(ctx, t, &facts, agent, Some(true)),
        Stage::Ready => {
            match check_ready_head(&ctx.conn, t.id)? {
                Some(moved) => println!(
                    "{}: {moved}; run `sr task advance {}` again to review it",
                    t.task_ref, t.task_ref
                ),
                None => println!(
                    "{} is ready: review and validation passed at its current HEAD. Ask the user about push and PR.",
                    t.task_ref
                ),
            }
            Ok(())
        }
        Stage::StuckRoundLimit | Stage::StuckNoVerdict => bail!(
            "{} is at its limit ({}). Show the user the findings history (`sr task show {}`) \
             and ask; if they want another round, rerun with --allow-another-round",
            t.task_ref,
            stage.label(),
            t.task_ref
        ),
        other => bail!(
            "nothing to advance: {} is at stage {other}. {}",
            t.task_ref,
            next_action(&ctx.conn, t, &facts, other)?
        ),
    }
}

fn open_wait_kinds(conn: &Connection, id: i64) -> Result<Vec<String>> {
    Ok(conn
        .prepare("SELECT kind FROM wait WHERE task_id = ?1 AND closed_at IS NULL ORDER BY id")?
        .query_map(params![id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn spec_path(ctx: &Ctx, t: &TaskRow, spec: &str) -> Result<PathBuf> {
    app::write_spec(&ctx.data_dir(), &t.task_ref, spec)
}

fn rounds(facts: &PipelineFacts, role: Role) -> usize {
    let Some(plan) = facts.approved_plan() else {
        return 0;
    };
    facts
        .attempts
        .iter()
        .filter(|a| a.role == role)
        .filter_map(|a| a.verdict.as_ref())
        .filter(|v| v.plan_id == plan.id)
        .count()
}

/// Starts the builder on the approved plan: the build itself (`findings` None), or a fix for
/// the latest review (`Some(false)`) or validation (`Some(true)`) verdict.
fn start_builder(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &PipelineFacts,
    agent: &str,
    findings: Option<bool>,
) -> Result<()> {
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    let plan = approved_plan(&ctx.conn, t.id)?;
    let spec_text = match findings {
        None => spec::render_builder_build(&t.info(&worktree), &plan.info())?,
        Some(validation) => {
            let last = facts.attempts.last().context("no verdict to send")?;
            let text = findings_text(&ctx.conn, last.id)?;
            spec::render_builder_followup(&t.info(&worktree), &plan.info(), validation, &text)?
        }
    };
    let path = spec_path(ctx, t, &spec_text)?;
    let title = match findings {
        None => format!("{}: build r{}", t.task_ref, plan.revision),
        Some(false) => format!("{}: fix review findings", t.task_ref),
        Some(true) => format!("{}: fix validation failures", t.task_ref),
    };
    let terminal: Option<String> = ctx
        .conn
        .query_row(
            "SELECT terminal FROM attempt WHERE task_id = ?1 AND coalesce(role, 'builder') = 'builder'
               AND terminal IS NOT NULL ORDER BY id DESC LIMIT 1",
            params![t.id],
            |r| r.get(0),
        )
        .optional()?;
    let mut d = Dispatch {
        task_id: t.id,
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
        base_sha: None,
        head_sha: None,
    };
    let mut how = "a fresh builder".to_owned();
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
                    eprintln!("sr: {note}");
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
                    app::dispatch_worker(ctx, &d)?
                }
            }
        }
        None => app::dispatch_worker(ctx, &d)?,
    };
    if let Some(validation) = findings {
        store::add_event(
            &ctx.conn,
            t.id,
            Some(started.attempt_id),
            "findings_sent",
            "sr",
            Some(&format!(
                "{} findings sent to {} via {how}",
                if validation { "validation" } else { "review" },
                started.dispatch_id
            )),
            None,
        )?;
    }
    println!(
        "{} {} ({how}): {}",
        t.task_ref,
        match findings {
            None => format!("build of plan r{} started", plan.revision),
            Some(false) => "review findings sent to the builder".to_owned(),
            Some(true) => "validation results sent to the builder".to_owned(),
        },
        started.dispatch_id
    );
    Ok(())
}

fn start_reviewer(ctx: &mut Ctx, t: &TaskRow, facts: &PipelineFacts, agent: &str) -> Result<()> {
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    require_clean(t, &worktree, "review")?;
    let plan = approved_plan(&ctx.conn, t.id)?;
    let head = head(&worktree)?;
    let base = trunk_base(t, &worktree)?;
    let round = rounds(facts, Role::Reviewer) + 1;
    let spec_text = spec::render_reviewer(&t.info(&worktree), &plan.info(), round, &base, &head)?;
    let path = spec_path(ctx, t, &spec_text)?;
    let started = app::dispatch_worker(
        ctx,
        &Dispatch {
            task_id: t.id,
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
            base_sha: Some(&base),
            head_sha: Some(&head),
        },
    )?;
    println!(
        "{} review round {round} started at {}: {}",
        t.task_ref,
        &head[..12.min(head.len())],
        started.dispatch_id
    );
    Ok(())
}

fn start_validator(ctx: &mut Ctx, t: &TaskRow, facts: &PipelineFacts, agent: &str) -> Result<()> {
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    require_clean(t, &worktree, "validation")?;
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
    let head = head(&worktree)?;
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
    let round = rounds(facts, Role::Validator) + 1;
    let spec_text = spec::render_validator(&t.info(&worktree), &plan.info(), &plan.steps, &head)?;
    let path = spec_path(ctx, t, &spec_text)?;
    let started = app::dispatch_worker(
        ctx,
        &Dispatch {
            task_id: t.id,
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
            base_sha: None,
            head_sha: Some(&head),
        },
    )?;
    println!(
        "{} validation gate started at {} ({} steps): {}",
        t.task_ref,
        &head[..12.min(head.len())],
        plan.steps.len(),
        started.dispatch_id
    );
    Ok(())
}

/// The verdict of `attempt_id` as text for the builder.
fn findings_text(conn: &Connection, attempt_id: i64) -> Result<String> {
    let (role, body, head, plan_id): (String, String, String, i64) = conn.query_row(
        "SELECT role, body, head_sha, plan_id FROM verdict WHERE attempt_id = ?1",
        params![attempt_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let mut out = String::new();
    if role == "reviewer" {
        let r: ReviewReport = serde_json::from_str(&body)?;
        out.push_str(&format!(
            "Review of {head}: failed, {} blocking and {} minor finding(s).\n",
            r.blocking(),
            r.findings.len() - r.blocking()
        ));
        let mut sorted: Vec<_> = r.findings.iter().collect();
        sorted.sort_by_key(|f| f.severity != pipeline::Severity::Blocking);
        for (i, f) in sorted.iter().enumerate() {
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
    } else {
        let r: ValidationReport = serde_json::from_str(&body)?;
        let steps: String = conn.query_row(
            "SELECT steps FROM plan WHERE id = ?1",
            params![plan_id],
            |r| r.get(0),
        )?;
        let steps: Vec<String> = serde_json::from_str(&steps)?;
        out.push_str(&format!(
            "Validation gate at {head}: {} of {} step(s) failed.\n",
            r.failed(),
            r.steps.len()
        ));
        for s in &r.steps {
            let text = steps.get(s.step - 1).map_or("", String::as_str);
            out.push_str(&format!(
                "\nStep {} ({}): {}\n",
                s.step,
                ser(&s.result),
                text.lines().next().unwrap_or("")
            ));
            if !s.evidence.trim().is_empty() {
                for l in s.evidence.trim().lines() {
                    out.push_str(&format!("   {l}\n"));
                }
            }
        }
    }
    Ok(out)
}

fn ser<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// At `ready`, records `head_moved` when the worktree's HEAD is no longer the validated commit.
pub(crate) fn check_ready_head(conn: &Connection, id: i64) -> Result<Option<String>> {
    let facts = pipeline::load(conn, id)?;
    if pipeline::derive_stage(&facts) != Some(Stage::Ready) {
        return Ok(None);
    }
    let t = load_task(conn, id)?;
    let Ok(worktree) = t.worktree() else {
        return Ok(None);
    };
    let Some(last) = facts.attempts.last() else {
        return Ok(None);
    };
    let validated: String = conn.query_row(
        "SELECT head_sha FROM verdict WHERE attempt_id = ?1",
        params![last.id],
        |r| r.get(0),
    )?;
    let now = head(worktree)?;
    if now == validated {
        return Ok(None);
    }
    let msg = format!("HEAD moved from the validated {validated} to {now}; it is no longer ready");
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
    let what = if role == Role::Reviewer {
        "review"
    } else {
        "validation"
    };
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
    let exists: bool = ctx.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM verdict WHERE attempt_id = ?1)",
        params![aid],
        |r| r.get(0),
    )?;
    if exists {
        bail!("dispatch {dispatch} already submitted its verdict");
    }
    let rejected: bool = ctx.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_event WHERE attempt_id = ?1 AND kind = 'verdict_rejected')",
        params![aid],
        |r| r.get(0),
    )?;
    if rejected {
        bail!(
            "dispatch {dispatch} had a verdict rejected, so this {what} attempt has ended without \
             a verdict; report with worker_done and `sr task advance` starts a fresh {}",
            role.as_str()
        );
    }
    let (plan_id, head_sha) = plan_id
        .zip(head_sha)
        .context("internal: this attempt has no plan or commit to judge")?;
    let t = load_task(&ctx.conn, task_id)?;
    let current = approved_plan(&ctx.conn, task_id)?;
    if current.id != plan_id {
        bail!(
            "{} plan changed since this {what} started (now r{}); this verdict is void",
            t.task_ref,
            current.revision
        );
    }
    let raw = read_input(file, pipeline::MAX_REPORT_BYTES, "report")?;
    let (pass, summary, body) = if role == Role::Reviewer {
        let r = pipeline::parse_review(&raw)?;
        let s = format!(
            "{}: {} blocking, {} minor",
            if r.pass() { "pass" } else { "fail" },
            r.blocking(),
            r.findings.len() - r.blocking()
        );
        (r.pass(), s, serde_json::to_string(&r)?)
    } else {
        let r = pipeline::parse_validation(&raw, current.steps.len())?;
        let s = format!(
            "{}: {} of {} steps failed",
            if r.pass() { "pass" } else { "fail" },
            r.failed(),
            r.steps.len()
        );
        (r.pass(), s, serde_json::to_string(&r)?)
    };
    let worktree = t.worktree()?;
    let now = head(worktree)?;
    let (tracked, _) = changes(worktree)?;
    if now != head_sha || !tracked.is_empty() {
        let mut why = Vec::new();
        if now != head_sha {
            why.push(format!("HEAD moved from {head_sha} to {now}"));
        }
        if !tracked.is_empty() {
            why.push(format!("tracked files changed: {}", tracked.join("; ")));
        }
        let why = why.join("; ");
        store::add_event(
            &ctx.conn,
            task_id,
            Some(aid),
            "verdict_rejected",
            "sr",
            Some(&format!("{what} verdict from {dispatch} rejected: {why}")),
            None,
        )?;
        bail!(
            "verdict rejected: {why}. A {} never changes the code; this {what} attempt has ended \
             without a verdict, so report with worker_done",
            role.as_str()
        );
    }
    let mut summary = summary;
    let untracked = untracked_files(worktree)?;
    if !untracked.is_empty() {
        const SHOWN: usize = 20;
        let mut list: Vec<String> = untracked
            .iter()
            .take(SHOWN)
            .map(|p| format!("{p:?}"))
            .collect();
        if untracked.len() > SHOWN {
            list.push(format!("and {} more", untracked.len() - SHOWN));
        }
        summary.push_str(&format!(
            " (untracked files not ignored: {})",
            list.join(", ")
        ));
    }
    let tx = ctx.conn.transaction()?;
    let ev = store::add_event(
        &tx,
        task_id,
        Some(aid),
        if role == Role::Reviewer {
            "review_verdict"
        } else {
            "validation_verdict"
        },
        "worker",
        Some(&summary),
        None,
    )?;
    tx.execute(
        "INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body, event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            task_id,
            aid,
            role.as_str(),
            plan_id,
            if pass { "pass" } else { "fail" },
            head_sha,
            body,
            ev
        ],
    )?;
    tx.commit()?;
    println!("{} {what} verdict recorded: {summary}", t.task_ref);
    println!("Now report with `orca orchestration send --type worker_done`.");
    Ok(())
}

// ---- show ---------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct VerdictView {
    pub dispatch_id: String,
    pub result: String,
    pub head_sha: String,
    pub submitted_at: String,
    pub report: Value,
}

#[derive(Debug, Serialize)]
pub struct PipelineView {
    pub stage: Option<Stage>,
    pub next: String,
    pub plan: Option<PlanRow>,
    pub failed_rounds: usize,
    pub max_failed_rounds: usize,
    pub review: Option<VerdictView>,
    pub validation: Option<VerdictView>,
}

fn latest_verdict(conn: &Connection, task_id: i64, role: &str) -> Result<Option<VerdictView>> {
    Ok(conn
        .query_row(
            "SELECT a.orca_dispatch_id, v.result, v.head_sha, v.submitted_at, v.body
             FROM verdict v JOIN attempt a ON a.id = v.attempt_id
             WHERE v.task_id = ?1 AND v.role = ?2 ORDER BY v.id DESC LIMIT 1",
            params![task_id, role],
            |r| {
                let body: String = r.get(4)?;
                Ok(VerdictView {
                    dispatch_id: r.get(0)?,
                    result: r.get(1)?,
                    head_sha: r.get(2)?,
                    submitted_at: r.get(3)?,
                    report: serde_json::from_str(&body).unwrap_or(Value::Null),
                })
            },
        )
        .optional()?)
}

fn next_action(
    conn: &Connection,
    t: &TaskRow,
    facts: &PipelineFacts,
    stage: Stage,
) -> Result<String> {
    let r = &t.task_ref;
    let plan = plan_row(conn, t.id, None)?;
    let builder_running = facts
        .attempts
        .iter()
        .any(|a| a.role == Role::Builder && a.facts.is_running());
    Ok(match stage {
        Stage::Planning => "the builder is writing its plan".to_owned(),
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
        Stage::PlanChanges if builder_running => "the builder is revising its plan".to_owned(),
        Stage::PlanChanges => {
            format!("`sr task start {r}` restarts the builder to revise its plan")
        }
        Stage::AwaitingBuild => format!("`sr task advance {r}` starts the build"),
        Stage::Building => "the builder is building".to_owned(),
        Stage::AwaitingReview => format!(
            "`sr task advance {r}` starts review round {}",
            rounds(facts, Role::Reviewer) + 1
        ),
        Stage::Reviewing => "the reviewer is reviewing".to_owned(),
        Stage::ReviewFailed => {
            format!("`sr task advance {r}` sends the review findings to the builder")
        }
        Stage::ReviewIncomplete => format!(
            "the last reviewer ended without a verdict; `sr task advance {r}` starts a fresh one"
        ),
        Stage::AwaitingValidation => format!("`sr task advance {r}` starts the validation gate"),
        Stage::Validating => "the validator is running the gate".to_owned(),
        Stage::ValidationFailed => {
            format!("`sr task advance {r}` sends the failed steps to the builder")
        }
        Stage::ValidationIncomplete => format!(
            "the last validator ended without a verdict; `sr task advance {r}` starts a fresh one"
        ),
        Stage::Ready => {
            "show the user the verdicts and ask whether to push and open the PR".to_owned()
        }
        Stage::StuckNoPlan => format!(
            "the builder finished without a plan; `sr task start {r}` restarts it to write one"
        ),
        Stage::StuckRoundLimit | Stage::StuckNoVerdict => format!(
            "show the user the findings history and ask; `sr task advance {r} --allow-another-round` \
             if they want another round, else cancel"
        ),
    })
}

/// The pipeline block of `sr task show`; `None` for misc tasks. Records `head_moved` first.
pub fn pipeline_view(conn: &Connection, id: i64) -> Result<Option<PipelineView>> {
    let t = load_task(conn, id)?;
    if !pipeline::is_pipeline_kind(&t.kind) {
        return Ok(None);
    }
    if let Err(e) = check_ready_head(conn, id) {
        eprintln!("sr: warning: could not check {}'s HEAD: {e:#}", t.task_ref);
    }
    let facts = pipeline::load(conn, id)?;
    let stage = pipeline::derive_stage(&facts);
    let next = match stage {
        Some(s) => next_action(conn, &t, &facts, s)?,
        None => format!(
            "`sr task start {}` starts or retries the builder",
            t.task_ref
        ),
    };
    Ok(Some(PipelineView {
        stage,
        next,
        plan: plan_row(conn, id, None)?,
        failed_rounds: facts.failed_rounds(),
        max_failed_rounds: MAX_FAILED_ROUNDS,
        review: latest_verdict(conn, id, "reviewer")?,
        validation: latest_verdict(conn, id, "validator")?,
    }))
}

pub fn print_pipeline(v: &PipelineView) {
    println!(
        "\npipeline   stage {}  failed rounds {}/{}",
        v.stage.map_or("-", Stage::as_str),
        v.failed_rounds,
        v.max_failed_rounds
    );
    println!("next       {}", v.next);
    if let Some(p) = &v.plan {
        println!(
            "plan       r{} sha256 {} - {}",
            p.revision,
            p.sha256,
            decision_line(p)
        );
    }
    if let Some(r) = &v.review {
        println!(
            "review     {} at {} ({})",
            r.result,
            short(&r.head_sha),
            r.dispatch_id
        );
        if let Ok(rep) = serde_json::from_value::<ReviewReport>(r.report.clone()) {
            let mut sorted: Vec<_> = rep.findings.iter().collect();
            sorted.sort_by_key(|f| f.severity != pipeline::Severity::Blocking);
            for f in sorted {
                println!(
                    "  [{}] {} {} - {}",
                    ser(&f.severity),
                    ser(&f.area),
                    f.location,
                    f.summary
                );
            }
        }
    }
    if let Some(r) = &v.validation {
        println!(
            "validation {} at {} ({})",
            r.result,
            short(&r.head_sha),
            r.dispatch_id
        );
        if let Ok(rep) = serde_json::from_value::<ValidationReport>(r.report.clone()) {
            let steps = v.plan.as_ref().map(|p| p.steps.as_slice()).unwrap_or(&[]);
            for s in &rep.steps {
                let text = steps.get(s.step - 1).map_or("", String::as_str);
                println!(
                    "  {:>3} {:<4} {}",
                    s.step,
                    ser(&s.result),
                    text.lines().next().unwrap_or("")
                );
            }
        }
    }
}

fn short(sha: &str) -> &str {
    &sha[..12.min(sha.len())]
}

/// `s` as one POSIX shell word.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::shell_quote;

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
