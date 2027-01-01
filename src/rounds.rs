//! The failed-round limit (D-36): the round decider, the user's allowances and replans, and the
//! failures they answer.

use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::app::{self, Ctx, Dispatch, Placement, RunAs, resolve_task};
use crate::config::{self, ConfigRole, Overrides};
use crate::flow::{self, TaskRow, load_task, plan_row, read_input, require_open};
use crate::needs::Decider;
use crate::pipeline::{
    self, Continuation, PipelineFacts, ReviewReport, Role, RoundChoice, RoundRules, Scope, Stage,
    StepOutcome, ValidationReport,
};
use crate::relay::{self, Delivery};
use crate::status::AttemptFacts;
use crate::{design, interrupt, lean, plan_review, spec, store};

const MAX_DECISION_BYTES: usize = 16 * 1024;
const MAX_REASON_CHARS: usize = 2000;
const QUOTE_CHARS: std::ops::RangeInclusive<usize> = 20..=500;

// ---- the failures -------------------------------------------------------------------------

/// One blocking finding, or one real failed gate step.
#[derive(Debug, Clone, Default)]
pub(crate) struct Item {
    /// The plan's text of a gate step; `None` for a review finding.
    step: Option<String>,
    /// The worker's words a progress quote is matched against.
    compare: String,
    show: String,
}

/// One counted failure of a scope.
#[derive(Debug, Clone)]
pub(crate) struct Round {
    /// 1-based among the scope's counted failures.
    n: usize,
    /// The verdict event of the failure.
    event: i64,
    what: &'static str,
    rev: i64,
    gate: bool,
    items: Vec<Item>,
    /// The step texts of the plan a gate ran; empty for a review.
    steps: Vec<String>,
}

impl Round {
    fn id(&self, i: usize) -> String {
        format!("r{}.{}", self.n, i + 1)
    }
}

fn finding_items(report: &ReviewReport) -> Vec<Item> {
    report
        .findings
        .iter()
        .filter(|f| f.severity.is_blocking())
        .map(|f| Item {
            step: None,
            compare: format!("{}\n{}", f.summary, f.detail),
            show: format!(
                "[{}] {} {} - {}{}",
                flow::ser(&f.severity),
                flow::ser(&f.area),
                f.location,
                f.summary,
                indented(&f.detail)
            ),
        })
        .collect()
}

fn indented(text: &str) -> String {
    text.trim().lines().map(|l| format!("\n    {l}")).collect()
}

fn gate_items(
    conn: &Connection,
    attempt_id: i64,
    report: &ValidationReport,
    steps: &[String],
) -> Result<Vec<Item>> {
    let ruled = crate::adjudicate::real_set(conn, attempt_id)?;
    Ok(report
        .steps
        .iter()
        .filter(|s| match &ruled {
            Some(real) => real.contains(&s.step),
            None => matches!(s.result, StepOutcome::Fail | StepOutcome::Refused),
        })
        .map(|s| {
            let text = steps.get(s.step - 1).cloned().unwrap_or_default();
            Item {
                show: format!(
                    "Step {}: {}{}",
                    s.step,
                    text.lines().next().unwrap_or(""),
                    indented(&s.evidence)
                ),
                compare: s.evidence.clone(),
                step: Some(text),
            }
        })
        .collect())
}

fn task_id_of(conn: &Connection, event: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT task_id FROM task_event WHERE id = ?1",
        params![event],
        |r| r.get(0),
    )?)
}

