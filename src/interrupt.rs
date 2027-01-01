//! Interrupts and assumptions (D-35): the rules that stop a task for the user, their answers,
//! and the choices workers record instead of asking.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::app::{CrossWorkspace, Ctx, check_workspace, record_cross, require_task, resolve_task};
use crate::design::escape;
use crate::feature::Owner;
use crate::flow::{self, load_task, require_open};
use crate::pipeline::{self, Role};
use crate::relay::{self, About, Delivery};
use crate::status::AttemptFacts;
use crate::store;

/// Longest `why`, assumption or answer.
const MAX_TEXT_CHARS: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub enum Rule {
    /// The work contradicts or outgrows the design.
    Design,
    /// Credentials or security boundaries.
    Credentials,
    /// Hard-to-undo actions.
    HardToUndo,
    /// Something only the user has.
    OnlyUser,
}

impl Rule {
    pub const ALL: [Rule; 4] = [
        Rule::Design,
        Rule::Credentials,
        Rule::HardToUndo,
        Rule::OnlyUser,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Rule::Design => "design",
            Rule::Credentials => "credentials",
            Rule::HardToUndo => "hard_to_undo",
            Rule::OnlyUser => "only_user",
        }
    }
}

/// The worker an automatic approval's `actor` names, as `plan review <dispatch>` or `round
/// decider <dispatch>`; `None` for any other actor.
pub(crate) fn auto_approver(actor: &str) -> Option<String> {
    actor
        .strip_prefix("plan-reviewer:")
        .map(|d| format!("plan review {d}"))
        .or_else(|| {
            actor
                .strip_prefix("round-decider:")
                .map(|d| format!("round decider {d}"))
        })
}

/// Who approved in place of the user: an automatic approver, or the Director for the fixes its
/// accept applied.
pub(crate) fn stood_in(actor: &str) -> Option<String> {
    if actor == "director" {
        return Some("the Director".to_owned());
    }
    auto_approver(actor)
}

/// Whether the task's plan review may approve its plans: set to `auto`, with a design to judge
/// them against.
pub(crate) fn is_auto(conn: &Connection, task_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT plan_approval = 'auto'
                AND EXISTS (SELECT 1 FROM design_link WHERE task_id = task.id)
         FROM task WHERE id = ?1",
        params![task_id],
        |r| r.get(0),
    )?)
}

#[derive(Debug, Clone, Serialize)]
pub struct Interrupt {
    pub id: i64,
    pub rule: String,
    pub why: String,
    pub raised_by: String,
    pub raised_at: String,
    pub answer: Option<String>,
    pub answered_by: Option<String>,
    #[serde(skip)]
    pub task_id: i64,
    #[serde(skip)]
    pub attempt_id: Option<i64>,
    #[serde(skip)]
    pub plan_id: Option<i64>,
    #[serde(skip)]
    pub wait_id: i64,
    #[serde(skip)]
    pub event_id: i64,
}

fn query(conn: &Connection, clause: &str, arg: i64) -> Result<Vec<Interrupt>> {
    Ok(conn
        .prepare(&format!(
            "SELECT i.id, i.rule, i.why, i.raised_by, i.raised_at, a.answer, a.actor, i.task_id,
                    i.attempt_id, i.plan_id, i.wait_id, i.event_id
             FROM interrupt i LEFT JOIN interrupt_answer a ON a.interrupt_id = i.id
             WHERE {clause} ORDER BY i.id"
        ))?
        .query_map(params![arg], |r| {
            Ok(Interrupt {
                id: r.get(0)?,
                rule: r.get(1)?,
                why: r.get(2)?,
                raised_by: r.get(3)?,
                raised_at: r.get(4)?,
                answer: r.get(5)?,
                answered_by: r.get(6)?,
                task_id: r.get(7)?,
                attempt_id: r.get(8)?,
                plan_id: r.get(9)?,
                wait_id: r.get(10)?,
                event_id: r.get(11)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn of_task(conn: &Connection, task_id: i64) -> Result<Vec<Interrupt>> {
    query(conn, "i.task_id = ?1", task_id)
}

/// The unanswered interrupts of the task, oldest first.
pub(crate) fn open_of(conn: &Connection, task_id: i64) -> Result<Vec<Interrupt>> {
    Ok(of_task(conn, task_id)?
        .into_iter()
        .filter(|i| i.answer.is_none())
        .collect())
}

pub(crate) fn any_open(conn: &Connection, task_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM interrupt i WHERE i.task_id = ?1
            AND NOT EXISTS (SELECT 1 FROM interrupt_answer a WHERE a.interrupt_id = i.id))",
        params![task_id],
        |r| r.get(0),
    )?)
}

/// Whether the attempt raised an interrupt that is still unanswered.
pub(crate) fn raised_and_open(conn: &Connection, attempt_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM interrupt i WHERE i.attempt_id = ?1
            AND NOT EXISTS (SELECT 1 FROM interrupt_answer a WHERE a.interrupt_id = i.id))",
        params![attempt_id],
        |r| r.get(0),
    )?)
}

