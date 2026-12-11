//! `sr task sweep` (D-27): finds open tasks whose PRs merged or closed, or whose work landed,
//! and with `--apply` marks the merged and landed ones done and cleans them up.

use std::path::Path;

use anyhow::{Result, bail};
use rusqlite::{TransactionBehavior, params};

use crate::app::{self, CrossWorkspace, Ctx};
use crate::cleanup::{self, Scratch, raw_commit};
use crate::done::{DoneWhen, Gate, TaskPrs, Verdict};
use crate::status::{self, Status};
use crate::{store, view, worker};

/// What a sweep found out about one open task.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    /// The branch's PR, or every spr PR, merged. `head` is the merged branch PR's head commit;
    /// spr PRs pin each commit already.
    Merged {
        url: String,
        head: Option<String>,
        spr: usize,
    },
    /// The work is on the trunk, whatever GitHub says.
    Landed {
        trunk: String,
    },
    /// Some spr PRs merged.
    Partly {
        merged: usize,
        of: usize,
    },
    Closed {
        url: String,
    },
    Open {
        url: String,
    },
    NoPr,
    Failed(String),
    /// A member of an open stack: it closes when the stack is pushed, so it is not looked up.
    Stacked {
        name: String,
    },
}

impl Found {
    fn describe(&self) -> String {
        match self {
            Found::Merged { url, head, spr: 0 } => format!(
                "merged       PR {url}{}",
                head.as_deref()
                    .map_or_else(String::new, |h| format!(" (head {})", short(h)))
            ),
            Found::Merged { url, spr, .. } => {
                format!("merged       {spr} spr PR(s), the first {url}")
            }
            Found::Landed { trunk } => format!("landed       its work is on {trunk}"),
            Found::Partly { merged, of } => {
                format!("partly merged ({merged} of {of} spr PRs)")
            }
            Found::Closed { url } => format!("closed (not merged)  {url}"),
            Found::Open { url } => format!("open         {url}"),
            Found::NoPr => "no PR".to_owned(),
            Found::Failed(why) => format!("lookup failed: {why}"),
            Found::Stacked { name } => format!("stacked      closes with stack {name}"),
        }
    }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

struct Candidate {
    id: i64,
    status: Status,
    branch: String,
}

pub fn run(ctx: &mut Ctx, apply: bool, confirm: Option<&str>) -> Result<()> {
    if let Some(why) = worker::context_at(&ctx.conn, &app::cwd_top()?)? {
        bail!("sr task sweep is a coordinator command, and this looks like a worker: {why}");
    }
    let ws = app::resolve_workspace(&ctx.conn, confirm)?;
    ctx.auto_reclaim = false;
    if !ctx.try_ingest() {
        bail!(
            "could not read Orca's worker list, so a running worker cannot be ruled out; nothing \
             was changed (if orca is not on PATH, set SR_ORCA or `sr config set orca.bin <path>`)"
        );
    }
    let (repo_path, trunk, has_remote): (String, String, bool) = ctx.conn.query_row(
        "SELECT r.path, r.default_base, r.remote IS NOT NULL
         FROM workspace w JOIN repo r ON r.id = w.repo_id WHERE w.id = ?1",
        params![ws],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let repo = Path::new(&repo_path);
    let mut candidates = Vec::new();
    for row in view::tasks(&ctx.conn, Some(ws))? {
        let (Some(branch), true) = (
            row.branch.clone(),
            !matches!(row.status, Status::Done | Status::Canceled)
                && !matches!(row.kind.as_str(), "doc" | "stack"),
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
        return Ok(());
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
                found.describe()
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
            outln!("gh cannot be used for {repo_path}, so only landed work can be found: {why}");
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
            found.describe()
        );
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
        return finish(failed, 0);
    }

    let mut close_failed = 0;
    for (c, tip, found) in work {
        let (Some(tip), Some((body, url))) = (tip, close_body(&found, &trunk)) else {
            continue;
        };
        match mark_done(ctx, repo, &c, &tip, &found, &body, url, confirm) {
            Ok(Marked::Closed(cross)) => {
                outln!("T-{} done ({body})", c.id);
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
            Ok(Marked::Skipped(why)) => outln!("T-{}   skipped: {why}", c.id),
            Err(e) => {
                errln!("sr: warning: could not mark T-{} done: {e:#}", c.id);
                close_failed += 1;
            }
        }
    }
    finish(failed, close_failed)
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

/// Classifies one task from its PRs and whether its work is on the trunk.
fn classify(gate: &Gate, tip: &str, trunk: &str, lookup: bool) -> Found {
    let prs = if lookup {
        gate.task_prs(tip)
    } else {
        Ok(TaskPrs {
            branch: Vec::new(),
            commits: Vec::new(),
        })
    };
    let landed = |gate: &Gate| match gate.landed(tip) {
        Ok(Verdict::Met(_)) => Some(Found::Landed {
            trunk: format!("origin/{trunk}"),
        }),
        _ => None,
    };
    let prs = match prs {
        Ok(p) => p,
        Err(e) => {
            // A failed per-commit lookup must not hide the branch's own merged PR.
            let branch = TaskPrs {
                branch: gate.branch_pr_list().unwrap_or_default(),
                commits: Vec::new(),
            };
            return merged(&branch)
                .or_else(|| landed(gate))
                .unwrap_or(Found::Failed(e.why));
        }
    };
    if let Some(m) = merged(&prs) {
        return m;
    }
    if let Some(l) = landed(gate) {
        return l;
    }
    if prs.has_spr() {
        let total = prs.commits.len();
        let merged = prs
            .commits
            .iter()
            .filter(|c| c.covering().is_some_and(|p| p.merged()))
            .count();
        if merged > 0 {
            return Found::Partly { merged, of: total };
        }
        if let Some(p) = prs.commits.iter().find_map(|c| c.covering()) {
            return Found::Open { url: p.url.clone() };
        }
        if prs.commits.iter().any(|c| c.closed()) && prs.branch.iter().all(|p| !p.live()) {
            let url = prs
                .commits
                .iter()
                .flat_map(|c| &c.prs)
                .find(|p| p.state == "CLOSED")
                .map(|p| p.url.clone())
                .unwrap_or_default();
            return Found::Closed { url };
        }
    }
    if let Some(p) = prs.branch.iter().find(|p| p.live()) {
        return Found::Open { url: p.url.clone() };
    }
    match prs.branch.iter().find(|p| p.state == "CLOSED") {
        Some(p) => Found::Closed { url: p.url.clone() },
        None => Found::NoPr,
    }
}

/// `Merged` when the branch's PR merged, or every commit of an spr stack is in a merged PR.
fn merged(prs: &TaskPrs) -> Option<Found> {
    if let Some(p) = prs.branch.iter().find(|p| p.merged()) {
        return Some(Found::Merged {
            url: p.url.clone(),
            head: p.head_oid.clone(),
            spr: 0,
        });
    }
    if !prs.has_spr()
        || !prs
            .commits
            .iter()
            .all(|c| c.covering().is_some_and(|p| p.merged()))
    {
        return None;
    }
    let first = prs.commits.iter().find_map(|c| c.covering())?;
    Some(Found::Merged {
        url: first.url.clone(),
        head: None,
        spr: prs.commits.len(),
    })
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
        &ctx.conn,
        id,
        &CrossWorkspace {
            action: "task sweep",
            confirm,
            implicit: false,
        },
    )?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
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