/// Every counted failure of `scope`, oldest first.
pub(crate) fn failures(
    conn: &Connection,
    facts: &PipelineFacts,
    scope: Scope,
) -> Result<Vec<Round>> {
    let mut out = Vec::new();
    for (i, event) in facts.failures(scope).into_iter().enumerate() {
        let n = i + 1;
        out.push(match scope {
            Scope::PlanReview => {
                let (body, rev): (String, i64) = conn.query_row(
                    "SELECT v.body, p.revision FROM plan_verdict v JOIN plan p ON p.id = v.plan_id
                     WHERE v.event_id = ?1",
                    params![event],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                Round {
                    n,
                    event,
                    what: "plan review",
                    rev,
                    gate: false,
                    items: finding_items(&ReviewReport::from_stored(&body)?),
                    steps: Vec::new(),
                }
            }
            Scope::Build if !facts.keeps_of(event).is_empty() => {
                let task = task_id_of(conn, event)?;
                let first = facts.keeps_of(event)[0].event_id;
                let kept = crate::supersede::kept_events(conn, task)?
                    .into_iter()
                    .find(|k| k.event_id == first)
                    .context("a kept decision has no event")?;
                let rev = crate::supersede::rated(conn, task, &kept.key, kept.rating)?
                    .context("a kept decision's rating is gone")?
                    .rev;
                Round {
                    n,
                    event,
                    what: "kept decision",
                    rev,
                    gate: false,
                    items: crate::supersede::kept_items(conn, task, facts, event)?
                        .into_iter()
                        .map(|k| Item {
                            step: None,
                            compare: k.compare,
                            show: k.show,
                        })
                        .collect(),
                    steps: Vec::new(),
                }
            }
            Scope::Build if let Some(counted) = facts.counted_check(event) => {
                let c = crate::check::by_event(conn, counted.check_event)?
                    .context("a counted design check has no report")?;
                // The gate that judges the check ran again, so a step it no longer fails is gone.
                let steps = facts
                    .plans
                    .iter()
                    .find(|p| p.id == counted.gate_plan)
                    .map(|p| p.steps.clone())
                    .unwrap_or_default();
                let rev: i64 = conn.query_row(
                    "SELECT p.revision FROM attempt a JOIN plan p ON p.id = a.plan_id
                     JOIN design_check c ON c.attempt_id = a.id WHERE c.id = ?1",
                    params![c.id],
                    |r| r.get(0),
                )?;
                Round {
                    n,
                    event,
                    what: "design check",
                    rev,
                    gate: true,
                    items: c
                        .unmet_items(conn)?
                        .into_iter()
                        .map(|(show, compare)| Item {
                            step: None,
                            show,
                            compare,
                        })
                        .collect(),
                    steps,
                }
            }
            Scope::Build => {
                let (attempt, role, body, rev, steps): (i64, String, String, i64, String) = conn
                    .query_row(
                        "SELECT v.attempt_id, v.role, v.body, p.revision, p.steps
                         FROM verdict v JOIN plan p ON p.id = v.plan_id WHERE v.event_id = ?1",
                        params![event],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )?;
                let gate = role == "validator";
                let steps: Vec<String> = if gate {
                    serde_json::from_str(&steps)?
                } else {
                    Vec::new()
                };
                let mut items = if gate {
                    gate_items(conn, attempt, &serde_json::from_str(&body)?, &steps)?
                } else {
                    finding_items(&ReviewReport::from_stored(&body)?)
                };
                // The design check that ran beside the gate goes to the builder with it.
                let beside = if gate {
                    facts.check_beside(event)
                } else {
                    None
                };
                if let Some(check) = beside
                    && let Some(c) = crate::check::by_event(conn, check)?
                {
                    items.extend(
                        c.unmet_items(conn)?
                            .into_iter()
                            .map(|(show, compare)| Item {
                                step: None,
                                show,
                                compare,
                            }),
                    );
                }
                Round {
                    n,
                    event,
                    what: match (gate, beside) {
                        (true, Some(_)) => "validation and design check",
                        (true, None) => "validation",
                        _ => "code review",
                    },
                    rev,
                    gate,
                    items,
                    steps,
                }
            }
        });
    }
    Ok(out)
}

/// The failures as a worker reads them; with `ids`, the last two rounds name each item.
fn rounds_text(rounds: &[Round], ids: bool) -> String {
    render_rounds(rounds, ids, |r| {
        format!("Failed round {}: {} of plan r{}", r.n, r.what, r.rev)
    })
}

fn render_rounds(rounds: &[Round], ids: bool, header: impl Fn(&Round) -> String) -> String {
    let mut out = String::new();
    for (i, r) in rounds.iter().enumerate() {
        out.push_str(&header(r));
        out.push('\n');
        let named = ids && i + 2 >= rounds.len();
        for (j, item) in r.items.iter().enumerate() {
            let id = if named {
                format!("{} ", r.id(j))
            } else {
                String::new()
            };
            out.push_str(&format!("  {id}{}\n", item.show));
        }
        out.push('\n');
    }
    out.trim_end().to_owned()
}

/// The blocking findings of the plan reviews with verdict events in `events`, oldest first, each
/// under `Earlier round <n>, plan r<rev>`; empty when none match.
pub(crate) fn earlier_rounds_text(
    conn: &Connection,
    facts: &PipelineFacts,
    events: &[i64],
) -> Result<String> {
    let rounds: Vec<Round> = failures(conn, facts, Scope::PlanReview)?
        .into_iter()
        .filter(|r| events.contains(&r.event))
        .collect();
    Ok(render_rounds(&rounds, false, |r| {
        format!("Earlier round {}, plan r{}", r.n, r.rev)
    }))
}

/// The round decider's reason, as the next worker reads it, when an agent's `retry` answers
/// exactly the failure with verdict event `failure`.
pub(crate) fn retry_advice(
    conn: &Connection,
    facts: &PipelineFacts,
    scope: Scope,
    failure: i64,
) -> Result<Option<String>> {
    let Some(d) = facts
        .answer(scope, failure)
        .filter(|d| !d.by_user && d.choice == RoundChoice::Retry)
    else {
        return Ok(None);
    };
    let Some(n) = facts.failures(scope).iter().position(|e| *e == failure) else {
        return Ok(None);
    };
    let reason: String = conn.query_row(
        "SELECT reason FROM round_decision WHERE event_id = ?1",
        params![d.event_id],
        |r| r.get(0),
    )?;
    let what = match scope {
        Scope::PlanReview => "plan review",
        Scope::Build => "code review or validation",
    };
    Ok(Some(format!(
        "Round decider's advice (retry at failed {what} {} of {}):\n{reason}",
        n + 1,
        facts.round_cap()
    )))
}

// ---- progress -----------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Progress {
    closed: String,
    #[serde(default)]
    quote: Option<String>,
}

/// Collapses whitespace and masks digit runs and hashes, so a new HEAD, line number or duration
/// is not a difference.
fn normalize(s: &str) -> String {
    let chars: Vec<char> = pipeline::collapse_ws(s).chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_hexdigit() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let len = chars[i..]
            .iter()
            .take_while(|c| c.is_ascii_hexdigit())
            .count();
        if len >= 7 {
            out.push('#');
        } else {
            let mut digits = false;
            for c in &chars[i..i + len] {
                if !c.is_ascii_digit() {
                    out.push(*c);
                } else if !digits {
                    out.push('#');
                }
                digits = c.is_ascii_digit();
            }
        }
        i += len;
    }
    out
}

/// `quote` normalised, if it is long enough to identify `text` and part of it.
fn quoted(quote: Option<&str>, text: &str, id: &str) -> Result<String> {
    let quote = normalize(quote.context("progress needs a `quote` of the failure it closed")?);
    let text = normalize(text);
    let len = quote.chars().count();
    let whole = !quote.is_empty() && quote == text;
    if !whole && !QUOTE_CHARS.contains(&len) {
        bail!(
            "the quote is {len} characters after normalising; it needs {} to {}, or the whole \
             text when that is shorter",
            QUOTE_CHARS.start(),
            QUOTE_CHARS.end()
        );
    }
    if !text.contains(&quote) {
        bail!("the quote is not in failure {id}");
    }
    Ok(quote)
}

