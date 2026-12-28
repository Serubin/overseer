//! Read models shared by `sr task list|show` and the UI.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::flow::PinnedBase;
use crate::pipeline::{Role, Stage};
use crate::project::Scope;
use crate::status::{self, Status};
use crate::usage::{self, AttemptUsage, Tokens};

#[derive(Debug, Clone, Serialize)]
pub struct TaskRow {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub status: Status,
    pub repo: String,
    pub workspace: String,
    /// The run the task is bound to with `--local-bind`; `None` for the workspace's run.
    pub run: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    /// The PR the `pr` done-when rule found for the branch (D-13).
    pub pr_url: Option<String>,
    /// Open wait kinds, one entry per wait.
    pub waits: Vec<String>,
    /// Build and debug pipeline stage (D-14).
    pub stage: Option<Stage>,
    pub stage_label: Option<String>,
    /// Steps a builder or reviewer flagged with `sr validate suspect` on the approved plan.
    pub suspect_steps: Vec<usize>,
    /// Steps the latest gate's adjudication waived, or the user did (D-26).
    pub waived_steps: Vec<usize>,
    /// Open user_input waits, unanswered escalations, a plan awaiting approval that no
    /// question already counts, and a ready task's push decision.
    pub needs_you: usize,
    pub running_workers: usize,
    pub last_worker: Option<WorkerRow>,
    /// Id of the `done`/`canceled` event that closed the task; `None` while it is open.
    pub closed_event_id: Option<i64>,
    /// Whether cleanup would now remove this closed task's worktree and branch, from the
    /// offline hint (D-27); `None` when it holds neither or has not been checked.
    pub cleanup_eligible: Option<bool>,
    pub cleanup_hint: Option<String>,
    /// What `sr task list` can say about an open pushed design stack's task without GitHub.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_note: Option<String>,
    /// The stack the task belongs to, or that it carries; `None` for a task outside every stack.
    pub stack: Option<StackRef>,
    /// Watches that read or act on the task: live ones, and those fired in the last 24 hours.
    pub watches: Vec<crate::watch::WatchRef>,
    /// Who approves the task's plan: `auto` for a task added after designs, `user` before (D-34).
    pub plan_approval: String,
    /// The design or request the task is linked to; `None` for a task added before designs.
    pub design: Option<crate::design::DesignRef>,
}

/// A task's place in a stack, for `sr task list|show` and the UI.
#[derive(Debug, Clone, Serialize)]
pub struct StackRef {
    pub name: String,
    pub id: i64,
    pub stack_task: String,
    /// The layer position; `None` for a fix member and for the stack task.
    pub position: Option<i64>,
    pub layers: i64,
    /// The layer member a fix member fixes, as `T-k`.
    pub fixes: Option<String>,
    /// This is the stack task itself.
    pub carrier: bool,
    /// The stack task is neither done nor canceled.
    pub open: bool,
}

impl StackRef {
    /// `name#k/n`, `name:fix-of-T-k` or `name`, for the list suffix.
    pub fn short(&self) -> String {
        match (self.position, &self.fixes) {
            (Some(k), _) => format!("{}#{k}/{}", self.name, self.layers),
            (None, Some(t)) => format!("{}:fix-of-{t}", self.name),
            (None, None) => self.name.clone(),
        }
    }

    /// The UI chip text.
    pub fn chip(&self) -> String {
        match (self.position, &self.fixes) {
            (Some(k), _) => format!("stack {} · {k}/{}", self.name, self.layers),
            (None, Some(t)) => format!("stack {} · fix of {t}", self.name),
            (None, None) => format!("stack {}", self.name),
        }
    }
}

fn stack_ref(conn: &Connection, task: i64) -> Result<Option<StackRef>> {
    if let Some(m) = crate::stack::membership(conn, task)? {
        return Ok(Some(StackRef {
            open: !crate::stack::is_closed(conn, &m.stack)?,
            name: m.stack.name,
            id: m.stack.id,
            stack_task: format!("T-{}", m.stack.carrier),
            position: m.position,
            layers: m.layers,
            fixes: m.fixes.map(|t| format!("T-{t}")),
            carrier: false,
        }));
    }
    let carried: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, name FROM stack WHERE carrier_task_id = ?1",
            params![task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, name)) = carried else {
        return Ok(None);
    };
    let layers = conn.query_row(
        "SELECT count(*) FROM stack_member WHERE stack_id = ?1 AND position IS NOT NULL",
        params![id],
        |r| r.get(0),
    )?;
    Ok(Some(StackRef {
        name,
        id,
        stack_task: format!("T-{task}"),
        position: None,
        layers,
        fixes: None,
        carrier: true,
        open: !matches!(
            status::task_status(conn, task)?,
            Status::Done | Status::Canceled
        ),
    }))
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkerRow {
    pub dispatch_id: String,
    pub agent: Option<String>,
    pub state: Option<String>,
    pub liveness: Option<String>,
    pub outcome: Option<String>,
    pub started_at: String,
}

