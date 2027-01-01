//! Row-level helpers shared by commands, ingest and the UI.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

pub fn parse_task_id(s: &str) -> Result<i64> {
    parse_prefixed(s, "T-").with_context(|| format!("not a task id (want T-n): {s}"))
}

pub fn parse_goal_id(s: &str) -> Result<i64> {
    parse_prefixed(s, "G-").with_context(|| format!("not a goal id (want G-n): {s}"))
}

pub fn parse_question_id(s: &str) -> Result<i64> {
    parse_prefixed(s, "Q-").with_context(|| format!("not a question id (want Q-n): {s}"))
}

fn parse_prefixed(s: &str, prefix: &str) -> Option<i64> {
    let rest = s
        .strip_prefix(prefix)
        .or_else(|| s.strip_prefix(&prefix.to_lowercase()))?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok().filter(|n| *n > 0)
}

/// SQL for a question nobody has answered or closed; `OPEN_QUESTION_Q` is the `q.` form.
pub const OPEN_QUESTION: &str = "answer IS NULL AND closed_at IS NULL";
pub const OPEN_QUESTION_Q: &str = "q.answer IS NULL AND q.closed_at IS NULL";

/// Appends a task event. A `done` or `canceled` event closes the task's open questions with
/// it, so every route that closes a task closes them too.
pub fn add_event(
    conn: &Connection,
    task_id: i64,
    attempt_id: Option<i64>,
    kind: &str,
    actor: &str,
    body: Option<&str>,
    orca_message_id: Option<&str>,
) -> Result<i64> {
    let ev = insert_event(
        conn,
        task_id,
        attempt_id,
        kind,
        actor,
        body,
        orca_message_id,
    )?;
    if matches!(kind, "done" | "canceled") {
        let held = close_open_questions(conn, task_id, actor, kind, None)?;
        HELD.with(|h| h.borrow_mut().extend(held));
    }
    Ok(ev)
}

