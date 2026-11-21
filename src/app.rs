//! Command implementations. Every command ingests Orca state first.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::orca::{self, Orca};
use crate::status::{self, Status};
use crate::{db, git, ingest, spec, store, trust, view};

pub struct Ctx {
    pub conn: Connection,
    pub orca: Orca,
    pub db_path: PathBuf,
}

impl Ctx {
    pub fn open(db_path: PathBuf) -> Result<Self> {
        let conn = db::open(&db_path)?;
        Ok(Ctx {
            conn,
            orca: Orca::from_env(),
            db_path,
        })
    }

    /// Ingest failures are reported but do not block reading local state.
    pub fn ingest(&mut self) {
        if let Err(e) = ingest::ingest(&mut self.conn, &self.orca) {
            eprintln!("sr: warning: Orca ingest failed, state may be stale: {e:#}");
        }
    }

    fn data_dir(&self) -> PathBuf {
        self.db_path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    }
}

fn cwd() -> Result<PathBuf> {
    std::env::current_dir().context("reading the current directory")
}

// ---- init -------------------------------------------------------------------------------

pub struct InitArgs {
    pub workspace: Option<String>,
    pub claude_configs: Vec<PathBuf>,
    pub base: Option<String>,
    pub objective: Option<String>,
}

pub fn init(ctx: &mut Ctx, args: InitArgs) -> Result<()> {
    let (cur, source) = match &args.workspace {
        Some(sel) => (
            ctx.orca
                .json(["worktree", "show", "--worktree", sel.as_str(), "--json"])?,
            "orca worktree show".to_owned(),
        ),
        None => {
            let sel = toplevel_selector()?;
            (
                show_toplevel(&ctx.orca, &sel)?,
                format!("orca worktree show --worktree {sel}"),
            )
        }
    };
    let wt = cur
        .get("worktree")
        .with_context(|| format!("{source}: no worktree in output"))?;
    let field = |k: &str| wt.get(k).and_then(Value::as_str).map(str::to_owned);
    let orca_id = field("id").with_context(|| format!("{source}: no id"))?;
    let ws_path = field("path").with_context(|| format!("{source}: no path"))?;
    let ws_name = field("displayName").unwrap_or_else(|| ws_path.clone());
    let orca_repo_id = field("repoId");
    let branch = field("branch").map(|b| b.strip_prefix("refs/heads/").unwrap_or(&b).to_owned());

    let repo_path = git::repo_root(Path::new(&ws_path))?;
    let remote = git::origin_url(Path::new(&repo_path));
    let base = match args.base {
        Some(b) => b,
        None => git::default_base(Path::new(&repo_path)).unwrap_or_else(|| "main".into()),
    };
    let configs = if args.claude_configs.is_empty() {
        trust::default_configs()?
    } else {
        args.claude_configs
    };
    let configs = configs
        .iter()
        .map(|c| {
            std::path::absolute(c)
                .with_context(|| format!("resolving {}", c.display()))
                .map(|p| p.to_string_lossy().into_owned())
        })
        .collect::<Result<Vec<_>>>()?;

    let mut trust_lines = Vec::new();
    for c in &configs {
        let line = match trust::trust_root(Path::new(c), &repo_path)? {
            trust::Trusted::Added => format!("{c} (repo root trusted now)"),
            trust::Trusted::AlreadyTrusted => format!("{c} (repo root already trusted)"),
        };
        trust_lines.push(line);
    }

    ctx.orca.run([
        "repo",
        "set",
        "--repo",
        &format!("path:{repo_path}"),
        "--external-worktree-visibility",
        "show",
        "--json",
    ])?;

    let existing_run: Option<String> = ctx
        .conn
        .query_row(
            "SELECT orca_run_id FROM workspace WHERE orca_id = ?1",
            params![orca_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let run_id = match existing_run {
        Some(r) => r,
        None => {
            let objective = args
                .objective
                .unwrap_or_else(|| format!("Overseer coordinator for {ws_path}"));
            let out = ctx.orca.json([
                "orchestration",
                "run-create",
                "--objective",
                &objective,
                "--json",
            ])?;
            orca::parse_run_id(&out)?
        }
    };

    let tx = ctx.conn.transaction()?;
    tx.execute(
        "INSERT INTO repo(orca_repo_id, path, remote, default_base) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(path) DO UPDATE SET orca_repo_id = excluded.orca_repo_id,
           remote = excluded.remote, default_base = excluded.default_base",
        params![orca_repo_id, repo_path, remote, base],
    )?;
    let repo_id: i64 = tx.query_row(
        "SELECT id FROM repo WHERE path = ?1",
        params![repo_path],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO workspace(orca_id, repo_id, path, branch, orca_run_id) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(orca_id) DO UPDATE SET path = excluded.path, branch = excluded.branch,
           orca_run_id = excluded.orca_run_id",
        params![orca_id, repo_id, ws_path, branch, run_id],
    )?;
    let ws_id: i64 = tx.query_row(
        "SELECT id FROM workspace WHERE orca_id = ?1",
        params![orca_id],
        |r| r.get(0),
    )?;
    tx.execute(
        "DELETE FROM workspace_claude_config WHERE workspace_id = ?1",
        params![ws_id],
    )?;
    for c in &configs {
        tx.execute(
            "INSERT INTO workspace_claude_config(workspace_id, path) VALUES (?1, ?2)",
            params![ws_id, c],
        )?;
    }
    tx.commit()?;
    ctx.ingest();

    println!("workspace  {ws_name} ({ws_path}) [{orca_id}]");
    if args.workspace.is_none() {
        println!(
            "           from `{source}`; pass --workspace <selector> if this is not the coordinator"
        );
    }
    println!(
        "repo       {repo_path} (base {base}{})",
        remote.map(|r| format!(", origin {r}")).unwrap_or_default()
    );
    println!("orca run   {run_id}");
    if configs.is_empty() {
        println!(
            "trust      none: no ~/.claude-*/.claude.json found; workers may stop at the trust prompt"
        );
    }
    for c in &trust_lines {
        println!("trust      {c}");
    }
    Ok(())
}

/// `path:<toplevel of cwd>`, so a nested worktree never resolves to a registered ancestor.
fn toplevel_selector() -> Result<String> {
    let here = cwd()?;
    let top = git::toplevel(&here).with_context(|| {
        format!(
            "{} is not inside a git worktree; pass --workspace <selector>",
            here.display()
        )
    })?;
    Ok(format!("path:{top}"))
}

fn show_toplevel(orca: &Orca, sel: &str) -> Result<Value> {
    let budget = orca::wait_budget();
    orca::retry_until(budget, orca::is_selector_not_found, || {
        orca.json(["worktree", "show", "--worktree", sel, "--json"])
    })
    .map_err(|e| {
        if orca::is_selector_not_found(&e) {
            e.context(format!(
                "Orca has no worktree at {} after {}s; pass --workspace <selector> to choose one",
                sel.trim_start_matches("path:"),
                budget.as_secs_f32()
            ))
        } else {
            e.context(format!("resolving {sel} in Orca"))
        }
    })
}

// ---- workspace / task resolution ---------------------------------------------------------

pub fn resolve_workspace(conn: &Connection, explicit: Option<&str>) -> Result<i64> {
    if let Some(w) = explicit {
        return conn
            .query_row(
                "SELECT id FROM workspace WHERE orca_id = ?1 OR path = ?1",
                params![w],
                |r| r.get(0),
            )
            .optional()?
            .with_context(|| format!("no workspace {w}; run `sr init` there"));
    }
    let here = cwd()?;
    let top = git::toplevel(&here).unwrap_or_else(|| here.to_string_lossy().into_owned());
    let found: Option<i64> = conn
        .query_row(
            "SELECT id FROM workspace WHERE path = ?1
             UNION ALL SELECT workspace_id FROM task WHERE worktree = ?1 LIMIT 1",
            params![top],
            |r| r.get(0),
        )
        .optional()?;
    found
        .with_context(|| format!("{top} is not an sr workspace; run `sr init` or pass --workspace"))
}

/// Task for a worker-side command: explicit id, else `$SR_TASK`, else the enclosing task worktree.
fn resolve_task(conn: &Connection, explicit: Option<&str>) -> Result<(i64, bool)> {
    if let Some(t) = explicit {
        return Ok((store::parse_task_id(t)?, false));
    }
    if let Ok(t) = std::env::var("SR_TASK")
        && !t.is_empty()
    {
        return Ok((store::parse_task_id(&t)?, true));
    }
    let here = cwd()?;
    if let Some(top) = git::toplevel(&here) {
        let id: Option<i64> = conn
            .query_row(
                "SELECT id FROM task WHERE worktree = ?1",
                params![top],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            return Ok((id, true));
        }
    }
    bail!("no task given, SR_TASK is unset, and this is not a task worktree")
}

fn require_task(conn: &Connection, id: i64) -> Result<()> {
    if !store::task_exists(conn, id)? {
        bail!("no such task T-{id}");
    }
    Ok(())
}

// ---- task add / list / show / done / cancel ----------------------------------------------

pub fn read_brief(brief: Option<String>, brief_file: Option<PathBuf>) -> Result<String> {
    match (brief, brief_file) {
        (Some(_), Some(_)) => bail!("pass --brief or --brief-file, not both"),
        (Some(b), None) => Ok(b),
        (None, Some(p)) if p.as_os_str() == "-" => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            Ok(s)
        }
        (None, Some(p)) => {
            std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))
        }
        (None, None) => Ok(String::new()),
    }
}

