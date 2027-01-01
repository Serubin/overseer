//! Adversarial plan review before the user's approval (D-33): the reviewer's start, the
//! findings handed back to the plan's author, plan verdicts and the review as `sr plan show`
//! and `sr task show` report it.

use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::Serialize;

use crate::app::{self, Ctx, Dispatch, Placement, RunAs, resolve_task};
use crate::config::{self, ConfigRole, Overrides};
use crate::flow::{self, PlanRow, TaskRow, load_task, plan_row, read_input, require_open};
use crate::interrupt::{self, Rule};
use crate::pipeline::{self, PipelineFacts, ReviewReport, Role, Scope, Severity, Stage};
use crate::relay::{self, Delivery};
pub(crate) use crate::spec::AuthorBlock;
use crate::status::AttemptFacts;
use crate::{design, lean, rounds, spec, store};

/// The id of the question the plan's author has open about the latest revision, if any.
pub(crate) fn open_plan_question_id(conn: &Connection, task_id: i64) -> Result<Option<i64>> {
    let Some(p) = plan_row(conn, task_id, None)? else {
        return Ok(None);
    };
    Ok(relay::open_question(conn, p.attempt_id, p.about())?.map(|(qid, _)| qid))
}

/// Whether the revision must pass a plan review before it can be approved.
pub(crate) fn review_required(conn: &Connection, plan_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT review_required FROM plan WHERE id = ?1",
        params![plan_id],
        |r| r.get::<_, i64>(0),
    )? != 0)
}

/// Whether a plan review of the revision passed.
pub(crate) fn review_passed(conn: &Connection, plan_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM plan_verdict WHERE plan_id = ?1 AND result = 'pass')",
        params![plan_id],
        |r| r.get(0),
    )?)
}

/// One stored plan verdict.
#[derive(Debug, Clone)]
pub(crate) struct VerdictRow {
    pub plan_id: i64,
    pub rev: i64,
    pub pass: bool,
    pub report: ReviewReport,
    pub event_id: i64,
    pub dispatch_id: String,
}

/// The plan verdicts on `cycle`'s revisions, oldest first.
fn cycle_verdicts(
    conn: &Connection,
    task_id: i64,
    cycle: &[&pipeline::PlanFacts],
) -> Result<Vec<VerdictRow>> {
    let ids: Vec<i64> = cycle.iter().map(|p| p.id).collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT v.plan_id, p.revision, v.result, v.body, v.event_id, a.orca_dispatch_id
         FROM plan_verdict v JOIN plan p ON p.id = v.plan_id JOIN attempt a ON a.id = v.attempt_id
         WHERE v.task_id = ?1 AND v.plan_id IN ({}) ORDER BY v.id",
        flow::id_list(&ids)
    ))?;
    let rows = stmt
        .query_map(params![task_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(plan_id, rev, result, body, event_id, dispatch_id)| {
            Ok(VerdictRow {
                plan_id,
                rev,
                pass: result == "pass",
                report: ReviewReport::from_stored(&body)?,
                event_id,
                dispatch_id,
            })
        })
        .collect()
}

// ---- advance ------------------------------------------------------------------------------

