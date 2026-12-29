//! Cleanup of a stack task's layers (D-28): the local layer refs, and the merged layer branches
//! on origin when the user asked for it (`sr stack cleanup`).

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::app::Ctx;
use crate::cleanup::{self, Outcome};
use crate::done::{ApiPr, DoneWhen, Gate, PushedLayer, StackPushed, Verdict, gh_bin};
use crate::push::{self, StackGate};
use crate::stack::{self, Stack};
use crate::status::{self, Status};
use crate::{assemble, flow, git, store};

const READ_SECS: u64 = 60;

/// What the remote step does with one layer branch.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Delete,
    /// Origin no longer has the branch (GitHub deleted it, or an earlier run did).
    Gone,
    Keep(String),
}

/// Whether a layer's work is on the trunk.
pub(crate) enum Landed {
    Yes,
    No(String),
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

/// Decides one layer branch from facts read just before. The facts that cost a network call are
/// closures, asked only once the cheaper ones pass. `Err` is a lookup that failed.
pub(crate) fn decide(
    s: &StackPushed,
    l: &PushedLayer,
    pr: Option<&ApiPr>,
    landed: &mut dyn FnMut() -> Result<Landed, String>,
    origin: Option<&str>,
    open_base: &mut dyn FnMut() -> Result<Vec<i64>, String>,
) -> Result<Decision, String> {
    let keep = |why: String| Ok(Decision::Keep(why));
    let plain = l
        .branch
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b));
    if !l.branch.starts_with(&s.prefix) || !plain || l.branch.contains("..") {
        return keep(format!("it is not under {}", s.prefix));
    }
    if !l.sha.bytes().all(|b| b.is_ascii_hexdigit()) || l.sha.len() < 40 {
        return keep(format!("its recorded sha {:?} is not a commit id", l.sha));
    }
    match pr {
        None => {
            return keep(match (l.pr, s.gh_stack) {
                (Some(n), Some(g)) => format!("PR #{n} is not in GitHub stack #{g}"),
                (Some(n), None) => format!("PR #{n} could not be read"),
                (None, _) => "it has no PR yet".to_owned(),
            });
        }
        Some(p) if p.head_ref != l.branch => {
            return keep(format!(
                "PR #{} is from {}, not this branch",
                p.number,
                assemble::escape(&p.head_ref)
            ));
        }
        Some(p) if !p.merged && p.open => return keep(format!("PR #{} is open", p.number)),
        Some(p) if !p.merged => {
            return keep(format!("PR #{} was closed without merging", p.number));
        }
        Some(_) => {}
    }
    match landed()? {
        Landed::Yes => {}
        Landed::No(why) => return keep(why),
    }
    match origin {
        None => return Ok(Decision::Gone),
        Some(x) if x != l.sha => {
            return keep(format!(
                "origin has it at {}, not the pushed {}",
                short(x),
                short(&l.sha)
            ));
        }
        Some(_) => {}
    }
    match open_base()?.first() {
        Some(n) => keep(format!("PR #{n} is based on it")),
        None => Ok(Decision::Delete),
    }
}

/// Open PRs of the repo whose base is `base`, cross-repo ones included.
fn open_prs_on(
    dir: &Path,
    gh_repo: &str,
    base: &str,
    deadline: Option<Instant>,
) -> Result<Vec<i64>, String> {
    let mut cmd = Command::new(gh_bin());
    cmd.current_dir(dir)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .args([
            "pr",
            "list",
            &format!("--repo={gh_repo}"),
            &format!("--base={base}"),
            "--state=open",
            "--json=number",
            "--limit=20",
        ]);
    let deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(READ_SECS));
    let out = git::output_by(&mut cmd, Some(deadline))
        .map_err(|e| format!("could not run gh pr list: {e:#}"))?;
    if !out.status.success() {
        return Err(format!(
            "gh pr list failed: {}",
            assemble::escape(String::from_utf8_lossy(&out.stderr).trim())
        ));
    }
    let v: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("parsing gh pr list output: {e}"))?;
    let list = v.as_array().ok_or("gh pr list did not print a list")?;
    Ok(list
        .iter()
        .filter_map(|p| p.get("number").and_then(Value::as_i64))
        .collect())
}