pub fn task_add(
    ctx: &mut Ctx,
    workspace: Option<&str>,
    title: &str,
    kind: &str,
    brief: &str,
) -> Result<()> {
    ctx.ingest();
    if title.trim().is_empty() {
        bail!("title is empty");
    }
    let ws = resolve_workspace(&ctx.conn, workspace)?;
    let tx = ctx.conn.transaction()?;
    tx.execute(
        "INSERT INTO task(workspace_id, title, kind, brief) VALUES (?1, ?2, ?3, ?4)",
        params![ws, title.trim(), kind, brief],
    )?;
    let id = tx.last_insert_rowid();
    store::add_event(
        &tx,
        id,
        None,
        "created",
        "coordinator",
        Some(title.trim()),
        None,
    )?;
    tx.commit()?;
    println!("T-{id}");
    Ok(())
}

pub fn task_list(ctx: &mut Ctx, workspace: Option<&str>, all: bool, json: bool) -> Result<()> {
    ctx.ingest();
    let ws = if all {
        None
    } else {
        Some(resolve_workspace(&ctx.conn, workspace)?)
    };
    let rows = view::tasks(&ctx.conn, ws)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("no tasks");
        return Ok(());
    }
    let mut out = std::io::stdout().lock();
    writeln!(
        out,
        "{:<6} {:<16} {:<6} {:<5} TITLE",
        "ID", "STATUS", "KIND", "NEED"
    )?;
    for r in rows {
        let waits = if r.waits.is_empty() {
            String::new()
        } else {
            format!("  [{}]", r.waits.join(","))
        };
        let need = if r.needs_you > 0 {
            r.needs_you.to_string()
        } else {
            "-".into()
        };
        writeln!(
            out,
            "{:<6} {:<16} {:<6} {:<5} {}{}",
            r.id,
            r.status.as_str(),
            r.kind,
            need,
            r.title,
            waits
        )?;
    }
    Ok(())
}

