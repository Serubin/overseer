//! Roles (D-46): a chat claims the Chief of Staff or a project's Director by holding the Orca
//! run sr stores for that role. Titles are only labels; `sr role claim` never trusts one.

use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::app::{self, Ctx};
use crate::bind::{self, Chat};
use crate::cleanup::{self, Orphan};
use crate::feature::{self, Feature};
use crate::orca::{self, Caller};
use crate::pipeline::Stage;
use crate::project::{self, Project, Scope};
use crate::status::{self, Status};
use crate::{flow, handoff, interrupt, needs, store, view, wake};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Director,
    ChiefOfStaff,
    Feature,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Director => "director",
            Kind::ChiefOfStaff => "chief-of-staff",
            Kind::Feature => "feature",
        }
    }
}

/// The role a claim is for, and where its run is stored.
struct Target {
    kind: Kind,
    /// The Director's workspace; `None` for the Chief of Staff.
    home: Option<i64>,
    project: Option<Project>,
    /// Every workspace the role covers: the project's members, or the one repo.
    scope: Vec<i64>,
    stored: Option<String>,
    title: String,
    /// The feature chat a `feature` claim is for.
    feature: Option<Feature>,
    /// The design's tasks, for a `feature` claim: the scope of its run and its orphans.
    tasks: Option<Vec<i64>>,
}

/// What Orca says about the run sr has stored for the role.
#[derive(Debug, PartialEq, Eq)]
enum Stored {
    Absent,
    /// Orca answered `run_not_found`.
    Forgotten(String),
    Present(String, Chat),
}

/// How the claim ends up on its run.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// The chat already holds the stored run.
    Held(String),
    /// The chat's own run becomes the role's.
    Adopt(String),
    /// The chat takes the stored run with `run-use`.
    Use(String),
    /// A new run is created.
    Create,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    Held,
    Adopted,
    TookOver,
    ReplacedForgotten,
    Created,
}

impl How {
    fn as_str(self) -> &'static str {
        match self {
            How::Held => "held",
            How::Adopted => "adopted",
            How::TookOver => "took-over",
            How::ReplacedForgotten => "replaced-forgotten",
            How::Created => "created",
        }
    }
}

/// Chooses the run from the chat's own, the stored one and who holds it. `running` are the
/// workers sr shows on the stored run: it is not replaced while any run.
fn decide(
    caller: Option<&str>,
    stored: &Stored,
    take_over: bool,
    running: &[String],
    role: &str,
) -> Result<(Plan, How)> {
    let own = |c: Option<&str>| match c {
        Some(c) => Plan::Adopt(c.to_owned()),
        None => Plan::Create,
    };
    match stored {
        Stored::Absent => Ok(match caller {
            Some(c) => (Plan::Adopt(c.to_owned()), How::Adopted),
            None => (Plan::Create, How::Created),
        }),
        Stored::Forgotten(s) => {
            let c = caller.filter(|c| c != s);
            Ok((own(c), How::ReplacedForgotten))
        }
        Stored::Present(s, _) if caller == Some(s.as_str()) => {
            Ok((Plan::Held(s.clone()), How::Held))
        }
        Stored::Present(s, chat) => {
            let moves_away = caller.is_some();
            if moves_away && !running.is_empty() {
                bail!(
                    "this chat holds {} and the {role} run is {s}, where sr shows worker(s) {} \
                     running; a run with running workers is not replaced. Let them end, or claim \
                     from a chat that holds no run",
                    caller.unwrap_or_default(),
                    running.join(", ")
                );
            }
            let how = match chat {
                Chat::Closed => How::Adopted,
                Chat::Connected | Chat::Unknown if take_over => How::TookOver,
                Chat::Connected | Chat::Unknown => bail!(
                    "another chat holds the {role} run {s} ({}); one chat holds a role at a time. \
                     If the user asked you to take it over, rerun with --take-over",
                    match chat {
                        Chat::Connected => "connected",
                        _ => "Orca does not say whether it is connected",
                    }
                ),
            };
            Ok((
                match caller {
                    Some(c) => Plan::Adopt(c.to_owned()),
                    None => Plan::Use(s.clone()),
                },
                how,
            ))
        }
    }
}

