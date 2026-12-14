//! Base sync (D-29): with `sr repo set --sync-base on`, `sr watch --once` fast-forwards the
//! local base branch when origin's moves. It never rebases, resets or makes a merge commit.

use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::app::Ctx;
use crate::cleanup::{self, raw_commit};
use crate::git;
use crate::watch::Limits;

/// What one repo's sync found, and whether it moved the branch.
struct Outcome {
    kind: &'static str,
    detail: String,
}

fn skip(detail: String) -> Outcome {
    Outcome {
        kind: "skipped",
        detail,
    }
}

/// Syncs the repo of every workspace with base sync on (or just `ws`'s repo).
pub fn run(ctx: &mut Ctx, ws: Option<i64>, lim: &Limits) -> Result<()> {
    let repos: Vec<(i64, String, String)> = ctx
        .conn
        .prepare(
            "SELECT r.id, r.path, r.default_base FROM repo r
             WHERE r.sync_base = 1 AND r.remote IS NOT NULL
               AND (?1 IS NULL OR r.id = (SELECT repo_id FROM workspace WHERE id = ?1))
             ORDER BY r.id",
        )?
        .query_map(params![ws], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, path, base) in repos {
        let outcome = sync_one(Path::new(&path), &base, lim)
            .unwrap_or_else(|e| skip(format!("failed: {e:#}")));
        record(&ctx.conn, id, &outcome)?;
    }
    Ok(())
}

/// The last result is kept; an event is written only when it changed.
fn record(conn: &Connection, repo: i64, o: &Outcome) -> Result<()> {
    let detail: String = o.detail.chars().take(600).collect();
    let last: Option<(String, String)> = conn
        .query_row(
            "SELECT outcome, detail FROM repo_sync WHERE repo_id = ?1",
            params![repo],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    conn.execute(
        "INSERT INTO repo_sync(repo_id, checked_at, outcome, detail)
         VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?2, ?3)
         ON CONFLICT(repo_id) DO UPDATE SET checked_at = excluded.checked_at,
             outcome = excluded.outcome, detail = excluded.detail",
        params![repo, o.kind, detail],
    )?;
    let moved = o.kind == "fast-forwarded";
    if moved || last.as_ref() != Some(&(o.kind.to_owned(), detail.clone())) {
        conn.execute(
            "INSERT INTO watch_event(repo_id, kind, actor, body) VALUES (?1, ?2, 'sr', ?3)",
            params![
                repo,
                format!("sync_base_{}", o.kind.replace('-', "_")),
                detail
            ],
        )?;
    }
    Ok(())
}

fn sync_one(repo: &Path, base: &str, lim: &Limits) -> Result<Outcome> {
    let tracking = format!("refs/remotes/origin/{base}");
    let spec = format!("+refs/heads/{base}:{tracking}");
    match git::fetch_by(
        repo,
        &["fetch", "--quiet", "--no-tags", "origin", &spec],
        &[&tracking],
        lim.call_deadline(),
    ) {
        Ok((true, _, _)) => {}
        Ok((false, _, e)) => return Ok(skip(format!("could not fetch origin/{base}: {e}"))),
        Err(e) => return Ok(skip(format!("could not fetch origin/{base}: {e:#}"))),
    }
    let local_ref = format!("refs/heads/{base}");
    let Some(local) = cleanup::branch_tip(repo, &local_ref)? else {
        return Ok(skip(format!("no local {base} (sr never creates it)")));
    };
    let remote = raw_commit(repo, &tracking)?;
    if local == remote {
        return Ok(Outcome {
            kind: "up-to-date",
            detail: format!("{base} is at origin/{base} ({})", short(&remote)),
        });
    }
    if !is_ancestor(repo, &local, &remote)? {
        if is_ancestor(repo, &remote, &local)? {
            let n = git::run(
                repo,
                &["rev-list", "--count", &format!("{remote}..{local}")],
            )?;
            return Ok(skip(format!("local {base} has {n} commit(s) of its own")));
        }
        return Ok(skip(format!(
            "local {base} has diverged from origin/{base}"
        )));
    }
    if let Some(hold) = cleanup::branch_in_progress(repo, &local_ref)? {
        return Ok(skip(format!("not moved: {}", hold.why())));
    }
    match checked_out_in(repo, &local_ref)? {
        None => {
            let (ok, _) = git::run_status(repo, &["update-ref", &local_ref, &remote, &local])?;
            Ok(if ok {
                moved(base, &local, &remote)
            } else {
                skip(format!("{base} moved while syncing; nothing changed"))
            })
        }
        Some(wt) => {
            if let Some(why) = dirty_or_busy(Path::new(&wt))? {
                return Ok(skip(format!(
                    "{base} is checked out in {wt} with changes ({why})"
                )));
            }
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&wt)
                .args(["merge", "--ff-only", "--quiet", &remote])
                .output()?;
            Ok(if out.status.success() {
                moved(base, &local, &remote)
            } else {
                skip(format!(
                    "git merge --ff-only failed in {wt}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            })
        }
    }
}

fn moved(base: &str, from: &str, to: &str) -> Outcome {
    Outcome {
        kind: "fast-forwarded",
        detail: format!("fast-forwarded {base} {} -> {}", short(from), short(to)),
    }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

fn is_ancestor(repo: &Path, a: &str, b: &str) -> Result<bool> {
    Ok(git::run_status(repo, &["merge-base", "--is-ancestor", a, b])?.0)
}

/// The worktree that has `full` checked out, if any.
fn checked_out_in(repo: &Path, full: &str) -> Result<Option<String>> {
    let list = git::run(repo, &["worktree", "list", "--porcelain"])?;
    let mut path = None;
    for l in list.lines() {
        if let Some(p) = l.strip_prefix("worktree ") {
            path = Some(p.to_owned());
        } else if l.strip_prefix("branch ") == Some(full) {
            return Ok(path);
        }
    }
    Ok(None)
}

/// Why a checkout holds changes or a git operation in progress, if it does.
fn dirty_or_busy(wt: &Path) -> Result<Option<String>> {
    let dirty = git::run(
        wt,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ],
    )?;
    if !dirty.is_empty() {
        return Ok(Some(format!(
            "{} uncommitted or untracked path(s)",
            dirty.lines().count()
        )));
    }
    for marker in cleanup::IN_PROGRESS {
        let p = git::run(
            wt,
            &["rev-parse", "--path-format=absolute", "--git-path", marker],
        )?;
        if Path::new(&p).exists() {
            return Ok(Some(format!("{marker} in progress")));
        }
    }
    Ok(None)
}
