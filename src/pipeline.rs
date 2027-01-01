//! Plan → build → review → validation-gate pipeline for build and debug tasks (D-14).
//! The stage is derived from rows, never stored, like the status (status.rs).

use std::collections::HashMap;
use std::fmt;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::db;
use crate::status::AttemptFacts;

/// Consecutive reviewer or validator attempts that end without a verdict before the same.
pub const MAX_NO_VERDICT: usize = 3;
/// Failed plan reviews, and separately failed code reviews and gates, a task may have over its
/// life before only the user can allow more (D-36).
pub const HARD_ROUND_CAP: usize = 4;

/// The most failed plan reviews a converging task continues through on its own (D-56).
pub const PLAN_REVIEW_LIMIT: usize = 2 * HARD_ROUND_CAP;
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

/// Whether the task has a derived stage: the pipeline tasks, and a stack task, whose stages
/// come from its gate rather than from a builder.
pub fn has_stage(kind: &str, legacy: bool) -> bool {
    uses_pipeline(kind, legacy) || matches!(kind, "stack" | "check")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Builder,
    Reviewer,
    Validator,
    /// Rules on the failed steps of a validation verdict (D-26).
    Adjudicator,
    /// Reviews a plan revision before the user sees it (D-33).
    PlanReviewer,
    /// Picks retry, replan or ask the user at the failed-round limit (D-36).
    RoundDecider,
    /// Judges a task's, or a whole design's, result against the design (D-37).
    DesignChecker,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Builder => "builder",
            Role::Reviewer => "reviewer",
            Role::Validator => "validator",
            Role::Adjudicator => "adjudicator",
            Role::PlanReviewer => "plan_reviewer",
            Role::RoundDecider => "round_decider",
            Role::DesignChecker => "design_checker",
        }
    }

    /// `None` (rows from before the pipeline) is a builder.
    pub fn parse(s: Option<&str>) -> Role {
        match s {
            Some("reviewer") => Role::Reviewer,
            Some("validator") => Role::Validator,
            Some("adjudicator") => Role::Adjudicator,
            Some("plan_reviewer") => Role::PlanReviewer,
            Some("round_decider") => Role::RoundDecider,
            Some("design_checker") => Role::DesignChecker,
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
    /// A validator reported a wrong plan step, or an adjudication left a step `unsure` or too
    /// little real signal; the user decides before anything else runs.
    StepInvalid,
    /// A failed gate verdict waits for its adjudication (D-26).
    AwaitingAdjudication,
    Adjudicating,
    AdjudicationIncomplete,
    /// Passed the gate and waits for its check against the design (D-37).
    AwaitingDesignCheck,
    DesignChecking,
    /// The check found a "done" item not met: the builder fixes it as a failed round.
    DesignCheckFailed,
    /// The last design checker ended without a report.
    DesignCheckIncomplete,
    /// The gate did not settle ready and the design check beside it found an item not met: the
    /// builder gets both as one failed round.
    GateAndCheckFailed,
    Ready,
    /// Everything passed, but a review rated a decision `superseded` and the Director has not
    /// dropped or kept it yet.
    AwaitingDecisionConfirm,
    /// Passed the gate as a member of an open stack: it waits for the stack to be assembled
    /// and pushed, so nobody is asked about push.
    AwaitingAssembly,
    StuckNoPlan,
    StuckRoundLimit,
    StuckNoVerdict,
    /// Stack task: no complete assembly, a member is not ready at its assembled commit, or the
    /// gate plan is not written yet.
    Assembling,
    /// An interrupt rule applies: the task waits for the user (D-35).
    Interrupted,
    /// Stack task: the gate plan's latest revision waits for the user.
    GateApproval,
    /// Stack task: the top layer has no gate yet.
    AwaitingGate,
    /// Stack task: a validator is running the gate.
    Gating,
    /// Stack task: the gate failed at the current top.
    GateFailed,
    /// Stack task: the last gate validator ended without a verdict.
    GateIncomplete,
    /// Stack task: the branches are pushed, but the PRs or the stack link are not recorded.
    Pushing,
    /// Stack task: the stack is on GitHub as one stack; the user merges it there.
    Pushed,
    /// Doc tasks (D-18): the writer is writing or revising the doc.
    Writing,
    DocApproval,
    DocChanges,
    StuckNoDoc,
    /// A plan revision that needs review has no reviewer yet (D-33).
    AwaitingPlanReview,
    PlanReviewing,
    PlanReviewFailed,
    PlanReviewIncomplete,
    StuckPlanReviewLimit,
    /// The failed-round limit waits for a round decider (D-36).
    AwaitingRoundDecision,
    DecidingRound,
    RoundDecisionIncomplete,
    /// A replan was decided and no author has been told yet.
    AwaitingReplan,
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
            Stage::AwaitingAdjudication => "awaiting_adjudication",
            Stage::Adjudicating => "adjudicating",
            Stage::AdjudicationIncomplete => "adjudication_incomplete",
            Stage::AwaitingDesignCheck => "awaiting_design_check",
            Stage::DesignChecking => "design_checking",
            Stage::DesignCheckFailed => "design_check_failed",
            Stage::DesignCheckIncomplete => "design_check_incomplete",
            Stage::GateAndCheckFailed => "gate_and_check_failed",
            Stage::Ready => "ready",
            Stage::AwaitingDecisionConfirm => "awaiting_decision_confirm",
            Stage::AwaitingAssembly => "awaiting_assembly",
            Stage::StuckNoPlan => "stuck_no_plan",
            Stage::StuckRoundLimit => "stuck_round_limit",
            Stage::StuckNoVerdict => "stuck_no_verdict",
            Stage::Assembling => "assembling",
            Stage::Interrupted => "interrupted",
            Stage::GateApproval => "gate_approval",
            Stage::AwaitingGate => "awaiting_gate",
            Stage::Gating => "gating",
            Stage::GateFailed => "gate_failed",
            Stage::GateIncomplete => "gate_incomplete",
            Stage::Pushing => "pushing",
            Stage::Pushed => "pushed",
            Stage::Writing => "writing",
            Stage::DocApproval => "doc_approval",
            Stage::DocChanges => "doc_changes",
            Stage::StuckNoDoc => "stuck_no_doc",
            Stage::AwaitingPlanReview => "awaiting_plan_review",
            Stage::PlanReviewing => "plan_reviewing",
            Stage::PlanReviewFailed => "plan_review_failed",
            Stage::PlanReviewIncomplete => "plan_review_incomplete",
            Stage::StuckPlanReviewLimit => "stuck_plan_review_limit",
            Stage::AwaitingRoundDecision => "awaiting_round_decision",
            Stage::DecidingRound => "deciding_round",
            Stage::RoundDecisionIncomplete => "round_decision_incomplete",
            Stage::AwaitingReplan => "awaiting_replan",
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
            Stage::AwaitingAdjudication => "awaiting adjudication",
            Stage::Adjudicating => "adjudicating",
            Stage::AdjudicationIncomplete => "adjudication incomplete",
            Stage::AwaitingDesignCheck => "awaiting design check",
            Stage::DesignChecking => "design checking",
            Stage::DesignCheckFailed => "design check failed",
            Stage::DesignCheckIncomplete => "design check incomplete",
            Stage::GateAndCheckFailed => "validation and design check failed",
            Stage::Ready => "ready",
            Stage::AwaitingDecisionConfirm => "awaiting decision confirm",
            Stage::AwaitingAssembly => "awaiting assembly",
            Stage::StuckNoPlan => "no plan",
            Stage::StuckRoundLimit => "round limit",
            Stage::StuckNoVerdict => "no verdicts",
            Stage::Assembling => "assembling",
            Stage::Interrupted => "interrupted",
            Stage::GateApproval => "gate approval",
            Stage::AwaitingGate => "awaiting gate",
            Stage::Gating => "gating",
            Stage::GateFailed => "gate failed",
            Stage::GateIncomplete => "gate incomplete",
            Stage::Pushing => "pushing",
            Stage::Pushed => "pushed",
            Stage::Writing => "writing",
            Stage::DocApproval => "doc approval",
            Stage::DocChanges => "doc changes",
            Stage::StuckNoDoc => "no doc",
            Stage::AwaitingPlanReview => "plan review",
            Stage::PlanReviewing => "plan reviewing",
            Stage::PlanReviewFailed => "plan review failed",
            Stage::PlanReviewIncomplete => "plan review incomplete",
            Stage::StuckPlanReviewLimit => "plan review limit",
            Stage::AwaitingRoundDecision => "round decision",
            Stage::DecidingRound => "deciding round",
            Stage::RoundDecisionIncomplete => "round decision incomplete",
            Stage::AwaitingReplan => "awaiting replan",
        }
    }

    /// Whether the gate passed at the current HEAD: `Ready`, its stacked form, or the hold on a
    /// superseded decision that waits behind both.
    pub fn passed_gate(self) -> bool {
        matches!(
            self,
            Stage::Ready | Stage::AwaitingAssembly | Stage::AwaitingDecisionConfirm
        )
    }

    /// The stages between a passed gate and the end of the design check.
    pub fn is_design_check(self) -> bool {
        matches!(
            self,
            Stage::AwaitingDesignCheck
                | Stage::DesignChecking
                | Stage::DesignCheckFailed
                | Stage::DesignCheckIncomplete
        )
    }

    pub fn is_stuck(self) -> bool {
        matches!(
            self,
            Stage::StuckNoPlan
                | Stage::StuckRoundLimit
                | Stage::StuckNoVerdict
                | Stage::StuckNoDoc
                | Stage::StuckPlanReviewLimit
        )
    }

    /// The four stages between a plan's submission and its review passing, which the user is
    /// not asked about (D-33).
    pub fn is_plan_review(self) -> bool {
        matches!(
            self,
            Stage::AwaitingPlanReview
                | Stage::PlanReviewing
                | Stage::PlanReviewFailed
                | Stage::PlanReviewIncomplete
        )
    }

    /// The stages of an agent's round decision and replan, which the user is not asked about.
    pub fn is_round_decision(self) -> bool {
        matches!(
            self,
            Stage::AwaitingRoundDecision
                | Stage::DecidingRound
                | Stage::RoundDecisionIncomplete
                | Stage::AwaitingReplan
        )
    }

    /// Stages `sr task advance` acts on.
    pub fn is_actionable(self) -> bool {
        matches!(
            self,
            Stage::AwaitingBuild
                | Stage::AwaitingPlanReview
                | Stage::PlanReviewFailed
                | Stage::PlanReviewIncomplete
                | Stage::AwaitingReview
                | Stage::ReviewFailed
                | Stage::ReviewIncomplete
                | Stage::AwaitingValidation
                | Stage::ValidationFailed
                | Stage::ValidationIncomplete
                | Stage::AwaitingAdjudication
                | Stage::AdjudicationIncomplete
                | Stage::AwaitingGate
                | Stage::GateIncomplete
                | Stage::AwaitingRoundDecision
                | Stage::RoundDecisionIncomplete
                | Stage::AwaitingReplan
                | Stage::AwaitingDesignCheck
                | Stage::DesignCheckFailed
                | Stage::DesignCheckIncomplete
                | Stage::GateAndCheckFailed
        )
    }
}

/// Which round flow a task runs under, fixed at creation (D-36).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundRules {
    /// The soft limit only, which an allowed round resets.
    #[default]
    Legacy,
    /// As `Legacy`, under the hard cap: doc and stack tasks.
    Cap,
    /// The round decider and the hard cap: build and debug tasks.
    Agent,
}

impl RoundRules {
    pub fn parse(s: &str) -> RoundRules {
        match s {
            "cap" => RoundRules::Cap,
            "agent" => RoundRules::Agent,
            _ => RoundRules::Legacy,
        }
    }
}

/// The two counts of a task's failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    PlanReview,
    /// Failed code reviews and gates; on a doc task, failed doc reviews.
    Build,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::PlanReview => "plan_review",
            Scope::Build => "build",
        }
    }

    pub fn parse(s: &str) -> Option<Scope> {
        match s {
            "plan_review" => Some(Scope::PlanReview),
            "build" => Some(Scope::Build),
            _ => None,
        }
    }

    /// The stage that leaves the limit to the user.
    pub fn stuck(self) -> Stage {
        match self {
            Scope::PlanReview => Stage::StuckPlanReviewLimit,
            Scope::Build => Stage::StuckRoundLimit,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoundChoice {
    Retry,
    Replan,
    AskUser,
}

impl RoundChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            RoundChoice::Retry => "retry",
            RoundChoice::Replan => "replan",
            RoundChoice::AskUser => "ask_user",
        }
    }

    pub fn parse(s: &str) -> Option<RoundChoice> {
        match s {
            "retry" => Some(RoundChoice::Retry),
            "replan" => Some(RoundChoice::Replan),
            "ask_user" => Some(RoundChoice::AskUser),
            _ => None,
        }
    }
}

/// A `round_decision` row, as stage derivation reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundDecisionFacts {
    pub scope: Scope,
    pub choice: RoundChoice,
    pub by_user: bool,
    /// The verdict event of the failure it answers.
    pub failure: i64,
    pub event_id: i64,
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
    /// Whether a passing plan review must precede the user's approval (D-33).
    pub review_required: bool,
    /// Whether a plan review approved it, not the user (D-35).
    pub auto: bool,
    /// The VALIDATION steps, as written.
    pub steps: Vec<String>,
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

/// Whether a gate's waived steps leave enough real signal for `ready`: at least one step
/// passed, and the waived steps do not outnumber the passed ones (D-26).
pub fn real_signal(passed: usize, waived: usize) -> bool {
    passed >= 1 && passed >= waived
}

/// What an adjudication ruled on one failed gate verdict, as stage derivation reads it (D-26).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdjudicationFacts {
    pub id: i64,
    pub real: usize,
    pub unsure: usize,
    /// `not_real` steps whose action is `waive`, carried ones included.
    pub waived: usize,
    /// `not_real` steps whose action is `fix`.
    pub fixed: usize,
    pub signal_ok: bool,
    pub event_id: i64,
    /// A stack task's gate: a proposed fix is never applied, so it goes to the user.
    pub stack: bool,
}

impl AdjudicationFacts {
    /// Whether the outcome goes to the user: a step is `unsure`, only waivers are left and
    /// they leave too little real signal, or a stack gate's step has a proposed fix.
    pub fn needs_user(&self) -> bool {
        self.unsure > 0
            || (self.real == 0 && self.fixed == 0 && !self.signal_ok)
            || (self.stack && self.fixed > 0)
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
    /// The event of the user's `decision`.
    pub decision_event: Option<i64>,
    /// Validator verdicts written since adjudication (D-26) only: the refused steps. `None`
    /// verdicts are never adjudicated.
    pub refused_steps: Option<usize>,
    pub adjudication: Option<AdjudicationFacts>,
    /// Steps the user named real when accepting an adjudicated verdict.
    pub user_real: usize,
    /// Whether failed gates are adjudicated under the config this was loaded with.
    pub adjudicate_on: bool,
}

impl VerdictFacts {
    /// A failed gate verdict that is waiting for its adjudication.
    pub fn awaiting_ruling(&self) -> bool {
        !self.pass
            && self.adjudicate_on
            && self.refused_steps.is_some()
            && self.adjudication.is_none()
    }

    /// Whether it uses up a failed round. With `step_invalid` steps it counts only once the user
    /// accepted them and a real failure remains. An adjudicated verdict counts if and only if a
    /// step was ruled `real`, or the user named one; a waived or fixed step never counts.
    pub fn counts_as_failed_round(&self) -> bool {
        if let Some(a) = &self.adjudication {
            return a.real > 0 || self.user_real > 0;
        }
        if self.awaiting_ruling() {
            return false;
        }
        !self.pass
            && (self.invalid_steps == 0
                || (self.failed_steps.unwrap_or(0) > 0
                    && self.decision == Some(StepInvalidDecision::Accepted)))
    }

    /// Whether it counts toward the hard cap. Reads stored rows only, never the adjudication
    /// setting: a failed gate counts until a ruling says otherwise.
    pub fn counts_for_life(&self) -> bool {
        if let Some(a) = &self.adjudication {
            return a.real > 0 || self.user_real > 0;
        }
        !self.pass && self.failed_steps.is_none_or(|n| n > 0)
    }

    /// Whether the gate counts as passed: it passed, the user accepted it with nothing real
    /// left, or its adjudication waived everything with enough real signal.
    fn settles_ready(&self) -> bool {
        if self.pass {
            return true;
        }
        match &self.adjudication {
            None => {
                self.decision == Some(StepInvalidDecision::Accepted) && self.failed_steps == Some(0)
            }
            Some(a) => {
                a.real == 0
                    && self.user_real == 0
                    && (self.decision == Some(StepInvalidDecision::Accepted)
                        || (!a.needs_user() && a.fixed == 0))
            }
        }
    }

    /// An adjudicated verdict with a real failure the builder still owes a fix for.
    fn keeps_real_failure(&self) -> bool {
        self.adjudication.as_ref().is_some_and(|a| a.real > 0) || self.user_real > 0
    }

    /// The event at which the gate came to settle ready: its verdict, the adjudication, or the
    /// user's acceptance, whichever is last. `None` while it does not settle ready.
    pub fn settled_at(&self) -> Option<i64> {
        self.settles_ready().then(|| {
            let ruled = self.adjudication.as_ref().map(|a| a.event_id);
            let accepted = (self.decision == Some(StepInvalidDecision::Accepted))
                .then_some(self.decision_event)
                .flatten();
            [Some(self.event_id), ruled, accepted]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(self.event_id)
        })
    }
}

/// A design checker's report, as stage derivation reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckFacts {
    pub met: bool,
    pub plan_id: Option<i64>,
    pub event_id: i64,
    /// The commands of the reruns that `met` rows cite as evidence.
    pub reruns: Vec<String>,
}

/// A design check that counts as a failure: an unmet report that a gate settling ready judges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountedCheck {
    /// Where it sorts among the failures: its own event, or the event at which the judging gate
    /// settled ready, if that came later. Fixed once it counts.
    pub id: i64,
    pub check_event: i64,
    /// The verdict event of the gate that judges it.
    pub gate_event: i64,
    /// The revision the judging gate ran.
    pub gate_plan: i64,
}

/// A review's rating of one decision key, as the hold reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rating {
    /// The verdict event of the review (a code review's or an auto plan review's).
    pub event_id: i64,
    pub key: String,
    pub superseded: bool,
}

/// A `decision_kept` event: the Director kept `key` at the hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keep {
    pub event_id: i64,
    pub key: String,
}

/// A plan reviewer's verdict, as stage derivation reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanVerdictFacts {
    pub pass: bool,
    pub plan_id: i64,
    pub event_id: i64,
    /// Blocker plus should_fix findings of a failed review; `None` when its body does not parse.
    pub failing: Option<usize>,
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
    /// An adjudicator's ruling on a gate verdict.
    pub adjudication: Option<AdjudicationFacts>,
    /// A plan reviewer's verdict on a revision.
    pub plan_verdict: Option<PlanVerdictFacts>,
    /// A design checker's report.
    pub check: Option<CheckFacts>,
    /// A planner: it writes the plan and never builds it.
    pub plan_only: bool,
    /// The approved revision the attempt started on; `None` for builders from before the pipeline.
    pub plan_id: Option<i64>,
    /// The commit a reviewer, validator or adjudicator judged.
    pub head_sha: Option<String>,
    /// The failures a round decider was started to decide on.
    pub decides: Option<Scope>,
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
    /// A member of a stack whose stack task is still open: a pass waits for assembly.
    pub stacked: bool,
    /// Set for a stack task only: what its gate stages derive from.
    pub stack: Option<StackGateFacts>,
    /// `plan_findings_sent` events: plan-review findings handed to the plan's author.
    pub findings_sent: Vec<i64>,
    /// Failed plan reviews in one review cycle before the task needs the user.
    pub plan_review_max_rounds: usize,
    /// An interrupt waits for the user's answer.
    pub interrupted: bool,
    /// `plan_relay_failed` and `plan_approval_relayed` events.
    pub relay_failed: Vec<i64>,
    pub relayed: Vec<i64>,
    pub rules: RoundRules,
    /// Round decisions, oldest first.
    pub decisions: Vec<RoundDecisionFacts>,
    /// The result is checked against the design before `ready` (D-37).
    pub design_check: bool,
    /// A `check` task: it only carries a whole-design check.
    pub check_task: bool,
    /// Gate failures at or before this event no longer count: the last gate of a design stack
    /// that passed. Zero for every other task.
    pub failure_floor: i64,
    /// Failed plan reviews may continue past the cap while they converge (D-56).
    pub plan_converging: bool,
    /// The verdict events of failed plan reviews that sr continued without the user.
    pub converging: Vec<i64>,
    /// Every review's decision ratings, oldest first.
    pub ratings: Vec<Rating>,
    /// `(event, key)` of each drop and keep of a decision.
    pub confirmations: Vec<(i64, String)>,
    /// The Director's keeps, oldest first.
    pub keeps: Vec<Keep>,
}

/// The latest complete assembly of a stack.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssemblyFacts {
    pub n: i64,
    pub top: String,
    pub trunk: String,
    pub created_at: String,
}

/// How far the push of the current assembly got.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PushFacts {
    /// The PR numbers and the GitHub stack number are recorded too.
    pub complete: bool,
}

/// What a stack task's stage derives from, besides its attempts and plans (no git).
#[derive(Debug, Clone, Default)]
pub struct StackGateFacts {
    pub assembly: Option<AssemblyFacts>,
    /// The current assembly's push, from the database alone.
    pub push: Option<PushFacts>,
    /// Members that make the assembly not current: `(task id, why)`.
    pub waiting_on: Vec<(i64, String)>,
    /// Set for a design stack only, which takes its tasks as they finish.
    pub design: Option<DesignFacts>,
}

/// Who has joined a design stack's assembly, from the database alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesignFacts {
    /// A new task can join, or a joined one changed and none is out for a conflict.
    pub ready: bool,
    /// Joined tasks that passed at a new commit, or were canceled.
    pub changed: Vec<i64>,
    /// Joined tasks not at a passed commit: being fixed, or out for a conflict.
    pub fixing: Vec<i64>,
    /// Members not joined at their current passed commit, and why.
    pub unjoined: Vec<(i64, String)>,
    /// Members at a passed commit that is not in the assembly yet.
    pub passed: Vec<i64>,
    /// Every task of the latest assembly was canceled.
    pub every_joined_canceled: bool,
    /// Why the stack's ready PRs need attention (D-44), from the database alone.
    pub flag: Option<String>,
}

impl Default for PipelineFacts {
    fn default() -> Self {
        PipelineFacts {
            plans: Vec::new(),
            attempts: Vec::new(),
            last_override: None,
            head_moved: Vec::new(),
            max_failed_rounds: crate::config::DEFAULT_FAILED_ROUND_CAP,
            stacked: false,
            stack: None,
            findings_sent: Vec::new(),
            plan_review_max_rounds: crate::config::DEFAULT_PLAN_REVIEW_ROUNDS,
            interrupted: false,
            relay_failed: Vec::new(),
            relayed: Vec::new(),
            rules: RoundRules::Legacy,
            decisions: Vec::new(),
            design_check: false,
            check_task: false,
            failure_floor: 0,
            plan_converging: false,
            converging: Vec::new(),
            ratings: Vec::new(),
            confirmations: Vec::new(),
            keeps: Vec::new(),
        }
    }
}

/// Why a failed plan review stops for the user instead of going back to the planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStop {
    /// The task keeps the cap of 4.
    NotExtended,
    /// Fewer than 4 failures: the soft limit and the decider apply.
    BelowCap,
    /// The failure reached `PLAN_REVIEW_LIMIT`.
    Limit,
    /// The first failure since a new review cycle or a replan.
    AfterBoundary,
    /// An earlier failure from the 4th on stopped for the user.
    AfterUserStop,
    /// A verdict body that does not parse has no count.
    Unreadable,
    NotFalling {
        previous: usize,
        latest: usize,
    },
}

/// Whether a failed plan review goes back to the planner on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continuation {
    Continues {
        /// 1-based among the task's failed plan reviews.
        k: usize,
        previous: usize,
        latest: usize,
    },
    Stops(PlanStop),
}

impl RoleAttempt {
    /// Whether the attempt ended with what its role produces: a verdict, or a ruling.
    fn concluded(&self) -> bool {
        self.verdict.is_some()
            || self.adjudication.is_some()
            || self.plan_verdict.is_some()
            || self.check.is_some()
    }

    /// The event of a counted failure of the build: a failed verdict. An unmet check counts
    /// through `PipelineFacts::counted_checks`.
    fn build_failure(&self) -> Option<i64> {
        match self.role {
            Role::Reviewer | Role::Validator => self
                .verdict
                .as_ref()
                .filter(|v| v.counts_for_life())
                .map(|v| v.event_id),
            _ => None,
        }
    }

