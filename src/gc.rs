//! `sr gc` (D-21): delete build output from task worktrees without closing any task.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use rusqlite::{Connection, params};

use crate::app::{self, Ctx};
use crate::reclaim::{self, Inodes, Reclaim};
use crate::status::{AttemptFacts, Status};
use crate::{git, store, view};

/// What gc may touch when `--status` is not given: tasks nobody is mid-round on.
const DEFAULT: [Status; 6] = [
    Status::Todo,
    Status::Review,
    Status::Ready,
    Status::Failed,
    Status::Done,
    Status::Canceled,
];

pub struct Args<'a> {
    pub dry_run: bool,
    pub all: bool,
    pub workspace: Option<&'a str>,
    pub statuses: &'a [String],
}

pub fn run(ctx: &mut Ctx, args: Args) -> Result<()> {
    let statuses = parse_statuses(args.statuses)?;
    let ws = if args.all {
        None
    } else {
        Some(app::resolve_workspace(&ctx.conn, args.workspace)?)
    };
    // Ingest only: unlike `sync`, this never runs done detection, so gc closes nothing.
    if !ctx.try_ingest() {
        bail!(
            "could not read Orca's worker list, so a running worker cannot be ruled out; nothing was deleted"
        );
    }
    let off_limits = off_limits(&ctx.conn)?;
    let mut lists: HashMap<String, Result<Vec<PathBuf>, String>> = HashMap::new();
    let mut seen = Inodes::new();
    let (mut bytes, mut cleared, mut failed) = (0, 0, 0);
    for row in view::tasks(&ctx.conn, ws)? {
        let Some(wt) = row.worktree.as_deref() else {
            continue;
        };
        // A worktree that is gone has nothing to reclaim, so it gets no line.
        if !statuses.contains(&row.status) || std::fs::symlink_metadata(wt).is_err() {
            continue;
        }
        let id = store::parse_task_id(&row.id)?;
        let head = if args.all {
            format!("{:<5} {:<8} {}", row.id, row.status, row.workspace)
        } else {
            format!("{:<5} {:<8}", row.id, row.status)
        };
        if let Some(dispatch) = live_worker(&ctx.conn, id)? {
            outln!("{head}  skipped: worker {dispatch} may still be running");
            continue;
        }
        let list = lists
            .entry(row.repo.clone())
            .or_insert_with(|| worktrees_of(&row.repo));
        if let Err(why) = managed(wt, list, &off_limits) {
            outln!("{head}  skipped: not a worktree sr manages ({why})");
            continue;
        }
        let r = reclaim::build_output(Path::new(wt), args.dry_run, &mut seen);
        let freed = reclaim::size(r.bytes);
        let what = reclaim::list_some(&r.deleted);
        let (detail, event) = describe(&r, args.dry_run, &freed, &what);
        outln!("{head}  {wt}  {detail}");
        bytes += r.bytes;
        cleared += usize::from(!r.deleted.is_empty());
        failed += usize::from(r.error.is_some());
        if !args.dry_run
            && (!r.deleted.is_empty() || r.error.is_some())
            && let Err(e) =
                store::add_event(&ctx.conn, id, None, "gc_build", "sr", Some(&event), None)
        {
            errln!(
                "sr: warning: could not record gc_build for {}: {e:#}",
                row.id
            );
        }
    }
    if args.dry_run {
        outln!(
            "total would free {} in {cleared} worktree(s) (dry run: nothing deleted)",
            reclaim::size(bytes)
        );
    } else {
        outln!("total {} in {cleared} worktree(s)", reclaim::size(bytes));
    }
    if failed > 0 {
        bail!("{failed} worktree(s) failed; the others were reclaimed");
    }
    Ok(())
}

/// The statuses to reclaim from; `in_progress` is always refused.
fn parse_statuses(given: &[String]) -> Result<Vec<Status>> {
    if given.is_empty() {
        return Ok(DEFAULT.to_vec());
    }
    let mut out = Vec::new();
    for g in given {
        let Some(s) = Status::ALL.into_iter().find(|s| s.as_str() == g) else {
            let all: Vec<_> = Status::ALL.iter().map(|s| s.as_str()).collect();
            bail!("unknown status {g}; one of {}", all.join(", "));
        };
        if s == Status::InProgress {
            bail!("in_progress tasks have a running worker, so gc never touches them");
        }
        out.push(s);
    }
    Ok(out)
}

