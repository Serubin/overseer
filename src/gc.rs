//! `sr gc` (D-21): delete build output from task worktrees without closing any task.

use std::path::Path;

use anyhow::{Result, bail};

use crate::app::{self, Ctx};
use crate::reclaim::{self, Ground, Inodes, Reclaim};
use crate::status::Status;
use crate::{store, view};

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
    /// Only the parked statuses automatic reclaim acts on; replaces `statuses`.
    pub parked: bool,
}

pub fn run(ctx: &mut Ctx, args: Args) -> Result<()> {
    if args.parked && !args.statuses.is_empty() {
        bail!("--parked and --status choose the statuses in different ways; give one");
    }
    // gc is the explicit run: automatic reclaim stays out of it, so a dry run deletes nothing.
    ctx.auto_reclaim = false;
    let statuses = if args.parked {
        reclaim::PARKED.to_vec()
    } else {
        parse_statuses(args.statuses)?
    };
    let ws = if args.all {
        None
    } else {
        Some(app::list_scope(&ctx.conn, args.workspace)?)
    };
    let many = args.all || ws.as_ref().is_some_and(|s| s.ids().len() > 1);
    // Ingest only: unlike `sync`, this never runs done detection, so gc closes nothing.
    if !ctx.try_ingest() {
        bail!(
            "could not read Orca's worker list, so a running worker cannot be ruled out; nothing \
             was deleted (if orca is not on PATH, set SR_ORCA or `sr config set orca.bin <path>`)"
        );
    }
    let mut ground = Ground::new(&ctx.conn)?;
    let mut seen = Inodes::new();
    let (mut bytes, mut cleared, mut failed) = (0, 0, 0);
    for row in view::tasks(&ctx.conn, ws.as_ref())? {
        let id = store::parse_task_id(&row.id)?;
        // A worktree or target dir that is gone has nothing to reclaim, so it gets no line.
        let on_disk = |p: &str| std::fs::symlink_metadata(p).is_ok();
        let wt = row.worktree.as_deref().filter(|w| on_disk(w));
        let target = reclaim::recorded(&ctx.conn, id)?.filter(|r| on_disk(&r.dir));
        if !statuses.contains(&row.status) || (wt.is_none() && target.is_none()) {
            continue;
        }
        let head = if many {
            format!("{:<5} {:<8} {}", row.id, row.status, row.workspace)
        } else {
            format!("{:<5} {:<8}", row.id, row.status)
        };
        if let Some(dispatch) = reclaim::live_worker(&ctx.conn, id)? {
            outln!("{head}  skipped: worker {dispatch} may still be running");
            continue;
        }
        let place = wt
            .map_or_else(|| target.as_ref().map_or("", |t| &t.dir), |w| w)
            .to_owned();
        let mut tree = None;
        let mut details = Vec::new();
        if let Some(wt) = wt {
            match ground.managed(&row.repo, wt) {
                Err(why) => {
                    details.push(format!("skipped: not a worktree sr manages ({why})"));
                }
                Ok(()) => {
                    tree = Some(reclaim::build_output(
                        Path::new(wt),
                        args.dry_run,
                        &mut seen,
                    ))
                }
            }
        }
        let tgt = match reclaim::target_output(&ctx.conn, id, args.dry_run, &mut seen, &ground) {
            Ok(t) => t,
            Err(e) => {
                errln!(
                    "sr: warning: could not reclaim the target dir of {}: {e:#}",
                    row.id
                );
                None
            }
        };
        let r = tree.unwrap_or_default();
        let freed = reclaim::size(r.bytes);
        let what = reclaim::list_some(&r.deleted);
        let (detail, mut event) = describe(&r, args.dry_run, &freed, &what);
        if wt.is_some() && details.is_empty() && (tgt.is_none() || detail != "no build output") {
            details.push(detail);
        }
        let mut task_bytes = r.bytes;
        let mut deleted = !r.deleted.is_empty();
        let mut broke = r.error.is_some();
        if let Some(t) = &tgt {
            details.push(t.describe(args.dry_run));
            task_bytes += if t.deleted { t.bytes } else { 0 };
            deleted |= t.deleted;
            broke |= t.error.is_some();
            event = target_event(&r, t, task_bytes);
        }
        outln!("{head}  {place}  {}", details.join("; "));
        bytes += task_bytes;
        cleared += usize::from(deleted);
        failed += usize::from(broke);
        if !args.dry_run
            && (deleted || broke)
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

/// The `gc_build` body when the task also had a target directory.
fn target_event(r: &Reclaim, t: &reclaim::Target, total: u64) -> String {
    if r.error.is_some() || t.error.is_some() {
        let mut parts = Vec::new();
        if let Some(e) = &r.error {
            parts.push(e.clone());
        }
        if t.error.is_some() {
            parts.push(t.describe(false));
        }
        return format!("failed: {}", parts.join("; "));
    }
    let mut list = Vec::new();
    if !r.deleted.is_empty() {
        list.push(reclaim::list_some(&r.deleted));
    }
    if t.deleted {
        list.push(format!("target dir {}", t.path));
    }
    format!(
        "taken: deleted {} ({} freed)",
        list.join(", "),
        reclaim::size(total)
    )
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
