//! The user's word that finished work may merge by itself (D-74), kept per task. Without it a
//! finished task is pushed as a draft PR, and the user is asked once to mark it ready and merge.

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::app::{self, Ctx};
use crate::design::escape;
use crate::{flow, stack, store};

const QUOTE_MAX: usize = 1000;
const ON: &str = "auto_merge_on";
const OFF: &str = "auto_merge_off";

/// `sr task auto-merge T-n --quote "<words>" | --off`.
pub fn set(ctx: &mut Ctx, task: &str, quote: Option<&str>) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!("refusing `task auto-merge`: {why}. Only the user allows a merge without asking");
    }
    let id = store::parse_task_id(task)?;
    app::require_task(&ctx.conn, id)?;
    crate::feature::guard_owner(ctx, id, "task auto-merge")?;
    let t = flow::load_task(&ctx.conn, id)?;
    // An approved design is done while its tasks run, and its first revision names its stack.
    let id = if t.kind == "doc" {
        let first = crate::design::chain(&ctx.conn, id)?.first().copied();
        first.unwrap_or(id)
    } else {
        flow::require_open(&ctx.conn, &t)?;
        id
    };
    if quote.is_some()
        && let Some(m) = stack::open_membership(&ctx.conn, id)?
    {
        let (on, what) = match m.stack.design_task_id {
            Some(design) => (design, "its design"),
            None => (m.stack.carrier, "its stack task"),
        };
        bail!("T-{id} has no PR of its own: allow the merge on {what}, T-{on}");
    }
    let (kind, body) = match quote.map(str::trim) {
        Some(q) if q.is_empty() || q.chars().count() > QUOTE_MAX => {
            bail!("--quote takes the user's own words, 1 to {QUOTE_MAX} characters")
        }
        Some(q) => (ON, q),
        None => (OFF, "asks the user before merging"),
    };
    store::add_event(&ctx.conn, id, None, kind, "coordinator", Some(body), None)?;
    match kind {
        ON => outln!("T-{id} merges by itself once every check has passed"),
        _ => outln!("T-{id} asks the user before merging"),
    }
    Ok(())
}

fn own(conn: &Connection, task: i64) -> Result<Option<(bool, String)>> {
    Ok(conn
        .query_row(
            "SELECT kind = ?2, coalesce(body, '') FROM task_event
             WHERE task_id = ?1 AND kind IN (?2, ?3) ORDER BY id DESC LIMIT 1",
            params![task, ON, OFF],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// The user's words that let `task` merge by itself: its own, else its design stack's design's.
pub fn allowed(conn: &Connection, task: i64) -> Result<Option<String>> {
    let set = match own(conn, task)? {
        Some(s) => Some(s),
        None => match stack::of_carrier(conn, task)?.and_then(|s| s.design_task_id) {
            Some(design) => own(conn, design)?,
            None => None,
        },
    };
    Ok(set.and_then(|(on, words)| on.then_some(words)))
}

/// What the Director does with finished work that is one PR.
pub fn publish_text(conn: &Connection, task: i64) -> Result<String> {
    Ok(match allowed(conn, task)? {
        Some(words) => format!(
            "push the branch, open the PR and merge it once its checks pass, without asking: the \
             user allowed it (\"{}\")",
            escape(&words)
        ),
        None => "push the branch and open a draft PR without asking, then ask the user once \
                 whether to mark it ready and merge it"
            .to_owned(),
    })
}

/// How a pushed hand-made stack gets merged.
pub fn hand_stack_text(conn: &Connection, carrier: i64) -> Result<String> {
    Ok(match allowed(conn, carrier)? {
        Some(words) => format!(
            "merge it there as a stack once its checks pass, without asking: the user allowed it \
             (\"{}\")",
            escape(&words)
        ),
        None => "merge it there as a stack once the user says yes".to_owned(),
    })
}

/// What is left to do with a design stack: mark it ready, or, once that is done, merge it.
pub fn stack_text(conn: &Connection, carrier: i64, name: &str) -> Result<String> {
    let ready = match crate::stack::of_carrier(conn, carrier)? {
        Some(st) => {
            if let Some(flag) = crate::ready::flag_reason(conn, &st)? {
                return Ok(format!("do not merge it yet: {flag}"));
            }
            crate::ready::marked_ready(conn, &st)?
        }
        None => false,
    };
    if ready {
        return Ok(match allowed(conn, carrier)? {
            Some(words) => format!(
                "merge the stack once its checks pass, without asking: the user allowed it (\"{}\")",
                escape(&words)
            ),
            None => "merge the stack once its checks pass if the user's answer covered the merge \
                     (\"Mark ready and merge\"); else ask whether to merge it"
                .to_owned(),
        });
    }
    Ok(match allowed(conn, carrier)? {
        Some(words) => format!(
            "once the whole-design check has passed, run `sr stack ready {name}`, then the same \
             with `--sha <sha shown>`, and merge the stack once its checks pass, without asking: \
             the user allowed it (\"{}\")",
            escape(&words)
        ),
        None => format!(
            "once the whole-design check has passed, file `sr needs file T-{carrier} --kind \
             stack-ready --user-here yes|no`: one question covers marking it ready (`sr stack ready {name} --sha \
             <sha shown>`) and merging it as a stack"
        ),
    })
}