/// Whether a retry shows progress: a failure of the round before the latest that is now gone.
/// Returns what the decision records.
pub(crate) fn check_progress(
    rounds: &[Round],
    progress: Option<&Progress>,
) -> Result<Option<(String, Option<String>)>> {
    let [.., prev, latest] = rounds else {
        return Ok(None);
    };
    let Some(p) = progress else {
        bail!(
            "a retry needs `progress`: name a failure of round {} that is gone in round {}. If \
             none is gone, choose replan",
            prev.n,
            latest.n
        );
    };
    let Some((_, item)) = prev
        .items
        .iter()
        .enumerate()
        .find(|(i, _)| prev.id(*i) == p.closed)
    else {
        let ids: Vec<String> = (0..prev.items.len()).map(|i| prev.id(i)).collect();
        bail!(
            "`closed` must name a failure of round {}: {}",
            prev.n,
            ids.join(", ")
        );
    };
    let gone = match &item.step {
        Some(step) if latest.gate && latest.steps.contains(step) => {
            let again: Vec<&Item> = latest
                .items
                .iter()
                .filter(|i| i.step.as_ref() == Some(step))
                .collect();
            if again.is_empty() {
                return Ok(Some((p.closed.clone(), None)));
            }
            let quote = quoted(p.quote.as_deref(), &item.compare, &p.closed)?;
            !again.iter().any(|i| normalize(&i.compare).contains(&quote))
        }
        // A reworded step may still fail the same way under its new text.
        Some(_) if latest.gate => {
            let quote = quoted(p.quote.as_deref(), &item.compare, &p.closed)?;
            !latest
                .items
                .iter()
                .any(|i| normalize(&i.compare).contains(&quote))
        }
        // The gate has not run again: whether the quote shows progress is the decider's call.
        Some(_) => {
            quoted(p.quote.as_deref(), &item.compare, &p.closed)?;
            true
        }
        None => {
            let quote = quoted(p.quote.as_deref(), &item.compare, &p.closed)?;
            !latest
                .items
                .iter()
                .any(|i| normalize(&i.compare).contains(&quote))
        }
    };
    if !gone {
        bail!(
            "failure {} is still in round {}: the same failure repeating is no progress. Choose \
             replan",
            p.closed,
            latest.n
        );
    }
    Ok(Some((p.closed.clone(), p.quote.clone())))
}

// ---- the decider --------------------------------------------------------------------------

/// Whether the latest revision still waits for its decision.
fn undecided(facts: &PipelineFacts) -> bool {
    facts.plans.last().is_some_and(|p| p.decision.is_none())
}

/// The scope the limit holds the task at: the plan's while its latest revision is undecided,
/// unless a replan for failed code is still owed.
fn open_scope(facts: &PipelineFacts) -> Scope {
    if undecided(facts) && facts.pending_replan(Scope::Build).is_none() {
        Scope::PlanReview
    } else {
        Scope::Build
    }
}

/// The failures a scope of the task may have before the user is asked.
pub(crate) fn cap_of(conn: &Connection, task_id: i64) -> Result<usize> {
    let rules: String = conn.query_row(
        "SELECT round_rules FROM task WHERE id = ?1",
        params![task_id],
        |r| r.get(0),
    )?;
    Ok(RoundRules::parse(&rules).cap())
}

fn decisions_history(conn: &Connection, task_id: i64) -> Result<String> {
    let cap = cap_of(conn, task_id)?;
    let mut lines: Vec<(i64, String)> = decisions(conn, task_id)?
        .iter()
        .map(|d| {
            (
                d.event_id,
                format!(
                    "{} ({}, by {}, at {} of {cap}): {}\n",
                    d.decision,
                    scope_words(d.scope),
                    match d.by.as_str() {
                        "sr" => "the Director".to_owned(),
                        by => format!("the {by}"),
                    },
                    d.count,
                    d.reason
                ),
            )
        })
        .collect();
    let mut stmt = conn.prepare(
        "SELECT id, coalesce(body, '') FROM task_event
         WHERE task_id = ?1 AND kind = 'plan_review_converging'",
    )?;
    for row in stmt.query_map(params![task_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })? {
        let (id, body) = row?;
        lines.push((
            id,
            format!(
                "continued ({}, by sr, converging): {body}\n",
                scope_words(Scope::PlanReview)
            ),
        ));
    }
    lines.sort_by_key(|(id, _)| *id);
    Ok(lines
        .into_iter()
        .map(|(_, l)| l)
        .collect::<String>()
        .trim_end()
        .to_owned())
}

/// Starts a fresh round decider on the failures of the scope at its limit.
pub(crate) fn start_decider(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &PipelineFacts,
    agent: &str,
    ov: &Overrides,
) -> Result<()> {
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    let (tracked, _) = flow::changes(&worktree)?;
    if !tracked.is_empty() {
        bail!(
            "{}'s worktree has uncommitted tracked changes, so a round decision would be \
             rejected:\n  {}\nThey must be committed through /commit first.",
            t.task_ref,
            tracked.join("\n  ")
        );
    }
    let scope = open_scope(facts);
    let rounds = failures(&ctx.conn, facts, scope)?;
    let newest = *facts
        .failures(scope)
        .last()
        .context("internal: no failure to decide on")?;
    let plan = plan_row(&ctx.conn, t.id, None)?.context("internal: no plan")?;
    let cfg = config::load()?;
    let setting = ov.apply(cfg.role(ConfigRole::RoundDecider))?;
    let rules = lean::rules(&cfg.lean)?;
    let pinned = design::pinned(&ctx.conn, t.id)?.map(|d| d.text);
    let spec_text = spec::render_round_decider(
        &t.info(&worktree, rules.as_deref()),
        &spec::RoundDeciderInfo {
            plan: &plan.info(),
            design: pinned.as_deref(),
            what: scope_words(scope),
            plan_count: facts.failures(Scope::PlanReview).len(),
            build_count: facts.failures(Scope::Build).len(),
            cap: facts.round_cap(),
            left: facts.round_cap().saturating_sub(rounds.len()),
            has_previous: rounds.len() > 1,
            can_approve: scope == Scope::PlanReview
                && approve_refusal(&ctx.conn, t.id, &plan)?.is_none(),
            failures: &rounds_text(&rounds, true),
            decisions: &decisions_history(&ctx.conn, t.id)?,
            interrupts: &interrupt::history(&ctx.conn, t.id)?,
        },
    )?;
    let loose = flow::loose_snapshot(&ctx.conn, t.id, &worktree)?;
    let head = flow::task_head(&ctx.conn, t.id, &worktree)?;
    let path = app::write_spec(&ctx.data_dir(), &t.task_ref, &spec_text)?;
    let started = app::dispatch_worker(
        ctx,
        &Dispatch {
            task_id: t.id,
            run_as: RunAs::setting(&setting),
            worktree: &worktree,
            run_id: &run_id,
            role: Role::RoundDecider,
            spec_path: Some(&path),
            task_title: format!("{}: round decision", t.task_ref),
            retry: None,
            // Always a fresh session: neither the builder's nor a reviewer's.
            placement: Placement::Agent {
                agent,
                keep_open: false,
            },
            plan_id: Some(plan.id),
            doc_id: None,
            base_sha: None,
            base_pin: None,
            head_sha: Some(&head),
            untracked_at_start: Some(&loose),
            decision_snapshot_id: None,
        },
    )?;
    store::add_event(
        &ctx.conn,
        t.id,
        Some(started.attempt_id),
        "round_decider_scope",
        "sr",
        Some(&format!("{} {newest}", scope.as_str())),
        None,
    )?;
    outln!(
        "{} round decider started for the failed {} ({} on {} effort {}): {}",
        t.task_ref,
        scope_words(scope),
        ConfigRole::RoundDecider,
        setting.model,
        setting.effort,
        started.dispatch_id
    );
    outln!("lean      {}", started.lean);
    outln!("build     {}", started.build);
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    decision: RoundChoice,
    reason: String,
    #[serde(default)]
    progress: Option<Progress>,
}