/// Appends a task event and nothing else. A caller that writes a `done` or `canceled` event
/// with it must call [`close_open_questions`] once the question it still has to answer is dealt
/// with.
pub fn insert_event(
    conn: &Connection,
    task_id: i64,
    attempt_id: Option<i64>,
    kind: &str,
    actor: &str,
    body: Option<&str>,
    orca_message_id: Option<&str>,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO task_event(task_id, attempt_id, kind, actor, body, orca_message_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![task_id, attempt_id, kind, actor, body, orca_message_id],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Closes the open questions of a task that closed as `kind`, except question `keep`.
pub fn close_open_questions(
    conn: &Connection,
    task_id: i64,
    actor: &str,
    kind: &str,
    keep: Option<i64>,
) -> Result<Vec<HeldAnswer>> {
    let open: Vec<i64> = conn
        .prepare(&format!(
            "SELECT id FROM question WHERE task_id = ?1 AND {OPEN_QUESTION} ORDER BY id"
        ))?
        .query_map(params![task_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut held = Vec::new();
    for q in open.into_iter().filter(|q| Some(*q) != keep) {
        held.extend(close_question(
            conn,
            q,
            actor,
            &format!("T-{task_id} {kind}"),
        )?);
    }
    Ok(held)
}

impl HeldAnswer {
    /// The line that tells the reader this answer never reached the worker; text escaped.
    pub fn line(&self) -> String {
        format!(
            "{} held the user's answer, not relayed: {}",
            self.item,
            crate::design::escape_block(&self.text, "  ")
        )
    }
}

/// Tells the reader about answers the user gave that closed with their question unrelayed.
pub fn print_held(held: &[HeldAnswer]) {
    for h in held {
        outln!("{}", h.line());
    }
}

/// As [`print_held`], on stderr, for a close that no command output is about.
pub fn eprint_held(held: &[HeldAnswer]) {
    for h in held {
        errln!("{}", h.line());
    }
}

thread_local! {
    /// Answers held by closes `add_event` made, for the command to print once it has committed.
    static HELD: std::cell::RefCell<Vec<HeldAnswer>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Takes the answers `add_event` held since the last call.
pub fn take_held() -> Vec<HeldAnswer> {
    HELD.with(|h| std::mem::take(&mut *h.borrow_mut()))
}

/// How the task closed (`done` or `canceled`), by its latest closing event.
pub fn closed_kind(conn: &Connection, task_id: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT kind FROM task_event WHERE task_id = ?1 AND kind IN ('done', 'canceled')
             ORDER BY id DESC LIMIT 1",
            params![task_id],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn open_wait(
    conn: &Connection,
    task_id: i64,
    kind: &str,
    reason: &str,
    attempt_id: Option<i64>,
    question_id: Option<i64>,
    actor: &str,
) -> Result<i64> {
    let ev = add_event(
        conn,
        task_id,
        attempt_id,
        "wait_opened",
        actor,
        Some(&format!("{kind}: {reason}")),
        None,
    )?;
    conn.execute(
        "INSERT INTO wait(task_id, kind, reason, attempt_id, question_id, opened_event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![task_id, kind, reason, attempt_id, question_id, ev],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn close_wait(conn: &Connection, wait_id: i64, why: &str, actor: &str) -> Result<()> {
    let (task_id, attempt_id, kind): (i64, Option<i64>, String) = conn.query_row(
        "SELECT task_id, attempt_id, kind FROM wait WHERE id = ?1 AND closed_at IS NULL",
        params![wait_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let ev = add_event(
        conn,
        task_id,
        attempt_id,
        "wait_closed",
        actor,
        Some(&format!("{kind}: {why}")),
        None,
    )?;
    conn.execute(
        "UPDATE wait SET closed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), closed_event_id = ?2
         WHERE id = ?1",
        params![wait_id, ev],
    )?;
    Ok(())
}

/// A question's task, attempt, answer and close time.
type QuestionState = (i64, Option<i64>, Option<String>, Option<String>);

/// Records an answer once and closes the question's open waits. Returns false, touching
/// nothing, if the question is already answered or closed.
pub fn record_answer(conn: &Connection, question_id: i64, answer: &str, by: &str) -> Result<bool> {
    let row: Option<QuestionState> = conn
        .query_row(
            "SELECT task_id, attempt_id, answer, closed_at FROM question WHERE id = ?1",
            params![question_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((task_id, attempt_id, existing, closed)) = row else {
        bail!("no such question Q-{question_id}");
    };
    if existing.is_some() || closed.is_some() {
        return Ok(false);
    }
    conn.execute(
        "UPDATE question SET answer = ?2, answered_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
         answered_by = ?3 WHERE id = ?1",
        params![question_id, answer, by],
    )?;
    add_event(
        conn,
        task_id,
        attempt_id,
        "answered",
        by,
        Some(&format!("Q-{question_id}: {answer}")),
        None,
    )?;
    let waits: Vec<i64> = conn
        .prepare("SELECT id FROM wait WHERE question_id = ?1 AND closed_at IS NULL")?
        .query_map(params![question_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for w in waits {
        close_wait(conn, w, &format!("Q-{question_id} answered"), by)?;
    }
    Ok(true)
}

/// An answer the user gave the Chief of Staff that no one relayed before its question closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldAnswer {
    pub item: String,
    pub text: String,
}

/// Closes an open question without answering it: records who, when and why, closes its open
/// waits, and voids its needs-you items. Returns any answer the user gave the Chief of Staff
/// that was never relayed, so the caller can say so. Refuses an answered or closed question.
pub fn close_question(
    conn: &Connection,
    question_id: i64,
    by: &str,
    reason: &str,
) -> Result<Vec<HeldAnswer>> {
    let row: Option<QuestionState> = conn
        .query_row(
            "SELECT task_id, attempt_id, answer, closed_at FROM question WHERE id = ?1",
            params![question_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((task_id, attempt_id, answer, closed)) = row else {
        bail!("no such question Q-{question_id}");
    };
    if answer.is_some() {
        bail!("Q-{question_id} is already answered");
    }
    if closed.is_some() {
        bail!("Q-{question_id} is already closed");
    }
    if reason.trim().is_empty() {
        bail!("the reason for closing Q-{question_id} is empty");
    }
    conn.execute(
        "UPDATE question SET closed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
         closed_by = ?2, closed_reason = ?3 WHERE id = ?1",
        params![question_id, by, reason],
    )?;
    let held = crate::needs::void_question(
        conn,
        task_id,
        question_id,
        &format!("Q-{question_id} closed: {reason}"),
    )?;
    let mut body = format!("Q-{question_id} closed: {reason}");
    for h in &held {
        body.push_str(&format!(
            "\n{} held the user's answer, not relayed: {}",
            h.item, h.text
        ));
    }
    add_event(
        conn,
        task_id,
        attempt_id,
        "question_closed",
        by,
        Some(&body),
        None,
    )?;
    let waits: Vec<i64> = conn
        .prepare("SELECT id FROM wait WHERE question_id = ?1 AND closed_at IS NULL")?
        .query_map(params![question_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for w in waits {
        close_wait(conn, w, &format!("Q-{question_id} closed"), by)?;
    }
    Ok(held)
}

pub fn task_exists(conn: &Connection, task_id: i64) -> Result<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM task WHERE id = ?1", params![task_id], |_| {
            Ok(())
        })
        .optional()?
        .is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closing_fixture() -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'a', 'build');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'b', 'build');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_1');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (2, 'ctx_2');",
        )
        .unwrap();
        for (task, att, kind) in [(1, 1, "question"), (1, 1, "escalation"), (2, 2, "question")] {
            conn.execute(
                "INSERT INTO question(task_id, attempt_id, kind, text) VALUES (?1, ?2, ?3, 'q')",
                params![task, att, kind],
            )
            .unwrap();
            let qid = conn.last_insert_rowid();
            if kind == "question" {
                open_wait(
                    &conn,
                    task,
                    "user_input",
                    &format!("Q-{qid}"),
                    Some(att),
                    Some(qid),
                    "sr",
                )
                .unwrap();
            }
        }
        conn
    }

    #[test]
    fn closing_a_question_keeps_the_answer_the_user_gave_the_chief() {
        let conn = closing_fixture();
        conn.execute(
            "INSERT INTO needs_you(task_id, kind, ref_id, pin, asker, user_here, question, choices,
                                   decision, decision_text, decision_via, decided_at, decision_seq)
             VALUES (1, 'question', 1, 'Q-1', 'chief', 0, 'q', '[]',
                     'answer', 'use sqlite', 'chief', '2026-12-28T10:00:00Z', 1)",
            [],
        )
        .unwrap();
        let held = close_open_questions(&conn, 1, "coordinator", "done", None).unwrap();
        assert_eq!(
            held,
            [HeldAnswer {
                item: "N-1".into(),
                text: "use sqlite".into()
            }]
        );
        let body: String = conn
            .query_row(
                "SELECT body FROM task_event WHERE kind = 'question_closed' ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            body,
            "Q-1 closed: T-1 done\nN-1 held the user's answer, not relayed: use sqlite"
        );
    }

    type SettledRow = (i64, Option<String>, Option<String>, Option<String>);

    #[test]
    fn task_close_event_closes_questions_and_their_waits() {
        for kind in ["done", "canceled"] {
            let conn = closing_fixture();
            add_event(&conn, 1, None, kind, "coordinator", None, None).unwrap();
            let rows: Vec<SettledRow> = conn
                .prepare("SELECT id, answer, closed_by, closed_reason FROM question ORDER BY id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let reason = format!("T-1 {kind}");
            assert_eq!(
                rows,
                [
                    (1, None, Some("coordinator".into()), Some(reason.clone())),
                    (2, None, Some("coordinator".into()), Some(reason)),
                    (3, None, None, None),
                ],
                "only the closed task's questions close, and none is answered"
            );
            let open: Vec<i64> = conn
                .prepare("SELECT question_id FROM wait WHERE closed_at IS NULL")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(open, [3], "the other task's wait stays");
            let answered: i64 = conn
                .query_row(
                    "SELECT count(*) FROM task_event WHERE kind = 'answered'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(answered, 0, "history shows no answer nobody gave");
            assert!(!record_answer(&conn, 1, "late", "coordinator").unwrap());
            assert!(close_question(&conn, 1, "x", "again").is_err());
        }
    }

    #[test]
    fn ids_parse_strictly() {
        assert_eq!(parse_task_id("T-12").unwrap(), 12);
        assert_eq!(parse_task_id("t-3").unwrap(), 3);
        assert_eq!(parse_question_id("Q-1").unwrap(), 1);
        for bad in ["T-", "T-0", "T-1x", "12", "Q-1", "T--1", "T-+1"] {
            assert!(parse_task_id(bad).is_err(), "{bad}");
        }
    }
}