/// Starts a plan reviewer on the latest revision: a first review with the brief, or a re-review
/// of the delta from the last failed revision.
pub(crate) fn start(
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
            "{}'s worktree has uncommitted tracked changes, so a plan reviewer's verdict would \
             be rejected:\n  {}\nThe planner must commit them through /commit first.",
            t.task_ref,
            tracked.join("\n  ")
        );
    }
    let plan = plan_row(&ctx.conn, t.id, None)?.context("internal: no plan to review")?;
    let cycle = facts.review_cycle();
    let rows = cycle_verdicts(&ctx.conn, t.id, &cycle)?;
    let round = rows.len() + 1;
    // A replanned revision may be wholly new: it gets a first review, not a delta.
    let replanned = facts.decisions.iter().rfind(|d| {
        d.scope == pipeline::Scope::PlanReview && d.choice == pipeline::RoundChoice::Replan
    });
    let prior = rows
        .iter()
        .rev()
        .find(|v| !v.pass && v.rev < plan.revision)
        .filter(|v| replanned.is_none_or(|d| d.event_id < v.event_id));
    let cfg = config::load()?;
    let setting = ov.apply(cfg.role(ConfigRole::PlanReviewer))?;
    let log = interrupt::is_auto(&ctx.conn, t.id)?
        .then(|| crate::decisions::prepare_review_log(ctx, t, None))
        .transpose()?;
    let rules = lean::rules(&cfg.lean)?;
    let info = t.info(&worktree, rules.as_deref());
    let spec_text = match prior {
        Some(prior) => {
            let from = plan_row(&ctx.conn, t.id, Some(prior.rev))?
                .context("internal: the failed revision is gone")?;
            let diff = crate::git::unified_diff(
                &format!("r{}.md", from.revision),
                &from.body,
                &format!("r{}.md", plan.revision),
                &plan.body,
            )?;
            let findings = flow::review_findings(
                &prior.report,
                &format!("Plan review of r{}", prior.rev),
                true,
            );
            spec::render_plan_re_reviewer(
                &info,
                round,
                &findings,
                from.revision,
                &spec::PlanInfo {
                    rev: plan.revision,
                    sha: &plan.sha256,
                    body: &plan.body,
                    auto_by: None,
                },
                &diff,
            )?
        }
        None => spec::render_plan_reviewer(
            &info,
            &spec::PlanInfo {
                rev: plan.revision,
                sha: &plan.sha256,
                body: &plan.body,
                auto_by: None,
            },
            round,
        )?,
    };
    let spec_text = spec::with_interrupts(
        &ctx.conn,
        t.id,
        spec_text,
        spec::Audience::PlanReviewer,
        false,
        log.as_ref(),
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
            role: Role::PlanReviewer,
            spec_path: Some(&path),
            task_title: format!("{}: plan review of r{}", t.task_ref, plan.revision),
            retry: None,
            // Always a fresh session: the reviewer must not inherit the author's context.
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
            decision_snapshot_id: log.as_ref().map(|l| l.snapshot_id),
        },
    )?;
    outln!(
        "{} plan review round {round} of r{} started ({} on {} effort {}): {}",
        t.task_ref,
        plan.revision,
        ConfigRole::PlanReviewer,
        setting.model,
        setting.effort,
        started.dispatch_id
    );
    outln!("lean      {}", started.lean);
    outln!("build     {}", started.build);
    Ok(())
}

/// Hands the failed review's blocking findings to the plan's author: as the answer to its open
/// question, or in the spec of a fresh author when none runs.
pub(crate) fn send_findings(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &PipelineFacts,
    agent: &str,
    ov: &Overrides,
) -> Result<()> {
    let plan = plan_row(&ctx.conn, t.id, None)?.context("internal: no plan")?;
    let cycle = facts.review_cycle();
    let rows = cycle_verdicts(&ctx.conn, t.id, &cycle)?;
    let failed = rows
        .iter()
        .rev()
        .find(|v| v.plan_id == plan.id && !v.pass)
        .context("internal: no failed plan review to send")?;
    let mut findings = flow::review_findings(
        &failed.report,
        &format!("Plan review of r{}", plan.revision),
        false,
    );
    let earlier: Vec<i64> = rows
        .iter()
        .filter(|v| !v.pass && v.event_id < failed.event_id)
        .map(|v| v.event_id)
        .collect();
    let earlier = rounds::earlier_rounds_text(&ctx.conn, facts, &earlier)?;
    if !earlier.is_empty() {
        findings = format!("{}\n\n{earlier}", findings.trim_end());
    }
    let advice = rounds::retry_advice(&ctx.conn, facts, Scope::PlanReview, failed.event_id)?;
    let findings = flow::with_advice(findings, advice);
    let info = spec::PlanFindingsInfo {
        rev: plan.revision,
        sha: &plan.sha256,
        findings: &findings,
    };
    let text = spec::render_plan_findings(&info)?;
    let sent = relay::deliver(
        ctx,
        t,
        plan.attempt_id,
        plan.about(),
        &format!(
            "sr: {} plan review findings of r{}",
            t.task_ref, plan.revision
        ),
        &text,
    )?;
    if !matches!(sent, Delivery::NotRunning) {
        let how = sent.describe();
        store::add_event(
            &ctx.conn,
            t.id,
            plan.attempt_id,
            "plan_findings_sent",
            "sr",
            Some(&format!("plan review findings of r{} {how}", plan.revision)),
            None,
        )?;
        outln!(
            "{} plan review findings of r{} {how}",
            t.task_ref,
            plan.revision
        );
        return Ok(());
    }
    if facts
        .attempts
        .iter()
        .any(|a| a.role == Role::Builder && a.facts.is_running())
    {
        bail!(
            "{}'s author is running but did not write r{}; wait for it to submit, then run \
             `sr task advance {}` again",
            t.task_ref,
            plan.revision,
            t.task_ref
        );
    }
    let started = start_author(ctx, t, agent, ov, AuthorBlock::Findings(&info))?;
    store::add_event(
        &ctx.conn,
        t.id,
        Some(started.attempt_id),
        "plan_findings_sent",
        "sr",
        Some(&format!(
            "plan review findings of r{} sent to a fresh author {}",
            plan.revision, started.dispatch_id
        )),
        None,
    )?;
    outln!(
        "{} plan review findings of r{} sent to a fresh author: {}",
        t.task_ref,
        plan.revision,
        started.dispatch_id
    );
    Ok(())
}