fn feature_target(ctx: &Ctx, task: Option<&str>) -> Result<Target> {
    let conn = &ctx.conn;
    feature::refresh(conn)?;
    let top = app::cwd_top()?;
    let here = feature::open_at_worktree(conn, &top)?;
    let named = match task {
        Some(t) => {
            let id = store::parse_task_id(t)?;
            app::require_task(conn, id)?;
            Some(
                feature::design_root(conn, id)?
                    .with_context(|| format!("T-{id} belongs to no design"))?,
            )
        }
        None => None,
    };
    let root = match (&here, named) {
        (Some(h), Some(n)) if h.design != n => bail!(
            "this is the worktree of the feature chat for design T-{}, not T-{n}'s",
            h.design
        ),
        (Some(h), _) => h.design,
        (None, Some(n)) => n,
        (None, None) => {
            bail!("name the design: `sr role claim feature T-n` (the design's doc task)")
        }
    };
    let f = feature::open_of_design(conn, root)?.with_context(|| {
        format!(
            "design T-{root} has no open feature chat; the Director opens one with `sr feature \
             open T-{root}`"
        )
    })?;
    if let Some(wt) = &f.worktree
        && here.is_none()
    {
        bail!(
            "the feature chat for design T-{root} has its own worktree {wt}; claim from a chat started there"
        );
    }
    let cur = app::current_workspace_id(conn)?
        .context("this directory is in no sr workspace; run it in the design's repo")?;
    if !project::same_scope(conn, cur, f.ws)? {
        bail!("design T-{root} belongs to another workspace; claim from its repo");
    }
    let project = project::of_workspace(conn, f.ws)?;
    let scope = project::scope_of(conn, f.ws)?.ids().to_vec();
    Ok(Target {
        kind: Kind::Feature,
        home: Some(f.ws),
        project,
        scope,
        stored: f.run.clone(),
        title: feature::title(conn, &f)?,
        tasks: Some(feature::design_tasks(conn, root)?),
        feature: Some(f),
    })
}

fn target(ctx: &Ctx, kind: Kind, task: Option<&str>) -> Result<Target> {
    let conn = &ctx.conn;
    if task.is_some() && kind != Kind::Feature {
        bail!("a task is named only for the `feature` role");
    }
    if kind == Kind::Feature {
        return feature_target(ctx, task);
    }
    if kind == Kind::ChiefOfStaff {
        let stored = conn
            .query_row(
                "SELECT orca_run_id FROM chief_of_staff WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        return Ok(Target {
            kind,
            home: None,
            project: None,
            scope: Vec::new(),
            stored,
            title: "Chief of Staff".to_owned(),
            feature: None,
            tasks: None,
        });
    }
    let ws = app::current_workspace_id(conn)?
        .context("this directory is in no sr workspace; run `sr init` in the Director's repo")?;
    let project = project::of_workspace(conn, ws)?;
    let (home, scope, title) = match &project {
        Some(p) => {
            if p.director_workspace != ws {
                let home: String = conn.query_row(
                    "SELECT path FROM workspace WHERE id = ?1",
                    params![p.director_workspace],
                    |r| r.get(0),
                )?;
                bail!(
                    "project {} has its Director in {home}; claim the role from a chat there",
                    p.name
                );
            }
            (
                ws,
                project::members(conn, p.id)?,
                format!("{} Director", p.name),
            )
        }
        None => {
            let repo: String = conn.query_row(
                "SELECT r.path FROM workspace w JOIN repo r ON r.id = w.repo_id WHERE w.id = ?1",
                params![ws],
                |r| r.get(0),
            )?;
            let name = Path::new(&repo)
                .file_name()
                .map_or_else(|| repo.clone(), |n| n.to_string_lossy().into_owned());
            (ws, vec![ws], format!("{name} Director"))
        }
    };
    let stored = conn.query_row(
        "SELECT orca_run_id FROM workspace WHERE id = ?1",
        params![home],
        |r| r.get(0),
    )?;
    Ok(Target {
        kind,
        home: Some(home),
        project,
        scope,
        stored,
        title,
        feature: None,
        tasks: None,
    })
}