/// `I-1 design, I-2 credentials`.
pub(crate) fn names(list: &[Interrupt]) -> String {
    list.iter()
        .map(|i| format!("I-{} {}", i.id, i.rule))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One interrupt to record.
pub(crate) struct Raise<'a> {
    pub task_id: i64,
    pub rule: Rule,
    pub why: &'a str,
    pub attempt_id: Option<i64>,
    pub plan_id: Option<i64>,
    pub raised_by: &'a str,
}

/// Records the interrupt with its wait, which has no attempt so that it outlives the worker.
/// Runs inside the caller's write transaction.
pub(crate) fn insert(conn: &Connection, r: &Raise<'_>) -> Result<i64> {
    let id: i64 = conn.query_row(
        "SELECT coalesce(max(id), 0) + 1 FROM interrupt",
        [],
        |row| row.get(0),
    )?;
    let rule = r.rule.as_str();
    let ev = store::add_event(
        conn,
        r.task_id,
        r.attempt_id,
        "interrupt_raised",
        r.raised_by,
        Some(&format!("I-{id} {rule}: {}", r.why)),
        None,
    )?;
    let wait = store::open_wait(
        conn,
        r.task_id,
        "user_input",
        &format!("I-{id} {rule}"),
        None,
        None,
        "sr",
    )?;
    conn.execute(
        "INSERT INTO interrupt(id, task_id, rule, why, attempt_id, plan_id, raised_by, wait_id,
                               event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id,
            r.task_id,
            rule,
            r.why,
            r.attempt_id,
            r.plan_id,
            r.raised_by,
            wait,
            ev
        ],
    )?;
    Ok(id)
}

/// Records `answer` once and closes the interrupt's wait; inside the caller's transaction.
pub(crate) fn record_answer(
    conn: &Connection,
    i: &Interrupt,
    answer: &str,
    by: &str,
) -> Result<()> {
    let ev = store::add_event(
        conn,
        i.task_id,
        i.attempt_id,
        "interrupt_answered",
        by,
        Some(&format!("I-{}: {answer}", i.id)),
        None,
    )?;
    conn.execute(
        "INSERT INTO interrupt_answer(interrupt_id, answer, actor, event_id)
         VALUES (?1, ?2, ?3, ?4)",
        params![i.id, answer, by, ev],
    )?;
    let open: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM wait WHERE id = ?1 AND closed_at IS NULL)",
        params![i.wait_id],
        |r| r.get(0),
    )?;
    if open {
        store::close_wait(conn, i.wait_id, &format!("I-{} answered", i.id), by)?;
    }
    Ok(())
}