/// The line detail, and the `gc_build` event body.
fn describe(r: &Reclaim, dry_run: bool, freed: &str, what: &str) -> (String, String) {
    let mut parts = Vec::new();
    if !r.deleted.is_empty() {
        let freed = if dry_run {
            format!("would free {freed}")
        } else {
            freed.to_owned()
        };
        parts.push(format!("{freed}  {what}"));
    }
    if !r.skipped.is_empty() {
        parts.push(format!("kept {}", r.skipped.join("; ")));
    }
    if let Some(e) = &r.error {
        parts.push(format!("failed: {e}"));
    }
    let event = if r.error.is_some() {
        format!("failed: {}", parts.join("; "))
    } else {
        format!("taken: deleted {what} ({freed} freed)")
    };
    let detail = match (parts.is_empty(), r.deleted.is_empty()) {
        (true, _) => "no build output".to_owned(),
        (false, true) if r.error.is_none() => format!("nothing deleted; {}", parts.join("; ")),
        _ => parts.join("; "),
    };
    (detail, event)
}

/// The dispatch of an attempt that may still be working, judged as cleanup judges it: only an
/// exited process, a released or never-started worker, or a reported outcome rules it out.
fn live_worker(conn: &Connection, task_id: i64) -> Result<Option<String>> {
    let mut stmt = conn.prepare(
        "SELECT a.orca_dispatch_id, a.outcome, a.orca_state, a.liveness,
                EXISTS(SELECT 1 FROM task_event e
                       WHERE e.attempt_id = a.id AND e.kind = 'worker_released'),
                EXISTS(SELECT 1 FROM task_event e
                       WHERE e.attempt_id = a.id AND e.kind = 'attempt_failed')
         FROM attempt a WHERE a.task_id = ?1 ORDER BY a.id",
    )?;
    let rows = stmt.query_map(params![task_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            AttemptFacts::from_columns(r, 1)?,
            r.get::<_, bool>(4)?,
            r.get::<_, bool>(5)?,
        ))
    })?;
    for row in rows {
        let (dispatch, facts, released, start_failed) = row?;
        if !(released || start_failed || !facts.may_be_live() || facts.reported()) {
            return Ok(Some(dispatch));
        }
    }
    Ok(None)
}

/// Every repo and workspace checkout, which gc never touches even if a task records it.
fn off_limits(conn: &Connection) -> Result<HashSet<PathBuf>> {
    let mut stmt = conn.prepare("SELECT path FROM repo UNION SELECT path FROM workspace")?;
    let paths = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(paths
        .into_iter()
        .map(|p| std::fs::canonicalize(&p).unwrap_or_else(|_| PathBuf::from(p)))
        .collect())
}

/// The worktrees git lists for `repo`, canonical; `Err` says why they could not be listed.
fn worktrees_of(repo: &str) -> Result<Vec<PathBuf>, String> {
    let out = git::run(Path::new(repo), &["worktree", "list", "--porcelain"])
        .map_err(|e| format!("{e:#}"))?;
    Ok(out
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect())
}

/// Whether `wt` is a worktree sr manages: a real directory that is not a repo or workspace
/// checkout, is one of the task's repo's registered worktrees, and is the top of its own tree.
fn managed(
    wt: &str,
    listed: &Result<Vec<PathBuf>, String>,
    off_limits: &HashSet<PathBuf>,
) -> Result<(), String> {
    let path = Path::new(wt);
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("not a real directory".to_owned());
    }
    let canon = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    if off_limits.contains(&canon) {
        return Err("it is a repo or workspace checkout".to_owned());
    }
    let listed = listed
        .as_ref()
        .map_err(|e| format!("git could not list the repo's worktrees: {e}"))?;
    if !listed.contains(&canon) {
        return Err("the repo does not list it as a worktree".to_owned());
    }
    reclaim::worktree_dev(path)
        .map(drop)
        .map_err(|e| format!("{e:#}"))
}
