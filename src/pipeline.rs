//! Plan → build → review → validation-gate pipeline for build and debug tasks (D-14).
//! The stage is derived from rows, never stored, like the status (status.rs).

use std::fmt;

use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::status::AttemptFacts;

/// Consecutive reviewer or validator attempts that end without a verdict before the same.
pub const MAX_NO_VERDICT: usize = 3;
pub const MAX_STEPS: usize = 50;
pub const MAX_PLAN_BYTES: usize = 256 * 1024;
pub const MAX_REPORT_BYTES: usize = 64 * 1024;
const MAX_SUMMARY_CHARS: usize = 300;
const MAX_EVIDENCE_BYTES: usize = 4 * 1024;
const MAX_FINDINGS: usize = 100;

pub fn is_pipeline_kind(kind: &str) -> bool {
    matches!(kind, "build" | "debug")
}

/// Whether the task runs the pipeline: a build or debug task created after migration 0005.
pub fn uses_pipeline(kind: &str, legacy: bool) -> bool {
    is_pipeline_kind(kind) && !legacy
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Builder,
    Reviewer,
    Validator,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Builder => "builder",
            Role::Reviewer => "reviewer",
            Role::Validator => "validator",
        }
    }

    /// `None` (rows from before the pipeline) is a builder.
    pub fn parse(s: Option<&str>) -> Role {
        match s {
            Some("reviewer") => Role::Reviewer,
            Some("validator") => Role::Validator,
            _ => Role::Builder,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Planning,
    PlanApproval,
    PlanChanges,
    AwaitingBuild,
    Building,
    AwaitingReview,
    Reviewing,
    ReviewFailed,
    ReviewIncomplete,
    AwaitingValidation,
    Validating,
    ValidationFailed,
    ValidationIncomplete,
    /// A validator reported a wrong plan step; the user decides before anything else runs.
    StepInvalid,
    Ready,
    StuckNoPlan,
    StuckRoundLimit,
    StuckNoVerdict,
    /// Doc tasks (D-18): the writer is writing or revising the doc.
    Writing,
    DocApproval,
    DocChanges,
    StuckNoDoc,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Planning => "planning",
            Stage::PlanApproval => "plan_approval",
            Stage::PlanChanges => "plan_changes",
            Stage::AwaitingBuild => "awaiting_build",
            Stage::Building => "building",
            Stage::AwaitingReview => "awaiting_review",
            Stage::Reviewing => "reviewing",
            Stage::ReviewFailed => "review_failed",
            Stage::ReviewIncomplete => "review_incomplete",
            Stage::AwaitingValidation => "awaiting_validation",
            Stage::Validating => "validating",
            Stage::ValidationFailed => "validation_failed",
            Stage::ValidationIncomplete => "validation_incomplete",
            Stage::StepInvalid => "step_invalid",
            Stage::Ready => "ready",
            Stage::StuckNoPlan => "stuck_no_plan",
            Stage::StuckRoundLimit => "stuck_round_limit",
            Stage::StuckNoVerdict => "stuck_no_verdict",
            Stage::Writing => "writing",
            Stage::DocApproval => "doc_approval",
            Stage::DocChanges => "doc_changes",
            Stage::StuckNoDoc => "stuck_no_doc",
        }
    }

    /// Short text for the UI chip.
    pub fn label(self) -> &'static str {
        match self {
            Stage::Planning => "planning",
            Stage::PlanApproval => "plan approval",
            Stage::PlanChanges => "plan changes",
            Stage::AwaitingBuild => "build approved",
            Stage::Building => "building",
            Stage::AwaitingReview => "awaiting review",
            Stage::Reviewing => "reviewing",
            Stage::ReviewFailed => "review failed",
            Stage::ReviewIncomplete => "review incomplete",
            Stage::AwaitingValidation => "awaiting validation",
            Stage::Validating => "validating",
            Stage::ValidationFailed => "validation failed",
            Stage::ValidationIncomplete => "validation incomplete",
            Stage::StepInvalid => "step invalid",
            Stage::Ready => "ready",
            Stage::StuckNoPlan => "no plan",
            Stage::StuckRoundLimit => "round limit",
            Stage::StuckNoVerdict => "no verdicts",
            Stage::Writing => "writing",
            Stage::DocApproval => "doc approval",
            Stage::DocChanges => "doc changes",
            Stage::StuckNoDoc => "no doc",
        }
    }

    pub fn is_stuck(self) -> bool {
        matches!(
            self,
            Stage::StuckNoPlan | Stage::StuckRoundLimit | Stage::StuckNoVerdict | Stage::StuckNoDoc
        )
    }

    /// Stages `sr task advance` acts on.
    pub fn is_actionable(self) -> bool {
        matches!(
            self,
            Stage::AwaitingBuild
                | Stage::AwaitingReview
                | Stage::ReviewFailed
                | Stage::ReviewIncomplete
                | Stage::AwaitingValidation
                | Stage::ValidationFailed
                | Stage::ValidationIncomplete
        )
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---- facts and derivation -----------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct PlanFacts {
    pub id: i64,
    pub revision: i64,
    pub event_id: i64,
    /// `(approved, decision event id)`.
    pub decision: Option<(bool, i64)>,
    /// The revision this one amends: it differs from it only in the VALIDATION section (D-22).
    pub amends: Option<i64>,
}

/// The user's answer to a validation verdict that reported `step_invalid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepInvalidDecision {
    /// The steps stay as they are; only real failures go to the builder.
    Accepted,
    /// The plan gets a new revision.
    Revise,
}

impl StepInvalidDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            StepInvalidDecision::Accepted => "accepted",
            StepInvalidDecision::Revise => "revise",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "accepted" => Some(StepInvalidDecision::Accepted),
            "revise" => Some(StepInvalidDecision::Revise),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct VerdictFacts {
    pub pass: bool,
    pub plan_id: i64,
    pub event_id: i64,
    /// Validator verdicts only; `None` for reviews and rows from before `step_invalid`.
    pub failed_steps: Option<usize>,
    pub invalid_steps: usize,
    pub decision: Option<StepInvalidDecision>,
}

impl VerdictFacts {
    /// Whether it uses up a failed round. With `step_invalid` steps it counts only once the user
    /// accepted them and a real failure remains.
    pub fn counts_as_failed_round(&self) -> bool {
        !self.pass
            && (self.invalid_steps == 0
                || (self.failed_steps.unwrap_or(0) > 0
                    && self.decision == Some(StepInvalidDecision::Accepted)))
    }

    /// A validation the user accepted as passing: every non-passing step was `step_invalid`.
    fn accepted_as_passing(&self) -> bool {
        self.decision == Some(StepInvalidDecision::Accepted) && self.failed_steps == Some(0)
    }
}

#[derive(Debug, Clone, Default)]
pub struct RoleAttempt {
    pub id: i64,
    pub role: Role,
    /// The attempt's first event; orders attempts on the task's event timeline.
    pub start_event: i64,
    /// Its `worker_done` event, else its last event once it ended.
    pub end_event: Option<i64>,
    pub facts: AttemptFacts,
    pub verdict: Option<VerdictFacts>,
    /// A planner: it writes the plan and never builds it.
    pub plan_only: bool,
    /// The approved revision the attempt started on; `None` for builders from before the pipeline.
    pub plan_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct PipelineFacts {
    /// Oldest revision first.
    pub plans: Vec<PlanFacts>,
    /// Oldest start first.
    pub attempts: Vec<RoleAttempt>,
    pub last_override: Option<i64>,
    pub head_moved: Vec<i64>,
    /// Failed verdicts against one approved plan before the task needs the user.
    pub max_failed_rounds: usize,
}

impl Default for PipelineFacts {
    fn default() -> Self {
        PipelineFacts {
            plans: Vec::new(),
            attempts: Vec::new(),
            last_override: None,
            head_moved: Vec::new(),
            max_failed_rounds: crate::config::DEFAULT_FAILED_ROUND_CAP,
        }
    }
}

impl PipelineFacts {
    /// The revision in force, if it is approved. Declined amendments are not in `plans`.
    pub fn approved_plan(&self) -> Option<&PlanFacts> {
        self.plans
            .last()
            .filter(|p| matches!(p.decision, Some((true, _))))
    }

    /// `plan` and the revisions it amends, newest first; the last is the chain's root.
    pub fn chain<'a>(&'a self, plan: &'a PlanFacts) -> Vec<&'a PlanFacts> {
        let mut out = vec![plan];
        let mut cur = plan;
        while let Some(parent) = cur
            .amends
            .and_then(|id| self.plans.iter().find(|p| p.id == id))
        {
            out.push(parent);
            cur = parent;
        }
        out
    }

    /// Ids of `chain(plan)`.
    pub fn chain_ids(&self, plan: &PlanFacts) -> Vec<i64> {
        self.chain(plan).iter().map(|p| p.id).collect()
    }

    /// The event the build counts from: the approval of the chain's root, so approving an
    /// amendment never sends a built task back to `awaiting_build`.
    fn build_approved_at(&self, plan: &PlanFacts) -> Option<i64> {
        match self.chain(plan).last()?.decision {
            Some((true, ev)) => Some(ev),
            _ => None,
        }
    }

    /// Whether `a` is a validator attempt that ended on a revision of `plan`'s chain other than
    /// `plan`: its verdict judged steps that are no longer in force.
    fn superseded_gate(&self, a: &RoleAttempt, plan: &PlanFacts) -> bool {
        a.role == Role::Validator
            && !a.facts.is_running()
            && a.plan_id
                .is_some_and(|id| id != plan.id && self.chain(plan).iter().any(|p| p.id == id))
    }

    /// The attempts that count toward the stage of the revision in force: no planner's, and no
    /// finished gate on a superseded revision of the chain.
    pub fn build_attempts(&self, plan: &PlanFacts) -> Vec<&RoleAttempt> {
        self.attempts
            .iter()
            .filter(|a| !a.plan_only && !self.superseded_gate(a, plan))
            .collect()
    }