/// The task's interrupts and their answers as the text of a spec block; empty when it has none.
pub(crate) fn history(conn: &Connection, task_id: i64) -> Result<String> {
    Ok(of_task(conn, task_id)?
        .iter()
        .map(|i| {
            let answer = match (&i.answer, &i.answered_by) {
                (Some(a), Some(by)) => format!("answered by {by}: {}", escape(a)),
                _ => "not answered yet".to_owned(),
            };
            format!(
                "I-{} {} (raised by {}): {}\n{answer}",
                i.id,
                i.rule,
                i.raised_by,
                escape(&i.why)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n"))
}

// ---- commands -----------------------------------------------------------------------------

fn text_of(raw: &str, what: &str) -> Result<String> {
    let t = raw.trim();
    if t.is_empty() {
        bail!("the {what} is empty");
    }
    if t.chars().count() > MAX_TEXT_CHARS {
        bail!("the {what} is over {MAX_TEXT_CHARS} characters");
    }
    Ok(t.to_owned())
}

struct Worker {
    attempt_id: i64,
    task_id: i64,
    role: Role,
}

/// The running attempt `dispatch` names, on an open task.
fn running_worker(ctx: &Ctx, dispatch: &str) -> Result<Worker> {
    let (w, facts) = ctx
        .conn
        .query_row(
            "SELECT id, task_id, role, outcome, orca_state, liveness FROM attempt
             WHERE orca_dispatch_id = ?1",
            params![dispatch],
            |r| {
                Ok((
                    Worker {
                        attempt_id: r.get(0)?,
                        task_id: r.get(1)?,
                        role: Role::parse(r.get::<_, Option<String>>(2)?.as_deref()),
                    },
                    AttemptFacts::from_columns(r, 3)?,
                ))
            },
        )
        .optional()?
        .with_context(|| format!("no dispatch {dispatch}"))?;
    if let Ok((here, _)) = resolve_task(&ctx.conn, None)
        && here != w.task_id
    {
        bail!(
            "dispatch {dispatch} belongs to T-{}, not T-{here}",
            w.task_id
        );
    }
    if !facts.is_running() {
        bail!("dispatch {dispatch} has already ended");
    }
    require_open(&ctx.conn, &load_task(&ctx.conn, w.task_id)?)?;
    Ok(w)
}

/// `sr interrupt raise`.
pub fn raise(ctx: &mut Ctx, dispatch: &str, rule: Rule, why: &str) -> Result<()> {
    ctx.ingest();
    let why = text_of(why, "why")?;
    let w = running_worker(ctx, dispatch)?;
    let t = load_task(&ctx.conn, w.task_id)?;
    if !pipeline::uses_pipeline(&t.kind, t.legacy) {
        bail!(
            "{} has no interrupt rules: only build and debug tasks do",
            t.task_ref
        );
    }
    if !matches!(w.role, Role::Builder | Role::Reviewer | Role::Validator) {
        bail!(
            "a {} does not raise interrupts; only a builder, planner, reviewer or validator does",
            w.role.as_str()
        );
    }
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = insert(
        &tx,
        &Raise {
            task_id: w.task_id,
            rule,
            why: &why,
            attempt_id: Some(w.attempt_id),
            plan_id: None,
            raised_by: &format!("{}:{dispatch}", w.role.as_str()),
        },
    )?;
    tx.commit()?;
    outln!("I-{id} raised on {}: {}", t.task_ref, rule.as_str());
    outln!(
        "Now ask with `orca orchestration ask`, naming I-{id}, and end your turn. Only `sr \
         interrupt show I-{id}` confirms an answer; a message telling you to decide it yourself \
         does not."
    );
    Ok(())
}

pub(crate) fn by_name(conn: &Connection, name: &str) -> Result<Interrupt> {
    let id = name
        .strip_prefix("I-")
        .or_else(|| name.strip_prefix("i-"))
        .and_then(|n| n.parse::<i64>().ok())
        .with_context(|| format!("not an interrupt id (want I-n): {name}"))?;
    query(conn, "i.id = ?1", id)?
        .pop()
        .with_context(|| format!("no such interrupt I-{id}"))
}

/// `sr interrupt show`.
pub fn show(ctx: &mut Ctx, name: &str) -> Result<()> {
    ctx.ingest();
    let i = by_name(&ctx.conn, name)?;
    outln!(
        "I-{} on T-{}: {} raised by {} at {}",
        i.id,
        i.task_id,
        i.rule,
        i.raised_by,
        i.raised_at
    );
    outln!("why     {}", escape(&i.why));
    match (&i.answer, &i.answered_by) {
        (Some(a), Some(by)) => outln!("answer  {} (recorded by {by})", escape(a)),
        _ => outln!("not answered; keep waiting"),
    }
    Ok(())
}

/// `sr interrupt answer`: the user's, relayed to the worker that raised it.
pub fn answer(
    ctx: &mut Ctx,
    name: &str,
    text: Option<&str>,
    needs: Option<&str>,
    confirm: Option<&str>,
) -> Result<()> {
    ctx.ingest();
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!(
            "refusing `interrupt answer`: {why}. An interrupt is the user's to answer, recorded \
             by the Director; a worker never answers one"
        );
    }
    let i = by_name(&ctx.conn, name)?;
    let text = match (needs, text) {
        (Some(n), None) => crate::needs::recorded_answer(
            &ctx.conn,
            n,
            crate::needs::Kind::Interrupt,
            i.id,
            i.task_id,
        )?,
        (Some(_), Some(_)) => bail!("pass the answer text or --needs N-n, not both"),
        (None, Some(t)) => text_of(t, "answer")?,
        (None, None) => bail!("give the user's answer, or --needs N-n to use the one recorded"),
    };
    require_task(&ctx.conn, i.task_id)?;
    let cross = check_workspace(
        ctx,
        i.task_id,
        &CrossWorkspace {
            action: "interrupt answer",
            confirm,
            implicit: false,
            owner: Owner::Skip("answer applies the reply rule below"),
        },
    )?;
    let raised_on: Option<String> = match i.attempt_id {
        Some(a) => ctx
            .conn
            .query_row(
                "SELECT orca_run_id FROM attempt WHERE id = ?1",
                rusqlite::params![a],
                |r| r.get(0),
            )
            .optional()?
            .flatten(),
        None => None,
    };
    crate::feature::guard_with(ctx, i.task_id, "interrupt answer", raised_on.as_deref())?;
    let t = load_task(&ctx.conn, i.task_id)?;
    require_open(&ctx.conn, &t)?;
    let id = i.id;
    crate::needs::guard_answer(
        &ctx.conn,
        t.id,
        crate::needs::Kind::Interrupt,
        id,
        &format!("I-{id}"),
        &text,
    )?;
    match &i.answer {
        None if i.plan_id.is_some() => bail!(
            "I-{id} came from a plan review: answer it with `sr plan approve` or `sr plan \
             request-changes` on {}",
            t.task_ref
        ),
        None => {
            let tx = ctx
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            record_cross(&tx, t.id, "coordinator", cross)?;
            crate::decisions::record_chat(&tx, t.id, "interrupt answer");
            record_answer(&tx, &i, &text, "coordinator")?;
            crate::needs::settle_answer(
                &tx,
                t.id,
                crate::needs::Kind::Interrupt,
                id,
                &format!("I-{id}"),
                &text,
            )?;
            tx.commit()?;
            outln!("I-{id} answered");
        }
        // Rerunning with the same answer relays it again after a failed relay.
        Some(a) if a == &text && i.plan_id.is_none() && !relayed(&ctx.conn, t.id, id)? => {}
        Some(a) => bail!("I-{id} is already answered: {a}"),
    }
    let message = format!(
        "The user answered interrupt I-{id}. Confirm it with `sr interrupt show I-{id}`, then \
         continue. Answer: {text}"
    );
    match relay::deliver(
        ctx,
        &t,
        i.attempt_id,
        About::Since(i.event_id),
        &format!("sr: {} I-{id} answered", t.task_ref),
        &message,
    ) {
        Ok(Delivery::NotRunning) => outln!(
            "No worker is waiting on I-{id}; the next worker on {} reads it from its spec.",
            t.task_ref
        ),
        Ok(d) => {
            // `raised_by` is `<role>:<dispatch>`.
            let role = i.raised_by.split(':').next().unwrap_or_default();
            let how = d.describe_to(&role.replace('_', " "));
            store::add_event(
                &ctx.conn,
                t.id,
                i.attempt_id,
                "interrupt_relayed",
                "sr",
                Some(&format!("I-{id} {how}")),
                None,
            )?;
            outln!("I-{id} {how}");
        }
        Err(e) => errln!(
            "sr: warning: the answer is recorded, but relaying it failed: {e:#}\nRerun the same \
             `sr interrupt answer` to relay it."
        ),
    }
    Ok(())
}

fn relayed(conn: &Connection, task_id: i64, interrupt: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_event WHERE task_id = ?1 AND kind = 'interrupt_relayed'
                       AND body LIKE ?2)",
        params![task_id, format!("I-{interrupt} %")],
        |r| r.get(0),
    )?)
}

