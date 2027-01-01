//! Goals (`G-n`), task short names and task links. They are for display only, and this module
//! is the only writer of their tables; each change and its log row share one transaction.

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::app::{self, CrossWorkspace, Ctx, Owner};
use crate::design::escape_inline;
use crate::{feature, flow, project, status, store};

pub const NAME_MAX: usize = 60;
pub const SHORT_MAX: usize = 48;
/// A goal's summary and a task's summary line.
pub const LINE_MAX: usize = 160;

const NAME: (&str, usize) = ("a goal name", NAME_MAX);
const SUMMARY: (&str, usize) = ("a goal summary", LINE_MAX);
const SHORT: (&str, usize) = ("a short name", SHORT_MAX);
const ABOUT: (&str, usize) = ("a task's summary line", LINE_MAX);

fn checked(raw: &str, (what, max): (&str, usize)) -> Result<String> {
    project::validate_text(raw, what, max)
}

/// Who a log row names.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Actor {
    Director,
    Feature,
    Sr,
}

impl Actor {
    fn as_str(self) -> &'static str {
        match self {
            Actor::Director => "director",
            Actor::Feature => "feature",
            Actor::Sr => "sr",
        }
    }
}

pub(crate) fn refuse_worker(conn: &Connection, what: &str) -> Result<()> {
    if let Some(why) = flow::worker_context(conn)? {
        bail!(
            "refusing `{what}`: {why}. Goals, names and links are the Director's; a worker never \
             changes them"
        );
    }
    Ok(())
}

fn log(
    conn: &Connection,
    actor: Actor,
    action: &str,
    goal: Option<i64>,
    task: Option<i64>,
    old: Option<&str>,
    new: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO work_map_log(actor, action, goal_id, task_id, old, new)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![actor.as_str(), action, goal, task, old, new],
    )?;
    Ok(())
}

// ---- goals --------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Home {
    Project(i64),
    Repo(i64),
}

#[derive(Debug, Clone)]
pub(crate) struct Goal {
    pub id: i64,
    pub name: String,
    pub summary: String,
    pub home: Home,
}

fn goal_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Goal> {
    let project: Option<i64> = r.get(3)?;
    let home = match project {
        Some(p) => Home::Project(p),
        None => Home::Repo(r.get(4)?),
    };
    Ok(Goal {
        id: r.get(0)?,
        name: r.get(1)?,
        summary: r.get(2)?,
        home,
    })
}

const GOAL_COLS: &str = "SELECT id, name, summary, project_id, repo_id FROM work_goal";

fn goal(conn: &Connection, id: i64) -> Result<Option<Goal>> {
    Ok(conn
        .query_row(&format!("{GOAL_COLS} WHERE id = ?1"), params![id], goal_row)
        .optional()?)
}

fn require_goal(conn: &Connection, id: i64) -> Result<Goal> {
    match goal(conn, id)? {
        Some(g) => Ok(g),
        None => bail!("no such goal G-{id}"),
    }
}

fn all_goals(conn: &Connection) -> Result<Vec<Goal>> {
    Ok(conn
        .prepare(&format!("{GOAL_COLS} ORDER BY id"))?
        .query_map([], goal_row)?
        .collect::<rusqlite::Result<_>>()?)
}

fn repo_of(conn: &Connection, ws: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT repo_id FROM workspace WHERE id = ?1",
        params![ws],
        |r| r.get(0),
    )?)
}

fn workspace_of_task(conn: &Connection, task: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT workspace_id FROM task WHERE id = ?1",
        params![task],
        |r| r.get(0),
    )?)
}

/// Whether `goal` covers workspace `ws`: the rule is about its repo, never the workspace.
pub(crate) fn covers(conn: &Connection, goal: &Goal, ws: i64) -> Result<bool> {
    let repo = repo_of(conn, ws)?;
    Ok(match goal.home {
        Home::Repo(r) => r == repo,
        Home::Project(p) => conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM workspace WHERE repo_id = ?1 AND project_id = ?2)",
            params![repo, p],
            |r| r.get(0),
        )?,
    })
}

