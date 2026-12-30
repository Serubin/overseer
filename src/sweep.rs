//! `sr task sweep` (D-27): finds open tasks whose PRs merged or closed, or whose work landed,
//! and with `--apply` marks the merged and landed ones done and cleans them up.

use std::path::Path;

use anyhow::{Result, bail};
use rusqlite::{Connection, TransactionBehavior, params};

use crate::app::{self, CrossWorkspace, Ctx};
use crate::cleanup::{self, Scratch, raw_commit};
use crate::done::{DoneWhen, Found, Gate, classify, short};
use crate::feature::Owner;
use crate::project::Scope;
use crate::status::{self, Status};
use crate::{detect, store, view, worker};

struct Candidate {
    id: i64,
    status: Status,
    branch: String,
}

/// Failed lookups and failed closes, summed over the workspaces swept.
#[derive(Default)]
struct Tally {
    lookups: usize,
    closes: usize,
}

pub fn run(ctx: &mut Ctx, apply: bool, confirm: Option<&str>) -> Result<()> {
    if let Some(why) = worker::context_at(&ctx.conn, &app::cwd_top()?)? {
        bail!("sr task sweep is a Director command, and this looks like a worker: {why}");
    }
    let scope = app::list_scope(&ctx.conn, confirm)?;
    ctx.auto_reclaim = false;
    if !ctx.try_ingest() {
        bail!(
            "could not read Orca's worker list, so a running worker cannot be ruled out; nothing \
             was changed (if orca is not on PATH, set SR_ORCA or `sr config set orca.bin <path>`)"
        );
    }
    let mut total = Tally::default();
    for &ws in scope.ids() {
        if scope.ids().len() > 1 {
            let path: String = ctx.conn.query_row(
                "SELECT path FROM workspace WHERE id = ?1",
                params![ws],
                |r| r.get(0),
            )?;
            outln!("workspace {path}");
        }
        let t = sweep_workspace(ctx, ws, apply, confirm)?;
        total.lookups += t.lookups;
        total.closes += t.closes;
    }
    finish(total.lookups, total.closes)
}

