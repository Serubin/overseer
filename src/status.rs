//! Derived task status (PLAN.md "Data model", D-3). Nothing here is ever stored.

use std::collections::HashMap;
use std::fmt;

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::Serialize;

use crate::db;
use crate::pipeline::{self, Role, Stage};

/// Consecutive failed attempts that trip the retry breaker.
pub const RETRY_BREAKER: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Todo,
    Waiting,
    InProgress,
    Review,
    Ready,
    NeedsAttention,
    Failed,
    Done,
    Canceled,
}

impl Status {
    pub const ALL: [Status; 9] = [
        Status::NeedsAttention,
        Status::Waiting,
        Status::Review,
        Status::Ready,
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
            Status::Ready => "ready",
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
    pub role: Role,
}

impl AttemptFacts {
    /// Reads `outcome, orca_state, liveness` starting at column `at`; attention is left empty.
    pub fn from_columns(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Self> {
        Ok(AttemptFacts {
            outcome: r.get(at)?,
            orca_state: r.get(at + 1)?,
            liveness: r.get(at + 2)?,
            attention: Vec::new(),
            role: Role::Builder,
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
        self.outcome.is_some() && matches!(self.orca_state.as_deref(), Some("succeeded" | "failed"))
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
    /// Build and debug tasks (D-14) and stack tasks.
    pub stage: Option<Stage>,
    /// A stack task whose stack has a complete assembly: `assembling` then waits on a member.
    pub assembled: bool,
    /// A design stack task: who has joined its assembly.
    pub design: Option<pipeline::DesignFacts>,
    /// The plan is approved and its author not yet told: only `sr task advance` moves it.
    pub relay_pending: bool,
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
        .filter(|a| a.role == Role::Builder)
        .rev()
        .take_while(|a| a.is_failed())
        .count();
    if f.open_escalations > 0
        || f.design.as_ref().is_some_and(|d| d.flag.is_some())
        || trailing_failures >= RETRY_BREAKER
        || running.iter().any(|a| a.flagged_failure())
        || f.stage.is_some_and(|s| {
            s.is_stuck() || matches!(s, Stage::StepInvalid | Stage::GateFailed | Stage::Pushing)
        })
    {
        return Status::NeedsAttention;
    }
    if f.stage == Some(Stage::Interrupted) {
        return Status::Waiting;
    }
    if running.is_empty()
        && f.attempts
            .last()
            .is_some_and(|a| a.role == Role::Builder && a.is_failed())
    {
        return Status::Failed;
    }
    // A design stack takes tasks as they finish: it reviews when work can join, else waits.
    if let (Some(Stage::Assembling), Some(d)) = (f.stage, &f.design) {
        return if d.ready && f.open_wait_kinds.is_empty() {
            Status::Review
        } else {
            Status::Waiting
        };
    }
    if f.stage == Some(Stage::Ready) && f.design.as_ref().is_some_and(|d| !d.unjoined.is_empty()) {
        return Status::Waiting;
    }
    // The Director confirms a superseded decision before the work is ready.
    if f.stage == Some(Stage::AwaitingDecisionConfirm) {
        return Status::Waiting;
    }
    if !f.open_wait_kinds.is_empty()
        || (f.assembled && f.stage == Some(Stage::Assembling))
        || f.stage == Some(Stage::Pushed)
    {
        return Status::Waiting;
    }
    if f.relay_pending && f.stage == Some(Stage::AwaitingBuild) {
        return Status::Todo;
    }
    // The author waits on its own plan question while the plan is reviewed: not the user's.
    if f.stage
        .is_some_and(|s| s.is_plan_review() || s.is_round_decision())
    {
        return Status::Review;
    }
    if running.iter().any(|a| a.role == Role::Builder) {
        return Status::InProgress;
    }
    if !running.is_empty() {
        return Status::Review;
    }
    match f.stage {
        Some(Stage::Ready | Stage::AwaitingAssembly) => return Status::Ready,
        Some(Stage::AwaitingBuild | Stage::PlanChanges | Stage::DocChanges) => {
            return Status::Todo;
        }
        Some(
            Stage::AwaitingReview
            | Stage::ReviewFailed
            | Stage::ReviewIncomplete
            | Stage::AwaitingValidation
            | Stage::ValidationFailed
            | Stage::ValidationIncomplete
            | Stage::AwaitingAdjudication
            | Stage::AdjudicationIncomplete
            | Stage::AwaitingGate
            | Stage::Gating
            | Stage::GateIncomplete
            | Stage::AwaitingDesignCheck
            | Stage::DesignChecking
            | Stage::DesignCheckFailed
            | Stage::DesignCheckIncomplete
            | Stage::GateAndCheckFailed,
        ) => return Status::Review,
        _ => {}
    }
    if f.attempts.last().is_some_and(|a| a.is_succeeded()) {
        return Status::Review;
    }
    Status::Todo
}

/// Loads the facts for one task from the DB.
pub fn load_facts(conn: &Connection, task_id: i64) -> Result<TaskFacts> {
    load_facts_many(conn, &[task_id])?
        .remove(&task_id)
        .with_context(|| format!("no such task T-{task_id}"))
}

/// The `done` or `canceled` event that closed each closed task of `ids`, and which it was.
pub(crate) fn closing_events(
    conn: &Connection,
    ids: &[i64],
) -> Result<HashMap<i64, (Terminal, i64)>> {
    let rows = db::by_id(
        conn,
        "SELECT task_id, id, kind FROM task_event
         WHERE task_id IN (SELECT value FROM json_each(?1)) AND kind IN ('done', 'canceled')
         ORDER BY id",
        ids,
        |r| {
            let t = if r.get::<_, String>(2)? == "done" {
                Terminal::Done
            } else {
                Terminal::Canceled
            };
            Ok((t, r.get(1)?))
        },
    )?;
    Ok(rows
        .into_iter()
        .filter_map(|(task, events)| Some((task, events.into_iter().next_back()?)))
        .collect())
}

/// An open wait: its kind and the question it waits on.
type Wait = (String, Option<i64>);

/// Each task's open waits, oldest first.
fn open_waits(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<Wait>>> {
    db::by_id(
        conn,
        "SELECT task_id, kind, question_id FROM wait
         WHERE task_id IN (SELECT value FROM json_each(?1)) AND closed_at IS NULL ORDER BY id",
        ids,
        |r| Ok((r.get(1)?, r.get(2)?)),
    )
}

fn open_escalations(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<()>>> {
    db::by_id(
        conn,
        &format!(
            "SELECT task_id FROM question WHERE task_id IN (SELECT value FROM json_each(?1))
               AND kind = 'escalation' AND {}",
            crate::store::OPEN_QUESTION
        ),
        ids,
        |_| Ok(()),
    )
}

pub(crate) const PLAIN_ATTEMPTS_SQL: &str =
    "SELECT task_id, outcome, orca_state, liveness, attention FROM attempt
     WHERE task_id IN (SELECT value FROM json_each(?1)) ORDER BY id";

/// The attempts of tasks that run no pipeline, or of closed tasks, oldest first.
fn plain_attempts(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<AttemptFacts>>> {
    db::by_id(conn, PLAIN_ATTEMPTS_SQL, ids, |r| {
        let attention: Option<String> = r.get(4)?;
        let mut facts = AttemptFacts::from_columns(r, 1)?;
        facts.attention = attention
            .and_then(|a| serde_json::from_str(&a).ok())
            .unwrap_or_default();
        Ok(facts)
    })
}

/// The facts of closed tasks, whose status is their closing event and which have no stage.
pub(crate) fn load_closed_facts_many(
    conn: &Connection,
    closed: &HashMap<i64, (Terminal, i64)>,
) -> Result<HashMap<i64, TaskFacts>> {
    let ids: Vec<i64> = closed.keys().copied().collect();
    let mut waits = open_waits(conn, &ids)?;
    let escalations = open_escalations(conn, &ids)?;
    let mut attempts = plain_attempts(conn, &ids)?;
    Ok(closed
        .iter()
        .map(|(&task, &(terminal, event))| {
            let facts = TaskFacts {
                terminal: Some(terminal),
                terminal_event_id: Some(event),
                open_wait_kinds: waits
                    .remove(&task)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|w| w.0)
                    .collect(),
                open_escalations: escalations.get(&task).map_or(0, Vec::len),
                attempts: attempts.remove(&task).unwrap_or_default(),
                ..TaskFacts::default()
            };
            (task, facts)
        })
        .collect())
}

/// The facts of every task of `ids` that exists, in a fixed number of queries.
pub(crate) fn load_facts_many(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, TaskFacts>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let closing = closing_events(conn, ids)?;
    let mut waits = open_waits(conn, ids)?;
    let escalations = open_escalations(conn, ids)?;
    let tasks = db::by_id(
        conn,
        "SELECT id, kind, legacy FROM task WHERE id IN (SELECT value FROM json_each(?1))",
        ids,
        |r| Ok((r.get::<_, String>(1)?, r.get::<_, bool>(2)?)),
    )?;
    let (mut docs, mut piped, mut plain) = (Vec::new(), Vec::new(), Vec::new());
    for (&task, row) in &tasks {
        let (kind, legacy) = &row[0];
        if kind == "doc" {
            docs.push(task);
        } else if pipeline::has_stage(kind, *legacy) {
            piped.push(task);
        } else {
            plain.push(task);
        }
    }
    let mut docs = crate::doc::load_many(conn, &docs)?;
    let mut piped = pipeline::load_many(conn, &piped)?;
    let mut plain = plain_attempts(conn, &plain)?;

    let mut out = HashMap::new();
    // Tasks whose plan question may not be the user's to answer.
    let mut plan_questions = Vec::new();
    let mut ruling_owed = HashMap::new();
    let mut interrupted = Vec::new();
    for &task in tasks.keys() {
        let closed = closing.get(&task);
        let terminal = closed.map(|c| c.0);
        let mut facts = TaskFacts {
            terminal,
            terminal_event_id: closed.map(|c| c.1),
            open_escalations: escalations.get(&task).map_or(0, Vec::len),
            ..TaskFacts::default()
        };
        if let Some(f) = docs.remove(&task) {
            facts.stage = match terminal {
                Some(_) => None,
                None => crate::doc::derive_stage(&f),
            };
            facts.attempts = f.attempts.into_iter().map(|a| a.facts).collect();
        } else if let Some(p) = piped.remove(&task) {
            let stage = match terminal {
                Some(_) => None,
                None => pipeline::derive_stage(&p),
            };
            facts.stage = stage;
            facts.assembled = p.stack.as_ref().is_some_and(|s| s.assembly.is_some());
            facts.design = p.stack.as_ref().and_then(|s| s.design.clone());
            facts.relay_pending = terminal.is_none() && p.relay_pending();
            let replan_owed = p.pending_replan(pipeline::Scope::Build).is_some();
            // A newer plan's approval waits for the ruling on the gate it would replace.
            let ruling_first = matches!(
                stage,
                Some(
                    Stage::AwaitingAdjudication
                        | Stage::Adjudicating
                        | Stage::AdjudicationIncomplete
                )
            ) && p
                .plans
                .last()
                .is_some_and(|x| x.decision.is_none() && x.amends.is_none());
            ruling_owed.insert(task, (replan_owed, ruling_first));
            facts.attempts = p.attempts.into_iter().map(|a| a.facts).collect();
            if stage == Some(Stage::Interrupted) {
                interrupted.push(task);
            }
            if stage.is_some_and(|s| s.is_plan_review() || s.is_round_decision())
                || facts.relay_pending
                || ruling_first
            {
                plan_questions.push(task);
            }
        } else {
            facts.attempts = plain.remove(&task).unwrap_or_default();
        }
        out.insert(task, facts);
    }
    // As is its question while a plan review's interrupt stands for the same decision.
    plan_questions.extend(crate::interrupt::open_on_plan_many(conn, &interrupted)?);
    plan_questions.sort_unstable();
    plan_questions.dedup();
    let own = crate::plan_review::open_plan_question_ids(conn, &plan_questions)?;
    for (task, facts) in &mut out {
        let mut open = waits.remove(task).unwrap_or_default();
        // The wait of the plan's open question; any other open wait stays.
        if let Some(&qid) = own.get(task)
            && open.iter().any(|w| w.0 == "user_input" && w.1 == Some(qid))
            && let Some(i) = open.iter().position(|w| w.0 == "user_input")
        {
            open.remove(i);
        }
        facts.open_wait_kinds = open.into_iter().map(|w| w.0).collect();
        // The revision a replan replaces still has its approval wait: not the user's to answer.
        let replanning = matches!(
            facts.stage,
            Some(Stage::AwaitingReplan | Stage::Planning | Stage::StuckNoPlan)
        );
        let (replan_owed, ruling_first) = ruling_owed.get(task).copied().unwrap_or_default();
        if (replan_owed && replanning) || ruling_first {
            facts.open_wait_kinds.retain(|k| k != "plan_approval");
        }
    }
    Ok(out)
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
    fn awaiting_assembly_is_ready() {
        let f = TaskFacts {
            stage: Some(Stage::AwaitingAssembly),
            attempts: vec![ended("succeeded")],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::Ready);
    }

    fn as_role(mut a: AttemptFacts, role: Role) -> AttemptFacts {
        a.role = role;
        a
    }

    #[test]
    fn pipeline_stages_map_onto_statuses() {
        let f = |stage, attempts: Vec<AttemptFacts>| TaskFacts {
            stage: Some(stage),
            attempts,
            ..Default::default()
        };
        let built = vec![ended("succeeded")];
        assert_eq!(
            derive(&f(Stage::Planning, vec![running()])),
            Status::InProgress
        );
        assert_eq!(
            derive(&f(Stage::Building, vec![running()])),
            Status::InProgress
        );
        assert_eq!(
            derive(&f(Stage::AwaitingBuild, built.clone())),
            Status::Todo
        );
        for s in [
            Stage::AwaitingReview,
            Stage::ReviewFailed,
            Stage::ReviewIncomplete,
            Stage::AwaitingValidation,
            Stage::ValidationFailed,
            Stage::ValidationIncomplete,
            Stage::AwaitingAdjudication,
            Stage::AdjudicationIncomplete,
        ] {
            assert_eq!(derive(&f(s, built.clone())), Status::Review, "{s}");
        }
        for (s, role) in [
            (Stage::Reviewing, Role::Reviewer),
            (Stage::Validating, Role::Validator),
            (Stage::Adjudicating, Role::Adjudicator),
        ] {
            let a = vec![ended("succeeded"), as_role(running(), role)];
            assert_eq!(derive(&f(s, a)), Status::Review, "{s}");
        }
        assert_eq!(derive(&f(Stage::Ready, built.clone())), Status::Ready);
        for s in [
            Stage::StuckNoPlan,
            Stage::StuckRoundLimit,
            Stage::StuckNoVerdict,
            Stage::StepInvalid,
        ] {
            assert_eq!(derive(&f(s, built.clone())), Status::NeedsAttention, "{s}");
        }
        for a in [vec![running()], built.clone(), vec![ended("failed")]] {
            assert_eq!(
                derive(&f(Stage::PlanChanges, a.clone())),
                if a[0].is_failed() {
                    Status::Failed
                } else if a[0].is_running() {
                    Status::InProgress
                } else {
                    Status::Todo
                },
                "plan_changes with {a:?}"
            );
        }
        let mut asked = f(Stage::PlanChanges, vec![running()]);
        asked.open_wait_kinds = vec!["user_input".into()];
        assert_eq!(derive(&asked), Status::Waiting);
        let mut waiting = f(Stage::PlanApproval, vec![running()]);
        waiting.open_wait_kinds = vec!["plan_approval".into()];
        assert_eq!(derive(&waiting), Status::Waiting);
    }

    #[test]
    fn doc_stages_map_onto_statuses() {
        let f = |stage, attempts: Vec<AttemptFacts>| TaskFacts {
            stage: Some(stage),
            attempts,
            ..Default::default()
        };
        let written = vec![ended("succeeded")];
        assert_eq!(
            derive(&f(Stage::Writing, vec![running()])),
            Status::InProgress
        );
        assert_eq!(derive(&f(Stage::DocChanges, written.clone())), Status::Todo);
        assert_eq!(
            derive(&f(Stage::StuckNoDoc, written.clone())),
            Status::NeedsAttention
        );
        for s in [
            Stage::AwaitingReview,
            Stage::ReviewFailed,
            Stage::ReviewIncomplete,
        ] {
            assert_eq!(derive(&f(s, written.clone())), Status::Review, "{s}");
        }
        let reviewing = vec![ended("succeeded"), as_role(running(), Role::Reviewer)];
        assert_eq!(derive(&f(Stage::Reviewing, reviewing)), Status::Review);
        let mut approval = f(Stage::DocApproval, vec![running()]);
        approval.open_wait_kinds = vec!["doc_approval".into()];
        assert_eq!(derive(&approval), Status::Waiting);
        let closed = TaskFacts {
            terminal: Some(Terminal::Done),
            ..approval
        };
        assert_eq!(derive(&closed), Status::Done);
    }

    #[test]
    fn failed_reviewers_neither_fail_the_task_nor_trip_the_builder_breaker() {
        let f = TaskFacts {
            stage: Some(Stage::ReviewIncomplete),
            attempts: vec![
                ended("succeeded"),
                as_role(ended("failed"), Role::Reviewer),
                as_role(ended("failed"), Role::Reviewer),
            ],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::Review);
        let f = TaskFacts {
            attempts: vec![ended("failed"); RETRY_BREAKER],
            ..Default::default()
        };
        assert_eq!(derive(&f), Status::NeedsAttention, "builders still trip it");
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

    #[test]
    fn tasks_from_before_the_pipeline_keep_their_statuses_after_migration() {
        let conn = crate::db::open_memory_at(4).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES
               (1, 'built', 'build'), (1, 'building', 'build'), (1, 'asking', 'debug'),
               (1, 'queued', 'build'), (1, 'chore', 'misc');
             INSERT INTO attempt(task_id, orca_dispatch_id, orca_state, liveness, outcome) VALUES
               (1, 'ctx_1', 'succeeded', 'exited', 'succeeded'),
               (2, 'ctx_2', 'ready', 'live', NULL),
               (3, 'ctx_3', 'ready', 'live', NULL),
               (5, 'ctx_5', 'succeeded', 'exited', 'succeeded');
             INSERT INTO task_event(task_id, kind, actor) VALUES (3, 'question', 'worker');
             INSERT INTO question(task_id, attempt_id, kind, text) VALUES (3, 3, 'question', 'q?');
             INSERT INTO wait(task_id, kind, attempt_id, question_id, opened_event_id)
               VALUES (3, 'user_input', 3, 1, 1);",
        )
        .unwrap();
        crate::db::migrate_for_test(&conn).unwrap();

        let want = [
            Status::Review,
            Status::InProgress,
            Status::Waiting,
            Status::Todo,
            Status::Review,
        ];
        for (i, want) in want.into_iter().enumerate() {
            let id = i as i64 + 1;
            let f = load_facts(&conn, id).unwrap();
            assert_eq!((derive(&f), f.stage), (want, None), "T-{id}");
            assert!(crate::flow::pipeline_view(&conn, id).unwrap().is_none());
        }
        let legacy: Vec<i64> = conn
            .prepare("SELECT legacy FROM task ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(legacy, [1, 1, 1, 1, 0]);
        assert!(
            conn.execute("UPDATE task SET legacy = 0 WHERE id = 1", [])
                .is_err()
        );

        conn.execute_batch(
            "INSERT INTO task(workspace_id, title, kind) VALUES (1, 'new', 'build');
             INSERT INTO attempt(task_id, orca_dispatch_id, orca_state, liveness)
               VALUES (6, 'ctx_6', 'ready', 'live');",
        )
        .unwrap();
        assert_eq!(
            load_facts(&conn, 6).unwrap().stage,
            Some(Stage::Planning),
            "a task created after the migration runs the pipeline"
        );
    }

    #[test]
    fn closed_pipeline_tasks_show_no_stage() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'b', 'build');
             INSERT INTO attempt(task_id, orca_dispatch_id, orca_state, liveness, outcome)
               VALUES (1, 'ctx_1', 'succeeded', 'exited', 'succeeded');",
        )
        .unwrap();
        assert_eq!(
            load_facts(&conn, 1).unwrap().stage,
            Some(Stage::StuckNoPlan)
        );
        conn.execute(
            "INSERT INTO task_event(task_id, kind, actor) VALUES (1, 'done', 'coordinator')",
            [],
        )
        .unwrap();
        let f = load_facts(&conn, 1).unwrap();
        assert_eq!((derive(&f), f.stage), (Status::Done, None));
    }

    #[test]
    fn stack_stage_status_maps_the_gate_stages() {
        let f = |stage, assembled, attempts: Vec<AttemptFacts>, waits: Vec<&str>| TaskFacts {
            stage: Some(stage),
            assembled,
            attempts,
            open_wait_kinds: waits.into_iter().map(str::to_owned).collect(),
            ..Default::default()
        };
        // Waiting on an assembled stack's members; a stack never assembled is still todo.
        assert_eq!(
            derive(&f(Stage::Assembling, true, vec![], vec![])),
            Status::Waiting
        );
        assert_eq!(
            derive(&f(Stage::Assembling, false, vec![], vec![])),
            Status::Todo
        );
        // The gate plan's approval wait is the user's.
        assert_eq!(
            derive(&f(Stage::GateApproval, true, vec![], vec!["plan_approval"])),
            Status::Waiting
        );
        for s in [Stage::AwaitingGate, Stage::GateIncomplete] {
            assert_eq!(
                derive(&f(s, true, vec![ended("succeeded")], vec![])),
                Status::Review,
                "{s}"
            );
        }
        assert_eq!(
            derive(&f(
                Stage::Gating,
                true,
                vec![as_role(running(), Role::Validator)],
                vec![]
            )),
            Status::Review
        );
        assert_eq!(
            derive(&f(
                Stage::GateFailed,
                true,
                vec![ended("succeeded")],
                vec![]
            )),
            Status::NeedsAttention
        );
        assert_eq!(
            derive(&f(Stage::Ready, true, vec![ended("succeeded")], vec![])),
            Status::Ready
        );
        // The push is the user's to finish or merge: an unfinished one needs a rerun.
        assert_eq!(
            derive(&f(Stage::Pushing, true, vec![ended("succeeded")], vec![])),
            Status::NeedsAttention
        );
        assert_eq!(
            derive(&f(Stage::Pushed, true, vec![ended("succeeded")], vec![])),
            Status::Waiting
        );
        assert_eq!(
            derive(&f(Stage::PlanChanges, true, vec![], vec![])),
            Status::Todo
        );
        for s in [
            Stage::StuckRoundLimit,
            Stage::StuckNoVerdict,
            Stage::StepInvalid,
        ] {
            assert_eq!(
                derive(&f(s, true, vec![], vec![])),
                Status::NeedsAttention,
                "{s}"
            );
        }
    }
}