/// Where a new goal of a task in `ws` belongs: the workspace's project, else the oldest project
/// its repo is in, else the repo.
fn home_for_new(conn: &Connection, ws: i64) -> Result<Home> {
    if let Some(p) = project::of_workspace(conn, ws)? {
        return Ok(Home::Project(p.id));
    }
    let repo = repo_of(conn, ws)?;
    let oldest: Option<i64> = conn.query_row(
        "SELECT min(project_id) FROM workspace WHERE repo_id = ?1",
        params![repo],
        |r| r.get(0),
    )?;
    Ok(oldest.map_or(Home::Repo(repo), Home::Project))
}

/// The project's name or the repo's path.
fn home_name(conn: &Connection, home: Home) -> Result<(&'static str, String)> {
    let (what, sql, id) = match home {
        Home::Project(p) => ("project", "SELECT name FROM project WHERE id = ?1", p),
        Home::Repo(r) => ("repo", "SELECT path FROM repo WHERE id = ?1", r),
    };
    Ok((what, conn.query_row(sql, params![id], |r| r.get(0))?))
}

fn not_covered(conn: &Connection, goal: &Goal, what: &str) -> Result<anyhow::Error> {
    let (kind, name) = home_name(conn, goal.home)?;
    Ok(anyhow::anyhow!(
        "G-{} belongs to {kind} {name}, which does not cover {what}; nothing was changed",
        goal.id
    ))
}

/// Moves the goals of `repo` to `project`, which one of its workspaces just joined or started.
pub(crate) fn move_repo_goals(conn: &Connection, repo: i64, project: i64) -> Result<()> {
    let goals: Vec<i64> = conn
        .prepare("SELECT id FROM work_goal WHERE repo_id = ?1 ORDER BY id")?
        .query_map(params![repo], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if goals.is_empty() {
        return Ok(());
    }
    let (_, path) = home_name(conn, Home::Repo(repo))?;
    let (_, name) = home_name(conn, Home::Project(project))?;
    for id in goals {
        conn.execute(
            "UPDATE work_goal SET project_id = ?2, repo_id = NULL WHERE id = ?1",
            params![id, project],
        )?;
        log(
            conn,
            Actor::Sr,
            "goal_moved",
            Some(id),
            None,
            Some(&format!("repo {path}")),
            Some(&format!("project {name}")),
        )?;
    }
    Ok(())
}

// ---- labels -------------------------------------------------------------------------------

/// A task's goal and names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Label {
    pub goal: Option<i64>,
    pub short: Option<String>,
    pub about: Option<String>,
}