fn sweep_workspace(ctx: &mut Ctx, ws: i64, apply: bool, confirm: Option<&str>) -> Result<Tally> {
    let (repo_path, trunk, has_remote): (String, String, bool) = ctx.conn.query_row(
        "SELECT r.path, r.default_base, r.remote IS NOT NULL
         FROM workspace w JOIN repo r ON r.id = w.repo_id WHERE w.id = ?1",
        params![ws],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let repo = Path::new(&repo_path);
    let mut candidates = Vec::new();
    for row in view::tasks(&ctx.conn, Some(&Scope::one(ws)))? {
        let (Some(branch), true) = (
            row.branch.clone(),
            !matches!(row.status, Status::Done | Status::Canceled)
                && !matches!(row.kind.as_str(), "doc" | "stack" | "check"),
        ) else {
            continue;
        };
        candidates.push(Candidate {
            id: store::parse_task_id(&row.id)?,
            status: row.status,
            branch,
        });
    }
    if candidates.is_empty() {
        outln!("no open tasks with a branch");
        return Ok(Tally::default());
    }
    if !has_remote {
        outln!("{repo_path} has no origin remote, so only landed work can be found");
    }

    let mut trunk_ref = None;
    let mut gh_noted = false;
    let (mut failed, mut found_any) = (0, false);
    let mut work = Vec::new();
    for c in candidates {
        if let Some(m) = crate::stack::open_membership(&ctx.conn, c.id)? {
            let found = Found::Stacked { name: m.stack.name };
            outln!(
                "T-{:<4} {:<16} {}",
                c.id,
                c.status.as_str(),
                crate::design::escape(&found.describe())
            );
            work.push((c, None, found));
            continue;
        }
        let tip = raw_commit(repo, &format!("refs/heads/{}", c.branch));
        let gate = Gate::new(
            repo,
            DoneWhen::Pr,
            &trunk,
            has_remote,
            &c.branch,
            cleanup::shared_branches(&ctx.conn, c.id)?,
            None,
        );
        if let Some(r) = &trunk_ref {
            gate.seed_trunk(Clone::clone(r));
        }
        let gh_note = if has_remote { gate.gh_error() } else { None };
        if let Some(why) = &gh_note
            && !gh_noted
        {
            outln!(
                "gh cannot be used for {repo_path}, so only landed work can be found: {}",
                crate::design::escape(why)
            );
            gh_noted = true;
        }
        let found = match &tip {
            Err(e) => Found::Failed(format!("{}: {e:#}", c.branch)),
            Ok(tip) => classify(&gate, tip, &trunk, has_remote && gh_note.is_none()),
        };
        if trunk_ref.is_none() {
            trunk_ref = gate.trunk_if_fetched();
        }
        outln!(
            "T-{:<4} {:<16} {}",
            c.id,
            c.status.as_str(),
            crate::design::escape(&found.describe())
        );
        if let (Found::Merged { .. } | Found::Landed { .. }, Ok(tip)) = (&found, &tip)
            && let Some(why) = unbuilt(&ctx.conn, repo, &trunk, &c, tip)?
        {
            outln!("       not closed: {}", crate::design::escape(&why));
            continue;
        }
        match &found {
            Found::Failed(_) => failed += 1,
            Found::Merged { .. } | Found::Landed { .. } => found_any = true,
            _ => {}
        }
        if let Found::Closed { .. } = &found {
            outln!(
                "       not cancelled: a closed PR may be superseded or reopened; if the work \
                 is abandoned, run `sr task cancel T-{} --reason \"...\"`",
                c.id
            );
        }
        work.push((c, tip.ok(), found));
    }
    let confirm_flag = confirm.map_or_else(String::new, |w| format!(" --confirm-workspace {w}"));
    if !apply {
        if found_any {
            outln!(
                "\nnothing was changed; run `sr task sweep --apply{confirm_flag}` to mark the \
                 merged and landed tasks done and clean them up"
            );
        }
        return Ok(Tally {
            lookups: failed,
            closes: 0,
        });
    }

    let mut close_failed = 0;
    let mut closed = Vec::new();
    for (c, tip, found) in work {
        let (Some(tip), Some((body, url))) = (tip, close_body(&found, &trunk)) else {
            continue;
        };
        match mark_done(ctx, repo, &c, &tip, &found, &body, url, confirm) {
            Ok(Marked::Closed(cross)) => {
                outln!("T-{} done ({body})", c.id);
                closed.push(c.id);
                let rerun_workspace = app::rerun_workspace(&ctx.conn, c.id, &cross)?;
                let report = cleanup::run(
                    &ctx.conn,
                    &ctx.orca,
                    c.id,
                    &cleanup::Options {
                        keep_worktree: false,
                        orca_state_fresh: true,
                        worker_ended: false,
                        rerun_workspace,
                        deadline: None,
                        to_stderr: false,
                        expect_tip: None,
                        scan: Default::default(),
                        remote_layers: false,
                        stack_task: false,
                    },
                );
                if !report.failed.is_empty() {
                    errln!(
                        "sr: T-{} is done, but cleanup failed at {}",
                        c.id,
                        report.failed.join(", ")
                    );
                    close_failed += 1;
                }
            }
            Ok(Marked::Skipped(why)) => {
                outln!("T-{}   skipped: {}", c.id, crate::design::escape(&why))
            }
            Err(e) => {
                errln!("sr: warning: could not mark T-{} done: {e:#}", c.id);
                close_failed += 1;
            }
        }
    }
    crate::watch::on_done(ctx, &closed);
    Ok(Tally {
        lookups: failed,
        closes: close_failed,
    })
}

fn finish(lookups: usize, closes: usize) -> Result<()> {
    match (lookups, closes) {
        (0, 0) => Ok(()),
        (l, 0) => bail!("{l} lookup(s) failed; see above"),
        (0, c) => bail!("{c} task(s) could not be closed or cleaned up; see above"),
        (l, c) => bail!("{l} lookup(s) failed and {c} task(s) could not be closed; see above"),
    }
}

/// The `done` event body and the PR to record, for a task `--apply` may mark done.
fn close_body(found: &Found, trunk: &str) -> Option<(String, Option<String>)> {
    match found {
        Found::Merged { url, head, spr } => Some((
            match (head, spr) {
                (Some(h), 0) => format!("sweep: PR {url} merged (head {h})"),
                _ => format!("sweep: {spr} spr PR(s) merged, the first {url}"),
            },
            Some(url.clone()),
        )),
        Found::Landed { .. } => Some((format!("sweep: its work is on origin/{trunk}"), None)),
        _ => None,
    }
}

enum Marked {
    /// Closed; carries the cross-workspace note to record in a rerun hint.
    Closed(Option<String>),
    Skipped(String),
}

/// Marks a task done after re-checking, inside one IMMEDIATE transaction, that it is still open,
/// settled, and at the tip that was tested.
#[allow(clippy::too_many_arguments)]
fn mark_done(
    ctx: &mut Ctx,
    repo: &Path,
    c: &Candidate,
    tip: &str,
    found: &Found,
    body: &str,
    url: Option<String>,
    confirm: Option<&str>,
) -> Result<Marked> {
    let id = c.id;
    if let Some(why) = unsettled(c.status) {
        return Ok(Marked::Skipped(format!(
            "{why}; run `sr task done T-{id}` yourself once settled"
        )));
    }
    if let Found::Merged {
        head: Some(head), ..
    } = found
        && let Some(why) = after_head(repo, tip, head, &c.branch)?
    {
        return Ok(Marked::Skipped(why));
    }
    let cross = app::check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action: "task sweep",
            confirm,
            implicit: false,
            owner: Owner::Skip("bulk housekeeping"),
        },
    )?;
    let trunk: String = ctx.conn.query_row(
        "SELECT r.default_base FROM task t JOIN workspace w ON w.id = t.workspace_id
         JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(why) = unbuilt(&tx, repo, &trunk, c, tip)? {
        return Ok(Marked::Skipped(why));
    }
    let st = status::task_status(&tx, id)?;
    if matches!(st, Status::Done | Status::Canceled) {
        return Ok(Marked::Skipped(format!("it is already {st}")));
    }
    if crate::stack::open_membership(&tx, id)?.is_some() {
        return Ok(Marked::Skipped(
            "it joined a stack while sweeping".to_owned(),
        ));
    }
    if let Some(why) = unsettled(st) {
        return Ok(Marked::Skipped(format!(
            "{why}; run `sr task done T-{id}` yourself once settled"
        )));
    }
    if raw_commit(repo, &format!("refs/heads/{}", c.branch))
        .ok()
        .as_deref()
        != Some(tip)
    {
        return Ok(Marked::Skipped(format!(
            "{} moved while sweeping (head moved)",
            c.branch
        )));
    }
    if let Some(why) = off_validated_tip(&tx, id, &c.branch, tip)? {
        return Ok(Marked::Skipped(why));
    }
    app::record_cross(&tx, id, "coordinator", cross.clone())?;
    store::add_event(&tx, id, None, "done", "sr", Some(body), None)?;
    if let Some(url) = url {
        tx.execute(
            "UPDATE task SET pr_url = ?2 WHERE id = ?1",
            params![id, url],
        )?;
    }
    tx.commit()?;
    Ok(Marked::Closed(cross))
}