fn attempt_open(conn: &Connection, aid: i64, dispatch: &str) -> Result<()> {
    let (decided, rejected): (bool, bool) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM round_decision WHERE attempt_id = ?1),
                EXISTS(SELECT 1 FROM task_event WHERE attempt_id = ?1 AND kind = 'verdict_rejected')",
        params![aid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if decided {
        bail!("dispatch {dispatch} already submitted its decision");
    }
    if rejected {
        bail!(
            "dispatch {dispatch} had its decision rejected, so this attempt has ended without \
             one; report with worker_done"
        );
    }
    Ok(())
}

/// `sr round decide`.
pub fn decide(ctx: &mut Ctx, dispatch: &str, file: &Path) -> Result<()> {
    // Learns the terminals of running workers before the caller's is checked.
    ctx.ingest();
    type Row = (i64, i64, Option<String>, AttemptFacts);
    let row: Option<Row> = ctx
        .conn
        .query_row(
            "SELECT a.id, a.task_id, a.head_sha, a.outcome, a.orca_state, a.liveness
             FROM attempt a WHERE a.orca_dispatch_id = ?1 AND a.role = 'round_decider'",
            params![dispatch],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    AttemptFacts::from_columns(r, 3)?,
                ))
            },
        )
        .optional()?;
    let (aid, task_id, head_sha, facts) =
        row.with_context(|| format!("dispatch {dispatch} is not a round decider"))?;
    if let Ok((here, _)) = resolve_task(&ctx.conn, None)
        && here != task_id
    {
        bail!("dispatch {dispatch} belongs to T-{task_id}, not T-{here}");
    }
    if !facts.is_running() {
        bail!("dispatch {dispatch} has already ended; decide before worker_done");
    }
    attempt_open(&ctx.conn, aid, dispatch)?;
    let head_sha = head_sha.context("internal: this attempt has no commit")?;
    let t = load_task(&ctx.conn, task_id)?;
    require_open(&ctx.conn, &t)?;
    plan_review::refuse_foreign_terminal(&ctx.conn, aid, "round decider")?;
    let raw = read_input(file, MAX_DECISION_BYTES, "decision")?;
    let answer: Answer = serde_json::from_str(&raw).map_err(|e| {
        anyhow::anyhow!(
            "not a round decision ({e}); want {{\"decision\":\"retry|replan|approve_plan|ask_user\",\
             \"reason\":\"...\",\"progress\":{{\"closed\":\"r2.1\",\"quote\":\"...\"}}}}"
        )
    })?;
    let reason = answer.reason.trim();
    if reason.is_empty() || reason.chars().count() > MAX_REASON_CHARS {
        bail!("`reason` is required, at most {MAX_REASON_CHARS} characters");
    }
    let worktree = t.worktree()?.to_owned();

    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    attempt_open(&tx, aid, dispatch)?;
    require_open(&tx, &t)?;
    if let Some(why) = flow::judged_state_problem(&tx, task_id, &worktree, &head_sha)? {
        store::add_event(
            &tx,
            task_id,
            Some(aid),
            "verdict_rejected",
            "sr",
            Some(&format!("round decision from {dispatch} rejected: {why}")),
            None,
        )?;
        tx.commit()?;
        bail!(
            "decision rejected: {why}. A round decider never changes the worktree; this attempt \
             has ended, so report with worker_done"
        );
    }
    let started: String = tx.query_row(
        "SELECT body FROM task_event WHERE attempt_id = ?1 AND kind = 'round_decider_scope'",
        params![aid],
        |r| r.get(0),
    )?;
    let (scope, failure) = started
        .split_once(' ')
        .and_then(|(s, f)| Some((Scope::parse(s)?, f.parse::<i64>().ok()?)))
        .context("internal: bad round decider scope")?;
    let facts = pipeline::load(&tx, task_id)?;
    let counted = facts.failures(scope);
    let cap = facts.round_cap();
    if counted.len() >= cap {
        bail!(
            "{} has {} failed {}, at the cap of {cap}: only the user can allow more",
            t.task_ref,
            counted.len(),
            scope_words(scope)
        );
    }
    if counted.last() != Some(&failure)
        || facts.answer(scope, failure).is_some()
        || (scope == Scope::PlanReview && facts.plan_decided_since(failure))
    {
        bail!(
            "the failure this decider was started for is no longer the one waiting; this \
             decision is void, so report with worker_done"
        );
    }
    let progress = match answer.decision {
        RoundChoice::Retry => {
            check_progress(&failures(&tx, &facts, scope)?, answer.progress.as_ref())?
        }
        _ => None,
    };
    let by = format!("round-decider:{dispatch}");
    let plan = if answer.decision == RoundChoice::ApprovePlan {
        if scope != Scope::PlanReview {
            bail!("`approve_plan` is only for failed plan reviews; choose retry or replan");
        }
        let plan = plan_row(&tx, task_id, None)?.context("internal: no plan")?;
        if let Some(why) = approve_refusal(&tx, task_id, &plan)? {
            bail!("`approve_plan` is refused: {why}; choose another decision");
        }
        Some(plan)
    } else {
        None
    };
    let ev = store::add_event(
        &tx,
        task_id,
        Some(aid),
        "round_decided",
        &by,
        Some(&format!(
            "{} ({}, {} of {cap}): {reason}",
            answer.decision.as_str(),
            scope_words(scope),
            counted.len()
        )),
        None,
    )?;
    insert(
        &tx,
        &New {
            task_id,
            scope,
            choice: answer.decision,
            by: "agent",
            actor: &by,
            attempt_id: Some(aid),
            failure,
            count: counted.len(),
            reason,
            progress,
            event_id: ev,
        },
    )?;
    if let Some(plan) = &plan {
        plan_review::approve_for_build(&tx, task_id, plan, aid, &by)?;
    }
    tx.commit()?;
    outln!(
        "{} round decision recorded: {}",
        t.task_ref,
        answer.decision.as_str()
    );
    outln!("Now report with `orca orchestration send --type worker_done`.");
    Ok(())
}

