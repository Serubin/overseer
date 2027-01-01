//! Idempotent ingest of Orca's inbox and worker list (D-2). Never calls `orca orchestration check`.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::orca::{self, Orca};
use crate::status::AttemptFacts;
use crate::store;

const ACTOR: &str = "orca";
const INBOX_LIMIT: &str = "500";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub new_messages: usize,
    pub applied: usize,
    pub worker_updates: usize,
    pub waits_closed: usize,
    /// `ingest` asked Orca: it does not when `sr` knows no run.
    pub called_orca: bool,
    /// Listed runs Orca answered `run_not_found` for; their workers were not read.
    pub forgotten: Vec<String>,
}

/// Reads Orca state for every run `sr` knows and applies it.
pub fn ingest(conn: &mut Connection, orca: &Orca) -> Result<Stats> {
    let runs = known_runs(conn)?;
    if runs.messages.is_empty() {
        return Ok(Stats::default());
    }
    let inbox = orca.json([
        "orchestration",
        "inbox",
        "--json",
        "--full",
        "--limit",
        INBOX_LIMIT,
    ])?;
    let mut workers = Vec::new();
    let mut forgotten = Vec::new();
    for run in &runs.listed {
        match list_workers(orca, run) {
            Ok(rows) => workers.extend(rows),
            Err(e) if orca::failure_code(&e) == Some("run_not_found") => {
                forgotten.push(run.clone());
            }
            Err(e) => return Err(e),
        }
    }
    let mut stats = apply(conn, &inbox, &workers, &runs.messages)?;
    stats.forgotten = forgotten;
    stats.called_orca = true;
    Ok(stats)
}

/// Every worker of `run`, only when every page was read.
fn list_workers(orca: &Orca, run: &str) -> Result<Vec<Value>> {
    let mut workers = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = vec![
            "orchestration".to_owned(),
            "worker-list".into(),
            "--json".into(),
            "--run".into(),
            run.to_owned(),
            "--limit".into(),
            "100".into(),
        ];
        if let Some(c) = &cursor {
            args.push("--cursor".into());
            args.push(c.clone());
        }
        let page = orca.json(&args)?;
        if let Some(rows) = page.get("workers").and_then(Value::as_array) {
            workers.extend(rows.iter().cloned());
        }
        cursor = page
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_owned);
        if cursor.is_none() {
            return Ok(workers);
        }
    }
}

/// The runs `sr` dispatched on, as two sets.
struct Runs {
    /// Runs whose inbox messages are kept: every run sr ever dispatched on.
    messages: BTreeSet<String>,
    /// Runs whose workers are listed: the workspace runs, plus the runs of attempts in flight.
    listed: BTreeSet<String>,
}

fn run_set(conn: &Connection, sql: &str) -> Result<BTreeSet<String>> {
    Ok(conn
        .prepare(sql)?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<BTreeSet<String>>>()?)
}

/// Whether `ingest` would ask Orca.
pub(crate) fn knows_a_run(conn: &Connection) -> Result<bool> {
    Ok(!known_runs(conn)?.messages.is_empty())
}

fn known_runs(conn: &Connection) -> Result<Runs> {
    let messages = run_set(
        conn,
        "SELECT orca_run_id FROM workspace WHERE orca_run_id IS NOT NULL
         UNION SELECT orca_run_id FROM task WHERE orca_run_id IS NOT NULL
         UNION SELECT orca_run_id FROM attempt WHERE orca_run_id IS NOT NULL",
    )?;
    let listed = run_set(
        conn,
        &format!(
            "SELECT orca_run_id FROM workspace WHERE orca_run_id IS NOT NULL
             UNION SELECT orca_run_id FROM attempt
               WHERE orca_run_id IS NOT NULL AND {}",
            crate::bind::RUNNING_SQL
        ),
    )?;
    Ok(Runs { messages, listed })
}

#[derive(Debug)]
struct Msg {
    id: String,
    run_id: Option<String>,
    kind: String,
    from: Option<String>,
    to: Option<String>,
    subject: Option<String>,
    body: Option<String>,
    payload: Option<Value>,
    thread_id: Option<String>,
    created_at: Option<String>,
}

fn s(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .map(str::to_owned)
}

fn parse_msg(v: &Value) -> Option<Msg> {
    let payload = match v.get("payload") {
        Some(Value::String(p)) => serde_json::from_str(p).ok(),
        Some(Value::Null) | None => None,
        Some(other) => Some(other.clone()),
    };
    Some(Msg {
        id: s(v, &["id"])?,
        run_id: s(v, &["run_id", "runId"]),
        kind: s(v, &["type"])?,
        from: s(v, &["from_handle", "from"]),
        to: s(v, &["to_handle", "to"]),
        subject: s(v, &["subject"]),
        body: s(v, &["body"]),
        payload,
        thread_id: s(v, &["thread_id", "threadId"]),
        created_at: s(v, &["created_at", "createdAt"]),
    })
}