pub fn task_show(ctx: &mut Ctx, task: &str, json: bool) -> Result<()> {
    ctx.ingest();
    let id = store::parse_task_id(task)?;
    require_task(&ctx.conn, id)?;
    let row = view::tasks(&ctx.conn, None)?
        .into_iter()
        .find(|r| r.id == format!("T-{id}"))
        .context("task vanished")?;
    let brief: String =
        ctx.conn
            .query_row("SELECT brief FROM task WHERE id = ?1", params![id], |r| {
                r.get(0)
            })?;
    let questions = view::questions(&ctx.conn, Some(id), false)?;
    let events = view::events(&ctx.conn, id, 30)?;
    if json {
        let v = serde_json::json!({"task": row, "brief": brief, "questions": questions, "events": events});
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    println!("{}  {}  [{}] {}", row.id, row.status, row.kind, row.title);
    println!("workspace  {}", row.workspace);
    if let Some(w) = &row.worktree {
        println!("worktree   {w} ({})", row.branch.as_deref().unwrap_or("-"));
    }
    if !row.waits.is_empty() {
        println!("waiting on {}", row.waits.join(", "));
    }
    if let Some(w) = &row.last_worker {
        println!(
            "worker     {} {} state={} liveness={} outcome={}",
            w.dispatch_id,
            w.agent.as_deref().unwrap_or("-"),
            w.state.as_deref().unwrap_or("-"),
            w.liveness.as_deref().unwrap_or("-"),
            w.outcome.as_deref().unwrap_or("-")
        );
    }
    if !brief.trim().is_empty() {
        println!("\nbrief:\n{}", brief.trim_end());
    }
    if !questions.is_empty() {
        println!("\nquestions:");
        for q in &questions {
            let state = q
                .answer
                .as_deref()
                .map_or("OPEN".to_owned(), |a| format!("answered: {a}"));
            println!("  {} ({}) {} -- {}", q.id, q.kind, q.text, state);
        }
    }
    println!("\nevents:");
    for e in &events {
        println!(
            "  {} {:<14} {:<12} {}",
            e.at,
            e.kind,
            e.actor,
            e.body.as_deref().unwrap_or("")
        );
    }
    Ok(())
}

pub fn task_finish(ctx: &mut Ctx, task: &str, kind: &str, reason: Option<&str>) -> Result<()> {
    ctx.ingest();
    let id = store::parse_task_id(task)?;
    require_task(&ctx.conn, id)?;
    let st = status::task_status(&ctx.conn, id)?;
    if matches!(st, Status::Done | Status::Canceled) {
        bail!("T-{id} is already {st}");
    }
    store::add_event(&ctx.conn, id, None, kind, "coordinator", reason, None)?;
    println!("T-{id} {kind}");
    Ok(())
}

// ---- task start ---------------------------------------------------------------------------

pub struct StartArgs {
    pub agent: String,
    pub base: Option<String>,
    pub fresh: bool,
}

struct StartRow {
    title: String,
    kind: String,
    brief: String,
    worktree: Option<String>,
    branch: Option<String>,
    ws_path: String,
    run_id: Option<String>,
    ws_id: i64,
    repo_path: String,
    remote: Option<String>,
    default_base: String,
}

pub fn task_start(ctx: &mut Ctx, task: &str, args: StartArgs) -> Result<()> {
    ctx.ingest();
    let id = store::parse_task_id(task)?;
    require_task(&ctx.conn, id)?;
    let st = status::task_status(&ctx.conn, id)?;
    if matches!(st, Status::Done | Status::Canceled) {
        bail!("T-{id} is {st}");
    }
    let mut stage = "load";
    let res = start_steps(ctx, id, &args, &mut stage);
    if let Err(e) = &res {
        let body = format!("{stage}: {e:#}");
        if let Err(log_err) =
            store::add_event(&ctx.conn, id, None, "start_failed", "sr", Some(&body), None)
        {
            eprintln!("sr: warning: could not record start_failed: {log_err:#}");
        }
    }
    res
}

/// The steps of `task start`; `stage` names the step in progress for the failure event.
fn start_steps(ctx: &mut Ctx, id: i64, args: &StartArgs, stage: &mut &'static str) -> Result<()> {
    let t = ctx.conn.query_row(
        "SELECT t.title, t.kind, t.brief, t.worktree, t.branch, w.path, w.orca_run_id, w.id,
                r.path, r.remote, r.default_base
         FROM task t JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
         WHERE t.id = ?1",
        params![id],
        |r| {
            Ok(StartRow {
                title: r.get(0)?,
                kind: r.get(1)?,
                brief: r.get(2)?,
                worktree: r.get(3)?,
                branch: r.get(4)?,
                ws_path: r.get(5)?,
                run_id: r.get(6)?,
                ws_id: r.get(7)?,
                repo_path: r.get(8)?,
                remote: r.get(9)?,
                default_base: r.get(10)?,
            })
        },
    )?;
    let run_id = t
        .run_id
        .clone()
        .context("workspace has no Orca run; rerun `sr init`")?;
    let task_ref = format!("T-{id}");
    let repo = Path::new(&t.repo_path);

    let (worktree, branch) = match (&t.worktree, &t.branch) {
        (Some(w), Some(b)) => {
            if !Path::new(w).is_dir() {
                bail!(
                    "{task_ref}'s worktree {w} is missing; sr will not recreate it over existing state"
                );
            }
            (w.clone(), b.clone())
        }
        _ => {
            *stage = "create_worktree";
            create_worktree(ctx, id, &t, repo, args.base.as_deref())?
        }
    };

    *stage = "trust";
    trust_everywhere(ctx, id, t.ws_id, &t.repo_path, &worktree)?;

    *stage = "orca_discover_worktree";
    let selector = format!("path:{worktree}");
    let budget = orca::wait_budget();
    orca::retry_until(budget, orca::is_selector_not_found, || {
        ctx.orca
            .json(["worktree", "show", "--worktree", selector.as_str(), "--json"])
    })
    .map_err(|e| {
        if orca::is_selector_not_found(&e) {
            e.context(format!(
                "Orca did not pick up the worktree {worktree} within {}s; rerun `sr task start {task_ref}`",
                budget.as_secs()
            ))
        } else {
            e.context(format!("looking up {worktree} in Orca"))
        }
    })?;

    *stage = "orca_worktree_set";
    let display = format!("{task_ref}: {}", t.title);
    let parent = format!("path:{}", t.ws_path);
    orca::retry_until(budget, orca::is_selector_not_found, || {
        ctx.orca.run([
            "worktree",
            "set",
            "--worktree",
            selector.as_str(),
            "--parent-worktree",
            parent.as_str(),
            "--display-name",
            display.as_str(),
            "--json",
        ])
    })?;

    let prev: Option<(i64, String, Option<String>, status::AttemptFacts)> = ctx
        .conn
        .query_row(
            "SELECT id, orca_dispatch_id, orca_task_id, outcome, orca_state, liveness
             FROM attempt WHERE task_id = ?1 ORDER BY id DESC LIMIT 1",
            params![id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    status::AttemptFacts::from_columns(r, 3)?,
                ))
            },
        )
        .optional()?;
    let retry = match prev {
        Some((aid, dispatch, Some(orca_task), facts)) if !args.fresh && facts.is_failed() => {
            Some((aid, dispatch, orca_task))
        }
        _ => None,
    };

    let mut cmd: Vec<String> = vec!["orchestration".into(), "worker-start".into()];
    let spec_path = match &retry {
        Some((_, dispatch, orca_task)) => {
            cmd.extend([
                "--task".into(),
                orca_task.clone(),
                "--retry-of".into(),
                dispatch.clone(),
            ]);
            None
        }
        None => {
            *stage = "write_spec";
            let spec = spec::render(&spec::SpecInput {
                task_ref: &task_ref,
                title: &t.title,
                kind: &t.kind,
                worktree: &worktree,
                branch: &branch,
                brief: &t.brief,
            })?;
            let path = write_spec(&ctx.data_dir(), &task_ref, &spec)?;
            cmd.extend([
                "--spec-file".into(),
                path.to_string_lossy().into_owned(),
                "--task-title".into(),
                format!("{task_ref}: {}", t.title),
            ]);
            Some(path)
        }
    };
    cmd.extend([
        "--worktree".into(),
        format!("path:{worktree}"),
        "--agent".into(),
        args.agent.clone(),
        "--run".into(),
        run_id,
        "--json".into(),
    ]);

    *stage = "worker_start";
    let raw = ctx.orca.run_raw(&cmd)?;
    let ws = match orca::parse_worker_start(&raw.stdout) {
        Ok(ws) => ws,
        Err(e) => {
            let e = if raw.status.success() {
                e
            } else {
                anyhow::anyhow!("{}", raw.failure_message())
            };
            return Err(e.context(format!("starting a worker for {task_ref}")));
        }
    };
    let failed = !raw.status.success() || ws.reported_failure();

    let tx = ctx.conn.transaction()?;
    tx.execute(
        "INSERT INTO attempt(task_id, orca_dispatch_id, orca_task_id, retry_of, agent, spec_path,
                             orca_state, outcome, failed_stage, last_error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            id,
            ws.dispatch_id,
            ws.task_id,
            retry.as_ref().map(|r| r.0),
            args.agent,
            spec_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            failed.then(|| ws.state.clone().unwrap_or_else(|| "failed".into())),
            failed.then_some("failed"),
            ws.failed_stage,
            ws.last_error
        ],
    )?;
    let aid = tx.last_insert_rowid();
    let what = match (failed, retry.is_some()) {
        (true, _) => "start failed",
        (false, true) => "retry started",
        (false, false) => "worker started",
    };
    let detail = if failed {
        format!(
            "{what}: {} ({}) failedStage={} lastError={}",
            ws.dispatch_id,
            args.agent,
            ws.failed_stage.as_deref().unwrap_or("-"),
            ws.last_error.as_deref().unwrap_or("-")
        )
    } else {
        format!("{what}: {} ({})", ws.dispatch_id, args.agent)
    };
    let kind = if failed {
        "attempt_failed"
    } else {
        "attempt_started"
    };
    store::add_event(&tx, id, Some(aid), kind, "sr", Some(&detail), None)?;
    tx.commit()?;

    if failed {
        if let Some(d) = &ws.release_dispatch {
            let released = ctx.orca.run([
                "orchestration",
                "worker-release",
                "--dispatch",
                d.as_str(),
                "--json",
            ]);
            let note = match &released {
                Ok(_) => format!("released the terminal of {d}"),
                Err(e) => format!("worker-release {d} failed: {e:#}"),
            };
            if released.is_err() {
                eprintln!("sr: warning: {note}");
            }
            store::add_event(
                &ctx.conn,
                id,
                Some(aid),
                "worker_released",
                "sr",
                Some(&note),
                None,
            )?;
        }
        bail!(
            "{task_ref}: worker start failed at {} ({}); recorded as attempt {}, the next start retries it",
            ws.failed_stage.as_deref().unwrap_or("unknown stage"),
            ws.last_error.as_deref().unwrap_or("no error given"),
            ws.dispatch_id
        );
    }

    println!("{task_ref} {what}");
    println!("worktree  {worktree} ({branch})");
    println!("dispatch  {}", ws.dispatch_id);
    Ok(())
}