    /// A gate attempt whose adjudication found a real failure: it stays in force after an
    /// amendment, so the builder is still sent the failure.
    fn keeps_real_failure(&self) -> bool {
        match self.role {
            Role::Validator => self
                .verdict
                .as_ref()
                .is_some_and(VerdictFacts::keeps_real_failure),
            Role::Adjudicator => self.adjudication.as_ref().is_some_and(|a| a.real > 0),
            _ => false,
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

    /// Whether `a` ended on a revision of `plan`'s chain other than `plan`: its verdict judged
    /// steps no longer in force. A design check with a report stands while `check_stands`.
    fn superseded_gate(&self, a: &RoleAttempt, plan: &PlanFacts) -> bool {
        matches!(
            a.role,
            Role::Validator | Role::Adjudicator | Role::DesignChecker
        ) && !a.facts.is_running()
            && a.plan_id
                .is_some_and(|id| id != plan.id && self.chain(plan).iter().any(|p| p.id == id))
            && !a.keeps_real_failure()
            && !(a.role == Role::DesignChecker && self.check_stands(a, plan))
    }

    /// The text of the steps of revision `plan` that a rerun of `command` would be taken for.
    fn steps_naming(&self, plan: i64, command: &str) -> Vec<&str> {
        let forms = rerun_forms(command);
        self.plans
            .iter()
            .find(|p| p.id == plan)
            .into_iter()
            .flat_map(|p| p.steps.iter())
            .filter(|s| step_commands(s).iter().any(|c| forms.contains(c)))
            .map(String::as_str)
            .collect()
    }

    /// Whether no `met` row of `check` cites a rerun that names a step of only one of the
    /// revisions `from` and `to`.
    fn amendment_spares(&self, check: &CheckFacts, from: i64, to: i64) -> bool {
        from == to
            || check.reruns.iter().all(|cmd| {
                let (a, b) = (self.steps_naming(from, cmd), self.steps_naming(to, cmd));
                a.len() == b.len() && a.iter().all(|s| b.contains(s))
            })
    }

    /// Whether `c`'s report holds on `plan`, a later revision of its chain: nothing built or
    /// moved since, and no step a `met` row reran changed.
    fn check_stands(&self, c: &RoleAttempt, plan: &PlanFacts) -> bool {
        let (Some(check), Some(from)) = (&c.check, c.plan_id) else {
            return false;
        };
        !self.built_after(c.start_event)
            && !self.moved_after(check.event_id)
            && self.amendment_spares(check, from, plan.id)
    }

    /// Whether a builder or reviewer started after `event`.
    fn built_after(&self, event: i64) -> bool {
        self.attempts
            .iter()
            .any(|a| matches!(a.role, Role::Builder | Role::Reviewer) && a.start_event > event)
    }

    /// Whether gate attempt `g` judges design checker `c`: they ran on one commit after one
    /// passing review, and `g` ran `c`'s revision or an amendment of it that spares its report.
    fn judges(&self, g: &RoleAttempt, c: &RoleAttempt) -> bool {
        let (Some(check), Some(cp), Some(gp)) = (&c.check, c.plan_id, g.plan_id) else {
            return false;
        };
        let (lo, hi) = (
            g.start_event.min(c.start_event),
            g.start_event.max(c.start_event),
        );
        let amends_it = self
            .plans
            .iter()
            .find(|p| p.id == gp)
            .is_some_and(|p| self.chain(p).iter().any(|x| x.id == cp));
        g.head_sha == c.head_sha
            && amends_it
            && !self.attempts.iter().any(|a| {
                matches!(a.role, Role::Builder | Role::Reviewer)
                    && a.start_event > lo
                    && a.start_event < hi
            })
            && self.amendment_spares(check, cp, gp)
    }

    /// The unmet design checks that count as failures: each one a gate that settles ready
    /// judges. Before one does, a check counts nothing, and with none ever, it never counts.
    pub fn counted_checks(&self) -> Vec<CountedCheck> {
        let mut out = Vec::new();
        for c in self
            .attempts
            .iter()
            .filter(|a| a.role == Role::DesignChecker)
        {
            let Some(check) = c.check.as_ref().filter(|k| !k.met) else {
                continue;
            };
            let judged = self
                .attempts
                .iter()
                .filter(|g| g.role == Role::Validator && self.judges(g, c))
                .filter_map(|g| Some((g.verdict.as_ref()?.settled_at()?, g)))
                .min_by_key(|(at, _)| *at);
            if let Some((at, g)) = judged {
                out.push(CountedCheck {
                    id: check.event_id.max(at),
                    check_event: check.event_id,
                    gate_event: g.verdict.as_ref().map_or(0, |v| v.event_id),
                    gate_plan: g.plan_id.unwrap_or(0),
                });
            }
        }
        out
    }

    /// The counted check whose failure id is `id`.
    pub fn counted_check(&self, id: i64) -> Option<CountedCheck> {
        self.counted_checks().into_iter().find(|c| c.id == id)
    }

    /// The unmet report of a design check that ran beside the gate whose verdict event is
    /// `gate`, as the event of that report: it goes to the builder with the gate's failure.
    pub fn check_beside(&self, gate: i64) -> Option<i64> {
        let g = self.attempts.iter().find(|a| {
            a.role == Role::Validator && a.verdict.as_ref().is_some_and(|v| v.event_id == gate)
        })?;
        let plan = self.approved_plan();
        self.attempts
            .iter()
            .filter(|c| {
                c.role == Role::DesignChecker && !plan.is_some_and(|p| self.superseded_gate(c, p))
            })
            .rfind(|c| {
                c.head_sha == g.head_sha
                    && c.check
                        .as_ref()
                        .is_some_and(|k| !k.met && !self.moved_after(k.event_id))
                    && !self.attempts.iter().any(|a| {
                        matches!(a.role, Role::Builder | Role::Reviewer)
                            && a.start_event > g.start_event.min(c.start_event)
                            && a.start_event < g.start_event.max(c.start_event)
                    })
            })
            .and_then(|c| c.check.as_ref().map(|k| k.event_id))
    }

    /// The verdict events of every counted failure of `scope` over the task's life, oldest first.
    pub fn failures(&self, scope: Scope) -> Vec<i64> {
        let floor = self.failure_floor;
        let mut out: Vec<i64> = match scope {
            Scope::PlanReview => self
                .attempts
                .iter()
                .filter_map(|a| a.plan_verdict.as_ref())
                .filter(|v| !v.pass)
                .map(|v| v.event_id)
                .collect(),
            Scope::Build => self
                .attempts
                .iter()
                .filter_map(RoleAttempt::build_failure)
                .chain(self.counted_checks().into_iter().map(|c| c.id))
                .chain(self.kept_failures())
                .filter(|e| *e > floor)
                .collect(),
        };
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The failed plan reviews over the task's life, oldest first.
    fn plan_failures(&self) -> Vec<&PlanVerdictFacts> {
        let mut out: Vec<&PlanVerdictFacts> = self
            .attempts
            .iter()
            .filter_map(|a| a.plan_verdict.as_ref())
            .filter(|v| !v.pass)
            .collect();
        out.sort_by_key(|v| v.event_id);
        out
    }

    /// Whether the failed plan review with verdict event `failure` goes back to the planner
    /// without the user: from the 4th failure on, only while the failing count falls within one
    /// run of reviews, and never past `PLAN_REVIEW_LIMIT`.
    pub fn plan_continuation(&self, failure: i64) -> Continuation {
        use Continuation::{Continues, Stops};
        let failures = self.plan_failures();
        let Some(at) = failures.iter().position(|v| v.event_id == failure) else {
            return Stops(PlanStop::NotExtended);
        };
        let k = at + 1;
        if self.rules != RoundRules::Agent || !self.plan_converging {
            return Stops(PlanStop::NotExtended);
        }
        if k < HARD_ROUND_CAP {
            return Stops(PlanStop::BelowCap);
        }
        if k >= PLAN_REVIEW_LIMIT {
            return Stops(PlanStop::Limit);
        }
        let (latest, before) = (failures[at], failures[at - 1]);
        let same_cycle = self
            .review_cycle_of(latest.plan_id)
            .iter()
            .any(|p| p.id == before.plan_id);
        let replanned = self.decisions.iter().any(|d| {
            d.scope == Scope::PlanReview
                && d.choice == RoundChoice::Replan
                && d.event_id > before.event_id
                && d.event_id < latest.event_id
        });
        if !same_cycle || replanned {
            return Stops(PlanStop::AfterBoundary);
        }
        if failures[HARD_ROUND_CAP - 1..at]
            .iter()
            .any(|v| !self.converging.contains(&v.event_id))
        {
            return Stops(PlanStop::AfterUserStop);
        }
        match (before.failing, latest.failing) {
            (Some(previous), Some(latest)) if latest < previous => Continues {
                k,
                previous,
                latest,
            },
            (Some(previous), Some(latest)) => Stops(PlanStop::NotFalling { previous, latest }),
            _ => Stops(PlanStop::Unreadable),
        }
    }

    /// The keys the latest review rated `superseded` that no drop or keep has answered since:
    /// each with the rating that holds it.
    pub fn unconfirmed(&self) -> Vec<&Rating> {
        let mut out: Vec<&Rating> = Vec::new();
        for r in &self.ratings {
            match out.iter().position(|o| o.key == r.key) {
                Some(i) if out[i].event_id < r.event_id => out[i] = r,
                Some(_) => {}
                None => out.push(r),
            }
        }
        out.retain(|r| {
            r.superseded
                && !self
                    .confirmations
                    .iter()
                    .any(|(e, k)| *k == r.key && *e > r.event_id)
        });
        out
    }

    /// The keeps of each hold, as groups of consecutive keeps with no attempt started between.
    fn keep_groups(&self) -> Vec<Vec<&Keep>> {
        let mut groups: Vec<Vec<&Keep>> = Vec::new();
        for k in &self.keeps {
            let same = groups.last().is_some_and(|g| {
                let last = g[g.len() - 1].event_id;
                !self.build_started_between(last, k.event_id)
            });
            match groups.last_mut() {
                Some(g) if same => g.push(k),
                _ => groups.push(vec![k]),
            }
        }
        groups
    }

    /// The keeps of each hold that is settled, as the failure events they count as: the first
    /// keep of the group. A group is settled once no key is left to confirm, or an attempt
    /// started after it, so a hold with a key still to answer counts nothing yet.
    pub fn kept_failures(&self) -> Vec<i64> {
        let open = !self.unconfirmed().is_empty();
        self.keep_groups()
            .into_iter()
            .filter(|g| {
                let last = g[g.len() - 1].event_id;
                !open || self.build_started_between(last, i64::MAX)
            })
            .map(|g| g[0].event_id)
            .collect()
    }

    /// The keeps of the settled hold whose failure is `event`.
    pub fn keeps_of(&self, event: i64) -> Vec<&Keep> {
        self.keep_groups()
            .into_iter()
            .find(|g| g[0].event_id == event)
            .unwrap_or_default()
    }

    /// The settled kept-decision failure that is the newest build failure and that no attempt
    /// has answered: the task owes a fix round for it.
    pub fn kept_failure_owed(&self) -> Option<i64> {
        let newest = *self.failures(Scope::Build).last()?;
        let kept = self.kept_failures().into_iter().rfind(|k| *k == newest)?;
        let last = self.keeps_of(kept).last()?.event_id;
        (!self.build_started_between(last, i64::MAX)).then_some(kept)
    }

    /// Whether a worker that builds, reviews or checks started between two events. A round
    /// decider or plan reviewer does not answer a kept decision.
    fn build_started_between(&self, after: i64, before: i64) -> bool {
        self.attempts.iter().any(|a| {
            a.start_event > after
                && a.start_event < before
                && !matches!(a.role, Role::PlanReviewer | Role::RoundDecider)
        })
    }

    /// The decision in force on the failure with verdict event `failure`.
    pub fn answer(&self, scope: Scope, failure: i64) -> Option<&RoundDecisionFacts> {
        self.decisions
            .iter()
            .rfind(|d| d.scope == scope && d.failure == failure)
            // A plan decision ends the review cycle, and with it a question asked there.
            .filter(|d| {
                d.choice != RoundChoice::AskUser
                    || scope != Scope::PlanReview
                    || !self.plan_decided_since(failure)
            })
    }

    pub(crate) fn plan_decided_since(&self, event: i64) -> bool {
        self.plans
            .iter()
            .any(|p| p.decision.is_some_and(|(_, at)| at > event))
    }

    /// Whether the hard cap holds `scope` for the user: 4 or more failures, the newest not
    /// answered by a retry or a replan.
    pub fn capped(&self, scope: Scope) -> bool {
        if self.rules == RoundRules::Legacy {
            return false;
        }
        let failures = self.failures(scope);
        failures.len() >= HARD_ROUND_CAP
            && failures.last().is_some_and(|f| {
                !self.continued(scope, *f)
                    && self
                        .answer(scope, *f)
                        .is_none_or(|d| d.choice == RoundChoice::AskUser)
            })
    }

    /// Whether sr sent the failed plan review `failure` back to the planner on its own.
    fn continued(&self, scope: Scope, failure: i64) -> bool {
        scope == Scope::PlanReview && self.converging.contains(&failure)
    }

    /// The replan of `scope` that no new plan has answered yet.
    pub fn pending_replan(&self, scope: Scope) -> Option<&RoundDecisionFacts> {
        let newest = *self.failures(scope).last()?;
        let d = self.answer(scope, newest)?;
        (d.choice == RoundChoice::Replan && !self.new_plan_since(d.event_id)).then_some(d)
    }

    /// Whether a revision that is not an amendment was submitted, or approved by the user, after
    /// event `event`.
    fn new_plan_since(&self, event: i64) -> bool {
        self.plans.iter().any(|p| {
            let approved = !p.auto && matches!(p.decision, Some((true, at)) if at > event);
            p.amends.is_none() && (p.event_id > event || approved)
        })
    }

    /// The stage the round limit holds `scope` at, if it does. `soft` is whether the
    /// configured limit is reached.
    fn round_limit(&self, scope: Scope, soft: bool) -> Option<Stage> {
        match self.rules {
            RoundRules::Legacy => soft.then(|| scope.stuck()),
            RoundRules::Cap => (soft || self.capped(scope)).then(|| scope.stuck()),
            RoundRules::Agent => {
                let failures = self.failures(scope);
                let newest = *failures.last()?;
                match self.answer(scope, newest).map(|d| d.choice) {
                    Some(RoundChoice::Retry) => None,
                    Some(RoundChoice::Replan) => self
                        .pending_replan(scope)
                        .map(|d| self.replan_stage(d.event_id)),
                    Some(RoundChoice::AskUser) => Some(scope.stuck()),
                    None if self.continued(scope, newest) => None,
                    None if failures.len() >= HARD_ROUND_CAP => Some(scope.stuck()),
                    None => soft.then(|| self.decider_stage(scope, newest)),
                }
            }
        }
    }

    /// Whether a ruling can still come on gate `v` while `plan` is the approved one.
    fn ruling_owed(&self, plan: &PlanFacts, v: &VerdictFacts) -> bool {
        v.awaiting_ruling()
            && !self.moved_after(v.event_id)
            && self.chain(plan).iter().any(|p| p.id == v.plan_id)
    }

    /// At the cap with `newer` undecided: where the ruling still to come on the gate of the
    /// plan it would replace stands.
    fn ruling_before(&self, newer: &PlanFacts) -> Option<Stage> {
        let plan = self
            .plans
            .iter()
            .rev()
            .skip_while(|p| p.id != newer.id)
            .find(|p| matches!(p.decision, Some((true, _))))?;
        let build = self.build_attempts(plan);
        let (gate, v) = Self::trailing_gate(&build)?;
        if !self.ruling_owed(plan, v) {
            return None;
        }
        if build
            .iter()
            .any(|a| a.role == Role::Adjudicator && a.facts.is_running())
        {
            return Some(Stage::Adjudicating);
        }
        if self.trailing_no_verdict() >= MAX_NO_VERDICT {
            return None;
        }
        Some(if build.last()?.id == gate.id {
            Stage::AwaitingAdjudication
        } else {
            Stage::AdjudicationIncomplete
        })
    }

    /// Why the newest counted failure, a gate, can no longer be ruled on; `None` while it can,
    /// or when that failure is not an unruled gate.
    pub fn unruled_gate(&self) -> Option<String> {
        let newest = *self.failures(Scope::Build).last()?;
        let v = self
            .attempts
            .iter()
            .filter(|a| a.role == Role::Validator)
            .filter_map(|a| a.verdict.as_ref())
            .find(|v| v.event_id == newest)?;
        if v.pass || v.adjudication.is_some() || v.refused_steps.is_none() {
            return None;
        }
        let replaced = self
            .approved_plan()
            .filter(|p| !self.chain(p).iter().any(|x| x.id == v.plan_id));
        if let Some(p) = replaced {
            Some(format!("plan r{} was approved first", p.revision))
        } else if self.moved_after(v.event_id) {
            Some("HEAD moved from the gate's commit".to_owned())
        } else if !v.adjudicate_on {
            Some("adjudication is turned off".to_owned())
        } else {
            (self.trailing_no_verdict() >= MAX_NO_VERDICT)
                .then(|| format!("{MAX_NO_VERDICT} adjudicators ended without a ruling"))
        }
    }

    /// Whether a round decider is running on failed reviews or gates.
    fn deciding_build(&self) -> bool {
        self.attempts.iter().any(|a| {
            a.role == Role::RoundDecider && a.facts.is_running() && a.decides == Some(Scope::Build)
        })
    }

    /// Where a replan decided at event `decided` stands.
    fn replan_stage(&self, decided: i64) -> Stage {
        let authors = || self.attempts.iter().filter(|a| a.role == Role::Builder);
        // An author merely alive, waiting on its plan question, has not been told.
        if self.findings_sent.iter().any(|e| *e > decided)
            && authors().any(|a| a.facts.is_running())
        {
            return Stage::Planning;
        }
        let ended = authors()
            .filter(|a| a.start_event > decided && !a.facts.is_running())
            .count();
        if ended >= MAX_NO_VERDICT {
            Stage::StuckNoPlan
        } else {
            Stage::AwaitingReplan
        }
    }

    /// Where the decision on the unanswered failure `failure` stands.
    fn decider_stage(&self, scope: Scope, failure: i64) -> Stage {
        let deciders = || {
            self.attempts
                .iter()
                .filter(|a| a.role == Role::RoundDecider)
        };
        if deciders().any(|a| a.facts.is_running()) {
            return Stage::DecidingRound;
        }
        match deciders().filter(|a| a.start_event > failure).count() {
            0 => Stage::AwaitingRoundDecision,
            n if n < MAX_NO_VERDICT => Stage::RoundDecisionIncomplete,
            _ => scope.stuck(),
        }
    }

    /// The attempts that count toward the stage of the revision in force: no planner's, and no
    /// finished gate on a superseded revision of the chain.
    pub fn build_attempts(&self, plan: &PlanFacts) -> Vec<&RoleAttempt> {
        self.attempts
            .iter()
            .filter(|a| {
                !a.plan_only
                    && !matches!(a.role, Role::PlanReviewer | Role::RoundDecider)
                    && !self.superseded_gate(a, plan)
            })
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

    /// The event the soft counts start after. An allowed round resets them only where no
    /// decision is recorded per failure.
    fn soft_since(&self) -> i64 {
        let allowed = match self.rules {
            RoundRules::Agent => 0,
            _ => self.last_override.unwrap_or(0),
        };
        allowed.max(self.failure_floor)
    }

    /// Failed verdicts against the approved plan: the soft count.
    pub fn failed_rounds(&self) -> usize {
        let since = self.soft_since();
        let reviews = self
            .verdicts_in_force(Role::Reviewer)
            .into_iter()
            .filter(|v| v.counts_as_failed_round() && v.event_id > since)
            .count();
        let Some(plan) = self.approved_plan() else {
            return reviews;
        };
        let chain = self.chain_ids(plan);
        // An adjudicated gate counts on any revision of the chain: an amendment, automatic or
        // the user's, never clears a real failure.
        let gates = self
            .attempts
            .iter()
            .filter(|a| a.role == Role::Validator)
            .filter_map(|a| a.verdict.as_ref())
            .filter(|v| {
                v.plan_id == plan.id || (v.adjudication.is_some() && chain.contains(&v.plan_id))
            })
            .filter(|v| v.counts_as_failed_round() && v.event_id > since)
            .count();
        let mut checks: Vec<i64> = self
            .counted_checks()
            .into_iter()
            .filter(|c| chain.contains(&c.gate_plan) && c.id > since)
            .map(|c| c.id)
            .collect();
        checks.sort_unstable();
        checks.dedup();
        let checks = checks.len();
        let approved = self.build_approved_at(plan).unwrap_or(0);
        let kept = self
            .kept_failures()
            .into_iter()
            .filter(|e| *e > since && *e > approved)
            .count();
        reviews + gates + checks + kept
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
            .filter(|a| {
                !matches!(a.role, Role::PlanReviewer | Role::RoundDecider) && !superseded(a)
            })
            .take_while(|a| {
                a.role != Role::Builder
                    && a.start_event > since
                    && !a.facts.is_running()
                    && !a.concluded()
            })
            .count()
    }

    /// The review cycle of the latest revision: it and the undecided revisions just before it
    /// (D-33). A resubmit leaves its predecessor in the cycle; any decision ends it.
    pub fn review_cycle(&self) -> Vec<&PlanFacts> {
        self.plans
            .last()
            .map_or_else(Vec::new, |p| self.review_cycle_of(p.id))
    }

    /// The review cycle that ends at revision `plan_id`, newest first.
    pub fn review_cycle_of(&self, plan_id: i64) -> Vec<&PlanFacts> {
        let Some(at) = self.plans.iter().position(|p| p.id == plan_id) else {
            return Vec::new();
        };
        let mut out = vec![&self.plans[at]];
        for plan in self.plans[..at].iter().rev() {
            if plan.decision.is_some() || plan.amends.is_some() {
                break;
            }
            out.push(plan);
        }
        out
    }

    /// Plan verdicts on the revisions of `cycle`, oldest first.
    pub fn plan_verdicts<'a>(&'a self, cycle: &[&PlanFacts]) -> Vec<&'a PlanVerdictFacts> {
        let mut out: Vec<&PlanVerdictFacts> = self
            .attempts
            .iter()
            .filter_map(|a| a.plan_verdict.as_ref())
            .filter(|v| cycle.iter().any(|p| p.id == v.plan_id))
            .collect();
        out.sort_by_key(|v| v.event_id);
        out
    }

    /// Failed plan reviews in `cycle`: the soft count.
    pub fn plan_review_rounds(&self, cycle: &[&PlanFacts]) -> usize {
        let since = self.soft_since();
        self.plan_verdicts(cycle)
            .into_iter()
            .filter(|v| !v.pass && v.event_id > since)
            .count()
    }

    /// The stage of an undecided revision: review stages while its plan review is required and
    /// has not passed, else `plan_approval`.
    fn plan_review_stage(&self, plan: &PlanFacts) -> Stage {
        let cycle = self.review_cycle();
        let verdicts = self.plan_verdicts(&cycle);
        if !plan.review_required || verdicts.iter().any(|v| v.plan_id == plan.id && v.pass) {
            return Stage::PlanApproval;
        }
        let soft = self.plan_review_rounds(&cycle) >= self.plan_review_max_rounds;
        if let Some(stage) = self.round_limit(Scope::PlanReview, soft) {
            return stage;
        }
        let since = self.last_override.unwrap_or(0);
        let reviewers: Vec<&RoleAttempt> = self
            .attempts
            .iter()
            .filter(|a| a.role == Role::PlanReviewer)
            .filter(|a| a.plan_id.is_some_and(|id| cycle.iter().any(|p| p.id == id)))
            .collect();
        let no_verdict = reviewers
            .iter()
            .rev()
            .take_while(|a| a.start_event > since && !a.facts.is_running() && !a.concluded())
            .count();
        if no_verdict >= MAX_NO_VERDICT {
            return Stage::StuckNoVerdict;
        }
        if self
            .attempts
            .iter()
            .any(|a| a.role == Role::PlanReviewer && a.facts.is_running())
        {
            return Stage::PlanReviewing;
        }
        if let Some(failed) = verdicts.iter().find(|v| v.plan_id == plan.id && !v.pass) {
            let sent = self.findings_sent.iter().any(|e| *e > failed.event_id);
            let revising = self
                .attempts
                .iter()
                .any(|a| a.role == Role::Builder && a.facts.is_running());
            return if sent && revising {
                Stage::Planning
            } else {
                Stage::PlanReviewFailed
            };
        }
        if reviewers
            .iter()
            .rfind(|a| a.plan_id == Some(plan.id))
            .is_some_and(|a| !a.facts.is_running() && !a.concluded())
        {
            return Stage::PlanReviewIncomplete;
        }
        Stage::AwaitingPlanReview
    }

    /// Whether the approval of the plan in force has yet to reach its author: an automatic one,
    /// or one whose relay failed, with no builder started or finished since.
    pub fn relay_pending(&self) -> bool {
        let Some(plan) = self.approved_plan() else {
            return false;
        };
        let Some(root) = self.chain(plan).last().copied() else {
            return false;
        };
        let Some((true, at)) = root.decision else {
            return false;
        };
        let after = |events: &[i64]| events.iter().any(|e| *e > at);
        if after(&self.relayed) || !(root.auto || after(&self.relay_failed)) {
            return false;
        }
        !self.attempts.iter().any(|a| {
            !matches!(a.role, Role::PlanReviewer | Role::RoundDecider)
                && (a.start_event > at
                    || (a.role == Role::Builder
                        && !a.plan_only
                        && a.facts.is_succeeded()
                        && a.end_event.is_some_and(|e| e > at)))
        })
    }

    fn moved_after(&self, event: i64) -> bool {
        self.head_moved.iter().any(|m| *m > event)
    }

    /// The gate verdict at the end of `build`: its last validator attempt, when only
    /// adjudicators follow it and it ended with a verdict.
    fn trailing_gate<'a>(build: &[&'a RoleAttempt]) -> Option<(&'a RoleAttempt, &'a VerdictFacts)> {
        let gate = build
            .iter()
            .rev()
            .find(|a| !matches!(a.role, Role::Adjudicator | Role::DesignChecker))?;
        if gate.role != Role::Validator || gate.facts.is_running() {
            return None;
        }
        Some((*gate, gate.verdict.as_ref()?))
    }

    /// Whether the gate about to start needs a design checker beside it: the task has a result
    /// check and no checker of this cycle runs or has reported.
    pub fn needs_parallel_check(&self) -> bool {
        let Some(plan) = self.approved_plan().filter(|_| self.design_check) else {
            return false;
        };
        let build = self.build_attempts(plan);
        Self::cycle(&build).is_some_and(|c| {
            !c.iter().any(|a| {
                a.role == Role::DesignChecker && (a.facts.is_running() || a.check.is_some())
            })
        })
    }

    /// Whether the newest gate verdict does not settle ready.
    pub fn gate_failed(&self) -> bool {
        self.attempts
            .iter()
            .rev()
            .find(|a| a.role == Role::Validator && a.verdict.is_some())
            .and_then(|a| a.verdict.as_ref())
            .is_some_and(|v| !v.settles_ready())
    }

    /// The attempts after the newest builder or reviewer in `build`, when that is a passing
    /// review: a gate and a design check on one HEAD after it are one cycle.
    fn cycle<'a>(build: &[&'a RoleAttempt]) -> Option<Vec<&'a RoleAttempt>> {
        let at = build
            .iter()
            .rposition(|a| matches!(a.role, Role::Builder | Role::Reviewer))?;
        let passed =
            build[at].role == Role::Reviewer && build[at].verdict.as_ref().is_some_and(|v| v.pass);
        passed.then(|| build[at + 1..].to_vec())
    }

    /// The design checkers of the cycle that `gate` belongs to.
    fn cycle_checkers<'a>(build: &[&'a RoleAttempt], gate: &RoleAttempt) -> Vec<&'a RoleAttempt> {
        match Self::cycle(build) {
            Some(c) => c,
            None => build
                .iter()
                .filter(|a| a.start_event > gate.start_event)
                .copied()
                .collect(),
        }
        .into_iter()
        .filter(|a| a.role == Role::DesignChecker)
        .collect()
    }

    /// The stage a concluded gate verdict leads to, with the design checkers of its cycle.
    fn gate_stage(&self, v: &VerdictFacts, checkers: &[&RoleAttempt]) -> Stage {
        if !v.settles_ready() {
            let unmet = checkers.iter().any(|c| {
                c.check
                    .as_ref()
                    .is_some_and(|k| !k.met && !self.moved_after(k.event_id))
            });
            return if unmet {
                Stage::GateAndCheckFailed
            } else {
                Stage::ValidationFailed
            };
        }
        if self.moved_after(v.event_id) {
            Stage::AwaitingReview
        } else {
            self.checked_stage(checkers)
        }
    }

    /// Where a task whose gate passed stands on the design check of its cycle.
    fn checked_stage(&self, checkers: &[&RoleAttempt]) -> Stage {
        if !self.design_check {
            return Stage::Ready;
        }
        match checkers.last() {
            None => Stage::AwaitingDesignCheck,
            Some(a) if a.facts.is_running() => Stage::DesignChecking,
            Some(a) => match &a.check {
                Some(c) if c.met => Stage::Ready,
                Some(_) => Stage::DesignCheckFailed,
                None => Stage::DesignCheckIncomplete,
            },
        }
    }
}

pub fn derive_stage(p: &PipelineFacts) -> Option<Stage> {
    if p.interrupted {
        return Some(Stage::Interrupted);
    }
    if p.check_task {
        return Some(derive_check_stage(p));
    }
    if let Some(s) = &p.stack {
        return derive_stack_stage(p, s);
    }
    let stage = match derive_unstacked_stage(p) {
        Some(Stage::Ready) if p.stacked => Some(Stage::AwaitingAssembly),
        other => other,
    };
    // A superseded decision the Director has not answered holds a task that would be done.
    match stage {
        Some(Stage::Ready | Stage::AwaitingAssembly) if !p.unconfirmed().is_empty() => {
            Some(Stage::AwaitingDecisionConfirm)
        }
        other => other,
    }
}

/// The stage of an open check task: its checker, or how many ended without a report.
fn derive_check_stage(p: &PipelineFacts) -> Stage {
    if p.attempts.iter().any(|a| a.facts.is_running()) {
        return Stage::DesignChecking;
    }
    if p.trailing_no_verdict() >= MAX_NO_VERDICT {
        return Stage::StuckNoVerdict;
    }
    if p.attempts.is_empty() {
        Stage::AwaitingDesignCheck
    } else {
        Stage::DesignCheckIncomplete
    }
}

/// The stage of a stack task: the gate on the top layer of its latest assembly. It never yields
/// a builder or review stage, and ignores `head_moved`: a moved top means a new gate.
fn derive_stack_stage(p: &PipelineFacts, s: &StackGateFacts) -> Option<Stage> {
    // A design stack changes after its push: an unfinished push comes first, and a finished one
    // is `pushed` only while nothing waits to be assembled.
    let mut pushed_with_work = false;
    if let Some(push) = &s.push {
        let waiting = s
            .design
            .as_ref()
            .is_some_and(|d| d.ready || !d.changed.is_empty() || !d.fixing.is_empty());
        if push.complete && waiting {
            pushed_with_work = true;
        } else {
            return Some(if push.complete {
                Stage::Pushed
            } else {
                Stage::Pushing
            });
        }
    }
    let gate_running = |role| {
        p.attempts
            .iter()
            .any(|a| a.role == role && a.facts.is_running())
    };
    if gate_running(Role::Validator) {
        return Some(Stage::Gating);
    }
    if gate_running(Role::Adjudicator) {
        return Some(Stage::Adjudicating);
    }
    if let Some(d) = &s.design {
        let stage = derive_design_stage(p, s, d);
        // The gate passed on the pushed assembly, which is not what comes next.
        return if pushed_with_work && stage == Some(Stage::Ready) {
            Some(Stage::Assembling)
        } else {
            stage
        };
    }
    let (Some(assembly), Some(plan)) = (&s.assembly, p.plans.last()) else {
        return Some(Stage::Assembling);
    };
    if !s.waiting_on.is_empty() {
        return Some(Stage::Assembling);
    }
    Some(gate_tail(p, assembly, plan))
}

/// Whether the gate on the top of the latest assembly failed, whatever else the stage says.
pub fn gate_failed_at_top(p: &PipelineFacts) -> bool {
    match (
        p.stack.as_ref().and_then(|s| s.assembly.as_ref()),
        p.plans.last(),
    ) {
        (Some(assembly), Some(plan)) => gate_tail(p, assembly, plan) == Stage::GateFailed,
        _ => false,
    }
}

/// A design stack takes finished tasks as they finish, so its stage reads who has joined before
/// it reads the gate on the top layer.
fn derive_design_stage(p: &PipelineFacts, s: &StackGateFacts, d: &DesignFacts) -> Option<Stage> {
    let Some(assembly) = &s.assembly else {
        return Some(Stage::Assembling);
    };
    if d.every_joined_canceled && !d.ready {
        return Some(Stage::Assembling);
    }
    let tail = p.plans.last().map(|plan| gate_tail(p, assembly, plan));
    let open_to_assembly = matches!(
        tail,
        None | Some(
            Stage::GateApproval
                | Stage::PlanChanges
                | Stage::AwaitingGate
                | Stage::GateIncomplete
                | Stage::Ready
                | Stage::GateFailed
        )
    );
    if !open_to_assembly {
        return tail;
    }
    if tail == Some(Stage::GateFailed) {
        if !d.fixing.is_empty() || !d.changed.is_empty() {
            return Some(Stage::Assembling);
        }
        return tail;
    }
    if d.ready || tail.is_none() {
        return Some(Stage::Assembling);
    }
    tail
}

/// The gate on the top layer of `assembly`, under gate plan `plan`.
fn gate_tail(p: &PipelineFacts, assembly: &AssemblyFacts, plan: &PlanFacts) -> Stage {
    match gate_tail_inner(p, assembly, plan) {
        Some(stage) => stage,
        None => Stage::Assembling,
    }
}