/// In jj `checkout` and `workers` mode, why a pipeline task at `tip` is not closed: jj can rewrite a passed
/// commit, so the task closes only when `tip` is the commit that passed validation.
fn off_validated_tip(
    conn: &Connection,
    id: i64,
    branch: &str,
    tip: &str,
) -> Result<Option<String>> {
    if !matches!(
        crate::jj::mode_of_task(conn, id)?,
        crate::jj::Mode::Checkout | crate::jj::Mode::Workers
    ) {
        return Ok(None);
    }
    let (kind, legacy): (String, bool) = conn.query_row(
        "SELECT kind, legacy FROM task WHERE id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !crate::pipeline::uses_pipeline(&kind, legacy) {
        return Ok(None);
    }
    Ok(match crate::flow::validated_head(conn, id)? {
        None => Some(
            "no commit of it is validated now. Run `sr task advance` to check it again.".to_owned(),
        ),
        Some(v) if v != tip => Some(format!(
            "{branch} is at {}, but the commit that passed is {}",
            short(tip),
            short(&v)
        )),
        Some(_) => None,
    })
}

/// Why `c`, at `tip`, is an approved task still waiting for its build.
fn unbuilt(
    conn: &Connection,
    repo: &Path,
    trunk: &str,
    c: &Candidate,
    tip: &str,
) -> Result<Option<String>> {
    let (approved, start, base): (bool, Option<String>, Option<String>) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM plan p JOIN plan_decision d ON d.plan_id = p.id
                       WHERE p.task_id = t.id AND d.decision = 'approved'),
                t.start_sha, t.base
         FROM task t WHERE t.id = ?1",
        params![c.id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let waiting =
        approved && !detect::has_work(repo, trunk, start.as_deref(), base.as_deref(), tip);
    Ok(waiting.then(|| {
        format!(
            "its plan is approved and {} has no commits of its own, so its build has not started",
            c.branch
        )
    }))
}

/// Why a task in `st` is not marked done: a worker may be working, or the user owes an answer.
fn unsettled(st: Status) -> Option<String> {
    matches!(
        st,
        Status::InProgress | Status::Waiting | Status::NeedsAttention
    )
    .then(|| st.as_str().to_owned())
}

/// Why `branch`, at `tip`, may carry work the merged PR (head `head`) does not: `None` when
/// `tip` is the head or an ancestor of it.
fn after_head(repo: &Path, tip: &str, head: &str, branch: &str) -> Result<Option<String>> {
    if tip == head {
        return Ok(None);
    }
    let scratch = Scratch::new(repo)?;
    let (have, _) = scratch.git(
        &["cat-file", "-e", &format!("{head}^{{commit}}")],
        &[0, 1, 128],
    )?;
    if have != 0 {
        return Ok(Some(format!(
            "the merged PR's head {} is not in this repo, so sr cannot tell whether {branch} has \
             commits after it; fetch it or mark the task done yourself",
            short(head)
        )));
    }
    let (code, _) = scratch.git(&["merge-base", "--is-ancestor", tip, head], &[0, 1])?;
    Ok((code != 0).then(|| {
        format!(
            "{branch} has commits after the merged PR head {}",
            short(head)
        )
    }))
}