/// Why a round decider may not approve `plan`, whose review failed; `None` when it may.
fn approve_refusal(
    conn: &Connection,
    task_id: i64,
    plan: &flow::PlanRow,
) -> Result<Option<String>> {
    if !interrupt::is_auto(conn, task_id)? {
        return Ok(Some("the user approves this task's plans".to_owned()));
    }
    if plan.amends.is_some() {
        return Ok(Some("the revision only amends VALIDATION".to_owned()));
    }
    let open = interrupt::open_of(conn, task_id)?;
    if !open.is_empty() {
        return Ok(Some(format!(
            "the user has not answered {}",
            interrupt::names(&open)
        )));
    }
    if let Some(by) = design::pinned(conn, task_id)?.and_then(|d| d.replaced_by) {
        return Ok(Some(format!("design {by} replaced this task's design")));
    }
    let body: Option<String> = conn
        .query_row(
            "SELECT body FROM plan_verdict WHERE plan_id = ?1 AND result = 'fail'
             ORDER BY id DESC LIMIT 1",
            params![plan.id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(body) = body else {
        return Ok(Some("no failed review of the latest revision".to_owned()));
    };
    // Approval fixes VALIDATION, so a check that proves nothing cannot be left to the build.
    Ok(ReviewReport::from_stored(&body)?
        .findings
        .iter()
        .any(|f| f.severity.is_blocking() && f.test_proves_nothing == Some(true))
        .then(|| "a finding says a test proves nothing, which the build cannot fix".to_owned()))
}

struct New<'a> {
    task_id: i64,
    scope: Scope,
    choice: RoundChoice,
    /// `agent`, `user` or `sr`, as `round_decision.decided_by` holds it.
    by: &'static str,
    actor: &'a str,
    attempt_id: Option<i64>,
    failure: i64,
    count: usize,
    reason: &'a str,
    progress: Option<(String, Option<String>)>,
    event_id: i64,
}

fn insert(conn: &Connection, d: &New<'_>) -> Result<()> {
    let (closed, quote) = d
        .progress
        .clone()
        .map_or((None, None), |(c, q)| (Some(c), q));
    conn.execute(
        "INSERT INTO round_decision(task_id, scope, decision, decided_by, actor, attempt_id,
                                    plan_id, failure_event_id, lifetime_count, reason, closed,
                                    quote, event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6,
                 (SELECT id FROM plan WHERE task_id = ?1 ORDER BY revision DESC LIMIT 1),
                 ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            d.task_id,
            d.scope.as_str(),
            d.choice.as_str(),
            d.by,
            d.actor,
            d.attempt_id,
            d.failure,
            d.count as i64,
            d.reason,
            closed,
            quote,
            d.event_id
        ],
    )?;
    Ok(())
}

// ---- the user -----------------------------------------------------------------------------

/// What the user allowed: one more round, or a new plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Allowed {
    Round,
    Replan,
}

/// Why `by` may not allow a round or a replan of a task at `stage`; `None` when it may.
/// `asked` is whether a round decider asks the user, and `past` whether the scope is at its cap.
pub(crate) fn allow_refusal(
    stage: Stage,
    asked: bool,
    past: bool,
    by: &Decider,
) -> Option<&'static str> {
    if by.is_user() || stage == Stage::StuckNoVerdict {
        None
    } else if !matches!(stage, Stage::StuckRoundLimit | Stage::StuckPlanReviewLimit) {
        Some("a round decider decides this; `sr task advance` starts it")
    } else if asked {
        Some("the round decider found something only the user decides")
    } else if past {
        Some("the task is at its cap: ask the user")
    } else {
        None
    }
}

/// Whether the newest failure of the scope at `stage` has a decider that asks the user, and
/// whether the scope is at its cap.
pub(crate) fn limit_state(facts: &PipelineFacts, stage: Stage) -> (bool, bool) {
    let scope = scope_at(facts, stage);
    let failures = facts.failures(scope);
    let asked = failures
        .last()
        .and_then(|f| facts.answer(scope, *f))
        .is_some_and(|d| d.choice == RoundChoice::AskUser);
    (asked, failures.len() >= facts.round_cap())
}

