//! Getting a message from sr to a running worker, whether or not it still has a question open.

use std::collections::HashMap;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::app::Ctx;
use crate::db;
use crate::flow::TaskRow;
use crate::status::AttemptFacts;
use crate::store;

/// How a message reached the worker.
pub(crate) enum Delivery {
    /// The answer to its open question.
    Answered(i64),
    /// A further reply to a question already answered, such as by Orca itself.
    Again(i64),
    /// `orca orchestration send` to its dispatch.
    Sent(String),
    NotRunning,
}

impl Delivery {
    pub(crate) fn describe(&self) -> String {
        self.describe_to("author")
    }

    /// As `describe`, naming the recipient's role.
    pub(crate) fn describe_to(&self, who: &str) -> String {
        match self {
            Delivery::Answered(q) => format!("sent to the {who} as the answer to Q-{q}"),
            Delivery::Again(q) => format!("sent to the {who} as another reply to Q-{q}"),
            Delivery::Sent(d) => format!("sent to the {who} by message to {d}"),
            Delivery::NotRunning => "not sent: no worker runs".to_owned(),
        }
    }
}

/// What a message to a worker is about, which decides the question it may answer.
pub(crate) enum About<'a> {
    /// Plan revision `rev`, of hash `sha`, submitted at event `after`.
    Plan { rev: i64, sha: &'a str, after: i64 },
    /// Whatever the worker asked first after event `after`.
    Since(i64),
}

/// The shortest hash prefix that names a revision in a worker's question.
const SHA_NAMED_MIN: usize = 7;

/// Whether `text` asks about plan revision `rev`: it names the hash, or `r<rev>` and approval.
/// This only routes messages; it approves nothing.
fn names_plan(text: &str, rev: i64, sha: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let words = || text.split(|c: char| !c.is_ascii_alphanumeric());
    let tag = format!("r{rev}");
    words().any(|w| w.len() >= SHA_NAMED_MIN && sha.starts_with(w))
        || (text.contains("approv") && words().any(|w| w == tag))
}

/// The first question `attempt` asked about `about`, while it still runs: its id, Orca message
/// id and whether it is open.
pub(crate) fn first_question(
    conn: &Connection,
    attempt: Option<i64>,
    about: About<'_>,
) -> Result<Option<(i64, String, bool)>> {
    let Some(aid) = attempt else {
        return Ok(None);
    };
    Ok(first_questions(conn, &[(aid, about)])?.remove(&aid))
}

