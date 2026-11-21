//! Row-level helpers shared by commands, ingest and the UI.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

pub fn parse_task_id(s: &str) -> Result<i64> {
    parse_prefixed(s, "T-").with_context(|| format!("not a task id (want T-n): {s}"))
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

pub fn add_event(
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

/// Records an answer once and closes the question's open waits. Returns false if already answered.
pub fn record_answer(conn: &Connection, question_id: i64, answer: &str, by: &str) -> Result<bool> {
    let row: Option<(i64, Option<i64>, Option<String>)> = conn
        .query_row(
            "SELECT task_id, attempt_id, answer FROM question WHERE id = ?1",
            params![question_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((task_id, attempt_id, existing)) = row else {
        bail!("no such question Q-{question_id}");
    };
    if existing.is_some() {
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