/// The chat title of the Director of workspace `ws`: its project's, else its repo's.
pub(crate) fn director_title(conn: &Connection, ws: i64) -> Result<String> {
    if let Some(p) = project::of_workspace(conn, ws)? {
        return Ok(format!("{} Director", p.name));
    }
    let repo: String = conn.query_row(
        "SELECT r.path FROM workspace w JOIN repo r ON r.id = w.repo_id WHERE w.id = ?1",
        params![ws],
        |r| r.get(0),
    )?;
    let name = Path::new(&repo)
        .file_name()
        .map_or_else(|| repo.clone(), |n| n.to_string_lossy().into_owned());
    Ok(format!("{name} Director"))
}

/// The run sr stores for the Chief of Staff.
pub(crate) fn chief_run(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT orca_run_id FROM chief_of_staff WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?)
}

/// Whether the calling chat holds `run`.
pub(crate) fn caller_holds(ctx: &Ctx, run: Option<&str>) -> Result<bool> {
    let Some(run) = run else {
        return Ok(false);
    };
    Ok(matches!(orca::current_run(&ctx.orca)?, Caller::Bound(r) if r == run))
}

/// Reads the stored run from Orca; only `run_not_found` means Orca forgot it.
fn read_stored(ctx: &Ctx, stored: Option<&str>) -> Result<Stored> {
    let Some(s) = stored else {
        return Ok(Stored::Absent);
    };
    match bind::holder(ctx, s) {
        Ok(chat) => Ok(Stored::Present(s.to_owned(), chat)),
        Err(e) if orca::failure_code(&e) == Some("run_not_found") => {
            Ok(Stored::Forgotten(s.to_owned()))
        }
        Err(e) => Err(e.context(format!(
            "could not read run {s} from Orca; nothing was changed"
        ))),
    }
}

/// The other role whose stored run is `run`, if any.
fn other_role_of(conn: &Connection, t: &Target, run: &str) -> Result<Option<String>> {
    // A feature claim excludes no workspace: the chat holding any Director's run is refused.
    let scope = Scope::ids_json(if t.kind == Kind::Feature {
        &[]
    } else {
        &t.scope
    });
    let ws: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT w.path, (SELECT p.name FROM project p WHERE p.id = w.project_id)
             FROM workspace w
             WHERE w.orca_run_id = ?1 AND w.id NOT IN (SELECT value FROM json_each(?2))
             LIMIT 1",
            params![run, scope],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((path, name)) = ws {
        return Ok(Some(match name {
            Some(n) => format!("the Director of {n}"),
            None => format!("the Director of {path}"),
        }));
    }
    if t.kind != Kind::ChiefOfStaff {
        let chief: Option<String> = conn
            .query_row(
                "SELECT orca_run_id FROM chief_of_staff WHERE id = 1 AND orca_run_id = ?1",
                params![run],
                |r| r.get(0),
            )
            .optional()?;
        if chief.is_some() {
            return Ok(Some("the Chief of Staff".to_owned()));
        }
    }
    if let Some(f) = feature::open_with_run(conn, run)?
        && t.feature.as_ref().map(|m| m.id) != Some(f.id)
    {
        return Ok(Some(format!(
            "the feature chat {:?}",
            feature::title(conn, &f)?
        )));
    }
    Ok(None)
}

/// Running dispatches on `run` for tasks of the role's workspaces.
fn running_on(conn: &Connection, t: &Target, run: &str) -> Result<Vec<String>> {
    if let Some(tasks) = &t.tasks {
        return running_on_run_of(conn, tasks, run);
    }
    let mut out = Vec::new();
    for ws in &t.scope {
        out.extend(project::running_on_run(conn, *ws, run)?);
    }
    Ok(out)
}