/// Starts the author that revises the plan, on the setting `sr task start` would choose now:
/// a planner when the planner and builder settings differ, else a builder that also builds.
pub(crate) fn start_author(
    ctx: &mut Ctx,
    t: &TaskRow,
    agent: &str,
    ov: &Overrides,
    block: AuthorBlock<'_>,
) -> Result<app::Started> {
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    let cfg = config::load()?;
    let crate::prompt_test::Author {
        setting,
        plan_only,
        change,
    } = crate::prompt_test::author(&ctx.conn, t.id, &cfg, ov)?;
    let rules = lean::rules(&cfg.lean)?;
    let info = t.info(&worktree, rules.as_deref());
    let text = if plan_only {
        spec::render_planner_for(&info, Some(&block), change)?
    } else {
        spec::render_builder_plan_for(&info, Some(&block), change)?
    };
    let text = spec::with_interrupts(&ctx.conn, t.id, text, spec::Audience::Maker, true, None)?;
    let path = app::write_spec(&ctx.data_dir(), &t.task_ref, &text)?;
    app::dispatch_worker(
        ctx,
        &Dispatch {
            task_id: t.id,
            run_as: RunAs::setting(&setting),
            worktree: &worktree,
            run_id: &run_id,
            role: Role::Builder,
            spec_path: Some(&path),
            task_title: if plan_only {
                format!("{}: plan {}", t.task_ref, t.title)
            } else {
                format!("{}: {}", t.task_ref, t.title)
            },
            retry: None,
            placement: Placement::Agent {
                agent,
                keep_open: !plan_only,
            },
            plan_id: None,
            doc_id: None,
            base_sha: None,
            base_pin: None,
            head_sha: None,
            untracked_at_start: None,
            decision_snapshot_id: None,
        },
    )
}

// ---- verdicts -----------------------------------------------------------------------------

/// A plan reviewer's attempt that ended without a verdict, or already has one, cannot submit.
fn attempt_open_for_verdict(conn: &Connection, aid: i64, dispatch: &str) -> Result<()> {
    let (exists, rejected): (bool, bool) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM plan_verdict WHERE attempt_id = ?1),
                EXISTS(SELECT 1 FROM task_event WHERE attempt_id = ?1 AND kind = 'verdict_rejected')",
        params![aid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if exists {
        bail!("dispatch {dispatch} already submitted its verdict");
    }
    if rejected {
        bail!(
            "dispatch {dispatch} had a verdict rejected, so this plan review attempt has ended \
             without a verdict; report with worker_done and `sr task advance` starts a fresh \
             plan reviewer"
        );
    }
    Ok(())
}

