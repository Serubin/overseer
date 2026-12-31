//! Feature chats (D-48): a chat that runs one design's tasks. It holds an Orca run of its own and
//! the design's tasks are bound to it (D-20), so their workers, questions and wakes reach it and
//! the Director is refused on them until `sr feature take-back`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::app::{self, Ctx};
use crate::orca::{self, Caller};
use crate::project;
use crate::status::{self, Status};
use crate::{bind, check, design, flow, git, interrupt, needs, stack, store, trust, view};

/// A stored feature chat.
#[derive(Debug, Clone)]
pub struct Feature {
    pub id: i64,
    /// The oldest design doc task of the design's chain.
    pub design: i64,
    pub ws: i64,
    pub label: String,
    pub run: Option<String>,
    pub worktree: Option<String>,
    pub start_sha: Option<String>,
    pub closed_how: Option<String>,
}

const COLS: &str = "id, design_task_id, workspace_id, label, orca_run_id, worktree, start_sha, \
                    closed_how";

fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Feature> {
    Ok(Feature {
        id: r.get(0)?,
        design: r.get(1)?,
        ws: r.get(2)?,
        label: r.get(3)?,
        run: r.get(4)?,
        worktree: r.get(5)?,
        start_sha: r.get(6)?,
        closed_how: r.get(7)?,
    })
}

pub fn by_id(conn: &Connection, id: i64) -> Result<Feature> {
    Ok(conn.query_row(
        &format!("SELECT {COLS} FROM feature_chat WHERE id = ?1"),
        params![id],
        from_row,
    )?)
}

/// Every feature chat that has not ended, oldest first.
pub fn open_features(conn: &Connection) -> Result<Vec<Feature>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {COLS} FROM feature_chat WHERE closed_at IS NULL ORDER BY id"
        ))?
        .query_map([], from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Every feature chat that ended and still has a worktree on disk, per its record.
fn ended_with_worktree(conn: &Connection) -> Result<Vec<Feature>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {COLS} FROM feature_chat
             WHERE closed_at IS NOT NULL AND worktree IS NOT NULL ORDER BY id"
        ))?
        .query_map([], from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn open_of_design(conn: &Connection, root: i64) -> Result<Option<Feature>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLS} FROM feature_chat WHERE design_task_id = ?1 AND closed_at IS NULL"
            ),
            params![root],
            from_row,
        )
        .optional()?)
}

/// The open feature chat that holds `run`.
pub fn open_with_run(conn: &Connection, run: &str) -> Result<Option<Feature>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLS} FROM feature_chat WHERE orca_run_id = ?1 AND closed_at IS NULL"
            ),
            params![run],
            from_row,
        )
        .optional()?)
}

/// The open feature chat that has a worktree at `path`.
pub fn open_at_worktree(conn: &Connection, path: &str) -> Result<Option<Feature>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLS} FROM feature_chat WHERE worktree = ?1 AND closed_at IS NULL"),
            params![path],
            from_row,
        )
        .optional()?)
}

fn repo_name(conn: &Connection, ws: i64) -> Result<String> {
    let repo: String = conn.query_row(
        "SELECT r.path FROM workspace w JOIN repo r ON r.id = w.repo_id WHERE w.id = ?1",
        params![ws],
        |r| r.get(0),
    )?;
    Ok(Path::new(&repo)
        .file_name()
        .map_or_else(|| repo.clone(), |n| n.to_string_lossy().into_owned()))
}

/// The chat title: `<Project> Lead: <label>`, or the repo's name for a repo in no project.
pub fn title(conn: &Connection, f: &Feature) -> Result<String> {
    let owner = match project::of_workspace(conn, f.ws)? {
        Some(p) => p.name,
        None => repo_name(conn, f.ws)?,
    };
    Ok(format!("{owner} Lead: {}", f.label))
}

// ---- which design a task belongs to ------------------------------------------------------

fn root_of(conn: &Connection, doc_task: i64) -> Result<Option<i64>> {
    Ok(design::chain(conn, doc_task)?.first().copied())
}