/// `first_question` of each attempt, which is named at most once.
pub(crate) fn first_questions(
    conn: &Connection,
    asked_about: &[(i64, About<'_>)],
) -> Result<HashMap<i64, (i64, String, bool)>> {
    let ids: Vec<i64> = asked_about.iter().map(|(aid, _)| *aid).collect();
    let attempts = db::by_id(
        conn,
        "SELECT id, outcome, orca_state, liveness FROM attempt
         WHERE id IN (SELECT value FROM json_each(?1))",
        &ids,
        |r| AttemptFacts::from_columns(r, 1),
    )?;
    let mut asked = db::by_id(
        conn,
        &format!(
            "SELECT q.attempt_id, q.id, q.orca_message_id, {}, q.text,
                    (SELECT max(e.id) FROM task_event e WHERE e.attempt_id = q.attempt_id
                     AND e.kind = 'question' AND e.orca_message_id = q.orca_message_id)
             FROM question q
             WHERE q.attempt_id IN (SELECT value FROM json_each(?1)) AND q.kind = 'question'
               AND q.orca_message_id IS NOT NULL
             ORDER BY q.id",
            store::OPEN_QUESTION_Q
        ),
        &ids,
        |r| {
            Ok((
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, bool>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        },
    )?;
    let mut out = HashMap::new();
    for (aid, about) in asked_about {
        let running = attempts
            .get(aid)
            .with_context(|| format!("no such attempt {aid}"))?[0]
            .is_running();
        if !running {
            continue;
        }
        let after = match about {
            About::Plan { after, .. } | About::Since(after) => *after,
        };
        let first =
            asked
                .remove(aid)
                .unwrap_or_default()
                .into_iter()
                .find(|(_, _, _, text, event)| {
                    event.is_some_and(|e| e > after)
                        && match about {
                            About::Plan { rev, sha, .. } => names_plan(text, *rev, sha),
                            About::Since(_) => true,
                        }
                });
        if let Some((id, msg, open, ..)) = first {
            out.insert(*aid, (id, msg, open));
        }
    }
    Ok(out)
}

/// `first_question`, only while it is open.
pub(crate) fn open_question(
    conn: &Connection,
    attempt: Option<i64>,
    about: About<'_>,
) -> Result<Option<(i64, String)>> {
    Ok(first_question(conn, attempt, about)?
        .filter(|(_, _, open)| *open)
        .map(|(qid, msg, _)| (qid, msg)))
}

/// Delivers `text` to the worker of `attempt`, preferring its question about `about`. An error
/// means nothing is known to have reached it.
pub(crate) fn deliver(
    ctx: &mut Ctx,
    t: &TaskRow,
    attempt: Option<i64>,
    about: About<'_>,
    subject: &str,
    text: &str,
) -> Result<Delivery> {
    let Some(aid) = attempt else {
        return Ok(Delivery::NotRunning);
    };
    let (dispatch, run, facts): (String, Option<String>, AttemptFacts) = ctx.conn.query_row(
        "SELECT orca_dispatch_id, orca_run_id, outcome, orca_state, liveness FROM attempt
         WHERE id = ?1",
        params![aid],
        |r| Ok((r.get(0)?, r.get(1)?, AttemptFacts::from_columns(r, 2)?)),
    )?;
    if !facts.is_running() {
        return Ok(Delivery::NotRunning);
    }
    match first_question(&ctx.conn, attempt, about)? {
        Some((qid, msg, true)) => {
            reply(ctx, t, aid, &msg, text)?;
            store::record_answer(&ctx.conn, qid, text, "coordinator")?;
            return Ok(Delivery::Answered(qid));
        }
        Some((qid, msg, false)) => match reply(ctx, t, aid, &msg, text) {
            Ok(()) => return Ok(Delivery::Again(qid)),
            Err(e) => errln!("sr: warning: Orca refused a second reply to Q-{qid}: {e:#}"),
        },
        None => {}
    }
    let run = run.or_else(|| t.run_id.clone());
    let to = format!("dispatch:{dispatch}");
    let mut cmd = vec![
        "orchestration",
        "send",
        "--to",
        to.as_str(),
        "--subject",
        subject,
        "--body",
        text,
        "--json",
    ];
    if let Some(r) = run.as_deref() {
        crate::bind::guard_reply(ctx, &t.task_ref, r, t.ws_run.as_deref())?;
        cmd.extend(["--run", r]);
    }
    ctx.orca.run(&cmd)?;
    Ok(Delivery::Sent(dispatch))
}

fn reply(ctx: &mut Ctx, t: &TaskRow, attempt: i64, msg: &str, text: &str) -> Result<()> {
    let run = crate::bind::checked_reply_run(ctx, t, Some(attempt), msg)?;
    let mut cmd = vec![
        "orchestration",
        "reply",
        "--id",
        msg,
        "--body",
        text,
        "--json",
    ];
    if let Some(r) = run.as_deref() {
        cmd.extend(["--run", r]);
    }
    ctx.orca.run(&cmd)?;
    Ok(())
}

/// Requested changes whose relay failed, not sent since, to an author still running.
pub(crate) struct OwedChanges {
    pub attempt: Option<i64>,
    pub rev: i64,
    /// The revision's event.
    pub after: i64,
    pub sha: String,
    pub text: String,
}

pub(crate) fn owed_changes(conn: &Connection, task_id: i64) -> Result<Option<OwedChanges>> {
    Ok(conn
        .query_row(
            "SELECT p.attempt_id, p.revision, p.event_id, coalesce(f.body, ''),
                    a.outcome, a.orca_state, a.liveness, p.sha256
             FROM plan p JOIN plan_decision d ON d.plan_id = p.id
             JOIN attempt a ON a.id = p.attempt_id
             JOIN task_event f ON f.task_id = p.task_id AND f.kind = 'plan_changes_relay_failed'
                              AND f.id > d.event_id
             WHERE p.task_id = ?1 AND d.decision = 'changes_requested'
               AND p.revision = (SELECT max(revision) FROM plan WHERE task_id = p.task_id)
               AND NOT EXISTS (SELECT 1 FROM task_event e WHERE e.task_id = p.task_id
                               AND e.kind = 'plan_changes_relayed' AND e.id > d.event_id)
             ORDER BY f.id DESC LIMIT 1",
            params![task_id],
            |r| {
                let owed = OwedChanges {
                    attempt: r.get(0)?,
                    rev: r.get(1)?,
                    after: r.get(2)?,
                    text: r.get(3)?,
                    sha: r.get(7)?,
                };
                Ok((owed, AttemptFacts::from_columns(r, 4)?))
            },
        )
        .optional()?
        .filter(|(_, facts)| facts.is_running())
        .map(|(owed, _)| owed))
}

/// `sr answer` on the plan's own question relays a decision whose relay failed.
pub(crate) fn answered_by_hand(conn: &Connection, task_id: i64, question: i64) -> Result<()> {
    type Latest = (Option<i64>, i64, i64, String, i64, String);
    let latest: Option<Latest> = conn
        .query_row(
            "SELECT p.attempt_id, p.revision, p.event_id, d.decision, d.event_id, p.sha256
             FROM plan p JOIN plan_decision d ON d.plan_id = p.id
             WHERE p.task_id = ?1
               AND p.revision = (SELECT max(revision) FROM plan WHERE task_id = p.task_id)",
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
    let Some((attempt, rev, after, decision, decided, sha)) = latest else {
        return Ok(());
    };
    let (failed, sent) = if decision == "approved" {
        ("plan_relay_failed", "plan_approval_relayed")
    } else {
        ("plan_changes_relay_failed", "plan_changes_relayed")
    };
    let owed: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_event WHERE task_id = ?1 AND kind = ?2 AND id > ?4)
            AND NOT EXISTS(SELECT 1 FROM task_event WHERE task_id = ?1 AND kind = ?3 AND id > ?4)",
        params![task_id, failed, sent, decided],
        |r| r.get(0),
    )?;
    let about = About::Plan {
        rev,
        sha: &sha,
        after,
    };
    if owed && first_question(conn, attempt, about)?.is_some_and(|q| q.0 == question) {
        store::add_event(
            conn,
            task_id,
            attempt,
            sent,
            "coordinator",
            Some(&format!("r{rev}: answered as Q-{question}")),
            None,
        )?;
    }
    Ok(())
}

/// Whether findings sent to an author have replaced the approved latest revision: any since an
/// automatic approval's revision was submitted, else only those since the user's decision.
pub(crate) fn approval_replaced(conn: &Connection, task_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM plan p JOIN plan_decision d ON d.plan_id = p.id
             JOIN task_event e ON e.task_id = p.task_id AND e.kind = 'plan_findings_sent'
               AND e.id > CASE WHEN d.actor LIKE 'plan-reviewer:%' THEN p.event_id
                               ELSE d.event_id END
             WHERE p.task_id = ?1 AND d.decision = 'approved'
               AND p.revision = (SELECT max(revision) FROM plan WHERE task_id = p.task_id))",
        params![task_id],
        |r| r.get(0),
    )?)
}