fn create_worktree(
    ctx: &Ctx,
    id: i64,
    t: &StartRow,
    repo: &Path,
    base: Option<&str>,
) -> Result<(String, String)> {
    let slug = format!("t-{id}");
    let branch = format!("sr/{slug}");
    let worktree = repo.join(".claude/worktrees").join(&slug);
    if worktree.exists() {
        bail!(
            "{} already exists; sr will not reuse a path it did not record",
            worktree.display()
        );
    }
    let base = base.unwrap_or(&t.default_base);
    let start_ref = if t.remote.is_some() {
        git::run(repo, &["fetch", "--quiet", "origin", base])?;
        let r = format!("origin/{base}");
        if !git::ref_exists(repo, &format!("refs/remotes/{r}")) {
            bail!("{r} does not exist after fetch");
        }
        r
    } else {
        if !git::ref_exists(repo, base) {
            bail!("base {base} does not exist and the repo has no origin");
        }
        base.to_owned()
    };
    let wt = worktree.to_string_lossy().into_owned();
    git::run(
        repo,
        &[
            "worktree",
            "add",
            "--no-track",
            "-b",
            &branch,
            &wt,
            &start_ref,
        ],
    )?;
    let tx = ctx.conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE task SET worktree = ?2, branch = ?3, base = ?4 WHERE id = ?1",
        params![id, wt, branch, base],
    )?;
    store::add_event(
        &tx,
        id,
        None,
        "worktree_created",
        "sr",
        Some(&format!("{wt} ({branch} from {start_ref})")),
        None,
    )?;
    tx.commit()?;
    Ok((wt, branch))
}