/// Records that `by` allowed a round or chose a replan at `stage`. `answers` is the scope
/// and its counted failures, oldest first, where a decision is recorded per failure.
pub(crate) fn record_allowed(
    conn: &Connection,
    task_id: i64,
    stage: Stage,
    allowed: Allowed,
    by: &Decider,
    answers: Option<(Scope, Vec<i64>)>,
) -> Result<()> {
    let (choice, what) = match allowed {
        Allowed::Round => (RoundChoice::Retry, "allowed another round"),
        Allowed::Replan => (RoundChoice::Replan, "chose a replan"),
    };
    let ev = store::add_event(
        conn,
        task_id,
        None,
        "round_limit_override",
        by.actor(),
        Some(&match by {
            Decider::User => format!("the user {what} at {stage}, recorded by the Director"),
            Decider::Director(why) => format!("{} {what} at {stage}: {why}", by.who()),
        }),
        None,
    )?;
    if let Some((scope, counted)) = answers
        && let Some(failure) = counted.last()
    {
        insert(
            conn,
            &New {
                task_id,
                scope,
                choice,
                by: if by.is_user() { "user" } else { "sr" },
                actor: by.actor(),
                attempt_id: None,
                failure: *failure,
                count: counted.len(),
                reason: &match by {
                    Decider::User => format!("the user {what}"),
                    Decider::Director(why) => format!("{} {what}: {why}", by.who()),
                },
                progress: None,
                event_id: ev,
            },
        )?;
    }
    Ok(())
}

/// The scope a user's answer at `stage` is about.
pub(crate) fn scope_at(facts: &PipelineFacts, stage: Stage) -> Scope {
    match stage {
        Stage::StuckPlanReviewLimit => Scope::PlanReview,
        Stage::StuckRoundLimit => Scope::Build,
        _ => open_scope(facts),
    }
}

/// What a user's `--allow-another-round` or `--replan` at `stage` answers. Nothing at
/// `stuck_no_verdict`, which is not about a failure.
pub(crate) fn answered_by_user(facts: &PipelineFacts, stage: Stage) -> Option<(Scope, Vec<i64>)> {
    if facts.rules == RoundRules::Legacy || stage == Stage::StuckNoVerdict {
        return None;
    }
    let scope = scope_at(facts, stage);
    Some((scope, facts.failures(scope)))
}

/// `sr plan request-changes` at a plan review limit is the user's replan.
pub(crate) fn changes_answer(facts: &PipelineFacts) -> Option<(Stage, Vec<i64>)> {
    if facts.rules != RoundRules::Agent || open_scope(facts) != Scope::PlanReview {
        return None;
    }
    let stage = pipeline::derive_stage(facts)?;
    matches!(
        stage,
        Stage::StuckPlanReviewLimit
            | Stage::AwaitingRoundDecision
            | Stage::DecidingRound
            | Stage::RoundDecisionIncomplete
    )
    .then(|| (stage, facts.failures(Scope::PlanReview)))
}

// ---- replan -------------------------------------------------------------------------------