/// Dispatches shown running on `run` for any of `tasks`.
fn running_on_run_of(conn: &Connection, tasks: &[i64], run: &str) -> Result<Vec<String>> {
    Ok(feature::running_elsewhere(conn, tasks, None)?
        .into_iter()
        .filter(|(_, _, r)| r == run)
        .map(|(_, d, _)| d)
        .collect())
}

/// An attempt still shown running on a run Orca forgot.
struct Orphaned {
    task: i64,
    attempt: i64,
    dispatch: String,
}

/// Attempts of the role's tasks that sr shows running on `runs`; an attempt that never
/// recorded its run counts when it started before `unrecorded_before`, or on `current` for the
/// run being replaced now.
fn orphans(
    conn: &Connection,
    t: &Target,
    runs: &[String],
    replacing: Option<&str>,
    unrecorded_before: Option<&str>,
) -> Result<Vec<Orphaned>> {
    let sql = format!(
        "SELECT task_id, id, orca_dispatch_id, orca_run_id, started_at FROM attempt
         WHERE task_id IN (SELECT id FROM task
                           WHERE workspace_id IN (SELECT value FROM json_each(?1)))
           AND {} ORDER BY id",
        bind::RUNNING_SQL
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params![Scope::ids_json(&t.scope)], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|(task, ..)| t.tasks.as_ref().is_none_or(|ts| ts.contains(task)))
        .filter(|(_, _, _, run, started)| match run {
            Some(r) => runs.contains(r) || replacing == Some(r.as_str()),
            None => replacing.is_some() || unrecorded_before.is_some_and(|b| started.as_str() <= b),
        })
        .map(|(task, attempt, dispatch, _, _)| Orphaned {
            task,
            attempt,
            dispatch,
        })
        .collect())
}

