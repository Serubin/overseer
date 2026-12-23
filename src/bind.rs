//! Binding tasks to the calling chat's Orca run (D-20): `--local-bind`, `task bind`/`unbind`,
//! and the guard that keeps a task's dispatches in the chat bound to its run.

use std::time::Instant;

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::app::{self, Ctx};
use crate::flow::{self, TaskRow};
use crate::orca::{self, Caller};
use crate::store;

/// SQL for an attempt that is still in flight; mirrors `AttemptFacts::is_running`.
pub(crate) const RUNNING_SQL: &str = "outcome IS NULL \
     AND (orca_state IS NULL OR orca_state NOT IN ('succeeded', 'failed', 'stopped', 'canceled', 'cancelled')) \
     AND liveness IS NOT 'exited'";

/// How a resolved run relates to the calling chat.
pub(crate) struct Resolved {
    pub run: String,
    pub created: bool,
}

enum Plan {
    Reuse(String),
    Create,
}

fn describe(c: &Caller) -> String {
    match c {
        Caller::Bound(r) => r.clone(),
        Caller::Unbound | Caller::OutsideOrca => "none".to_owned(),
    }
}

/// Refuses `--local-bind` from a worker or outside Orca; otherwise whether the chat has a run.
fn plan_for_caller(ctx: &Ctx) -> Result<Plan> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!("--local-bind runs in a coordinator chat, not a worker ({why})");
    }
    match orca::current_run(&ctx.orca)? {
        Caller::Bound(r) => Ok(Plan::Reuse(r)),
        Caller::Unbound => Ok(Plan::Create),
        Caller::OutsideOrca => {
            bail!("--local-bind needs an Orca chat; this shell has no Orca terminal")
        }
    }
}

fn create_run(ctx: &Ctx, objective: &str) -> Result<String> {
    let out = ctx.orca.json([
        "orchestration",
        "run-create",
        "--objective",
        objective,
        "--json",
    ])?;
    orca::parse_run_id(&out)
}

fn resolve(ctx: &Ctx, plan: Plan, objective: &str) -> Result<Resolved> {
    Ok(match plan {
        Plan::Reuse(run) => Resolved {
            run,
            created: false,
        },
        Plan::Create => Resolved {
            run: create_run(ctx, objective)?,
            created: true,
        },
    })
}

/// Resolves this chat's run for a task about to be added, creating one if the chat has none.
pub(crate) fn resolve_for_new_task(ctx: &Ctx, title: &str) -> Result<Resolved> {
    let plan = plan_for_caller(ctx)?;
    resolve(ctx, plan, &format!("Overseer chat for {title}"))
}

