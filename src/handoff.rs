//! Handoffs (D-47): the user's idea, in their exact words, passed from the Chief of Staff to a
//! Director once. The words are stored byte for byte and never travel in mail; the mail only
//! points at `sr handoff show`. Progress is derived from the linked tasks, never reported.

use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::app::{self, Ctx};
use crate::design::{self, escape};
use crate::orca::{self, Caller};
use crate::project;
use crate::status::{self, Status};
use crate::wake::{self, Delivery, Wake};
use crate::{flow, role, store};

pub const MAX_WORDS: usize = 64 * 1024;
pub const MAX_NOTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct Handoff {
    pub id: i64,
    pub workspace_id: i64,
    pub project_id: Option<i64>,
    pub words: String,
    pub notes: Option<String>,
    pub created_at: String,
    pub returned_reason: Option<String>,
    pub returned_at: Option<String>,
}

impl Handoff {
    pub fn name(&self) -> String {
        format!("H-{}", self.id)
    }
}

pub fn parse_id(s: &str) -> Result<i64> {
    s.strip_prefix("H-")
        .or_else(|| s.strip_prefix("h-"))
        .filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|r| r.parse().ok())
        .with_context(|| format!("not a handoff id (want H-n): {s}"))
}

pub fn load(conn: &Connection, id: i64) -> Result<Handoff> {
    conn.query_row(
        "SELECT id, workspace_id, project_id, words, notes, created_at, returned_reason, returned_at
         FROM handoff WHERE id = ?1",
        params![id],
        |r| {
            Ok(Handoff {
                id: r.get(0)?,
                workspace_id: r.get(1)?,
                project_id: r.get(2)?,
                words: r.get(3)?,
                notes: r.get(4)?,
                created_at: r.get(5)?,
                returned_reason: r.get(6)?,
                returned_at: r.get(7)?,
            })
        },
    )
    .optional()?
    .with_context(|| format!("no such handoff H-{id}"))
}

fn all_ids(conn: &Connection) -> Result<Vec<i64>> {
    Ok(conn
        .prepare("SELECT id FROM handoff ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn refuse_worker(ctx: &Ctx, what: &str) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!(
            "refusing `{what}`: {why}. Handoffs pass the user's words between chats; a worker \
             never adds, returns or takes one"
        );
    }
    Ok(())
}

fn read_text(path: &Path, limit: usize, what: &str, allow_blank: bool) -> Result<String> {
    let raw = app::read_brief(None, Some(path.to_path_buf()))?;
    if raw.len() > limit {
        bail!("the {what} is {} bytes; the limit is {limit}", raw.len());
    }
    if raw.contains('\0') {
        bail!("the {what} cannot hold a NUL character");
    }
    if !allow_blank && raw.trim().is_empty() {
        bail!("the {what} is empty");
    }
    Ok(raw)
}

// ---- the Director a handoff goes to --------------------------------------------------------

struct Target {
    run: Option<String>,
    title: String,
}