/// The runs this role's earlier claims replaced because Orca had forgotten them, and when the
/// latest such claim was.
fn forgotten_before(conn: &Connection, t: &Target) -> Result<(Vec<String>, Option<String>)> {
    let Some(home) = t.home else {
        return Ok((Vec::new(), None));
    };
    let feature_id = t.feature.as_ref().map(|f| f.id);
    let rows: Vec<(String, String)> = conn
        .prepare(
            "SELECT previous_run, at FROM role_claim
             WHERE role = ?1 AND workspace_id = ?2 AND how = 'replaced-forgotten'
               AND previous_run IS NOT NULL AND feature_chat_id IS ?3 ORDER BY id",
        )?
        .query_map(params![t.kind.as_str(), home, feature_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let last = rows.last().map(|r| r.1.clone());
    Ok((rows.into_iter().map(|r| r.0).collect(), last))
}

/// `sr role claim director|chief-of-staff|feature [T-n] [--take-over]`.
pub fn claim(ctx: &mut Ctx, kind: Kind, task: Option<&str>, take_over: bool) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!("a worker cannot claim a role ({why})");
    }
    let t = target(ctx, kind, task)?;
    let role = kind.as_str();

    // Every Orca read comes before any write, so an unreachable Orca changes nothing.
    if !ctx.try_ingest() {
        bail!(
            "could not read Orca's worker list, so running workers cannot be ruled out; nothing \
             was changed (if orca is not on PATH, set SR_ORCA or `sr config set orca.bin <path>`)"
        );
    }
    let caller = match orca::current_run(&ctx.orca)? {
        Caller::Bound(r) => Some(r),
        Caller::Unbound => None,
        Caller::OutsideOrca => bail!("claiming a role needs an Orca chat; this shell has none"),
    };
    let stored = read_stored(ctx, t.stored.as_deref())?;
    if let Some(c) = &caller
        && t.stored.as_deref() != Some(c.as_str())
        && let Some(other) = other_role_of(&ctx.conn, &t, c)?
    {
        bail!(
            "this chat holds run {c}, which is the stored run of {other}; a chat holds one run, so \
             claiming the {role} role would take that one away. Claim it from another chat"
        );
    }
    let running = match &stored {
        Stored::Present(s, _) => running_on(&ctx.conn, &t, s)?,
        _ => Vec::new(),
    };
    let (plan, how) = decide(caller.as_deref(), &stored, take_over, &running, role)?;

    if t.kind == Kind::Feature && t.stored.is_none() {
        refuse_first_claim_with_workers(&ctx.conn, &t, &plan)?;
    }

    let (earlier, last_at) = forgotten_before(&ctx.conn, &t)?;
    let replacing = match &stored {
        Stored::Forgotten(s) => Some(s.as_str()),
        _ => None,
    };
    let orphaned = orphans(&ctx.conn, &t, &earlier, replacing, last_at.as_deref())?;

    let run = match &plan {
        Plan::Held(r) | Plan::Adopt(r) => r.clone(),
        Plan::Use(r) => {
            ctx.orca
                .run(["orchestration", "run-use", "--id", r, "--json"])
                .with_context(|| format!("taking over run {r}; nothing was changed"))?;
            r.clone()
        }
        Plan::Create => {
            let out = ctx.orca.json([
                "orchestration",
                "run-create",
                "--objective",
                &format!("Overseer {}", t.title),
                "--json",
            ])?;
            orca::parse_run_id(&out)?
        }
    };
    let previous = t.stored.clone().filter(|s| *s != run);
    let moved = store_claim(ctx, &t, &run, previous.as_deref(), how)?;

    outln!("role       {role} ({})", describe(&t));
    outln!("run        {run} ({})", how_words(how, previous.as_deref()));
    set_title(ctx, &t.title);
    if let Some(wt) = t.feature.as_ref().and_then(|f| f.worktree.as_deref()) {
        feature::reparent(ctx, &moved, wt);
    }
    if let Some(tasks) = &t.tasks {
        for (task, dispatch, on) in feature::running_elsewhere(&ctx.conn, tasks, Some(&run))? {
            outln!(
                "T-{task}       worker {dispatch} runs on {on}, not on this chat's run; it is \
                 still answered from the chat that holds {on}"
            );
        }
    }
    let scan = cleanup::ScanCell::default();
    let mut restart = Vec::new();
    let mut waiting = Vec::new();
    for o in &orphaned {
        match cleanup::settle_orphan(&ctx.conn, &ctx.orca, o.task, o.attempt, &o.dispatch, &scan)? {
            Orphan::Settled => restart.push(o.task),
            Orphan::Running { process_found } => waiting.push((o, process_found)),
        }
    }
    restart.sort_unstable();
    restart.dedup();
    for id in restart {
        outln!(
            "T-{id}       its worker ended with the forgotten run; {}",
            restart_hint(&ctx.conn, id)?
        );
    }
    for (o, process_found) in waiting {
        let why = if process_found {
            "its process is still found"
        } else {
            "sr cannot prove it ended"
        };
        outln!(
            "T-{}       end worker {} ({why}), then rerun `sr role claim {role}`",
            o.task,
            o.dispatch
        );
    }
    if !moved.is_empty() {
        outln!("moved      {} open task(s) to {run}", moved.len());
    }
    print_open_work(ctx, &t)
}

/// A feature chat's first claim binds the design's tasks to its run, so a worker running on
/// another run would mail a chat that no longer owns its task.
fn refuse_first_claim_with_workers(conn: &Connection, t: &Target, plan: &Plan) -> Result<()> {
    let Some(f) = &t.feature else {
        return Ok(());
    };
    let tasks = feature::open_design_tasks(conn, f.design)?;
    let allowed = match plan {
        Plan::Held(r) | Plan::Adopt(r) | Plan::Use(r) => Some(r.as_str()),
        Plan::Create => None,
    };
    let running = feature::running_elsewhere(conn, &tasks, allowed)?;
    if let Some((task, dispatch, on)) = running.first() {
        bail!(
            "T-{task} has worker {dispatch} running on {on}; the claim binds the design's tasks \
             to this chat's run, so that worker would mail a chat that no longer owns its task. \
             Let it end, then claim again; nothing was changed"
        );
    }
    Ok(())
}

