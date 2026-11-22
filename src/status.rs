//! Derived task status (PLAN.md "Data model", D-3). Nothing here is ever stored.

use std::fmt;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

/// Consecutive failed attempts that trip the retry breaker.
pub const RETRY_BREAKER: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Todo,
    Waiting,
    InProgress,
    Review,
    NeedsAttention,
    Failed,
    Done,
    Canceled,
}

impl Status {
    pub const ALL: [Status; 8] = [
        Status::NeedsAttention,
        Status::Waiting,
        Status::Review,
        Status::InProgress,
        Status::Todo,
        Status::Failed,
        Status::Done,
        Status::Canceled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Status::Todo => "todo",
            Status::Waiting => "waiting",
            Status::InProgress => "in_progress",
            Status::Review => "review",
            Status::NeedsAttention => "needs_attention",
            Status::Failed => "failed",
            Status::Done => "done",
            Status::Canceled => "canceled",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default)]
pub struct AttemptFacts {
    pub outcome: Option<String>,
    pub orca_state: Option<String>,
    pub liveness: Option<String>,
    pub attention: Vec<String>,
}

impl AttemptFacts {
    /// Reads `outcome, orca_state, liveness` starting at column `at`; attention is left empty.
    pub fn from_columns(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Self> {
        Ok(AttemptFacts {
            outcome: r.get(at)?,
            orca_state: r.get(at + 1)?,
            liveness: r.get(at + 2)?,
            attention: Vec::new(),
        })
    }

    pub fn is_running(&self) -> bool {
        let ended_state = matches!(
            self.orca_state.as_deref(),
            Some("succeeded" | "failed" | "stopped" | "canceled" | "cancelled")
        );
        self.outcome.is_none() && !ended_state && self.liveness.as_deref() != Some("exited")
    }

    /// Whether the worker's terminal may still be live: only Orca reporting the process
    /// `exited` rules it out, whatever outcome or state was recorded.
    pub fn may_be_live(&self) -> bool {
        self.liveness.as_deref() != Some("exited")
    }

    /// Whether the worker reported an outcome and Orca still has it settled, so its terminal
    /// may be released at close even while live (D-13). A worker working again is not settled.
    pub fn reported(&self) -> bool {
        self.outcome.is_some()
            && matches!(self.orca_state.as_deref(), Some("succeeded" | "failed"))
    }

    /// An ended attempt that did not report success counts as failed.
    pub fn is_failed(&self) -> bool {
        if self.is_running() {
            return false;
        }
        match self.outcome.as_deref() {
            Some(o) => o == "failed",
            None => self.orca_state.as_deref() != Some("succeeded"),
        }
    }

    pub fn is_succeeded(&self) -> bool {
        !self.is_running()
            && match self.outcome.as_deref() {
                Some(o) => o == "succeeded",
                None => self.orca_state.as_deref() == Some("succeeded"),
            }
    }

    fn flagged_failure(&self) -> bool {
        self.attention.iter().any(|a| a == "failure")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
    Done,
    Canceled,
}

#[derive(Debug, Clone, Default)]
pub struct TaskFacts {
    pub terminal: Option<Terminal>,
    /// The `task_event` id that set `terminal`, so each close is distinguishable.
    pub terminal_event_id: Option<i64>,
    pub open_wait_kinds: Vec<String>,
    pub open_escalations: usize,
    /// Oldest first.
    pub attempts: Vec<AttemptFacts>,
}

pub fn derive(f: &TaskFacts) -> Status {
    match f.terminal {
        Some(Terminal::Done) => return Status::Done,
        Some(Terminal::Canceled) => return Status::Canceled,
        None => {}
    }
    let running: Vec<_> = f.attempts.iter().filter(|a| a.is_running()).collect();
    let trailing_failures = f
        .attempts
        .iter()
        .rev()
        .take_while(|a| a.is_failed())
        .count();
    if f.open_escalations > 0
        || trailing_failures >= RETRY_BREAKER
        || running.iter().any(|a| a.flagged_failure())
    {
        return Status::NeedsAttention;
    }
    if running.is_empty() && f.attempts.last().is_some_and(|a| a.is_failed()) {
        return Status::Failed;
    }
    if !f.open_wait_kinds.is_empty() {
        return Status::Waiting;
    }
    if !running.is_empty() {
        return Status::InProgress;
    }
    if f.attempts.last().is_some_and(|a| a.is_succeeded()) {
        return Status::Review;
    }
    Status::Todo
}

/// Loads the facts for one task from the DB.
pub fn load_facts(conn: &Connection, task_id: i64) -> Result<TaskFacts> {
    let (terminal, terminal_event_id) = conn
        .query_row(
            "SELECT id, kind FROM task_event WHERE task_id = ?1 AND kind IN ('done', 'canceled')
             ORDER BY id DESC LIMIT 1",
            params![task_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
        .map(|(id, k)| {
            let t = if k == "done" {
                Terminal::Done
            } else {
                Terminal::Canceled
            };
            (Some(t), Some(id))
        })
        .unwrap_or_default();
    let mut stmt = conn.prepare_cached(
        "SELECT kind FROM wait WHERE task_id = ?1 AND closed_at IS NULL ORDER BY id",
    )?;
    let open_wait_kinds = stmt
        .query_map(params![task_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let open_escalations: i64 = conn.query_row(
        "SELECT count(*) FROM question WHERE task_id = ?1 AND kind = 'escalation' AND answer IS NULL",
        params![task_id],
        |r| r.get(0),
    )?;
    let open_escalations = open_escalations as usize;
    let mut stmt = conn.prepare_cached(
        "SELECT outcome, orca_state, liveness, attention FROM attempt WHERE task_id = ?1 ORDER BY id",
    )?;
    let attempts = stmt
        .query_map(params![task_id], |r| {
            let attention: Option<String> = r.get(3)?;
            Ok(AttemptFacts {
                outcome: r.get(0)?,
                orca_state: r.get(1)?,
                liveness: r.get(2)?,
                attention: attention
                    .and_then(|a| serde_json::from_str(&a).ok())
                    .unwrap_or_default(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(TaskFacts {
        terminal,
        terminal_event_id,
        open_wait_kinds,
        open_escalations,
        attempts,
    })
}

pub fn task_status(conn: &Connection, task_id: i64) -> Result<Status> {
    Ok(derive(&load_facts(conn, task_id)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running() -> AttemptFacts {
        AttemptFacts {
            orca_state: Some("ready".into()),
            liveness: Some("live".into()),
            ..Default::default()
        }
    }
    fn ended(outcome: &str) -> AttemptFacts {
        AttemptFacts {
            outcome: Some(outcome.into()),
            orca_state: Some(outcome.into()),
            liveness: Some("exited".into()),
            ..Default::default()
        }
    }

    #[test]
    fn no_attempts_is_todo() {
        assert_eq!(derive(&TaskFacts::default()), Status::Todo);
    }

    #[test]
    fn terminal_events_win() {
        let f = TaskFacts {
            terminal: Some(Terminal::Done),
            open_escalations: 2,
            attempts: vec![running()],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::Done);
        let f = TaskFacts {
            terminal: Some(Terminal::Canceled),
            ..f
        };
        assert_eq!(derive(&f), Status::Canceled);
    }

    #[test]
    fn running_attempt_is_in_progress() {
        let f = TaskFacts {
            attempts: vec![running()],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::InProgress);
    }

    #[test]
    fn open_wait_beats_running() {
        let f = TaskFacts {
            open_wait_kinds: vec!["user_input".into()],
            attempts: vec![running()],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::Waiting);
    }

    #[test]
    fn last_failed_attempt_is_failed_unless_retry_running() {
        let mut f = TaskFacts {
            attempts: vec![ended("failed")],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::Failed);
        f.attempts.push(running());
        assert_eq!(derive(&f), Status::InProgress);
    }

    #[test]
    fn exit_without_worker_done_is_failed() {
        let f = TaskFacts {
            attempts: vec![AttemptFacts {
                orca_state: Some("stopped".into()),
                liveness: Some("exited".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::Failed);
    }

    #[test]
    fn success_without_done_event_is_review() {
        let mut f = TaskFacts {
            attempts: vec![ended("succeeded")],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::Review);
        f.attempts.push(running());
        assert_eq!(
            derive(&f),
            Status::InProgress,
            "a newer worker supersedes review"
        );
        f.attempts.pop();
        f.terminal = Some(Terminal::Done);
        assert_eq!(derive(&f), Status::Done);
    }

    #[test]
    fn review_needs_the_latest_attempt_to_have_succeeded() {
        let f = TaskFacts {
            attempts: vec![ended("succeeded"), ended("failed")],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::Failed);
        let f = TaskFacts {
            attempts: vec![ended("failed"), ended("succeeded")],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::Review);
    }

    #[test]
    fn escalation_needs_attention() {
        let f = TaskFacts {
            open_escalations: 1,
            open_wait_kinds: vec!["user_input".into()],
            attempts: vec![running()],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::NeedsAttention);
    }

    #[test]
    fn retry_breaker_trips_after_consecutive_failures() {
        let mut f = TaskFacts {
            attempts: vec![ended("failed"); RETRY_BREAKER - 1],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::Failed);
        f.attempts.push(ended("failed"));
        assert_eq!(derive(&f), Status::NeedsAttention);
        f.attempts.insert(1, ended("succeeded"));
        assert_eq!(derive(&f), Status::Failed);
    }

    #[test]
    fn reported_but_not_exited_worker_may_be_live() {
        let mut a = ended("succeeded");
        a.liveness = Some("live".into());
        assert!(!a.is_running());
        assert!(a.may_be_live());
        a.liveness = Some("exited".into());
        assert!(!a.may_be_live());
        a.liveness = None;
        assert!(a.may_be_live(), "unknown liveness counts as live");
        assert!(running().may_be_live());
    }

    #[test]
    fn reported_needs_an_outcome_and_a_settled_orca_state() {
        let mut a = ended("succeeded");
        a.liveness = Some("live".into());
        assert!(a.reported());
        a.orca_state = Some("ready".into());
        assert!(!a.reported(), "working again after worker_done");
        a.orca_state = None;
        assert!(!a.reported());
        assert!(!running().reported());
    }

    #[test]
    fn orca_failure_flag_on_live_worker_needs_attention() {
        let mut a = running();
        a.attention = vec!["failure".into()];
        let f = TaskFacts {
            attempts: vec![a],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::NeedsAttention);
    }
}