/// `sr review submit` for a plan reviewer's attempt.
pub fn verdict_submit(ctx: &mut Ctx, dispatch: &str, file: &Path) -> Result<()> {
    // Learns the terminals of running workers before the caller's is checked.
    ctx.ingest();
    type Row = (i64, i64, Option<i64>, Option<String>, AttemptFacts);
    let (aid, task_id, plan_id, head_sha, facts): Row = ctx.conn.query_row(
        "SELECT a.id, a.task_id, a.plan_id, a.head_sha, a.outcome, a.orca_state, a.liveness
         FROM attempt a WHERE a.orca_dispatch_id = ?1 AND a.role = 'plan_reviewer'",
        params![dispatch],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                AttemptFacts::from_columns(r, 4)?,
            ))
        },
    )?;
    if let Ok((here, _)) = resolve_task(&ctx.conn, None)
        && here != task_id
    {
        bail!("dispatch {dispatch} belongs to T-{task_id}, not T-{here}");
    }
    if !facts.is_running() {
        bail!("dispatch {dispatch} has already ended; submit the verdict before worker_done");
    }
    attempt_open_for_verdict(&ctx.conn, aid, dispatch)?;
    let (plan_id, head_sha) = plan_id
        .zip(head_sha)
        .context("internal: this attempt has no plan or commit to judge")?;
    let t = load_task(&ctx.conn, task_id)?;
    require_open(&ctx.conn, &t)?;
    let auto = interrupt::is_auto(&ctx.conn, task_id)?;
    if auto {
        refuse_foreign_terminal(&ctx.conn, aid, "plan reviewer")?;
    }
    let raw = read_input(file, pipeline::MAX_REPORT_BYTES, "report")?;
    let report = pipeline::parse_review(&raw)?;
    pipeline::check_marks(&report)?;
    let log = crate::decisions::snapshot_for_attempt(&ctx.conn, aid)?;
    crate::supersede::check_report(&ctx.conn, task_id, aid, &report)?;
    let pinned = auto
        .then(|| design::pinned(&ctx.conn, task_id))
        .transpose()?
        .flatten();
    let items: Option<Vec<i64>> = pinned
        .as_ref()
        .map(|d| d.covers.iter().map(|(n, _)| *n).collect());
    pipeline::check_plan_rows(&report, items.as_deref())?;
    let no_log = log.and_then(|l| l.no_log_reason);
    let pass = report.pass();
    let mut summary = format!(
        "{}: {}",
        if pass { "pass" } else { "fail" },
        report.counts_line()
    );
    let body = serde_json::to_string(&report)?;
    let worktree = t.worktree()?.to_owned();

    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    attempt_open_for_verdict(&tx, aid, dispatch)?;
    let latest = plan_row(&tx, task_id, None)?.context("internal: no plan")?;
    if latest.id != plan_id {
        bail!(
            "{} plan changed since this review started (now r{}); this verdict is void",
            t.task_ref,
            latest.revision
        );
    }
    if latest.decision.is_some() {
        bail!(
            "{} plan r{} was already decided; this verdict is void",
            t.task_ref,
            latest.revision
        );
    }
    if let Some(why) = flow::judged_state_problem(&tx, task_id, &worktree, &head_sha)? {
        store::add_event(
            &tx,
            task_id,
            Some(aid),
            "verdict_rejected",
            "sr",
            Some(&format!(
                "plan review verdict from {dispatch} rejected: {why}"
            )),
            None,
        )?;
        tx.commit()?;
        bail!(
            "verdict rejected: {why}. A plan reviewer never changes the worktree; this review \
             attempt has ended without a verdict, so report with worker_done"
        );
    }
    summary.push_str(&flow::new_untracked_note(
        &tx,
        aid,
        &worktree,
        "plan review",
    )?);
    let ev = store::add_event(
        &tx,
        task_id,
        Some(aid),
        "plan_review_verdict",
        "worker",
        Some(&format!("r{}: {summary}", latest.revision)),
        None,
    )?;
    tx.execute(
        "INSERT INTO plan_verdict(task_id, attempt_id, plan_id, result, body, event_id, marked)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
        params![
            task_id,
            aid,
            plan_id,
            if pass { "pass" } else { "fail" },
            body,
            ev
        ],
    )?;
    // From the 4th failure on, a falling count sends the findings back without the user (D-56).
    let mut continued = false;
    if !pass
        && let pipeline::Continuation::Continues {
            k,
            previous,
            latest: now,
        } = pipeline::load(&tx, task_id)?.plan_continuation(ev)
    {
        let plural = |n: usize| if n == 1 { "finding" } else { "findings" };
        store::add_event(
            &tx,
            task_id,
            Some(aid),
            "plan_review_converging",
            "sr",
            Some(&format!(
                "failed plan review {k}: {now} failing {}, down from {previous}; stops at {}",
                plural(now),
                pipeline::AGENT_ROUND_LIMIT
            )),
            None,
        )?;
        continued = true;
    }
    // Read again under the write lock, so a design replaced meanwhile is seen.
    let replaced_by = match pinned {
        Some(_) => design::pinned(&tx, task_id)?.and_then(|d| d.replaced_by),
        None => None,
    };
    let by = format!("plan-reviewer:{dispatch}");
    let mut raised = Vec::new();
    if pinned.is_some() {
        let interrupt = |rule: Rule, why: &str, by: &str, attempt: Option<i64>| {
            interrupt::insert(
                &tx,
                &interrupt::Raise {
                    task_id,
                    rule,
                    why,
                    attempt_id: attempt,
                    plan_id: Some(plan_id),
                    raised_by: by,
                },
            )
        };
        for row in report.interrupts.iter().filter(|r| r.applies) {
            let id = interrupt(row.rule, row.why.trim(), &by, Some(aid))?;
            raised.push(format!("I-{id} {}", row.rule.as_str()));
        }
        // A pass never approves against a replaced design; a failure raises it once.
        let known = interrupt::of_task(&tx, task_id)?
            .iter()
            .any(|i| i.raised_by == "sr" && i.rule == Rule::Design.as_str());
        if let Some(new) = &replaced_by
            && (pass || !known)
        {
            let why = format!("design {new} has replaced the one this task is pinned to");
            let id = interrupt(Rule::Design, &why, "sr", None)?;
            raised.push(format!("I-{id} design"));
        }
    }
    let approve = pass
        && pinned.is_some()
        && latest.amends.is_none()
        && interrupt::open_of(&tx, task_id)?.is_empty();
    if pass {
        let open: Vec<i64> = tx
            .prepare(
                "SELECT id FROM wait WHERE task_id = ?1 AND kind = 'plan_approval'
                   AND closed_at IS NULL",
            )?
            .query_map(params![task_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for w in open {
            store::close_wait(&tx, w, "superseded by the passed plan review", "sr")?;
        }
    }
    if approve {
        // Rechecked under the write lock: the task may have closed since.
        require_open(&tx, &t)?;
        let note = no_log.map(|why| format!("no decision log: {why}"));
        let body = format!(
            "r{} sha256 {}: approved automatically by plan review {dispatch}, not by the user{}",
            latest.revision,
            flow::short(&latest.sha256),
            note.as_ref()
                .map_or_else(String::new, |n| format!(" ({n})"))
        );
        let ev = store::add_event(
            &tx,
            task_id,
            Some(aid),
            "plan_approved",
            &by,
            Some(&body),
            None,
        )?;
        tx.execute(
            "INSERT INTO plan_decision(plan_id, decision, note, actor, event_id)
             VALUES (?1, 'approved', ?2, ?3, ?4)",
            params![plan_id, note, by, ev],
        )?;
    } else if pass
        && !interrupt::open_of(&tx, task_id)?
            .iter()
            .any(|i| i.plan_id.is_some())
    {
        store::open_wait(
            &tx,
            task_id,
            "plan_approval",
            &format!("plan r{}", latest.revision),
            latest.attempt_id,
            None,
            "sr",
        )?;
    }
    tx.commit()?;
    outln!("{} plan review verdict recorded: {summary}", t.task_ref);
    if approve {
        outln!("the plan is approved automatically");
    }
    if continued {
        outln!("the failing findings are falling: they go back to the planner without the user");
    }
    if !raised.is_empty() {
        outln!("the task waits for the user: {}", raised.join(", "));
    }
    outln!("Now report with `orca orchestration send --type worker_done`.");
    Ok(())
}

/// The planner shares the worktree and can read the reviewer's dispatch id, and on an `auto`
/// task the verdict is the approval: no other worker's terminal may submit it.
pub(crate) fn refuse_foreign_terminal(conn: &Connection, aid: i64, role: &str) -> Result<()> {
    let Ok(term) = std::env::var("ORCA_TERMINAL_HANDLE") else {
        return Ok(());
    };
    let foreign: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM attempt WHERE terminal = ?1 AND id != ?2)
            AND NOT EXISTS(SELECT 1 FROM attempt WHERE terminal = ?1 AND id = ?2)",
        params![term, aid],
        |r| r.get(0),
    )?;
    if foreign {
        bail!("this terminal belongs to another worker: only the {role} submits its own verdict");
    }
    Ok(())
}