impl Msg {
    fn payload_str(&self, key: &str) -> Option<&str> {
        self.payload.as_ref()?.get(key)?.as_str()
    }

    fn dispatch_id(&self) -> Option<String> {
        if let Some(d) = self.payload_str("dispatchId") {
            return Some(d.to_owned());
        }
        [&self.from, &self.to]
            .into_iter()
            .flatten()
            .find_map(|h| h.strip_prefix("dispatch:").map(str::to_owned))
    }
}

/// Applies one inbox read and worker list in a single transaction. Same input twice is a no-op.
pub fn apply(
    conn: &mut Connection,
    inbox: &Value,
    workers: &[Value],
    runs: &BTreeSet<String>,
) -> Result<Stats> {
    let tx = conn.transaction()?;
    let mut stats = Stats::default();

    let messages = inbox
        .get("messages")
        .and_then(Value::as_array)
        .context("inbox output has no messages array")?;
    for raw in messages {
        let Some(m) = parse_msg(raw) else { continue };
        if !m.run_id.as_ref().is_some_and(|r| runs.contains(r)) {
            continue;
        }
        stats.new_messages += tx.execute(
            "INSERT OR IGNORE INTO orca_message
             (id, run_id, type, from_handle, to_handle, subject, body, payload, thread_id, created_at, raw)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                m.id,
                m.run_id,
                m.kind,
                m.from,
                m.to,
                m.subject,
                m.body,
                m.payload.as_ref().map(Value::to_string),
                m.thread_id,
                m.created_at,
                raw.to_string()
            ],
        )?;
    }

    let pending: Vec<String> = tx
        .prepare(
            "SELECT raw FROM orca_message
             WHERE id NOT IN (SELECT message_id FROM orca_message_applied)
             ORDER BY created_at, rowid",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for raw in pending {
        let v: Value = serde_json::from_str(&raw)?;
        let m = parse_msg(&v).context("stored orca message no longer parses")?;
        if apply_message(&tx, &m)? {
            tx.execute(
                "INSERT INTO orca_message_applied(message_id) VALUES (?1)",
                params![m.id],
            )?;
            stats.applied += 1;
        }
    }

    for w in workers {
        if apply_worker(&tx, w)? {
            stats.worker_updates += 1;
        }
    }
    stats.waits_closed = close_waits_of_ended_attempts(&tx)?;
    tx.commit()?;
    Ok(stats)
}