fn describe(t: &Target) -> String {
    match (&t.project, t.kind) {
        (_, Kind::ChiefOfStaff) => "all projects".to_owned(),
        (_, Kind::Feature) => format!("design T-{}", t.feature.as_ref().map_or(0, |f| f.design)),
        (Some(p), _) => format!("project {}", p.name),
        (None, _) => "one repo, in no project".to_owned(),
    }
}

fn how_words(how: How, previous: Option<&str>) -> String {
    match (how, previous) {
        (How::Held, _) => "already this chat's".to_owned(),
        (How::Adopted, Some(p)) => format!("adopted this chat's run; was {p}"),
        (How::Adopted, None) => "adopted this chat's run".to_owned(),
        (How::TookOver, Some(p)) => format!("taken over; was {p}"),
        (How::TookOver, None) => "taken over".to_owned(),
        (How::ReplacedForgotten, Some(p)) => format!("replaced {p}, which Orca has forgotten"),
        (How::ReplacedForgotten, None) => "replaced a run Orca has forgotten".to_owned(),
        (How::Created, _) => "created".to_owned(),
    }
}

/// Writes the claim in one transaction; returns the tasks that moved to the new run.
fn store_claim(
    ctx: &mut Ctx,
    t: &Target,
    run: &str,
    previous: Option<&str>,
    how: How,
) -> Result<Vec<i64>> {
    let tx = ctx
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut moved = Vec::new();
    if let (Some(f), Some(tasks)) = (&t.feature, &t.tasks) {
        if previous.is_some() || t.stored.is_none() {
            tx.execute(
                "UPDATE feature_chat SET orca_run_id = ?2 WHERE id = ?1",
                params![f.id, run],
            )?;
        }
        for id in tasks {
            let (bound, closed): (Option<String>, bool) = tx.query_row(
                "SELECT orca_run_id,
                        EXISTS(SELECT 1 FROM task_event e WHERE e.task_id = task.id
                               AND e.kind IN ('done', 'canceled'))
                 FROM task WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let follows = t.stored.is_none() || bound.is_none() || bound.as_deref() == previous;
            if closed || !follows || bound.as_deref() == Some(run) {
                continue;
            }
            tx.execute(
                "UPDATE task SET orca_run_id = ?2 WHERE id = ?1",
                params![id, run],
            )?;
            store::add_event(
                &tx,
                *id,
                None,
                "run_bound",
                "coordinator",
                Some(&format!(
                    "{run} (feature chat claim: {}; was {})",
                    how.as_str(),
                    bound.as_deref().unwrap_or("the workspace run")
                )),
                None,
            )?;
            moved.push(*id);
        }
    } else if previous.is_some() || t.stored.is_none() {
        match t.kind {
            Kind::ChiefOfStaff => {
                tx.execute(
                    "INSERT INTO chief_of_staff(id, orca_run_id) VALUES (1, ?1)
                     ON CONFLICT(id) DO UPDATE SET orca_run_id = excluded.orca_run_id",
                    params![run],
                )?;
            }
            Kind::Feature => {}
            Kind::Director => {
                let scope = Scope::ids_json(&t.scope);
                tx.execute(
                    "UPDATE workspace SET orca_run_id = ?1
                     WHERE id IN (SELECT value FROM json_each(?2))",
                    params![run, scope],
                )?;
                let ids: Vec<(i64, Option<String>)> = tx
                    .prepare(
                        "SELECT id, orca_run_id FROM task
                         WHERE workspace_id IN (SELECT value FROM json_each(?1))
                           AND (orca_run_id IS NULL OR orca_run_id = ?2)
                           AND NOT EXISTS (SELECT 1 FROM task_event e WHERE e.task_id = task.id
                                           AND e.kind IN ('done', 'canceled'))
                         ORDER BY id",
                    )?
                    .query_map(params![scope, previous.unwrap_or("")], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                for (id, bound) in ids {
                    if bound.is_some() {
                        tx.execute(
                            "UPDATE task SET orca_run_id = NULL WHERE id = ?1",
                            params![id],
                        )?;
                    }
                    store::add_event(
                        &tx,
                        id,
                        None,
                        "run_bound",
                        "coordinator",
                        Some(&format!(
                            "{run} (role claim: {}; was {})",
                            how.as_str(),
                            previous.unwrap_or("none")
                        )),
                        None,
                    )?;
                    moved.push(id);
                }
            }
        }
    }
    tx.execute(
        "INSERT INTO role_claim(role, project_id, workspace_id, run, previous_run, how,
                                feature_chat_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            t.kind.as_str(),
            t.project.as_ref().map(|p| p.id),
            t.home,
            run,
            previous,
            how.as_str(),
            t.feature.as_ref().map(|f| f.id)
        ],
    )?;
    tx.commit()?;
    Ok(moved)
}

/// Renames the chat's terminal; a failure only warns.
fn set_title(ctx: &Ctx, title: &str) {
    let Some(handle) = std::env::var("ORCA_TERMINAL_HANDLE")
        .ok()
        .filter(|h| !h.is_empty())
    else {
        errln!("sr: warning: ORCA_TERMINAL_HANDLE is not set, so the chat title stays as it is");
        return;
    };
    match ctx.orca.run([
        "terminal",
        "rename",
        "--terminal",
        &handle,
        "--title",
        title,
    ]) {
        Ok(_) => outln!("title      {title}"),
        Err(e) => errln!("sr: warning: could not set the chat title to {title:?}: {e:#}"),
    }
}

/// The next command for task `id` after its worker was settled: `start` where `task start`
/// takes the stage, `advance` for the rest.
fn restart_hint(conn: &Connection, id: i64) -> Result<String> {
    let stage = status::load_facts(conn, id)?.stage;
    Ok(match stage {
        None
        | Some(
            Stage::AwaitingBuild
            | Stage::PlanChanges
            | Stage::StuckNoPlan
            | Stage::DocChanges
            | Stage::StuckNoDoc,
        ) => format!("`sr task start T-{id}`"),
        Some(_) => format!("`sr task advance T-{id}`"),
    })
}

/// The open tasks, questions and interrupts of the role's workspaces.
fn print_open_work(ctx: &Ctx, t: &Target) -> Result<()> {
    if let Some(tasks) = &t.tasks {
        return feature::print_open_work(ctx, tasks, false);
    }
    needs::refresh_all(&ctx.conn)?;
    if t.kind == Kind::ChiefOfStaff {
        let items = needs::chief_open(&ctx.conn)?;
        let returned = handoff::returned_unseen(&ctx.conn)?;
        if items.is_empty() && returned.is_empty() {
            outln!("open work  nothing waits on the Chief of Staff");
        }
        for it in &items {
            outln!(
                "  item     {} (`sr needs show {}`)",
                needs::line(&ctx.conn, it)?,
                it.name()
            );
        }
        for h in &returned {
            outln!(
                "  returned {} (`sr handoff show {}`)",
                handoff::line(&ctx.conn, h)?,
                h.name()
            );
        }
        return Ok(());
    }
    let scope = Scope::from_ids(t.scope.clone());
    let rows: Vec<_> = view::tasks(&ctx.conn, Some(&scope))?
        .into_iter()
        .filter(|r| !matches!(r.status, Status::Done | Status::Canceled))
        .collect();
    if rows.is_empty() {
        outln!("open work  no open tasks");
    } else {
        outln!("open work  {} task(s)", rows.len());
        for r in &rows {
            outln!(
                "  {:<6} {:<16} {:<20} {}",
                r.id,
                r.status.as_str(),
                r.stage.map_or("-", |s| s.as_str()),
                crate::design::escape(&r.title)
            );
            let id = store::parse_task_id(&r.id)?;
            let open = interrupt::open_of(&ctx.conn, id)?;
            if !open.is_empty() {
                outln!("         interrupt {}", interrupt::names(&open));
            }
        }
    }
    for q in view::questions(&ctx.conn, None, Some(&scope), true, None)? {
        outln!(
            "  {} {} ({}) {}",
            q.id,
            q.task,
            q.kind,
            crate::design::escape_block(&q.text, "      ")
        );
    }
    for h in handoff::untaken_in(&ctx.conn, &t.scope)? {
        outln!(
            "  handoff  {} (`sr handoff show {}`)",
            handoff::line(&ctx.conn, &h)?,
            h.name()
        );
        wake::mark_claimed(&ctx.conn, "handoff", &h.name())?;
    }
    for it in needs::claim_for_scope(&ctx.conn, &t.scope)? {
        outln!(
            "  answer   {} (`sr needs show {}`)",
            needs::line(&ctx.conn, &it)?,
            it.name()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn present(s: &str, c: Chat) -> Stored {
        Stored::Present(s.to_owned(), c)
    }

    #[test]
    fn a_chat_holding_the_stored_run_keeps_it() {
        let (p, h) = decide(
            Some("run_a"),
            &present("run_a", Chat::Connected),
            false,
            &[],
            "x",
        )
        .unwrap();
        assert_eq!((p, h), (Plan::Held("run_a".into()), How::Held));
    }

    #[test]
    fn a_closed_holder_needs_no_flag() {
        let (p, h) = decide(None, &present("run_a", Chat::Closed), false, &[], "x").unwrap();
        assert_eq!((p, h), (Plan::Use("run_a".into()), How::Adopted));
        let (p, h) = decide(
            Some("run_b"),
            &present("run_a", Chat::Closed),
            false,
            &[],
            "x",
        )
        .unwrap();
        assert_eq!((p, h), (Plan::Adopt("run_b".into()), How::Adopted));
    }

    #[test]
    fn a_live_or_unknown_holder_needs_take_over() {
        for chat in [Chat::Connected, Chat::Unknown] {
            assert!(decide(None, &present("run_a", chat), false, &[], "x").is_err());
            let (p, h) = decide(None, &present("run_a", chat), true, &[], "x").unwrap();
            assert_eq!((p, h), (Plan::Use("run_a".into()), How::TookOver));
        }
    }

    #[test]
    fn a_stored_run_with_workers_is_not_replaced_by_another_run() {
        let running = ["ctx_1".to_owned()];
        let err = decide(
            Some("run_b"),
            &present("run_a", Chat::Closed),
            true,
            &running,
            "x",
        )
        .unwrap_err();
        assert!(err.to_string().contains("ctx_1"), "{err}");
        assert!(decide(None, &present("run_a", Chat::Closed), false, &running, "x").is_ok());
    }

    #[test]
    fn a_forgotten_run_is_replaced_by_the_chats_own_or_a_new_one() {
        let f = Stored::Forgotten("run_a".into());
        assert_eq!(
            decide(Some("run_b"), &f, false, &[], "x").unwrap(),
            (Plan::Adopt("run_b".into()), How::ReplacedForgotten)
        );
        assert_eq!(
            decide(None, &f, false, &[], "x").unwrap(),
            (Plan::Create, How::ReplacedForgotten)
        );
        assert_eq!(
            decide(Some("run_a"), &f, false, &[], "x").unwrap(),
            (Plan::Create, How::ReplacedForgotten)
        );
    }

    #[test]
    fn a_role_with_no_run_takes_the_chats_or_creates_one() {
        assert_eq!(
            decide(Some("run_b"), &Stored::Absent, false, &[], "x").unwrap(),
            (Plan::Adopt("run_b".into()), How::Adopted)
        );
        assert_eq!(
            decide(None, &Stored::Absent, false, &[], "x").unwrap(),
            (Plan::Create, How::Created)
        );
    }
}