pub fn tasks(conn: &Connection, workspace_id: Option<&Scope>) -> Result<Vec<TaskRow>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.title, t.kind, r.path, w.path, t.worktree, t.branch, t.pr_url,
                t.orca_run_id, t.plan_approval
         FROM task t JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
         WHERE ?1 IS NULL OR t.workspace_id IN (SELECT value FROM json_each(?1)) ORDER BY t.id",
    )?;
    let base = stmt
        .query_map(params![workspace_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, String>(9)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut watches = crate::watch::refs_by_task(conn, workspace_id)?;
    base.into_iter()
        .map(
            |(id, title, kind, repo, workspace, worktree, branch, pr_url, run, approval)| {
                let facts = status::load_facts(conn, id)?;
                let count =
                    |kind: &str| facts.open_wait_kinds.iter().filter(|k| *k == kind).count();
                let open_user_input = count("user_input");
                let plan_approval = if open_user_input == 0 {
                    count("plan_approval") + count("doc_approval")
                } else {
                    0
                };
                let running_workers = facts.attempts.iter().filter(|a| a.is_running()).count();
                let status = status::derive(&facts);
                let closed_event_id = facts
                    .terminal_event_id
                    .filter(|_| matches!(status, Status::Done | Status::Canceled));
                Ok(TaskRow {
                    id: format!("T-{id}"),
                    title,
                    kind,
                    status,
                    repo,
                    workspace,
                    run,
                    worktree,
                    branch,
                    pr_url,
                    needs_you: open_user_input
                        + plan_approval
                        + facts.open_escalations
                        + usize::from(
                            status == Status::Ready && facts.stage != Some(Stage::AwaitingAssembly),
                        ),
                    stage: facts.stage,
                    stage_label: facts.stage.map(|s| s.label().to_owned()),
                    suspect_steps: crate::flow::suspect_steps(conn, id)?,
                    waived_steps: crate::adjudicate::waived_steps(conn, id)?,
                    waits: facts.open_wait_kinds,
                    running_workers,
                    last_worker: last_worker(conn, id)?,
                    closed_event_id,
                    cleanup_eligible: None,
                    cleanup_hint: None,
                    stack_note: None,
                    stack: stack_ref(conn, id)?,
                    watches: watches.remove(&id).unwrap_or_default(),
                    plan_approval: approval,
                    design: crate::design::design_ref(conn, id)?,
                })
            },
        )
        .collect()
}

fn last_worker(conn: &Connection, task_id: i64) -> Result<Option<WorkerRow>> {
    Ok(conn
        .query_row(
            "SELECT orca_dispatch_id, agent, orca_state, liveness, outcome, started_at
             FROM attempt WHERE task_id = ?1 ORDER BY id DESC LIMIT 1",
            params![task_id],
            |r| {
                Ok(WorkerRow {
                    dispatch_id: r.get(0)?,
                    agent: r.get(1)?,
                    state: r.get(2)?,
                    liveness: r.get(3)?,
                    outcome: r.get(4)?,
                    started_at: r.get(5)?,
                })
            },
        )
        .optional()?)
}

/// One worker start of a task, with the model it ran on and its token usage.
#[derive(Debug, Clone, Serialize)]
pub struct AttemptRow {
    pub dispatch_id: String,
    /// The config role (`planner`, `builder`, `reviewer`, `re-review`, `validator`); for
    /// attempts from before models were recorded, the pipeline role.
    pub role: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub agent: Option<String>,
    pub started_at: String,
    pub outcome: Option<String>,
    /// The base a reviewer or validator compared against.
    pub base_pin: Option<PinnedBase>,
    pub usage: AttemptUsage,
}

pub fn attempts(conn: &Connection, task_id: i64) -> Result<Vec<AttemptRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, orca_dispatch_id, config_role, role, model, effort, agent, started_at,
                coalesce(outcome, orca_state), base_pin_sha, base_pin_ref, base_pin_local,
                base_pin_at, base_pin_source
         FROM attempt WHERE task_id = ?1 ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![task_id], |r| {
            let config_role: Option<String> = r.get(2)?;
            let role: Option<String> = r.get(3)?;
            Ok((
                r.get::<_, i64>(0)?,
                AttemptRow {
                    dispatch_id: r.get(1)?,
                    role: config_role
                        .unwrap_or_else(|| Role::parse(role.as_deref()).as_str().to_owned()),
                    model: r.get(4)?,
                    effort: r.get(5)?,
                    agent: r.get(6)?,
                    started_at: r.get(7)?,
                    outcome: r.get(8)?,
                    base_pin: crate::flow::pin_from_row(r, 9)?,
                    usage: AttemptUsage::default(),
                },
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(id, mut a)| {
            a.usage = usage::attempt_usage(conn, id)?;
            Ok(a)
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageTotal {
    #[serde(flatten)]
    pub tokens: Tokens,
    pub weighted: f64,
    /// Attempts whose usage is unknown, not collected or not recorded yet.
    pub unknown_attempts: usize,
}

pub fn usage_total(attempts: &[AttemptRow]) -> UsageTotal {
    let mut tokens = Tokens::default();
    let mut unknown_attempts = 0;
    for a in attempts {
        if a.usage.is_known() {
            tokens.add(&a.usage.total);
        } else {
            unknown_attempts += 1;
        }
    }
    UsageTotal {
        weighted: tokens.weighted(),
        tokens,
        unknown_attempts,
    }
}

#[derive(Debug, Serialize)]
pub struct QuestionRow {
    pub id: String,
    pub task: String,
    /// Path of the task's workspace.
    pub workspace: String,
    pub kind: String,
    pub text: String,
    pub options: Option<String>,
    pub asked_at: String,
    pub answer: Option<String>,
    /// Set when the question was closed instead of answered.
    pub closed: Option<QuestionClosed>,
}

#[derive(Debug, Serialize)]
pub struct QuestionClosed {
    pub at: String,
    pub by: Option<String>,
    pub reason: Option<String>,
}

/// Questions filtered by task, workspace and the run they were asked on (the message's run,
/// else the attempt's, else the workspace's); `None` for any filter means any.
pub fn questions(
    conn: &Connection,
    task_id: Option<i64>,
    workspace_id: Option<&Scope>,
    open_only: bool,
    run: Option<&str>,
) -> Result<Vec<QuestionRow>> {
    let mut stmt = conn.prepare(
        &format!(
            "SELECT q.id, q.task_id, w.path, q.kind, q.text, q.options, q.asked_at, q.answer,
                    q.closed_at, q.closed_by, q.closed_reason
             FROM question q JOIN task t ON t.id = q.task_id JOIN workspace w ON w.id = t.workspace_id
             LEFT JOIN orca_message m ON m.id = q.orca_message_id
             LEFT JOIN attempt a ON a.id = q.attempt_id
             WHERE (?1 IS NULL OR q.task_id = ?1) AND (?2 IS NULL OR t.workspace_id IN (SELECT value FROM json_each(?2)))
               AND (?3 = 0 OR ({}))
               AND (?4 IS NULL OR coalesce(m.run_id, a.orca_run_id, w.orca_run_id) = ?4)
             ORDER BY q.id",
            crate::store::OPEN_QUESTION_Q
        ),
    )?;
    let rows = stmt
        .query_map(params![task_id, workspace_id, open_only, run], |r| {
            Ok(QuestionRow {
                id: format!("Q-{}", r.get::<_, i64>(0)?),
                task: format!("T-{}", r.get::<_, i64>(1)?),
                workspace: r.get(2)?,
                kind: r.get(3)?,
                text: r.get(4)?,
                options: r.get(5)?,
                asked_at: r.get(6)?,
                answer: r.get(7)?,
                closed: match r.get::<_, Option<String>>(8)? {
                    Some(at) => Some(QuestionClosed {
                        at,
                        by: r.get(9)?,
                        reason: r.get(10)?,
                    }),
                    None => None,
                },
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

#[derive(Debug, Serialize)]
pub struct EventRow {
    pub at: String,
    pub kind: String,
    pub actor: String,
    pub body: Option<String>,
}

pub fn events(conn: &Connection, task_id: i64, limit: usize) -> Result<Vec<EventRow>> {
    let mut stmt = conn.prepare(
        "SELECT created_at, kind, actor, body FROM
           (SELECT * FROM task_event WHERE task_id = ?1 ORDER BY id DESC LIMIT ?2)
         ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![task_id, limit as i64], |r| {
            Ok(EventRow {
                at: r.get(0)?,
                kind: r.get(1)?,
                actor: r.get(2)?,
                body: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}