pub(crate) fn label_of(conn: &Connection, task: i64) -> Result<Label> {
    Ok(conn
        .query_row(
            "SELECT goal_id, short_name, about FROM task_label WHERE task_id = ?1",
            params![task],
            |r| {
                Ok(Label {
                    goal: r.get(0)?,
                    short: r.get(1)?,
                    about: r.get(2)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

pub(crate) fn goal_of(conn: &Connection, task: i64) -> Result<Option<i64>> {
    Ok(label_of(conn, task)?.goal)
}

fn goal_ref(id: Option<i64>) -> Option<String> {
    id.map(|g| format!("G-{g}"))
}

/// Stores `new` as the task's label, logging each field that changes; no change writes nothing.
fn write_label(conn: &Connection, task: i64, new: &Label, actor: Actor) -> Result<()> {
    let old = label_of(conn, task)?;
    if old == *new {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO task_label(task_id, goal_id, short_name, about) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(task_id) DO UPDATE SET goal_id = excluded.goal_id,
           short_name = excluded.short_name, about = excluded.about",
        params![task, new.goal, new.short, new.about],
    )?;
    if old.goal != new.goal {
        log(
            conn,
            actor,
            "task_goal",
            new.goal.or(old.goal),
            Some(task),
            goal_ref(old.goal).as_deref(),
            goal_ref(new.goal).as_deref(),
        )?;
    }
    for (action, was, is) in [
        ("task_short_name", &old.short, &new.short),
        ("task_summary", &old.about, &new.about),
    ] {
        if was != is {
            log(
                conn,
                actor,
                action,
                new.goal,
                Some(task),
                was.as_deref(),
                is.as_deref(),
            )?;
        }
    }
    Ok(())
}

/// The goal of a design: its doc task's, else that of the newest other revision that has one.
pub(crate) fn design_goal(conn: &Connection, design_task: i64) -> Result<Option<i64>> {
    if let Some(g) = goal_of(conn, design_task)? {
        return Ok(Some(g));
    }
    for t in crate::design::chain(conn, design_task)?.into_iter().rev() {
        if let Some(g) = goal_of(conn, t)? {
            return Ok(Some(g));
        }
    }
    Ok(None)
}

/// Gives a task sr just made the goal it inherits, if there is one.
pub(crate) fn inherit(conn: &Connection, task: i64, goal: Option<i64>) -> Result<()> {
    if goal.is_none() {
        return Ok(());
    }
    let mut label = label_of(conn, task)?;
    label.goal = goal;
    write_label(conn, task, &label, Actor::Sr)
}

// ---- task add ------------------------------------------------------------------------------

/// `--in`, or `--new-goal` with `--summary`.
#[derive(Debug, Clone, Copy, Default)]
pub enum GoalFlag<'a> {
    #[default]
    None,
    In(&'a str),
    New {
        name: &'a str,
        summary: &'a str,
    },
}

/// The goal and name flags of `sr task add`.
#[derive(Debug, Clone, Copy, Default)]
pub struct AddFlags<'a> {
    pub goal: GoalFlag<'a>,
    pub short: Option<&'a str>,
    pub about: Option<&'a str>,
}

impl AddFlags<'_> {
    pub(crate) fn is_set(&self) -> bool {
        !matches!(self.goal, GoalFlag::None) || self.short.is_some() || self.about.is_some()
    }
}

enum Wanted {
    Inherit,
    Existing(i64),
    New { name: String, summary: String },
}

/// The flags, checked before `task add` writes anything.
pub(crate) struct Add {
    wanted: Wanted,
    short: Option<String>,
    about: Option<String>,
    actor: Actor,
}

/// What `task add` did about the goal, for it to report.
pub(crate) struct Added {
    goal: Option<i64>,
    created: bool,
}

pub(crate) fn prepare_add(ctx: &Ctx, ws: i64, flags: &AddFlags<'_>) -> Result<Add> {
    let wanted = match flags.goal {
        GoalFlag::None => Wanted::Inherit,
        GoalFlag::In(g) => {
            let g = require_goal(&ctx.conn, store::parse_goal_id(g)?)?;
            if !covers(&ctx.conn, &g, ws)? {
                return Err(not_covered(&ctx.conn, &g, "this task's repo")?);
            }
            Wanted::Existing(g.id)
        }
        GoalFlag::New { name, summary } => Wanted::New {
            name: checked(name, NAME)?,
            summary: checked(summary, SUMMARY)?,
        },
    };
    let short = flags.short.map(|s| checked(s, SHORT)).transpose()?;
    let about = flags.about.map(|s| checked(s, ABOUT)).transpose()?;
    let actor = if flags.is_set() {
        actor_of(ctx, &[])?
    } else {
        Actor::Sr
    };
    Ok(Add {
        wanted,
        short,
        about,
        actor,
    })
}

/// Writes the label of the task just added, inside the adding transaction. Without a flag the
/// goal comes from `design` (the task named by `--design` or `--revises`), then from the stack
/// task `stack_task` (`--stack`).
pub(crate) fn apply_add(
    conn: &Connection,
    add: Add,
    task: i64,
    design: Option<i64>,
    stack_task: Option<i64>,
) -> Result<Added> {
    let mut created = false;
    let (goal, actor) = match add.wanted {
        Wanted::Existing(g) => (Some(g), add.actor),
        Wanted::New { name, summary } => {
            let home = home_for_new(conn, workspace_of_task(conn, task)?)?;
            let (project, repo) = match home {
                Home::Project(p) => (Some(p), None),
                Home::Repo(r) => (None, Some(r)),
            };
            conn.execute(
                "INSERT INTO work_goal(name, summary, project_id, repo_id) VALUES (?1, ?2, ?3, ?4)",
                params![name, summary, project, repo],
            )?;
            let g = conn.last_insert_rowid();
            log(
                conn,
                add.actor,
                "goal_created",
                Some(g),
                None,
                None,
                Some(&name),
            )?;
            created = true;
            (Some(g), add.actor)
        }
        Wanted::Inherit => {
            let mut g = design.map(|d| design_goal(conn, d)).transpose()?.flatten();
            if g.is_none() {
                g = stack_task.map(|s| goal_of(conn, s)).transpose()?.flatten();
            }
            (g, Actor::Sr)
        }
    };
    // An inherited goal is logged as sr's, the names as the caller's.
    let label = Label {
        goal,
        short: None,
        about: None,
    };
    write_label(conn, task, &label, actor)?;
    write_label(
        conn,
        task,
        &Label {
            goal,
            short: add.short,
            about: add.about,
        },
        add.actor,
    )?;
    Ok(Added { goal, created })
}

impl Added {
    pub(crate) fn print(&self, conn: &Connection, task: i64) -> Result<()> {
        match self.goal {
            Some(g) => {
                let g = require_goal(conn, g)?;
                let new = if self.created { " (new)" } else { "" };
                outln!("in goal G-{}{new}: {}", g.id, g.name);
            }
            None => errln!(
                "sr: T-{task} is in no goal. Put it in one with `sr goal set G-n T-{task}` \
                 (`sr goal list` shows them)"
            ),
        }
        Ok(())
    }
}

// ---- links ----------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum LinkKind {
    After,
    Replaces,
}

impl LinkKind {
    fn as_str(self) -> &'static str {
        match self {
            LinkKind::After => "after",
            LinkKind::Replaces => "replaces",
        }
    }
}

fn linked(conn: &Connection, kind: LinkKind, from: i64, to: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM task_link
                        WHERE kind = ?1 AND from_task_id = ?2 AND to_task_id = ?3)",
        params![kind.as_str(), from, to],
        |r| r.get(0),
    )?)
}