    /// Verdicts that count for the revision in force: a review on any revision of its chain, a
    /// validation only on the revision itself.
    pub fn verdicts_in_force(&self, role: Role) -> Vec<&VerdictFacts> {
        let Some(plan) = self.approved_plan() else {
            return Vec::new();
        };
        let chain = self.chain_ids(plan);
        self.attempts
            .iter()
            .filter(|a| a.role == role)
            .filter_map(|a| a.verdict.as_ref())
            .filter(|v| match role {
                Role::Validator => v.plan_id == plan.id,
                _ => chain.contains(&v.plan_id),
            })
            .collect()
    }

    /// Failed verdicts against the approved plan since the last round-limit override.
    pub fn failed_rounds(&self) -> usize {
        let since = self.last_override.unwrap_or(0);
        [Role::Reviewer, Role::Validator]
            .into_iter()
            .flat_map(|r| self.verdicts_in_force(r))
            .filter(|v| v.counts_as_failed_round() && v.event_id > since)
            .count()
    }

    /// Reviewer and validator attempts at the end of the timeline that ended without a verdict.
    pub fn trailing_no_verdict(&self) -> usize {
        let since = self.last_override.unwrap_or(0);
        let superseded = |a: &RoleAttempt| {
            self.plans
                .last()
                .is_some_and(|plan| self.superseded_gate(a, plan))
        };
        self.attempts
            .iter()
            .rev()
            .filter(|a| !superseded(a))
            .take_while(|a| {
                a.role != Role::Builder
                    && a.start_event > since
                    && !a.facts.is_running()
                    && a.verdict.is_none()
            })
            .count()
    }