// ---- approval -----------------------------------------------------------------------------

/// The blocking findings of the failed review of `p`, worded for its author.
pub(crate) fn failed_findings(
    conn: &Connection,
    t: &TaskRow,
    p: &PlanRow,
) -> Result<Option<String>> {
    let facts = pipeline::load(conn, t.id)?;
    let rows = cycle_verdicts(conn, t.id, &facts.review_cycle_of(p.id))?;
    Ok(rows
        .iter()
        .rev()
        .find(|v| v.plan_id == p.id && !v.pass)
        .map(|v| {
            flow::review_findings(&v.report, &format!("Plan review of r{}", p.revision), false)
        }))
}

/// The `follow_up` findings of every plan review in the approved plan's review cycle, and the
/// blocking ones the plan was approved with, for the builder and first reviewer; `None` when
/// there are none. The cycle is the chain root's, so a VALIDATION-only amendment keeps them.
pub(crate) fn risks_text(
    conn: &Connection,
    t: &TaskRow,
    facts: &PipelineFacts,
) -> Result<Option<String>> {
    let Some(approved) = facts.approved_plan() else {
        return Ok(None);
    };
    let root = *facts.chain(approved).last().unwrap_or(&approved);
    let rows = cycle_verdicts(conn, t.id, &facts.review_cycle_of(root.id))?;
    let passed = rows.iter().any(|v| v.plan_id == root.id && v.pass);
    let mut out = String::new();
    for (i, v) in rows.iter().enumerate() {
        let risks: Vec<_> = v
            .report
            .findings
            .iter()
            .filter(|f| {
                f.severity == pipeline::Severity::FollowUp
                    || (f.severity.is_blocking() && v.plan_id == root.id && !passed)
            })
            .collect();
        if risks.is_empty() {
            continue;
        }
        out.push_str(&format!("Plan review round {}, plan r{}:\n", i + 1, v.rev));
        for (n, f) in risks.iter().enumerate() {
            out.push_str(&format!(
                "{}. [{}] {} {} - {}\n",
                n + 1,
                flow::ser(&f.severity),
                flow::ser(&f.area),
                f.location,
                f.summary
            ));
            for l in f.detail.trim().lines() {
                out.push_str(&format!("   {l}\n"));
            }
        }
        out.push('\n');
    }
    Ok((!out.is_empty()).then(|| out.trim_end().to_owned()))
}