/// Whether following `kind` links from `start` reaches `goal`.
fn reaches(conn: &Connection, kind: LinkKind, start: i64, goal: i64) -> Result<bool> {
    Ok(conn.query_row(
        "WITH RECURSIVE r(id) AS (
             SELECT ?2
             UNION
             SELECT l.to_task_id FROM task_link l JOIN r ON l.from_task_id = r.id
             WHERE l.kind = ?1)
         SELECT EXISTS (SELECT 1 FROM r WHERE id = ?3)",
        params![kind.as_str(), start, goal],
        |r| r.get(0),
    )?)
}

/// A `--replaced-by` that passed its checks, written with the `canceled` event.
#[derive(Debug, Clone, Copy)]
pub struct Replacement {
    canceled: i64,
    by: i64,
    actor: Actor,
}

fn check_replacement(conn: &Connection, canceled: i64, by: i64) -> Result<()> {
    if canceled == by {
        bail!("T-{canceled} cannot replace itself");
    }
    app::require_task(conn, by)?;
    let other: Option<i64> = conn
        .query_row(
            "SELECT from_task_id FROM task_link WHERE kind = 'replaces' AND to_task_id = ?1",
            params![canceled],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(o) = other {
        bail!("T-{canceled} is already replaced by T-{o}");
    }
    if reaches(conn, LinkKind::Replaces, canceled, by)? {
        bail!(
            "T-{canceled} cannot be replaced by T-{by}: T-{canceled} already replaces T-{by}, \
             directly or through others, so that would make a loop"
        );
    }
    Ok(())
}

/// Checks `--replaced-by` before the cancel starts.
pub(crate) fn plan_replacement(ctx: &Ctx, canceled: i64, by: &str) -> Result<Replacement> {
    let by = store::parse_task_id(by)?;
    check_replacement(&ctx.conn, canceled, by)?;
    // The cancel's own guard does not look across the repo's workspaces.
    feature::guard_display(ctx, canceled, "task cancel --replaced-by")?;
    Ok(Replacement {
        canceled,
        by,
        actor: actor_of(ctx, &[canceled])?,
    })
}

/// Stores the link, inside the transaction that cancels the task.
pub(crate) fn write_replacement(conn: &Connection, r: &Replacement) -> Result<()> {
    check_replacement(conn, r.canceled, r.by)?;
    conn.execute(
        "INSERT INTO task_link(kind, from_task_id, to_task_id) VALUES ('replaces', ?1, ?2)",
        params![r.by, r.canceled],
    )?;
    log(
        conn,
        r.actor,
        "replaced_by",
        goal_of(conn, r.canceled)?,
        Some(r.canceled),
        None,
        Some(&format!("T-{}", r.by)),
    )
}

/// The tasks on the other end of a task's links.
#[derive(Debug, Default)]
struct Links {
    after: Vec<i64>,
    before: Vec<i64>,
    replaces: Vec<i64>,
    replaced_by: Vec<i64>,
}

fn links_of(conn: &Connection, task: i64) -> Result<Links> {
    let q = |sql: &str| -> Result<Vec<i64>> {
        Ok(conn
            .prepare(sql)?
            .query_map(params![task], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    Ok(Links {
        after: q("SELECT to_task_id FROM task_link
                  WHERE kind = 'after' AND from_task_id = ?1 ORDER BY to_task_id")?,
        before: q("SELECT from_task_id FROM task_link
                   WHERE kind = 'after' AND to_task_id = ?1 ORDER BY from_task_id")?,
        replaces: q("SELECT to_task_id FROM task_link
                     WHERE kind = 'replaces' AND from_task_id = ?1 ORDER BY to_task_id")?,
        replaced_by: q("SELECT from_task_id FROM task_link
                        WHERE kind = 'replaces' AND to_task_id = ?1")?,
    })
}

fn refs(ids: &[i64]) -> Vec<String> {
    ids.iter().map(|t| format!("T-{t}")).collect()
}

// ---- `sr task show` -------------------------------------------------------------------------

/// The goal, names and links of one task, as `sr task show` prints them.
pub(crate) struct TaskView {
    goal: Option<Goal>,
    label: Label,
    links: Links,
}

pub(crate) fn task_view(conn: &Connection, task: i64) -> Result<TaskView> {
    let label = label_of(conn, task)?;
    Ok(TaskView {
        goal: label.goal.map(|g| require_goal(conn, g)).transpose()?,
        label,
        links: links_of(conn, task)?,
    })
}

impl TaskView {
    pub(crate) fn add_json(&self, v: &mut Value) {
        if let Some(o) = v.as_object_mut() {
            let goal = self
                .goal
                .as_ref()
                .map(|g| json!({"id": format!("G-{}", g.id), "name": g.name}));
            o.insert("work_goal".into(), goal.into());
            o.insert("short_name".into(), self.label.short.clone().into());
            o.insert("about".into(), self.label.about.clone().into());
            o.insert(
                "links".into(),
                json!({
                    "after": refs(&self.links.after),
                    "before": refs(&self.links.before),
                    "replaces": refs(&self.links.replaces),
                    "replaced_by": refs(&self.links.replaced_by),
                }),
            );
        }
    }

    pub(crate) fn print(&self) {
        if let Some(g) = &self.goal {
            outln!("in goal    G-{} {}", g.id, escape_inline(&g.name));
        }
        if let Some(s) = &self.label.short {
            outln!("short name {}", escape_inline(s));
        }
        if let Some(s) = &self.label.about {
            outln!("summary    {}", escape_inline(s));
        }
        for (what, ids) in [
            ("starts after", &self.links.after),
            ("comes before", &self.links.before),
            ("replaces", &self.links.replaces),
            ("replaced by", &self.links.replaced_by),
        ] {
            if !ids.is_empty() {
                outln!("{what} {}", refs(ids).join(", "));
            }
        }
    }
}

// ---- commands --------------------------------------------------------------------------------

/// Where the calling feature chat may be: around the repos of `tasks` and of the current
/// workspace.
fn chat_scope(conn: &Connection, tasks: &[i64]) -> Result<Vec<i64>> {
    let mut workspaces = Vec::new();
    for t in tasks {
        workspaces.push(workspace_of_task(conn, *t)?);
    }
    workspaces.extend(app::current_workspace_id(conn)?);
    let mut out = Vec::new();
    for ws in workspaces {
        out.extend(feature::repo_scope(conn, ws)?);
    }
    Ok(out)
}

/// Every workspace `goal` covers.
fn covered_workspaces(conn: &Connection, goal: &Goal) -> Result<Vec<i64>> {
    let (sql, id) = match goal.home {
        Home::Repo(r) => ("SELECT id FROM workspace WHERE repo_id = ?1", r),
        Home::Project(p) => (
            "SELECT id FROM workspace
             WHERE repo_id IN (SELECT repo_id FROM workspace WHERE project_id = ?1)",
            p,
        ),
    };
    Ok(conn
        .prepare(sql)?
        .query_map(params![id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Whether the calling chat is a feature chat or the Director.
fn actor_of(ctx: &Ctx, tasks: &[i64]) -> Result<Actor> {
    let extra = chat_scope(&ctx.conn, tasks)?;
    Ok(match feature::caller_feature_in(ctx, &extra)? {
        Some(_) => Actor::Feature,
        None => Actor::Director,
    })
}

fn current(conn: &Connection, what: &str) -> Result<i64> {
    match app::current_workspace_id(conn)? {
        Some(ws) => Ok(ws),
        None => bail!(
            "refusing `{what}` outside every sr workspace: run it from a workspace the goal \
             covers"
        ),
    }
}

/// `sr goal set G-n|none T-a ...`: all or nothing.
pub fn set(ctx: &mut Ctx, goal: &str, tasks: &[String]) -> Result<()> {
    refuse_worker(&ctx.conn, "sr goal set")?;
    let goal = match goal {
        "none" => None,
        g => Some(require_goal(&ctx.conn, store::parse_goal_id(g)?)?),
    };
    let mut ids = Vec::new();
    for t in tasks {
        let id = store::parse_task_id(t)?;
        app::require_task(&ctx.conn, id)?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let here = current(&ctx.conn, "sr goal set")?;
    if let Some(g) = &goal
        && !covers(&ctx.conn, g, here)?
    {
        return Err(not_covered(&ctx.conn, g, "this workspace")?);
    }
    for id in &ids {
        feature::guard_display(ctx, *id, "goal set")?;
    }
    let actor = actor_of(ctx, &ids)?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    for id in &ids {
        let mut label = label_of(&tx, *id)?;
        match &goal {
            Some(g) => {
                if !covers(&tx, g, workspace_of_task(&tx, *id)?)? {
                    return Err(not_covered(&tx, g, &format!("T-{id}'s repo"))?);
                }
            }
            None => {
                if let Some(old) = label.goal {
                    let old = require_goal(&tx, old)?;
                    if !covers(&tx, &old, here)? {
                        return Err(not_covered(&tx, &old, "this workspace")?);
                    }
                }
            }
        }
        label.goal = goal.as_ref().map(|g| g.id);
        write_label(&tx, *id, &label, actor)?;
    }
    tx.commit()?;
    let place = goal_ref(goal.map(|g| g.id)).unwrap_or_else(|| "no goal".to_owned());
    for id in ids {
        outln!("T-{id} in {place}");
    }
    Ok(())
}

/// A feature chat renames a goal only when the goal has tasks, all of its design.
fn guard_rename(ctx: &Ctx, goal: &Goal) -> Result<Actor> {
    let mut extra = covered_workspaces(&ctx.conn, goal)?;
    extra.extend(chat_scope(&ctx.conn, &[])?);
    let Some(mine) = feature::caller_feature_in(ctx, &extra)? else {
        return Ok(Actor::Director);
    };
    let tasks: Vec<i64> = ctx
        .conn
        .prepare("SELECT task_id FROM task_label WHERE goal_id = ?1")?
        .query_map(params![goal.id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut all_mine = !tasks.is_empty();
    for t in tasks {
        all_mine &= feature::design_root(&ctx.conn, t)? == Some(mine.design);
    }
    if !all_mine {
        bail!(
            "refusing `goal rename`: this chat is the feature chat for design T-{}, and G-{} \
             does not hold only that design's tasks. Ask the Director",
            mine.design,
            goal.id
        );
    }
    Ok(Actor::Feature)
}

pub fn rename(ctx: &mut Ctx, goal: &str, name: Option<&str>, summary: Option<&str>) -> Result<()> {
    refuse_worker(&ctx.conn, "sr goal rename")?;
    if name.is_none() && summary.is_none() {
        bail!("pass --name, --summary or both");
    }
    let name = name.map(|s| checked(s, NAME)).transpose()?;
    let summary = summary.map(|s| checked(s, SUMMARY)).transpose()?;
    let id = store::parse_goal_id(goal)?;
    let g = require_goal(&ctx.conn, id)?;
    let here = current(&ctx.conn, "sr goal rename")?;
    if !covers(&ctx.conn, &g, here)? {
        return Err(not_covered(&ctx.conn, &g, "this workspace")?);
    }
    let actor = guard_rename(ctx, &g)?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let was = require_goal(&tx, id)?;
    for (column, action, old, new) in [
        ("name", "goal_name", &was.name, &name),
        ("summary", "goal_summary", &was.summary, &summary),
    ] {
        if let Some(new) = new.as_ref().filter(|n| *n != old) {
            tx.execute(
                &format!("UPDATE work_goal SET {column} = ?2 WHERE id = ?1"),
                params![id, new],
            )?;
            log(&tx, actor, action, Some(id), None, Some(old), Some(new))?;
        }
    }
    let now = require_goal(&tx, id)?;
    tx.commit()?;
    outln!("G-{id} {}", now.name);
    outln!("  {}", now.summary);
    Ok(())
}

fn goal_json(conn: &Connection, g: &Goal) -> Result<Value> {
    let (kind, home) = home_name(conn, g.home)?;
    let mut v = json!({
        "id": format!("G-{}", g.id),
        "name": g.name,
        "summary": g.summary,
        "project": null,
        "repo": null,
    });
    v[kind] = home.into();
    Ok(v)
}

fn task_count(conn: &Connection, goal: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM task_label WHERE goal_id = ?1",
        params![goal],
        |r| r.get(0),
    )?)
}

pub fn list(ctx: &mut Ctx, workspace: Option<&str>, as_json: bool) -> Result<()> {
    let ws = app::resolve_workspace(&ctx.conn, workspace)?;
    let mut goals = Vec::new();
    for g in all_goals(&ctx.conn)? {
        if covers(&ctx.conn, &g, ws)? {
            goals.push(g);
        }
    }
    if as_json {
        let mut out = Vec::new();
        for g in &goals {
            let mut v = goal_json(&ctx.conn, g)?;
            v["tasks"] = task_count(&ctx.conn, g.id)?.into();
            out.push(v);
        }
        outln!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    if goals.is_empty() {
        outln!("no goals");
    }
    for g in goals {
        outln!(
            "G-{}  {}  ({} task(s))",
            g.id,
            escape_inline(&g.name),
            task_count(&ctx.conn, g.id)?
        );
        outln!("     {}", escape_inline(&g.summary));
    }
    Ok(())
}

struct LogRow {
    at: String,
    actor: String,
    action: String,
    task: Option<i64>,
    old: Option<String>,
    new: Option<String>,
}

/// The goal's own rows, and those of tasks that left it.
fn log_of(conn: &Connection, goal: i64) -> Result<Vec<LogRow>> {
    Ok(conn
        .prepare(
            "SELECT at, actor, action, task_id, old, new FROM work_map_log
             WHERE goal_id = ?1 OR (action = 'task_goal' AND old = 'G-' || ?1) ORDER BY id",
        )?
        .query_map(params![goal], |r| {
            Ok(LogRow {
                at: r.get(0)?,
                actor: r.get(1)?,
                action: r.get(2)?,
                task: r.get(3)?,
                old: r.get(4)?,
                new: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// `sr goal show`: reads only, so it works for any goal from anywhere.
pub fn show(ctx: &mut Ctx, goal: &str, as_json: bool) -> Result<()> {
    ctx.sync(None);
    let g = require_goal(&ctx.conn, store::parse_goal_id(goal)?)?;
    let rows: Vec<(i64, String, Option<String>)> = ctx
        .conn
        .prepare(
            "SELECT t.id, t.title, l.short_name FROM task_label l JOIN task t ON t.id = l.task_id
             WHERE l.goal_id = ?1 ORDER BY t.id",
        )?
        .query_map(params![g.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut tasks = Vec::new();
    for (id, title, short) in rows {
        let st = status::task_status(&ctx.conn, id)?.to_string();
        tasks.push((id, title, short, st));
    }
    let history = log_of(&ctx.conn, g.id)?;
    if as_json {
        let mut v = goal_json(&ctx.conn, &g)?;
        v["tasks"] = tasks
            .iter()
            .map(|(id, title, short, st)| {
                json!({"id": format!("T-{id}"), "title": title, "short_name": short, "status": st})
            })
            .collect::<Vec<_>>()
            .into();
        v["log"] = history
            .iter()
            .map(|r| {
                json!({"at": r.at, "actor": r.actor, "action": r.action,
                       "task": r.task.map(|t| format!("T-{t}")), "old": r.old, "new": r.new})
            })
            .collect::<Vec<_>>()
            .into();
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let (kind, home) = home_name(&ctx.conn, g.home)?;
    outln!("G-{}  {}", g.id, escape_inline(&g.name));
    outln!("{kind} {}", escape_inline(&home));
    outln!("{}", escape_inline(&g.summary));
    outln!("\ntasks:");
    for (id, title, short, st) in &tasks {
        let name = short.as_deref().unwrap_or(title);
        outln!("  T-{id:<5} {st:<16} {}", escape_inline(name));
    }
    outln!("\nlog:");
    for r in &history {
        let task = r.task.map_or_else(String::new, |t| format!(" T-{t}"));
        outln!(
            "  {} {:<8} {}{task}: {} -> {}",
            r.at,
            r.actor,
            r.action,
            escape_inline(r.old.as_deref().unwrap_or("-")),
            escape_inline(r.new.as_deref().unwrap_or("-"))
        );
    }
    Ok(())
}

/// The workspace rule and owner guard of `task name` and `task link`. Returns the body of the
/// `cross_workspace` event, for the caller to record with its change.
fn guard_task(ctx: &Ctx, task: i64, action: &str, confirm: Option<&str>) -> Result<Option<String>> {
    app::check_workspace(
        ctx,
        task,
        &CrossWorkspace {
            action,
            confirm,
            implicit: false,
            owner: Owner::Display,
        },
    )
}

/// `sr task name`: an empty text clears that name.
pub fn name_task(
    ctx: &mut Ctx,
    task: &str,
    short: Option<&str>,
    about: Option<&str>,
    confirm: Option<&str>,
) -> Result<()> {
    refuse_worker(&ctx.conn, "sr task name")?;
    if short.is_none() && about.is_none() {
        bail!("pass --short, --about or both");
    }
    let new_name = |raw: Option<&str>, rule| {
        raw.map(|s| {
            if s.trim().is_empty() {
                Ok(None)
            } else {
                checked(s, rule).map(Some)
            }
        })
        .transpose()
    };
    let short = new_name(short, SHORT)?;
    let about = new_name(about, ABOUT)?;
    let id = store::parse_task_id(task)?;
    app::require_task(&ctx.conn, id)?;
    let cross = guard_task(ctx, id, "task name", confirm)?;
    let actor = actor_of(ctx, &[id])?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut label = label_of(&tx, id)?;
    let was = label.clone();
    if let Some(s) = short {
        label.short = s;
    }
    if let Some(s) = about {
        label.about = s;
    }
    if label != was {
        app::record_cross(&tx, id, "coordinator", cross)?;
    }
    write_label(&tx, id, &label, actor)?;
    tx.commit()?;
    outln!(
        "T-{id} short name: {}",
        label.short.as_deref().unwrap_or("-")
    );
    outln!("T-{id} summary: {}", label.about.as_deref().unwrap_or("-"));
    Ok(())
}

/// `sr task link T-n --after T-m [--remove]`.
pub fn link_after(
    ctx: &mut Ctx,
    task: &str,
    after: &str,
    remove: bool,
    confirm: Option<&str>,
) -> Result<()> {
    refuse_worker(&ctx.conn, "sr task link")?;
    let id = store::parse_task_id(task)?;
    let other = store::parse_task_id(after)?;
    app::require_task(&ctx.conn, id)?;
    app::require_task(&ctx.conn, other)?;
    if id == other {
        bail!("T-{id} cannot start after itself");
    }
    let cross = guard_task(ctx, id, "task link", confirm)?;
    let actor = actor_of(ctx, &[id])?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let present = linked(&tx, LinkKind::After, id, other)?;
    let target = format!("T-{other}");
    if !remove && !present && reaches(&tx, LinkKind::After, other, id)? {
        bail!(
            "T-{id} cannot start after T-{other}: T-{other} already starts after T-{id}, \
             directly or through others, so that would make a loop"
        );
    }
    if remove == present {
        app::record_cross(&tx, id, "coordinator", cross)?;
    }
    if remove && present {
        tx.execute(
            "DELETE FROM task_link WHERE kind = 'after' AND from_task_id = ?1 AND to_task_id = ?2",
            params![id, other],
        )?;
        let goal = goal_of(&tx, id)?;
        log(
            &tx,
            actor,
            "unlinked_after",
            goal,
            Some(id),
            Some(&target),
            None,
        )?;
    } else if !remove && !present {
        tx.execute(
            "INSERT INTO task_link(kind, from_task_id, to_task_id) VALUES ('after', ?1, ?2)",
            params![id, other],
        )?;
        let goal = goal_of(&tx, id)?;
        log(
            &tx,
            actor,
            "linked_after",
            goal,
            Some(id),
            None,
            Some(&target),
        )?;
    }
    tx.commit()?;
    if remove {
        outln!("T-{id} no longer starts after T-{other}");
    } else {
        outln!("T-{id} starts after T-{other}");
    }
    Ok(())
}