    fn moved_after(&self, event: i64) -> bool {
        self.head_moved.iter().any(|m| *m > event)
    }
}

pub fn derive_stage(p: &PipelineFacts) -> Option<Stage> {
    let running = p.attempts.iter().rev().find(|a| a.facts.is_running());
    let last = p.attempts.last();
    let Some(plan) = p.plans.last() else {
        if running.is_some_and(|a| a.role == Role::Builder) {
            return Some(Stage::Planning);
        }
        if last.is_some_and(|a| a.role == Role::Builder && a.facts.is_succeeded()) {
            return Some(Stage::StuckNoPlan);
        }
        return None;
    };
    let approved_at = match plan.decision {
        None => return Some(Stage::PlanApproval),
        Some((false, _)) => return Some(Stage::PlanChanges),
        Some((true, _)) => p.build_approved_at(plan)?,
    };
    // Once a plan is approved, a planner's attempt is neither the build nor its progress.
    let build = p.build_attempts(plan);
    // A revision request holds the plan open whatever attempt follows, such as the re-planning
    // builder of combined mode, until a new revision exists.
    if p.attempts
        .iter()
        .filter_map(|a| a.verdict.as_ref())
        .any(|v| v.plan_id == plan.id && v.decision == Some(StepInvalidDecision::Revise))
    {
        return Some(Stage::PlanChanges);
    }
    // Ahead of the caps: the user answers a wrong step before anything else runs.
    if let Some(last) = build.last()
        && last.role == Role::Validator
        && !last.facts.is_running()
        && last
            .verdict
            .as_ref()
            .is_some_and(|v| v.plan_id == plan.id && v.invalid_steps > 0 && v.decision.is_none())
    {
        return Some(Stage::StepInvalid);
    }
    if p.failed_rounds() >= p.max_failed_rounds {
        return Some(Stage::StuckRoundLimit);
    }
    if p.trailing_no_verdict() >= MAX_NO_VERDICT {
        return Some(Stage::StuckNoVerdict);
    }
    let running = build.iter().rev().find(|a| a.facts.is_running());
    if let Some(r) = running {
        return Some(match r.role {
            Role::Builder => Stage::Building,
            Role::Reviewer => Stage::Reviewing,
            Role::Validator => Stage::Validating,
        });
    }
    let Some(last) = build.last() else {
        return Some(Stage::AwaitingBuild);
    };
    if last.role != Role::Builder && last.start_event < approved_at {
        return Some(Stage::AwaitingBuild);
    }
    Some(match last.role {
        Role::Builder => {
            if !last.facts.is_succeeded() {
                return None;
            }
            if last.end_event.is_none_or(|e| e < approved_at) {
                Stage::AwaitingBuild
            } else {
                Stage::AwaitingReview
            }
        }
        Role::Reviewer => match &last.verdict {
            Some(v) if v.pass && p.moved_after(v.event_id) => Stage::AwaitingReview,
            Some(v) if v.pass => Stage::AwaitingValidation,
            Some(_) => Stage::ReviewFailed,
            None => Stage::ReviewIncomplete,
        },
        Role::Validator => match &last.verdict {
            Some(v) if (v.pass || v.accepted_as_passing()) && p.moved_after(v.event_id) => {
                Stage::AwaitingReview
            }
            Some(v) if v.pass || v.accepted_as_passing() => Stage::Ready,
            Some(_) => Stage::ValidationFailed,
            None => Stage::ValidationIncomplete,
        },
    })
}

pub fn load(conn: &Connection, task_id: i64) -> Result<PipelineFacts> {
    let mut stmt = conn.prepare_cached(
        "SELECT p.id, p.revision, p.event_id, d.decision, d.event_id, p.amends
         FROM plan p LEFT JOIN plan_decision d ON d.plan_id = p.id
         WHERE p.task_id = ?1 AND NOT (p.amends IS NOT NULL AND coalesce(d.decision, '') = 'changes_requested')
         ORDER BY p.revision",
    )?;
    let plans = stmt
        .query_map(params![task_id], |r| {
            let decision: Option<String> = r.get(3)?;
            let ev: Option<i64> = r.get(4)?;
            Ok(PlanFacts {
                id: r.get(0)?,
                revision: r.get(1)?,
                event_id: r.get(2)?,
                decision: decision.zip(ev).map(|(d, e)| (d == "approved", e)),
                amends: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut stmt = conn.prepare_cached(
        "SELECT a.id, a.role, a.outcome, a.orca_state, a.liveness, a.attention,
                (SELECT min(e.id) FROM task_event e WHERE e.attempt_id = a.id),
                (SELECT min(e.id) FROM task_event e WHERE e.attempt_id = a.id AND e.kind = 'worker_done'),
                (SELECT max(e.id) FROM task_event e WHERE e.attempt_id = a.id),
                v.result, v.plan_id, v.event_id, a.config_role, v.failed_steps, v.invalid_steps,
                d.decision, a.plan_id
         FROM attempt a LEFT JOIN verdict v ON v.attempt_id = a.id
              LEFT JOIN verdict_decision d ON d.verdict_id = v.id
         WHERE a.task_id = ?1",
    )?;
    let mut attempts = stmt
        .query_map(params![task_id], |r| {
            let role = Role::parse(r.get::<_, Option<String>>(1)?.as_deref());
            let attention: Option<String> = r.get(5)?;
            let facts = AttemptFacts {
                outcome: r.get(2)?,
                orca_state: r.get(3)?,
                liveness: r.get(4)?,
                attention: attention
                    .and_then(|a| serde_json::from_str(&a).ok())
                    .unwrap_or_default(),
                role,
            };
            let id: i64 = r.get(0)?;
            let start: Option<i64> = r.get(6)?;
            let done: Option<i64> = r.get(7)?;
            let last: Option<i64> = r.get(8)?;
            let end_event = done.or(if facts.is_running() { None } else { last });
            let result: Option<String> = r.get(9)?;
            let verdict = match (
                result,
                r.get::<_, Option<i64>>(10)?,
                r.get::<_, Option<i64>>(11)?,
            ) {
                (Some(res), Some(plan_id), Some(event_id)) => Some(VerdictFacts {
                    pass: res == "pass",
                    plan_id,
                    event_id,
                    failed_steps: r.get::<_, Option<i64>>(13)?.map(|n| n as usize),
                    invalid_steps: r.get::<_, Option<i64>>(14)?.unwrap_or(0) as usize,
                    decision: r
                        .get::<_, Option<String>>(15)?
                        .as_deref()
                        .and_then(StepInvalidDecision::parse),
                }),
                _ => None,
            };
            let plan_only = r.get::<_, Option<String>>(12)?.as_deref() == Some("planner");
            Ok(RoleAttempt {
                id,
                role,
                start_event: start.unwrap_or(0),
                end_event,
                facts,
                verdict,
                plan_only,
                plan_id: r.get(16)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    attempts.sort_by_key(|a| (a.start_event, a.id));
    let last_override = conn.query_row(
        "SELECT max(id) FROM task_event WHERE task_id = ?1 AND kind = 'round_limit_override'",
        params![task_id],
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare_cached(
        "SELECT id FROM task_event WHERE task_id = ?1 AND kind = 'head_moved' ORDER BY id",
    )?;
    let head_moved = stmt
        .query_map(params![task_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(PipelineFacts {
        plans,
        attempts,
        last_override,
        head_moved,
        max_failed_rounds: crate::config::max_failed_rounds()?,
    })
}

// ---- plan text ----------------------------------------------------------------------------

fn heading(line: &str) -> Option<(usize, &str)> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let level = t.bytes().take_while(|b| *b == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &t[level..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((level, rest.trim().trim_end_matches('#').trim()))
}

fn is_fence(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("```") || t.starts_with("~~~")
}

/// `(indent, text after the marker)` for a `1.`, `1)`, `-`, `*` or `+` list item.
fn list_item(line: &str) -> Option<(usize, &str)> {
    let t = line.trim_start_matches(' ');
    let indent = line.len() - t.len();
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    let rest = if digits > 0 && digits <= 9 {
        t[digits..].strip_prefix(['.', ')'])?
    } else {
        t.strip_prefix(['-', '*', '+'])?
    };
    if rest.is_empty() {
        return Some((indent, ""));
    }
    rest.starts_with([' ', '\t'])
        .then(|| (indent, rest.trim_start()))
}

fn is_validation_heading(text: &str) -> bool {
    let up = text.to_ascii_uppercase();
    up.strip_prefix("VALIDATION")
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
}

/// A line without its terminator, as `str::lines` yields it.
fn bare(line: &str) -> &str {
    let l = line.strip_suffix('\n').unwrap_or(line);
    l.strip_suffix('\r').unwrap_or(l)
}

/// Where the VALIDATION section sits: `body[..section_start]` ends with the heading line and its
/// terminator, and the body is that, the section and `body[section_end..]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidationSpan {
    pub section_start: usize,
    pub section_end: usize,
    pub level: usize,
}

impl ValidationSpan {
    pub fn section<'a>(&self, body: &'a str) -> &'a str {
        &body[self.section_start..self.section_end]
    }

    pub fn suffix<'a>(&self, body: &'a str) -> &'a str {
        &body[self.section_end..]
    }
}

/// Splits the plan body around its VALIDATION section: the first heading named VALIDATION outside
/// a code fence, up to the next heading at its level or above outside a fence.
pub fn validation_span(body: &str) -> Result<ValidationSpan> {
    let mut offset = 0;
    let mut fenced = false;
    let mut start = None;
    for raw in body.split_inclusive('\n') {
        let l = bare(raw);
        let end = offset + raw.len();
        if let Some((_, level)) = start {
            if is_fence(l) {
                fenced = !fenced;
            } else if !fenced
                && let Some((lv, _)) = heading(l)
                && lv <= level
            {
                let (section_start, _) = start.expect("set above");
                return Ok(ValidationSpan {
                    section_start,
                    section_end: offset,
                    level,
                });
            }
        } else if is_fence(l) {
            fenced = !fenced;
        } else if !fenced
            && let Some((level, text)) = heading(l)
            && is_validation_heading(text)
        {
            start = Some((end, level));
            fenced = false;
        }
        offset = end;
    }
    match start {
        Some((section_start, level)) => Ok(ValidationSpan {
            section_start,
            section_end: body.len(),
            level,
        }),
        None => bail!(
            "the plan has no VALIDATION section (a heading named VALIDATION with a list of steps)"
        ),
    }
}

/// The lines before the first step, and the steps with their continuation lines.
fn parse_section(section: &str) -> (Vec<&str>, Vec<Vec<&str>>) {
    let mut intro: Vec<&str> = Vec::new();
    let mut steps: Vec<Vec<&str>> = Vec::new();
    let mut base_indent: Option<usize> = None;
    let mut fenced = false;
    for l in section.lines() {
        if is_fence(l) {
            fenced = !fenced;
            match steps.last_mut() {
                Some(s) => s.push(l),
                None => intro.push(l),
            }
            continue;
        }
        if !fenced
            && let Some((indent, text)) = list_item(l)
            && base_indent.is_none_or(|b| indent <= b)
        {
            base_indent.get_or_insert(indent);
            steps.push(vec![text]);
            continue;
        }
        match steps.last_mut() {
            Some(s) => s.push(l),
            None => intro.push(l),
        }
    }
    (intro, steps)
}

/// The steps of the plan's VALIDATION section: its top-level list items, each with its
/// continuation lines.
pub fn validation_steps(body: &str) -> Result<Vec<String>> {
    let span = validation_span(body)?;
    let (_, steps) = parse_section(span.section(body));
    let steps: Vec<String> = steps
        .into_iter()
        .map(|s| s.join("\n").trim_end().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if steps.is_empty() {
        bail!("the plan's VALIDATION section lists no steps");
    }
    if steps.len() > MAX_STEPS {
        bail!(
            "the plan's VALIDATION section lists {} steps; the limit is {MAX_STEPS}",
            steps.len()
        );
    }
    Ok(steps)
}

/// The text of the VALIDATION section before its first step, without surrounding blank lines.
pub fn validation_intro(body: &str) -> Result<String> {
    let span = validation_span(body)?;
    let (intro, _) = parse_section(span.section(body));
    Ok(intro.join("\n").trim().to_owned())
}

/// Whether `child` differs from `parent` only inside the VALIDATION section: the text before it,
/// its heading and the text after it are byte-identical.
pub fn validation_only_change(parent: &str, child: &str) -> Result<()> {
    let (p, c) = (validation_span(parent)?, validation_span(child)?);
    if parent[..p.section_start] != child[..c.section_start] || p.suffix(parent) != c.suffix(child)
    {
        bail!(
            "the amended text changes the plan outside its VALIDATION section; an amendment \
             replaces only the lines under the VALIDATION heading"
        );
    }
    Ok(())
}

/// The parent with its VALIDATION section replaced by `section`; refuses a `section` that moves
/// the section's end (a heading at or above its level outside a fence, or an unclosed fence).
pub fn splice_validation(parent: &str, section: &str) -> Result<String> {
    let span = validation_span(parent)?;
    let heading_end = &parent[..span.section_start];
    let suffix = span.suffix(parent);
    if section.lines().filter(|l| is_fence(l)).count() % 2 == 1 {
        bail!("a code fence in the new VALIDATION text is never closed");
    }
    let mut body = String::with_capacity(heading_end.len() + section.len() + suffix.len() + 2);
    body.push_str(heading_end);
    body.push_str(section);
    if !suffix.is_empty() && !section.ends_with('\n') {
        body.push_str(if heading_end.ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        });
    }
    body.push_str(suffix);
    validation_only_change(parent, &body).map_err(|_| {
        anyhow::anyhow!(
            "the new VALIDATION text would change the plan outside its section: it holds a \
             heading at or above the VALIDATION heading's level (pass only the lines under the \
             heading, not the heading itself), or a code fence it never closes"
        )
    })?;
    Ok(body)
}

/// What changed between two VALIDATION sections, by whole steps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ValidationDiff {
    /// Steps of the old section with no equal step left in the new one: `(old number, text)`.
    pub removed: Vec<(usize, String)>,
    /// Steps of the new section with no equal step in the old one: `(new number, text)`.
    pub added: Vec<(usize, String)>,
    /// Unchanged steps that moved: `(old number, new number)`.
    pub renumbered: Vec<(usize, usize)>,
    /// The section text before the first step, old and new, when it changed.
    pub intro: Option<(String, String)>,
}

impl ValidationDiff {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty()
            && self.added.is_empty()
            && self.renumbered.is_empty()
            && self.intro.is_none()
    }
}

/// A longest-common-subsequence diff over whole steps (at most [`MAX_STEPS`] each, so the table
/// stays small).
pub fn validation_diff(
    old_steps: &[String],
    new_steps: &[String],
    old_intro: &str,
    new_intro: &str,
) -> ValidationDiff {
    let (n, m) = (old_steps.len(), new_steps.len());
    let mut lcs = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if old_steps[i] == new_steps[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut d = ValidationDiff::default();
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && old_steps[i] == new_steps[j] {
            if i != j {
                d.renumbered.push((i + 1, j + 1));
            }
            i += 1;
            j += 1;
        } else if j == m || (i < n && lcs[i + 1][j] >= lcs[i][j + 1]) {
            d.removed.push((i + 1, old_steps[i].clone()));
            i += 1;
        } else {
            d.added.push((j + 1, new_steps[j].clone()));
            j += 1;
        }
    }
    if old_intro != new_intro {
        d.intro = Some((old_intro.to_owned(), new_intro.to_owned()));
    }
    d
}

/// Requires a `Scope` section with content: the edge cases and threat model in scope, and what
/// is out of scope. Reviewers judge against it.
pub fn scope_section(body: &str) -> Result<()> {
    let lines: Vec<&str> = body.lines().collect();
    let mut fenced = false;
    let mut start = None;
    for (i, l) in lines.iter().enumerate() {
        if is_fence(l) {
            fenced = !fenced;
            continue;
        }
        if !fenced
            && let Some((level, text)) = heading(l)
            && text.eq_ignore_ascii_case("scope")
        {
            start = Some((i, level));
            break;
        }
    }
    let missing = || {
        anyhow::anyhow!(
            "the plan has no Scope section (a `## Scope` heading listing the edge cases and \
             threat model in scope, and what is out of scope)"
        )
    };
    let (start, level) = start.ok_or_else(missing)?;
    let mut fenced = false;
    for l in &lines[start + 1..] {
        if is_fence(l) {
            fenced = !fenced;
        } else if !fenced && heading(l).is_some_and(|(lv, _)| lv <= level) {
            break;
        }
        if !l.trim().is_empty() {
            return Ok(());
        }
    }
    bail!("the plan's Scope section is empty; list what is in scope and what is out of scope")
}

// ---- verdict reports ----------------------------------------------------------------------

/// How a finding counts: `Blocker` and `ShouldFix` fail a review, `Minor` and `FollowUp` never do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Blocker,
    ShouldFix,
    Minor,
    FollowUp,
}

impl Severity {
    pub fn is_blocking(self) -> bool {
        matches!(self, Severity::Blocker | Severity::ShouldFix)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Area {
    Code,
    Plan,
    Brief,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub severity: Severity,
    pub area: Area,
    pub location: String,
    pub summary: String,
    #[serde(default)]
    pub detail: String,
    /// The key of the user's decision this finding reports as contradicted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
}

/// How the work stands against one of the user's decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    Kept,
    Contradicted,
    NotAddressed,
}

/// A reviewer's judgment of one decision in the log it was given.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRow {
    pub id: String,
    pub status: DecisionStatus,
    /// The plan, code or commit line the status rests on.
    pub evidence: String,
    /// `plan`, `path:line` or `commit <sha>`.
    pub location: String,
}

/// A reviewer's overall result; it must agree with the findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewReport {
    pub result: Verdict,
    pub findings: Vec<Finding>,
    /// One row per decision in the log the review was given; absent in older verdicts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<DecisionRow>,
}

impl ReviewReport {
    /// Blocker and should_fix findings: the ones that fail a review.
    pub fn blocking(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity.is_blocking())
            .count()
    }

    pub fn count(&self, severity: Severity) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == severity)
            .count()
    }

    pub fn pass(&self) -> bool {
        self.result == Verdict::Pass
    }

    /// `3 kept, 1 contradicted, 0 not_addressed`.
    pub fn decisions_line(&self) -> String {
        let n = |s: DecisionStatus| self.decisions.iter().filter(|d| d.status == s).count();
        format!(
            "{} kept, {} contradicted, {} not_addressed",
            n(DecisionStatus::Kept),
            n(DecisionStatus::Contradicted),
            n(DecisionStatus::NotAddressed)
        )
    }

    /// `1 blocker, 2 should_fix, 0 minor, 1 follow_up`.
    pub fn counts_line(&self) -> String {
        format!(
            "{} blocker, {} should_fix, {} minor, {} follow_up",
            self.count(Severity::Blocker),
            self.count(Severity::ShouldFix),
            self.count(Severity::Minor),
            self.count(Severity::FollowUp)
        )
    }

    /// Reads a stored verdict body, including those written before the severity bar: `blocking`
    /// reads as `blocker`, and a missing `result` is derived from the findings.
    pub fn from_stored(raw: &str) -> Result<ReviewReport> {
        Self::from_stored_value(serde_json::from_str(raw)?)
    }

    pub fn from_stored_value(mut v: serde_json::Value) -> Result<ReviewReport> {
        if let Some(findings) = v.get_mut("findings").and_then(|f| f.as_array_mut()) {
            for f in findings {
                if f.get("severity").and_then(|s| s.as_str()) == Some("blocking") {
                    f["severity"] = "blocker".into();
                }
            }
        }
        if v.get("result").is_none() {
            let blocked = v
                .get("findings")
                .and_then(|f| f.as_array())
                .is_some_and(|fs| {
                    fs.iter().any(|f| {
                        matches!(
                            f.get("severity").and_then(|s| s.as_str()),
                            Some("blocker" | "should_fix")
                        )
                    })
                });
            if let Some(obj) = v.as_object_mut() {
                obj.insert(
                    "result".into(),
                    if blocked { "fail" } else { "pass" }.into(),
                );
            }
        }
        Ok(serde_json::from_value(v)?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepOutcome {
    Pass,
    Fail,
    /// The step itself is wrong or cannot be run as written; it says nothing about the code.
    StepInvalid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepResult {
    pub step: usize,
    pub result: StepOutcome,
    pub evidence: String,
    /// What the validator saw when it ran the step correctly; `step_invalid` steps only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationReport {
    pub steps: Vec<StepResult>,
}

impl ValidationReport {
    pub fn pass(&self) -> bool {
        self.steps.iter().all(|s| s.result == StepOutcome::Pass)
    }

    pub fn failed(&self) -> usize {
        self.count(StepOutcome::Fail)
    }

    pub fn invalid(&self) -> usize {
        self.count(StepOutcome::StepInvalid)
    }

    /// The numbers of the `step_invalid` steps, in order.
    pub fn invalid_steps(&self) -> Vec<usize> {
        self.steps
            .iter()
            .filter(|s| s.result == StepOutcome::StepInvalid)
            .map(|s| s.step)
            .collect()
    }

    fn count(&self, outcome: StepOutcome) -> usize {
        self.steps.iter().filter(|s| s.result == outcome).count()
    }
}

fn check_size(raw: &str) -> Result<()> {
    if raw.len() > MAX_REPORT_BYTES {
        bail!(
            "the report is {} bytes; the limit is {MAX_REPORT_BYTES}",
            raw.len()
        );
    }
    Ok(())
}

pub fn parse_review(raw: &str) -> Result<ReviewReport> {
    check_size(raw)?;
    let r: ReviewReport = serde_json::from_str(raw).map_err(|e| {
        anyhow::anyhow!(
            "not a review report ({e}); want {{\"result\":\"pass|fail\",\"findings\":[{{\"severity\":\
             \"blocker|should_fix|minor|follow_up\",\"area\":\"code|plan|brief\",\"location\":\"path:line\",\
             \"summary\":\"...\",\"detail\":\"...\"}}]}}"
        )
    })?;
    if r.findings.len() > MAX_FINDINGS {
        bail!("{} findings; the limit is {MAX_FINDINGS}", r.findings.len());
    }
    for (i, f) in r.findings.iter().enumerate() {
        if f.summary.trim().is_empty() {
            bail!("finding {} has an empty summary", i + 1);
        }
        if f.summary.chars().count() > MAX_SUMMARY_CHARS {
            bail!(
                "finding {} summary is over {MAX_SUMMARY_CHARS} characters",
                i + 1
            );
        }
    }
    match (r.result, r.blocking()) {
        (Verdict::Fail, 0) => bail!(
            "a fail needs at least one blocker or should_fix finding; minor and follow_up never \
             fail a review"
        ),
        (Verdict::Pass, n) if n > 0 => {
            bail!("a pass cannot carry a blocker or should_fix finding ({n} found)")
        }
        _ => {}
    }
    Ok(r)
}

/// Longest `evidence` a decision row may carry.
pub const MAX_DECISION_EVIDENCE_CHARS: usize = 500;

/// Checks a review's decision rows against the keys of its log: none without a log; with one,
/// a row per key, a matching blocker per `contradicted` row, no finding naming another key.
pub fn check_decision_rows(r: &ReviewReport, keys: Option<&[String]>) -> Result<()> {
    let keys = keys.unwrap_or_default();
    if keys.is_empty() {
        if !r.decisions.is_empty() {
            bail!(
                "this review was given no decision log, so `decisions` must be empty ({} row(s) \
                 sent)",
                r.decisions.len()
            );
        }
        if r.findings.iter().any(|f| f.decision.is_some()) {
            bail!("this review was given no decision log, so no finding may name a decision");
        }
        return Ok(());
    }
    let mut seen: Vec<&str> = Vec::new();
    for row in &r.decisions {
        if !keys.contains(&row.id) {
            bail!(
                "decision row {:?} is not a key in the decision log; the keys are: {}",
                row.id,
                keys.join(", ")
            );
        }
        if seen.contains(&row.id.as_str()) {
            bail!("decision {} has more than one row", row.id);
        }
        seen.push(&row.id);
        if row.evidence.trim().is_empty() || row.location.trim().is_empty() {
            bail!(
                "decision {} needs a non-empty evidence and location",
                row.id
            );
        }
        if row.evidence.chars().count() > MAX_DECISION_EVIDENCE_CHARS {
            bail!(
                "decision {} evidence is over {MAX_DECISION_EVIDENCE_CHARS} characters; quote the line, not the file",
                row.id
            );
        }
    }
    let missing: Vec<&str> = keys
        .iter()
        .map(String::as_str)
        .filter(|k| !seen.contains(k))
        .collect();
    if !missing.is_empty() {
        bail!(
            "`decisions` needs one row for every key in the decision log; missing: {}",
            missing.join(", ")
        );
    }
    for f in &r.findings {
        if let Some(k) = &f.decision
            && !keys.contains(k)
        {
            bail!("a finding names decision {k:?}, which is not a key in the decision log");
        }
    }
    for row in r
        .decisions
        .iter()
        .filter(|d| d.status == DecisionStatus::Contradicted)
    {
        let blocked = r.findings.iter().any(|f| {
            f.severity == Severity::Blocker && f.decision.as_deref() == Some(row.id.as_str())
        });
        if !blocked {
            bail!(
                "decision {} is contradicted, so a `blocker` finding with \"decision\":\"{}\" is required",
                row.id,
                row.id
            );
        }
    }
    Ok(())
}

pub fn parse_validation(raw: &str, step_count: usize) -> Result<ValidationReport> {
    check_size(raw)?;
    let r: ValidationReport = serde_json::from_str(raw).map_err(|e| {
        anyhow::anyhow!(
            "not a validation report ({e}); want {{\"steps\":[{{\"step\":1,\"result\":\"pass|fail|step_invalid\",\"evidence\":\"...\",\"observed\":\"... (step_invalid only, optional)\"}}]}}"
        )
    })?;
    let mut seen = vec![false; step_count];
    for s in &r.steps {
        if s.step == 0 || s.step > step_count {
            bail!(
                "step {} is not one of the plan's steps 1..={step_count}",
                s.step
            );
        }
        if std::mem::replace(&mut seen[s.step - 1], true) {
            bail!("step {} is reported twice", s.step);
        }
        if s.evidence.len() > MAX_EVIDENCE_BYTES {
            bail!(
                "step {} evidence is over {MAX_EVIDENCE_BYTES} bytes",
                s.step
            );
        }
        if s.result == StepOutcome::StepInvalid && s.evidence.trim().is_empty() {
            bail!(
                "step {} is step_invalid and needs evidence: quote the step and name the plan \
                 fact it contradicts, or why it cannot be run as written",
                s.step
            );
        }
        if let Some(o) = &s.observed {
            if s.result != StepOutcome::StepInvalid {
                bail!(
                    "step {} has `observed`, which only a step_invalid step may carry",
                    s.step
                );
            }
            if o.len() > MAX_EVIDENCE_BYTES {
                bail!(
                    "step {} observed is over {MAX_EVIDENCE_BYTES} bytes",
                    s.step
                );
            }
        }
    }
    let missing: Vec<String> = seen
        .iter()
        .enumerate()
        .filter(|(_, s)| !**s)
        .map(|(i, _)| (i + 1).to_string())
        .collect();
    if !missing.is_empty() {
        bail!("no result for step(s) {}", missing.join(", "));
    }
    let mut r = r;
    r.steps.sort_by_key(|s| s.step);
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(role: Role, outcome: &str, start: i64, end: i64) -> RoleAttempt {
        RoleAttempt {
            id: start,
            role,
            start_event: start,
            end_event: Some(end),
            facts: AttemptFacts {
                outcome: Some(outcome.into()),
                orca_state: Some(outcome.into()),
                liveness: Some("exited".into()),
                role,
                ..Default::default()
            },
            verdict: None,
            plan_only: false,
            plan_id: None,
        }
    }

    fn running(role: Role, start: i64) -> RoleAttempt {
        RoleAttempt {
            id: start,
            role,
            start_event: start,
            end_event: None,
            facts: AttemptFacts {
                orca_state: Some("ready".into()),
                liveness: Some("live".into()),
                role,
                ..Default::default()
            },
            verdict: None,
            plan_only: false,
            plan_id: None,
        }
    }

    fn with_verdict(mut a: RoleAttempt, pass: bool, plan_id: i64, ev: i64) -> RoleAttempt {
        a.verdict = Some(VerdictFacts {
            pass,
            plan_id,
            event_id: ev,
            ..Default::default()
        });
        a
    }

    fn plan(id: i64, ev: i64, decision: Option<(bool, i64)>) -> PlanFacts {
        PlanFacts {
            id,
            revision: id,
            event_id: ev,
            decision,
            amends: None,
        }
    }

    fn approved() -> PipelineFacts {
        PipelineFacts {
            plans: vec![plan(1, 2, Some((true, 3)))],
            attempts: vec![ended(Role::Builder, "succeeded", 1, 10)],
            ..Default::default()
        }
    }

    #[test]
    fn stage_before_and_during_planning() {
        assert_eq!(derive_stage(&PipelineFacts::default()), None);
        let mut p = PipelineFacts {
            attempts: vec![running(Role::Builder, 1)],
            ..Default::default()
        };
        assert_eq!(derive_stage(&p), Some(Stage::Planning));
        p.attempts = vec![ended(Role::Builder, "succeeded", 1, 2)];
        assert_eq!(derive_stage(&p), Some(Stage::StuckNoPlan));
        p.attempts = vec![ended(Role::Builder, "failed", 1, 2)];
        assert_eq!(
            derive_stage(&p),
            None,
            "a failed builder is the generic failed"
        );
    }

    #[test]
    fn stage_plan_decisions() {
        let mut p = PipelineFacts {
            plans: vec![plan(1, 2, None)],
            attempts: vec![running(Role::Builder, 1)],
            ..Default::default()
        };
        assert_eq!(derive_stage(&p), Some(Stage::PlanApproval));
        p.plans[0].decision = Some((false, 3));
        assert_eq!(derive_stage(&p), Some(Stage::PlanChanges));
        p.plans[0].decision = Some((true, 3));
        assert_eq!(derive_stage(&p), Some(Stage::Building));
        p.plans.push(plan(2, 4, None));
        assert_eq!(
            derive_stage(&p),
            Some(Stage::PlanApproval),
            "a new revision voids the approval"
        );
    }

    fn planner(mut a: RoleAttempt) -> RoleAttempt {
        a.plan_only = true;
        a
    }

    #[test]
    fn a_planner_never_counts_as_the_build() {
        let mut p = PipelineFacts {
            attempts: vec![planner(running(Role::Builder, 1))],
            ..Default::default()
        };
        assert_eq!(derive_stage(&p), Some(Stage::Planning));
        p.plans = vec![plan(1, 2, None)];
        assert_eq!(derive_stage(&p), Some(Stage::PlanApproval));
        p.plans[0].decision = Some((false, 3));
        assert_eq!(derive_stage(&p), Some(Stage::PlanChanges));
        p.plans[0].decision = Some((true, 3));
        assert_eq!(
            derive_stage(&p),
            Some(Stage::AwaitingBuild),
            "a planner still running after approval is not building"
        );
        p.attempts = vec![planner(ended(Role::Builder, "succeeded", 1, 4))];
        assert_eq!(
            derive_stage(&p),
            Some(Stage::AwaitingBuild),
            "a planner's worker_done after approval is not a finished build"
        );
        p.attempts.push(running(Role::Builder, 5));
        assert_eq!(derive_stage(&p), Some(Stage::Building));
        p.attempts = vec![
            planner(running(Role::Builder, 1)),
            ended(Role::Builder, "succeeded", 5, 8),
        ];
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
    }

    #[test]
    fn builder_that_ended_before_approval_awaits_the_build() {
        let p = PipelineFacts {
            plans: vec![plan(1, 2, Some((true, 5)))],
            attempts: vec![ended(Role::Builder, "succeeded", 1, 3)],
            ..Default::default()
        };
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingBuild));
        assert_eq!(derive_stage(&approved()), Some(Stage::AwaitingReview));
    }

    #[test]
    fn review_then_validation_then_ready() {
        let mut p = approved();
        p.attempts.push(running(Role::Reviewer, 11));
        assert_eq!(derive_stage(&p), Some(Stage::Reviewing));
        p.attempts.pop();
        p.attempts.push(ended(Role::Reviewer, "succeeded", 11, 13));
        assert_eq!(derive_stage(&p), Some(Stage::ReviewIncomplete));
        p.attempts.pop();
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", 11, 13),
            false,
            1,
            12,
        ));
        assert_eq!(derive_stage(&p), Some(Stage::ReviewFailed));
        p.attempts.pop();
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", 11, 13),
            true,
            1,
            12,
        ));
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingValidation));
        p.attempts.push(running(Role::Validator, 14));
        assert_eq!(derive_stage(&p), Some(Stage::Validating));
        p.attempts.pop();
        p.attempts.push(ended(Role::Validator, "failed", 14, 15));
        assert_eq!(derive_stage(&p), Some(Stage::ValidationIncomplete));
        p.attempts.pop();
        p.attempts.push(with_verdict(
            ended(Role::Validator, "succeeded", 14, 16),
            false,
            1,
            15,
        ));
        assert_eq!(derive_stage(&p), Some(Stage::ValidationFailed));
        p.attempts.pop();
        p.attempts.push(with_verdict(
            ended(Role::Validator, "succeeded", 14, 16),
            true,
            1,
            15,
        ));
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        p.head_moved.push(17);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
        p.head_moved.clear();
        p.attempts.push(running(Role::Builder, 18));
        assert_eq!(derive_stage(&p), Some(Stage::Building));
        p.attempts.pop();
        p.attempts.push(ended(Role::Builder, "succeeded", 18, 19));
        assert_eq!(
            derive_stage(&p),
            Some(Stage::AwaitingReview),
            "a fix after a failed gate is reviewed again"
        );
    }

    fn failed_review(p: &mut PipelineFacts, i: i64) {
        let s = 20 + i * 10;
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", s, s + 2),
            false,
            1,
            s + 1,
        ));
        p.attempts
            .push(ended(Role::Builder, "succeeded", s + 3, s + 4));
    }

    #[test]
    fn round_cap_follows_the_configured_limit() {
        let mut p = approved();
        assert_eq!(p.max_failed_rounds, 2, "the default");
        failed_review(&mut p, 0);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
        failed_review(&mut p, 1);
        assert_eq!(derive_stage(&p), Some(Stage::StuckRoundLimit));
        p.max_failed_rounds = 3;
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
        failed_review(&mut p, 2);
        assert_eq!(derive_stage(&p), Some(Stage::StuckRoundLimit));
        p.last_override = Some(1000);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
    }

    #[test]
    fn round_limit_and_override() {
        let mut p = approved();
        let cap = p.max_failed_rounds;
        for i in 0..cap as i64 {
            let s = 20 + i * 10;
            p.attempts.push(with_verdict(
                ended(Role::Reviewer, "succeeded", s, s + 2),
                false,
                1,
                s + 1,
            ));
            p.attempts
                .push(ended(Role::Builder, "succeeded", s + 3, s + 4));
        }
        assert_eq!(p.failed_rounds(), cap);
        assert_eq!(derive_stage(&p), Some(Stage::StuckRoundLimit));
        p.last_override = Some(100);
        assert_eq!(p.failed_rounds(), 0);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
    }

    #[test]
    fn failed_rounds_count_only_the_approved_plan() {
        let mut p = approved();
        for i in 0..p.max_failed_rounds as i64 {
            p.attempts.push(with_verdict(
                ended(Role::Reviewer, "succeeded", 20 + i, 21 + i),
                false,
                1,
                21 + i,
            ));
        }
        p.plans.push(plan(2, 50, Some((true, 51))));
        assert_eq!(p.failed_rounds(), 0);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingBuild));
    }

    #[test]
    fn no_verdict_limit() {
        let mut p = approved();
        for i in 0..MAX_NO_VERDICT as i64 {
            p.attempts
                .push(ended(Role::Reviewer, "failed", 20 + 2 * i, 21 + 2 * i));
        }
        assert_eq!(derive_stage(&p), Some(Stage::StuckNoVerdict));
        p.last_override = Some(23);
        assert_eq!(derive_stage(&p), Some(Stage::ReviewIncomplete));
    }

    const PLAN: &str = "# Plan\n\nIntro.\n\n## Design\n\n1. not a step\n\n## VALIDATION — commands\n\nRun from the root.\n\n1. `cargo test` passes.\n2. Clippy:\n   ```sh\n   cargo clippy -- -D warnings\n   1. not an item\n   ```\n   a. sub-point\n   - nested bullet\n3. Last step\n\n### Notes inside\n\n- still a step\n\n## After\n\n- not a step\n";

    #[test]
    fn validation_section_is_parsed() {
        let steps = validation_steps(PLAN).unwrap();
        assert_eq!(steps.len(), 4, "{steps:#?}");
        assert_eq!(steps[0], "`cargo test` passes.");
        assert!(steps[1].contains("cargo clippy") && steps[1].contains("1. not an item"));
        assert!(steps[1].contains("- nested bullet"));
        assert!(steps[2].starts_with("Last step"));
        assert!(
            steps[2].contains("### Notes inside"),
            "a deeper heading stays inside"
        );
        assert_eq!(steps[3], "still a step");
    }

    #[test]
    fn validation_heading_variants() {
        let s = validation_steps("### validation\n- a\n* b\n+ c\n1) d\n").unwrap();
        assert_eq!(s, ["a", "b", "c", "d"]);
        assert!(validation_steps("## Validations\n- a\n").is_err());
        assert!(validation_steps("## Plan\n- a\n").is_err());
        assert!(
            validation_steps("```\n## VALIDATION\n- a\n```\n")
                .unwrap_err()
                .to_string()
                .contains("no VALIDATION")
        );
        assert!(
            validation_steps("## VALIDATION\nnothing listed\n## Next\n- a\n")
                .unwrap_err()
                .to_string()
                .contains("no steps")
        );
        let many: String = (1..=MAX_STEPS + 1).map(|i| format!("{i}. s\n")).collect();
        assert!(validation_steps(&format!("## VALIDATION\n{many}")).is_err());
        let ok: String = (1..=MAX_STEPS).map(|i| format!("{i}. s\n")).collect();
        assert_eq!(
            validation_steps(&format!("## VALIDATION\n{ok}"))
                .unwrap()
                .len(),
            MAX_STEPS
        );
    }

    fn report(result: &str, severities: &[&str]) -> String {
        let findings: Vec<String> = severities
            .iter()
            .map(|s| {
                format!(
                    r#"{{"severity":"{s}","area":"code","location":"a.rs:1","summary":"x","detail":"d"}}"#
                )
            })
            .collect();
        format!(
            r#"{{"result":"{result}","findings":[{}]}}"#,
            findings.join(",")
        )
    }

    #[test]
    fn review_reports() {
        let r = parse_review(r#"{"result":"pass","findings":[]}"#).unwrap();
        assert!(r.pass());
        for sev in ["blocker", "should_fix", "minor", "follow_up"] {
            let result = if matches!(sev, "blocker" | "should_fix") {
                "fail"
            } else {
                "pass"
            };
            let r = parse_review(&report(result, &[sev])).unwrap();
            assert_eq!(r.findings.len(), 1, "{sev}");
            assert_eq!(r.pass(), result == "pass", "{sev}");
        }
        let r = parse_review(&report("fail", &["should_fix"])).unwrap();
        assert!(!r.pass());
        assert_eq!(r.blocking(), 1);
        let r = parse_review(&report("pass", &["minor", "follow_up"])).unwrap();
        assert!(r.pass());
        assert_eq!(
            r.counts_line(),
            "0 blocker, 0 should_fix, 1 minor, 1 follow_up"
        );
        let r = parse_review(&report(
            "fail",
            &["blocker", "should_fix", "minor", "minor"],
        ))
        .unwrap();
        assert_eq!(
            r.counts_line(),
            "1 blocker, 1 should_fix, 2 minor, 0 follow_up"
        );
        for bad in [
            report("fail", &["blocking"]),
            report("pass", &["major"]),
            r#"{"findings":[]}"#.to_owned(),
            r#"{"result":"maybe","findings":[]}"#.to_owned(),
            r#"{"result":"pass","findings":[{"severity":"minor","area":"code","location":"-","summary":" "}]}"#.to_owned(),
            r#"{"result":"pass","findings":[],"verdict":"pass"}"#.to_owned(),
            r#"{"verdict":"pass"}"#.to_owned(),
            "pass".to_owned(),
        ] {
            assert!(parse_review(&bad).is_err(), "{bad}");
        }
        let long = format!(
            r#"{{"result":"pass","findings":[{{"severity":"minor","area":"code","location":"-","summary":"{}"}}]}}"#,
            "x".repeat(MAX_SUMMARY_CHARS + 1)
        );
        assert!(parse_review(&long).is_err());
        assert!(parse_review(&" ".repeat(MAX_REPORT_BYTES + 1)).is_err());
    }

    #[test]
    fn parse_review_rejects_a_result_that_disagrees_with_the_findings() {
        for (raw, why) in [
            (
                report("fail", &[]),
                "a fail needs at least one blocker or should_fix",
            ),
            (
                report("fail", &["minor", "follow_up"]),
                "minor and follow_up never fail",
            ),
            (
                report("pass", &["blocker"]),
                "a pass cannot carry a blocker or should_fix",
            ),
            (
                report("pass", &["minor", "should_fix"]),
                "a pass cannot carry a blocker or should_fix",
            ),
        ] {
            let e = parse_review(&raw).unwrap_err().to_string();
            assert!(e.contains(why), "{raw}: {e}");
        }
        let e = parse_review("{}").unwrap_err().to_string();
        assert!(
            e.contains("blocker|should_fix|minor|follow_up") && e.contains("result"),
            "{e}"
        );
    }

    #[test]
    fn stored_verdicts_from_before_the_severity_bar_still_read() {
        let legacy = r#"{"findings":[
            {"severity":"minor","area":"code","location":"a.rs:1","summary":"nit"},
            {"severity":"blocking","area":"plan","location":"-","summary":"missed"}]}"#;
        let r = ReviewReport::from_stored(legacy).unwrap();
        assert_eq!(r.count(Severity::Blocker), 1);
        assert_eq!(r.count(Severity::Minor), 1);
        assert!(!r.pass(), "a blocking finding fails a legacy verdict");
        assert!(parse_review(legacy).is_err(), "submissions are strict");
        let clean =
            r#"{"findings":[{"severity":"minor","area":"code","location":"-","summary":"n"}]}"#;
        assert!(ReviewReport::from_stored(clean).unwrap().pass());
        let new = report("fail", &["should_fix"]);
        assert!(!ReviewReport::from_stored(&new).unwrap().pass());
        assert!(ReviewReport::from_stored("not json").is_err());
    }

    #[test]
    fn scope_section_is_required() {
        assert!(scope_section("# P\n\n## Scope\n\nIn: x.\n\n## VALIDATION\n1. a\n").is_ok());
        assert!(scope_section("### Scope\n- in: x\n").is_ok());
        assert!(scope_section("## scope\nx\n").is_ok());
        let e = scope_section("# P\n\n## VALIDATION\n1. a\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("no Scope section"), "{e}");
        let e = scope_section("## Scope\n\n   \n## VALIDATION\n1. a\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("Scope section is empty"), "{e}");
        assert!(scope_section("## Scope\n").is_err());
        assert!(
            scope_section("```\n## Scope\nin\n```\n## VALIDATION\n1. a\n").is_err(),
            "a heading inside a fence does not count"
        );
        assert!(scope_section("## Scopes\nx\n").is_err());
        assert!(
            scope_section("## Scope\n```\n# not a heading\n```\n").is_ok(),
            "a fence is content, and its lines are not headings"
        );
        assert!(
            scope_section("## Scope\n### Sub\ntext\n").is_ok(),
            "a deeper heading stays inside"
        );
    }

    #[test]
    fn validation_reports_cover_every_step_once() {
        let ok = parse_validation(
            r#"{"steps":[{"step":2,"result":"pass","evidence":"ok"},{"step":1,"result":"fail","evidence":"boom"}]}"#,
            2,
        )
        .unwrap();
        assert!(!ok.pass());
        assert_eq!(ok.failed(), 1);
        assert_eq!(ok.steps[0].step, 1, "sorted by step");
        for (bad, why) in [
            (
                r#"{"steps":[{"step":1,"result":"pass","evidence":""}]}"#,
                "no result for step(s) 2",
            ),
            (
                r#"{"steps":[{"step":1,"result":"pass","evidence":""},{"step":1,"result":"pass","evidence":""},{"step":2,"result":"pass","evidence":""}]}"#,
                "twice",
            ),
            (
                r#"{"steps":[{"step":3,"result":"pass","evidence":""}]}"#,
                "not one of",
            ),
            (
                r#"{"steps":[{"step":0,"result":"pass","evidence":""}]}"#,
                "not one of",
            ),
            (
                r#"{"steps":[{"step":1,"result":"skipped","evidence":""}]}"#,
                "not a validation report",
            ),
        ] {
            let e = parse_validation(bad, 2).unwrap_err().to_string();
            assert!(e.contains(why), "{bad}: {e}");
        }
        let big = format!(
            r#"{{"steps":[{{"step":1,"result":"pass","evidence":"{}"}}]}}"#,
            "x".repeat(MAX_EVIDENCE_BYTES + 1)
        );
        assert!(parse_validation(&big, 1).is_err());
    }

    #[test]
    fn step_invalid_reports_parse_and_reject_misuse() {
        let one = |step: &str| format!(r#"{{"steps":[{step}]}}"#);
        let ok = parse_validation(
            &one(r#"{"step":1,"result":"step_invalid","evidence":"expects #21-#29","observed":"only #27-#29"}"#),
            1,
        )
        .unwrap();
        assert!(!ok.pass() && ok.failed() == 0 && ok.invalid() == 1);
        assert_eq!(ok.invalid_steps(), [1]);
        assert_eq!(ok.steps[0].observed.as_deref(), Some("only #27-#29"));
        let no_observed = parse_validation(
            &one(r#"{"step":1,"result":"step_invalid","evidence":"cannot run"}"#),
            1,
        )
        .unwrap();
        assert!(no_observed.steps[0].observed.is_none());
        assert!(
            !serde_json::to_string(&no_observed)
                .unwrap()
                .contains("observed"),
            "an absent observed is not stored"
        );
        for (bad, why) in [
            (
                one(r#"{"step":1,"result":"pass","evidence":"ok","observed":"x"}"#),
                "only a step_invalid step",
            ),
            (
                one(r#"{"step":1,"result":"fail","evidence":"no","observed":"x"}"#),
                "only a step_invalid step",
            ),
            (
                one(r#"{"step":1,"result":"step_invalid","evidence":"  "}"#),
                "needs evidence",
            ),
            (
                one(&format!(
                    r#"{{"step":1,"result":"step_invalid","evidence":"e","observed":"{}"}}"#,
                    "x".repeat(MAX_EVIDENCE_BYTES + 1)
                )),
                "observed is over",
            ),
        ] {
            let e = parse_validation(&bad, 1).unwrap_err().to_string();
            assert!(e.contains(why), "{bad}: {e}");
        }
        let mixed = parse_validation(
            r#"{"steps":[{"step":1,"result":"pass","evidence":""},{"step":2,"result":"fail","evidence":"x"},{"step":3,"result":"step_invalid","evidence":"y"}]}"#,
            3,
        )
        .unwrap();
        assert!(!mixed.pass());
        assert_eq!((mixed.failed(), mixed.invalid()), (1, 1));
        assert!(
            parse_validation("{}", 1)
                .unwrap_err()
                .to_string()
                .contains("pass|fail|step_invalid")
        );
    }

    fn validated(
        pass: bool,
        failed: usize,
        invalid: usize,
        decision: Option<StepInvalidDecision>,
        start: i64,
    ) -> RoleAttempt {
        let mut a = with_verdict(
            ended(Role::Validator, "succeeded", start, start + 2),
            pass,
            1,
            start + 1,
        );
        let v = a.verdict.as_mut().unwrap();
        v.failed_steps = Some(failed);
        v.invalid_steps = invalid;
        v.decision = decision;
        a
    }

    fn at_validation(last: RoleAttempt) -> PipelineFacts {
        let mut p = approved();
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", 11, 13),
            true,
            1,
            12,
        ));
        p.attempts.push(last);
        p
    }

    #[test]
    fn step_invalid_stage_and_round_counting() {
        use StepInvalidDecision::{Accepted, Revise};
        // Unresolved: the user answers first, even when the verdict would hit the cap.
        let mut p = at_validation(validated(false, 1, 2, None, 14));
        assert_eq!(derive_stage(&p), Some(Stage::StepInvalid));
        assert_eq!(p.failed_rounds(), 0, "not counted until the user answers");
        p.max_failed_rounds = 1;
        assert_eq!(derive_stage(&p), Some(Stage::StepInvalid));
        let only_invalid = at_validation(validated(false, 0, 2, None, 14));
        assert_eq!(derive_stage(&only_invalid), Some(Stage::StepInvalid));
        assert_eq!(only_invalid.failed_rounds(), 0, "invalid-only never counts");

        // Accepted with a real failure: the builder gets it, and the cap applies as usual.
        let mut p = at_validation(validated(false, 1, 2, Some(Accepted), 14));
        assert_eq!(derive_stage(&p), Some(Stage::ValidationFailed));
        assert_eq!(p.failed_rounds(), 1, "the real failure counts once");
        p.max_failed_rounds = 1;
        assert_eq!(derive_stage(&p), Some(Stage::StuckRoundLimit));

        // Accepted with none: ready, or back to review once HEAD moved.
        let mut p = at_validation(validated(false, 0, 2, Some(Accepted), 14));
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        assert_eq!(p.failed_rounds(), 0);
        p.head_moved.push(20);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));

        // A revision request reopens the plan, and counts nothing against the builder.
        let mut p = at_validation(validated(false, 1, 1, Some(Revise), 14));
        assert_eq!(derive_stage(&p), Some(Stage::PlanChanges));
        // The re-planning builder of combined mode does not retire the request.
        p.attempts.push(running(Role::Builder, 30));
        assert_eq!(derive_stage(&p), Some(Stage::PlanChanges));
        p.attempts.pop();
        p.attempts.push(ended(Role::Builder, "succeeded", 30, 31));
        assert_eq!(derive_stage(&p), Some(Stage::PlanChanges));
        // The new revision voids the old verdict.
        let mut p = at_validation(validated(false, 1, 1, Some(Revise), 14));
        p.plans.push(plan(2, 30, None));
        assert_eq!(derive_stage(&p), Some(Stage::PlanApproval));
        p.plans[1].decision = Some((true, 31));
        assert_eq!(p.failed_rounds(), 0);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingBuild));

        // Rows from before step_invalid count as they always did.
        let mut legacy = with_verdict(ended(Role::Validator, "succeeded", 14, 16), false, 1, 15);
        assert_eq!(legacy.verdict.as_ref().unwrap().failed_steps, None);
        let p = at_validation(legacy.clone());
        assert_eq!(p.failed_rounds(), 1);
        assert_eq!(derive_stage(&p), Some(Stage::ValidationFailed));
        // Invalid steps with no failed count recorded never count.
        legacy.verdict.as_mut().unwrap().invalid_steps = 1;
        assert_eq!(at_validation(legacy).failed_rounds(), 0);

        // A running worker after the verdict, or a later builder, is no longer waiting on it.
        let mut p = at_validation(validated(false, 1, 1, None, 14));
        p.attempts.push(running(Role::Builder, 30));
        assert_eq!(derive_stage(&p), Some(Stage::Building));
    }

    #[test]
    fn a_reviewers_verdict_never_reads_as_step_invalid() {
        let mut p = approved();
        let mut r = with_verdict(ended(Role::Reviewer, "succeeded", 11, 13), false, 1, 12);
        r.verdict.as_mut().unwrap().invalid_steps = 0;
        p.attempts.push(r);
        assert_eq!(derive_stage(&p), Some(Stage::ReviewFailed));
        assert_eq!(p.failed_rounds(), 1);
    }

    #[test]
    fn validation_section_split_is_byte_exact() {
        let eof_plan = "# P\n\n## Scope\n\nx\n\n## VALIDATION\n\n1. a\n2. b\n";
        let cases = [
            (PLAN.to_owned(), "## After\n\n- not a step\n"),
            (
                PLAN.replace('\n', "\r\n"),
                "## After\r\n\r\n- not a step\r\n",
            ),
            (eof_plan.to_owned(), ""),
            (eof_plan.trim_end().to_owned(), ""),
            (
                "```\n## VALIDATION\n1. fake\n```\n## VALIDATION\n1. real\n## Next\nx".to_owned(),
                "## Next\nx",
            ),
        ];
        for (body, suffix) in cases {
            let span = validation_span(&body).unwrap();
            let heading_end = &body[..span.section_start];
            assert_eq!(
                format!("{heading_end}{}{}", span.section(&body), span.suffix(&body)),
                body
            );
            assert_eq!(span.suffix(&body), suffix, "{body:?}");
            assert!(
                bare(heading_end.lines().last().unwrap())
                    .to_ascii_uppercase()
                    .contains("VALIDATION"),
                "the prefix ends with the heading line: {heading_end:?}"
            );
            assert_eq!(
                splice_validation(&body, span.section(&body)).unwrap(),
                body,
                "splicing the section back is the identity"
            );
        }
        let fenced =
            validation_span("```\n## VALIDATION\n1. fake\n```\n## VALIDATION\n1. real\n").unwrap();
        assert!(fenced.section_start > 20, "the fenced heading is skipped");
        let crlf = PLAN.replace('\n', "\r\n");
        let steps = validation_steps(&crlf).unwrap();
        assert_eq!(steps, validation_steps(PLAN).unwrap());
    }

    #[test]
    fn validation_only_change_rejects_edits_outside_the_section() {
        let ok = splice_validation(
            PLAN,
            "1. new step\n2. other\n\n### Notes\n\n- deeper heading\n",
        )
        .unwrap();
        validation_only_change(PLAN, &ok).unwrap();
        let steps = validation_steps(&ok).unwrap();
        assert_eq!(steps[0], "new step");
        assert!(ok.ends_with("## After\n\n- not a step\n"));
        assert!(ok.starts_with(&PLAN[..PLAN.find("## VALIDATION").unwrap()]));

        // The section may lack a final newline: sr adds one before the suffix.
        let no_nl = splice_validation(PLAN, "1. only").unwrap();
        assert!(no_nl.contains("1. only\n## After"), "{no_nl:?}");
        let crlf = PLAN.replace('\n', "\r\n");
        let no_nl = splice_validation(&crlf, "1. only").unwrap();
        assert!(no_nl.contains("1. only\r\n## After"), "{no_nl:?}");

        for (bad, why) in [
            ("1. a\n\n## Design\n\nsneaky\n", "outside its section"),
            ("1. a\n# Top\n", "outside its section"),
            ("1. a\n```sh\ncargo test\n", "never closed"),
            ("1. a\n~~~\n", "never closed"),
        ] {
            let e = splice_validation(PLAN, bad).unwrap_err().to_string();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
        // A heading inside a closed fence is content.
        splice_validation(PLAN, "1. a\n```\n## Design\n```\n").unwrap();
        // With nothing after the section, an unclosed fence is still refused.
        let eof = "## Scope\n\nx\n\n## VALIDATION\n\n1. a\n";
        assert!(splice_validation(eof, "1. a\n```\n").is_err());

        // The check itself: edits outside the section fail, edits inside pass.
        let edited = PLAN.replace("Intro.", "Changed intro.");
        assert!(validation_only_change(PLAN, &edited).is_err());
        let edited = PLAN.replace("- not a step\n", "- a different tail\n");
        assert!(validation_only_change(PLAN, &edited).is_err());
        let edited = PLAN.replace("## VALIDATION —", "## VALIDATION -");
        assert!(
            validation_only_change(PLAN, &edited).is_err(),
            "the heading line is outside the section"
        );
        let edited = PLAN.replace("`cargo test` passes.", "`cargo test` runs.");
        validation_only_change(PLAN, &edited).unwrap();
    }

    fn on_plan(mut a: RoleAttempt, plan_id: i64) -> RoleAttempt {
        a.plan_id = Some(plan_id);
        a
    }

    /// r1 approved at event 3 and built; r2 amends r1 (event 40, approved at 41).
    fn amended(approve: bool) -> PipelineFacts {
        let mut p = approved();
        p.attempts[0].plan_id = Some(1);
        p.plans.push(PlanFacts {
            id: 2,
            revision: 2,
            event_id: 40,
            decision: approve.then_some((true, 41)),
            amends: Some(1),
        });
        p
    }

    #[test]
    fn an_amendment_keeps_the_build_and_review_but_not_the_gate() {
        // A pending amendment is a plan awaiting approval, as any revision.
        let mut p = amended(false);
        p.attempts.push(on_plan(
            with_verdict(ended(Role::Reviewer, "succeeded", 11, 13), true, 1, 12),
            1,
        ));
        assert_eq!(derive_stage(&p), Some(Stage::PlanApproval));
        // Approved: the build and the passed review carry over.
        p.plans[1].decision = Some((true, 41));
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingValidation));
        p.head_moved.push(45);
        assert_eq!(
            derive_stage(&p),
            Some(Stage::AwaitingReview),
            "HEAD moved after the review: it is reviewed again"
        );
        p.head_moved.clear();

        // A planner's own new revision starts a new chain and rebuilds.
        let mut fresh = p.clone();
        fresh.plans.push(plan(3, 50, Some((true, 51))));
        assert_eq!(derive_stage(&fresh), Some(Stage::AwaitingBuild));

        // A gate that ran on r1 is dropped, whatever it said.
        let gates: [(bool, usize, usize, Option<StepInvalidDecision>); 3] = [
            (false, 1, 0, None),
            (false, 0, 1, None),
            (false, 1, 1, Some(StepInvalidDecision::Accepted)),
        ];
        for (pass, failed, invalid, decision) in gates {
            let mut q = p.clone();
            let mut gate = on_plan(validated(pass, failed, invalid, decision, 14), 1);
            gate.verdict.as_mut().unwrap().plan_id = 1;
            q.attempts.push(gate);
            assert_eq!(
                derive_stage(&q),
                Some(Stage::AwaitingValidation),
                "{failed} failed, {invalid} invalid"
            );
            assert_eq!(
                q.failed_rounds(),
                0,
                "a round on an amended-away step is free"
            );
            // Before the amendment is approved the same gate stands as it did.
            q.plans[1].decision = None;
            q.plans.truncate(1);
            assert_ne!(derive_stage(&q), Some(Stage::AwaitingValidation));
        }
        // An unanswered step_invalid on r1 no longer asks the user.
        let mut q = p.clone();
        q.attempts
            .push(on_plan(validated(false, 0, 1, None, 14), 1));
        assert_eq!(derive_stage(&q), Some(Stage::AwaitingValidation));
        // Validator attempts without a verdict on r1 are dropped too.
        let mut q = p.clone();
        q.attempts
            .push(on_plan(ended(Role::Validator, "failed", 14, 15), 1));
        assert_eq!(derive_stage(&q), Some(Stage::AwaitingValidation));
        assert_eq!(q.trailing_no_verdict(), 0);

        // A gate on r2 is the one in force.
        let mut q = p.clone();
        q.attempts
            .push(on_plan(validated(false, 1, 0, None, 60), 2));
        q.attempts
            .last_mut()
            .unwrap()
            .verdict
            .as_mut()
            .unwrap()
            .plan_id = 2;
        assert_eq!(derive_stage(&q), Some(Stage::ValidationFailed));
        assert_eq!(q.failed_rounds(), 1);
        q.attempts
            .last_mut()
            .unwrap()
            .verdict
            .as_mut()
            .unwrap()
            .pass = true;
        assert_eq!(derive_stage(&q), Some(Stage::Ready));
        // A running validator on r1 is still validating until it ends.
        let mut q = p.clone();
        q.attempts.push(on_plan(running(Role::Validator, 14), 1));
        assert_eq!(derive_stage(&q), Some(Stage::Validating));
    }

    #[test]
    fn an_amendment_cannot_reset_the_review_failed_round_cap() {
        let mut p = amended(true);
        for i in 0..p.max_failed_rounds as i64 {
            let s = 20 + i * 10;
            p.attempts.push(on_plan(
                with_verdict(
                    ended(Role::Reviewer, "succeeded", s, s + 2),
                    false,
                    1,
                    s + 1,
                ),
                1,
            ));
            p.attempts
                .push(ended(Role::Builder, "succeeded", s + 3, s + 4));
        }
        assert_eq!(p.failed_rounds(), p.max_failed_rounds);
        assert_eq!(derive_stage(&p), Some(Stage::StuckRoundLimit));
        assert_eq!(
            p.verdicts_in_force(Role::Reviewer).len(),
            p.max_failed_rounds
        );
        // A chain of three counts the same way.
        p.plans.push(PlanFacts {
            id: 3,
            revision: 3,
            event_id: 90,
            decision: Some((true, 91)),
            amends: Some(2),
        });
        assert_eq!(p.chain_ids(p.plans.last().unwrap()), [3, 2, 1]);
        assert_eq!(p.failed_rounds(), p.max_failed_rounds);
        // A builder that ended before the first approval is not the amended build.
        let mut late = amended(true);
        late.plans[0].decision = Some((true, 50));
        late.plans[1].event_id = 60;
        late.plans[1].decision = Some((true, 61));
        assert_eq!(derive_stage(&late), Some(Stage::AwaitingBuild));
    }

    #[test]
    fn validation_diff_lists_added_removed_and_renumbered_steps() {
        let old: Vec<String> = ["a", "b", "c", "d"].map(String::from).into();
        let new: Vec<String> = ["a", "new", "c", "extra", "d"].map(String::from).into();
        let d = validation_diff(&old, &new, "", "");
        assert_eq!(d.removed, [(2, "b".to_owned())]);
        assert_eq!(d.added, [(2, "new".to_owned()), (4, "extra".to_owned())]);
        assert_eq!(d.renumbered, [(4, 5)]);
        assert!(d.intro.is_none() && !d.is_empty());
        assert!(validation_diff(&old, &old, "x", "x").is_empty());
        let d = validation_diff(&old, &old, "Run from the root.", "Run from /srv.");
        assert_eq!(
            d.intro,
            Some(("Run from the root.".to_owned(), "Run from /srv.".to_owned()))
        );
        assert!(d.removed.is_empty() && d.added.is_empty());
        let d = validation_diff(&old, &[], "", "");
        assert_eq!(d.removed.len(), 4);
        let d = validation_diff(&[], &old, "", "");
        assert_eq!(d.added.len(), 4);
        // Swapped steps: one is kept, the other moves.
        let swapped: Vec<String> = ["b", "a"].map(String::from).into();
        let d = validation_diff(&["a".to_owned(), "b".to_owned()], &swapped, "", "");
        assert_eq!(d.removed.len() + d.added.len(), 2, "{d:?}");
        let intro = validation_intro(PLAN).unwrap();
        assert_eq!(intro, "Run from the root.");
    }

    fn rows_report(rows: &str, findings: &str, result: &str) -> ReviewReport {
        parse_review(&format!(
            r#"{{"result":"{result}","findings":[{findings}],"decisions":[{rows}]}}"#
        ))
        .unwrap()
    }

    fn row(id: &str, status: &str) -> String {
        format!(r#"{{"id":"{id}","status":"{status}","evidence":"plan line","location":"plan"}}"#)
    }

    fn blocker_for(id: &str) -> String {
        format!(
            r#"{{"severity":"blocker","area":"plan","location":"plan","summary":"contradicts","decision":"{id}"}}"#
        )
    }

    fn keys(k: &[&str]) -> Vec<String> {
        k.iter().map(|k| (*k).to_owned()).collect()
    }

    #[test]
    fn review_decision_rows_need_one_row_per_key() {
        let k = keys(&["u-1", "u-2"]);
        let both = [row("u-1", "kept"), row("u-2", "not_addressed")].join(",");
        let r = rows_report(&both, "", "pass");
        check_decision_rows(&r, Some(&k)).unwrap();
        assert_eq!(
            r.decisions_line(),
            "1 kept, 0 contradicted, 1 not_addressed"
        );
        let e = |r: &ReviewReport| check_decision_rows(r, Some(&k)).unwrap_err().to_string();
        assert!(e(&rows_report(&row("u-1", "kept"), "", "pass")).contains("missing: u-2"));
        assert!(e(&rows_report("", "", "pass")).contains("missing: u-1, u-2"));
        let dup = [both.clone(), row("u-1", "kept")].join(",");
        assert!(e(&rows_report(&dup, "", "pass")).contains("more than one row"));
        let unknown = [both.clone(), row("u-9", "kept")].join(",");
        assert!(e(&rows_report(&unknown, "", "pass")).contains("not a key"));
        let blank = format!(
            r#"{{"id":"u-1","status":"kept","evidence":"  ","location":"plan"}},{}"#,
            row("u-2", "kept")
        );
        assert!(e(&rows_report(&blank, "", "pass")).contains("non-empty evidence"));
        let long = format!(
            r#"{{"id":"u-1","status":"kept","evidence":"{}","location":"plan"}},{}"#,
            "e".repeat(501),
            row("u-2", "kept")
        );
        assert!(e(&rows_report(&long, "", "pass")).contains("over 500"));
        assert!(parse_review(r#"{"result":"pass","findings":[],"decisions":[{"id":"u-1","status":"maybe","evidence":"e","location":"l"}]}"#).is_err());
    }

    #[test]
    fn review_decision_rows_contradicted_needs_a_matching_blocker() {
        let k = keys(&["u-1", "u-2"]);
        let rows = [row("u-1", "contradicted"), row("u-2", "kept")].join(",");
        let ok = rows_report(&rows, &blocker_for("u-1"), "fail");
        check_decision_rows(&ok, Some(&k)).unwrap();
        assert!(ok.decisions_line().contains("1 contradicted"));
        let e = |r: &ReviewReport| check_decision_rows(r, Some(&k)).unwrap_err().to_string();
        let none = rows_report(&rows, "", "pass");
        assert!(e(&none).contains("`blocker` finding"));
        let wrong = rows_report(&rows, &blocker_for("u-2"), "fail");
        assert!(e(&wrong).contains("decision u-1 is contradicted"));
        let soft = r#"{"severity":"should_fix","area":"plan","location":"plan","summary":"s","decision":"u-1"}"#;
        assert!(e(&rows_report(&rows, soft, "fail")).contains("`blocker` finding"));
        let stray = rows_report(
            &[row("u-1", "kept"), row("u-2", "kept")].join(","),
            &blocker_for("u-7"),
            "fail",
        );
        assert!(e(&stray).contains("not a key"));
    }

    #[test]
    fn review_decision_rows_legacy_bodies_parse_and_no_log_means_no_rows() {
        let legacy = r#"{"result":"fail","findings":[{"severity":"blocking","area":"code","location":"a:1","summary":"s"}]}"#;
        let r = ReviewReport::from_stored(legacy).unwrap();
        assert!(r.decisions.is_empty() && r.findings[0].decision.is_none());
        assert!(!serde_json::to_string(&r).unwrap().contains("decision"));
        check_decision_rows(&r, None).unwrap();
        check_decision_rows(&r, Some(&[])).unwrap();
        let rows = rows_report(&row("u-1", "kept"), "", "pass");
        for none in [None, Some(&[][..])] {
            assert!(
                check_decision_rows(&rows, none)
                    .unwrap_err()
                    .to_string()
                    .contains("no decision log")
            );
        }
        let named = rows_report("", &blocker_for("u-1"), "fail");
        assert!(check_decision_rows(&named, None).is_err());
        let stored = serde_json::to_string(&rows).unwrap();
        assert_eq!(
            ReviewReport::from_stored(&stored).unwrap().decisions.len(),
            1
        );
    }
}