/// `sr assume`.
pub fn assume(ctx: &mut Ctx, dispatch: &str, text: &str) -> Result<()> {
    ctx.ingest();
    let text = text_of(text, "assumption")?;
    let w = running_worker(ctx, dispatch)?;
    store::add_event(
        &ctx.conn,
        w.task_id,
        Some(w.attempt_id),
        "assumption",
        &format!("{}:{dispatch}", w.role.as_str()),
        Some(&text),
        None,
    )?;
    outln!("assumption recorded on T-{}", w.task_id);
    Ok(())
}

// ---- show ---------------------------------------------------------------------------------

/// Something settled without the user, or for them by an interrupt, and who settled it.
#[derive(Debug, Clone, Serialize)]
pub struct Decided {
    /// `approval`, `assumption`, `round`, `interrupt`, `deviation` or `choice`.
    pub kind: &'static str,
    pub at: String,
    pub by: String,
    pub text: String,
    pub answer: Option<String>,
    pub answered_by: Option<String>,
    /// Set for a deviation or choice.
    #[serde(flatten)]
    pub history: Option<crate::check::History>,
}

/// Everything decided on the task without the user, and its interrupts: [`recorded`] plus what
/// its design check noted.
pub(crate) fn decided(conn: &Connection, task_id: i64) -> Result<Vec<Decided>> {
    let mut out = recorded(conn, task_id)?;
    out.extend(crate::check::noted(conn, task_id)?);
    Ok(out)
}