fn trust_everywhere(ctx: &Ctx, id: i64, ws_id: i64, repo_root: &str, worktree: &str) -> Result<()> {
    let configs: Vec<String> = ctx
        .conn
        .prepare("SELECT path FROM workspace_claude_config WHERE workspace_id = ?1 ORDER BY path")?
        .query_map(params![ws_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if configs.is_empty() {
        eprintln!(
            "sr: warning: no Claude configs recorded at `sr init`; the worker may stop at the trust prompt"
        );
        return Ok(());
    }
    let mut trusted = 0;
    for c in &configs {
        match trust::trust_worktree(Path::new(c), repo_root, worktree) {
            Ok(_) => trusted += 1,
            Err(e) if e.downcast_ref::<trust::RootUntrusted>().is_some() => {
                eprintln!("sr: warning: {e}");
                store::add_event(
                    &ctx.conn,
                    id,
                    None,
                    "trust_skipped",
                    "sr",
                    Some(&e.to_string()),
                    None,
                )?;
            }
            Err(e) => return Err(e),
        }
    }
    if trusted == 0 {
        bail!(
            "no configured Claude account trusts {repo_root}; trust the repo root in Claude first"
        );
    }
    store::add_event(
        &ctx.conn,
        id,
        None,
        "trusted",
        "sr",
        Some(&format!("{worktree} in {trusted} config(s)")),
        None,
    )?;
    Ok(())
}

fn write_spec(data_dir: &Path, task_ref: &str, spec: &str) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = data_dir.join("specs");
    db::create_private_dir(&dir)?;
    let path = dir.join(format!("{task_ref}-{}.md", spec::random_hex(4)?));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    f.write_all(spec.as_bytes())?;
    f.sync_all()?;
    Ok(path)
}

// ---- answer / note ------------------------------------------------------------------------

pub fn answer(ctx: &mut Ctx, question: &str, text: &str) -> Result<()> {
    ctx.ingest();
    let qid = store::parse_question_id(question)?;
    let row: Option<(String, Option<String>, Option<String>)> = ctx
        .conn
        .query_row(
            "SELECT q.orca_message_id, q.answer, w.orca_run_id FROM question q
             JOIN task t ON t.id = q.task_id JOIN workspace w ON w.id = t.workspace_id
             WHERE q.id = ?1",
            params![qid],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get(1)?,
                    r.get(2)?,
                ))
            },
        )
        .optional()?;
    let Some((msg_id, existing, run)) = row else {
        bail!("no such question Q-{qid}")
    };
    if let Some(a) = existing {
        bail!("Q-{qid} is already answered: {a}");
    }
    if msg_id.is_empty() {
        bail!("Q-{qid} has no Orca message to reply to");
    }
    if text.trim().is_empty() {
        bail!("answer is empty");
    }
    let mut cmd = vec![
        "orchestration",
        "reply",
        "--id",
        &msg_id,
        "--body",
        text,
        "--json",
    ];
    if let Some(r) = run.as_deref() {
        cmd.extend(["--run", r]);
    }
    ctx.orca.run(&cmd)?;
    store::record_answer(&ctx.conn, qid, text, "coordinator")?;
    println!("Q-{qid} answered");
    Ok(())
}

pub fn note(ctx: &mut Ctx, task: Option<&str>, text: &str) -> Result<()> {
    ctx.ingest();
    if text.trim().is_empty() {
        bail!("note is empty");
    }
    let (id, from_worker) = resolve_task(&ctx.conn, task)?;
    require_task(&ctx.conn, id)?;
    let actor = if from_worker { "worker" } else { "coordinator" };
    store::add_event(&ctx.conn, id, None, "note", actor, Some(text), None)?;
    println!("noted on T-{id}");
    Ok(())
}

pub fn questions(ctx: &mut Ctx, all: bool, json: bool) -> Result<()> {
    ctx.ingest();
    let qs = view::questions(&ctx.conn, None, !all)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&qs)?);
        return Ok(());
    }
    if qs.is_empty() {
        println!("no open questions");
    }
    for q in qs {
        let opts = q
            .options
            .map(|o| format!("  options: {o}"))
            .unwrap_or_default();
        println!("{} {} ({}) {}{}", q.id, q.task, q.kind, q.text, opts);
    }
    Ok(())
}