/// The pending replan as its author reads it, with the revision it replaces.
pub(crate) fn replan_block(
    conn: &Connection,
    task_id: i64,
    facts: &PipelineFacts,
) -> Result<Option<(i64, String, String)>> {
    let scope = open_scope(facts);
    let Some(d) = facts.pending_replan(scope) else {
        return Ok(None);
    };
    let (reason, by): (String, String) = conn.query_row(
        "SELECT reason, decided_by FROM round_decision WHERE event_id = ?1",
        params![d.event_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let plan = plan_row(conn, task_id, None)?.context("internal: no plan")?;
    let by = match by.as_str() {
        "user" => "the user",
        "agent" => "the round decider",
        _ => "the Director",
    };
    let text = format!(
        "Why ({by}): {reason}\n\n{}",
        rounds_text(&failures(conn, facts, scope)?, false)
    );
    Ok(Some((plan.revision, plan.sha256, text)))
}

/// Hands the replan to a planner: the author waiting on a failed plan review, else a fresh one.
pub(crate) fn replan(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &PipelineFacts,
    agent: &str,
    ov: &Overrides,
) -> Result<()> {
    let (rev, sha, block) =
        replan_block(&ctx.conn, t.id, facts)?.context("internal: no replan to send")?;
    let info = spec::ReplanInfo {
        rev,
        sha: &sha,
        block: &block,
    };
    // An author may still wait on a revision it has heard no decision on.
    if undecided(facts) || facts.relay_pending() {
        let plan = plan_row(&ctx.conn, t.id, None)?.context("internal: no plan")?;
        let sent = relay::deliver(
            ctx,
            t,
            plan.attempt_id,
            plan.about(),
            &format!("sr: {} replan of r{rev}", t.task_ref),
            &spec::render_replan(&info)?,
        )?;
        if !matches!(sent, Delivery::NotRunning) {
            record_sent(&ctx.conn, t, plan.attempt_id, rev, &sent.describe())?;
            return Ok(());
        }
    }
    if facts
        .attempts
        .iter()
        .any(|a| a.role == Role::Builder && a.facts.is_running())
    {
        bail!(
            "{}'s author is running but cannot be told; wait for it to end, then run `sr task \
             advance {}` again",
            t.task_ref,
            t.task_ref
        );
    }
    let started =
        plan_review::start_author(ctx, t, agent, ov, plan_review::AuthorBlock::Replan(&info))?;
    record_sent(
        &ctx.conn,
        t,
        Some(started.attempt_id),
        rev,
        &format!("sent to a fresh author {}", started.dispatch_id),
    )
}

/// `plan_findings_sent`, so the author counts as told and no longer waiting.
pub(crate) fn record_sent(
    conn: &Connection,
    t: &TaskRow,
    attempt: Option<i64>,
    rev: i64,
    how: &str,
) -> Result<()> {
    store::add_event(
        conn,
        t.id,
        attempt,
        "plan_findings_sent",
        "sr",
        Some(&format!("replan of r{rev} {how}")),
        None,
    )?;
    outln!("{} replan of r{rev} {how}", t.task_ref);
    Ok(())
}

// ---- show ---------------------------------------------------------------------------------

pub(crate) fn scope_words(scope: Scope) -> &'static str {
    match scope {
        Scope::PlanReview => "plan reviews",
        Scope::Build => "code reviews and validation",
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DecisionView {
    pub scope: Scope,
    pub decision: String,
    /// `agent`, `user` or `sr`.
    pub by: String,
    pub actor: String,
    /// The decider's words, untrusted.
    pub reason: String,
    pub count: i64,
    pub closed: Option<String>,
    pub quote: Option<String>,
    pub at: String,
    /// The event that recorded it; orders it among the task's other events.
    #[serde(skip)]
    pub event_id: i64,
}

pub(crate) fn decisions(conn: &Connection, task_id: i64) -> Result<Vec<DecisionView>> {
    let rows = conn
        .prepare(
            "SELECT scope, decision, decided_by, actor, reason, lifetime_count, closed, quote,
                    decided_at, event_id
             FROM round_decision WHERE task_id = ?1 ORDER BY id",
        )?
        .query_map(params![task_id], |r| {
            Ok(DecisionView {
                scope: if r.get::<_, String>(0)? == "plan_review" {
                    Scope::PlanReview
                } else {
                    Scope::Build
                },
                decision: r.get(1)?,
                by: r.get(2)?,
                actor: r.get(3)?,
                reason: r.get(4)?,
                count: r.get(5)?,
                closed: r.get(6)?,
                quote: r.get(7)?,
                at: r.get(8)?,
                event_id: r.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// The two counts and the decisions, for `sr task show`.
#[derive(Debug, Clone, Serialize)]
pub struct RoundsView {
    pub plan_reviews: usize,
    pub code_and_validation: usize,
    pub cap: usize,
    /// The failing counts of the last two plan reviews while sr continues them on its own.
    pub plan_converging: Option<ConvergingView>,
    pub decisions: Vec<DecisionView>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct ConvergingView {
    pub previous: usize,
    pub latest: usize,
}

/// `None` on a task under the old flow, which has no cap.
pub(crate) fn view(
    conn: &Connection,
    facts: &PipelineFacts,
    id: i64,
) -> Result<Option<RoundsView>> {
    if facts.rules == RoundRules::Legacy {
        return Ok(None);
    }
    Ok(Some(RoundsView {
        plan_reviews: facts.failures(Scope::PlanReview).len(),
        code_and_validation: facts.failures(Scope::Build).len(),
        cap: facts.round_cap(),
        plan_converging: converging_view(facts),
        decisions: decisions(conn, id)?,
    }))
}

/// The counts of the newest failed plan review while sr continues it without the user.
fn converging_view(facts: &PipelineFacts) -> Option<ConvergingView> {
    let newest = *facts.failures(Scope::PlanReview).last()?;
    if !facts.converging.contains(&newest) || facts.plan_decided_since(newest) {
        return None;
    }
    match facts.plan_continuation(newest) {
        Continuation::Continues {
            previous, latest, ..
        } => Some(ConvergingView { previous, latest }),
        Continuation::Stops(_) => None,
    }
}

pub(crate) fn print_counts(v: &RoundsView) {
    match v.plan_converging {
        Some(c) => outln!(
            "rounds     plan reviews {} (converging: {} then {} failing findings, stops at {}), \
             code reviews and validation {} of {}",
            v.plan_reviews,
            c.previous,
            c.latest,
            v.cap,
            v.code_and_validation,
            v.cap
        ),
        None => outln!(
            "rounds     plan reviews {} of {cap}, code reviews and validation {} of {cap}",
            v.plan_reviews,
            v.code_and_validation,
            cap = v.cap
        ),
    }
}

/// When the Director allows a round itself at a stop the user is not needed for.
pub(crate) fn own_round_text(r: &str) -> String {
    format!(
        "Below the cap, or when workers ended without a verdict, do not ask: `sr task advance {r} \
         --allow-another-round --director \"<why>\"`"
    )
}

/// Why the limit of an agent task's stage is the user's, and what they can do.
pub(crate) fn stuck_next(
    conn: &Connection,
    t: &TaskRow,
    facts: &PipelineFacts,
    stage: Stage,
) -> Result<String> {
    let r = &t.task_ref;
    let scope = scope_at(facts, stage);
    let failures = facts.failures(scope);
    let asked = failures
        .last()
        .and_then(|f| facts.answer(scope, *f))
        .filter(|d| d.choice == RoundChoice::AskUser);
    let past = failures.len() >= facts.round_cap();
    let why = match asked {
        Some(d) => {
            let reason: String = conn.query_row(
                "SELECT reason FROM round_decision WHERE event_id = ?1",
                params![d.event_id],
                |row| row.get(0),
            )?;
            format!(
                "the round decider asks the user: {}",
                design::escape(&reason)
            )
        }
        None if past => format!(
            "{r} has {} failed {}, at the cap of {}",
            failures.len(),
            scope_words(scope),
            facts.round_cap()
        ),
        None => "no round decider reached a decision".to_owned(),
    };
    let unruled = match facts.unruled_gate() {
        Some(why) if scope == Scope::Build => {
            format!(". The last failed gate was never ruled on: {why}")
        }
        _ => String::new(),
    };
    let more = if scope == Scope::PlanReview {
        format!(
            ", `sr plan approve {r} --rev <n> --sha <sha> --skip-review` to approve without the \
             review, `sr plan request-changes`"
        )
    } else {
        String::new()
    };
    if asked.is_none() && !past {
        return Ok(format!(
            "{why}{unruled}. Read the findings history (`sr task show {r}`) and decide it yourself: \
             `sr task advance {r} --allow-another-round --director \"<why>\"` for one more round, or \
             `sr task advance {r} --replan --director \"<why>\"` for a new plan"
        ));
    }
    Ok(format!(
        "{why}{unruled}. Show the user the findings history (`sr task show {r}`) and ask: `sr task advance \
         {r} --allow-another-round` for one more round, `sr task advance {r} --replan` for a new \
         plan{more}, or cancel"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(text: &str) -> Item {
        Item {
            step: None,
            compare: text.to_owned(),
            show: text.to_owned(),
        }
    }

    fn step(step: &str, evidence: &str) -> Item {
        Item {
            step: Some(step.to_owned()),
            compare: evidence.to_owned(),
            show: evidence.to_owned(),
        }
    }

    fn round(n: usize, gate: bool, items: Vec<Item>) -> Round {
        let steps = ["run the tests", "another step"]
            .map(str::to_owned)
            .to_vec();
        Round {
            n,
            event: n as i64,
            what: "x",
            rev: 1,
            gate,
            items,
            steps: if gate { steps } else { Vec::new() },
        }
    }

    fn progress(closed: &str, quote: Option<&str>) -> Progress {
        Progress {
            closed: closed.to_owned(),
            quote: quote.map(str::to_owned),
        }
    }

    fn check(prev: Round, latest: Round, p: Progress) -> Result<(), String> {
        check_progress(&[prev, latest], Some(&p))
            .map(drop)
            .map_err(|e| e.to_string())
    }

    const PARSE: &str = "the parser drops the last field at commit abc1234def";
    const LOCK: &str = "the lock is released before the write at line 40";

    #[test]
    fn normalizing_masks_numbers_and_hashes_only() {
        assert_eq!(
            normalize("line  42 took\n3.5s at deadbeef1"),
            "line # took #.#s at #"
        );
        assert_eq!(normalize("ab12cd"), "ab#cd");
    }

    #[test]
    fn a_finding_that_repeats_is_no_progress() {
        let prev = || round(1, false, vec![finding(PARSE), finding(LOCK)]);
        let again = "the parser drops the last field at commit 99999999";
        let e = check(
            prev(),
            round(2, false, vec![finding(again)]),
            progress(
                "r1.1",
                Some("parser drops the last field at commit abc1234def"),
            ),
        )
        .unwrap_err();
        assert!(e.contains("still in round 2"), "{e}");
        check(
            prev(),
            round(2, false, vec![finding(again)]),
            progress("r1.2", Some("lock is released before the write")),
        )
        .unwrap();
    }

    #[test]
    fn a_quote_must_identify_the_named_failure() {
        let prev = || round(1, false, vec![finding(PARSE), finding("short one")]);
        let latest = || round(2, false, vec![finding("something else entirely here")]);
        for (p, want) in [
            (progress("r1.1", Some("parser")), "characters"),
            (
                progress("r1.1", Some("never said anywhere at all")),
                "not in",
            ),
            (progress("r1.1", None), "quote"),
            (progress("r2.1", Some("short one")), "must name"),
        ] {
            let e = check(prev(), latest(), p).unwrap_err();
            assert!(e.contains(want), "{want}: {e}");
        }
        check(prev(), latest(), progress("r1.2", Some("short  one"))).unwrap();
        let e = check_progress(&[prev(), latest()], None).unwrap_err();
        assert!(e.to_string().contains("needs `progress`"), "{e}");
        assert_eq!(check_progress(&[latest()], None).unwrap(), None);
    }

    #[test]
    fn a_reworded_gate_step_needs_a_quote() {
        let ev = "test parse_empty panicked at src/a.rs:10";
        let prev = || round(1, true, vec![step("run the tests", ev)]);
        let reworded = |evidence| {
            let mut r = round(2, true, vec![step("run every test", evidence)]);
            r.steps = vec!["run every test".to_owned()];
            r
        };
        let e = check(prev(), reworded(ev), progress("r1.1", None)).unwrap_err();
        assert!(e.contains("quote"), "{e}");
        let e = check(prev(), reworded(ev), progress("r1.1", Some(ev))).unwrap_err();
        assert!(e.contains("still in round"), "{e}");
        check(
            prev(),
            reworded("test lock failed"),
            progress("r1.1", Some(ev)),
        )
        .unwrap();
    }

    #[test]
    fn a_gate_step_is_closed_when_it_passes_or_fails_differently() {
        let prev = |ev| round(1, true, vec![step("run the tests", ev)]);
        check(
            prev(""),
            round(2, true, vec![step("another step", "x")]),
            progress("r1.1", None),
        )
        .unwrap();
        let e = check(
            prev(""),
            round(2, true, vec![step("run the tests", "")]),
            progress("r1.1", Some("")),
        )
        .unwrap_err();
        assert!(e.contains("characters"), "{e}");
        let ev = "test parse_empty panicked at src/a.rs:10";
        let e = check(
            prev(ev),
            round(
                2,
                true,
                vec![step(
                    "run the tests",
                    "test parse_empty panicked at src/a.rs:99",
                )],
            ),
            progress("r1.1", Some(ev)),
        )
        .unwrap_err();
        assert!(e.contains("still in round"), "{e}");
        check(
            prev(ev),
            round(2, true, vec![step("run the tests", "test lock failed")]),
            progress("r1.1", Some(ev)),
        )
        .unwrap();
        // A review came after the gate: the quote only has to be in the evidence.
        check(
            prev(ev),
            round(2, false, vec![finding("unrelated finding")]),
            progress("r1.1", Some(ev)),
        )
        .unwrap();
    }

    #[test]
    fn decisions_history_lists_converging_events() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind, plan_approval, round_rules, plan_converging)
               VALUES (1, 't', 'build', 'auto', 'agent', 1);",
        )
        .unwrap();
        let failure =
            store::add_event(&conn, 1, None, "plan_review_verdict", "worker", None, None).unwrap();
        record_allowed(
            &conn,
            1,
            Stage::StuckPlanReviewLimit,
            Allowed::Round,
            &Decider::User,
            Some((Scope::PlanReview, vec![failure])),
        )
        .unwrap();
        store::add_event(
            &conn,
            1,
            None,
            "plan_review_converging",
            "sr",
            Some("failed plan review 5: 1 failing finding, down from 3; stops at 8"),
            None,
        )
        .unwrap();
        assert_eq!(
            decisions_history(&conn, 1).unwrap(),
            "retry (plan reviews, by the user, at 1 of 8): the user allowed another round\n\
             continued (plan reviews, by sr, converging): failed plan review 5: 1 failing \
             finding, down from 3; stops at 8"
        );
    }
}