/// The oldest design doc task of the design `task` belongs to: it is a task linked to a design
/// doc, the stack task or check task of one, or a doc task of its chain.
pub fn design_root(conn: &Connection, task: i64) -> Result<Option<i64>> {
    if let Some((_, d)) = design::link_of(conn, task)?
        && d.origin == "doc"
    {
        return root_of(conn, d.task_id);
    }
    if let Some(st) = stack::of_carrier(conn, task)?
        && let Some(root) = st.design_task_id
    {
        return Ok(Some(root));
    }
    let head: Option<i64> = conn
        .query_row(
            "SELECT json_extract(body, '$.head') FROM task_event
             WHERE task_id = ?1 AND kind = 'design_check_target' ORDER BY id DESC LIMIT 1",
            params![task],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(h) = head {
        return root_of(conn, h);
    }
    let is_doc: bool = conn
        .query_row(
            "SELECT design_doc FROM task WHERE id = ?1",
            params![task],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false);
    if is_doc {
        return root_of(conn, task);
    }
    Ok(None)
}

/// Every task of the design rooted at `root`: its doc tasks, the tasks linked to them, its
/// stack tasks and its check tasks.
pub fn design_tasks(conn: &Connection, root: i64) -> Result<Vec<i64>> {
    let chain = serde_json::to_string(&design::chain(conn, root)?)?;
    Ok(conn
        .prepare(
            "SELECT id FROM (
               SELECT value AS id FROM json_each(?1)
               UNION SELECT l.task_id FROM design_link l JOIN design d ON d.id = l.design_id
                     WHERE d.origin = 'doc'
                       AND d.task_id IN (SELECT value FROM json_each(?1))
               UNION SELECT carrier_task_id FROM stack
                     WHERE kind = 'design' AND design_task_id = ?2
               UNION SELECT task_id FROM task_event
                     WHERE kind = 'design_check_target'
                       AND json_extract(body, '$.head') IN (SELECT value FROM json_each(?1))
             ) ORDER BY id",
        )?
        .query_map(params![chain, root], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn is_open(conn: &Connection, task: i64) -> Result<bool> {
    Ok(!matches!(
        status::task_status(conn, task)?,
        Status::Done | Status::Canceled
    ))
}

/// The design's tasks that are not closed.
pub fn open_design_tasks(conn: &Connection, root: i64) -> Result<Vec<i64>> {
    let mut out = Vec::new();
    for t in design_tasks(conn, root)? {
        if is_open(conn, t)? {
            out.push(t);
        }
    }
    Ok(out)
}

/// The open feature chat of the design `task` belongs to, claimed or not.
pub fn owner_of(conn: &Connection, task: i64) -> Result<Option<Feature>> {
    if open_features(conn)?.is_empty() {
        return Ok(None);
    }
    match design_root(conn, task)? {
        Some(root) => open_of_design(conn, root),
        None => Ok(None),
    }
}

/// The open feature chat of `task`'s design that has claimed its run.
pub fn claimed_owner(conn: &Connection, task: i64) -> Result<Option<Feature>> {
    Ok(owner_of(conn, task)?.filter(|f| f.run.is_some()))
}

/// Ends the feature chats whose design closed: no task of it is open and its whole-design
/// check is met.
pub fn refresh(conn: &Connection) -> Result<()> {
    for f in open_features(conn)? {
        if !open_design_tasks(conn, f.design)?.is_empty() {
            continue;
        }
        let head = check::head_of(conn, f.design)?;
        if matches!(check::state(conn, head)?, Some(check::State::Met)) {
            conn.execute(
                "UPDATE feature_chat SET closed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                                         closed_how = 'design_closed'
                 WHERE id = ?1 AND closed_at IS NULL",
                params![f.id],
            )?;
        }
    }
    Ok(())
}

// ---- the owner guard ---------------------------------------------------------------------

/// What a command that reaches `check_workspace` does about the owner guard.
#[derive(Clone, Copy)]
pub enum Owner {
    Guard,
    /// The command changes only what is shown, so the Director passes on a feature chat's task.
    Display,
    /// The command is a worker's, or bulk housekeeping; the text says why.
    Skip(&'static str),
}

fn has_claimed_in(conn: &Connection, scope: &[i64]) -> Result<bool> {
    Ok(open_features(conn)?
        .iter()
        .any(|f| f.run.is_some() && scope.contains(&f.ws)))
}

/// Where the display guard looks for feature chats around `ws`: every workspace of its repo,
/// each with its project's members.
pub(crate) fn repo_scope(conn: &Connection, ws: i64) -> Result<Vec<i64>> {
    let all: Vec<i64> = conn
        .prepare(
            "SELECT id FROM workspace
             WHERE repo_id = (SELECT repo_id FROM workspace WHERE id = ?1)",
        )?
        .query_map(params![ws], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for w in all {
        out.extend(project::scope_of(conn, w)?.ids());
    }
    Ok(out)
}

/// Stops a chat from acting on a feature chat's task, and a feature chat from acting on a task
/// outside its design. Orca's current run is read only when the task's scope or the caller's
/// has a claimed feature chat; then an unreadable Orca refuses the command.
pub(crate) fn guard_owner(ctx: &Ctx, task: i64, action: &str) -> Result<()> {
    guard_with(ctx, task, action, None)
}

/// `guard_owner`, except the chat that holds `reply_run` passes: it holds the run a worker is
/// on, and a worker is answered from its own run.
pub(crate) fn guard_with(
    ctx: &Ctx,
    task: i64,
    action: &str,
    reply_run: Option<&str>,
) -> Result<()> {
    guard(ctx, task, action, reply_run, false)
}

/// `guard_owner` for goals, names and links: a feature chat stays inside its design, and the
/// Director may change any task (an exception to D-48).
pub(crate) fn guard_display(ctx: &Ctx, task: i64, action: &str) -> Result<()> {
    guard(ctx, task, action, None, true)
}

fn guard(ctx: &Ctx, task: i64, action: &str, reply_run: Option<&str>, display: bool) -> Result<()> {
    let conn = &ctx.conn;
    if open_features(conn)?.is_empty() {
        return Ok(());
    }
    refresh(conn)?;
    let task_ws: i64 = conn.query_row(
        "SELECT workspace_id FROM task WHERE id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    let mut scope = Vec::new();
    for ws in std::iter::once(task_ws).chain(app::current_workspace_id(conn)?) {
        if display {
            scope.extend(repo_scope(conn, ws)?);
        } else {
            scope.extend(project::scope_of(conn, ws)?.ids());
        }
    }
    if !has_claimed_in(conn, &scope)? {
        return Ok(());
    }
    let target = claimed_owner(conn, task)?;
    let caller = orca::current_run(&ctx.orca)?;
    if let (Some(r), Caller::Bound(c)) = (reply_run, &caller)
        && r == c
    {
        return Ok(());
    }
    let mine = match &caller {
        Caller::Bound(r) => open_with_run(conn, r)?,
        _ => None,
    };
    if let Some(mine) = mine {
        if target.as_ref().map(|t| t.id) == Some(mine.id) {
            return Ok(());
        }
        bail!(
            "refusing `{action}`: this chat is the feature chat {:?} for design T-{}, and T-{task} \
             is not a task of that design. Run it from the chat that owns T-{task}",
            title(conn, &mine)?,
            mine.design
        );
    }
    if let Some(t) = target.filter(|_| !display) {
        bail!(
            "refusing `{action}`: T-{task} belongs to the feature chat {:?} for design T-{}, which \
             holds {}. Run it from that chat; the Director takes the design back with `sr feature \
             take-back T-{}` once no worker runs on it",
            title(conn, &t)?,
            t.design,
            t.run.as_deref().unwrap_or_default(),
            t.design
        );
    }
    Ok(())
}

/// The feature chat the calling chat is, when its scope has a claimed one and it holds its run.
pub(crate) fn caller_feature(ctx: &Ctx) -> Result<Option<Feature>> {
    caller_feature_in(ctx, &[])
}

/// `caller_feature`, also looking for claimed feature chats among the workspaces in `extra`.
pub(crate) fn caller_feature_in(ctx: &Ctx, extra: &[i64]) -> Result<Option<Feature>> {
    let conn = &ctx.conn;
    refresh(conn)?;
    let mut scope = extra.to_vec();
    if let Some(cur) = app::current_workspace_id(conn)? {
        scope.extend(project::scope_of(conn, cur)?.ids());
    }
    if !has_claimed_in(conn, &scope)? {
        return Ok(None);
    }
    match orca::current_run(&ctx.orca)? {
        Caller::Bound(r) => open_with_run(conn, &r),
        _ => Ok(None),
    }
}

/// The design root a task being added belongs to: the doc design it links to, or the design it
/// revises.
pub(crate) fn root_of_add(conn: &Connection, resolved: &design::Resolved) -> Result<Option<i64>> {
    if let Some((d, _)) = &resolved.link
        && d.origin == "doc"
    {
        return root_of(conn, d.task_id);
    }
    match resolved.revises {
        Some(r) => root_of(conn, r),
        None => Ok(None),
    }
}

/// Binds a task `id` just created for the design rooted at `root` to its claimed feature chat,
/// in the caller's transaction.
pub(crate) fn bind_new(tx: &Connection, id: i64, root: i64) -> Result<()> {
    refresh(tx)?;
    let Some(f) = open_of_design(tx, root)?.filter(|f| f.run.is_some()) else {
        return Ok(());
    };
    let run = f.run.unwrap_or_default();
    tx.execute(
        "UPDATE task SET orca_run_id = ?2 WHERE id = ?1",
        params![id, run],
    )?;
    store::add_event(
        tx,
        id,
        None,
        "run_bound",
        "coordinator",
        Some(&format!("{run} (feature chat {:?})", f.label)),
        None,
    )?;
    Ok(())
}

// ---- the parent of a task's worktree in Orca ---------------------------------------------

/// The worktree a feature-owned task's worktree is grouped under, when its chat has one.
pub(crate) fn parent_for(conn: &Connection, task: i64) -> Result<Option<String>> {
    Ok(claimed_owner(conn, task)?.and_then(|f| f.worktree))
}

/// Puts the worktrees of the design's tasks under `parent` (the feature worktree or the
/// workspace); a failure only warns.
pub(crate) fn reparent(ctx: &Ctx, tasks: &[i64], parent: &str) {
    for t in tasks {
        let wt: Option<String> = ctx
            .conn
            .query_row("SELECT worktree FROM task WHERE id = ?1", params![t], |r| {
                r.get(0)
            })
            .ok()
            .flatten();
        let Some(wt) = wt else { continue };
        let res = ctx.orca.run([
            "worktree",
            "set",
            "--worktree",
            &format!("path:{wt}"),
            "--parent-worktree",
            &format!("path:{parent}"),
            "--json",
        ]);
        if let Err(e) = res {
            errln!("sr: warning: could not group T-{t}'s worktree under {parent}: {e:#}");
        }
    }
}

// ---- open ---------------------------------------------------------------------------------

fn default_label(title: &str) -> Result<String> {
    let kept: String = title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| project::validate_text(&c.to_string(), "label", 40).is_ok())
        .take(40)
        .collect();
    let kept = kept.trim().to_owned();
    if kept.is_empty() {
        bail!("the design's title gives no label; pass --name");
    }
    Ok(kept)
}

pub(crate) fn worktree_path(repo: &str, root: i64) -> PathBuf {
    Path::new(repo)
        .join(".claude/worktrees")
        .join(format!("lead-t{root}"))
}

struct RepoFacts {
    path: String,
    remote: Option<String>,
    base: String,
}

fn repo_facts(conn: &Connection, ws: i64) -> Result<RepoFacts> {
    Ok(conn.query_row(
        "SELECT r.path, r.remote, r.default_base FROM workspace w JOIN repo r ON r.id = w.repo_id
         WHERE w.id = ?1",
        params![ws],
        |r| {
            Ok(RepoFacts {
                path: r.get(0)?,
                remote: r.get(1)?,
                base: r.get(2)?,
            })
        },
    )?)
}

fn trust_worktree(ctx: &Ctx, ws: i64, repo_root: &str, worktree: &str) {
    let configs: Vec<String> = ctx
        .conn
        .prepare("SELECT path FROM workspace_claude_config WHERE workspace_id = ?1 ORDER BY path")
        .and_then(|mut s| {
            s.query_map(params![ws], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap_or_default();
    if configs.is_empty() {
        errln!(
            "sr: warning: no Claude configs recorded at `sr init`; the chat may stop at the trust prompt"
        );
    }
    for c in configs {
        if let Err(e) = trust::trust_worktree(Path::new(&c), repo_root, worktree) {
            errln!("sr: warning: could not trust {worktree} in {c}: {e:#}");
        }
    }
}

/// Names the worktree in Orca and gives it its own sidebar entry; a failure only warns.
fn show_in_sidebar(ctx: &Ctx, worktree: &str, display: &str) {
    let selector = format!("path:{worktree}");
    let budget = orca::wait_budget();
    let found = orca::retry_until(budget, orca::is_selector_not_found, || {
        ctx.orca
            .json(["worktree", "show", "--worktree", &selector, "--json"])
    });
    if let Err(e) = found {
        errln!("sr: warning: Orca did not find {worktree}, so it has no sidebar entry yet: {e:#}");
        return;
    }
    if let Err(e) = ctx.orca.run([
        "worktree",
        "set",
        "--worktree",
        &selector,
        "--display-name",
        display,
        "--json",
    ]) {
        errln!("sr: warning: could not name {worktree} in Orca: {e:#}");
    }
}

/// `sr feature open T-n [--worktree] [--name <label>]`.
pub fn open(ctx: &mut Ctx, task: &str, with_worktree: bool, name: Option<&str>) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!("refusing `feature open`: {why}. A feature chat is opened from the Director's chat");
    }
    ctx.sync(None);
    let given = store::parse_task_id(task)?;
    app::require_task(&ctx.conn, given)?;
    let is_doc: bool = ctx.conn.query_row(
        "SELECT design_doc FROM task WHERE id = ?1",
        params![given],
        |r| r.get(0),
    )?;
    if !is_doc {
        bail!("T-{given} is not a design doc task; name the design's doc task");
    }
    let root = root_of(&ctx.conn, given)?.context("internal: no design root")?;
    let head = check::head_of(&ctx.conn, root)?;
    if design::approved_design(&ctx.conn, head)?.is_none() {
        bail!("design T-{root} has no approved revision; a feature chat needs an approved design");
    }
    let root_ws: i64 = ctx.conn.query_row(
        "SELECT workspace_id FROM task WHERE id = ?1",
        params![root],
        |r| r.get(0),
    )?;
    refresh(&ctx.conn)?;
    if let Some(f) = open_of_design(&ctx.conn, root)? {
        bail!(
            "design T-{root} already has the feature chat {:?}; it ends with its design, or the \
             Director takes it back with `sr feature take-back T-{root}`",
            title(&ctx.conn, &f)?
        );
    }
    let director_run: Option<String> = ctx.conn.query_row(
        "SELECT orca_run_id FROM workspace WHERE id = ?1",
        params![root_ws],
        |r| r.get(0),
    )?;
    if !crate::role::caller_holds(ctx, director_run.as_deref())? {
        bail!(
            "a feature chat is opened from the Director's chat of design T-{root}'s workspace, \
             which holds {}",
            director_run.as_deref().unwrap_or("no run")
        );
    }
    let label = match name {
        Some(n) => project::validate_text(n, "a feature chat label", 40)?,
        None => {
            let t: String =
                ctx.conn
                    .query_row("SELECT title FROM task WHERE id = ?1", params![root], |r| {
                        r.get(0)
                    })?;
            default_label(&t)?
        }
    };
    let repo = repo_facts(&ctx.conn, root_ws)?;
    let made = if with_worktree {
        let wt = worktree_path(&repo.path, root);
        if wt.exists() {
            bail!(
                "{} already exists; sr will not reuse a path it did not record",
                wt.display()
            );
        }
        let repo_dir = Path::new(&repo.path);
        let start_ref = if repo.remote.is_some() {
            app::fetch_remote_base(repo_dir, &repo.base)?
        } else {
            if !git::ref_exists(repo_dir, &repo.base) {
                bail!(
                    "base {} does not exist and the repo has no origin",
                    repo.base
                );
            }
            repo.base.clone()
        };
        let sha = git::run(
            repo_dir,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{start_ref}^{{commit}}"),
            ],
        )?;
        let wt = wt.to_string_lossy().into_owned();
        git::run(repo_dir, &["worktree", "add", "--detach", &wt, &sha])?;
        Some((wt, sha))
    } else {
        None
    };
    let inserted = (|| -> Result<i64> {
        let tx = ctx
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO feature_chat(design_task_id, workspace_id, label, worktree, start_sha)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                root,
                root_ws,
                label,
                made.as_ref().map(|m| m.0.as_str()),
                made.as_ref().map(|m| m.1.as_str())
            ],
        )?;
        let id = tx.last_insert_rowid();
        store::add_event(
            &tx,
            root,
            None,
            "feature_opened",
            "coordinator",
            Some(&format!(
                "feature chat {label:?}{} (opened on the user's decision, as the Director \
                 reports it)",
                if with_worktree {
                    " in its own worktree"
                } else {
                    " beside the Director"
                }
            )),
            None,
        )?;
        tx.commit()?;
        Ok(id)
    })();
    let id = match inserted {
        Ok(id) => id,
        Err(e) => {
            if let Some((wt, _)) = &made {
                let _ = git::run(
                    Path::new(&repo.path),
                    &["worktree", "remove", "--force", wt],
                );
            }
            return Err(e.context("opening the feature chat; nothing was kept"));
        }
    };
    let f = by_id(&ctx.conn, id)?;
    let chat_title = title(&ctx.conn, &f)?;
    crate::decisions::record_chat(&ctx.conn, root, "feature open");
    outln!("feature   {chat_title} (design T-{root})");
    if let Some((wt, sha)) = &made {
        trust_worktree(ctx, root_ws, &repo.path, wt);
        show_in_sidebar(ctx, wt, &chat_title);
        outln!("worktree  {wt} (detached at {})", flow::short(sha));
        outln!(
            "next      open a chat in {wt} and run `sr role claim feature T-{root}` there; its \
             tasks then bind to that chat"
        );
    } else {
        outln!(
            "next      open a chat beside this one and run `sr role claim feature T-{root}`; the \
             design's tasks stay with this chat until it does"
        );
    }
    Ok(())
}

// ---- take back ----------------------------------------------------------------------------

/// `sr feature take-back T-n`: the Director takes the design back.
pub fn take_back(ctx: &mut Ctx, task: &str) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!("refusing `feature take-back`: {why}. The Director takes a design back");
    }
    let given = store::parse_task_id(task)?;
    app::require_task(&ctx.conn, given)?;
    let root = design_root(&ctx.conn, given)?
        .with_context(|| format!("T-{given} belongs to no design"))?;
    if !ctx.try_ingest() {
        bail!(
            "could not read Orca's worker list, so a running worker cannot be ruled out; nothing \
             was changed"
        );
    }
    refresh(&ctx.conn)?;
    let Some(f) = open_of_design(&ctx.conn, root)? else {
        bail!("design T-{root} has no open feature chat");
    };
    let director_run: Option<String> = ctx.conn.query_row(
        "SELECT orca_run_id FROM workspace WHERE id = ?1",
        params![f.ws],
        |r| r.get(0),
    )?;
    if !crate::role::caller_holds(ctx, director_run.as_deref())? {
        bail!(
            "a design is taken back from the Director's chat, which holds {}",
            director_run.as_deref().unwrap_or("no run")
        );
    }
    let tasks = design_tasks(&ctx.conn, root)?;
    let running = running_dispatches(&ctx.conn, &tasks)?;
    if !running.is_empty() {
        bail!(
            "worker(s) {} still run on the design's tasks; take the design back once they end",
            running.join(", ")
        );
    }
    let tx = ctx
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut moved = Vec::new();
    if let Some(run) = &f.run {
        for t in &tasks {
            let bound: Option<String> = tx.query_row(
                "SELECT orca_run_id FROM task WHERE id = ?1",
                params![t],
                |r| r.get(0),
            )?;
            if bound.as_deref() == Some(run.as_str()) && is_open(&tx, *t)? {
                tx.execute(
                    "UPDATE task SET orca_run_id = NULL WHERE id = ?1",
                    params![t],
                )?;
                store::add_event(
                    &tx,
                    *t,
                    None,
                    "run_unbound",
                    "coordinator",
                    Some(&format!("{run} (the Director took the design back)")),
                    None,
                )?;
                moved.push(*t);
            }
        }
    }
    tx.execute(
        "UPDATE feature_chat SET closed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                                 closed_how = 'taken_back'
         WHERE id = ?1 AND closed_at IS NULL",
        params![f.id],
    )?;
    store::add_event(
        &tx,
        root,
        None,
        "feature_taken_back",
        "coordinator",
        Some(&format!("feature chat {:?}", f.label)),
        None,
    )?;
    tx.commit()?;
    outln!(
        "feature   {} taken back; {} task(s) are the Director's again",
        title(&ctx.conn, &f)?,
        moved.len()
    );
    if f.worktree.is_some() {
        let ws_path: String = ctx.conn.query_row(
            "SELECT path FROM workspace WHERE id = ?1",
            params![f.ws],
            |r| r.get(0),
        )?;
        reparent(ctx, &moved, &ws_path);
    }
    print_open_work(ctx, &tasks, true)
}

/// Dispatches sr shows running for any of `tasks`, on any run.
pub(crate) fn running_dispatches(conn: &Connection, tasks: &[i64]) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT orca_dispatch_id FROM attempt
         WHERE task_id IN (SELECT value FROM json_each(?1)) AND {} ORDER BY id",
        bind::RUNNING_SQL
    );
    Ok(conn
        .prepare(&sql)?
        .query_map(params![serde_json::to_string(tasks)?], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Running attempts of `tasks` as `(task, dispatch, run)` where the run they use is not `run`.
pub(crate) fn running_elsewhere(
    conn: &Connection,
    tasks: &[i64],
    run: Option<&str>,
) -> Result<Vec<(i64, String, String)>> {
    let sql = format!(
        "SELECT task_id, orca_dispatch_id, orca_run_id FROM attempt
         WHERE task_id IN (SELECT value FROM json_each(?1)) AND {} ORDER BY id",
        bind::RUNNING_SQL
    );
    let rows: Vec<(i64, String, Option<String>)> = conn
        .prepare(&sql)?
        .query_map(params![serde_json::to_string(tasks)?], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (task, dispatch, attempt_run) in rows {
        let used = match attempt_run {
            Some(r) => r,
            None => conn.query_row(
                "SELECT coalesce(t.orca_run_id, w.orca_run_id, '') FROM task t
                     JOIN workspace w ON w.id = t.workspace_id WHERE t.id = ?1",
                params![task],
                |r| r.get(0),
            )?,
        };
        if Some(used.as_str()) != run {
            out.push((task, dispatch, used));
        }
    }
    Ok(out)
}

/// Prints the open tasks, questions, interrupts and kept answers of `tasks`; `director` also
/// lists the items the Director must act on.
pub(crate) fn print_open_work(ctx: &Ctx, tasks: &[i64], director: bool) -> Result<()> {
    needs::refresh_all(&ctx.conn)?;
    let rows: Vec<_> = view::tasks(&ctx.conn, None)?
        .into_iter()
        .filter(|r| {
            store::parse_task_id(&r.id).is_ok_and(|id| tasks.contains(&id))
                && !matches!(r.status, Status::Done | Status::Canceled)
        })
        .collect();
    if rows.is_empty() {
        outln!("open work  no open tasks");
    } else {
        outln!("open work  {} task(s)", rows.len());
    }
    for r in &rows {
        outln!(
            "  {:<6} {:<16} {:<20} {}",
            r.id,
            r.status.as_str(),
            r.stage.map_or("-", |s| s.as_str()),
            crate::design::escape(&r.title)
        );
        let id = store::parse_task_id(&r.id)?;
        let open = interrupt::open_of(&ctx.conn, id)?;
        if !open.is_empty() {
            outln!("         interrupt {}", interrupt::names(&open));
        }
        for q in view::questions(&ctx.conn, Some(id), None, true, None)? {
            outln!(
                "  {} {} ({}) {}",
                q.id,
                q.task,
                q.kind,
                crate::design::escape_block(&q.text, "      ")
            );
        }
    }
    if director {
        for it in needs::open_items(&ctx.conn)? {
            if tasks.contains(&it.task) && needs::db_pin_ok(&ctx.conn, &it)? {
                outln!(
                    "  item     {} (`sr needs show {}`)",
                    needs::line(&ctx.conn, &it)?,
                    it.name()
                );
            }
        }
    }
    for it in needs::claim_for_tasks(&ctx.conn, tasks)? {
        outln!(
            "  answer   {} (`sr needs show {}`)",
            needs::line(&ctx.conn, &it)?,
            it.name()
        );
    }
    Ok(())
}

// ---- cleanup of ended feature worktrees ---------------------------------------------------

/// Removes the worktrees of ended feature chats that hold nothing: the chat is closed in Orca,
/// the worktree is clean, and its HEAD is where it started or already reachable from the base or
/// a local branch. Anything else is kept with the reason printed.
pub(crate) fn cleanup_worktrees(ctx: &mut Ctx, scope: &[i64]) -> Result<()> {
    refresh(&ctx.conn)?;
    let ended: Vec<Feature> = ended_with_worktree(&ctx.conn)?;
    for f in ended.into_iter().filter(|f| scope.contains(&f.ws)) {
        let Some(wt) = f.worktree.clone() else {
            continue;
        };
        let name = title(&ctx.conn, &f)?;
        if !Path::new(&wt).is_dir() {
            continue;
        }
        if let Some(run) = &f.run {
            match bind::holder(ctx, run) {
                Ok(bind::Chat::Closed) => {}
                Ok(c) => {
                    outln!("kept      {wt}: the chat {name:?} is {}", c.as_str());
                    continue;
                }
                Err(e) if orca::failure_code(&e) == Some("run_not_found") => {}
                Err(e) => {
                    outln!(
                        "kept      {wt}: could not read the chat {name:?} from Orca: {}",
                        crate::design::escape(&format!("{e:#}"))
                    );
                    continue;
                }
            }
        }
        let dir = Path::new(&wt);
        match git::run(dir, &["status", "--porcelain"]) {
            Ok(s) if s.trim().is_empty() => {}
            Ok(_) => {
                outln!("kept      {wt}: it has uncommitted or untracked files");
                continue;
            }
            Err(e) => {
                outln!(
                    "kept      {wt}: could not read its status: {}",
                    crate::design::escape(&format!("{e:#}"))
                );
                continue;
            }
        }
        let repo = repo_facts(&ctx.conn, f.ws)?;
        let repo_dir = Path::new(&repo.path);
        let head = match git::run(dir, &["rev-parse", "HEAD"]) {
            Ok(h) => h,
            Err(e) => {
                outln!(
                    "kept      {wt}: could not read its HEAD: {}",
                    crate::design::escape(&format!("{e:#}"))
                );
                continue;
            }
        };
        if Some(head.as_str()) != f.start_sha.as_deref() && !reachable(repo_dir, &head, &repo.base)
        {
            outln!(
                "kept      {wt}: HEAD {} holds commits no branch has",
                flow::short(&head)
            );
            continue;
        }
        let untrust = untrust_all(&ctx.conn, f.ws, &repo.path, &wt);
        match git::run(repo_dir, &["worktree", "remove", &wt]) {
            Ok(_) => outln!("removed   {wt} (feature chat {name:?}){untrust}"),
            Err(e) => outln!(
                "kept      {wt}: git would not remove it: {}",
                crate::design::escape(&format!("{e:#}"))
            ),
        }
    }
    Ok(())
}

fn untrust_all(conn: &Connection, ws: i64, repo_root: &str, wt: &str) -> String {
    let configs: Vec<String> = conn
        .prepare("SELECT path FROM workspace_claude_config WHERE workspace_id = ?1 ORDER BY path")
        .and_then(|mut s| {
            s.query_map(params![ws], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap_or_default();
    let mut failed = Vec::new();
    for c in &configs {
        if let Err(e) = trust::untrust_worktree(Path::new(c), repo_root, wt) {
            failed.push(format!("{c}: {e:#}"));
        }
    }
    if failed.is_empty() {
        String::new()
    } else {
        format!("; could not update trust in {}", failed.join("; "))
    }
}

/// Whether `commit` is an ancestor of the base or of a local branch.
fn reachable(repo: &Path, commit: &str, base: &str) -> bool {
    if git::is_ancestor(repo, commit, base).unwrap_or(false) {
        return true;
    }
    let branches = git::run(
        repo,
        &["for-each-ref", "--format=%(refname)", "refs/heads/"],
    )
    .unwrap_or_default();
    branches
        .lines()
        .any(|b| git::is_ancestor(repo, commit, b).unwrap_or(false))
}