/// Returns false when the message's dispatch is not (yet) one of ours, so it is retried later.
fn apply_message(conn: &Connection, m: &Msg) -> Result<bool> {
    // A watch's status message or a wake (D-47) touches no task and is never retried.
    if m.payload
        .as_ref()
        .is_some_and(|p| p.get("sr_watch").is_some() || p.get("sr_wake").is_some())
    {
        return Ok(true);
    }
    let Some(dispatch) = m.dispatch_id() else {
        return Ok(false);
    };
    let attempt: Option<(i64, i64)> = conn
        .query_row(
            "SELECT id, task_id FROM attempt WHERE orca_dispatch_id = ?1",
            params![dispatch],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((attempt_id, task_id)) = attempt else {
        return Ok(false);
    };
    let ev = |kind: &str, body: Option<&str>| {
        store::add_event(
            conn,
            task_id,
            Some(attempt_id),
            kind,
            ACTOR,
            body,
            Some(&m.id),
        )
    };

    let from_coordinator = m.from.as_deref().is_some_and(|f| f.starts_with("run:"));
    if from_coordinator && let Some(thread) = &m.thread_id {
        let q: Option<i64> = conn
            .query_row(
                "SELECT id FROM question WHERE orca_message_id = ?1",
                params![thread],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(qid) = q {
            let reply = m.body.as_deref().unwrap_or("");
            if !store::record_answer(conn, qid, reply, "orca-reply")?
                && conn.query_row(
                    "SELECT closed_at IS NOT NULL FROM question WHERE id = ?1",
                    params![qid],
                    |r| r.get::<_, bool>(0),
                )?
            {
                // The reply really went out, so keep it; the question stays closed.
                ev("answered_after_close", Some(&format!("Q-{qid}: {reply}")))?;
            }
            return Ok(true);
        }
    }

    // Orca reports a worker that stopped without reporting; one sr knows is waiting is fine.
    if m.kind == "escalation"
        && m.payload_str("stopReason") == Some("finished")
        && crate::relay::rightly_waiting(conn, attempt_id)?
    {
        ev("worker_idle", m.subject.as_deref())?;
        return Ok(true);
    }

    match m.kind.as_str() {
        "question" | "escalation" => {
            let text = m
                .payload_str("question")
                .or(m.body.as_deref())
                .or(m.subject.as_deref())
                .unwrap_or("")
                .to_owned();
            let options = m
                .payload
                .as_ref()
                .and_then(|p| p.get("options"))
                .filter(|o| o.as_array().is_some_and(|a| !a.is_empty()))
                .map(Value::to_string);
            let text = if m.kind == "escalation" {
                [m.subject.as_deref(), m.body.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(": ")
            } else {
                text
            };
            conn.execute(
                "INSERT INTO question(task_id, attempt_id, orca_message_id, kind, text, options)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![task_id, attempt_id, m.id, m.kind, text, options],
            )?;
            let qid = conn.last_insert_rowid();
            ev(&m.kind, Some(&format!("Q-{qid}: {text}")))?;
            if let Some(closed) = store::closed_kind(conn, task_id)? {
                store::close_question(
                    conn,
                    qid,
                    ACTOR,
                    &format!("T-{task_id} was already {closed}"),
                )?;
            } else if m.kind == "question" {
                store::open_wait(
                    conn,
                    task_id,
                    "user_input",
                    &format!("Q-{qid}"),
                    Some(attempt_id),
                    Some(qid),
                    ACTOR,
                )?;
            }
        }
        "worker_done" => {
            let outcome = m
                .payload_str("outcome")
                .filter(|o| matches!(*o, "succeeded" | "failed"));
            ev(
                "worker_done",
                Some(&format!(
                    "{}: {}",
                    outcome.unwrap_or("unknown"),
                    m.body.as_deref().or(m.subject.as_deref()).unwrap_or("")
                )),
            )?;
            if let Some(o) = outcome {
                conn.execute(
                    "UPDATE attempt SET outcome = ?2 WHERE id = ?1 AND outcome IS NULL",
                    params![attempt_id, o],
                )?;
            }
        }
        "heartbeat" => {}
        other => {
            ev(
                &format!("orca_{other}"),
                m.subject.as_deref().or(m.body.as_deref()),
            )?;
        }
    }
    Ok(true)
}

/// Updates an attempt from a worker-list row; returns true if anything changed.
fn apply_worker(conn: &Connection, w: &Value) -> Result<bool> {
    let Some(dispatch) = w.get("dispatchId").and_then(Value::as_str) else {
        return Ok(false);
    };
    type Row = (
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = conn
        .query_row(
            "SELECT id, task_id, orca_state, liveness, attention, orca_task_id, outcome
             FROM attempt WHERE orca_dispatch_id = ?1",
            params![dispatch],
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
    let Some((attempt_id, task_id, old_state, old_live, old_attn, old_task, old_outcome)) = row
    else {
        return Ok(false);
    };
    if let Some(t) = s(w, &["terminal"]) {
        conn.execute(
            "UPDATE attempt SET terminal = ?2 WHERE id = ?1 AND terminal IS NOT ?2",
            params![attempt_id, t],
        )?;
    }
    let state = s(w, &["state"]);
    let liveness = s(w, &["liveness"]);
    let mut attention: Vec<String> = w
        .get("attention")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    attention.sort();
    attention.dedup();
    let attention = (!attention.is_empty())
        .then(|| serde_json::to_string(&attention))
        .transpose()?;
    let orca_task = old_task.or_else(|| s(w, &["taskId"]));
    let outcome = old_outcome.clone().or_else(|| {
        match (state.as_deref(), w.get("outcome").and_then(Value::as_str)) {
            (Some("succeeded"), _) => Some("succeeded".to_owned()),
            (Some("failed"), _) | (_, Some("failed")) => Some("failed".to_owned()),
            _ => None,
        }
    });

    if (&old_state, &old_live, &old_attn, &old_outcome) == (&state, &liveness, &attention, &outcome)
    {
        return Ok(false);
    }
    conn.execute(
        "UPDATE attempt SET orca_state = ?2, liveness = ?3, attention = ?4, orca_task_id = ?5,
         outcome = ?6, observed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
        params![attempt_id, state, liveness, attention, orca_task, outcome],
    )?;
    store::add_event(
        conn,
        task_id,
        Some(attempt_id),
        "worker_state",
        ACTOR,
        Some(&format!(
            "state={} liveness={} attention={}",
            state.as_deref().unwrap_or("-"),
            liveness.as_deref().unwrap_or("-"),
            attention.as_deref().unwrap_or("[]")
        )),
        None,
    )?;
    Ok(true)
}

/// A question can't be answered once its worker is gone, so its wait closes with the attempt.
fn close_waits_of_ended_attempts(conn: &Connection) -> Result<usize> {
    let rows: Vec<(i64, AttemptFacts)> = conn
        .prepare(
            "SELECT w.id, a.outcome, a.orca_state, a.liveness FROM wait w
             JOIN attempt a ON a.id = w.attempt_id
             WHERE w.closed_at IS NULL AND w.kind = 'user_input'",
        )?
        .query_map([], |r| Ok((r.get(0)?, AttemptFacts::from_columns(r, 1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut closed = 0;
    for (wait_id, facts) in rows {
        if !facts.is_running() {
            store::close_wait(conn, wait_id, "worker ended", ACTOR)?;
            closed += 1;
        }
    }
    Ok(closed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::status::{Status, task_status};

    fn setup() -> Connection {
        let conn = db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path, orca_run_id) VALUES ('x::/r', 1, '/r', 'run_1');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'one', 'build');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_a');",
        )
        .unwrap();
        conn
    }

    fn runs() -> BTreeSet<String> {
        ["run_1".to_owned()].into()
    }

    fn question_inbox() -> Value {
        serde_json::json!({"messages": [
            {"id": "msg_q", "run_id": "run_1", "type": "question", "from_handle": "dispatch:ctx_a",
             "to_handle": "run:run_1", "subject": "Question", "body": "Which db?",
             "thread_id": "msg_q", "created_at": "2026-11-20T10:00:00Z",
             "payload": "{\"taskId\":\"task_x\",\"dispatchId\":\"ctx_a\",\"question\":\"Which db?\",\"options\":[\"a\",\"b\"]}"},
            {"id": "msg_other", "run_id": "run_9", "type": "question", "from_handle": "dispatch:ctx_zz",
             "body": "not ours", "created_at": "2026-11-20T10:00:01Z", "payload": null},
            {"id": "msg_unknown", "run_id": "run_1", "type": "status", "from_handle": "dispatch:ctx_later",
             "body": "early", "created_at": "2026-11-20T10:00:02Z", "payload": null}
        ]})
    }

    fn live_worker() -> Vec<Value> {
        vec![
            serde_json::json!({"dispatchId": "ctx_a", "taskId": "task_x", "state": "ready",
                                "liveness": "live", "terminal": "term_1"}),
        ]
    }

    fn dump(conn: &Connection) -> String {
        let mut out = String::new();
        for t in [
            "attempt",
            "task_event",
            "question",
            "wait",
            "orca_message",
            "orca_message_applied",
        ] {
            let mut stmt = conn
                .prepare(&format!("SELECT * FROM {t} ORDER BY rowid"))
                .unwrap();
            let n = stmt.column_count();
            let rows = stmt
                .query_map([], |r| {
                    (0..n)
                        .map(|i| {
                            r.get::<_, rusqlite::types::Value>(i)
                                .map(|v| format!("{v:?}"))
                        })
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap();
            for row in rows {
                out.push_str(&format!("{t}: {}\n", row.unwrap().join("|")));
            }
        }
        out
    }

    #[test]
    fn same_read_twice_changes_nothing() {
        let mut conn = setup();
        let first = apply(&mut conn, &question_inbox(), &live_worker(), &runs()).unwrap();
        assert_eq!(first.new_messages, 2, "foreign run is skipped");
        assert_eq!(first.applied, 1, "unknown dispatch stays pending");
        assert_eq!(first.worker_updates, 1);
        let before = dump(&conn);
        let second = apply(&mut conn, &question_inbox(), &live_worker(), &runs()).unwrap();
        assert_eq!(second, Stats::default());
        assert_eq!(dump(&conn), before);
    }

    #[test]
    fn question_opens_wait_and_reply_closes_it() {
        let mut conn = setup();
        apply(&mut conn, &question_inbox(), &live_worker(), &runs()).unwrap();
        assert_eq!(task_status(&conn, 1).unwrap(), Status::Waiting);
        let (text, options): (String, String) = conn
            .query_row("SELECT text, options FROM question WHERE id = 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(text, "Which db?");
        assert_eq!(options, r#"["a","b"]"#);

        let mut inbox = question_inbox();
        inbox["messages"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
            "id": "msg_r", "run_id": "run_1", "type": "status", "from_handle": "run:run_1",
            "to_handle": "dispatch:ctx_a", "body": "use sqlite", "thread_id": "msg_q",
            "created_at": "2026-11-20T10:01:00Z", "payload": null}));
        apply(&mut conn, &inbox, &live_worker(), &runs()).unwrap();
        assert_eq!(task_status(&conn, 1).unwrap(), Status::InProgress);
        let (answer, by): (String, String) = conn
            .query_row(
                "SELECT answer, answered_by FROM question WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((answer.as_str(), by.as_str()), ("use sqlite", "orca-reply"));
    }

    #[test]
    fn question_asked_after_task_closed_is_closed_without_a_wait() {
        let mut conn = setup();
        store::add_event(&conn, 1, None, "canceled", "coordinator", None, None).unwrap();
        apply(&mut conn, &question_inbox(), &live_worker(), &runs()).unwrap();
        let (answer, closed_by, why): (Option<String>, String, String) = conn
            .query_row(
                "SELECT answer, closed_by, closed_reason FROM question WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert!(answer.is_none(), "closing is not answering");
        assert_eq!(
            (closed_by.as_str(), why.as_str()),
            (ACTOR, "T-1 was already canceled")
        );
        let waits: i64 = conn
            .query_row("SELECT count(*) FROM wait", [], |r| r.get(0))
            .unwrap();
        assert_eq!(waits, 0, "no wait opens for a closed task's question");
        let events: Vec<String> = conn
            .prepare("SELECT kind FROM task_event WHERE kind LIKE 'question%' ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(events, ["question", "question_closed"]);

        // A reply Orca still delivered is kept, and the question stays closed.
        let mut inbox = question_inbox();
        inbox["messages"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
            "id": "msg_r", "run_id": "run_1", "type": "status", "from_handle": "run:run_1",
            "to_handle": "dispatch:ctx_a", "body": "use sqlite", "thread_id": "msg_q",
            "created_at": "2026-11-20T10:01:00Z", "payload": null}));
        apply(&mut conn, &inbox, &live_worker(), &runs()).unwrap();
        let answer: Option<String> = conn
            .query_row("SELECT answer FROM question WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert!(answer.is_none());
        let kept: String = conn
            .query_row(
                "SELECT body FROM task_event WHERE kind = 'answered_after_close'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, "Q-1: use sqlite");
    }

    #[test]
    fn late_attempt_picks_up_pending_message() {
        let mut conn = setup();
        apply(&mut conn, &question_inbox(), &[], &runs()).unwrap();
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_later')",
            [],
        )
        .unwrap();
        let st = apply(&mut conn, &question_inbox(), &[], &runs()).unwrap();
        assert_eq!(st.applied, 1);
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM task_event WHERE kind = 'orca_status'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn worker_done_sets_outcome_and_closes_waits() {
        let mut conn = setup();
        apply(&mut conn, &question_inbox(), &live_worker(), &runs()).unwrap();
        let inbox = serde_json::json!({"messages": [
            {"id": "msg_d", "run_id": "run_1", "type": "worker_done", "from_handle": "term_1",
             "body": "did it", "created_at": "2026-11-20T11:00:00Z",
             "payload": "{\"taskId\":\"task_x\",\"dispatchId\":\"ctx_a\",\"outcome\":\"failed\"}"}
        ]});
        let st = apply(&mut conn, &inbox, &[], &runs()).unwrap();
        assert_eq!(st.waits_closed, 1);
        assert_eq!(task_status(&conn, 1).unwrap(), Status::Failed);
        let exited = vec![
            serde_json::json!({"dispatchId": "ctx_a", "state": "succeeded",
                                              "liveness": "exited", "outcome": "in_progress"}),
        ];
        apply(&mut conn, &inbox, &exited, &runs()).unwrap();
        let outcome: String = conn
            .query_row("SELECT outcome FROM attempt WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(outcome, "failed", "worker_done outcome is not overwritten");
    }

    #[test]
    fn escalation_needs_attention_until_answered() {
        let mut conn = setup();
        let inbox = serde_json::json!({"messages": [
            {"id": "msg_e", "run_id": "run_1", "type": "escalation", "from_handle": "term_1",
             "subject": "Blocked: no creds", "body": "need a token", "created_at": "2026-11-20T11:00:00Z",
             "payload": "{\"taskId\":\"task_x\",\"dispatchId\":\"ctx_a\"}"}
        ]});
        apply(&mut conn, &inbox, &live_worker(), &runs()).unwrap();
        assert_eq!(task_status(&conn, 1).unwrap(), Status::NeedsAttention);
        store::record_answer(&conn, 1, "use the test token", "coordinator").unwrap();
        assert_eq!(task_status(&conn, 1).unwrap(), Status::InProgress);
    }
}