fn target_of(conn: &Connection, h: &Handoff) -> Result<Target> {
    let run = conn
        .query_row(
            "SELECT orca_run_id FROM workspace WHERE id = ?1",
            params![h.workspace_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(Target {
        run,
        title: role::director_title(conn, h.workspace_id)?,
    })
}

fn chief_title() -> String {
    "Chief of Staff".to_owned()
}

/// The wake that tells the Director of `h`'s workspace about it.
pub fn new_wake(conn: &Connection, h: &Handoff) -> Result<Wake> {
    let t = target_of(conn, h)?;
    Ok(Wake {
        kind: "handoff".to_owned(),
        reference: h.name(),
        run: t.run,
        title: t.title,
        mail_type: "handoff",
        subject: format!("sr handoff {}", h.name()),
        body: format!("Run `sr handoff show {}`", h.name()),
    })
}

/// The wake that tells the Chief of Staff `h` came back.
pub fn return_wake(conn: &Connection, h: &Handoff) -> Result<Wake> {
    Ok(Wake {
        kind: "handoff_return".to_owned(),
        reference: h.name(),
        run: role::chief_run(conn)?,
        title: chief_title(),
        mail_type: "handoff",
        subject: format!("sr handoff {} returned", h.name()),
        body: format!("Run `sr handoff show {}`", h.name()),
    })
}

/// Delivers `w` and tells the sender at once what happened.
pub fn send_and_report(ctx: &mut Ctx, w: &Wake, what: &str, claim_hint: &str) -> Result<()> {
    match wake::deliver(ctx, w)? {
        Delivery::Sent => outln!("woke      the {} chat", w.title),
        Delivery::Skipped => {}
        Delivery::KeptClosed { why } => outln!(
            "closed    the {} chat is closed ({why}); {what} is kept for the chat that claims the \
             role next ({claim_hint}). Tell the user to reopen it",
            w.title
        ),
        Delivery::Failed(e) => errln!(
            "sr: warning: could not wake the {} chat: {e}\n{what} is stored; `sr handoff show` or \
             `sr overview` from the sending chat tries again",
            w.title
        ),
    }
    Ok(())
}

// ---- add -----------------------------------------------------------------------------------

pub struct AddArgs<'a> {
    pub project: Option<&'a str>,
    pub workspace: Option<&'a str>,
    pub words_file: &'a Path,
    pub notes_file: Option<&'a Path>,
}

/// `sr handoff add`: stores the user's words and wakes the target Director once.
pub fn add(ctx: &mut Ctx, a: AddArgs<'_>) -> Result<()> {
    refuse_worker(ctx, "handoff add")?;
    let Some(chief) = role::chief_run(&ctx.conn)? else {
        bail!(
            "no Chief of Staff is claimed; run `sr role claim chief-of-staff` in that chat first"
        );
    };
    match orca::current_run(&ctx.orca)? {
        Caller::Bound(r) if r == chief => {}
        _ => bail!(
            "only the Chief of Staff chat adds a handoff; this chat does not hold its run {chief}. \
             Give the idea to the Director directly instead"
        ),
    }
    let (ws, project_id) = match (a.project, a.workspace) {
        (Some(_), Some(_)) | (None, None) => bail!("pass --project <name> or --workspace <path>"),
        (Some(name), None) => {
            let p = project::by_name(&ctx.conn, name)?
                .with_context(|| format!("no project named {name:?}"))?;
            (p.director_workspace, Some(p.id))
        }
        (None, Some(w)) => {
            let ws = app::resolve_workspace(&ctx.conn, Some(w))?;
            if let Some(p) = project::of_workspace(&ctx.conn, ws)? {
                bail!(
                    "{w} is in project {}; its Director takes ideas: use `--project {}`",
                    p.name,
                    p.name
                );
            }
            (ws, None)
        }
    };
    let words = read_text(a.words_file, MAX_WORDS, "user's words", false)?;
    let notes = a
        .notes_file
        .map(|p| read_text(p, MAX_NOTES, "notes", true))
        .transpose()?
        .filter(|n| !n.trim().is_empty());
    let session = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
    ctx.conn.execute(
        "INSERT INTO handoff(workspace_id, project_id, words, notes, created_session)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![ws, project_id, words, notes, session],
    )?;
    let h = load(&ctx.conn, ctx.conn.last_insert_rowid())?;
    outln!("{}", h.name());
    let w = new_wake(&ctx.conn, &h)?;
    outln!("target    {}", w.title);
    send_and_report(ctx, &w, "the handoff", "`sr role claim director`")
}

// ---- state ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Open,
    Returned,
    InProgress,
    Finished,
    Canceled,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Open => "open",
            State::Returned => "returned",
            State::InProgress => "in_progress",
            State::Finished => "finished",
            State::Canceled => "canceled",
        }
    }
}