/// Whether the attempt wrote a plan whose approval sr still owes it: an automatic approval, or
/// one whose relay failed, that no findings have replaced.
pub(crate) fn owed_approval(conn: &Connection, attempt_id: i64) -> Result<bool> {
    let task: Option<i64> = conn
        .query_row(
            "SELECT p.task_id FROM plan p JOIN plan_decision d ON d.plan_id = p.id
             WHERE p.attempt_id = ?1 AND d.decision = 'approved'
               AND p.revision = (SELECT max(revision) FROM plan WHERE task_id = p.task_id)
               AND (d.actor LIKE 'plan-reviewer:%'
                    OR EXISTS (SELECT 1 FROM task_event e WHERE e.task_id = p.task_id
                               AND e.kind = 'plan_relay_failed' AND e.id > d.event_id))
               AND NOT EXISTS (SELECT 1 FROM task_event e WHERE e.task_id = p.task_id
                               AND e.kind = 'plan_approval_relayed' AND e.id > d.event_id)",
            params![attempt_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match task {
        Some(t) => !approval_replaced(conn, t)?,
        None => false,
    })
}

/// Whether the attempt is rightly waiting: an idle notice about it then needs no one.
pub(crate) fn rightly_waiting(conn: &Connection, attempt_id: i64) -> Result<bool> {
    let undecided: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM plan p
             WHERE p.attempt_id = ?1
               AND p.revision = (SELECT max(revision) FROM plan WHERE task_id = p.task_id)
               AND NOT EXISTS (SELECT 1 FROM plan_decision d WHERE d.plan_id = p.id)
               AND NOT EXISTS (SELECT 1 FROM task_event e WHERE e.task_id = p.task_id
                               AND e.kind = 'plan_findings_sent' AND e.id > p.event_id))",
        params![attempt_id],
        |r| r.get(0),
    )?;
    let task: i64 = conn.query_row(
        "SELECT task_id FROM attempt WHERE id = ?1",
        params![attempt_id],
        |r| r.get(0),
    )?;
    Ok(undecided
        || owed_changes(conn, task)?.is_some_and(|o| o.attempt == Some(attempt_id))
        || owed_approval(conn, attempt_id)?
        || crate::interrupt::raised_and_open(conn, attempt_id)?)
}