enum Pushed {
    Layers(StackPushed),
    /// The step does nothing, for this reason.
    Skip(String),
}

fn load_pushed(conn: &Connection, stack: &Stack) -> Result<Pushed> {
    Ok(match push::stack_pushed(conn, stack)? {
        Ok(p) => Pushed::Layers(p),
        Err(why) => Pushed::Skip(why),
    })
}

fn failed(e: impl std::fmt::Display) -> (Outcome, String) {
    (Outcome::Failed, format!("{e}"))
}

/// The `remote` step: deletes the merged layer branches on origin, only when `enabled`.
pub(crate) fn remote(
    conn: &Connection,
    id: i64,
    repo: &Path,
    enabled: bool,
    deadline: Option<Instant>,
) -> (Outcome, String) {
    match remote_inner(conn, id, repo, enabled, deadline) {
        Ok(r) => r,
        Err(e) => failed(format!("{e:#}")),
    }
}

fn remote_inner(
    conn: &Connection,
    id: i64,
    repo: &Path,
    enabled: bool,
    deadline: Option<Instant>,
) -> Result<(Outcome, String)> {
    let Some(stack) = stack::of_carrier(conn, id)? else {
        return Ok((Outcome::Skipped, "not a stack task".to_owned()));
    };
    if !enabled {
        return Ok((
            Outcome::Skipped,
            format!(
                "branches on origin are deleted only by an explicit `sr stack cleanup {}`; \
                 automatic done, `sr task cleanup --all` and --keep-remote never delete them",
                stack.name
            ),
        ));
    }
    let pushed = match load_pushed(conn, &stack)? {
        Pushed::Layers(p) => p,
        Pushed::Skip(why) => return Ok((Outcome::Skipped, why)),
    };
    let has_remote: bool = conn.query_row(
        "SELECT r.remote IS NOT NULL FROM workspace w JOIN repo r ON r.id = w.repo_id
         WHERE w.id = ?1",
        params![stack.workspace_id],
        |r| r.get(0),
    )?;
    if !has_remote {
        return Ok((Outcome::Skipped, "the repo has no origin remote".to_owned()));
    }
    let gate = Gate::stack_task(
        repo,
        DoneWhen::Merged,
        &stack.trunk,
        true,
        pushed.clone(),
        deadline,
    );
    let prs = match gate.stack_prs() {
        Ok(p) => p.clone(),
        Err(e) => {
            return Ok(failed(match e {
                crate::done::StackApiError::Gone(w) => format!(
                    "GitHub stack #{} is gone ({w}), so the PRs' states cannot be read",
                    pushed.gh_stack.unwrap_or_default()
                ),
                crate::done::StackApiError::Failed(w) => w.clone(),
            }));
        }
    };
    let on_origin = match push::ls_remote_by(repo, &pushed.prefix, deadline) {
        Ok(m) => m,
        Err(e) => return Ok(failed(format!("{e:#}"))),
    };
    let gh_repo = gate.gh_repo().clone().map_err(|e| anyhow::anyhow!(e.why))?;

    let (mut deleted, mut errors, mut parts) = (0, 0, Vec::new());
    for l in &pushed.layers {
        let pr = prs.iter().find(|p| Some(p.number) == l.pr);
        let decision = decide(
            &pushed,
            l,
            pr,
            &mut || match gate.layer_landed(&pushed, l) {
                Ok(Verdict::Met(_)) => Ok(Landed::Yes),
                Ok(Verdict::Unmet(d)) => Ok(Landed::No(d)),
                Ok(Verdict::Unknown(d)) => Err(d),
                Err(e) => Err(format!("{e:#}")),
            },
            on_origin.get(&l.branch).map(String::as_str),
            &mut || open_prs_on(repo, &gh_repo, &l.branch, deadline),
        );
        match decision {
            Ok(Decision::Keep(why)) => parts.push(format!("kept {}: {why}", l.branch)),
            Ok(Decision::Gone) => {
                record_gone(conn, id, l);
                parts.push(format!("{} is already gone from origin", l.branch));
            }
            Ok(Decision::Delete) => match delete_on_origin(repo, l) {
                Ok(Deleted::Yes) => {
                    deleted += 1;
                    let body = format!("{} at {}", l.branch, l.sha);
                    if let Err(e) = store::add_event(
                        conn,
                        id,
                        None,
                        "stack_remote_deleted",
                        "sr",
                        Some(&body),
                        None,
                    ) {
                        errln!("sr: warning: could not record stack_remote_deleted: {e:#}");
                    }
                    parts.push(format!("deleted {} on origin (was {})", l.branch, l.sha));
                }
                Ok(Deleted::Moved) => parts.push(format!(
                    "kept {}: origin moved it after the check, so the lease refused the delete",
                    l.branch
                )),
                Err(e) => {
                    errors += 1;
                    parts.push(format!("could not delete {}: {e}", l.branch));
                }
            },
            Err(e) => {
                errors += 1;
                parts.push(format!("could not check {}: {e}", l.branch));
            }
        }
    }
    let outcome = if errors > 0 {
        Outcome::Failed
    } else if deleted > 0 {
        Outcome::Taken
    } else {
        Outcome::Skipped
    };
    Ok((outcome, parts.join("; ")))
}