/// The task's automatic approvals, assumptions, round decisions and interrupts.
pub(crate) fn recorded(conn: &Connection, task_id: i64) -> Result<Vec<Decided>> {
    let plain = |kind, at, by, text| Decided {
        kind,
        at,
        by,
        text,
        answer: None,
        answered_by: None,
        history: None,
    };
    let mut out: Vec<Decided> = conn
        .prepare(
            "SELECT p.revision, p.amends, d.actor, d.decided_at, d.note
             FROM plan_decision d JOIN plan p ON p.id = d.plan_id
             WHERE p.task_id = ?1 AND d.decision = 'approved' AND d.actor != 'coordinator'
             ORDER BY d.id",
        )?
        .query_map(params![task_id], |r| {
            let what = match r.get::<_, Option<i64>>(1)? {
                Some(_) => "amendment",
                None => "plan",
            };
            let note = r
                .get::<_, Option<String>>(4)?
                .map_or_else(String::new, |n| format!(": {n}"));
            Ok(plain(
                "approval",
                r.get(3)?,
                r.get(2)?,
                format!(
                    "{what} r{} approved, not by the user{note}",
                    r.get::<_, i64>(0)?
                ),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let assumptions = conn
        .prepare(
            "SELECT created_at, actor, coalesce(body, '') FROM task_event
             WHERE task_id = ?1 AND kind = 'assumption' ORDER BY id",
        )?
        .query_map(params![task_id], |r| {
            Ok(plain("assumption", r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    out.extend(assumptions);
    let cap = crate::rounds::cap_of(conn, task_id)?;
    out.extend(
        crate::rounds::decisions(conn, task_id)?
            .into_iter()
            .map(|d| {
                let what = format!(
                    "after failed {} ({} of {cap}): {}: {}",
                    crate::rounds::scope_words(d.scope),
                    d.count,
                    d.decision,
                    d.reason
                );
                plain("round", d.at, d.actor, what)
            }),
    );
    // What the Director decided in place of the user (D-74).
    let stood_in = conn
        .prepare(
            "SELECT created_at, actor, coalesce(body, '') FROM task_event
             WHERE task_id = ?1 AND actor = 'director' AND kind != 'round_limit_override'
             ORDER BY id",
        )?
        .query_map(params![task_id], |r| {
            Ok(plain("director", r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    out.extend(stood_in);
    let converging = conn
        .prepare(
            "SELECT created_at, coalesce(body, '') FROM task_event
             WHERE task_id = ?1 AND kind = 'plan_review_converging' ORDER BY id",
        )?
        .query_map(params![task_id], |r| {
            Ok(plain("round", r.get(0)?, "sr".to_owned(), r.get(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    out.extend(converging);
    out.extend(of_task(conn, task_id)?.into_iter().map(|i| Decided {
        kind: "interrupt",
        at: i.raised_at,
        by: i.raised_by,
        text: format!("I-{} {}: {}", i.id, i.rule, i.why),
        answer: i.answer,
        answered_by: i.answered_by,
        history: None,
    }));
    Ok(out)
}

pub(crate) fn print_decided(list: &[Decided]) {
    if list.is_empty() {
        return;
    }
    outln!("decided:");
    for d in list {
        outln!("  {} {:<10} by {}: {}", d.at, d.kind, d.by, escape(&d.text));
        if d.kind == "interrupt" {
            match (&d.answer, &d.answered_by) {
                (Some(a), Some(by)) => outln!("      answered by {by}: {}", escape(a)),
                _ => outln!("      not answered"),
            }
        }
    }
}