fn task_runs(conn: &Connection, id: i64) -> Result<(String, Option<String>, Option<String>)> {
    Ok(conn.query_row(
        "SELECT t.title, t.orca_run_id, w.orca_run_id
         FROM task t JOIN workspace w ON w.id = t.workspace_id WHERE t.id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?)
}

fn running_on(conn: &Connection, id: i64, run: &str, ws_run: Option<&str>) -> Result<Vec<String>> {
    Ok(conn
        .prepare(&format!(
            "SELECT orca_dispatch_id FROM attempt
             WHERE task_id = ?1 AND coalesce(orca_run_id, ?3) = ?2 AND {RUNNING_SQL} ORDER BY id"
        ))?
        .query_map(params![id, run, ws_run], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn print_staying(conn: &Connection, id: i64, old: &str, ws_run: Option<&str>) -> Result<()> {
    for d in running_on(conn, id, old, ws_run)? {
        outln!("           worker {d} stays on {old} until it ends");
    }
    Ok(())
}

/// What `apply_bind` did, for the caller to print.
pub(crate) enum Bound {
    Same(String),
    Workspace(String),
    Set(Resolved),
}

/// Stores the task's run in `tx` and records the event. `take` allows replacing another run.
pub(crate) fn apply_bind(tx: &Connection, id: i64, res: Resolved, take: bool) -> Result<Bound> {
    let (_, cur, ws_run) = task_runs(tx, id)?;
    if cur.as_deref() == Some(res.run.as_str()) {
        return Ok(Bound::Same(res.run));
    }
    if let Some(old) = &cur
        && !take
    {
        bail!("T-{id} is bound to {old} (another chat). Pass --take to move it");
    }
    if ws_run.as_deref() == Some(res.run.as_str()) {
        if let Some(old) = &cur {
            tx.execute(
                "UPDATE task SET orca_run_id = NULL WHERE id = ?1",
                params![id],
            )?;
            store::add_event(
                tx,
                id,
                None,
                "run_unbound",
                "coordinator",
                Some(&format!(
                    "{old} (this chat coordinates the workspace run {})",
                    res.run
                )),
                None,
            )?;
        }
        return Ok(Bound::Workspace(res.run));
    }
    tx.execute(
        "UPDATE task SET orca_run_id = ?2 WHERE id = ?1",
        params![id, res.run],
    )?;
    let how = if res.created { "created" } else { "reused" };
    let body = match &cur {
        Some(old) => format!("{} ({how}) took over from {old}", res.run),
        None => format!("{} ({how})", res.run),
    };
    store::add_event(tx, id, None, "run_bound", "coordinator", Some(&body), None)?;
    Ok(Bound::Set(res))
}

pub(crate) fn print_bound(task_ref: &str, b: &Bound) {
    match b {
        Bound::Same(run) => {
            outln!("run       {run} ({task_ref} was already bound to this chat's run)")
        }
        Bound::Workspace(run) => outln!(
            "run       {run} (this chat coordinates the workspace run; {task_ref} stays on it)"
        ),
        Bound::Set(r) if r.created => {
            outln!("run       {} (created and bound to this chat)", r.run)
        }
        Bound::Set(r) => outln!(
            "run       {} (reused: this chat's existing run; Orca messages from its other work \
             will mix with {task_ref}'s)",
            r.run
        ),
    }
}

/// `sr task bind` and `--local-bind` on `task start`: binds the task to this chat's run.
pub fn bind_local(ctx: &mut Ctx, id: i64, take: bool) -> Result<()> {
    let task_ref = format!("T-{id}");
    crate::feature::guard_owner(ctx, id, "task bind")?;
    if take && crate::feature::claimed_owner(&ctx.conn, id)?.is_some() {
        bail!(
            "{task_ref} belongs to a feature chat; --take does not move it. The Director takes \
             the design back with `sr feature take-back`"
        );
    }
    let plan = plan_for_caller(ctx)?;
    let (title, cur, _) = task_runs(&ctx.conn, id)?;
    // A refusal must come before run-create, so a refused bind leaves no stray run.
    if let Some(old) = &cur
        && !take
        && !matches!(&plan, Plan::Reuse(r) if r == old)
    {
        bail!(
            "{task_ref} is bound to {old} (another chat). Pass --take to move it to this chat's \
             run{}; workers already running stay on {old}",
            match &plan {
                Plan::Reuse(r) => format!(" {r}"),
                Plan::Create => " (a new one)".to_owned(),
            }
        );
    }
    let res = resolve(ctx, plan, &format!("Overseer chat for {task_ref}: {title}"))?;
    let tx = ctx.conn.transaction()?;
    let bound = apply_bind(&tx, id, res, take)?;
    tx.commit()?;
    crate::decisions::record_chat(&ctx.conn, id, "task bind");
    print_bound(&task_ref, &bound);
    if take
        && !matches!(bound, Bound::Same(_))
        && let Some(old) = &cur
    {
        let (_, _, ws_run) = task_runs(&ctx.conn, id)?;
        print_staying(&ctx.conn, id, old, ws_run.as_deref())?;
    }
    Ok(())
}

/// `sr task unbind`: the task dispatches on the workspace run again.
pub fn unbind(ctx: &mut Ctx, task: &str) -> Result<()> {
    ctx.sync(None);
    let id = store::parse_task_id(task)?;
    app::require_task(&ctx.conn, id)?;
    crate::feature::guard_owner(ctx, id, "task unbind")?;
    let (_, cur, ws_run) = task_runs(&ctx.conn, id)?;
    let Some(old) = cur else {
        outln!("T-{id} is not bound; it uses the workspace run");
        return Ok(());
    };
    let tx = ctx.conn.transaction()?;
    tx.execute(
        "UPDATE task SET orca_run_id = NULL WHERE id = ?1",
        params![id],
    )?;
    store::add_event(
        &tx,
        id,
        None,
        "run_unbound",
        "coordinator",
        Some(&old),
        None,
    )?;
    tx.commit()?;
    outln!(
        "T-{id} unbound from {old}; it uses the workspace run {}",
        ws_run.as_deref().unwrap_or("(none: rerun `sr init`)")
    );
    print_staying(&ctx.conn, id, &old, ws_run.as_deref())?;
    Ok(())
}

/// `sr task bind T-n [--take]`: the bind step alone.
pub fn bind(ctx: &mut Ctx, task: &str, take: bool) -> Result<()> {
    ctx.sync(None);
    let id = store::parse_task_id(task)?;
    app::require_task(&ctx.conn, id)?;
    bind_local(ctx, id, take)
}

/// Refuses unless this chat coordinates `run`; `refusal` words the error for the chat's run.
fn require_caller_on(
    ctx: &Ctx,
    run: &str,
    refusal: impl Fn(&str) -> String,
    outside: String,
) -> Result<()> {
    match orca::current_run(&ctx.orca)? {
        Caller::Bound(r) if r == run => Ok(()),
        Caller::OutsideOrca => bail!("{outside}"),
        other => bail!("{}", refusal(&describe(&other))),
    }
}

/// Guard before a dispatch for `t`: a task bound to a non-workspace run is dispatched only
/// from the chat bound to it. Fails first with a clear message; Orca fences it too.
pub(crate) fn guard_task(ctx: &Ctx, t: &TaskRow) -> Result<()> {
    crate::feature::guard_owner(ctx, t.id, "dispatch")?;
    guard_task_run(ctx, t)
}

/// `guard_task` for a watch that fires: it acts as the owner of the task it was armed for, so
/// only the bound-run check applies (D-48).
pub(crate) fn guard_task_fired(ctx: &Ctx, t: &TaskRow) -> Result<()> {
    guard_task_run(ctx, t)
}

fn guard_task_run(ctx: &Ctx, t: &TaskRow) -> Result<()> {
    let Some(run) = t.bound_run() else {
        return Ok(());
    };
    let r = t.task_ref.clone();
    require_caller_on(
        ctx,
        run,
        |chat| {
            format!(
                "{r} is bound to {run}, not this chat's run ({chat}). Run this from the chat bound \
                 to {run}, or take the task with `sr task bind {r} --take` (or `sr task start {r} \
                 --local-bind --take`)"
            )
        },
        format!(
            "{r} is bound to {run}; dispatching on it needs the Orca chat bound to {run}, and this \
             shell is not an Orca terminal"
        ),
    )
}

/// Guard before a reply on `run`, the run a question was asked on. `--take` does not move a
/// running worker, so only the chat bound to that run can answer.
pub(crate) fn guard_reply(
    ctx: &Ctx,
    task_ref: &str,
    run: &str,
    ws_run: Option<&str>,
) -> Result<()> {
    if Some(run) == ws_run {
        return Ok(());
    }
    require_caller_on(
        ctx,
        run,
        |chat| {
            format!(
                "the worker of {task_ref} that asked is on {run}, not this chat's run ({chat}); a \
                 worker keeps its run until it ends, even after `--take`. Answer from the chat \
                 bound to {run}"
            )
        },
        format!(
            "the worker of {task_ref} that asked is on {run}; replying needs the Orca chat bound \
             to {run}, and this shell is not an Orca terminal"
        ),
    )
}

/// The run a reply to Orca message `msg` must use: the message's own run, else its attempt's,
/// else the workspace's.
pub(crate) fn reply_run(
    conn: &Connection,
    msg: &str,
    attempt: Option<i64>,
    ws_run: Option<&str>,
) -> Result<Option<String>> {
    let from_msg: Option<String> = conn
        .query_row(
            "SELECT run_id FROM orca_message WHERE id = ?1",
            params![msg],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if from_msg.is_some() {
        return Ok(from_msg);
    }
    let from_attempt: Option<String> = match attempt {
        Some(a) => conn
            .query_row(
                "SELECT orca_run_id FROM attempt WHERE id = ?1",
                params![a],
                |r| r.get(0),
            )
            .optional()?
            .flatten(),
        None => None,
    };
    Ok(from_attempt.or_else(|| ws_run.map(str::to_owned)))
}

/// The run a reply to `msg` goes on, after checking this chat may reply on it.
pub(crate) fn checked_reply_run(
    ctx: &Ctx,
    t: &TaskRow,
    attempt: Option<i64>,
    msg: &str,
) -> Result<Option<String>> {
    let run = reply_run(&ctx.conn, msg, attempt, t.ws_run.as_deref())?;
    if let Some(r) = &run {
        guard_reply(ctx, &t.task_ref, r, t.ws_run.as_deref())?;
    }
    Ok(run)
}

/// The task ids whose effective run is `run`.
pub(crate) fn mine_tasks(conn: &Connection, run: &str) -> Result<Vec<i64>> {
    Ok(conn
        .prepare(
            "SELECT t.id FROM task t JOIN workspace w ON w.id = t.workspace_id
             WHERE coalesce(t.orca_run_id, w.orca_run_id) = ?1",
        )?
        .query_map(params![run], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// The run `--mine` filters to.
pub(crate) fn mine_run(ctx: &Ctx) -> Result<String> {
    match orca::current_run(&ctx.orca)? {
        Caller::Bound(r) => Ok(r),
        _ => bail!("--mine needs an Orca chat bound to a run"),
    }
}

/// Whether the chat that coordinates a run is still there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chat {
    Connected,
    /// No coordinator handle, or its terminal is disconnected or stale (D-12).
    Closed,
    /// The terminal answers without saying whether it is connected.
    Unknown,
}

impl Chat {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Chat::Connected => "connected",
            Chat::Closed => "closed",
            Chat::Unknown => "unknown",
        }
    }
}

/// The chat that coordinates `run`, from `run-show` and `terminal show`. Any Orca failure,
/// including a run Orca has forgotten (`run_not_found`), is an error for the caller to word.
pub(crate) fn holder(ctx: &Ctx, run: &str) -> Result<Chat> {
    holder_by(ctx, run, None)
}

/// `holder`, with both Orca reads killed at `deadline` when one is given.
pub(crate) fn holder_by(ctx: &Ctx, run: &str, deadline: Option<Instant>) -> Result<Chat> {
    let show = ctx.orca.json_by(
        ["orchestration", "run-show", "--id", run, "--json", "--full"],
        deadline,
    )?;
    let handle = match orca::find_key(&show, "coordinator_handle") {
        Some(Value::String(h)) => h,
        Some(Value::Null) => return Ok(Chat::Closed),
        _ => return Ok(Chat::Unknown),
    };
    match ctx.orca.json_by(
        ["terminal", "show", "--terminal", handle, "--json"],
        deadline,
    ) {
        Ok(term) => Ok(
            match orca::find_key(&term, "connected").and_then(Value::as_bool) {
                Some(true) => Chat::Connected,
                Some(false) => Chat::Closed,
                None => Chat::Unknown,
            },
        ),
        Err(e) if orca::failure_code(&e) == Some("terminal_handle_stale") => Ok(Chat::Closed),
        Err(e) => Err(e),
    }
}

/// `holder`'s word for `sr task show`; `unknown` when Orca cannot be read.
pub(crate) fn chat_status(ctx: &Ctx, run: &str) -> &'static str {
    holder(ctx, run).map_or("unknown", Chat::as_str)
}