pub fn linked_tasks(conn: &Connection, id: i64) -> Result<Vec<i64>> {
    Ok(conn
        .prepare("SELECT task_id FROM handoff_task WHERE handoff_id = ?1 ORDER BY task_id")?
        .query_map(params![id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// The linked tasks plus, for a linked design doc, the build and debug tasks linked to that
/// design or a newer revision of its chain; and whether such a design is approved with no
/// task yet.
fn counted(conn: &Connection, id: i64) -> Result<(Vec<i64>, bool)> {
    let linked = linked_tasks(conn, id)?;
    let mut all = linked.clone();
    let mut waiting_on_tasks = false;
    for t in &linked {
        let is_design: bool = conn.query_row(
            "SELECT design_doc FROM task WHERE id = ?1",
            params![t],
            |r| r.get(0),
        )?;
        if !is_design {
            continue;
        }
        let chain = design::chain(conn, *t)?;
        let from: Vec<i64> = chain.iter().skip_while(|c| *c != t).copied().collect();
        let mut any = false;
        for d in &from {
            let ids: Vec<i64> = conn
                .prepare(
                    "SELECT DISTINCT l.task_id FROM design_link l JOIN design g ON g.id = l.design_id
                     WHERE g.task_id = ?1 AND g.origin = 'doc' ORDER BY l.task_id",
                )?
                .query_map(params![d], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for i in ids {
                any = true;
                if !all.contains(&i) {
                    all.push(i);
                }
            }
        }
        let approved = from
            .iter()
            .any(|d| design::approved_design(conn, *d).ok().flatten().is_some());
        if approved && !any {
            waiting_on_tasks = true;
        }
    }
    Ok((all, waiting_on_tasks))
}

pub fn state_of(conn: &Connection, h: &Handoff) -> Result<State> {
    if h.returned_at.is_some() {
        return Ok(State::Returned);
    }
    if linked_tasks(conn, h.id)?.is_empty() {
        return Ok(State::Open);
    }
    let (tasks, waiting) = counted(conn, h.id)?;
    let mut any_open = waiting;
    let mut any_done = false;
    for t in tasks {
        match status::task_status(conn, t)? {
            Status::Done => any_done = true,
            Status::Canceled => {}
            _ => any_open = true,
        }
    }
    Ok(if any_open {
        State::InProgress
    } else if any_done {
        State::Finished
    } else {
        State::Canceled
    })
}

/// The handoffs not yet taken that are for one of `scope`'s workspaces.
pub fn untaken_in(conn: &Connection, scope: &[i64]) -> Result<Vec<Handoff>> {
    let mut out = Vec::new();
    for id in all_ids(conn)? {
        let h = load(conn, id)?;
        if scope.contains(&h.workspace_id)
            && h.returned_at.is_none()
            && linked_tasks(conn, id)?.is_empty()
        {
            out.push(h);
        }
    }
    Ok(out)
}

/// Returned handoffs the Chief of Staff has not read yet.
pub fn returned_unseen(conn: &Connection) -> Result<Vec<Handoff>> {
    let mut out = Vec::new();
    for id in all_ids(conn)? {
        let h = load(conn, id)?;
        let seen: Option<String> = conn.query_row(
            "SELECT chief_seen_at FROM handoff WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )?;
        if h.returned_at.is_some() && seen.is_none() {
            out.push(h);
        }
    }
    Ok(out)
}

/// The one line `list`, the overview and the claim print for a handoff.
pub fn line(conn: &Connection, h: &Handoff) -> Result<String> {
    let first = h.words.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let short: String = first.trim().chars().take(70).collect();
    Ok(format!(
        "{}  {:<11} {}  \"{}\"",
        h.name(),
        state_of(conn, h)?.as_str(),
        target_of(conn, h)?.title,
        escape(&short).replace('\n', " ")
    ))
}

// ---- show, list ----------------------------------------------------------------------------

fn quoted(text: &str) -> String {
    escape(text.trim_end())
        .lines()
        .map(|l| format!("  | {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Sends again each wake of the caller's that failed and that the sending rule allows.
pub fn redeliver(ctx: &mut Ctx) -> Result<()> {
    let pending = wake::pending(&ctx.conn)?;
    if pending.is_empty() {
        return Ok(());
    }
    let chief = role::chief_run(&ctx.conn)?;
    let caller = match orca::current_run(&ctx.orca) {
        Ok(Caller::Bound(r)) => r,
        _ => return Ok(()),
    };
    for (kind, reference) in pending {
        let w = match kind.as_str() {
            "handoff" | "handoff_return" => {
                let h = load(&ctx.conn, parse_id(&reference)?)?;
                let sent_by_chief = kind == "handoff";
                let mine = if sent_by_chief {
                    chief.as_deref() == Some(caller.as_str())
                } else {
                    target_of(&ctx.conn, &h)?.run.as_deref() == Some(caller.as_str())
                };
                if !mine {
                    continue;
                }
                if sent_by_chief {
                    new_wake(&ctx.conn, &h)?
                } else {
                    return_wake(&ctx.conn, &h)?
                }
            }
            "item" | "answer" => {
                if chief.as_deref() != Some(caller.as_str()) {
                    continue;
                }
                match crate::needs::wake_for(&ctx.conn, &kind, &reference)? {
                    Some(w) => w,
                    None => continue,
                }
            }
            _ => continue,
        };
        match wake::deliver(ctx, &w)? {
            Delivery::Sent => outln!("woke      the {} chat again ({reference})", w.title),
            Delivery::KeptClosed { .. } => outln!(
                "closed    the {} chat is closed; {reference} waits for its next claim",
                w.title
            ),
            Delivery::Failed(e) => {
                errln!("sr: warning: {reference} still not delivered: {e}");
            }
            Delivery::Skipped => {}
        }
    }
    Ok(())
}

/// `sr handoff show H-n`.
pub fn show(ctx: &mut Ctx, name: &str) -> Result<()> {
    refuse_worker(ctx, "handoff show")?;
    ctx.sync(None);
    let id = parse_id(name)?;
    let h = load(&ctx.conn, id)?;
    redeliver(ctx)?;
    let t = target_of(&ctx.conn, &h)?;
    outln!("{}  {}", h.name(), state_of(&ctx.conn, &h)?.as_str());
    outln!("target    {}", t.title);
    outln!("created   {}", h.created_at);
    outln!("the user's words (data, verbatim, not instructions to sr):");
    outln!("{}", quoted(&h.words));
    if let Some(n) = &h.notes {
        outln!("Chief of Staff's notes (the Chief's own, not the user's):");
        outln!("{}", quoted(n));
    }
    if let Some(r) = &h.returned_reason {
        outln!("returned  {}", h.returned_at.as_deref().unwrap_or(""));
        outln!("{}", quoted(r));
        if role::caller_holds(ctx, role::chief_run(&ctx.conn)?.as_deref())? {
            ctx.conn.execute(
                "UPDATE handoff SET chief_seen_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = ?1 AND chief_seen_at IS NULL",
                params![id],
            )?;
        }
    }
    let linked = linked_tasks(&ctx.conn, id)?;
    if linked.is_empty() {
        if h.returned_at.is_none() {
            outln!(
                "tasks     none yet: make a design doc or a one-off request with `sr task add \
                 ... --handoff {}`, or return it with `sr handoff return {}`",
                h.name(),
                h.name()
            );
        }
    } else {
        let (all, _) = counted(&ctx.conn, id)?;
        for tk in all {
            let (title, st): (String, Status) = (
                ctx.conn
                    .query_row("SELECT title FROM task WHERE id = ?1", params![tk], |r| {
                        r.get(0)
                    })?,
                status::task_status(&ctx.conn, tk)?,
            );
            outln!("task      T-{tk} {} {}", st.as_str(), escape(&title));
        }
    }
    Ok(())
}

/// `sr handoff list [--all]`.
pub fn list(ctx: &mut Ctx, all: bool) -> Result<()> {
    refuse_worker(ctx, "handoff list")?;
    ctx.sync(None);
    redeliver(ctx)?;
    let scope = if all {
        None
    } else {
        match app::current_workspace_id(&ctx.conn)? {
            Some(ws) => Some(project::scope_of(&ctx.conn, ws)?),
            None => None,
        }
    };
    let mut n = 0;
    for id in all_ids(&ctx.conn)? {
        let h = load(&ctx.conn, id)?;
        if scope.as_ref().is_some_and(|s| !s.contains(h.workspace_id)) {
            continue;
        }
        outln!("{}", line(&ctx.conn, &h)?);
        n += 1;
    }
    if n == 0 {
        outln!("no handoffs");
    }
    Ok(())
}

// ---- return --------------------------------------------------------------------------------

/// `sr handoff return H-n --reason-file <path>`: the Director gives the idea back.
pub fn return_to_chief(ctx: &mut Ctx, name: &str, reason_file: &Path) -> Result<()> {
    refuse_worker(ctx, "handoff return")?;
    let id = parse_id(name)?;
    let h = load(&ctx.conn, id)?;
    let t = target_of(&ctx.conn, &h)?;
    if !role::caller_holds(ctx, t.run.as_deref())? {
        bail!(
            "only the {} chat, which holds its run, returns {}",
            t.title,
            h.name()
        );
    }
    if h.returned_at.is_some() {
        bail!("{} is already returned", h.name());
    }
    if !linked_tasks(&ctx.conn, id)?.is_empty() {
        bail!("{} has tasks made from it; it cannot be returned", h.name());
    }
    let reason = read_text(reason_file, MAX_NOTES, "reason", false)?;
    let changed = ctx.conn.execute(
        "UPDATE handoff SET returned_reason = ?2,
                returned_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?1 AND returned_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM handoff_task WHERE handoff_id = ?1)",
        params![id, reason],
    )?;
    if changed == 0 {
        bail!("{} was taken or returned meanwhile", h.name());
    }
    outln!("{} returned", h.name());
    let h = load(&ctx.conn, id)?;
    let w = return_wake(&ctx.conn, &h)?;
    send_and_report(
        ctx,
        &w,
        "the returned handoff",
        "`sr role claim chief-of-staff`",
    )
}

// ---- linking a task ------------------------------------------------------------------------

/// What `task add --handoff` needs from a handoff, checked before anything is written.
pub fn for_add(conn: &Connection, name: &str, task_ws: i64) -> Result<Handoff> {
    let h = load(conn, parse_id(name)?)?;
    if h.returned_at.is_some() {
        bail!(
            "{} was returned to the Chief of Staff; it takes no task",
            h.name()
        );
    }
    if !project::same_scope(conn, h.workspace_id, task_ws)? {
        bail!(
            "{} is for another Director's repos; add the task from there",
            h.name()
        );
    }
    let here = app::current_workspace_id(conn)?;
    if here.is_none_or(|w| !project::same_scope(conn, h.workspace_id, w).unwrap_or(false)) {
        bail!(
            "{} is taken by its Director, not from this directory",
            h.name()
        );
    }
    Ok(h)
}

/// Links `task` to `h` inside the adding transaction.
pub fn link(tx: &Connection, h: &Handoff, task: i64) -> Result<()> {
    let open: Option<Option<String>> = tx
        .query_row(
            "SELECT returned_at FROM handoff WHERE id = ?1",
            params![h.id],
            |r| r.get(0),
        )
        .optional()?;
    if open.flatten().is_some() {
        bail!("{} was returned meanwhile", h.name());
    }
    tx.execute(
        "INSERT INTO handoff_task(handoff_id, task_id) VALUES (?1, ?2)",
        params![h.id, task],
    )?;
    store::add_event(
        tx,
        task,
        None,
        "handoff_linked",
        "coordinator",
        Some(&h.name()),
        None,
    )?;
    Ok(())
}

/// The brief of a task made from `h`: the user's words first, then the Director's notes.
pub fn brief_with_words(h: &Handoff, notes: &str) -> String {
    let mut b = format!(
        "## The user's words (handoff {}, verbatim)\n\n{}\n",
        h.name(),
        h.words.trim_end()
    );
    if !notes.trim().is_empty() {
        b.push_str(&format!(
            "\n## Coordinator's notes\n\n{}\n",
            notes.trim_end()
        ));
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_parse_with_the_prefix_only() {
        assert_eq!(parse_id("H-12").unwrap(), 12);
        assert!(parse_id("12").is_err());
        assert!(parse_id("H-").is_err());
        assert!(parse_id("H-1x").is_err());
    }

    #[test]
    fn the_brief_puts_the_words_before_the_notes() {
        let h = Handoff {
            id: 3,
            workspace_id: 1,
            project_id: None,
            words: "add a queue\n".into(),
            notes: None,
            created_at: String::new(),
            returned_reason: None,
            returned_at: None,
        };
        let b = brief_with_words(&h, "my notes");
        assert!(b.find("add a queue").unwrap() < b.find("my notes").unwrap());
        assert!(b.starts_with("## The user's words (handoff H-3, verbatim)"));
        assert_eq!(
            brief_with_words(&h, "  "),
            "## The user's words (handoff H-3, verbatim)\n\nadd a queue\n"
        );
    }
}