/// Why approving `p` without `--skip-review` or with it is refused, if it is.
pub(crate) fn approval_refusal(
    conn: &Connection,
    t: &TaskRow,
    p: &PlanRow,
    facts: &PipelineFacts,
    skip_review: bool,
) -> Result<Option<String>> {
    let required = review_required(conn, p.id)?;
    let passed = review_passed(conn, p.id)?;
    let r = &t.task_ref;
    let rev = p.revision;
    if skip_review {
        if !required {
            return Ok(Some(format!(
                "plan review is off for {r} plan r{rev}; there is nothing to skip"
            )));
        }
        if passed {
            return Ok(Some(format!(
                "{r} plan r{rev} already passed its plan review; there is nothing to skip"
            )));
        }
        return Ok(None);
    }
    if required && !passed {
        let stage = pipeline::derive_stage(facts).map_or("-", Stage::as_str);
        return Ok(Some(format!(
            "{r} plan r{rev} has a plan review that has not passed (stage {stage}); `sr task \
             advance {r}` runs it. To approve without it, rerun with --skip-review"
        )));
    }
    Ok(None)
}

/// Records that the review of `p` was skipped, in the transaction that approves it.
pub(crate) fn record_skip(
    conn: &Connection,
    t: &TaskRow,
    p: &PlanRow,
    facts: &PipelineFacts,
) -> Result<()> {
    let stage = pipeline::derive_stage(facts).map_or("-", Stage::as_str);
    let cycle = facts.review_cycle();
    let failed = facts.plan_review_rounds(&cycle);
    store::add_event(
        conn,
        t.id,
        None,
        "plan_review_skipped",
        "coordinator",
        Some(&format!(
            "r{}: plan review skipped at stage {stage} after {failed} failed round(s)",
            p.revision
        )),
        None,
    )?;
    Ok(())
}

/// Approves `p`, whose review failed, on a round decider's word (D-74). The findings still open
/// reach the builder through `risks_text`. The caller has checked that it may.
pub(crate) fn approve_for_build(
    conn: &Connection,
    task_id: i64,
    p: &PlanRow,
    attempt_id: i64,
    by: &str,
) -> Result<()> {
    let who = interrupt::auto_approver(by).context("internal: not an automatic approver")?;
    let ev = store::add_event(
        conn,
        task_id,
        Some(attempt_id),
        "plan_approved",
        by,
        Some(&format!(
            "r{} sha256 {}: approved automatically by {who}, not by the user; the build fixes the \
             findings still open",
            p.revision,
            flow::short(&p.sha256)
        )),
        None,
    )?;
    conn.execute(
        "INSERT INTO plan_decision(plan_id, decision, note, actor, event_id)
         VALUES (?1, 'approved', 'the build fixes the findings still open', ?2, ?3)",
        params![p.id, by, ev],
    )?;
    Ok(())
}

/// Whether the approval of `p` skipped its plan review.
fn was_skipped(conn: &Connection, task_id: i64, p: &PlanRow) -> Result<bool> {
    let Some(d) = &p.decision else {
        return Ok(false);
    };
    if d.decision != "approved" {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_event e WHERE e.task_id = ?1
                         AND e.kind = 'plan_review_skipped' AND e.id > ?2
                         AND e.id < (SELECT event_id FROM plan_decision WHERE plan_id = ?3))",
        params![task_id, p.event_id, p.id],
        |r| r.get(0),
    )?)
}