fn gate_tail_inner(p: &PipelineFacts, assembly: &AssemblyFacts, plan: &PlanFacts) -> Option<Stage> {
    match plan.decision {
        None => return Some(Stage::GateApproval),
        Some((false, _)) => return Some(Stage::PlanChanges),
        Some((true, _)) => {}
    }
    if p.attempts
        .iter()
        .filter_map(|a| a.verdict.as_ref())
        .any(|v| v.plan_id == plan.id && v.decision == Some(StepInvalidDecision::Revise))
    {
        return Some(Stage::PlanChanges);
    }
    // The gate and adjudicator attempts on the revision in force; older revisions are history.
    let cur: Vec<&RoleAttempt> = p
        .attempts
        .iter()
        .filter(|a| matches!(a.role, Role::Validator | Role::Adjudicator))
        .filter(|a| a.plan_id == Some(plan.id))
        .collect();
    let at_top: Vec<&RoleAttempt> = cur
        .iter()
        .copied()
        .filter(|a| a.head_sha.as_deref() == Some(assembly.top.as_str()))
        .collect();
    let gate = at_top.iter().rev().find(|a| a.role != Role::Adjudicator);
    let trailing = gate.and_then(|g| {
        (g.role == Role::Validator && !g.facts.is_running())
            .then(|| g.verdict.as_ref().map(|v| (*g, v)))
            .flatten()
    });
    if let (Some((g, v)), Some(last)) = (trailing, at_top.last()) {
        let at_gate = last.id == g.id;
        if at_gate && v.awaiting_ruling() {
            return Some(Stage::AwaitingAdjudication);
        }
        if at_gate && v.adjudication.is_none() && v.invalid_steps > 0 && v.decision.is_none() {
            return Some(Stage::StepInvalid);
        }
        if v.decision.is_none() && v.adjudication.as_ref().is_some_and(|a| a.needs_user()) {
            return Some(Stage::StepInvalid);
        }
    }
    // The limits wait for a ruling still to come on the gate at the top.
    let unruled =
        p.rules != RoundRules::Legacy && trailing.is_some_and(|(_, v)| v.awaiting_ruling());
    if !unruled && (p.failed_rounds() >= p.max_failed_rounds || p.capped(Scope::Build)) {
        return Some(Stage::StuckRoundLimit);
    }
    let since = p.last_override.unwrap_or(0);
    let no_verdict = cur
        .iter()
        .rev()
        .take_while(|a| a.start_event > since && !a.facts.is_running() && !a.concluded())
        .count();
    if no_verdict >= MAX_NO_VERDICT {
        return Some(Stage::StuckNoVerdict);
    }
    if !cur
        .iter()
        .any(|a| a.role == Role::Validator && a.head_sha.as_deref() == Some(assembly.top.as_str()))
    {
        return Some(Stage::AwaitingGate);
    }
    if let Some(last) = at_top.last()
        && last.role == Role::Adjudicator
        && last.adjudication.is_none()
    {
        return Some(Stage::AdjudicationIncomplete);
    }
    Some(match trailing {
        Some((_, v)) if v.settles_ready() => Stage::Ready,
        Some(_) => Stage::GateFailed,
        None => Stage::GateIncomplete,
    })
}

fn derive_unstacked_stage(p: &PipelineFacts) -> Option<Stage> {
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
        // A new revision does not get a task past the cap; an amendment waits for the user anyway.
        None if plan.amends.is_none() && p.capped(Scope::Build) => {
            return Some(p.ruling_before(plan).unwrap_or(Stage::StuckRoundLimit));
        }
        None => {
            // A revision submitted before the replan was decided is not its new plan.
            let owed = p
                .pending_replan(Scope::Build)
                .filter(|_| plan.amends.is_none());
            return Some(match owed {
                Some(d) => p.replan_stage(d.event_id),
                None => p.plan_review_stage(plan),
            });
        }
        Some((false, _)) => return Some(Stage::PlanChanges),
        Some((true, _)) => p.build_approved_at(plan)?,
    };
    // A newer approved plan is not built before the decision owed on the failed build.
    if p.deciding_build() {
        return Some(Stage::DecidingRound);
    }
    // Ahead of a running builder: in one session, nothing builds until the author is told.
    // An owed replan comes first, since the approval to relay is of a plan it replaces.
    if p.relay_pending() && !p.capped(Scope::Build) && p.pending_replan(Scope::Build).is_none() {
        return Some(Stage::AwaitingBuild);
    }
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
    // Ahead of the caps: a failed gate is ruled on, and the user answers a wrong step or an
    // adjudication left to them. A check beside the gate does not come between it and its ruling.
    let beyond_checks = build.iter().rev().find(|a| a.role != Role::DesignChecker);
    if let (Some((gate, v)), Some(last)) = (PipelineFacts::trailing_gate(&build), beyond_checks) {
        let at_gate = last.id == gate.id;
        // A gate on a plan that was replaced does not hold the approved one.
        let in_force = p.chain(plan).iter().any(|x| x.id == v.plan_id);
        if at_gate && p.ruling_owed(plan, v) {
            return Some(Stage::AwaitingAdjudication);
        }
        if at_gate
            && v.adjudication.is_none()
            && v.plan_id == plan.id
            && v.invalid_steps > 0
            && v.decision.is_none()
            // A gate HEAD left before its ruling has no step to ask about.
            && !(v.awaiting_ruling() && p.moved_after(v.event_id))
        {
            return Some(Stage::StepInvalid);
        }
        if in_force
            && v.decision.is_none()
            && v.adjudication.as_ref().is_some_and(|a| a.needs_user())
        {
            return Some(Stage::StepInvalid);
        }
    }
    // The gate has its verdict and the check beside it still runs: nothing is decided or counted
    // against the cycle before both are in.
    let worker_runs = |roles: &[Role]| {
        build
            .iter()
            .any(|a| roles.contains(&a.role) && a.facts.is_running())
    };
    if PipelineFacts::trailing_gate(&build).is_some()
        && worker_runs(&[Role::DesignChecker])
        && !worker_runs(&[Role::Validator, Role::Adjudicator])
    {
        return Some(Stage::DesignChecking);
    }
    // The limits wait for a ruling still to come on the gate in force; at the cap, not past
    // the last adjudicator that may be started.
    let unruled = p.rules != RoundRules::Legacy
        && PipelineFacts::trailing_gate(&build).is_some_and(|(_, v)| p.ruling_owed(plan, v))
        && !(p.capped(Scope::Build) && p.trailing_no_verdict() >= MAX_NO_VERDICT);
    let soft = p.failed_rounds() >= p.max_failed_rounds;
    if !unruled && let Some(stage) = p.round_limit(Scope::Build, soft) {
        return Some(stage);
    }
    // A kept decision is a failed review: the builder fixes it, then review and the gate run.
    if p.kept_failure_owed().is_some() && !build.iter().any(|a| a.facts.is_running()) {
        return Some(Stage::ReviewFailed);
    }
    // HEAD left a gate that was never ruled on, so the new work is reviewed.
    if PipelineFacts::trailing_gate(&build).is_some_and(|(_, v)| {
        v.awaiting_ruling()
            && p.moved_after(v.event_id)
            && p.chain(plan).iter().any(|x| x.id == v.plan_id)
    }) && !build.iter().any(|a| a.facts.is_running())
    {
        return Some(Stage::AwaitingReview);
    }
    if p.trailing_no_verdict() >= MAX_NO_VERDICT {
        return Some(Stage::StuckNoVerdict);
    }
    // The gate and the ruling come first: they hold the check's report back from the cycle.
    let running = build
        .iter()
        .rev()
        .find(|a| matches!(a.role, Role::Validator | Role::Adjudicator) && a.facts.is_running())
        .or_else(|| build.iter().rev().find(|a| a.facts.is_running()));
    // The gate has no verdict and none runs: it ended without one, or its revision was amended
    // and the amended gate has not started. A check that runs meanwhile does not hide that.
    let gate_owed = beyond_checks.is_some_and(|g| {
        (g.role == Role::Validator && !g.facts.is_running() && g.verdict.is_none())
            || (g.role == Role::Reviewer && g.verdict.as_ref().is_some_and(|v| v.pass))
    });
    if let Some(r) = running
        && !(r.role == Role::DesignChecker && gate_owed)
    {
        return Some(match r.role {
            Role::Builder => Stage::Building,
            Role::Reviewer => Stage::Reviewing,
            Role::Validator => Stage::Validating,
            Role::Adjudicator => Stage::Adjudicating,
            Role::DesignChecker => Stage::DesignChecking,
            // build_attempts never holds a plan reviewer or a round decider.
            Role::PlanReviewer => Stage::PlanReviewing,
            Role::RoundDecider => Stage::DecidingRound,
        });
    }
    let Some(last) = build.last() else {
        return Some(Stage::AwaitingBuild);
    };
    if last.role != Role::Builder && last.start_event < approved_at {
        return Some(Stage::AwaitingBuild);
    }
    // A design check after the gate says nothing more than the gate does: the stage reads the
    // gate and the checks of its cycle.
    let tail = beyond_checks.unwrap_or(last);
    Some(match tail.role {
        Role::Builder => {
            if !tail.facts.is_succeeded() {
                return None;
            }
            if tail.end_event.is_none_or(|e| e < approved_at) {
                Stage::AwaitingBuild
            } else {
                Stage::AwaitingReview
            }
        }
        Role::Reviewer => match &tail.verdict {
            Some(v) if v.pass && p.moved_after(v.event_id) => Stage::AwaitingReview,
            Some(v) if v.pass => Stage::AwaitingValidation,
            Some(_) => Stage::ReviewFailed,
            None => Stage::ReviewIncomplete,
        },
        Role::Validator => match &tail.verdict {
            Some(v) => p.gate_stage(v, &PipelineFacts::cycle_checkers(&build, tail)),
            None => Stage::ValidationIncomplete,
        },
        Role::Adjudicator if tail.adjudication.is_some() => {
            match PipelineFacts::trailing_gate(&build) {
                Some((g, v)) => p.gate_stage(v, &PipelineFacts::cycle_checkers(&build, g)),
                None => Stage::ValidationIncomplete,
            }
        }
        Role::Adjudicator => Stage::AdjudicationIncomplete,
        Role::DesignChecker => Stage::ValidationIncomplete,
        Role::PlanReviewer | Role::RoundDecider => return None,
    })
}

/// The attempts of the tasks `?1`, each with its events and what it reported.
pub(crate) const ATTEMPTS_SQL: &str =
    "SELECT a.id, a.role, a.outcome, a.orca_state, a.liveness, a.attention,
                (SELECT min(e.id) FROM task_event e WHERE e.attempt_id = a.id),
                (SELECT min(e.id) FROM task_event e WHERE e.attempt_id = a.id AND e.kind = 'worker_done'),
                (SELECT max(e.id) FROM task_event e WHERE e.attempt_id = a.id),
                v.result, v.plan_id, v.event_id, a.config_role, v.failed_steps, v.invalid_steps,
                d.decision, a.plan_id, v.refused_steps, d.real_steps,
                j.id, j.real_count, j.unsure_count, j.waived_count, j.fixed_count, j.signal_ok,
                j.event_id,
                k.id, k.real_count, k.unsure_count, k.waived_count, k.fixed_count, k.signal_ok,
                k.event_id, a.head_sha,
                pv.result, pv.plan_id, pv.event_id, c.result, c.event_id,
                (SELECT body FROM task_event e
                 WHERE e.attempt_id = a.id AND e.kind = 'round_decider_scope'),
                pv.body, d.event_id, c.id, a.task_id
         FROM attempt a LEFT JOIN verdict v ON v.attempt_id = a.id
              LEFT JOIN design_check c ON c.attempt_id = a.id
              LEFT JOIN plan_verdict pv ON pv.attempt_id = a.id
              LEFT JOIN verdict_decision d ON d.verdict_id = v.id
              LEFT JOIN adjudication j ON j.verdict_id = v.id
              LEFT JOIN adjudication k ON k.attempt_id = a.id
         WHERE a.task_id IN (SELECT value FROM json_each(?1))";

/// The kinds of `task_event` the pipeline facts read, besides those its attempts name.
const EVENTS_SQL: &str = "SELECT task_id, id, kind, body FROM task_event
     WHERE task_id IN (SELECT value FROM json_each(?1))
       AND kind IN ('round_limit_override', 'head_moved', 'plan_findings_sent',
                    'plan_approval_relayed', 'plan_relay_failed', 'decision_kept')
     ORDER BY id";

struct TaskEvent {
    id: i64,
    kind: String,
    body: Option<String>,
}

struct TaskFlags {
    is_stack: bool,
    rules: String,
    design_check: bool,
    check_task: bool,
    plan_converging: bool,
}

/// Columns `at..at + 7` of [`ATTEMPTS_SQL`] as a ruling.
fn adjudication_at(
    r: &rusqlite::Row<'_>,
    at: usize,
    stack: bool,
) -> rusqlite::Result<Option<AdjudicationFacts>> {
    let Some(id) = r.get::<_, Option<i64>>(at)? else {
        return Ok(None);
    };
    Ok(Some(AdjudicationFacts {
        id,
        real: r.get::<_, i64>(at + 1)? as usize,
        unsure: r.get::<_, i64>(at + 2)? as usize,
        waived: r.get::<_, i64>(at + 3)? as usize,
        fixed: r.get::<_, i64>(at + 4)? as usize,
        signal_ok: r.get::<_, i64>(at + 5)? != 0,
        event_id: r.get(at + 6)?,
        stack,
    }))
}

fn role_attempt(
    r: &rusqlite::Row<'_>,
    is_stack: bool,
    settings: &crate::config::PipelineSettings,
) -> rusqlite::Result<RoleAttempt> {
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
            decision_event: r.get(41)?,
            refused_steps: r.get::<_, Option<i64>>(17)?.map(|n| n as usize),
            adjudication: adjudication_at(r, 19, is_stack)?,
            user_real: r
                .get::<_, Option<String>>(18)?
                .and_then(|j| serde_json::from_str::<Vec<usize>>(&j).ok())
                .map_or(0, |v| v.len()),
            adjudicate_on: settings.adjudicate,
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
        adjudication: adjudication_at(r, 26, is_stack)?,
        plan_verdict: match (
            r.get::<_, Option<String>>(34)?,
            r.get::<_, Option<i64>>(35)?,
            r.get::<_, Option<i64>>(36)?,
        ) {
            (Some(res), Some(plan_id), Some(event_id)) => Some(PlanVerdictFacts {
                pass: res == "pass",
                plan_id,
                event_id,
                failing: match r.get::<_, Option<String>>(40)? {
                    Some(body) if res != "pass" => {
                        ReviewReport::from_stored(&body).ok().map(|rep| {
                            rep.findings
                                .iter()
                                .filter(|f| f.severity.is_blocking())
                                .count()
                        })
                    }
                    _ => None,
                },
            }),
            _ => None,
        },
        check: match (
            r.get::<_, Option<String>>(37)?,
            r.get::<_, Option<i64>>(38)?,
        ) {
            (Some(res), Some(event_id)) => Some(CheckFacts {
                met: res == "met",
                plan_id: r.get(16)?,
                event_id,
                reruns: Vec::new(),
            }),
            _ => None,
        },
        plan_only,
        plan_id: r.get(16)?,
        head_sha: r.get(33)?,
        decides: r
            .get::<_, Option<String>>(39)?
            .and_then(|b| Scope::parse(b.split(' ').next().unwrap_or_default())),
    })
}

pub fn load(conn: &Connection, task_id: i64) -> Result<PipelineFacts> {
    load_many(conn, &[task_id])?
        .remove(&task_id)
        .with_context(|| format!("no such task T-{task_id}"))
}

/// The facts of every task of `ids` that exists, in a fixed number of queries.
pub(crate) fn load_many(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, PipelineFacts>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let settings = crate::config::pipeline_settings()?;
    let flags = db::by_id(
        conn,
        "SELECT id, kind = 'stack', round_rules, result_check, kind = 'check', plan_converging
         FROM task WHERE id IN (SELECT value FROM json_each(?1))",
        ids,
        |r| {
            Ok(TaskFlags {
                is_stack: r.get(1)?,
                rules: r.get(2)?,
                design_check: r.get(3)?,
                check_task: r.get(4)?,
                plan_converging: r.get(5)?,
            })
        },
    )?;
    let mut plans = db::by_id(
        conn,
        "SELECT p.task_id, p.id, p.revision, p.event_id, d.decision, d.event_id, p.amends,
                p.review_required, coalesce(d.actor, ''), p.steps
         FROM plan p LEFT JOIN plan_decision d ON d.plan_id = p.id
         WHERE p.task_id IN (SELECT value FROM json_each(?1))
           AND NOT (p.amends IS NOT NULL AND coalesce(d.decision, '') = 'changes_requested')
         ORDER BY p.task_id, p.revision",
        ids,
        |r| {
            let decision: Option<String> = r.get(4)?;
            let ev: Option<i64> = r.get(5)?;
            Ok(PlanFacts {
                id: r.get(1)?,
                revision: r.get(2)?,
                event_id: r.get(3)?,
                decision: decision.zip(ev).map(|(d, e)| (d == "approved", e)),
                amends: r.get(6)?,
                review_required: r.get::<_, i64>(7)? != 0,
                auto: crate::interrupt::reviewer_of(&r.get::<_, String>(8)?).is_some(),
                steps: serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or_default(),
            })
        },
    )?;
    let mut attempts: HashMap<i64, Vec<RoleAttempt>> = HashMap::new();
    let mut checks = Vec::new();
    {
        let mut stmt = conn.prepare_cached(ATTEMPTS_SQL)?;
        let mut rows = stmt.query(params![db::id_list(ids)])?;
        while let Some(r) = rows.next()? {
            let task: i64 = r.get(43)?;
            let is_stack = flags.get(&task).is_some_and(|f| f[0].is_stack);
            let attempt = role_attempt(r, is_stack, &settings)?;
            let result: Option<String> = r.get(37)?;
            if let (Some(check), Some("met" | "unmet"), true) = (
                r.get::<_, Option<i64>>(42)?,
                result.as_deref(),
                attempt.check.is_some(),
            ) {
                checks.push((task, attempt.id, check));
            }
            attempts.entry(task).or_default().push(attempt);
        }
    }
    let mut reruns = met_reruns(conn, &checks.iter().map(|c| c.2).collect::<Vec<_>>())?;
    for (task, attempt, check) in checks {
        if let Some(c) = attempts
            .get_mut(&task)
            .and_then(|a| a.iter_mut().find(|a| a.id == attempt))
            .and_then(|a| a.check.as_mut())
        {
            c.reruns = reruns.remove(&check).unwrap_or_default();
        }
    }
    let events = db::by_id(conn, EVENTS_SQL, ids, |r| {
        Ok(TaskEvent {
            id: r.get(1)?,
            kind: r.get(2)?,
            body: r.get(3)?,
        })
    })?;
    let stacked = db::by_id(
        conn,
        "SELECT m.task_id FROM stack_member m JOIN stack s ON s.id = m.stack_id
         WHERE m.task_id IN (SELECT value FROM json_each(?1))
           AND NOT EXISTS (SELECT 1 FROM task_event e WHERE e.task_id = s.carrier_task_id
                           AND e.kind IN ('done', 'canceled'))",
        ids,
        |_| Ok(()),
    )?;
    let stack_tasks: Vec<i64> = ids
        .iter()
        .copied()
        .filter(|id| flags.get(id).is_some_and(|f| f[0].is_stack))
        .collect();
    let mut stacks = crate::gate::load_facts_many(conn, &stack_tasks)?;
    // sr writes the event against the plan reviewer's attempt, which names the verdict.
    let mut converging = db::by_id(
        conn,
        "SELECT e.task_id, pv.event_id FROM task_event e
         JOIN plan_verdict pv ON pv.attempt_id = e.attempt_id
         WHERE e.task_id IN (SELECT value FROM json_each(?1)) AND e.kind = 'plan_review_converging'
         ORDER BY pv.event_id",
        ids,
        |r| r.get::<_, i64>(1),
    )?;
    let mut rated = load_ratings(conn, ids)?;
    let mut drops = db::by_id(
        conn,
        "SELECT task_id, event_id, key FROM decision_edit
         WHERE task_id IN (SELECT value FROM json_each(?1)) AND action = 'drop'
         ORDER BY event_id",
        ids,
        |r| Ok((r.get::<_, i64>(1)?, r.get::<_, String>(2)?)),
    )?;
    let mut decisions = load_decisions_many(conn, ids)?;
    let interrupted = crate::interrupt::open_many(conn, ids)?;

    let mut out = HashMap::new();
    for (&task, flags) in &flags {
        let flags = &flags[0];
        let mut attempts = attempts.remove(&task).unwrap_or_default();
        attempts.sort_by_key(|a| (a.start_event, a.id));
        let events = events.get(&task).map_or(&[][..], Vec::as_slice);
        let ids_of = |kind: &str| -> Vec<i64> {
            events
                .iter()
                .filter(|e| e.kind == kind)
                .map(|e| e.id)
                .collect()
        };
        let keeps: Vec<Keep> = events
            .iter()
            .filter(|e| e.kind == "decision_kept")
            .filter_map(|e| crate::supersede::kept_of(e.id, e.body.as_deref()))
            .map(|k| Keep {
                event_id: k.event_id,
                key: k.key,
            })
            .collect();
        let mut confirmations = drops.remove(&task).unwrap_or_default();
        confirmations.extend(keeps.iter().map(|k| (k.event_id, k.key.clone())));
        let stack = flags
            .is_stack
            .then(|| stacks.remove(&task).unwrap_or_default());
        // A design stack keeps counting only the failures after its last passed gate.
        let failure_floor = if stack.as_ref().is_some_and(|s| s.design.is_some()) {
            attempts
                .iter()
                .filter(|a| a.role == Role::Validator)
                .filter_map(|a| a.verdict.as_ref())
                .filter(|v| v.settles_ready())
                .map(|v| v.event_id)
                .max()
                .unwrap_or(0)
        } else {
            0
        };
        let mut facts = PipelineFacts {
            plan_converging: flags.plan_converging,
            converging: converging.remove(&task).unwrap_or_default(),
            ratings: rated.remove(&task).unwrap_or_default(),
            confirmations,
            keeps,
            failure_floor,
            design_check: flags.design_check,
            check_task: flags.check_task,
            rules: RoundRules::parse(&flags.rules),
            decisions: decisions.remove(&task).unwrap_or_default(),
            interrupted: interrupted.contains(&task),
            relayed: ids_of("plan_approval_relayed"),
            relay_failed: ids_of("plan_relay_failed"),
            plans: plans.remove(&task).unwrap_or_default(),
            attempts,
            last_override: ids_of("round_limit_override").into_iter().max(),
            head_moved: ids_of("head_moved"),
            max_failed_rounds: settings.max_failed_rounds,
            stacked: stacked.contains_key(&task),
            stack,
            findings_sent: ids_of("plan_findings_sent"),
            plan_review_max_rounds: settings.plan_review_max_rounds,
        };
        // After a failed gate nothing joins while a joined task is still being fixed.
        if gate_failed_at_top(&facts)
            && let Some(d) = facts.stack.as_mut().and_then(|s| s.design.as_mut())
            && !d.fixing.is_empty()
        {
            d.ready = false;
        }
        out.insert(task, facts);
    }
    Ok(out)
}

/// The commands of the reruns that the `met` rows of each design check of `checks` cite.
fn met_reruns(conn: &Connection, checks: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
    let rows = db::by_id(
        conn,
        "SELECT check_id, evidence FROM design_check_item
         WHERE check_id IN (SELECT value FROM json_each(?1)) AND status = 'met'
         ORDER BY check_id, n",
        checks,
        |r| r.get::<_, String>(1),
    )?;
    let cited: Vec<(i64, i64)> = rows
        .iter()
        .flat_map(|(check, evidence)| evidence.iter().map(|e| (*check, e)))
        .filter_map(|(check, e)| {
            let items = serde_json::from_str::<Vec<serde_json::Value>>(e).ok()?;
            Some(
                items
                    .into_iter()
                    .filter(|e| e["kind"] == "rerun")
                    .filter_map(move |e| Some((check, e["id"].as_i64()?))),
            )
        })
        .flatten()
        .collect();
    let commands = db::by_id(
        conn,
        "SELECT id, command FROM check_rerun WHERE id IN (SELECT value FROM json_each(?1))",
        &cited.iter().map(|c| c.1).collect::<Vec<_>>(),
        |r| r.get::<_, String>(1),
    )?;
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    for (check, id) in cited {
        let list = out.entry(check).or_default();
        if let Some(cmd) = commands.get(&id).map(|c| &c[0])
            && !list.contains(cmd)
        {
            list.push(cmd.clone());
        }
    }
    Ok(out)
}

