//! Derived task status (PLAN.md "Data model", D-3). Nothing here is ever stored.

use std::fmt;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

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
    let mut open_wait_kinds = stmt
        .query_map(params![task_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let open_escalations: i64 = conn.query_row(
        &format!(
            "SELECT count(*) FROM question WHERE task_id = ?1 AND kind = 'escalation' AND {}",
            crate::store::OPEN_QUESTION
        ),
        params![task_id],
        |r| r.get(0),
    )?;
    let open_escalations = open_escalations as usize;
    let (kind, legacy): (String, bool) = conn.query_row(
        "SELECT kind, legacy FROM task WHERE id = ?1",
        params![task_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut assembled = false;
    let mut design = None;
    let mut relay_pending = false;
    let mut replan_owed = false;
    let mut ruling_first = false;
    let (attempts, stage) = if kind == "doc" {
        let f = crate::doc::load(conn, task_id)?;
        let stage = match terminal {
            Some(_) => None,
            None => crate::doc::derive_stage(&f),
        };
        (f.attempts.into_iter().map(|a| a.facts).collect(), stage)
    } else if pipeline::has_stage(&kind, legacy) {
        let p = pipeline::load(conn, task_id)?;
        let stage = match terminal {
            Some(_) => None,
            None => pipeline::derive_stage(&p),
        };
        assembled = p.stack.as_ref().is_some_and(|s| s.assembly.is_some());
        design = p.stack.as_ref().and_then(|s| s.design.clone());
        relay_pending = terminal.is_none() && p.relay_pending();
        replan_owed = p.pending_replan(pipeline::Scope::Build).is_some();
        // A newer plan's approval waits for the ruling on the gate it would replace.
        ruling_first = matches!(
            stage,
            Some(Stage::AwaitingAdjudication | Stage::Adjudicating | Stage::AdjudicationIncomplete)
        ) && p
            .plans
            .last()
            .is_some_and(|x| x.decision.is_none() && x.amends.is_none());
        (p.attempts.into_iter().map(|a| a.facts).collect(), stage)
    } else {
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
                    role: Role::Builder,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        (attempts, None)
    };
    // As is its question while a plan review's interrupt stands for the same decision.
    let interrupted_plan = stage == Some(Stage::Interrupted)
        && crate::interrupt::open_of(conn, task_id)?
            .iter()
            .any(|i| i.plan_id.is_some());
    if (stage.is_some_and(|s| s.is_plan_review() || s.is_round_decision())
        || relay_pending
        || ruling_first
        || interrupted_plan)
        && let Some(qid) = crate::plan_review::open_plan_question_id(conn, task_id)?
    {
        // The wait of the plan's open question; any other open wait stays.
        let own: Option<String> = conn
            .query_row(
                "SELECT kind FROM wait WHERE task_id = ?1 AND closed_at IS NULL
                   AND kind = 'user_input' AND question_id = ?2 ORDER BY id LIMIT 1",
                params![task_id, qid],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(kind) = own
            && let Some(i) = open_wait_kinds.iter().position(|k| *k == kind)
        {
            open_wait_kinds.remove(i);
        }
    }
    // The revision a replan replaces still has its approval wait: not the user's to answer.
    let replanning = matches!(
        stage,
        Some(Stage::AwaitingReplan | Stage::Planning | Stage::StuckNoPlan)
    );
    if (replan_owed && replanning) || ruling_first {
        open_wait_kinds.retain(|k| k != "plan_approval");
    }
    Ok(TaskFacts {
        terminal,
        terminal_event_id,
        open_wait_kinds,
        open_escalations,
        attempts,
        stage,
        assembled,
        design,
        relay_pending,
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