/// Records a layer origin no longer has, once, so a rerun after a crash between the delete and
/// its event still leaves the record.
fn record_gone(conn: &Connection, id: i64, l: &PushedLayer) {
    let known: rusqlite::Result<bool> = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM task_event WHERE task_id = ?1
                        AND kind = 'stack_remote_deleted'
                        AND substr(body, 1, length(?2) + 1) = ?2 || ' ')",
        params![id, l.branch],
        |r| r.get(0),
    );
    if known.unwrap_or(true) {
        return;
    }
    let body = format!("{} at {} (already gone)", l.branch, l.sha);
    if let Err(e) = store::add_event(
        conn,
        id,
        None,
        "stack_remote_deleted",
        "sr",
        Some(&body),
        None,
    ) {
        errln!("sr: warning: could not record stack_remote_deleted: {e:#}");
    }
}

enum Deleted {
    Yes,
    /// The lease failed: the branch is no longer at the pushed sha.
    Moved,
}

/// The push arguments that delete `l` on origin only while it is still at the pushed sha.
fn delete_args(l: &PushedLayer) -> [String; 2] {
    [
        format!("--force-with-lease=refs/heads/{}:{}", l.branch, l.sha),
        format!(":refs/heads/{}", l.branch),
    ]
}

/// Deletes the branch on origin only if it is still at the pushed sha.
fn delete_on_origin(repo: &Path, l: &PushedLayer) -> Result<Deleted, String> {
    let out = push::hardened_push(repo, false, &delete_args(l)).map_err(|e| format!("{e:#}"))?;
    if out.status.success() {
        return Ok(Deleted::Yes);
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if text.contains("stale info") {
        return Ok(Deleted::Moved);
    }
    Err(format!(
        "git push failed: {}",
        assemble::escape(text.trim())
    ))
}

/// What `close_if_landed` did.
pub(crate) enum Closing {
    /// Not an open design stack with a finished push.
    NotApplicable,
    /// The stack's members and its task were recorded done.
    Closed,
    /// Something is still open or unknown; the text says what.
    Waiting(String),
    /// A PR was closed without merging: only the user can decide what that means.
    NeedsUser(String),
}

/// Closes an open pushed design stack when every member's work is on the fetched trunk and
/// GitHub shows no open PR of it (D-43): each member and the stack task are recorded done in one
/// transaction, then cleanup runs. A failed GitHub read leaves everything open.
pub(crate) fn close_if_landed(ctx: &mut Ctx, repo: &Path, st: &Stack) -> Result<Closing> {
    if !st.is_design() || stack::is_closed(&ctx.conn, st)? {
        return Ok(Closing::NotApplicable);
    }
    let rows = push::push_rows(&ctx.conn, st.id)?;
    let Some(last) = rows.last() else {
        return Ok(Closing::NotApplicable);
    };
    if !last.complete() {
        return Ok(Closing::Waiting(
            "its latest push is not finished".to_owned(),
        ));
    }
    let wait = |why: String| Ok(Closing::Waiting(why));
    let sync = match push::sync_merged(&ctx.conn, repo, st) {
        Ok(Some(s)) => s,
        Ok(None) => return Ok(Closing::NotApplicable),
        Err(e) => return wait(format!("{e:#}")),
    };
    if !sync.closed_unmerged.is_empty() {
        return Ok(Closing::NeedsUser(format!(
            "{} closed without merging; sr never reopens a PR",
            sync.closed_unmerged
                .iter()
                .map(|n| format!("PR #{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    if !sync.stops.is_empty() {
        return wait(sync.stops.join("; "));
    }
    if let Some(p) = sync.prs.iter().find(|p| p.open) {
        return wait(format!("PR #{} is open", p.number));
    }
    let members = stack::layer_members(&ctx.conn, st.id)?;
    if members.is_empty() {
        return Ok(Closing::NotApplicable);
    }
    let merged = stack::merged_tasks(&ctx.conn, st.id)?;
    let ordered = push::recorded_stack_layers(&ctx.conn, st)?;
    let tracking = format!("refs/remotes/origin/{}", st.trunk);
    let anchors = push::merged_layer_anchors(&ctx.conn, st)?;
    let verdicts = stack_verdicts(repo, &tracking, &ordered, &anchors)?;
    for m in members.iter().filter(|m| !merged.contains(m)) {
        let Some(layer) = assemble::layers_of(&ctx.conn, st.id, last.assembly)?
            .into_iter()
            .find(|l| l.task == *m)
        else {
            return wait(format!("T-{m} is not in a pushed layer"));
        };
        if crate::gate::passed_head(&ctx.conn, *m)?.as_deref() != Some(layer.source_tip.as_str()) {
            return wait(format!("T-{m} has work its pushed layer does not hold"));
        }
        let verdict = match ordered.iter().position(|(b, _)| *b == layer.branch) {
            Some(i) => verdicts[i].clone(),
            None => cleanup::unlanded(repo, &tracking, &layer.sha)?,
        };
        if let Some(why) = verdict {
            return wait(format!("T-{m}'s work is not on the trunk: {why}"));
        }
    }
    let ids: Vec<i64> = members
        .iter()
        .copied()
        .filter(|m| {
            !matches!(
                status::task_status(&ctx.conn, *m),
                Ok(Status::Done | Status::Canceled)
            )
        })
        .collect();
    let tx = ctx.conn.unchecked_transaction()?;
    for m in &ids {
        store::add_event(
            &tx,
            *m,
            None,
            "done",
            "sr",
            Some("stack: its work is on the trunk and its PR is closed"),
            None,
        )?;
    }
    store::add_event(
        &tx,
        st.carrier,
        None,
        "done",
        "sr",
        Some("stack: every member's work is on the trunk and no PR is open"),
        None,
    )?;
    tx.commit()?;
    let mut all = ids.clone();
    all.push(st.carrier);
    let fresh = ctx.sync(None);
    for id in &all {
        outln!("T-{id} done (its work is on the trunk)");
        crate::rerun::remove_task_scratch(&ctx.conn, *id);
        let report = cleanup::run(
            &ctx.conn,
            &ctx.orca,
            *id,
            &cleanup::Options {
                keep_worktree: false,
                orca_state_fresh: fresh,
                worker_ended: false,
                rerun_workspace: None,
                deadline: None,
                to_stderr: false,
                expect_tip: None,
                scan: cleanup::ScanCell::default(),
                remote_layers: false,
                stack_task: false,
            },
        );
        if !report.failed.is_empty() {
            errln!(
                "sr: warning: cleanup of T-{id} failed at {}; {}",
                report.failed.join(", "),
                report.next_step(&format!("sr task cleanup T-{id}"))
            );
        }
    }
    assemble::drop_keep_refs(repo, st.id);
    crate::watch::on_done(ctx, &all);
    Ok(Closing::Closed)
}

/// `cleanup::unlanded_stack` over the `(branch, sha)` layers, bottom to top; `anchors` marks
/// the layers sr recorded merged.
fn stack_verdicts(
    repo: &Path,
    tracking: &str,
    ordered: &[(String, String)],
    anchors: &[bool],
) -> Result<Vec<Option<String>>> {
    let shas: Vec<String> = ordered.iter().map(|(_, s)| s.clone()).collect();
    cleanup::unlanded_stack(repo, tracking, &shas, anchors)
}

/// For `sr task list`, offline: an open pushed design stack whose members' pushed work is all on
/// the local trunk ref. It reads git only; GitHub's view is left to `sr stack show`.
pub(crate) fn landed_note(conn: &Connection, carrier: i64, repo: &Path) -> Result<Option<String>> {
    let Some(st) = stack::of_carrier(conn, carrier)?.filter(Stack::is_design) else {
        return Ok(None);
    };
    if stack::is_closed(conn, &st)? || !stack::is_pushed(conn, st.id)? {
        return Ok(None);
    }
    let members = stack::layer_members(conn, st.id)?;
    if members.is_empty() {
        return Ok(None);
    }
    let merged = stack::merged_tasks(conn, st.id)?;
    let rows = push::push_rows(conn, st.id)?;
    let Some(last) = rows.iter().rev().find(|r| r.complete()) else {
        return Ok(None);
    };
    let layers = assemble::layers_of(conn, st.id, last.assembly)?;
    let ordered = push::recorded_stack_layers(conn, &st)?;
    let tracking = format!("refs/heads/{}", st.trunk);
    let anchors = push::merged_layer_anchors(conn, &st)?;
    let verdicts = stack_verdicts(repo, &tracking, &ordered, &anchors)?;
    for m in members.iter().filter(|m| !merged.contains(m)) {
        let Some(l) = layers.iter().find(|l| l.task == *m) else {
            return Ok(None);
        };
        let verdict = match ordered.iter().position(|(b, _)| *b == l.branch) {
            Some(i) => verdicts[i].clone(),
            None => cleanup::unlanded(repo, &tracking, &l.sha)?,
        };
        if verdict.is_some() {
            return Ok(None);
        }
    }
    Ok(Some(format!(
        "on the trunk, PRs not confirmed; run `sr stack show {}`",
        st.name
    )))
}

/// The `layers` step: deletes the local layer refs whose layer meets the repo's rule, each only
/// at the sha it was assembled at. `shared` is a gate the cleanup already built for the stack.
pub(crate) fn layers(
    conn: &Connection,
    id: i64,
    repo: &Path,
    deadline: Option<Instant>,
    shared: Option<&Gate>,
) -> (Outcome, String) {
    match layers_inner(conn, id, repo, deadline, shared) {
        Ok(r) => r,
        Err(e) => failed(format!("{e:#}")),
    }
}

fn layers_inner(
    conn: &Connection,
    id: i64,
    repo: &Path,
    deadline: Option<Instant>,
    shared: Option<&Gate>,
) -> Result<(Outcome, String)> {
    let Some(stack) = stack::of_carrier(conn, id)? else {
        return Ok((Outcome::Skipped, "not a stack task".to_owned()));
    };
    if layer_refs(conn, &stack, repo)?.is_empty() {
        return Ok((Outcome::Skipped, "no layer refs remain".to_owned()));
    }
    let own;
    let gate = match shared.filter(|g| g.pushed_stack().is_some()) {
        Some(g) => g,
        None => match push::stack_gate(conn, id, repo, deadline)? {
            Some(StackGate::Ready(g)) => {
                own = *g;
                &own
            }
            Some(StackGate::Keep(why)) => return Ok((Outcome::Skipped, why)),
            Some(StackGate::NotPushed(why)) => {
                let canceled = status::task_status(conn, id)? == Status::Canceled;
                return Ok((
                    Outcome::Skipped,
                    if canceled && why.ends_with("was never pushed") {
                        format!(
                            "stack {} was canceled before the push; its layer refs are kept",
                            stack.name
                        )
                    } else {
                        why
                    },
                ));
            }
            None => return Ok((Outcome::Skipped, "not a stack task".to_owned())),
        },
    };
    let Some(pushed) = gate.pushed_stack() else {
        return Ok((Outcome::Skipped, "not a stack task".to_owned()));
    };
    let checked_out: Vec<String> = git::run(repo, &["worktree", "list", "--porcelain"])?
        .lines()
        .filter_map(|l| l.strip_prefix("branch ").map(str::to_owned))
        .collect();
    let rule = gate.rule_name();
    let (mut deleted, mut errors, mut parts) = (0, 0, Vec::new());
    for l in &pushed.layers {
        let full = format!("refs/heads/{}", l.branch);
        let Some(tip) = cleanup::branch_tip(repo, &full)? else {
            continue;
        };
        if tip != l.sha {
            parts.push(format!(
                "kept {}: it is at {}, not the assembled {}",
                l.branch,
                short(&tip),
                short(&l.sha)
            ));
            continue;
        }
        if checked_out.contains(&full) {
            parts.push(format!(
                "kept {}: another worktree has it checked out",
                l.branch
            ));
            continue;
        }
        match gate.layer_met(pushed, l) {
            Ok(Verdict::Met(_)) => match cleanup::delete_if_at(repo, &l.branch, &l.sha) {
                Ok(Ok(_)) => {
                    deleted += 1;
                    parts.push(format!("deleted {} (was {})", l.branch, l.sha));
                }
                Ok(Err(h)) => parts.push(format!("kept {}: {}", l.branch, h.why())),
                Err(e) => {
                    errors += 1;
                    parts.push(format!("could not delete {}: {e:#}", l.branch));
                }
            },
            Ok(Verdict::Unmet(d)) => {
                parts.push(format!("kept {}: {d} (done when {rule})", l.branch))
            }
            Ok(Verdict::Unknown(d)) => {
                errors += 1;
                parts.push(format!(
                    "could not check {}: {d} (done when {rule})",
                    l.branch
                ));
            }
            Err(e) => {
                errors += 1;
                parts.push(format!("could not check {}: {e:#}", l.branch));
            }
        }
    }
    let outcome = if errors > 0 {
        Outcome::Failed
    } else if deleted > 0 {
        Outcome::Taken
    } else {
        Outcome::Skipped
    };
    Ok((outcome, parts.join("; ")))
}

/// The layer branches sr made for the stack, in any assembly, whose ref still exists.
fn layer_refs(conn: &Connection, stack: &Stack, repo: &Path) -> Result<Vec<String>> {
    let branches: Vec<String> = conn
        .prepare("SELECT DISTINCT branch FROM stack_layer WHERE stack_id = ?1 ORDER BY branch")?
        .query_map(params![stack.id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(branches
        .into_iter()
        .filter(|b| git::ref_exists(repo, &format!("refs/heads/{b}")))
        .collect())
}

/// Whether a closed stack task still has layer refs, so cleanup has something left to look at.
pub(crate) fn layers_remain(conn: &Connection, id: i64, repo: &Path) -> Result<bool> {
    let Some(stack) = stack::of_carrier(conn, id)? else {
        return Ok(false);
    };
    Ok(!layer_refs(conn, &stack, repo)?.is_empty())
}

/// `sr stack cleanup <name> [--keep-remote]`: cleans up the closed stack task, deleting its merged
/// layer branches on origin unless `keep_remote`.
pub fn cleanup_cmd(
    ctx: &mut Ctx,
    name: &str,
    keep_remote: bool,
    workspace: Option<&str>,
) -> Result<()> {
    refuse_worker(ctx, "sr stack cleanup")?;
    let w = stack::locate(ctx, workspace)?;
    let st = stack::require_stack(&ctx.conn, w.ws, name)?;
    crate::feature::guard_owner(ctx, st.carrier, "sr stack cleanup")?;
    if !stack::is_closed(&ctx.conn, &st)? {
        anyhow::bail!(
            "stack {name} is still open (its stack task T-{c} is {}); close it first: it closes on \
             its own once its done-when is met, or `sr task done T-{c}` once pushed",
            status::task_status(&ctx.conn, st.carrier)?,
            c = st.carrier
        );
    }
    crate::app::task_cleanup(
        ctx,
        &format!("T-{}", st.carrier),
        crate::app::CleanupArgs {
            keep_worktree: false,
            worker_ended: false,
            keep_remote,
            confirm: workspace,
        },
    )
}

/// Refuses from a worker: deleting branches on origin is a write to a shared system.
pub(crate) fn refuse_worker(ctx: &Ctx, what: &str) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        anyhow::bail!(
            "refusing `{what}`: {why}. It can delete branches on origin, which only the \
             Director does on the user's go-ahead"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn stack() -> StackPushed {
        let layer = |position, pr, sha: &str| PushedLayer {
            position,
            branch: format!("sr/stack/s1-s/{position}-t-{position}"),
            sha: sha.to_owned(),
            pr,
            merged: false,
        };
        StackPushed {
            name: "s".to_owned(),
            prefix: "sr/stack/s1-s/".to_owned(),
            layers: vec![layer(1, Some(101), A), layer(2, Some(102), B)],
            gh_stack: Some(7),
        }
    }

    fn pr(n: i64, open: bool, merged: bool, head: &str) -> ApiPr {
        ApiPr {
            number: n,
            open,
            merged,
            head_ref: head.to_owned(),
            head_sha: String::new(),
            base_ref: String::new(),
            draft: false,
        }
    }

    /// Facts under which layer 1 is deletable; each test spoils one.
    struct Facts {
        pr: Option<ApiPr>,
        landed: std::result::Result<bool, String>,
        origin: Option<String>,
        open_base: std::result::Result<Vec<i64>, String>,
    }

    fn good() -> Facts {
        Facts {
            pr: Some(pr(101, false, true, "sr/stack/s1-s/1-t-1")),
            landed: Ok(true),
            origin: Some(A.to_owned()),
            open_base: Ok(vec![]),
        }
    }

    fn run(f: &Facts) -> std::result::Result<Decision, String> {
        let s = stack();
        decide(
            &s,
            &s.layers[0],
            f.pr.as_ref(),
            &mut || match &f.landed {
                Ok(true) => Ok(Landed::Yes),
                Ok(false) => Ok(Landed::No("not on origin/main".to_owned())),
                Err(e) => Err(e.clone()),
            },
            f.origin.as_deref(),
            &mut || f.open_base.clone(),
        )
    }

    fn kept(d: std::result::Result<Decision, String>) -> String {
        match d {
            Ok(Decision::Keep(why)) => why,
            other => panic!("expected a kept layer, got {other:?}"),
        }
    }

    #[test]
    fn a_merged_landed_unbased_layer_at_its_pushed_sha_is_deleted() {
        assert_eq!(run(&good()), Ok(Decision::Delete));
    }

    #[test]
    fn each_condition_failing_alone_keeps_the_layer() {
        let mut f = good();
        f.pr = Some(pr(101, true, false, "sr/stack/s1-s/1-t-1"));
        assert_eq!(kept(run(&f)), "PR #101 is open");
        f.pr = Some(pr(101, false, false, "sr/stack/s1-s/1-t-1"));
        assert_eq!(kept(run(&f)), "PR #101 was closed without merging");
        f.pr = Some(pr(101, false, true, "someone/else"));
        assert!(kept(run(&f)).contains("is from someone/else"));
        f.pr = None;
        assert!(kept(run(&f)).contains("is not in GitHub stack #7"));
        f = good();
        f.landed = Ok(false);
        assert_eq!(kept(run(&f)), "not on origin/main");
        f = good();
        f.origin = Some(B.to_owned());
        assert!(kept(run(&f)).contains("origin has it at bbbbbbbbbb, not the pushed aaaaaaaaaa"));
        f = good();
        f.open_base = Ok(vec![105]);
        assert_eq!(kept(run(&f)), "PR #105 is based on it");
    }

    #[test]
    fn a_branch_origin_no_longer_has_is_already_gone() {
        let mut f = good();
        f.origin = None;
        assert_eq!(run(&f), Ok(Decision::Gone));
        // But only for a merged and landed layer.
        f.pr = Some(pr(101, true, false, "sr/stack/s1-s/1-t-1"));
        assert_eq!(kept(run(&f)), "PR #101 is open");
    }

    #[test]
    fn a_failed_lookup_is_an_error_not_a_deletion() {
        let mut f = good();
        f.landed = Err("could not fetch origin/main".to_owned());
        assert!(run(&f).is_err());
        f = good();
        f.open_base = Err("gh pr list failed".to_owned());
        assert!(run(&f).is_err());
    }

    #[test]
    fn a_branch_outside_the_stacks_own_prefix_is_never_deleted() {
        let mut s = stack();
        s.layers[0].branch = "main".to_owned();
        let f = good();
        let d = decide(
            &s,
            &s.layers[0],
            Some(&pr(101, false, true, "main")),
            &mut || Ok(Landed::Yes),
            f.origin.as_deref(),
            &mut || Ok(vec![]),
        );
        assert!(kept(d).contains("is not under sr/stack/s1-s/"));
        s.layers[0].branch = "sr/stack/s1-s/../main".to_owned();
        let d = decide(
            &s,
            &s.layers[0],
            Some(&pr(101, false, true, "x")),
            &mut || Ok(Landed::Yes),
            None,
            &mut || Ok(vec![]),
        );
        assert!(kept(d).contains("is not under"));
    }

    #[test]
    fn the_delete_names_one_branch_and_leases_it_at_the_pushed_sha() {
        let s = stack();
        assert_eq!(
            delete_args(&s.layers[1]),
            [
                format!("--force-with-lease=refs/heads/sr/stack/s1-s/2-t-2:{B}"),
                ":refs/heads/sr/stack/s1-s/2-t-2".to_owned()
            ]
        );
    }

    #[test]
    fn the_open_base_lookup_runs_only_when_the_cheaper_checks_pass() {
        let s = stack();
        let mut asked = false;
        let d = decide(
            &s,
            &s.layers[0],
            Some(&pr(101, true, false, "sr/stack/s1-s/1-t-1")),
            &mut || Ok(Landed::Yes),
            Some(A),
            &mut || {
                asked = true;
                Ok(vec![])
            },
        );
        assert!(matches!(d, Ok(Decision::Keep(_))));
        assert!(!asked);
    }
}