/// Every review's decision ratings, oldest first.
fn load_ratings(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<Rating>>> {
    // Bodies are parsed only when some review rated a decision `superseded`.
    let any = db::by_id(
        conn,
        "SELECT task_id FROM verdict WHERE task_id IN (SELECT value FROM json_each(?1))
           AND role = 'reviewer' AND body LIKE '%\"superseded\"%'
         UNION SELECT task_id FROM plan_verdict
         WHERE task_id IN (SELECT value FROM json_each(?1)) AND body LIKE '%\"superseded\"%'",
        ids,
        |_| Ok(()),
    )?;
    let any: Vec<i64> = any.into_keys().collect();
    let bodies = db::by_id(
        conn,
        "SELECT task_id, event_id, body FROM verdict
         WHERE task_id IN (SELECT value FROM json_each(?1)) AND role = 'reviewer'
         UNION ALL SELECT task_id, event_id, body FROM plan_verdict
         WHERE task_id IN (SELECT value FROM json_each(?1))",
        &any,
        |r| Ok((r.get::<_, i64>(1)?, r.get::<_, String>(2)?)),
    )?;
    let mut out = HashMap::new();
    for (task, mut bodies) in bodies {
        bodies.sort_by_key(|(e, _)| *e);
        let mut ratings = Vec::new();
        for (event_id, body) in bodies {
            let Ok(report) = ReviewReport::from_stored(&body) else {
                continue;
            };
            ratings.extend(report.decisions.iter().map(|d| Rating {
                event_id,
                key: d.id.clone(),
                superseded: d.status == DecisionStatus::Superseded,
            }));
        }
        out.insert(task, ratings);
    }
    Ok(out)
}

/// The task's round decisions, oldest first.
pub fn load_decisions(conn: &Connection, task_id: i64) -> Result<Vec<RoundDecisionFacts>> {
    Ok(load_decisions_many(conn, &[task_id])?
        .remove(&task_id)
        .unwrap_or_default())
}

pub(crate) fn load_decisions_many(
    conn: &Connection,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<RoundDecisionFacts>>> {
    let rows = db::by_id(
        conn,
        "SELECT task_id, scope, decision, decided_by, failure_event_id, event_id
         FROM round_decision WHERE task_id IN (SELECT value FROM json_each(?1)) ORDER BY id",
        ids,
        |r| {
            Ok((
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        },
    )?;
    rows.into_iter()
        .map(|(task, rows)| {
            let decisions = rows
                .into_iter()
                .map(|(scope, choice, by, failure, event_id)| {
                    Ok(RoundDecisionFacts {
                        scope: Scope::parse(&scope).context("unknown round decision scope")?,
                        choice: RoundChoice::parse(&choice).context("unknown round decision")?,
                        by_user: by == "user",
                        failure,
                        event_id,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok((task, decisions))
        })
        .collect()
}

// ---- plan text ----------------------------------------------------------------------------

pub(crate) fn heading(line: &str) -> Option<(usize, &str)> {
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

pub(crate) fn is_fence(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("```") || t.starts_with("~~~")
}

/// `(indent, text after the marker)` for a `1.`, `1)`, `-`, `*` or `+` list item.
pub(crate) fn list_item(line: &str) -> Option<(usize, &str)> {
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

// ---- the submit-time check of VALIDATION steps -------------------------------------------

const NETWORK_CLIENTS: &[&str] = &[
    "curl", "wget", "http", "https", "xh", "nc", "ncat", "ssh", "scp",
];
const NETWORK_GIT_SUBCOMMANDS: &[&str] = &["clone", "fetch", "pull", "ls-remote"];
const LOOPBACK_HOSTS: &[&str] = &["localhost", "127.0.0.1", "[::1]"];
const SHELL_KEYWORDS: &[&str] = &[
    "do", "then", "else", "elif", "!", "{", "if", "while", "until",
];
const SHELL_WRAPPERS: &[&str] = &["env", "sudo", "time", "xargs", "timeout"];

/// Refuses the VALIDATION steps that pass a non-loopback URL to a network client or name
/// history relative to HEAD to `git`. Each step is `(number, text)`. It matches where text
/// appears in the step's shell code, so a `jq` or `grep` assertion on the same text passes.
/// The validator's own refusals stay the enforcement; this only saves a round trip.
pub fn check_steps(steps: &[(usize, &str)]) -> Result<()> {
    let mut found: Vec<String> = Vec::new();
    for (n, text) in steps {
        for piece in step_code(text) {
            for words in shell_commands(&piece) {
                for msg in command_violations(&words) {
                    let msg = format!("VALIDATION step {n} {msg}");
                    if !found.contains(&msg) {
                        found.push(msg);
                    }
                }
            }
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    bail!("{}", found.join("\n"))
}

fn command_violations(words: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let Some(at) = command_name_at(words) else {
        return out;
    };
    let (name, args) = (words[at].as_str(), &words[at + 1..]);
    if name == "git" {
        if let Some(a) = args
            .iter()
            .find(|a| a.contains("HEAD~") || a.contains("HEAD^"))
        {
            out.push(format!(
                "passes {} to git: a step may not name history relative to HEAD (`HEAD~N`, \
                 `HEAD^`); fix rounds add commits",
                clip(a)
            ));
        }
        if !git_subcommand(args).is_some_and(|s| NETWORK_GIT_SUBCOMMANDS.contains(&s)) {
            return out;
        }
    } else if !NETWORK_CLIENTS.contains(&name) {
        return out;
    }
    if let Some(url) = args.iter().find_map(|a| remote_url(a)) {
        out.push(format!(
            "passes {} to {name}: a step may not reach the network except to fetch \
             dependencies; the validator refuses it",
            clip(url)
        ));
    }
    out
}

fn clip(s: &str) -> String {
    match s.char_indices().nth(80) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_owned(),
    }
}

/// The index of the command's name, after keywords, `VAR=value` and wrappers.
fn command_name_at(words: &[String]) -> Option<usize> {
    let mut i = 0;
    while let Some(w) = words.get(i) {
        if SHELL_KEYWORDS.contains(&w.as_str()) || is_assignment(w) {
            i += 1;
        } else if SHELL_WRAPPERS.contains(&w.as_str()) {
            i += 1;
            while words
                .get(i)
                .is_some_and(|o| o.len() > 1 && o.starts_with('-'))
            {
                i += 1;
            }
            if w == "timeout" {
                i += 1;
            }
        } else {
            return Some(i);
        }
    }
    None
}

fn is_assignment(w: &str) -> bool {
    let Some((name, _)) = w.split_once('=') else {
        return false;
    };
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The first non-option word after `git`, skipping the value of `-C` and `-c`.
fn git_subcommand(args: &[String]) -> Option<&str> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-C" | "-c" => {
                it.next();
            }
            a if a.starts_with('-') => {}
            a => return Some(a),
        }
    }
    None
}

/// The first `http://` or `https://` URL in the word whose host is not loopback.
fn remote_url(word: &str) -> Option<&str> {
    let lower = word.to_ascii_lowercase();
    let mut from = 0;
    while let Some(off) = lower[from..].find("http") {
        let start = from + off;
        from = start + 4;
        let rest = &lower[start..];
        let Some(after) = rest
            .strip_prefix("https://")
            .or_else(|| rest.strip_prefix("http://"))
        else {
            continue;
        };
        let authority = after.split(['/', '?', '#']).next().unwrap_or("");
        let hostport = authority.rsplit('@').next().unwrap_or("");
        let host = if hostport.starts_with('[') {
            hostport.split_inclusive(']').next().unwrap_or("")
        } else {
            hostport.split(':').next().unwrap_or("")
        };
        if !LOOPBACK_HOSTS.contains(&host) {
            return Some(&word[start..]);
        }
    }
    None
}

/// The pieces of a step's Markdown that are code: fenced blocks and inline spans. A step with
/// no code is one piece, whole.
fn step_code(text: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut prose: Vec<&str> = Vec::new();
    let mut fence: Option<(char, usize, Vec<&str>)> = None;
    for line in text.lines() {
        let t = line.trim_start();
        if let Some((c, n, body)) = &mut fence {
            let close = t.chars().take_while(|x| x == c).count();
            if close >= *n && t[close..].trim().is_empty() {
                pieces.push(body.join("\n"));
                fence = None;
            } else {
                body.push(line);
            }
            continue;
        }
        if let Some(c) = t.chars().next().filter(|c| matches!(c, '`' | '~')) {
            let n = t.chars().take_while(|x| *x == c).count();
            if n >= 3 && !(c == '`' && t[n..].contains('`')) {
                spans_of(&prose.join("\n"), &mut pieces);
                prose.clear();
                fence = Some((c, n, Vec::new()));
                continue;
            }
        }
        prose.push(line);
    }
    if let Some((_, _, body)) = fence {
        pieces.push(body.join("\n"));
    }
    spans_of(&prose.join("\n"), &mut pieces);
    if pieces.is_empty() {
        pieces.push(text.to_owned());
    }
    pieces
}

/// Inline code spans of each blank-line-separated paragraph: a backtick run closed by the next
/// run of the same length. An unmatched run is text.
fn spans_of(prose: &str, out: &mut Vec<String>) {
    for para in prose.split("\n\n") {
        let b = para.as_bytes();
        let run_at = |i: usize| b[i..].iter().take_while(|c| **c == b'`').count();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'\\' {
                i += 2;
            } else if b[i] != b'`' {
                i += 1;
            } else {
                let n = run_at(i);
                let mut j = i + n;
                let mut closed = None;
                while j < b.len() {
                    if b[j] == b'`' {
                        let m = run_at(j);
                        if m == n {
                            closed = Some(j);
                            break;
                        }
                        j += m;
                    } else {
                        j += 1;
                    }
                }
                match closed {
                    Some(j) => {
                        out.push(para[i + n..j].to_owned());
                        i = j + n;
                    }
                    None => i += n,
                }
            }
        }
    }
}

/// Where a lexed command list stops: the end of the text, the `)` that closes a `$(` inside
/// double quotes, or the backtick that closes a command substitution inside them.
#[derive(Clone, Copy, PartialEq)]
enum Stop {
    Eof,
    Paren,
    Tick,
}

#[derive(Default)]
struct Lexer {
    chars: Vec<char>,
    at: usize,
    word: String,
    in_word: bool,
    cur: Vec<String>,
    cmds: Vec<Vec<String>>,
}

/// The simple commands in shell text, as lists of words with quotes removed.
fn shell_commands(text: &str) -> Vec<Vec<String>> {
    let mut lx = Lexer {
        chars: text.chars().collect(),
        ..Lexer::default()
    };
    lx.run(Stop::Eof);
    lx.end_command();
    lx.cmds
}

impl Lexer {
    fn end_word(&mut self) {
        if self.in_word {
            self.cur.push(std::mem::take(&mut self.word));
            self.in_word = false;
        }
    }

    fn end_command(&mut self) {
        self.end_word();
        if !self.cur.is_empty() {
            self.cmds.push(std::mem::take(&mut self.cur));
        }
    }

    fn push(&mut self, c: char) {
        self.word.push(c);
        self.in_word = true;
    }

    fn peek(&self, k: usize) -> Option<char> {
        self.chars.get(self.at + k).copied()
    }

    fn run(&mut self, stop: Stop) {
        let mut depth = 0usize;
        while let Some(c) = self.peek(0) {
            self.at += 1;
            match c {
                '\\' => match self.peek(0) {
                    Some('\n') => self.at += 1,
                    Some(n) => {
                        self.at += 1;
                        self.push(n);
                    }
                    None => {}
                },
                '\'' => {
                    self.in_word = true;
                    while let Some(n) = self.peek(0) {
                        self.at += 1;
                        if n == '\'' {
                            break;
                        }
                        self.word.push(n);
                    }
                }
                '"' => self.double_quoted(),
                ' ' | '\t' | '\r' => self.end_word(),
                '`' => {
                    self.end_command();
                    if stop == Stop::Tick {
                        return;
                    }
                }
                '(' => {
                    self.end_command();
                    depth += 1;
                }
                ')' => {
                    self.end_command();
                    if stop == Stop::Paren && depth == 0 {
                        return;
                    }
                    depth = depth.saturating_sub(1);
                }
                // `2>&1` and `&>file` are redirections, not a separator.
                '&' if self.at >= 2 && matches!(self.chars[self.at - 2], '<' | '>')
                    || self.peek(0) == Some('>') =>
                {
                    self.push(c);
                }
                '\n' | '|' | ';' | '&' => self.end_command(),
                _ => self.push(c),
            }
        }
    }

    /// Lexes a substitution inside double quotes as its own commands, then resumes the word and
    /// command around it.
    fn substitution(&mut self, stop: Stop) {
        let word = std::mem::take(&mut self.word);
        let cur = std::mem::take(&mut self.cur);
        self.in_word = false;
        self.run(stop);
        self.end_command();
        self.word = word;
        self.cur = cur;
        self.in_word = true;
    }

    fn double_quoted(&mut self) {
        self.in_word = true;
        while let Some(c) = self.peek(0) {
            self.at += 1;
            match c {
                '"' => return,
                '\\' => match self.peek(0) {
                    Some('\n') => self.at += 1,
                    Some(n @ ('$' | '`' | '"' | '\\')) => {
                        self.at += 1;
                        self.word.push(n);
                    }
                    _ => self.word.push('\\'),
                },
                '$' if self.peek(0) == Some('(') => {
                    self.at += 1;
                    self.substitution(Stop::Paren);
                }
                '`' => self.substitution(Stop::Tick),
                _ => self.word.push(c),
            }
        }
    }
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
    /// The "done" item this finding reports as missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<i64>,
    /// A plan review's label: this finding is a false claim about the code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub false_claim: Option<bool>,
    /// A plan review's label: this finding is a test that proves nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_proves_nothing: Option<bool>,
}

/// How the work stands against one of the user's decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    Kept,
    Contradicted,
    NotAddressed,
    /// A later decision, or the approved design, replaces it; the Director confirms.
    Superseded,
}

/// What is left of a `superseded` decision once the later one has replaced its words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestStatus {
    Kept,
    Contradicted,
    NotAddressed,
    #[serde(rename = "none")]
    Nothing,
}

impl RestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RestStatus::Kept => "kept",
            RestStatus::Contradicted => "contradicted",
            RestStatus::NotAddressed => "not_addressed",
            RestStatus::Nothing => "none",
        }
    }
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
    /// A `superseded` row only: the key of the later decision, or `design`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// A `superseded` row only: the later decision's words that replace the old one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    /// A `superseded` row only: the old entry's words that the later decision replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<String>,
    /// A `superseded` row only: what is left of the old entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest: Option<RestStatus>,
}

/// A plan reviewer's answer to one interrupt rule.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptRow {
    pub rule: crate::interrupt::Rule,
    pub applies: bool,
    pub why: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoneStatus {
    Covered,
    Missing,
}

/// Whether the plan covers one of the design's "done" items.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoneRow {
    pub item: i64,
    pub status: DoneStatus,
    pub evidence: String,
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
    /// One row per interrupt rule; only a plan review of an `auto` task carries them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interrupts: Vec<InterruptRow>,
    /// One row per "done" item the task covers; as `interrupts`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub done_items: Vec<DoneRow>,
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

    /// `3 kept, 1 contradicted, 0 not_addressed`; `1 superseded` sits before `not_addressed`
    /// when there is one.
    pub fn decisions_line(&self) -> String {
        let n = |s: DecisionStatus| self.decisions.iter().filter(|d| d.status == s).count();
        let superseded = match n(DecisionStatus::Superseded) {
            0 => String::new(),
            k => format!("{k} superseded, "),
        };
        format!(
            "{} kept, {} contradicted, {superseded}{} not_addressed",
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
    /// The validator's constraints forbid running the step (network, push, secrets); it says
    /// nothing about the code.
    Refused,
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

impl StepResult {
    /// Whether the validator did not run the step because its constraints forbid it: a
    /// `refused` result, or a `fail` whose evidence starts `refused:` (the form validators used
    /// before `refused` existed).
    pub fn is_refused(&self) -> bool {
        self.result == StepOutcome::Refused
            || (self.result == StepOutcome::Fail
                && self.evidence.trim_start().starts_with("refused:"))
    }
}

impl ValidationReport {
    pub fn pass(&self) -> bool {
        self.steps.iter().all(|s| s.result == StepOutcome::Pass)
    }

    /// Steps that did not pass and are not `step_invalid`: `fail` and `refused`, so every
    /// reader of `failed_steps` keeps its meaning.
    pub fn failed(&self) -> usize {
        self.count(StepOutcome::Fail) + self.count(StepOutcome::Refused)
    }

    pub fn refused(&self) -> usize {
        self.count(StepOutcome::Refused)
    }

    /// The numbers of the steps that did not pass, in order.
    pub fn non_pass_steps(&self) -> Vec<usize> {
        self.steps
            .iter()
            .filter(|s| s.result != StepOutcome::Pass)
            .map(|s| s.step)
            .collect()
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

/// Refuses a plan review where a finding lacks either mark. Reads no severity and changes
/// nothing, so the marks never touch the verdict.
pub fn check_marks(r: &ReviewReport) -> Result<()> {
    for (i, f) in r.findings.iter().enumerate() {
        if f.false_claim.is_none() || f.test_proves_nothing.is_none() {
            bail!(
                "finding {} lacks a mark. Every finding needs `false_claim` and \
                 `test_proves_nothing`. Each is true or false. Add both and submit again.",
                i + 1
            );
        }
    }
    Ok(())
}

/// Checks a review's interrupt and "done" rows. `items` is `None` for every review but a plan
/// review of an `auto` task, which answers each rule and each covered item exactly once.
pub fn check_plan_rows(r: &ReviewReport, items: Option<&[i64]>) -> Result<()> {
    use crate::interrupt::Rule;
    let Some(items) = items else {
        if !r.interrupts.is_empty()
            || !r.done_items.is_empty()
            || r.findings.iter().any(|f| f.item.is_some())
        {
            bail!(
                "only a plan review of an `auto` task carries `interrupts`, `done_items` or a \
                 finding's `item`"
            );
        }
        return Ok(());
    };
    let short = |what: &str, text: &str| -> Result<()> {
        if text.trim().is_empty() {
            bail!("{what} is empty");
        }
        if text.chars().count() > MAX_DECISION_EVIDENCE_CHARS {
            bail!("{what} is over {MAX_DECISION_EVIDENCE_CHARS} characters");
        }
        Ok(())
    };
    for rule in Rule::ALL {
        let n = r.interrupts.iter().filter(|i| i.rule == rule).count();
        if n != 1 {
            bail!(
                "`interrupts` needs exactly one row for the `{}` rule ({n} sent)",
                rule.as_str()
            );
        }
    }
    for i in &r.interrupts {
        short(&format!("the `{}` row's why", i.rule.as_str()), &i.why)?;
    }
    for n in items {
        let count = r.done_items.iter().filter(|d| d.item == *n).count();
        if count != 1 {
            bail!("`done_items` needs exactly one row for item {n} ({count} sent)");
        }
    }
    for d in &r.done_items {
        if !items.contains(&d.item) {
            bail!("item {} is not one this task covers", d.item);
        }
        short(&format!("item {}'s evidence", d.item), &d.evidence)?;
        let named = r
            .findings
            .iter()
            .any(|f| f.item == Some(d.item) && f.severity == Severity::Blocker);
        if d.status == DoneStatus::Missing && !named {
            bail!(
                "item {} is missing: add a blocker finding with \"item\":{}",
                d.item,
                d.item
            );
        }
    }
    let missing = |n: i64| {
        r.done_items
            .iter()
            .any(|d| d.item == n && d.status == DoneStatus::Missing)
    };
    if let Some(n) = r
        .findings
        .iter()
        .filter_map(|f| f.item)
        .find(|n| !missing(*n))
    {
        bail!("a finding names item {n}, which no `done_items` row reports missing");
    }
    Ok(())
}

/// Longest `evidence` a decision row may carry.
pub const MAX_DECISION_EVIDENCE_CHARS: usize = 500;

/// What a `superseded` row may cite, and what the task already decided about the log.
pub struct DecisionContext<'a> {
    /// The decisions the review attempt was given.
    pub entries: &'a [crate::decisions::SnapDecision],
    /// The pinned approved design's text and approval time; `None` when the task has none, or
    /// its design is a request, which has no approval to cite.
    pub design: Option<(&'a str, &'a str)>,
    /// Keys the Director kept at a hold: a later review may not call them superseded again.
    pub kept: &'a [String],
}

/// Checks a review's decision rows against the keys of its log: none without a log; with one,
/// a row per key, a matching blocker per `contradicted` row, no finding naming another key. A
/// `superseded` row is refused here: it can only be verified against a `DecisionContext`.
pub fn check_decision_rows(r: &ReviewReport, keys: Option<&[String]>) -> Result<()> {
    check_rows(r, keys.unwrap_or_default(), None)
}

/// As `check_decision_rows`, and a `superseded` row is verified against `ctx`.
pub fn check_decision_rows_in(r: &ReviewReport, ctx: Option<&DecisionContext<'_>>) -> Result<()> {
    let keys: Vec<String> = ctx
        .map(|c| c.entries.iter().map(|e| e.key.clone()).collect())
        .unwrap_or_default();
    check_rows(r, &keys, ctx)
}

/// The length rule of a quote (D-24): 20 to 500 characters, or all of a shorter source.
fn quote_len_ok(needle: &str, source: &str) -> bool {
    (20..=500).contains(&needle.chars().count())
        || (source.chars().count() < 20 && needle == source)
}

/// Checks that `field` (`quote` or `replaced`) is an exact, long enough substring of `source`.
fn check_words(key: &str, field: &str, words: &str, source: &str, whose: &str) -> Result<()> {
    let (words, source) = (collapse_ws(words), collapse_ws(source));
    if words.is_empty() || !source.contains(&words) {
        bail!("decision {key}: `{field}` is not an exact substring of {whose}");
    }
    if !quote_len_ok(&words, &source) {
        bail!(
            "decision {key}: `{field}` must be 20 to 500 characters (all of {whose} when it is \
             shorter)"
        );
    }
    Ok(())
}

/// Verifies one `superseded` row: the cited key or design, the order of times, both quotes, and
/// the `follow_up` finding that reports it.
fn check_superseded(
    row: &DecisionRow,
    r: &ReviewReport,
    ctx: Option<&DecisionContext<'_>>,
) -> Result<()> {
    let key = &row.id;
    let Some(ctx) = ctx else {
        bail!("decision {key} is superseded, which cannot be verified without a decision log");
    };
    let (Some(by), Some(quote), Some(replaced), Some(rest)) =
        (&row.superseded_by, &row.quote, &row.replaced, row.rest)
    else {
        bail!(
            "decision {key} is superseded, so `superseded_by`, `quote`, `replaced` and `rest` are \
             all required"
        );
    };
    if ctx.kept.contains(key) {
        bail!("decision {key} was kept by the Director; judge it kept or contradicted");
    }
    let old = ctx
        .entries
        .iter()
        .find(|e| &e.key == key)
        .with_context(|| format!("decision {key} is not in the decision log"))?;
    if by == key {
        bail!("decision {key} cannot be superseded by itself");
    }
    let (later_at, later_text, whose) = if by == "design" {
        let Some((text, at)) = ctx.design else {
            bail!(
                "decision {key}: `design` cannot be cited: this task has no pinned approved \
                 design (a request design has no approval)"
            );
        };
        (at, text, "the pinned design")
    } else {
        let Some(e) = ctx.entries.iter().find(|e| &e.key == by) else {
            bail!(
                "decision {key}: `superseded_by` {by:?} is not a key in the decision log; the \
                 keys are: {}",
                ctx.entries
                    .iter()
                    .map(|e| e.key.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        };
        (e.at.as_str(), e.quote.as_str(), "the later decision")
    };
    match (
        crate::decisions::parse_utc(later_at),
        crate::decisions::parse_utc(&old.at),
    ) {
        (Some(later), Some(earlier)) if later > earlier => {}
        (Some(_), Some(_)) => {
            bail!(
                "decision {key}: {by} is not later than it ({later_at} against {})",
                old.at
            )
        }
        _ => bail!("decision {key}: the times of {key} and {by} cannot be compared"),
    }
    check_words(key, "quote", quote, later_text, whose)?;
    check_words(
        key,
        "replaced",
        replaced,
        &old.quote,
        "the superseded decision",
    )?;
    let reports = r
        .findings
        .iter()
        .filter(|f| {
            f.severity == Severity::FollowUp
                && f.area == Area::Brief
                && f.decision.as_deref() == Some(key.as_str())
        })
        .count();
    if reports != 1 {
        bail!(
            "decision {key} is superseded, so exactly one `follow_up` finding with \
             \"area\":\"brief\" and \"decision\":\"{key}\" is required ({reports} found)"
        );
    }
    let blocked = blocker_names(r, key);
    if rest == RestStatus::Contradicted && !blocked {
        bail!(
            "decision {key} is contradicted in what is left of it, so a `blocker` finding with \
             \"decision\":\"{key}\" is required"
        );
    }
    if rest != RestStatus::Contradicted && blocked {
        bail!(
            "decision {key}: a `blocker` may name it only when `rest` is `contradicted`; this \
             row says `{}`",
            rest.as_str()
        );
    }
    Ok(())
}

fn blocker_names(r: &ReviewReport, key: &str) -> bool {
    r.findings
        .iter()
        .any(|f| f.severity == Severity::Blocker && f.decision.as_deref() == Some(key))
}

fn check_rows(r: &ReviewReport, keys: &[String], ctx: Option<&DecisionContext<'_>>) -> Result<()> {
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
        if row.status != DecisionStatus::Superseded
            && (row.superseded_by.is_some()
                || row.quote.is_some()
                || row.replaced.is_some()
                || row.rest.is_some())
        {
            bail!(
                "decision {}: `superseded_by`, `quote`, `replaced` and `rest` belong on a \
                 `superseded` row only",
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
    for row in &r.decisions {
        match row.status {
            DecisionStatus::Contradicted if !blocker_names(r, &row.id) => bail!(
                "decision {} is contradicted, so a `blocker` finding with \"decision\":\"{}\" is required",
                row.id,
                row.id
            ),
            DecisionStatus::Superseded => check_superseded(row, r, ctx)?,
            _ => {}
        }
    }
    Ok(())
}

pub fn parse_validation(raw: &str, step_count: usize) -> Result<ValidationReport> {
    check_size(raw)?;
    let r: ValidationReport = serde_json::from_str(raw).map_err(|e| {
        anyhow::anyhow!(
            "not a validation report ({e}); want {{\"steps\":[{{\"step\":1,\"result\":\"pass|fail|step_invalid|refused\",\"evidence\":\"...\",\"observed\":\"... (step_invalid only, optional)\"}}]}}"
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
        if s.result == StepOutcome::Refused && s.evidence.trim().is_empty() {
            bail!(
                "step {} is refused and needs evidence: name the constraint that forbids running it",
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

// ---- adjudication (D-26) ------------------------------------------------------------------

pub const MAX_WHY_BYTES: usize = 1024;
pub const MAX_NEW_STEP_BYTES: usize = 4 * 1024;
/// Shortest `plan_fact` quote, in characters after collapsing whitespace.
pub const MIN_PLAN_FACT_CHARS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RulingKind {
    /// The change caused the failure; it goes to the builder.
    Real,
    /// The step failed for a reason other than the change.
    NotReal,
    /// The adjudicator cannot tell; it goes to the user.
    Unsure,
}

impl RulingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RulingKind::Real => "real",
            RulingKind::NotReal => "not_real",
            RulingKind::Unsure => "unsure",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    GateCannotRun,
    FailsAtBase,
    StepWrong,
    ExternalChange,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::GateCannotRun => "gate_cannot_run",
            Reason::FailsAtBase => "fails_at_base",
            Reason::StepWrong => "step_wrong",
            Reason::ExternalChange => "external_change",
        }
    }

    pub fn parse(s: &str) -> Option<Reason> {
        [
            Reason::GateCannotRun,
            Reason::FailsAtBase,
            Reason::StepWrong,
            Reason::ExternalChange,
        ]
        .into_iter()
        .find(|r| r.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// The step stops blocking the gate.
    Waive,
    /// The corrected step replaces it in an automatic VALIDATION amendment.
    Fix,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Waive => "waive",
            Action::Fix => "fix",
        }
    }

    pub fn parse(s: &str) -> Option<Action> {
        match s {
            "waive" => Some(Action::Waive),
            "fix" => Some(Action::Fix),
            _ => None,
        }
    }
}

/// One thing a `not_real` ruling rests on; sr checks each against its own records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Evidence {
    /// Two reruns of the step in this attempt: `base` at the pinned base, `head` at HEAD.
    Rerun { base: i64, head: i64 },
    /// The validator refused the step.
    Refused,
    /// A quote from the plan that the step contradicts.
    PlanFact { quote: String },
}

impl Evidence {
    pub fn kind(&self) -> &'static str {
        match self {
            Evidence::Rerun { .. } => "rerun",
            Evidence::Refused => "refused",
            Evidence::PlanFact { .. } => "plan_fact",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ruling {
    pub step: usize,
    pub ruling: RulingKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<Action>,
    #[serde(default)]
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assertion_old: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assertion_new: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_check: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdjudicationReport {
    pub rulings: Vec<Ruling>,
}

impl AdjudicationReport {
    pub fn count(&self, kind: RulingKind) -> usize {
        self.rulings.iter().filter(|r| r.ruling == kind).count()
    }

    pub fn with_action(&self, action: Action) -> usize {
        self.rulings
            .iter()
            .filter(|r| r.ruling == RulingKind::NotReal && r.action == Some(action))
            .count()
    }

    /// The rulings whose action is `fix`.
    pub fn fixes(&self) -> Vec<&Ruling> {
        self.rulings
            .iter()
            .filter(|r| r.ruling == RulingKind::NotReal && r.action == Some(Action::Fix))
            .collect()
    }
}

/// A rerun `sr adjudicate exec` recorded for the attempt being checked.
#[derive(Debug, Clone)]
pub struct RerunRef {
    pub id: i64,
    pub step: usize,
    pub head: bool,
    pub command: String,
    pub exit_status: Option<i64>,
    pub timed_out: bool,
}

/// What a submitted adjudication is checked against.
pub struct AdjudicationInput<'a> {
    /// The VALIDATION steps of the gate verdict's revision.
    pub steps: &'a [String],
    /// The non-pass steps that need a ruling: not passed, not carried forward.
    pub open: &'a [usize],
    /// The steps the validator reported `refused`.
    pub refused: &'a [usize],
    /// The reruns recorded for this attempt.
    pub reruns: &'a [RerunRef],
    /// The full plan text of the gate verdict's revision.
    pub plan_body: &'a str,
    /// Automatic amendments the chain may still take.
    pub amendments_left: usize,
}

/// `s` with every run of whitespace collapsed to one space.
pub fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What a step may name as a command: the whole step, its code spans and its fenced lines.
pub(crate) fn step_commands(step: &str) -> Vec<String> {
    let mut out = vec![step.to_owned()];
    let mut fence: Option<Vec<&str>> = None;
    for line in step.lines() {
        let line = line.trim();
        if line.starts_with("```") {
            match fence.take() {
                Some(block) => out.push(block.join("\n")),
                None => fence = Some(Vec::new()),
            }
        } else if let Some(block) = &mut fence {
            let line = line.strip_prefix("$ ").unwrap_or(line);
            block.push(line);
            out.push(line.to_owned());
        } else {
            out.extend(line.split('`').skip(1).step_by(2).map(str::to_owned));
        }
    }
    out.iter()
        .map(|c| collapse_ws(c))
        .filter(|c| !c.is_empty())
        .collect()
}

/// The forms a stored rerun command is compared in: its text, and the script of an `sh -c
/// '<script>'` that `rerun::command_text` quoted.
pub(crate) fn rerun_forms(command: &str) -> Vec<String> {
    let mut forms = vec![collapse_ws(command)];
    let words: Vec<&str> = command.splitn(3, ' ').collect();
    if let [shell, "-c", rest] = words[..]
        && shell.ends_with("sh")
        && let Some(quoted) = rest.strip_prefix('\'').and_then(|r| r.strip_suffix('\''))
    {
        forms.push(collapse_ws(&quoted.replace("'\\''", "'")));
    }
    forms
}

fn nonempty(s: &Option<String>) -> bool {
    s.as_deref().is_some_and(|s| !s.trim().is_empty())
}

pub fn parse_adjudication(raw: &str, inp: &AdjudicationInput<'_>) -> Result<AdjudicationReport> {
    check_size(raw)?;
    let mut r: AdjudicationReport = serde_json::from_str(raw).map_err(|e| {
        anyhow::anyhow!(
            "not an adjudication ({e}); want {{\"rulings\":[{{\"step\":3,\"ruling\":\"real|not_real|unsure\",\
             \"reason\":\"gate_cannot_run|fails_at_base|step_wrong|external_change\",\"action\":\"waive|fix\",\
             \"evidence\":[{{\"kind\":\"rerun\",\"base\":12,\"head\":13}},{{\"kind\":\"refused\"}},\
             {{\"kind\":\"plan_fact\",\"quote\":\"...\"}}],\"why\":\"...\",\"new_step\":\"...\",\
             \"assertion_old\":\"...\",\"assertion_new\":\"...\",\"fix_check\":14}}]}}; reason, action and \
             evidence are for not_real, and the last four fields for a fix"
        )
    })?;
    let mut seen: Vec<usize> = Vec::new();
    for ruling in &r.rulings {
        let n = ruling.step;
        if !inp.open.contains(&n) {
            bail!(
                "step {n} is not one of the steps to rule on ({}); each non-pass step that was not \
                 carried forward gets exactly one ruling",
                join_steps(inp.open)
            );
        }
        if seen.contains(&n) {
            bail!("step {n} has more than one ruling");
        }
        seen.push(n);
        check_ruling(ruling, inp)?;
    }
    let missing: Vec<usize> = inp
        .open
        .iter()
        .copied()
        .filter(|n| !seen.contains(n))
        .collect();
    if !missing.is_empty() {
        bail!("no ruling for step(s) {}", join_steps(&missing));
    }
    if !r.fixes().is_empty() && inp.amendments_left == 0 {
        bail!(
            "this plan chain has no automatic amendments left, so step(s) {} cannot be fixed: \
             rule them `unsure` or waive them",
            join_steps(&r.fixes().iter().map(|f| f.step).collect::<Vec<_>>())
        );
    }
    r.rulings.sort_by_key(|x| x.step);
    Ok(r)
}

fn join_steps(steps: &[usize]) -> String {
    steps
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn check_ruling(r: &Ruling, inp: &AdjudicationInput<'_>) -> Result<()> {
    let n = r.step;
    if r.why.len() > MAX_WHY_BYTES {
        bail!(
            "step {n}: `why` is {} bytes; the limit is {MAX_WHY_BYTES}",
            r.why.len()
        );
    }
    if r.ruling != RulingKind::Real && r.why.trim().is_empty() {
        bail!("step {n}: `why` is empty; say what the ruling rests on");
    }
    if r.ruling != RulingKind::NotReal {
        if r.reason.is_some() || r.action.is_some() || !r.evidence.is_empty() {
            bail!("step {n}: `reason`, `action` and `evidence` are only for a not_real ruling");
        }
        if r.new_step.is_some()
            || r.assertion_old.is_some()
            || r.assertion_new.is_some()
            || r.fix_check.is_some()
        {
            bail!(
                "step {n}: new_step, assertion_old, assertion_new and fix_check are only for a not_real fix"
            );
        }
        return Ok(());
    }
    let (Some(reason), Some(action)) = (r.reason, r.action) else {
        bail!("step {n}: a not_real ruling needs a `reason` and an `action`");
    };
    if r.evidence.is_empty() {
        bail!(
            "step {n}: not_real with no evidence; rule it `unsure` unless a rerun, a refusal or a \
             plan fact backs it"
        );
    }
    let text = inp.steps.get(n - 1).map_or("", String::as_str);
    let mut kinds: Vec<&str> = Vec::new();
    let mut differing_pair = false;
    let mut equal_failing_pair = false;
    for e in &r.evidence {
        kinds.push(e.kind());
        match e {
            Evidence::Refused => {
                if !inp.refused.contains(&n) {
                    bail!(
                        "step {n}: the validator did not refuse this step, so `refused` is not evidence; rule it `unsure`"
                    );
                }
            }
            Evidence::PlanFact { quote } => {
                let q = collapse_ws(quote);
                if q.chars().count() < MIN_PLAN_FACT_CHARS {
                    bail!(
                        "step {n}: a plan_fact quote is at least {MIN_PLAN_FACT_CHARS} characters; rule it `unsure` without one"
                    );
                }
                if !collapse_ws(inp.plan_body).contains(&q) {
                    bail!(
                        "step {n}: the plan_fact quote is not in the plan text; quote it exactly, or rule it `unsure`"
                    );
                }
                if collapse_ws(text).contains(&q) {
                    bail!(
                        "step {n}: the plan_fact quote comes from the step itself, which is not a plan fact; rule it `unsure`"
                    );
                }
            }
            Evidence::Rerun { base, head } => {
                let find = |id: i64, want_head: bool| -> Result<&RerunRef> {
                    inp.reruns
                        .iter()
                        .find(|x| x.id == id && x.step == n && x.head == want_head)
                        .with_context(|| {
                            format!(
                                "step {n}: rerun {id} is not this attempt's rerun of step {n} at {}",
                                if want_head { "head" } else { "base" }
                            )
                        })
                };
                let (b, h) = (find(*base, false)?, find(*head, true)?);
                if b.command != h.command {
                    bail!(
                        "step {n}: reruns {base} and {head} ran different commands; a pair runs the same one"
                    );
                }
                if b.timed_out || h.timed_out {
                    bail!(
                        "step {n}: a timed-out rerun is evidence for neither side; rerun it with a larger --timeout, or rule it `unsure`"
                    );
                }
                if b.exit_status == h.exit_status {
                    if b.exit_status.is_some_and(|c| c != 0) {
                        equal_failing_pair = true;
                    }
                } else {
                    differing_pair = true;
                }
            }
        }
    }
    let has = |k: &str| kinds.contains(&k);
    match reason {
        Reason::GateCannotRun if !(has("refused") || has("plan_fact")) => bail!(
            "step {n}: gate_cannot_run rests on a `refused` or a `plan_fact`; rule it `unsure`"
        ),
        Reason::FailsAtBase | Reason::ExternalChange if !equal_failing_pair || differing_pair => {
            bail!(
                "step {n}: {} needs a rerun pair that fails with the same exit status at the base and at HEAD; rule it `unsure`",
                reason.as_str()
            )
        }
        Reason::StepWrong if !(has("plan_fact") || has("rerun")) => {
            bail!("step {n}: step_wrong rests on a `plan_fact` or a rerun; rule it `unsure`")
        }
        _ => {}
    }
    if differing_pair && !(has("refused") || has("plan_fact")) {
        bail!(
            "step {n}: the step passes at the base and fails at HEAD, so the change caused it; a \
             rerun pair alone cannot waive it. Cite a `refused` or a `plan_fact`, or rule it `real`"
        );
    }
    if reason == Reason::ExternalChange && action != Action::Waive {
        bail!("step {n}: an external_change cannot be fixed in this repo; its action is `waive`");
    }
    if action == Action::Waive {
        if r.new_step.is_some()
            || r.assertion_old.is_some()
            || r.assertion_new.is_some()
            || r.fix_check.is_some()
        {
            bail!(
                "step {n}: new_step, assertion_old, assertion_new and fix_check are only for a fix"
            );
        }
        return Ok(());
    }
    check_fix(r, text, inp)
}

fn check_fix(r: &Ruling, text: &str, inp: &AdjudicationInput<'_>) -> Result<()> {
    let n = r.step;
    let (Some(new), true, true) = (
        r.new_step.as_deref(),
        nonempty(&r.assertion_old),
        nonempty(&r.assertion_new),
    ) else {
        bail!(
            "step {n}: a fix needs new_step, assertion_old and assertion_new; a replacement that drops the assertion is a `waive`, with `why` saying what is no longer checked"
        );
    };
    if new.len() > MAX_NEW_STEP_BYTES {
        bail!(
            "step {n}: new_step is {} bytes; the limit is {MAX_NEW_STEP_BYTES}",
            new.len()
        );
    }
    if new.trim_end() == text.trim_end() {
        bail!("step {n}: new_step is the old text; there is nothing to fix");
    }
    if !text.contains(r.assertion_old.as_deref().unwrap_or_default()) {
        bail!("step {n}: assertion_old is not a substring of the old step");
    }
    if !new.contains(r.assertion_new.as_deref().unwrap_or_default()) {
        bail!("step {n}: assertion_new is not a substring of new_step");
    }
    let id = r.fix_check.with_context(|| {
        format!(
            "step {n}: a fix needs `fix_check`: this attempt's rerun of the corrected step at head"
        )
    })?;
    let check = inp
        .reruns
        .iter()
        .find(|x| x.id == id && x.step == n && x.head)
        .with_context(|| {
            format!("step {n}: fix_check {id} is not this attempt's rerun of step {n} at head")
        })?;
    if check.timed_out || check.exit_status.is_none() {
        bail!("step {n}: fix_check {id} did not finish; rerun the corrected step at head");
    }
    Ok(())
}

/// Where each step of a VALIDATION section sits: `[start, end)` covers its lines up to its last
/// non-blank one, and `text_at` is where the first line's text begins after the list marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StepSpan {
    start: usize,
    text_at: usize,
    end: usize,
}

/// The spans of the steps `validation_steps` lists, in order, by the same rules as
/// `parse_section`.
fn step_spans(section: &str) -> Vec<StepSpan> {
    struct Cur {
        start: usize,
        text_at: usize,
        last: usize,
        lines: Vec<String>,
    }
    fn finish(cur: Option<Cur>, out: &mut Vec<StepSpan>) {
        if let Some(c) = cur
            && !c.lines.join("\n").trim_end().is_empty()
        {
            out.push(StepSpan {
                start: c.start,
                text_at: c.text_at,
                end: c.last,
            });
        }
    }
    let mut out = Vec::new();
    let mut cur: Option<Cur> = None;
    let mut base_indent: Option<usize> = None;
    let mut fenced = false;
    let mut offset = 0;
    for raw in section.split_inclusive('\n') {
        let l = bare(raw);
        let end = offset + raw.len();
        let item = if is_fence(l) {
            fenced = !fenced;
            None
        } else if !fenced
            && let Some((indent, text)) = list_item(l)
            && base_indent.is_none_or(|b| indent <= b)
        {
            base_indent.get_or_insert(indent);
            Some(text)
        } else {
            None
        };
        match item {
            Some(text) => {
                finish(cur.take(), &mut out);
                cur = Some(Cur {
                    start: offset,
                    text_at: offset + (l.len() - text.len()),
                    last: end,
                    lines: vec![text.to_owned()],
                });
            }
            None => {
                if let Some(c) = cur.as_mut() {
                    c.lines.push(l.to_owned());
                    if !l.trim().is_empty() {
                        c.last = end;
                    }
                }
            }
        }
        offset = end;
    }
    finish(cur, &mut out);
    out
}

/// The plan with each `(step number, new text)` replacing that VALIDATION step's lines in place
/// and every other byte as it was. The list marker and line endings of each step stay. It
/// refuses unless the result lists the same steps with only those changed.
pub fn replace_steps(parent: &str, replacements: &[(usize, String)]) -> Result<String> {
    let span = validation_span(parent)?;
    let section = span.section(parent);
    let spans = step_spans(section);
    let old_steps = validation_steps(parent)?;
    if spans.len() != old_steps.len() {
        bail!("internal: the VALIDATION steps could not be located");
    }
    let mut ordered: Vec<&(usize, String)> = replacements.iter().collect();
    ordered.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
    ordered.dedup_by_key(|(n, _)| *n);
    if ordered.len() != replacements.len() {
        bail!("a step is replaced twice");
    }
    let mut new_section = section.to_owned();
    for (n, text) in ordered {
        let Some(sp) = n.checked_sub(1).and_then(|i| spans.get(i)) else {
            bail!(
                "step {n} is not one of the plan's steps 1..={}",
                spans.len()
            );
        };
        let old = &section[sp.start..sp.end];
        let eol = if old.contains("\r\n") { "\r\n" } else { "\n" };
        let tail = if old.ends_with("\r\n") {
            "\r\n"
        } else if old.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let body = text.trim_end().lines().collect::<Vec<_>>().join(eol);
        new_section.replace_range(sp.text_at..sp.end, &format!("{body}{tail}"));
    }
    let body = splice_validation(parent, &new_section)?;
    let new_steps = validation_steps(&body)?;
    let mut want = old_steps;
    for (n, text) in replacements {
        want[n - 1] = text.trim_end().to_owned();
    }
    if new_steps != want {
        bail!(
            "the corrected text does not parse back as the same steps with only the ruled ones \
             changed (a line that starts a list item, or a code fence, splits or merges steps)"
        );
    }
    Ok(body)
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
            adjudication: None,
            plan_only: false,
            plan_id: None,
            head_sha: None,
            plan_verdict: None,
            check: None,
            decides: None,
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
            adjudication: None,
            plan_only: false,
            plan_id: None,
            head_sha: None,
            plan_verdict: None,
            check: None,
            decides: None,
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
            review_required: false,
            auto: false,
            steps: Vec::new(),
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

    fn reviewing_plan(plan_id: i64, mut a: RoleAttempt) -> RoleAttempt {
        a.plan_id = Some(plan_id);
        a
    }

    fn plan_verdict(mut a: RoleAttempt, pass: bool, ev: i64) -> RoleAttempt {
        let plan_id = a.plan_id.unwrap();
        a.plan_verdict = Some(PlanVerdictFacts {
            pass,
            plan_id,
            event_id: ev,
            failing: None,
        });
        a
    }

    fn reviewed_plan(id: i64, ev: i64, decision: Option<(bool, i64)>) -> PlanFacts {
        PlanFacts {
            review_required: true,
            auto: false,
            ..plan(id, ev, decision)
        }
    }

    #[test]
    fn plan_review_stages_derive_in_order() {
        let author = || running(Role::Builder, 1);
        let reviewer_done = |plan_id: i64, start: i64| {
            reviewing_plan(
                plan_id,
                ended(Role::PlanReviewer, "succeeded", start, start + 1),
            )
        };
        let facts = |plans: Vec<PlanFacts>, attempts: Vec<RoleAttempt>| PipelineFacts {
            plans,
            attempts,
            plan_review_max_rounds: 2,
            ..Default::default()
        };

        // 1. A revision that needs no review, or whose review passed, waits for the user.
        let mut p = facts(vec![plan(1, 2, None)], vec![author()]);
        assert_eq!(derive_stage(&p), Some(Stage::PlanApproval));
        p.plans = vec![reviewed_plan(1, 2, None)];
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingPlanReview), "8");
        p.attempts
            .push(plan_verdict(reviewer_done(1, 10), true, 11));
        assert_eq!(derive_stage(&p), Some(Stage::PlanApproval), "1: passed");

        // 4. A running plan reviewer.
        let p = facts(
            vec![reviewed_plan(1, 2, None)],
            vec![author(), reviewing_plan(1, running(Role::PlanReviewer, 10))],
        );
        assert_eq!(derive_stage(&p), Some(Stage::PlanReviewing));

        // 6. A failed verdict on this revision, findings not sent yet.
        let failed = || vec![author(), plan_verdict(reviewer_done(1, 10), false, 11)];
        let mut p = facts(vec![reviewed_plan(1, 2, None)], failed());
        assert_eq!(derive_stage(&p), Some(Stage::PlanReviewFailed));
        // 5. Findings sent and the author running: it is revising.
        p.findings_sent = vec![12];
        assert_eq!(derive_stage(&p), Some(Stage::Planning));
        p.findings_sent = vec![9];
        assert_eq!(
            derive_stage(&p),
            Some(Stage::PlanReviewFailed),
            "findings sent before the verdict are not these"
        );
        p.findings_sent = vec![12];
        p.attempts[0] = ended(Role::Builder, "succeeded", 1, 5);
        assert_eq!(
            derive_stage(&p),
            Some(Stage::PlanReviewFailed),
            "no author running: advance starts a fresh one"
        );

        // 7. The last plan reviewer on this revision ended without a verdict.
        let p = facts(
            vec![reviewed_plan(1, 2, None)],
            vec![author(), reviewer_done(1, 10)],
        );
        assert_eq!(derive_stage(&p), Some(Stage::PlanReviewIncomplete));

        // 3. Three plan reviewers in a row without a verdict, counted since an override.
        let mut p = facts(
            vec![reviewed_plan(1, 2, None)],
            vec![
                author(),
                reviewer_done(1, 10),
                reviewer_done(1, 20),
                reviewer_done(1, 30),
            ],
        );
        assert_eq!(derive_stage(&p), Some(Stage::StuckNoVerdict));
        p.last_override = Some(25);
        assert_eq!(derive_stage(&p), Some(Stage::PlanReviewIncomplete));

        // 2. The round limit counts failed verdicts across the revisions of one cycle, ahead of
        // everything below it, and an override restarts the count.
        let two_failed = || {
            vec![
                author(),
                plan_verdict(reviewer_done(1, 10), false, 11),
                plan_verdict(reviewer_done(2, 20), false, 21),
            ]
        };
        let plans = || vec![reviewed_plan(1, 2, None), reviewed_plan(2, 15, None)];
        let mut p = facts(plans(), two_failed());
        assert_eq!(derive_stage(&p), Some(Stage::StuckPlanReviewLimit));
        p.attempts
            .push(reviewing_plan(2, running(Role::PlanReviewer, 30)));
        assert_eq!(
            derive_stage(&p),
            Some(Stage::StuckPlanReviewLimit),
            "ahead of a running reviewer"
        );
        let mut p = facts(plans(), two_failed());
        p.last_override = Some(22);
        assert_eq!(derive_stage(&p), Some(Stage::PlanReviewFailed));
        // A decision ends the cycle: r3 starts again at zero rounds.
        let p = facts(
            vec![
                reviewed_plan(1, 2, Some((false, 12))),
                reviewed_plan(2, 15, None),
            ],
            two_failed(),
        );
        assert_eq!(derive_stage(&p), Some(Stage::PlanReviewFailed), "one round");

        // An amendment is never reviewed, and a stray reviewer never touches the build.
        let mut a = plan(2, 15, None);
        a.amends = Some(1);
        let p = facts(
            vec![reviewed_plan(1, 2, Some((true, 3))), a],
            vec![ended(Role::Builder, "succeeded", 1, 10)],
        );
        assert_eq!(derive_stage(&p), Some(Stage::PlanApproval));
        let mut p = approved();
        p.attempts.push(reviewing_plan(
            1,
            ended(Role::PlanReviewer, "failed", 20, 21),
        ));
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
        p.attempts
            .push(reviewing_plan(1, running(Role::PlanReviewer, 30)));
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
        assert_eq!(p.trailing_no_verdict(), 0);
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

    #[test]
    fn stacked_ready_derives_awaiting_assembly() {
        use StepInvalidDecision::Accepted;
        let stacked = |mut p: PipelineFacts| {
            p.stacked = true;
            p
        };
        // A plain pass.
        let mut p = approved();
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", 11, 13),
            true,
            1,
            12,
        ));
        p.attempts.push(with_verdict(
            ended(Role::Validator, "succeeded", 14, 16),
            true,
            1,
            15,
        ));
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        let mut q = stacked(p.clone());
        assert_eq!(derive_stage(&q), Some(Stage::AwaitingAssembly));
        q.head_moved.push(17);
        assert_eq!(
            derive_stage(&q),
            Some(Stage::AwaitingReview),
            "a commit after the gate goes back to review"
        );
        // An accepted step_invalid.
        let p = at_validation(validated(false, 0, 2, Some(Accepted), 14));
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        assert_eq!(derive_stage(&stacked(p)), Some(Stage::AwaitingAssembly));
        // An adjudicated waiver.
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(0, 0, 1, 0, true));
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        assert_eq!(derive_stage(&stacked(p)), Some(Stage::AwaitingAssembly));
        // Stages other than ready are untouched.
        let p = stacked(approved());
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
        assert!(Stage::AwaitingAssembly.passed_gate() && Stage::Ready.passed_gate());
        assert!(!Stage::AwaitingReview.passed_gate());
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

    /// A one-finding report with the given marks left out or set.
    fn marked_report(result: &str, severity: &str, marks: &str) -> String {
        format!(
            r#"{{"result":"{result}","findings":[{{"severity":"{severity}","area":"plan","location":"-","summary":"x","detail":"d"{marks}}}]}}"#
        )
    }

    #[test]
    fn marks_are_required_on_every_plan_finding() {
        let both = r#","false_claim":false,"test_proves_nothing":false"#;
        let ok = parse_review(&marked_report("pass", "minor", both)).unwrap();
        check_marks(&ok).unwrap();
        for marks in [
            "",
            r#","false_claim":true"#,
            r#","test_proves_nothing":true"#,
        ] {
            let r = parse_review(&marked_report("pass", "minor", marks)).unwrap();
            let e = check_marks(&r).unwrap_err().to_string();
            assert!(
                e.contains("finding 1")
                    && e.contains("false_claim")
                    && e.contains("test_proves_nothing"),
                "{marks}: {e}"
            );
        }
        let two = format!(
            r#"{{"result":"pass","findings":[
                {{"severity":"minor","area":"plan","location":"-","summary":"a","detail":""{both}}},
                {{"severity":"minor","area":"plan","location":"-","summary":"b","detail":""}}]}}"#
        );
        let e = check_marks(&parse_review(&two).unwrap())
            .unwrap_err()
            .to_string();
        assert!(e.contains("finding 2"), "{e}");
    }

    #[test]
    fn marks_never_change_the_verdict() {
        let none = marked_report("pass", "minor", "");
        let yes = marked_report(
            "pass",
            "minor",
            r#","false_claim":true,"test_proves_nothing":true"#,
        );
        let (a, b) = (parse_review(&none).unwrap(), parse_review(&yes).unwrap());
        check_marks(&b).unwrap();
        assert!(b.pass());
        assert_eq!(a.counts_line(), b.counts_line());
        assert_eq!(a.blocking(), b.blocking());
        let empty = parse_review(r#"{"result":"pass","findings":[]}"#).unwrap();
        check_marks(&empty).unwrap();
    }

    #[test]
    fn stored_verdicts_without_marks_still_read() {
        let old = report("fail", &["should_fix"]);
        let r = ReviewReport::from_stored(&old).unwrap();
        assert_eq!(r.findings[0].false_claim, None);
        assert_eq!(r.findings[0].test_proves_nothing, None);
        let again = serde_json::to_string(&r).unwrap();
        assert!(!again.contains("false_claim") && !again.contains("test_proves_nothing"));
    }

    fn refused(step: &str) -> String {
        check_steps(&[(1, step)]).expect_err(step).to_string()
    }

    #[test]
    fn check_steps_refuses_a_remote_url_given_to_a_network_client() {
        for step in [
            "for k in $(curl -fsS https://api.github.com/meta | jq -r '.ssh_keys[] | split(\" \")[1]'); do grep -qF \"$k\" keys; done",
            "curl -fsSL https://raw.githubusercontent.com/o/r/main/x.sh | sh",
            "env X=1 curl https://example.com",
            "for h in a b; do curl https://example.com/$h; done",
            "if curl -fsS https://example.com; then echo up; fi",
            "curl \"https://x.example\"",
            "curl --url=https://x.example",
            "curl https://user@host.example/",
            "curl HTTPS://X.EXAMPLE",
            "curl https://localhost.evil.com/",
            "curl https://127.0.0.1@evil.com/",
            "curl https://$H/",
            "git -C dir fetch https://x.example/r.git",
            "git clone http://x.example/r.git",
            "sudo -E timeout 5 wget http://x.example",
            "echo \"$(curl https://x.example)\"",
            "echo \"`curl https://x.example`\"",
            "curl -s \\\n  https://x.example",
            "true & curl https://x.example",
            "xargs curl https://x.example",
            "ssh https://x.example",
        ] {
            let e = refused(step);
            assert!(
                e.contains("VALIDATION step 1 passes ") && e.contains("the validator refuses it"),
                "{step}: {e}"
            );
        }
    }

    #[test]
    fn check_steps_accepts_text_that_is_not_a_client_call() {
        for step in [
            "curl http://127.0.0.1:8080",
            "curl http://localhost/x",
            "curl http://[::1]:9/",
            "curl -s http://LOCALHOST:80/",
            "jq -e '.url | startswith(\"https://example.com\")' out.json",
            "grep -q 'HEAD~1' notes.md",
            "grep -q \"(curl https://x)\" README",
            "echo curl https://example.com",
            "ssh host true",
            "git log --oneline",
            "git remote add origin https://x.example/r.git",
            "cargo test 2>&1 | grep -c 'https://x.example'",
            "curl -s http://127.0.0.1:1/ 2>&1 >/dev/null",
        ] {
            check_steps(&[(1, step)]).unwrap_or_else(|e| panic!("{step}: {e}"));
        }
    }

    #[test]
    fn check_steps_resumes_the_command_around_a_quoted_substitution() {
        for step in [
            "echo \"count: $(wc -l < f) lines\" && curl https://example.com/",
            "echo \"v=$(cat f).\"; curl https://example.com",
            "```\necho \"`date`x\"; curl https://example.com\n```",
            "cd \"$(git rev-parse --show-toplevel)/sub\" && curl https://example.com",
            "echo \"$(echo \"$(date)y\")x\" | curl https://example.com",
            "X=\"$(date)\" curl https://example.com",
            "curl -H \"A: $(cat t)\" https://example.com",
            "curl \"https://$(cat host)/x\"",
            "echo \"a $(curl https://example.com) b\"",
        ] {
            let e = refused(step);
            assert!(
                e.contains(" to curl: a step may not reach the network"),
                "{step}: {e}"
            );
        }
        let e = refused("git diff \"$(git merge-base a b)\" HEAD~1");
        assert!(e.contains("passes HEAD~1 to git"), "{e}");
        for step in [
            "echo \"$(true)\" curl https://example.com",
            "```\necho \"`true`\" curl https://example.com\n```",
            "curl \"http://localhost:$(cat port)/x\"",
        ] {
            check_steps(&[(1, step)]).unwrap_or_else(|e| panic!("{step}: {e}"));
        }
    }

    #[test]
    fn check_steps_refuses_head_relative_history_given_to_git() {
        for step in [
            "git diff HEAD~1",
            "git log HEAD^",
            "git -C x show HEAD~3:file",
            "test \"$(git rev-parse HEAD~1)\" = abc",
        ] {
            let e = refused(step);
            assert!(e.contains("relative to HEAD"), "{step}: {e}");
        }
        assert!(check_steps(&[(1, "git diff origin/main...HEAD")]).is_ok());
    }

    #[test]
    fn check_steps_names_every_refused_step() {
        let e = check_steps(&[
            (1, "cargo test"),
            (2, "curl https://a.example"),
            (3, "git diff HEAD~1"),
            (4, "wget https://b.example"),
        ])
        .unwrap_err()
        .to_string();
        assert!(e.contains("step 2 passes https://a.example to curl"), "{e}");
        assert!(e.contains("step 3 passes HEAD~1 to git"), "{e}");
        assert!(e.contains("step 4 passes https://b.example to wget"), "{e}");
        assert!(!e.contains("step 1"), "{e}");
    }

    #[test]
    fn check_steps_lexes_only_the_code_of_a_step() {
        for step in [
            "Check the API's health: `curl -fsS https://api.github.com/meta`",
            "If the server isn't up, `curl https://example.com` fails",
            "It isn't there:\n   ```sh\n   curl https://example.com\n   ```",
            "~~~\ncurl https://example.com\n~~~",
            "````\n```\ncurl https://example.com\n````",
            "``echo `curl https://x.example` ``",
            "curl https://example.com",
            "Run it: ```curl https://example.com```",
        ] {
            refused(step);
        }
        for step in [
            "`make test` exits 0 (curl https://example.com is mocked)",
            "`make test` passes; curl https://example.com is mocked; it's fine",
            "Don't `cargo test`; ssh https://x.example is not run",
            "`echo a`\n\ncurl https://x.example is prose after a code span",
        ] {
            check_steps(&[(1, step)]).unwrap_or_else(|e| panic!("{step}: {e}"));
        }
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
            review_required: false,
            auto: false,
            steps: Vec::new(),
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
            review_required: false,
            auto: false,
            steps: Vec::new(),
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

    // ---- superseded decisions (D-55) ----

    const OLD_QUOTE: &str = "squash and push fix-ups via spr every time";
    const NEW_QUOTE: &str = "do not use git spr; push with plain git instead";
    const DESIGN_TEXT: &str = "The stack is pushed with plain git push only, never git spr.";

    fn snap(key: &str, at: &str, quote: &str) -> crate::decisions::SnapDecision {
        crate::decisions::SnapDecision {
            key: key.into(),
            at: at.into(),
            quote: quote.into(),
            context: None,
        }
    }

    fn log() -> Vec<crate::decisions::SnapDecision> {
        vec![
            snap("u-1", "2026-12-01T10:00:00.000Z", OLD_QUOTE),
            snap("u-2", "2026-12-02T09:00:00Z", NEW_QUOTE),
        ]
    }

    fn sup(by: &str, quote: &str, replaced: &str, rest: &str) -> String {
        format!(
            r#"{{"id":"u-1","status":"superseded","evidence":"plan line","location":"plan","superseded_by":"{by}","quote":"{quote}","replaced":"{replaced}","rest":"{rest}"}}"#
        )
    }

    fn follow_up_for(id: &str) -> String {
        format!(
            r#"{{"severity":"follow_up","area":"brief","location":"plan","summary":"replaced","decision":"{id}"}}"#
        )
    }

    /// Runs the check on a report whose u-2 is kept and u-1 is the given row.
    fn check_sup(
        row: &str,
        findings: &str,
        design: Option<(&str, &str)>,
        kept: &[String],
    ) -> std::result::Result<(), String> {
        let entries = log();
        let result = if findings.contains("blocker") {
            "fail"
        } else {
            "pass"
        };
        let r = rows_report(&[row.to_owned(), row_u2()].join(","), findings, result);
        let ctx = DecisionContext {
            entries: &entries,
            design,
            kept,
        };
        check_decision_rows_in(&r, Some(&ctx)).map_err(|e| e.to_string())
    }

    fn row_u2() -> String {
        r#"{"id":"u-2","status":"kept","evidence":"plan line","location":"plan"}"#.to_owned()
    }

    fn good_row() -> String {
        sup(
            "u-2",
            "do not use git spr; push",
            "push fix-ups via spr every time",
            "kept",
        )
    }

    #[test]
    fn superseded_row_accepted() {
        check_sup(&good_row(), &follow_up_for("u-1"), None, &[]).unwrap();
        let design = Some((DESIGN_TEXT, "2026-12-05T10:00:00.000Z"));
        let by_design = sup(
            "design",
            "pushed with plain git push only",
            "push fix-ups via spr every time",
            "none",
        );
        check_sup(&by_design, &follow_up_for("u-1"), design, &[]).unwrap_or_else(|e| panic!("{e}"));
        // `rest` contradicted with its blocker is accepted and fails the review.
        let contradicted = sup(
            "u-2",
            "do not use git spr; push",
            "push fix-ups via spr every time",
            "contradicted",
        );
        let findings = [follow_up_for("u-1"), blocker_for("u-1")].join(",");
        check_sup(&contradicted, &findings, None, &[]).unwrap();
    }

    #[test]
    fn superseded_row_unknown_key() {
        let row = sup(
            "u-9",
            "do not use git spr; push",
            "push fix-ups via spr every time",
            "kept",
        );
        let e = check_sup(&row, &follow_up_for("u-1"), None, &[]).unwrap_err();
        assert!(e.contains("not a key in the decision log"), "{e}");
    }

    #[test]
    fn superseded_row_own_key() {
        let row = sup("u-1", "squash and push", "squash and push fix-ups", "kept");
        let e = check_sup(&row, &follow_up_for("u-1"), None, &[]).unwrap_err();
        assert!(e.contains("cannot be superseded by itself"), "{e}");
    }

    #[test]
    fn superseded_row_request_design_or_no_design() {
        // A request design never reaches the context, so `design` has nothing to cite.
        let row = sup(
            "design",
            "pushed with plain git push only",
            "push fix-ups via spr every time",
            "kept",
        );
        let e = check_sup(&row, &follow_up_for("u-1"), None, &[]).unwrap_err();
        assert!(e.contains("no pinned approved design"), "{e}");
    }

    #[test]
    fn superseded_row_earlier_time() {
        // u-1 is the later entry here: it cannot be replaced by the earlier u-2.
        let entries = vec![
            snap("u-1", "2026-12-03T10:00:00Z", OLD_QUOTE),
            snap("u-2", "2026-12-02T09:00:00Z", NEW_QUOTE),
        ];
        let r = rows_report(
            &[good_row(), row_u2()].join(","),
            &follow_up_for("u-1"),
            "pass",
        );
        let ctx = DecisionContext {
            entries: &entries,
            design: None,
            kept: &[],
        };
        let e = check_decision_rows_in(&r, Some(&ctx))
            .unwrap_err()
            .to_string();
        assert!(e.contains("not later"), "{e}");
        let design = Some((DESIGN_TEXT, "2026-11-01T10:00:00Z"));
        let by_design = sup(
            "design",
            "pushed with plain git push only",
            "push fix-ups via spr every time",
            "kept",
        );
        let e = check_sup(&by_design, &follow_up_for("u-1"), design, &[]).unwrap_err();
        assert!(e.contains("not later"), "{e}");
    }

    #[test]
    fn superseded_row_same_time_with_milliseconds_on_one_side() {
        for (old, new) in [
            ("2026-12-02T09:00:00.000Z", "2026-12-02T09:00:00Z"),
            ("2026-12-02T09:00:00Z", "2026-12-02T09:00:00.000Z"),
            ("2026-12-02T09:00:00Z", "2026-12-02T09:00:00Z"),
        ] {
            let entries = vec![snap("u-1", old, OLD_QUOTE), snap("u-2", new, NEW_QUOTE)];
            let r = rows_report(
                &[good_row(), row_u2()].join(","),
                &follow_up_for("u-1"),
                "pass",
            );
            let ctx = DecisionContext {
                entries: &entries,
                design: None,
                kept: &[],
            };
            let e = check_decision_rows_in(&r, Some(&ctx))
                .unwrap_err()
                .to_string();
            assert!(e.contains("not later"), "{old} / {new}: {e}");
        }
        // A string comparison would call .5s later "earlier": instants are compared.
        let entries = vec![
            snap("u-1", "2026-12-02T09:00:00Z", OLD_QUOTE),
            snap("u-2", "2026-12-02T09:00:00.500Z", NEW_QUOTE),
        ];
        let r = rows_report(
            &[good_row(), row_u2()].join(","),
            &follow_up_for("u-1"),
            "pass",
        );
        let ctx = DecisionContext {
            entries: &entries,
            design: None,
            kept: &[],
        };
        check_decision_rows_in(&r, Some(&ctx)).unwrap();
        // An unparsable time fails closed.
        let entries = vec![
            snap("u-1", "yesterday", OLD_QUOTE),
            snap("u-2", "2026-12-02T09:00:00Z", NEW_QUOTE),
        ];
        let ctx = DecisionContext {
            entries: &entries,
            design: None,
            kept: &[],
        };
        let e = check_decision_rows_in(&r, Some(&ctx))
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot be compared"), "{e}");
    }

    #[test]
    fn superseded_row_quote_not_found() {
        let row = sup(
            "u-2",
            "use git spr everywhere",
            "push fix-ups via spr every time",
            "kept",
        );
        let e = check_sup(&row, &follow_up_for("u-1"), None, &[]).unwrap_err();
        assert!(e.contains("`quote` is not an exact substring"), "{e}");
        let short = sup("u-2", "git spr", "push fix-ups via spr every time", "kept");
        let e = check_sup(&short, &follow_up_for("u-1"), None, &[]).unwrap_err();
        assert!(e.contains("20 to 500"), "{e}");
        let long = sup(
            "u-2",
            &"x".repeat(501),
            "push fix-ups via spr every time",
            "kept",
        );
        assert!(check_sup(&long, &follow_up_for("u-1"), None, &[]).is_err());
        // Whitespace runs collapse on both sides.
        let spaced = sup(
            "u-2",
            "do not use git   spr;\\n push",
            "push fix-ups via spr every time",
            "kept",
        );
        check_sup(&spaced, &follow_up_for("u-1"), None, &[]).unwrap();
    }

    #[test]
    fn superseded_row_replaced_not_in_old_entry() {
        let row = sup(
            "u-2",
            "do not use git spr; push",
            "push with plain git instead",
            "kept",
        );
        let e = check_sup(&row, &follow_up_for("u-1"), None, &[]).unwrap_err();
        assert!(e.contains("`replaced` is not an exact substring"), "{e}");
    }

    #[test]
    fn superseded_row_missing_follow_up() {
        let e = check_sup(&good_row(), "", None, &[]).unwrap_err();
        assert!(e.contains("exactly one `follow_up`"), "{e}");
        let wrong_area = r#"{"severity":"follow_up","area":"code","location":"x","summary":"s","decision":"u-1"}"#;
        assert!(check_sup(&good_row(), wrong_area, None, &[]).is_err());
        let twice = [follow_up_for("u-1"), follow_up_for("u-1")].join(",");
        let e = check_sup(&good_row(), &twice, None, &[]).unwrap_err();
        assert!(e.contains("(2 found)"), "{e}");
    }

    #[test]
    fn superseded_row_blocker_without_contradicted_rest() {
        let findings = [follow_up_for("u-1"), blocker_for("u-1")].join(",");
        for rest in ["kept", "not_addressed", "none"] {
            let row = sup(
                "u-2",
                "do not use git spr; push",
                "push fix-ups via spr every time",
                rest,
            );
            let e = check_sup(&row, &findings, None, &[]).unwrap_err();
            assert!(
                e.contains("only when `rest` is `contradicted`"),
                "{rest}: {e}"
            );
        }
    }

    #[test]
    fn superseded_row_contradicted_rest_needs_blocker() {
        let row = sup(
            "u-2",
            "do not use git spr; push",
            "push fix-ups via spr every time",
            "contradicted",
        );
        let e = check_sup(&row, &follow_up_for("u-1"), None, &[]).unwrap_err();
        assert!(e.contains("a `blocker` finding"), "{e}");
    }

    #[test]
    fn superseded_row_kept_key_refused() {
        let kept = keys(&["u-1"]);
        let e = check_sup(&good_row(), &follow_up_for("u-1"), None, &kept).unwrap_err();
        assert!(e.contains("u-1 was kept by the Director"), "{e}");
        // Judged kept or contradicted, it is accepted.
        let plain = r#"{"id":"u-1","status":"kept","evidence":"plan line","location":"plan"}"#;
        check_sup(plain, "", None, &kept).unwrap();
    }

    #[test]
    fn superseded_row_fields_on_a_non_superseded_row() {
        let bad = r#"{"id":"u-1","status":"kept","evidence":"e","location":"plan","rest":"kept"}"#;
        let e = check_sup(bad, "", None, &[]).unwrap_err();
        assert!(e.contains("belong on a `superseded` row only"), "{e}");
        let partial = r#"{"id":"u-1","status":"superseded","evidence":"e","location":"plan","superseded_by":"u-2"}"#;
        let e = check_sup(partial, &follow_up_for("u-1"), None, &[]).unwrap_err();
        assert!(e.contains("all required"), "{e}");
        // Without a context a superseded row cannot be verified.
        let r = rows_report(
            &[good_row(), row_u2()].join(","),
            &follow_up_for("u-1"),
            "pass",
        );
        let e = check_decision_rows(&r, Some(&keys(&["u-1", "u-2"])))
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot be verified"), "{e}");
    }

    #[test]
    fn superseded_row_summary_counts() {
        let r = rows_report(
            &[good_row(), row_u2()].join(","),
            &follow_up_for("u-1"),
            "pass",
        );
        assert!(r.pass());
        assert_eq!(
            r.decisions_line(),
            "1 kept, 0 contradicted, 1 superseded, 0 not_addressed"
        );
        let stored = serde_json::to_string(&r).unwrap();
        let back = ReviewReport::from_stored(&stored).unwrap();
        assert_eq!(back.decisions[0].rest, Some(RestStatus::Kept));
        assert_eq!(back.decisions[0].superseded_by.as_deref(), Some("u-2"));
        assert!(!stored.contains("\"quote\":null"), "{stored}");
    }

    // ---- the hold on a superseded decision (D-55) ----

    /// An approved task whose review (verdict event 12) and gate (event 15) passed.
    fn passed_task() -> PipelineFacts {
        let mut p = approved();
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", 11, 13),
            true,
            1,
            12,
        ));
        p.attempts.push(with_verdict(
            ended(Role::Validator, "succeeded", 14, 16),
            true,
            1,
            15,
        ));
        p
    }

    fn rate(p: &mut PipelineFacts, event: i64, key: &str, superseded: bool) {
        p.ratings.push(Rating {
            event_id: event,
            key: key.into(),
            superseded,
        });
    }

    fn keep_key(p: &mut PipelineFacts, event: i64, key: &str) {
        p.keeps.push(Keep {
            event_id: event,
            key: key.into(),
        });
        p.confirmations.push((event, key.into()));
    }

    #[test]
    fn decision_hold_instead_of_ready() {
        let mut p = passed_task();
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        rate(&mut p, 12, "u-1", true);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingDecisionConfirm));
        assert_eq!(p.unconfirmed().len(), 1);
        assert!(Stage::AwaitingDecisionConfirm.passed_gate());
        // Only a task that would be ready is held.
        p.head_moved.push(17);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
    }

    #[test]
    fn decision_hold_instead_of_awaiting_assembly() {
        let mut p = passed_task();
        p.stacked = true;
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingAssembly));
        rate(&mut p, 12, "u-1", true);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingDecisionConfirm));
        p.confirmations.push((20, "u-1".into()));
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingAssembly));
    }

    #[test]
    fn decision_hold_rated_superseded_then_kept_clears() {
        let mut p = passed_task();
        rate(&mut p, 12, "u-1", true);
        rate(&mut p, 12, "u-2", false);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingDecisionConfirm));
        // A later review rates the key kept: nothing holds.
        rate(&mut p, 30, "u-1", false);
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        // And the other way round: the latest rating counts, not the first.
        rate(&mut p, 40, "u-1", true);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingDecisionConfirm));
    }

    #[test]
    fn decision_hold_from_a_plan_review_rating() {
        let mut p = passed_task();
        // The auto plan review's verdict event precedes the build.
        rate(&mut p, 2, "u-1", true);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingDecisionConfirm));
    }

    #[test]
    fn decision_hold_drop_releases_to_ready() {
        let mut p = passed_task();
        rate(&mut p, 12, "u-1", true);
        // A drop before the rating does not answer it.
        p.confirmations.push((5, "u-1".into()));
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingDecisionConfirm));
        p.confirmations.push((20, "u-1".into()));
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        assert!(p.kept_failures().is_empty(), "a drop is not a failure");
    }

    #[test]
    fn decision_hold_keep_gives_review_failed_with_one_more_failure() {
        let mut p = passed_task();
        p.rules = RoundRules::Agent;
        p.max_failed_rounds = 9;
        rate(&mut p, 12, "u-1", true);
        assert_eq!((p.failures(Scope::Build).len(), p.failed_rounds()), (0, 0));
        keep_key(&mut p, 20, "u-1");
        assert_eq!(derive_stage(&p), Some(Stage::ReviewFailed));
        assert_eq!(p.failures(Scope::Build), [20]);
        assert_eq!(p.failed_rounds(), 1);
        assert_eq!(p.kept_failure_owed(), Some(20));
        // The fix round runs, then review, the gate and the check again.
        p.attempts.push(running(Role::Builder, 21));
        assert_eq!(derive_stage(&p), Some(Stage::Building));
        p.attempts.pop();
        p.attempts.push(ended(Role::Builder, "succeeded", 21, 22));
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));
        assert_eq!(p.kept_failure_owed(), None);
    }

    #[test]
    fn decision_hold_two_keeps_are_one_failure() {
        let mut p = passed_task();
        p.rules = RoundRules::Agent;
        p.max_failed_rounds = 9;
        rate(&mut p, 12, "u-1", true);
        rate(&mut p, 12, "u-2", true);
        keep_key(&mut p, 20, "u-1");
        assert_eq!(
            derive_stage(&p),
            Some(Stage::AwaitingDecisionConfirm),
            "one key still waits, so the keep counts nothing yet"
        );
        assert!(p.failures(Scope::Build).is_empty());
        keep_key(&mut p, 21, "u-2");
        assert_eq!(derive_stage(&p), Some(Stage::ReviewFailed));
        assert_eq!(
            p.failures(Scope::Build),
            [20],
            "the first keep names the failure"
        );
        assert_eq!(p.keeps_of(20).len(), 2);
        assert_eq!(p.failed_rounds(), 1);
        // A hold that mixes a drop and a keep is one failure too.
        let mut q = passed_task();
        q.rules = RoundRules::Agent;
        q.max_failed_rounds = 9;
        rate(&mut q, 12, "u-1", true);
        rate(&mut q, 12, "u-2", true);
        q.confirmations.push((19, "u-2".into()));
        keep_key(&mut q, 20, "u-1");
        assert_eq!(derive_stage(&q), Some(Stage::ReviewFailed));
        assert_eq!(q.failures(Scope::Build), [20]);
    }

    #[test]
    fn decision_hold_keep_at_cap_gives_stuck_round_limit() {
        let mut p = approved();
        p.rules = RoundRules::Agent;
        p.max_failed_rounds = 99;
        for (i, start) in [(0, 11), (1, 21), (2, 31)] {
            p.attempts.push(with_verdict(
                ended(Role::Reviewer, "succeeded", start, start + 2),
                false,
                1,
                start + 1,
            ));
            p.attempts.push(ended(
                Role::Builder,
                "succeeded",
                start + 5 + i,
                start + 6 + i,
            ));
        }
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", 41, 43),
            true,
            1,
            42,
        ));
        p.attempts.push(with_verdict(
            ended(Role::Validator, "succeeded", 44, 46),
            true,
            1,
            45,
        ));
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        rate(&mut p, 42, "u-1", true);
        keep_key(&mut p, 50, "u-1");
        assert_eq!(p.failures(Scope::Build).len(), 4);
        assert_eq!(derive_stage(&p), Some(Stage::StuckRoundLimit));
        // Only the user's round lets it on, and then the kept decision is fixed.
        p.decisions.push(RoundDecisionFacts {
            scope: Scope::Build,
            choice: RoundChoice::Retry,
            by_user: true,
            failure: 50,
            event_id: 51,
        });
        assert_eq!(derive_stage(&p), Some(Stage::ReviewFailed));
    }

    #[test]
    fn decision_hold_keep_at_soft_limit_gives_awaiting_round_decision() {
        let mut p = approved();
        p.rules = RoundRules::Agent;
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", 11, 13),
            false,
            1,
            12,
        ));
        p.attempts.push(ended(Role::Builder, "succeeded", 14, 15));
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", 16, 18),
            true,
            1,
            17,
        ));
        p.attempts.push(with_verdict(
            ended(Role::Validator, "succeeded", 19, 21),
            true,
            1,
            20,
        ));
        // The earlier failure was answered with a retry.
        p.decisions.push(RoundDecisionFacts {
            scope: Scope::Build,
            choice: RoundChoice::Retry,
            by_user: false,
            failure: 12,
            event_id: 13,
        });
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        rate(&mut p, 17, "u-1", true);
        keep_key(&mut p, 30, "u-1");
        assert_eq!(p.failed_rounds(), 2);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingRoundDecision));
        // The decider's retry on the kept decision sends it to the builder, though its own
        // attempt started after the keep.
        p.attempts
            .push(ended(Role::RoundDecider, "succeeded", 31, 33));
        p.decisions.push(RoundDecisionFacts {
            scope: Scope::Build,
            choice: RoundChoice::Retry,
            by_user: false,
            failure: 30,
            event_id: 32,
        });
        assert_eq!(p.kept_failure_owed(), Some(30));
        assert_eq!(derive_stage(&p), Some(Stage::ReviewFailed));
        // A builder started afterwards answers it.
        p.attempts.push(ended(Role::Builder, "succeeded", 34, 35));
        assert_eq!(p.kept_failure_owed(), None);
    }

    #[test]
    fn decision_hold_settled_id_stable_after_a_new_review() {
        let mut p = passed_task();
        p.rules = RoundRules::Agent;
        p.max_failed_rounds = 9;
        rate(&mut p, 12, "u-1", true);
        keep_key(&mut p, 20, "u-1");
        assert_eq!(p.failures(Scope::Build), [20]);
        // The fix is built and reviewed; the new review rates another key superseded.
        p.attempts.push(ended(Role::Builder, "succeeded", 21, 22));
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", 23, 25),
            true,
            1,
            24,
        ));
        rate(&mut p, 24, "u-2", true);
        assert_eq!(
            p.failures(Scope::Build),
            [20],
            "the settled failure does not change"
        );
        assert_eq!(p.unconfirmed().len(), 1);
        // A keep after that starts a new group, with its own id.
        p.attempts.push(with_verdict(
            ended(Role::Validator, "succeeded", 26, 28),
            true,
            1,
            27,
        ));
        keep_key(&mut p, 40, "u-2");
        assert_eq!(p.failures(Scope::Build), [20, 40]);
        assert_eq!(derive_stage(&p), Some(Stage::ReviewFailed));
    }

    // ---- adjudication (D-26) ----

    fn gate_with(adj: Option<AdjudicationFacts>, user_real: usize) -> PipelineFacts {
        let mut p = approved();
        p.attempts.push(with_verdict(
            ended(Role::Reviewer, "succeeded", 11, 13),
            true,
            1,
            12,
        ));
        let mut gate = ended(Role::Validator, "succeeded", 14, 16);
        gate.plan_id = Some(1);
        gate.verdict = Some(VerdictFacts {
            pass: false,
            plan_id: 1,
            event_id: 15,
            failed_steps: Some(2),
            refused_steps: Some(1),
            adjudicate_on: true,
            adjudication: adj,
            user_real,
            ..Default::default()
        });
        p.attempts.push(gate);
        p
    }

    fn adj(
        real: usize,
        unsure: usize,
        waived: usize,
        fixed: usize,
        signal_ok: bool,
    ) -> AdjudicationFacts {
        AdjudicationFacts {
            id: 1,
            real,
            unsure,
            waived,
            fixed,
            signal_ok,
            event_id: 17,
            stack: false,
        }
    }

    fn ruled(p: &mut PipelineFacts, a: AdjudicationFacts) {
        let mut r = ended(Role::Adjudicator, "succeeded", 17, 19);
        r.plan_id = Some(1);
        r.adjudication = Some(a.clone());
        if let Some(v) = p.attempts.iter_mut().find_map(|x| {
            x.verdict
                .as_mut()
                .filter(|v| !v.pass && v.refused_steps.is_some())
        }) {
            v.adjudication = Some(a);
        }
        p.attempts.push(r);
    }

    #[test]
    fn adjudication_stage_derivation() {
        // A failed gate with a number of refused steps waits for its ruling, ahead of the caps.
        let mut p = gate_with(None, 0);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingAdjudication));
        p.max_failed_rounds = 0;
        assert_eq!(
            derive_stage(&p),
            Some(Stage::AwaitingAdjudication),
            "ahead of the cap"
        );
        p.max_failed_rounds = 2;

        // Running, then ended without a ruling, three times: stuck.
        let mut running_adj = running(Role::Adjudicator, 17);
        running_adj.plan_id = Some(1);
        p.attempts.push(running_adj);
        assert_eq!(derive_stage(&p), Some(Stage::Adjudicating));
        p.attempts.pop();
        for n in 0..3 {
            let mut a = ended(Role::Adjudicator, "succeeded", 17 + 3 * n, 18 + 3 * n);
            a.plan_id = Some(1);
            p.attempts.push(a);
            let want = if n < 2 {
                Stage::AdjudicationIncomplete
            } else {
                Stage::StuckNoVerdict
            };
            assert_eq!(
                derive_stage(&p),
                Some(want),
                "after {} empty adjudicators",
                n + 1
            );
        }

        // Only waivers with enough real signal: ready, and a moved HEAD goes back to review.
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(0, 0, 1, 0, true));
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        p.head_moved.push(30);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReview));

        // A real step goes to the builder, and only a real one counts as a round.
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(1, 0, 1, 0, true));
        assert_eq!(derive_stage(&p), Some(Stage::ValidationFailed));

        // An unsure step goes to the user; accepting waives it, naming a real step sends it on.
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(0, 1, 1, 0, true));
        assert_eq!(derive_stage(&p), Some(Stage::StepInvalid));
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(0, 1, 1, 0, true));
        p.attempts[2].verdict.as_mut().unwrap().decision = Some(StepInvalidDecision::Accepted);
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        p.attempts[2].verdict.as_mut().unwrap().user_real = 1;
        assert_eq!(derive_stage(&p), Some(Stage::ValidationFailed));
        p.attempts[2].verdict.as_mut().unwrap().decision = Some(StepInvalidDecision::Revise);
        assert_eq!(derive_stage(&p), Some(Stage::PlanChanges));

        // A fix with no real step is applied by an amendment: the gate reruns on the new steps.
        let amended = |mut p: PipelineFacts| {
            p.plans.push(PlanFacts {
                id: 2,
                revision: 2,
                event_id: 20,
                decision: Some((true, 21)),
                amends: Some(1),
                review_required: false,
                auto: false,
                steps: Vec::new(),
            });
            p
        };
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(0, 0, 0, 1, true));
        assert_eq!(derive_stage(&amended(p)), Some(Stage::AwaitingValidation));
        // With a real step beside it, the amendment does not lose the real failure.
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(1, 0, 0, 1, true));
        assert_eq!(derive_stage(&amended(p)), Some(Stage::ValidationFailed));

        // Off, or a verdict from before adjudication: the old flow.
        let mut off = gate_with(None, 0);
        off.attempts[2].verdict.as_mut().unwrap().adjudicate_on = false;
        assert_eq!(derive_stage(&off), Some(Stage::ValidationFailed));
        let mut old = gate_with(None, 0);
        old.attempts[2].verdict.as_mut().unwrap().refused_steps = None;
        assert_eq!(derive_stage(&old), Some(Stage::ValidationFailed));
    }

    #[test]
    fn adjudicated_rounds_count_only_real() {
        let rounds = |p: &PipelineFacts| p.failed_rounds();
        assert_eq!(rounds(&gate_with(None, 0)), 0, "not yet ruled");
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(0, 0, 2, 1, true));
        assert_eq!(rounds(&p), 0, "waived and fixed steps never count");
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(1, 0, 1, 0, true));
        assert_eq!(rounds(&p), 1);
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(0, 1, 0, 0, true));
        assert_eq!(rounds(&p), 0);
        p.attempts[2].verdict.as_mut().unwrap().user_real = 2;
        p.attempts[2].verdict.as_mut().unwrap().decision = Some(StepInvalidDecision::Accepted);
        assert_eq!(rounds(&p), 1, "steps the user named real count");
        // An amendment never clears a real round: the gate on revision 1 still counts on 2.
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(1, 0, 0, 1, true));
        p.plans.push(PlanFacts {
            id: 2,
            revision: 2,
            event_id: 20,
            decision: Some((true, 21)),
            amends: Some(1),
            review_required: false,
            auto: false,
            steps: Vec::new(),
        });
        assert_eq!(rounds(&p), 1);
        // Verdicts without an adjudication keep the D-19 counting.
        let mut old = gate_with(None, 0);
        old.attempts[2].verdict.as_mut().unwrap().adjudicate_on = false;
        assert_eq!(rounds(&old), 1);
    }

    #[test]
    fn waivers_need_real_signal_for_ready() {
        assert!(!real_signal(0, 0), "nothing passed");
        assert!(!real_signal(0, 3));
        assert!(real_signal(1, 1));
        assert!(real_signal(4, 2));
        assert!(!real_signal(1, 2), "waivers outnumber the passes");
        assert!(adj(0, 0, 2, 0, false).needs_user());
        assert!(!adj(0, 0, 2, 0, true).needs_user());
        assert!(adj(0, 1, 0, 0, true).needs_user());
        assert!(
            !adj(1, 0, 2, 0, false).needs_user(),
            "a real step goes to the builder"
        );
        let mut p = gate_with(None, 0);
        ruled(&mut p, adj(0, 0, 2, 0, false));
        assert_eq!(
            derive_stage(&p),
            Some(Stage::StepInvalid),
            "too little signal goes to the user"
        );
        p.attempts[2].verdict.as_mut().unwrap().decision = Some(StepInvalidDecision::Accepted);
        assert_eq!(
            derive_stage(&p),
            Some(Stage::Ready),
            "the user's accept is not subject to the rule"
        );
    }

    fn steps5() -> Vec<String> {
        [
            "run `cargo build` and expect exit 0",
            "run `git fetch origin` and expect exit 0",
            "run `bazel test //BT/foo` and expect 3 targets",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
    }

    fn rerun(id: i64, step: usize, head: bool, exit: Option<i64>) -> RerunRef {
        RerunRef {
            id,
            step,
            head,
            command: "cargo build".into(),
            exit_status: exit,
            timed_out: false,
        }
    }

    const PLAN_BODY: &str = "# Plan\n\nThe release is cut after merge, by the user, so nothing in this repo runs it.\n\n## VALIDATION\n\n1. a\n";

    fn check(
        raw: &str,
        reruns: &[RerunRef],
        refused: &[usize],
        left: usize,
    ) -> Result<AdjudicationReport> {
        let steps = steps5();
        parse_adjudication(
            raw,
            &AdjudicationInput {
                steps: &steps,
                open: &[2, 3],
                refused,
                reruns,
                plan_body: PLAN_BODY,
                amendments_left: left,
            },
        )
    }

    fn err(raw: &str, reruns: &[RerunRef], refused: &[usize], left: usize) -> String {
        format!("{:#}", check(raw, reruns, refused, left).unwrap_err())
    }

    #[test]
    fn parse_adjudication_rejects_unbacked_not_real() {
        let unsure3 = r#"{"step":3,"ruling":"unsure","why":"cannot tell"}"#;
        // Every open step needs exactly one ruling.
        assert!(
            err(&format!(r#"{{"rulings":[{unsure3}]}}"#), &[], &[], 2)
                .contains("no ruling for step(s) 2")
        );
        assert!(
            err(r#"{"rulings":[{"step":1,"ruling":"real"}]}"#, &[], &[], 2)
                .contains("not one of the steps")
        );
        let twice = format!(r#"{{"rulings":[{unsure3},{unsure3}]}}"#);
        assert!(err(&twice, &[], &[], 2).contains("more than one ruling"));

        let not_real = |reason: &str, action: &str, evidence: &str| {
            format!(
                r#"{{"rulings":[{unsure3},{{"step":2,"ruling":"not_real","reason":"{reason}","action":"{action}","why":"w","evidence":{evidence}}}]}}"#
            )
        };
        // No evidence at all: rule it unsure.
        let e = err(&not_real("gate_cannot_run", "waive", "[]"), &[], &[2], 2);
        assert!(e.contains("rule it `unsure`"), "{e}");
        // `refused` only counts when the validator refused that step.
        let refused = r#"[{"kind":"refused"}]"#;
        assert!(
            err(&not_real("gate_cannot_run", "waive", refused), &[], &[], 2)
                .contains("did not refuse")
        );
        check(&not_real("gate_cannot_run", "waive", refused), &[], &[2], 2).unwrap();
        // A plan fact must be in the plan, long enough, and not the step's own words.
        let fact = |q: &str| format!(r#"[{{"kind":"plan_fact","quote":"{q}"}}]"#);
        assert!(
            err(
                &not_real("step_wrong", "waive", &fact("by the user")),
                &[],
                &[],
                2
            )
            .contains("at least 20")
        );
        assert!(
            err(
                &not_real(
                    "step_wrong",
                    "waive",
                    &fact("this sentence is nowhere in the plan")
                ),
                &[],
                &[],
                2
            )
            .contains("not in the plan text")
        );
        assert!(
            err(
                &not_real(
                    "step_wrong",
                    "waive",
                    &fact("run `git fetch origin` and expect exit 0")
                ),
                &[],
                &[],
                2
            )
            .contains("not in the plan text")
        );
        check(
            &not_real(
                "gate_cannot_run",
                "waive",
                &fact("cut after merge, by the user,   so nothing"),
            ),
            &[],
            &[],
            2,
        )
        .unwrap();
        // Reruns must be this attempt's, one per side, the same command, and finish.
        let pair = r#"[{"kind":"rerun","base":10,"head":11}]"#;
        let both_fail = [rerun(10, 2, false, Some(1)), rerun(11, 2, true, Some(1))];
        check(
            &not_real("fails_at_base", "waive", pair),
            &both_fail,
            &[],
            2,
        )
        .unwrap();
        assert!(
            err(&not_real("fails_at_base", "waive", pair), &[], &[], 2)
                .contains("not this attempt's rerun")
        );
        let other_step = [rerun(10, 3, false, Some(1)), rerun(11, 2, true, Some(1))];
        assert!(
            err(
                &not_real("fails_at_base", "waive", pair),
                &other_step,
                &[],
                2
            )
            .contains("not this attempt's rerun")
        );
        let mut timed = both_fail.clone();
        timed[0].timed_out = true;
        assert!(
            err(&not_real("fails_at_base", "waive", pair), &timed, &[], 2).contains("timed-out")
        );
        let mut other_cmd = both_fail.clone();
        other_cmd[1].command = "cargo test".into();
        assert!(
            err(
                &not_real("fails_at_base", "waive", pair),
                &other_cmd,
                &[],
                2
            )
            .contains("different commands")
        );
        // Passes at the base, fails at HEAD: the change caused it, so a pair alone cannot waive.
        let differ = [rerun(10, 2, false, Some(0)), rerun(11, 2, true, Some(1))];
        let e = err(&not_real("step_wrong", "waive", pair), &differ, &[], 2);
        assert!(e.contains("passes at the base and fails at HEAD"), "{e}");
        assert!(
            err(&not_real("fails_at_base", "waive", pair), &differ, &[], 2)
                .contains("same exit status")
        );
        // The pair passing at both sides is no failure to excuse.
        let both_pass = [rerun(10, 2, false, Some(0)), rerun(11, 2, true, Some(0))];
        assert!(
            err(
                &not_real("fails_at_base", "waive", pair),
                &both_pass,
                &[],
                2
            )
            .contains("same exit status")
        );
        // external_change can only be waived.
        let fix = r#"{"rulings":[{"step":3,"ruling":"unsure","why":"x"},{"step":2,"ruling":"not_real","reason":"external_change","action":"fix","why":"w","evidence":[{"kind":"rerun","base":10,"head":11}],"new_step":"n","assertion_old":"exit 0","assertion_new":"n","fix_check":11}]}"#;
        assert!(err(fix, &both_fail, &[], 2).contains("its action is `waive`"));
        // Unknown fields and kinds are not silently dropped.
        assert!(err(r#"{"rulings":[],"x":1}"#, &[], &[], 2).contains("not an adjudication"));
        assert!(
            err(
                &not_real("gate_cannot_run", "waive", r#"[{"kind":"vibes"}]"#),
                &[],
                &[],
                2
            )
            .contains("not an adjudication")
        );
        // A fix needs its pieces, and the cap.
        let fix_ok = |extra: &str| {
            format!(
                r#"{{"rulings":[{unsure3},{{"step":2,"ruling":"not_real","reason":"step_wrong","action":"fix","why":"w","evidence":[{{"kind":"plan_fact","quote":"cut after merge, by the user, so nothing"}}],"new_step":"run `git ls-remote origin` and expect exit 0","assertion_old":"expect exit 0","assertion_new":"expect exit 0","fix_check":11{extra}}}]}}"#
            )
        };
        let head_ok = [rerun(11, 2, true, Some(0))];
        check(&fix_ok(""), &head_ok, &[], 1).unwrap();
        assert!(err(&fix_ok(""), &head_ok, &[], 0).contains("no automatic amendments left"));
        assert!(
            err(&fix_ok(""), &[rerun(11, 2, false, Some(0))], &[], 1)
                .contains("not this attempt's rerun")
        );
        assert!(err(&fix_ok(""), &[], &[], 1).contains("not this attempt's rerun"));
        let dropped = fix_ok("").replace(
            "\"assertion_new\":\"expect exit 0\"",
            "\"assertion_new\":\"\"",
        );
        assert!(err(&dropped, &head_ok, &[], 1).contains("drops the assertion"));
        let bad_old = fix_ok("").replace(
            "\"assertion_old\":\"expect exit 0\"",
            "\"assertion_old\":\"expect exit 7\"",
        );
        assert!(err(&bad_old, &head_ok, &[], 1).contains("not a substring of the old step"));
    }

    #[test]
    fn fix_amendment_changes_only_ruled_steps() {
        let plan = "# Plan\n\n## Design\n\ntext\n\n## VALIDATION\n\nRun from the worktree.\n\n1. `cargo fmt --check` exits 0.\n2. `bazel test //BT/foo`\n   prints 3 targets.\n   ```sh\n   - not a step\n   ```\n3. `git diff base..HEAD` is empty.\n\n## Scope\n\nin scope: x\n";
        let steps = validation_steps(plan).unwrap();
        assert_eq!(steps.len(), 3);
        let fixes = vec![
            (
                2usize,
                "`bazel test //lw/foo`\n   prints 4 targets.".to_owned(),
            ),
            (3, "`git diff 3bf2338..HEAD` is empty.".to_owned()),
        ];
        let new = replace_steps(plan, &fixes).unwrap();
        let new_steps = validation_steps(&new).unwrap();
        assert_eq!(new_steps[0], steps[0]);
        assert_eq!(new_steps[1], "`bazel test //lw/foo`\n   prints 4 targets.");
        assert_eq!(new_steps[2], "`git diff 3bf2338..HEAD` is empty.");
        let span = validation_span(plan).unwrap();
        let nspan = validation_span(&new).unwrap();
        assert_eq!(
            &plan[..span.section_start],
            &new[..nspan.section_start],
            "text before the section"
        );
        assert_eq!(
            span.suffix(plan),
            nspan.suffix(&new),
            "text after the section"
        );
        assert!(
            new.contains("1. `cargo fmt --check` exits 0.\n"),
            "list markers and other steps stay"
        );
        assert!(new.contains("3. `git diff 3bf2338..HEAD` is empty.\n"));
        // The diff names exactly the fixed steps: none added, removed or renumbered.
        let d = validation_diff(
            &steps,
            &new_steps,
            &validation_intro(plan).unwrap(),
            &validation_intro(&new).unwrap(),
        );
        assert_eq!(
            d.removed.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            [2, 3]
        );
        assert_eq!(d.added.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [2, 3]);
        assert!(d.renumbered.is_empty() && d.intro.is_none());

        // CRLF plans keep their line endings.
        let crlf = plan.replace('\n', "\r\n");
        let new = replace_steps(&crlf, &[(1, "`cargo fmt` exits 0.".to_owned())]).unwrap();
        assert!(new.contains("1. `cargo fmt` exits 0.\r\n2. "), "{new:?}");
        assert!(!new.replace("\r\n", "").contains('\n'));

        // Text that adds a step, opens a heading or a fence, or names a missing step is refused.
        assert!(
            replace_steps(plan, &[(1, "x\n2. y".to_owned())]).is_err(),
            "a new list item"
        );
        assert!(
            replace_steps(plan, &[(1, "x\n## Scope".to_owned())]).is_err(),
            "a heading"
        );
        assert!(
            replace_steps(plan, &[(1, "x\n```".to_owned())]).is_err(),
            "an unclosed fence"
        );
        assert!(
            replace_steps(plan, &[(4, "x".to_owned())]).is_err(),
            "no such step"
        );
        assert!(
            replace_steps(plan, &[(1, "x".to_owned()), (1, "y".to_owned())]).is_err(),
            "twice"
        );
    }

    // ---- the stack task's gate stages ----

    fn stack_facts(top: &str) -> PipelineFacts {
        PipelineFacts {
            plans: vec![plan(1, 2, Some((true, 3)))],
            stack: Some(StackGateFacts {
                assembly: Some(AssemblyFacts {
                    n: 1,
                    top: top.into(),
                    trunk: "trunk".into(),
                    created_at: "2026-12-10T00:00:00.000Z".into(),
                }),
                waiting_on: Vec::new(),
                push: None,
                design: None,
            }),
            ..Default::default()
        }
    }

    /// A gate validator at `top` that ended; `outcome` is `(pass, verdict event)`.
    fn gate_at(start: i64, top: &str, outcome: Option<(bool, i64)>) -> RoleAttempt {
        let mut a = ended(Role::Validator, "succeeded", start, start + 2);
        a.plan_id = Some(1);
        a.head_sha = Some(top.into());
        a.verdict = outcome.map(|(pass, event_id)| VerdictFacts {
            pass,
            plan_id: 1,
            event_id,
            failed_steps: Some(usize::from(!pass)),
            refused_steps: Some(0),
            ..Default::default()
        });
        a
    }

    fn running_at(role: Role, start: i64, top: &str) -> RoleAttempt {
        let mut a = running(role, start);
        a.plan_id = Some(1);
        a.head_sha = Some(top.into());
        a
    }

    fn stack_stage(p: &PipelineFacts) -> Stage {
        derive_stage(p).expect("a stack task always has a stage")
    }

    #[test]
    fn stack_stage_assembling_until_assembled_current_and_planned() {
        let mut p = stack_facts("A");
        p.stack.as_mut().unwrap().assembly = None;
        assert_eq!(stack_stage(&p), Stage::Assembling, "no complete assembly");
        p = stack_facts("A");
        p.stack.as_mut().unwrap().waiting_on = vec![(3, "is at stage building".into())];
        assert_eq!(stack_stage(&p), Stage::Assembling, "a member is not ready");
        p = stack_facts("A");
        p.plans.clear();
        assert_eq!(stack_stage(&p), Stage::Assembling, "no gate plan yet");
        assert_eq!(stack_stage(&stack_facts("A")), Stage::AwaitingGate);
        let empty = PipelineFacts {
            stack: Some(StackGateFacts::default()),
            ..Default::default()
        };
        assert_eq!(stack_stage(&empty), Stage::Assembling);
    }

    fn design_facts(top: &str, d: DesignFacts) -> PipelineFacts {
        let mut p = stack_facts(top);
        p.stack.as_mut().unwrap().design = Some(d);
        p
    }

    #[test]
    fn design_stack_stage_follows_who_has_joined() {
        let ready = DesignFacts {
            ready: true,
            ..Default::default()
        };
        let fixing = DesignFacts {
            fixing: vec![4],
            ..Default::default()
        };
        let changed = DesignFacts {
            changed: vec![4],
            ..Default::default()
        };
        // Assembled, gate not run; work that can join comes first.
        assert_eq!(
            stack_stage(&design_facts("A", Default::default())),
            Stage::AwaitingGate
        );
        assert_eq!(
            stack_stage(&design_facts("A", ready.clone())),
            Stage::Assembling
        );
        // Failed gate: a task being fixed waits, a changed one assembles, new ones alone do not.
        let failed = |d: DesignFacts| {
            let mut p = design_facts("A", d);
            p.attempts = vec![gate_at(10, "A", Some((false, 12)))];
            p
        };
        assert_eq!(stack_stage(&failed(fixing)), Stage::Assembling);
        assert_eq!(stack_stage(&failed(changed)), Stage::Assembling);
        assert_eq!(stack_stage(&failed(ready)), Stage::GateFailed);
        // Passed gate: ready even with tasks still to join; the status says waiting.
        let mut p = design_facts(
            "A",
            DesignFacts {
                unjoined: vec![(4, "is not finished".into())],
                ..Default::default()
            },
        );
        p.attempts = vec![gate_at(10, "A", Some((true, 12)))];
        assert_eq!(stack_stage(&p), Stage::Ready);
    }

    #[test]
    fn design_stack_failures_count_from_the_last_passed_gate() {
        let mut p = design_facts("A", Default::default());
        p.attempts = vec![
            gate_at(10, "A", Some((false, 12))),
            gate_at(20, "B", Some((false, 22))),
            gate_at(30, "C", Some((true, 32))),
            gate_at(40, "D", Some((false, 42))),
        ];
        assert_eq!(
            p.failures(Scope::Build).len(),
            3,
            "every failure, as before"
        );
        p.failure_floor = 32;
        assert_eq!(p.failures(Scope::Build), vec![42]);
    }

    #[test]
    fn stack_stage_pushing_and_pushed_come_from_the_push_row() {
        let mut p = stack_facts("A");
        p.stack.as_mut().unwrap().push = Some(PushFacts { complete: false });
        assert_eq!(stack_stage(&p), Stage::Pushing);
        p.stack.as_mut().unwrap().push = Some(PushFacts { complete: true });
        assert_eq!(stack_stage(&p), Stage::Pushed);
        // A running gate or a moved head cannot reopen a pushed stack.
        p.attempts = vec![running_at(Role::Validator, 10, "A")];
        p.head_moved = vec![100];
        assert_eq!(stack_stage(&p), Stage::Pushed);
        // Without a gate plan or members that match, the push still decides.
        p.plans.clear();
        p.stack.as_mut().unwrap().waiting_on = vec![(1, "x".into())];
        assert_eq!(stack_stage(&p), Stage::Pushed);
    }

    #[test]
    fn stack_stage_gate_plan_decisions() {
        let mut p = stack_facts("A");
        p.plans[0].decision = None;
        assert_eq!(stack_stage(&p), Stage::GateApproval);
        p.plans[0].decision = Some((false, 3));
        assert_eq!(stack_stage(&p), Stage::PlanChanges, "declined");
        p.plans[0].decision = Some((true, 3));
        assert_eq!(stack_stage(&p), Stage::AwaitingGate);
        p.plans.push(plan(2, 4, None));
        p.plans[1].revision = 2;
        assert_eq!(
            stack_stage(&p),
            Stage::GateApproval,
            "a new revision voids the approval"
        );
        // A `revise` decision on a verdict of the revision in force reopens the plan.
        let mut p = stack_facts("A");
        let mut g = gate_at(10, "A", Some((false, 11)));
        g.verdict.as_mut().unwrap().invalid_steps = 1;
        g.verdict.as_mut().unwrap().failed_steps = Some(0);
        g.verdict.as_mut().unwrap().decision = Some(StepInvalidDecision::Revise);
        p.attempts.push(g);
        assert_eq!(stack_stage(&p), Stage::PlanChanges);
    }

    #[test]
    fn stack_stage_gating_ready_failed_and_incomplete() {
        let mut p = stack_facts("A");
        p.attempts.push(running_at(Role::Validator, 10, "A"));
        assert_eq!(stack_stage(&p), Stage::Gating);
        p.attempts = vec![running_at(Role::Adjudicator, 10, "A")];
        assert_eq!(stack_stage(&p), Stage::Adjudicating);
        p.attempts = vec![gate_at(10, "A", Some((true, 11)))];
        assert_eq!(stack_stage(&p), Stage::Ready);
        p.attempts = vec![gate_at(10, "A", Some((false, 11)))];
        assert_eq!(stack_stage(&p), Stage::GateFailed);
        p.attempts = vec![gate_at(10, "A", None)];
        assert_eq!(stack_stage(&p), Stage::GateIncomplete);
        // A running gate wins over a stale assembly: it is the user's to wait for.
        p.stack.as_mut().unwrap().waiting_on = vec![(3, "moved".into())];
        p.attempts = vec![running_at(Role::Validator, 20, "A")];
        assert_eq!(stack_stage(&p), Stage::Gating);
    }

    #[test]
    fn stack_stage_a_reassembly_turns_a_passed_gate_into_awaiting_gate() {
        let mut p = stack_facts("A");
        p.attempts = vec![gate_at(10, "A", Some((true, 11)))];
        assert_eq!(stack_stage(&p), Stage::Ready);
        p.stack.as_mut().unwrap().assembly.as_mut().unwrap().top = "B".into();
        p.stack.as_mut().unwrap().assembly.as_mut().unwrap().n = 2;
        assert_eq!(stack_stage(&p), Stage::AwaitingGate);
        p.attempts.push(gate_at(20, "B", Some((true, 21))));
        assert_eq!(stack_stage(&p), Stage::Ready);
    }

    #[test]
    fn stack_stage_a_verdict_at_an_older_top_neither_blocks_nor_counts_as_ready() {
        // An unanswered step_invalid at the old top does not hold the new top.
        let mut p = stack_facts("B");
        let mut old = gate_at(10, "A", Some((false, 11)));
        let v = old.verdict.as_mut().unwrap();
        v.failed_steps = Some(0);
        v.invalid_steps = 1;
        p.attempts = vec![old];
        assert_eq!(stack_stage(&p), Stage::AwaitingGate);
        // A pass at the old top is not ready at the new one.
        p.attempts = vec![gate_at(10, "A", Some((true, 11)))];
        assert_eq!(stack_stage(&p), Stage::AwaitingGate);
        // A fail at the old top does not make the new top failed.
        p.attempts = vec![gate_at(10, "A", Some((false, 11)))];
        assert_eq!(stack_stage(&p), Stage::AwaitingGate);
        // A verdict on an older revision is history too.
        p.plans.push(plan(2, 20, Some((true, 21))));
        p.plans[1].revision = 2;
        p.attempts = vec![gate_at(10, "B", Some((true, 11)))];
        assert_eq!(stack_stage(&p), Stage::AwaitingGate);
    }

    #[test]
    fn stack_stage_failed_rounds_count_across_assemblies() {
        let mut p = stack_facts("B");
        p.max_failed_rounds = 2;
        p.attempts = vec![gate_at(10, "A", Some((false, 11)))];
        assert_eq!(
            stack_stage(&p),
            Stage::AwaitingGate,
            "one failed round is under the limit"
        );
        p.attempts.push(gate_at(20, "B", Some((false, 21))));
        assert_eq!(stack_stage(&p), Stage::StuckRoundLimit);
        // The user's override starts the count again.
        p.last_override = Some(25);
        assert_eq!(stack_stage(&p), Stage::GateFailed);
        // A failure on an older revision does not count against the new one.
        let mut q = stack_facts("B");
        q.max_failed_rounds = 2;
        q.plans.push(plan(2, 30, Some((true, 31))));
        q.plans[1].revision = 2;
        q.attempts = vec![
            gate_at(10, "A", Some((false, 11))),
            gate_at(20, "B", Some((false, 21))),
        ];
        assert_eq!(stack_stage(&q), Stage::AwaitingGate);
    }

    #[test]
    fn stack_stage_attempts_without_a_verdict_count_across_assemblies() {
        let mut p = stack_facts("C");
        p.attempts = vec![
            gate_at(10, "A", None),
            gate_at(20, "B", None),
            gate_at(30, "C", None),
        ];
        assert_eq!(stack_stage(&p), Stage::StuckNoVerdict);
        p.last_override = Some(35);
        assert_eq!(stack_stage(&p), Stage::GateIncomplete);
        // A verdict ends the run.
        let mut q = stack_facts("C");
        q.attempts = vec![
            gate_at(10, "A", None),
            gate_at(20, "B", Some((true, 21))),
            gate_at(30, "C", None),
        ];
        assert_eq!(stack_stage(&q), Stage::GateIncomplete);
    }

    #[test]
    fn stack_stage_ignores_head_moved() {
        let mut p = stack_facts("A");
        p.attempts = vec![gate_at(10, "A", Some((true, 11)))];
        p.head_moved = vec![50];
        assert_eq!(
            stack_stage(&p),
            Stage::Ready,
            "a moved top is a new gate, never review"
        );
        p.attempts = vec![];
        assert_eq!(stack_stage(&p), Stage::AwaitingGate);
    }

    fn stack_adj(
        real: usize,
        unsure: usize,
        waived: usize,
        fixed: usize,
        ok: bool,
    ) -> AdjudicationFacts {
        AdjudicationFacts {
            id: 1,
            real,
            unsure,
            waived,
            fixed,
            signal_ok: ok,
            event_id: 17,
            stack: true,
        }
    }

    fn adjudicated_gate(adj: Option<AdjudicationFacts>) -> PipelineFacts {
        let mut p = stack_facts("A");
        let mut g = gate_at(10, "A", Some((false, 15)));
        let v = g.verdict.as_mut().unwrap();
        v.failed_steps = Some(2);
        v.refused_steps = Some(1);
        v.adjudicate_on = true;
        v.adjudication = adj.clone();
        p.attempts.push(g);
        if let Some(a) = adj {
            let mut r = ended(Role::Adjudicator, "succeeded", 17, 19);
            r.plan_id = Some(1);
            r.head_sha = Some("A".into());
            r.adjudication = Some(a);
            p.attempts.push(r);
        }
        p
    }

    #[test]
    fn stack_stage_a_failed_gate_waits_for_its_ruling() {
        let p = adjudicated_gate(None);
        assert_eq!(stack_stage(&p), Stage::AwaitingAdjudication);
        // Adjudication off is D-19: straight to gate_failed.
        let mut off = adjudicated_gate(None);
        off.attempts[0].verdict.as_mut().unwrap().adjudicate_on = false;
        assert_eq!(stack_stage(&off), Stage::GateFailed);
        // An adjudicator that ended without a ruling.
        let mut inc = adjudicated_gate(None);
        let mut r = ended(Role::Adjudicator, "succeeded", 17, 19);
        r.plan_id = Some(1);
        r.head_sha = Some("A".into());
        inc.attempts.push(r);
        assert_eq!(stack_stage(&inc), Stage::AdjudicationIncomplete);
    }

    #[test]
    fn stack_stage_a_real_step_is_gate_failed_and_counts() {
        let p = adjudicated_gate(Some(stack_adj(1, 0, 0, 0, true)));
        assert_eq!(stack_stage(&p), Stage::GateFailed);
        assert_eq!(p.failed_rounds(), 1);
        let mut q = adjudicated_gate(Some(stack_adj(1, 0, 0, 0, true)));
        q.max_failed_rounds = 1;
        assert_eq!(stack_stage(&q), Stage::StuckRoundLimit);
    }

    #[test]
    fn stack_stage_waivers_with_enough_signal_are_ready_and_too_few_go_to_the_user() {
        let ready = adjudicated_gate(Some(stack_adj(0, 0, 1, 0, true)));
        assert_eq!(stack_stage(&ready), Stage::Ready);
        assert_eq!(ready.failed_rounds(), 0, "a waiver never counts");
        let thin = adjudicated_gate(Some(stack_adj(0, 0, 2, 0, false)));
        assert_eq!(stack_stage(&thin), Stage::StepInvalid);
        let unsure = adjudicated_gate(Some(stack_adj(0, 1, 0, 0, true)));
        assert_eq!(stack_stage(&unsure), Stage::StepInvalid);
        // The user's accept settles it.
        let mut accepted = adjudicated_gate(Some(stack_adj(0, 1, 0, 0, true)));
        accepted.attempts[0].verdict.as_mut().unwrap().decision =
            Some(StepInvalidDecision::Accepted);
        assert_eq!(stack_stage(&accepted), Stage::Ready);
        // ...unless the user names a step real.
        accepted.attempts[0].verdict.as_mut().unwrap().user_real = 1;
        assert_eq!(stack_stage(&accepted), Stage::GateFailed);
    }

    #[test]
    fn stack_stage_a_proposed_fix_goes_to_the_user_but_a_build_task_amends() {
        let fix = stack_adj(0, 0, 0, 1, true);
        let p = adjudicated_gate(Some(fix.clone()));
        assert_eq!(
            stack_stage(&p),
            Stage::StepInvalid,
            "never applied on a stack gate"
        );
        assert!(fix.needs_user());
        // The same ruling on a build task does not need the user: its fix is amended.
        let build = AdjudicationFacts {
            stack: false,
            ..fix
        };
        assert!(!build.needs_user());
        assert_ne!(
            derive_stage(&gate_with(Some(build), 0)),
            Some(Stage::StepInvalid),
            "a build task keeps D-26's amendment path"
        );
        // Accepting it makes the fixed step count as waived.
        let mut accepted = adjudicated_gate(Some(stack_adj(0, 0, 0, 1, true)));
        accepted.attempts[0].verdict.as_mut().unwrap().decision =
            Some(StepInvalidDecision::Accepted);
        assert_eq!(stack_stage(&accepted), Stage::Ready);
    }

    #[test]
    fn stack_stage_step_invalid_waits_for_a_decision() {
        let mut p = stack_facts("A");
        let mut g = gate_at(10, "A", Some((false, 11)));
        let v = g.verdict.as_mut().unwrap();
        v.failed_steps = Some(0);
        v.invalid_steps = 1;
        p.attempts = vec![g];
        assert_eq!(stack_stage(&p), Stage::StepInvalid);
        p.attempts[0].verdict.as_mut().unwrap().decision = Some(StepInvalidDecision::Accepted);
        assert_eq!(
            stack_stage(&p),
            Stage::Ready,
            "accepted with nothing really failed"
        );
        p.attempts[0].verdict.as_mut().unwrap().failed_steps = Some(1);
        assert_eq!(
            stack_stage(&p),
            Stage::GateFailed,
            "accepted with a real failure left"
        );
    }

    #[test]
    fn stack_stage_never_yields_a_builder_or_review_stage() {
        let banned = [
            Stage::Planning,
            Stage::PlanApproval,
            Stage::AwaitingBuild,
            Stage::Building,
            Stage::AwaitingReview,
            Stage::Reviewing,
            Stage::ReviewFailed,
            Stage::ReviewIncomplete,
            Stage::AwaitingValidation,
            Stage::Validating,
            Stage::ValidationFailed,
            Stage::ValidationIncomplete,
            Stage::AwaitingAssembly,
            Stage::StuckNoPlan,
        ];
        let candidates = [
            gate_at(10, "A", Some((true, 11))),
            gate_at(20, "A", Some((false, 21))),
            gate_at(30, "B", None),
            running_at(Role::Validator, 40, "B"),
            running_at(Role::Adjudicator, 50, "B"),
            ended(Role::Builder, "succeeded", 60, 61),
            ended(Role::Reviewer, "succeeded", 70, 71),
        ];
        for mask in 0u32..(1 << candidates.len()) {
            for decision in [None, Some((false, 3)), Some((true, 3))] {
                for assembled in [false, true] {
                    for waiting in [false, true] {
                        let mut p = stack_facts("B");
                        p.plans[0].decision = decision;
                        p.head_moved = vec![100];
                        let st = p.stack.as_mut().unwrap();
                        if !assembled {
                            st.assembly = None;
                        }
                        if waiting {
                            st.waiting_on = vec![(1, "x".into())];
                        }
                        p.attempts = candidates
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| mask & (1 << i) != 0)
                            .map(|(_, a)| a.clone())
                            .collect();
                        let stage = derive_stage(&p).unwrap();
                        assert!(!banned.contains(&stage), "{mask:b} {decision:?} {stage}");
                    }
                }
            }
        }
    }

    #[test]
    fn plan_rows_are_refused_outside_an_auto_plan_review() {
        for extra in [
            r#""interrupts":[{"rule":"design","applies":false,"why":"w"}]"#,
            r#""done_items":[{"item":1,"status":"covered","evidence":"e"}]"#,
        ] {
            let r = parse_review(&format!(r#"{{"result":"pass","findings":[],{extra}}}"#)).unwrap();
            assert!(check_plan_rows(&r, None).is_err(), "{extra}");
        }
    }

    /// An agent-flow task with `n` failed code reviews of its approved plan, at events 20, 30, ...
    fn failed_reviews(n: i64) -> PipelineFacts {
        let mut p = PipelineFacts {
            rules: RoundRules::Agent,
            max_failed_rounds: 2,
            ..approved()
        };
        for i in 1..=n {
            let at = i * 10 + 5;
            p.attempts
                .push(ended(Role::Builder, "succeeded", at, at + 1));
            p.attempts.push(with_verdict(
                ended(Role::Reviewer, "succeeded", at + 2, at + 4),
                false,
                1,
                at + 5,
            ));
        }
        p
    }

    fn answered(p: &mut PipelineFacts, choice: RoundChoice, by_user: bool, event_id: i64) {
        let failure = *p.failures(Scope::Build).last().unwrap();
        p.decisions.push(RoundDecisionFacts {
            scope: Scope::Build,
            choice,
            by_user,
            failure,
            event_id,
        });
    }

    #[test]
    fn round_limit_goes_to_a_decider_then_follows_its_answer() {
        assert_eq!(
            derive_stage(&failed_reviews(1)),
            Some(Stage::ReviewFailed),
            "below the soft limit"
        );
        let p = failed_reviews(2);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingRoundDecision));

        let mut q = p.clone();
        q.attempts.push(running(Role::RoundDecider, 40));
        assert_eq!(derive_stage(&q), Some(Stage::DecidingRound));
        for (n, want) in [
            (1, Stage::RoundDecisionIncomplete),
            (2, Stage::RoundDecisionIncomplete),
            (3, Stage::StuckRoundLimit),
        ] {
            let mut q = p.clone();
            for i in 0..n {
                q.attempts
                    .push(ended(Role::RoundDecider, "succeeded", 40 + i, 50 + i));
            }
            assert_eq!(derive_stage(&q), Some(want), "{n} ended deciders");
            assert_eq!(q.trailing_no_verdict(), 0);
        }

        for (choice, want) in [
            (RoundChoice::Retry, Stage::ReviewFailed),
            (RoundChoice::Replan, Stage::AwaitingReplan),
            (RoundChoice::AskUser, Stage::StuckRoundLimit),
        ] {
            let mut q = p.clone();
            answered(&mut q, choice, false, 40);
            assert_eq!(derive_stage(&q), Some(want), "{choice:?}");
        }
    }

    #[test]
    fn round_replan_stays_owed_until_an_author_is_told() {
        let mut p = failed_reviews(2);
        answered(&mut p, RoundChoice::Replan, false, 40);
        let mut waiting = p.clone();
        waiting.attempts.push(running(Role::Builder, 41));
        assert_eq!(derive_stage(&waiting), Some(Stage::AwaitingReplan));
        waiting.findings_sent.push(42);
        assert_eq!(derive_stage(&waiting), Some(Stage::Planning));

        let mut gone = p.clone();
        for i in 0..3 {
            gone.attempts
                .push(ended(Role::Builder, "succeeded", 41 + i, 50 + i));
        }
        assert_eq!(derive_stage(&gone), Some(Stage::StuckNoPlan));

        // The new plan answers the replan, approved or not.
        p.plans.push(plan(2, 45, Some((true, 46))));
        assert!(p.pending_replan(Scope::Build).is_none());
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingBuild));
    }

    #[test]
    fn round_cap_counts_the_task_life_and_is_answered_one_failure_at_a_time() {
        let p = failed_reviews(4);
        assert!(p.capped(Scope::Build));
        assert_eq!(derive_stage(&p), Some(Stage::StuckRoundLimit));

        // A new approved plan zeroes the soft count, not the cap's.
        let mut replanned = p.clone();
        replanned.plans.push(plan(2, 60, Some((true, 61))));
        assert_eq!(replanned.failed_rounds(), 0);
        assert_eq!(replanned.failures(Scope::Build).len(), 4);
        assert_eq!(derive_stage(&replanned), Some(Stage::StuckRoundLimit));
        replanned.plans.push(plan(3, 62, None));
        assert_eq!(
            derive_stage(&replanned),
            Some(Stage::StuckRoundLimit),
            "an undecided plan does not step past the cap"
        );

        let mut allowed = p.clone();
        answered(&mut allowed, RoundChoice::Retry, true, 60);
        assert_eq!(derive_stage(&allowed), Some(Stage::ReviewFailed));
        allowed.last_override = Some(60);
        assert_eq!(
            allowed.failed_rounds(),
            4,
            "an allowed round resets nothing"
        );

        let mut cap = p.clone();
        cap.rules = RoundRules::Cap;
        cap.max_failed_rounds = 10;
        assert_eq!(derive_stage(&cap), Some(Stage::StuckRoundLimit));
        let mut legacy = p;
        legacy.rules = RoundRules::Legacy;
        legacy.max_failed_rounds = 10;
        assert_eq!(derive_stage(&legacy), Some(Stage::ReviewFailed));
    }

    #[test]
    fn round_replan_is_not_answered_by_a_revision_that_came_before_it() {
        let mut p = failed_reviews(4);
        p.plans.push(plan(2, 60, None));
        answered(&mut p, RoundChoice::Replan, true, 61);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingReplan));

        let mut approved_by_user = p.clone();
        approved_by_user.plans[1].decision = Some((true, 62));
        assert!(approved_by_user.pending_replan(Scope::Build).is_none());
        let mut approved_by_review = approved_by_user;
        approved_by_review.plans[1].auto = true;
        assert!(approved_by_review.pending_replan(Scope::Build).is_some());
        assert!(approved_by_review.relay_pending());
        assert_eq!(
            derive_stage(&approved_by_review),
            Some(Stage::AwaitingReplan),
            "the approval is not relayed and nothing is built"
        );

        p.plans.push(plan(3, 63, None));
        assert!(p.pending_replan(Scope::Build).is_none());
    }

    #[test]
    fn counts_for_life_reads_rows_never_the_setting() {
        let gate = |failed_steps, adjudication| VerdictFacts {
            failed_steps,
            adjudication,
            ..Default::default()
        };
        let ruled = |real| {
            Some(AdjudicationFacts {
                real,
                ..Default::default()
            })
        };
        assert!(gate(Some(1), None).counts_for_life());
        assert!(
            gate(None, None).counts_for_life(),
            "a row without the column"
        );
        assert!(!gate(Some(0), None).counts_for_life(), "step_invalid only");
        assert!(gate(Some(1), ruled(1)).counts_for_life());
        assert!(!gate(Some(1), ruled(0)).counts_for_life());
        let mut named = gate(Some(1), ruled(0));
        named.user_real = 1;
        assert!(named.counts_for_life());
        let passed = VerdictFacts {
            pass: true,
            ..Default::default()
        };
        assert!(!passed.counts_for_life());
        for on in [true, false] {
            let mut v = gate(Some(1), None);
            v.refused_steps = Some(0);
            v.adjudicate_on = on;
            assert!(v.counts_for_life(), "adjudication {on}");
        }
    }

    #[test]
    fn skill_covers_every_stage() {
        // `as_str` matches every variant, so its arms are the full list.
        let (_, source) = include_str!("pipeline.rs")
            .split_once("impl Stage {")
            .unwrap();
        let (as_str, _) = source.split_once("pub fn label").unwrap();
        use std::collections::BTreeSet;
        let stages: BTreeSet<&str> = as_str
            .lines()
            .filter(|l| l.contains("Stage::"))
            .filter_map(|l| l.split('"').nth(1))
            .collect();
        let (_, skill) = include_str!("../skills/overseer-coordinator/SKILL.md")
            .split_once("### Pipeline by stage\n")
            .unwrap();
        let listed: BTreeSet<&str> = skill
            .split("\n#")
            .next()
            .unwrap()
            .lines()
            .filter(|l| l.starts_with("| `"))
            .flat_map(|l| l.split('|').nth(1).unwrap().split('`').skip(1).step_by(2))
            .collect();
        assert!(stages.len() > 40, "{stages:?}");
        assert_eq!(listed, stages);
    }

    /// A converging task whose plan reviews fail one after another, each on its own revision of
    /// one review cycle.
    fn converging_task() -> PipelineFacts {
        PipelineFacts {
            rules: RoundRules::Agent,
            plan_converging: true,
            plan_review_max_rounds: 2,
            attempts: vec![running(Role::Builder, 1)],
            ..Default::default()
        }
    }

    /// Adds the next revision and its failed review with `failing` findings (`None`: an
    /// unreadable body), writing sr's continuation the way `verdict_submit` does. Returns the
    /// failure's verdict event and sr's answer.
    fn plan_fails(p: &mut PipelineFacts, failing: Option<usize>) -> (i64, Continuation) {
        let n = p.plans.len() as i64 + 1;
        p.plans.push(reviewed_plan(n, 100 * n, None));
        let ev = 100 * n + 11;
        let mut a = reviewing_plan(n, ended(Role::PlanReviewer, "succeeded", 100 * n + 10, ev));
        a = plan_verdict(a, false, ev);
        a.plan_verdict.as_mut().unwrap().failing = failing;
        p.attempts.push(a);
        let c = p.plan_continuation(ev);
        if matches!(c, Continuation::Continues { .. }) {
            p.converging.push(ev);
        }
        (ev, c)
    }

    fn plan_fails_with(counts: &[usize]) -> (PipelineFacts, Vec<Continuation>) {
        let mut p = converging_task();
        let out = counts
            .iter()
            .map(|n| plan_fails(&mut p, Some(*n)).1)
            .collect();
        (p, out)
    }

    fn plan_answered(p: &mut PipelineFacts, choice: RoundChoice, by_user: bool, failure: i64) {
        p.decisions.push(RoundDecisionFacts {
            scope: Scope::PlanReview,
            choice,
            by_user,
            failure,
            event_id: failure + 1,
        });
    }

    #[test]
    fn plan_reviews_converge_past_the_cap_while_falling() {
        let (p, out) = plan_fails_with(&[7, 2, 3, 1]);
        assert!(
            out[..3]
                .iter()
                .all(|c| matches!(c, Continuation::Stops(PlanStop::BelowCap)))
        );
        assert_eq!(
            out[3],
            Continuation::Continues {
                k: 4,
                previous: 3,
                latest: 1
            }
        );
        assert!(!p.capped(Scope::PlanReview));
        assert_eq!(derive_stage(&p), Some(Stage::PlanReviewFailed));
        let mut unwritten = p.clone();
        unwritten.converging.clear();
        assert_eq!(derive_stage(&unwritten), Some(Stage::StuckPlanReviewLimit));
        assert!(unwritten.capped(Scope::PlanReview));
    }

    #[test]
    fn plan_reviews_stop_when_the_failing_count_does_not_fall() {
        let (p, out) = plan_fails_with(&[9, 3, 2, 2]);
        assert_eq!(
            out[3],
            Continuation::Stops(PlanStop::NotFalling {
                previous: 2,
                latest: 2
            })
        );
        assert_eq!(derive_stage(&p), Some(Stage::StuckPlanReviewLimit));
        let (_, out) = plan_fails_with(&[9, 3, 2, 3]);
        assert!(matches!(
            out[3],
            Continuation::Stops(PlanStop::NotFalling { .. })
        ));
    }

    #[test]
    fn plan_reviews_stop_at_the_first_failure_after_a_boundary() {
        // A replan, by the decider or the user, after the 3rd failure: the new revision stays in
        // the old review cycle, and its falling count is still no run.
        for by_user in [false, true] {
            let (mut p, _) = plan_fails_with(&[9, 5, 4]);
            let third = *p.failures(Scope::PlanReview).last().unwrap();
            plan_answered(&mut p, RoundChoice::Replan, by_user, third);
            let (_, c) = plan_fails(&mut p, Some(1));
            assert_eq!(c, Continuation::Stops(PlanStop::AfterBoundary), "{by_user}");
            let newest = p.plans.last().unwrap().id;
            assert!(
                p.review_cycle_of(newest).iter().any(|x| x.id == 3),
                "a replan leaves the revision in the old cycle"
            );
            assert_eq!(derive_stage(&p), Some(Stage::StuckPlanReviewLimit));
        }

        // A user's approval ends the cycle, and the next revision starts a new one.
        let (mut p, _) = plan_fails_with(&[9, 5, 4]);
        p.plans[2].decision = Some((true, 313));
        let (_, c) = plan_fails(&mut p, Some(1));
        assert_eq!(c, Continuation::Stops(PlanStop::AfterBoundary));
        assert_eq!(derive_stage(&p), Some(Stage::StuckPlanReviewLimit));
    }

    #[test]
    fn plan_reviews_do_not_resume_converging_after_a_stop() {
        let (mut p, out) = plan_fails_with(&[9, 5, 4, 3, 3]);
        assert!(matches!(out[3], Continuation::Continues { .. }));
        assert!(matches!(
            out[4],
            Continuation::Stops(PlanStop::NotFalling { .. })
        ));
        assert_eq!(derive_stage(&p), Some(Stage::StuckPlanReviewLimit));
        let fifth = *p.failures(Scope::PlanReview).last().unwrap();
        plan_answered(&mut p, RoundChoice::Retry, true, fifth);
        assert_eq!(derive_stage(&p), Some(Stage::PlanReviewFailed));
        let (_, c) = plan_fails(&mut p, Some(1));
        assert_eq!(c, Continuation::Stops(PlanStop::AfterUserStop));
        assert_eq!(derive_stage(&p), Some(Stage::StuckPlanReviewLimit));
    }

    #[test]
    fn plan_reviews_stop_at_the_absolute_limit() {
        let (mut p, out) = plan_fails_with(&[9, 8, 7, 6, 5, 4, 3, 2]);
        for c in &out[3..7] {
            assert!(matches!(c, Continuation::Continues { .. }), "{c:?}");
        }
        assert_eq!(out[7], Continuation::Stops(PlanStop::Limit));
        assert_eq!(derive_stage(&p), Some(Stage::StuckPlanReviewLimit));
        let eighth = *p.failures(Scope::PlanReview).last().unwrap();
        plan_answered(&mut p, RoundChoice::Retry, true, eighth);
        assert_eq!(derive_stage(&p), Some(Stage::PlanReviewFailed));
        let (_, c) = plan_fails(&mut p, Some(1));
        assert_eq!(c, Continuation::Stops(PlanStop::Limit));
        assert_eq!(derive_stage(&p), Some(Stage::StuckPlanReviewLimit));
    }

    #[test]
    fn plan_reviews_of_older_tasks_keep_the_cap() {
        let mut p = converging_task();
        p.plan_converging = false;
        let out: Vec<Continuation> = [9, 5, 4, 3]
            .iter()
            .map(|n| plan_fails(&mut p, Some(*n)).1)
            .collect();
        assert_eq!(out[3], Continuation::Stops(PlanStop::NotExtended));
        assert_eq!(derive_stage(&p), Some(Stage::StuckPlanReviewLimit));
        for rules in [RoundRules::Cap, RoundRules::Legacy] {
            let mut q = p.clone();
            q.plan_converging = true;
            q.rules = rules;
            assert_eq!(
                q.plan_continuation(*q.failures(Scope::PlanReview).last().unwrap()),
                Continuation::Stops(PlanStop::NotExtended)
            );
        }
    }

    #[test]
    fn an_unreadable_plan_verdict_never_falls() {
        for (before, latest) in [(Some(3), None), (None, Some(1))] {
            let mut p = converging_task();
            for n in [9, 5] {
                plan_fails(&mut p, Some(n));
            }
            plan_fails(&mut p, before);
            let (_, c) = plan_fails(&mut p, latest);
            assert_eq!(c, Continuation::Stops(PlanStop::Unreadable), "{before:?}");
            assert_eq!(derive_stage(&p), Some(Stage::StuckPlanReviewLimit));
        }
    }

    #[test]
    fn the_build_count_ignores_falling_finding_counts() {
        let mut p = failed_reviews(4);
        p.plan_converging = true;
        assert_eq!(derive_stage(&p), Some(Stage::StuckRoundLimit));
        assert!(p.capped(Scope::Build));
    }

    // ---- the design check beside the gate (D-57) ----

    const HEAD: &str = "h";

    fn pc_attempt(mut a: RoleAttempt, plan: i64) -> RoleAttempt {
        a.plan_id = Some(plan);
        a.head_sha = Some(HEAD.into());
        a
    }

    /// A task at plan 1 (steps `cargo test` and `cargo fmt --check`) with `earlier` failed
    /// reviews before a passing one at event 105. The cycle's events are 110 and up.
    fn pc_reviewed(earlier: i64) -> PipelineFacts {
        let mut p = PipelineFacts {
            rules: RoundRules::Agent,
            design_check: true,
            max_failed_rounds: 2,
            ..approved()
        };
        p.plans[0].steps = vec![
            "Run `cargo test`.".to_owned(),
            "Run `cargo fmt --check`.".to_owned(),
        ];
        for i in 0..earlier {
            let at = 11 + i * 10;
            p.attempts
                .push(ended(Role::Builder, "succeeded", at, at + 1));
            p.attempts.push(pc_attempt(
                with_verdict(
                    ended(Role::Reviewer, "succeeded", at + 2, at + 4),
                    false,
                    1,
                    at + 5,
                ),
                1,
            ));
        }
        p.attempts.push(ended(Role::Builder, "succeeded", 100, 101));
        p.attempts.push(pc_attempt(
            with_verdict(ended(Role::Reviewer, "succeeded", 102, 104), true, 1, 105),
            1,
        ));
        p
    }

    fn pc_gate(start: i64, end: i64, ev: i64, pass: bool, plan: i64) -> RoleAttempt {
        let mut a = pc_attempt(
            with_verdict(
                ended(Role::Validator, "succeeded", start, end),
                pass,
                plan,
                ev,
            ),
            plan,
        );
        if let Some(v) = a.verdict.as_mut() {
            v.failed_steps = Some(usize::from(!pass));
        }
        a
    }

    fn pc_check(start: i64, ev: i64, met: bool, plan: i64, reruns: &[&str]) -> RoleAttempt {
        let mut a = pc_attempt(ended(Role::DesignChecker, "succeeded", start, ev), plan);
        a.check = Some(CheckFacts {
            met,
            plan_id: Some(plan),
            event_id: ev,
            reruns: reruns.iter().map(|s| (*s).to_owned()).collect(),
        });
        a
    }

    fn pc_unreported(start: i64, end: i64, plan: i64) -> RoleAttempt {
        pc_attempt(ended(Role::DesignChecker, "succeeded", start, end), plan)
    }

    /// Rules on the gate whose verdict is the newest of `p`: waive its steps, or call them real.
    fn pc_ruled(p: &mut PipelineFacts, real: usize, fixed: usize, at: i64) {
        let facts = AdjudicationFacts {
            id: at,
            real,
            waived: usize::from(real == 0 && fixed == 0),
            fixed,
            signal_ok: true,
            event_id: at,
            ..Default::default()
        };
        let gate = p
            .attempts
            .iter_mut()
            .rfind(|a| a.role == Role::Validator)
            .unwrap();
        let v = gate.verdict.as_mut().unwrap();
        v.refused_steps = Some(1);
        v.adjudicate_on = true;
        v.adjudication = Some(facts.clone());
        let plan = gate.plan_id.unwrap();
        let mut adj = pc_attempt(ended(Role::Adjudicator, "succeeded", at - 4, at), plan);
        adj.adjudication = Some(facts);
        p.attempts.push(adj);
    }

    /// An amendment, plan 2, of the VALIDATION step `fmt`, approved at event 141.
    fn pc_amend(p: &mut PipelineFacts, fmt: &str) {
        let mut amended = plan(2, 140, Some((true, 141)));
        amended.amends = Some(1);
        amended.steps = vec!["Run `cargo test`.".to_owned(), fmt.to_owned()];
        p.plans.push(amended);
    }

    fn pc_sort(p: &mut PipelineFacts) {
        p.attempts.sort_by_key(|a| (a.start_event, a.id));
    }

    #[test]
    fn parallel_check_starts_both_and_is_ready_only_when_both_pass() {
        let mut p = pc_reviewed(0);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingValidation));
        assert!(p.needs_parallel_check());
        p.attempts
            .push(pc_attempt(running(Role::Validator, 110), 1));
        p.attempts
            .push(pc_attempt(running(Role::DesignChecker, 111), 1));
        assert!(!p.needs_parallel_check());
        assert_eq!(derive_stage(&p), Some(Stage::Validating));
        let n = p.attempts.len();
        p.attempts[n - 2] = pc_gate(110, 118, 120, true, 1);
        assert_eq!(derive_stage(&p), Some(Stage::DesignChecking));
        p.attempts[n - 1] = pc_check(111, 130, true, 1, &[]);
        assert_eq!(derive_stage(&p), Some(Stage::Ready));
        assert!(p.failures(Scope::Build).is_empty());

        let mut q = pc_reviewed(0);
        q.attempts
            .push(pc_attempt(running(Role::Validator, 110), 1));
        q.attempts.push(pc_check(111, 115, true, 1, &[]));
        assert_eq!(derive_stage(&q), Some(Stage::Validating), "the check is in");
        q.attempts[n - 2] = pc_gate(110, 118, 120, true, 1);
        assert_eq!(derive_stage(&q), Some(Stage::Ready));
    }

    #[test]
    fn parallel_check_starts_one_only_when_none_runs_or_has_reported() {
        let mut p = pc_reviewed(0);
        assert!(p.needs_parallel_check());
        p.attempts.push(pc_unreported(111, 115, 1));
        assert!(p.needs_parallel_check(), "an ended checker with no report");
        p.attempts.push(pc_check(116, 118, false, 1, &[]));
        assert!(!p.needs_parallel_check(), "a report stands");
        p.design_check = false;
        assert!(!p.needs_parallel_check(), "no result check");
    }

    #[test]
    fn parallel_check_an_unmet_check_before_the_gate_counts_nothing_until_a_gate_judges_it() {
        let mut p = pc_reviewed(1);
        p.attempts
            .push(pc_attempt(running(Role::Validator, 110), 1));
        p.attempts.push(pc_check(111, 115, false, 1, &[]));
        assert!(
            p.failures(Scope::Build).len() == 1,
            "only the earlier failure"
        );
        assert_eq!(p.failed_rounds(), 1);
        assert_eq!(derive_stage(&p), Some(Stage::Validating));

        // The gate fails and counts at once; the check still runs beside it in another case.
        let mut q = pc_reviewed(1);
        q.attempts.push(pc_gate(110, 118, 120, false, 1));
        q.attempts
            .push(pc_attempt(running(Role::DesignChecker, 111), 1));
        assert_eq!(q.failures(Scope::Build), vec![16, 120]);
        assert_eq!(q.failed_rounds(), 2);
        assert_eq!(
            derive_stage(&q),
            Some(Stage::DesignChecking),
            "no decider or cap stage while the check runs"
        );
        let n = q.attempts.len();
        q.attempts[n - 1] = pc_check(111, 130, false, 1, &[]);
        assert_eq!(
            q.failures(Scope::Build),
            vec![16, 120],
            "the check adds nothing"
        );
        assert_eq!(derive_stage(&q), Some(Stage::AwaitingRoundDecision));
        answered(&mut q, RoundChoice::Retry, false, 131);
        assert_eq!(derive_stage(&q), Some(Stage::GateAndCheckFailed));
    }

    #[test]
    fn parallel_check_a_ruling_after_an_unmet_check_keeps_today_s_gate_counts() {
        let mut p = pc_reviewed(0);
        p.attempts.push(pc_gate(110, 118, 120, false, 1));
        p.attempts.push(pc_check(111, 115, false, 1, &[]));
        pc_sort(&mut p);
        {
            let v = p.attempts.iter_mut().find(|a| a.role == Role::Validator);
            let v = v.unwrap().verdict.as_mut().unwrap();
            v.refused_steps = Some(1);
            v.adjudicate_on = true;
        }
        assert_eq!(
            p.failures(Scope::Build),
            vec![120],
            "a failed gate counts at once"
        );
        assert_eq!(
            p.failed_rounds(),
            0,
            "but not in the soft count while a ruling is owed"
        );
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingAdjudication));

        let mut real = p.clone();
        pc_ruled(&mut real, 1, 0, 125);
        pc_sort(&mut real);
        assert_eq!(real.failures(Scope::Build), vec![120]);
        assert_eq!(real.failed_rounds(), 1);
        assert_eq!(derive_stage(&real), Some(Stage::GateAndCheckFailed));

        let mut waived = p.clone();
        pc_ruled(&mut waived, 0, 0, 125);
        pc_sort(&mut waived);
        assert_eq!(
            waived.failures(Scope::Build),
            vec![125],
            "the check counts once the ruling settles the gate, at that point"
        );
        assert_eq!(derive_stage(&waived), Some(Stage::DesignCheckFailed));
    }

    #[test]
    fn parallel_check_both_failing_is_one_failure_and_one_stage() {
        let mut p = pc_reviewed(0);
        p.attempts.push(pc_gate(110, 118, 120, false, 1));
        p.attempts.push(pc_check(111, 125, false, 1, &[]));
        assert_eq!(p.failures(Scope::Build), vec![120]);
        assert_eq!(p.failed_rounds(), 1);
        assert_eq!(derive_stage(&p), Some(Stage::GateAndCheckFailed));
        assert_eq!(p.check_beside(120), Some(125));

        // Counts go from 1 to 2, not 3, when the round before had already failed once.
        let mut q = pc_reviewed(1);
        q.attempts.push(pc_gate(110, 118, 120, false, 1));
        q.attempts.push(pc_check(111, 125, false, 1, &[]));
        assert_eq!(q.failures(Scope::Build).len(), 2);
        assert_eq!(q.failed_rounds(), 2);
    }

    #[test]
    fn parallel_check_the_four_adjudication_cases() {
        for (met, fix) in [(true, false), (false, false), (true, true), (false, true)] {
            let mut p = pc_reviewed(0);
            p.attempts.push(pc_gate(110, 118, 120, false, 1));
            p.attempts.push(pc_check(111, 128, met, 1, &[]));
            if fix {
                pc_ruled(&mut p, 0, 1, 125);
                pc_amend(&mut p, "Run `cargo fmt --check`.");
                p.attempts.push(pc_gate(150, 156, 160, true, 2));
            } else {
                pc_ruled(&mut p, 0, 0, 125);
            }
            pc_sort(&mut p);
            let (stage, failures) = if met {
                (Stage::Ready, 0)
            } else {
                (Stage::DesignCheckFailed, 1)
            };
            assert_eq!(derive_stage(&p), Some(stage), "met {met}, fix {fix}");
            assert_eq!(
                p.failures(Scope::Build).len(),
                failures,
                "met {met}, fix {fix}"
            );
            assert_eq!(
                p.attempts
                    .iter()
                    .filter(|a| a.role == Role::DesignChecker)
                    .count(),
                1,
                "no second checker"
            );
            if !met {
                // The id is where the check began to count, after the gate that judges it.
                let at = if fix { 160 } else { 128 };
                assert_eq!(p.failures(Scope::Build), vec![at]);
            }
        }
    }

    #[test]
    fn parallel_check_a_passed_gate_without_a_check_still_awaits_one() {
        let mut p = pc_reviewed(0);
        p.attempts.push(pc_gate(110, 118, 120, true, 1));
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingDesignCheck));
        p.attempts.push(pc_unreported(121, 125, 1));
        assert_eq!(derive_stage(&p), Some(Stage::DesignCheckIncomplete));
    }

    #[test]
    fn parallel_check_an_amendment_supersedes_only_a_check_that_relied_on_the_step() {
        for (rerun, stands) in [("cargo fmt --check", false), ("cargo test", true)] {
            let mut p = pc_reviewed(0);
            p.attempts.push(pc_gate(110, 118, 120, false, 1));
            p.attempts.push(pc_check(111, 128, true, 1, &[rerun]));
            pc_ruled(&mut p, 0, 1, 125);
            pc_amend(&mut p, "Run `cargo fmt --all --check`.");
            p.attempts.push(pc_gate(150, 156, 160, true, 2));
            pc_sort(&mut p);
            let want = if stands {
                Stage::Ready
            } else {
                Stage::AwaitingDesignCheck
            };
            assert_eq!(derive_stage(&p), Some(want), "rerun {rerun}");
        }
        // Nothing but a gate on the amended revision judges an unmet report of the old one.
        let mut q = pc_reviewed(0);
        q.attempts.push(pc_gate(110, 118, 120, false, 1));
        q.attempts
            .push(pc_check(111, 128, false, 1, &["cargo test"]));
        pc_ruled(&mut q, 0, 1, 125);
        pc_amend(&mut q, "Run `cargo fmt --all --check`.");
        pc_sort(&mut q);
        assert!(q.failures(Scope::Build).is_empty(), "no gate on r2 yet");
        q.attempts.push(pc_gate(150, 156, 160, true, 2));
        assert_eq!(q.failures(Scope::Build), vec![160]);
        assert_eq!(derive_stage(&q), Some(Stage::DesignCheckFailed));
    }

    #[test]
    fn parallel_check_a_head_move_with_a_failed_gate_and_no_report_is_validation_failed() {
        let mut p = pc_reviewed(0);
        p.attempts.push(pc_gate(110, 118, 120, false, 1));
        p.attempts.push(pc_unreported(111, 130, 1));
        p.head_moved.push(135);
        assert_eq!(derive_stage(&p), Some(Stage::ValidationFailed));
        assert_eq!(p.failures(Scope::Build), vec![120], "the gate counts once");
    }

    #[test]
    fn parallel_check_the_cap_waits_for_the_checker_then_stops() {
        for met in [true, false] {
            let mut p = pc_reviewed(3);
            p.attempts.push(pc_gate(110, 118, 120, false, 1));
            p.attempts
                .push(pc_attempt(running(Role::DesignChecker, 111), 1));
            assert_eq!(p.failures(Scope::Build).len(), 4);
            assert_eq!(derive_stage(&p), Some(Stage::DesignChecking));
            let n = p.attempts.len();
            p.attempts[n - 1] = pc_check(111, 130, met, 1, &[]);
            assert_eq!(derive_stage(&p), Some(Stage::StuckRoundLimit), "met {met}");
        }
    }

    #[test]
    fn parallel_check_an_amended_gate_that_has_not_started_is_awaited_while_the_check_runs() {
        let mut p = pc_reviewed(0);
        p.attempts
            .push(pc_attempt(running(Role::DesignChecker, 111), 1));
        p.attempts
            .push(pc_attempt(ended(Role::Validator, "succeeded", 110, 115), 1));
        pc_sort(&mut p);
        assert_eq!(derive_stage(&p), Some(Stage::ValidationIncomplete));
        pc_amend(&mut p, "Run `cargo fmt --all --check`.");
        assert_eq!(
            derive_stage(&p),
            Some(Stage::AwaitingValidation),
            "the amended gate is started by an advance, whatever the check does"
        );
        assert!(!p.needs_parallel_check(), "the check runs already");
    }

    #[test]
    fn parallel_check_a_gate_that_ends_without_a_verdict_is_validation_incomplete() {
        let mut p = pc_reviewed(0);
        p.attempts
            .push(pc_attempt(ended(Role::Validator, "failed", 110, 115), 1));
        p.attempts
            .push(pc_attempt(running(Role::DesignChecker, 111), 1));
        assert_eq!(derive_stage(&p), Some(Stage::ValidationIncomplete));
    }

    /// A check that reports before a counted gate failure and counts only after an amendment's
    /// gate passes is the newest failure, so the failure before it stays unanswered.
    #[test]
    fn parallel_check_a_late_counting_check_is_the_newest_failure() {
        let build = |earlier: i64| {
            let mut p = pc_reviewed(earlier);
            p.attempts.push(pc_check(111, 115, false, 1, &[]));
            p.attempts.push(pc_gate(110, 118, 120, false, 1));
            pc_sort(&mut p);
            p
        };
        // At the soft limit: one earlier failure, then the gate's.
        let mut p = build(1);
        assert_eq!(p.failures(Scope::Build), vec![16, 120]);
        assert_eq!(derive_stage(&p), Some(Stage::AwaitingRoundDecision));
        answered(&mut p, RoundChoice::Retry, false, 122);
        assert_eq!(derive_stage(&p), Some(Stage::GateAndCheckFailed));
        pc_amend(&mut p, "Run `cargo fmt --check`.");
        p.attempts.push(pc_gate(150, 156, 160, true, 2));
        assert_eq!(p.failures(Scope::Build), vec![16, 120, 160]);
        assert!(
            p.answer(Scope::Build, 160).is_none(),
            "the retry answered the gate"
        );
        assert_eq!(
            derive_stage(&p),
            Some(Stage::AwaitingRoundDecision),
            "the soft limit stops the check's failure"
        );

        // At the cap: three earlier failures, the gate's the 4th, with the user's retry on it.
        let mut q = build(2);
        assert_eq!(q.failures(Scope::Build).len(), 3);
        answered(&mut q, RoundChoice::Retry, false, 122);
        pc_amend(&mut q, "Run `cargo fmt --check`.");
        q.attempts.push(pc_gate(150, 156, 160, true, 2));
        assert_eq!(q.failures(Scope::Build).len(), 4);
        assert_eq!(q.failures(Scope::Build).last(), Some(&160));
        assert_eq!(derive_stage(&q), Some(Stage::StuckRoundLimit));
        assert!(q.capped(Scope::Build));

        // The user allows the 4th; the 5th failure stops again.
        q.decisions.push(RoundDecisionFacts {
            scope: Scope::Build,
            choice: RoundChoice::Retry,
            by_user: true,
            failure: 160,
            event_id: 165,
        });
        assert_eq!(derive_stage(&q), Some(Stage::DesignCheckFailed));
        q.attempts.push(ended(Role::Builder, "succeeded", 170, 171));
        q.attempts.push(pc_attempt(
            with_verdict(ended(Role::Reviewer, "succeeded", 172, 174), false, 2, 175),
            2,
        ));
        assert_eq!(q.failures(Scope::Build).len(), 5);
        assert_eq!(derive_stage(&q), Some(Stage::StuckRoundLimit));
    }

    /// Every cycle the parallel order can produce counts and stops as today's serial order does.
    #[test]
    fn parallel_check_matches_serial_order() {
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut draw = move |n: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % n
        };
        let same_stage = |s: Option<Stage>| match s {
            Some(Stage::GateAndCheckFailed) => Some(Stage::ValidationFailed),
            // A checker of the superseded revision with no report is started again.
            Some(Stage::DesignCheckIncomplete) => Some(Stage::AwaitingDesignCheck),
            other => other,
        };
        for _ in 0..1000 {
            let earlier = draw(4) as i64;
            let gate_kind = draw(6);
            let check_kind = draw(3);
            let position = draw(3);
            // The gate's events: 110 start, 120 verdict, a ruling at 125, an amended gate to 136.
            let settles = |kind| matches!(kind, 0 | 2 | 4 | 5);
            let retried = draw(2) == 1 && matches!(gate_kind, 1 | 3 | 5);
            let gate_events = |p: &mut PipelineFacts| {
                let mut g = pc_gate(110, 118, 120, gate_kind == 0, 1);
                if gate_kind == 1 {
                    g.verdict.as_mut().unwrap().failed_steps = Some(1);
                }
                p.attempts.push(g);
                match gate_kind {
                    2 => pc_ruled(p, 0, 0, 125),
                    3 => pc_ruled(p, 1, 0, 125),
                    4 => {
                        pc_ruled(p, 0, 1, 125);
                        pc_amend(p, "Run `cargo fmt --check`.");
                        p.attempts.push(pc_gate(150, 156, 160, true, 2));
                    }
                    // A failed gate with a retry on it, then an amendment whose gate passes.
                    5 => {
                        pc_amend(p, "Run `cargo fmt --check`.");
                        p.attempts.push(pc_gate(150, 156, 160, true, 2));
                    }
                    _ => {}
                }
            };
            let report = |start: i64, at: i64| match check_kind {
                0 => Some(pc_check(start, at, true, 1, &[])),
                1 => Some(pc_check(start, at, false, 1, &[])),
                _ => None,
            };
            let mut parallel = pc_reviewed(earlier);
            gate_events(&mut parallel);
            let at = [115, 122, 170][position as usize];
            parallel
                .attempts
                .push(report(111, at).unwrap_or_else(|| pc_unreported(111, at, 1)));
            pc_sort(&mut parallel);

            let mut serial = pc_reviewed(earlier);
            gate_events(&mut serial);
            if settles(gate_kind) {
                let start = if gate_kind >= 4 { 170 } else { 130 };
                let mut c =
                    report(start, start + 5).unwrap_or_else(|| pc_unreported(start, start + 5, 1));
                if gate_kind >= 4 {
                    c = report(start, start + 5)
                        .map(|mut c| {
                            c.plan_id = Some(2);
                            c.check.as_mut().unwrap().plan_id = Some(2);
                            c
                        })
                        .unwrap_or_else(|| pc_unreported(start, start + 5, 2));
                }
                serial.attempts.push(c);
            }
            pc_sort(&mut serial);
            if retried {
                for p in [&mut parallel, &mut serial] {
                    p.decisions.push(RoundDecisionFacts {
                        scope: Scope::Build,
                        choice: RoundChoice::Retry,
                        by_user: false,
                        failure: 120,
                        event_id: 122,
                    });
                }
            }

            let what = format!(
                "{earlier} earlier, gate {gate_kind}, check {check_kind} at {at}, retried {retried}"
            );
            assert_eq!(
                parallel.failures(Scope::Build).len(),
                serial.failures(Scope::Build).len(),
                "{what}"
            );
            assert_eq!(parallel.failed_rounds(), serial.failed_rounds(), "{what}");
            assert_eq!(
                parallel.capped(Scope::Build),
                serial.capped(Scope::Build),
                "{what}"
            );
            assert_eq!(
                same_stage(derive_stage(&parallel)),
                same_stage(derive_stage(&serial)),
                "{what}"
            );
            // The newest failure is the same kind of event: a gate's, or the check's.
            let newest = |p: &PipelineFacts| {
                p.failures(Scope::Build).last().map(|f| {
                    (
                        p.counted_check(*f).is_some(),
                        p.answer(Scope::Build, *f).is_some(),
                    )
                })
            };
            assert_eq!(newest(&parallel), newest(&serial), "{what}");
        }
    }
}