// ---- show ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct Counts {
    pub blocker: usize,
    pub should_fix: usize,
    pub minor: usize,
    pub follow_up: usize,
}

impl Counts {
    fn of(r: &ReviewReport) -> Counts {
        Counts {
            blocker: r.count(Severity::Blocker),
            should_fix: r.count(Severity::ShouldFix),
            minor: r.count(Severity::Minor),
            follow_up: r.count(Severity::FollowUp),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RoundLine {
    pub rev: i64,
    pub round: usize,
    pub result: String,
    pub counts: Counts,
    pub dispatch_id: String,
}

/// A finding as `sr plan show` reports it; the text is the reviewer's, untrusted.
#[derive(Debug, Clone, Serialize)]
pub struct FindingLine {
    pub rev: i64,
    pub round: usize,
    pub severity: String,
    pub area: String,
    pub location: String,
    pub summary: String,
    pub detail: String,
}

/// How a revision's plan review stands.
#[derive(Debug, Clone, Serialize)]
pub struct ReviewSummary {
    pub required: bool,
    /// `off`, `not_required`, `pending`, `failed`, `passed`, `skipped` or `incomplete`.
    pub state: &'static str,
    /// The human line after `plan review`.
    pub text: String,
    pub rounds: usize,
    pub max_rounds: usize,
    pub verdicts: Vec<RoundLine>,
    /// Minor and follow_up findings of every round of the revision's cycle.
    pub findings: Vec<FindingLine>,
}

fn finding_lines(rows: &[VerdictRow], keep: impl Fn(Severity) -> bool) -> Vec<FindingLine> {
    let mut out = Vec::new();
    for (i, v) in rows.iter().enumerate() {
        for f in v.report.findings.iter().filter(|f| keep(f.severity)) {
            out.push(FindingLine {
                rev: v.rev,
                round: i + 1,
                severity: flow::ser(&f.severity),
                area: flow::ser(&f.area),
                location: f.location.clone(),
                summary: f.summary.clone(),
                detail: f.detail.clone(),
            });
        }
    }
    out
}

/// The plan review of revision `p`, for `sr plan show` and `sr plan status`.
pub(crate) fn summary(
    conn: &Connection,
    t: &TaskRow,
    p: &PlanRow,
    facts: &PipelineFacts,
) -> Result<ReviewSummary> {
    let required = review_required(conn, p.id)?;
    let max_rounds = facts.plan_review_max_rounds;
    let cycle = facts.review_cycle_of(p.id);
    let rows = if required {
        cycle_verdicts(conn, t.id, &cycle)?
    } else {
        Vec::new()
    };
    let verdicts: Vec<RoundLine> = rows
        .iter()
        .enumerate()
        .map(|(i, v)| RoundLine {
            rev: v.rev,
            round: i + 1,
            result: if v.pass { "pass" } else { "fail" }.to_owned(),
            counts: Counts::of(&v.report),
            dispatch_id: v.dispatch_id.clone(),
        })
        .collect();
    let findings = finding_lines(&rows, |s| !s.is_blocking());
    let make = |state: &'static str, text: String| ReviewSummary {
        required,
        state,
        text,
        rounds: rows.len(),
        max_rounds,
        verdicts: verdicts.clone(),
        findings: findings.clone(),
    };
    if !required {
        return Ok(if p.amends.is_some() {
            make("not_required", "not required (amendment)".to_owned())
        } else {
            make("off", "off".to_owned())
        });
    }
    if let Some(i) = rows.iter().position(|v| v.plan_id == p.id && v.pass) {
        return Ok(make("passed", format!("passed in round {}", i + 1)));
    }
    if was_skipped(conn, t.id, p)? {
        return Ok(make("skipped", "skipped by the Director".to_owned()));
    }
    let failed_rounds = facts.plan_review_rounds(&cycle);
    if rows.iter().any(|v| v.plan_id == p.id && !v.pass) {
        return Ok(make(
            "failed",
            format!("failed, round {failed_rounds} of {max_rounds}"),
        ));
    }
    let latest_undecided = facts
        .plans
        .last()
        .is_some_and(|l| l.id == p.id && l.decision.is_none());
    if latest_undecided {
        let stage = pipeline::derive_stage(facts).map_or("-", Stage::as_str);
        return Ok(make("pending", format!("pending ({stage})")));
    }
    let why = match &p.decision {
        Some(d) if d.decision == "changes_requested" => "changes requested before it ended",
        Some(_) => "approved without a passed review",
        None => "superseded by a later revision",
    };
    Ok(make("incomplete", format!("not completed ({why})")))
}

/// The line `sr plan status` adds for the author; it never carries findings text.
pub(crate) fn status_line(
    conn: &Connection,
    t: &TaskRow,
    p: &PlanRow,
    facts: &PipelineFacts,
) -> Result<String> {
    let s = summary(conn, t, p, facts)?;
    Ok(match s.state {
        "off" | "not_required" => "off".to_owned(),
        "passed" => "passed".to_owned(),
        "pending" => "pending".to_owned(),
        "skipped" => "skipped by the Director".to_owned(),
        "failed" => {
            let cycle = facts.review_cycle_of(p.id);
            let rows = cycle_verdicts(conn, t.id, &cycle)?;
            let at = rows
                .iter()
                .rev()
                .find(|v| v.plan_id == p.id && !v.pass)
                .map_or(0, |v| v.event_id);
            let sent = facts.findings_sent.iter().any(|e| *e > at);
            let failed = facts.plan_review_rounds(&cycle);
            if sent {
                format!("failed in round {failed}, findings were sent to you")
            } else {
                format!("failed in round {failed}")
            }
        }
        _ => s.text,
    })
}

/// A round of the current cycle with its blocking findings: the findings history.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryRound {
    pub rev: i64,
    pub round: usize,
    pub result: String,
    pub counts: Counts,
    pub dispatch_id: String,
    /// Blocker and should_fix findings; the reviewer's text, untrusted.
    pub findings: Vec<FindingLine>,
}

/// Every round of the current review cycle, while its plan is waiting on a review that has not
/// passed; empty otherwise.
pub(crate) fn history(
    conn: &Connection,
    t: &TaskRow,
    facts: &PipelineFacts,
    stage: Option<Stage>,
) -> Result<Vec<HistoryRound>> {
    let shown = stage.is_some_and(|s| {
        s.is_plan_review()
            || s.is_round_decision()
            || matches!(s, Stage::StuckPlanReviewLimit | Stage::StuckNoVerdict)
    });
    let Some(plan) = facts.plans.last().filter(|p| shown && p.decision.is_none()) else {
        return Ok(Vec::new());
    };
    if !plan.review_required {
        return Ok(Vec::new());
    }
    let cycle = facts.review_cycle_of(plan.id);
    let rows = cycle_verdicts(conn, t.id, &cycle)?;
    Ok(rows
        .iter()
        .enumerate()
        .map(|(i, v)| HistoryRound {
            rev: v.rev,
            round: i + 1,
            result: if v.pass { "pass" } else { "fail" }.to_owned(),
            counts: Counts::of(&v.report),
            dispatch_id: v.dispatch_id.clone(),
            findings: finding_lines(std::slice::from_ref(v), Severity::is_blocking)
                .into_iter()
                .map(|mut f| {
                    f.round = i + 1;
                    f
                })
                .collect(),
        })
        .collect())
}

pub(crate) fn print_history(rounds: &[HistoryRound]) {
    for r in rounds {
        outln!(
            "plan review round {} of r{}: {} ({} blocker, {} should_fix, {} minor, {} follow_up) {}",
            r.round,
            r.rev,
            r.result,
            r.counts.blocker,
            r.counts.should_fix,
            r.counts.minor,
            r.counts.follow_up,
            r.dispatch_id
        );
        for f in &r.findings {
            outln!(
                "  [{}] {} {} - {}",
                f.severity,
                f.area,
                crate::design::escape_block(&f.location, "      "),
                crate::design::escape_block(&f.summary, "      ")
            );
        }
    }
}

/// What to do next at a plan review stage, for `sr task show`.
pub(crate) fn next_action(t: &TaskRow, stage: Stage) -> String {
    let r = &t.task_ref;
    match stage {
        Stage::AwaitingPlanReview => {
            format!(
                "a plan review runs before the user sees the plan: `sr task advance {r}` starts it"
            )
        }
        Stage::PlanReviewing => "the plan reviewer is reviewing the plan".to_owned(),
        Stage::PlanReviewFailed => {
            format!("`sr task advance {r}` sends the plan review findings to the plan's author")
        }
        Stage::PlanReviewIncomplete => format!(
            "the last plan reviewer ended without a verdict; `sr task advance {r}` starts a fresh one"
        ),
        _ => format!(
            "show the user the plan review findings history (`sr task show {r}`) and ask: \
             `sr task advance {r} --allow-another-round` for another round, \
             `sr plan approve {r} --rev <n> --sha <sha> --skip-review` to approve without it, \
             `sr plan request-changes`, or cancel. {}",
            crate::rounds::own_round_text(r)
        ),
    }
}
