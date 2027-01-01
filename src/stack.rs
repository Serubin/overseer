//! Stacks: ordered, named groups of tasks in one workspace (T-149, section 5). Every command here
//! is local: the database and git, no fetch and no network.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;

use crate::app::{self, Ctx};
use crate::status::{self, Status};
use crate::{assemble, db, decisions, flow, store};

const MAX_NAME: usize = 40;
/// Added to positions while they are rewritten, so the unique index never sees a duplicate.
const SHIFT: i64 = 1_000_000;

/// `[a-z0-9][a-z0-9-]{0,39}`: the name reaches ref names and argv.
pub fn validate_name(name: &str) -> Result<()> {
    let ok = (1..=MAX_NAME).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !ok {
        bail!(
            "{name:?} is not a stack name: use 1 to 40 characters from a-z, 0-9 and '-', not \
             starting with '-'"
        );
    }
    Ok(())
}

/// The branch a layer gets at assembly: `sr/stack/s<id>-<name>/<position>-t-<task>`. The stack's
/// id is in the path because workspaces on one repo can reuse a name.
pub fn layer_branch(stack_id: i64, name: &str, position: i64, task_id: i64) -> String {
    format!("sr/stack/s{stack_id}-{name}/{position}-t-{task_id}")
}

/// Which rules a stack follows (D-42).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Open when the rules changed: today's code paths, and it takes new tasks of its design
    /// until it is pushed.
    Before,
    /// Made by `sr stack add`: takes tasks with no design doc.
    ByHand,
    /// Made by `sr task add --design`: its design's tasks join as they finish.
    Design,
}

impl Kind {
    fn parse(s: &str) -> Kind {
        match s {
            "by_hand" => Kind::ByHand,
            "design" => Kind::Design,
            _ => Kind::Before,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Before => "before",
            Kind::ByHand => "by_hand",
            Kind::Design => "design",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Stack {
    pub id: i64,
    pub workspace_id: i64,
    pub name: String,
    pub trunk: String,
    /// The stack task.
    pub carrier: i64,
    pub kind: Kind,
    /// The oldest design doc task of the design's chain; set for a design stack.
    pub design_task_id: Option<i64>,
}

impl Stack {
    pub fn is_design(&self) -> bool {
        self.kind == Kind::Design
    }
}

const STACK_COLS: &str = "s.id, s.workspace_id, s.name, s.trunk, s.carrier_task_id, s.kind,
    s.design_task_id";

fn stack_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Stack> {
    Ok(Stack {
        id: r.get(0)?,
        workspace_id: r.get(1)?,
        name: r.get(2)?,
        trunk: r.get(3)?,
        carrier: r.get(4)?,
        kind: Kind::parse(&r.get::<_, String>(5)?),
        design_task_id: r.get(6)?,
    })
}

pub fn find(conn: &Connection, workspace_id: i64, name: &str) -> Result<Option<Stack>> {
    Ok(conn
        .query_row(
            &format!("SELECT {STACK_COLS} FROM stack s WHERE s.workspace_id = ?1 AND s.name = ?2"),
            params![workspace_id, name],
            stack_from_row,
        )
        .optional()?)
}

/// The stack whose stack task is `task`, if any.
pub fn of_carrier(conn: &Connection, task: i64) -> Result<Option<Stack>> {
    Ok(of_carriers(conn, &[task])?.remove(&task))
}

/// The stack each stack task of `tasks` carries, by stack task.
pub(crate) fn of_carriers(conn: &Connection, tasks: &[i64]) -> Result<HashMap<i64, Stack>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {STACK_COLS} FROM stack s
         WHERE s.carrier_task_id IN (SELECT value FROM json_each(?1))"
    ))?;
    let stacks = stmt
        .query_map(params![db::id_list(tasks)], stack_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(stacks.into_iter().map(|s| (s.carrier, s)).collect())
}

/// The stack `task` is a member of, if any.
pub(crate) fn stack_of(conn: &Connection, task: i64) -> Result<Option<Stack>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {STACK_COLS} FROM stack_member m JOIN stack s ON s.id = m.stack_id
                 WHERE m.task_id = ?1"
            ),
            params![task],
            stack_from_row,
        )
        .optional()?)
}

/// A task's place in its stack.
#[derive(Debug, Clone)]
pub struct Membership {
    pub stack: Stack,
    /// The layer position; `None` for a fix member.
    pub position: Option<i64>,
    /// The layer member a fix member fixes.
    pub fixes: Option<i64>,
    /// How many layer members the stack has.
    pub layers: i64,
}

impl Membership {
    /// `position k of n`, or `fix of T-k`.
    pub fn place(&self) -> String {
        match (self.position, self.fixes) {
            (Some(k), _) => format!("position {k} of {}", self.layers),
            (None, Some(t)) => format!("fix of T-{t}"),
            (None, None) => "member".to_owned(),
        }
    }
}

/// The stack `task` belongs to and where, whether or not the stack is open.
pub fn membership(conn: &Connection, task: i64) -> Result<Option<Membership>> {
    let Some(stack) = stack_of(conn, task)? else {
        return Ok(None);
    };
    let (position, fixes): (Option<i64>, Option<i64>) = conn.query_row(
        "SELECT position, fixes_task_id FROM stack_member WHERE task_id = ?1",
        params![task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let layers = conn.query_row(
        "SELECT count(*) FROM stack_member WHERE stack_id = ?1 AND position IS NOT NULL",
        params![stack.id],
        |r| r.get(0),
    )?;
    Ok(Some(Membership {
        stack,
        position,
        fixes,
        layers,
    }))
}

/// The membership when the stack is open; `None` for no stack or a closed one, whose members
/// behave as tasks outside a stack.
pub fn open_membership(conn: &Connection, task: i64) -> Result<Option<Membership>> {
    match membership(conn, task)? {
        Some(m) if !is_closed(conn, &m.stack)? => Ok(Some(m)),
        _ => Ok(None),
    }
}

/// Whether the stack's branches have been pushed: layer members are fixed from then on.
pub fn is_pushed(conn: &Connection, stack_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM stack_push
                        WHERE stack_id = ?1 AND branches_pushed_at IS NOT NULL)",
        params![stack_id],
        |r| r.get(0),
    )?)
}

/// The plan sha of a design stack's push whose branches went out but whose PRs or link are not
/// recorded: nothing may be assembled over the unrecorded PRs until it is finished.
pub(crate) fn unfinished_push(conn: &Connection, stack: &Stack) -> Result<Option<String>> {
    if !stack.is_design() {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT plan_sha256 FROM stack_push
             WHERE stack_id = ?1 AND branches_pushed_at IS NOT NULL
               AND completed_at IS NULL
               AND id = (SELECT id FROM stack_push WHERE stack_id = ?1
                         AND branches_pushed_at IS NOT NULL ORDER BY assembly DESC, id DESC
                         LIMIT 1)",
            params![stack.id],
            |r| r.get(0),
        )
        .optional()?)
}

/// Refuses while a design stack's push is unfinished.
pub(crate) fn refuse_unfinished_push(conn: &Connection, stack: &Stack) -> Result<()> {
    if let Some(sha) = unfinished_push(conn, stack)? {
        bail!(
            "the push of stack {0} is unfinished: its branches are on origin but its PRs or link              are not recorded; finish the push first: `sr stack push {0} --sha {1}`",
            stack.name,
            &sha[..sha.len().min(12)]
        );
    }
    Ok(())
}

/// The PR and head sha GitHub merged for `task`'s layer, once sr recorded it (D-43).
pub(crate) fn merged_pr(
    conn: &Connection,
    stack_id: i64,
    task: i64,
) -> Result<Option<(i64, String)>> {
    Ok(conn
        .query_row(
            "SELECT pr_number, head_sha FROM stack_merged WHERE stack_id = ?1 AND task_id = ?2",
            params![stack_id, task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// The PR numbers recorded merged for the stack.
pub(crate) fn merged_prs(conn: &Connection, stack_id: i64) -> Result<Vec<i64>> {
    Ok(conn
        .prepare("SELECT pr_number FROM stack_merged WHERE stack_id = ?1")?
        .query_map(params![stack_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Every task of the stack whose PR is recorded merged.
pub(crate) fn merged_tasks(conn: &Connection, stack_id: i64) -> Result<Vec<i64>> {
    Ok(merged_tasks_many(conn, &[stack_id])?
        .remove(&stack_id)
        .unwrap_or_default())
}

pub(crate) fn merged_tasks_many(
    conn: &Connection,
    stack_ids: &[i64],
) -> Result<HashMap<i64, Vec<i64>>> {
    db::by_id(
        conn,
        "SELECT stack_id, task_id FROM stack_merged
         WHERE stack_id IN (SELECT value FROM json_each(?1)) ORDER BY id",
        stack_ids,
        |r| r.get(1),
    )
}

/// Whether the task's layer was in a push of the stack.
pub(crate) fn layer_was_pushed(conn: &Connection, stack_id: i64, task: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM stack_layer l
                        JOIN stack_push p ON p.stack_id = l.stack_id AND p.assembly = l.assembly
                        WHERE l.stack_id = ?1 AND l.task_id = ?2
                          AND p.branches_pushed_at IS NOT NULL)",
        params![stack_id, task],
        |r| r.get(0),
    )?)
}

/// Whether the stack task is done or canceled.
pub fn is_closed(conn: &Connection, stack: &Stack) -> Result<bool> {
    Ok(matches!(
        status::task_status(conn, stack.carrier)?,
        Status::Done | Status::Canceled
    ))
}

fn state_of(conn: &Connection, stack: &Stack) -> Result<&'static str> {
    Ok(match status::task_status(conn, stack.carrier)? {
        Status::Done => "done",
        Status::Canceled => "canceled",
        _ => "open",
    })
}

/// Layer members in position order.
pub(crate) fn layer_members(conn: &Connection, stack_id: i64) -> Result<Vec<i64>> {
    Ok(layer_members_many(conn, &[stack_id])?
        .remove(&stack_id)
        .unwrap_or_default())
}

pub(crate) fn layer_members_many(
    conn: &Connection,
    stack_ids: &[i64],
) -> Result<HashMap<i64, Vec<i64>>> {
    db::by_id(
        conn,
        "SELECT stack_id, task_id FROM stack_member
         WHERE stack_id IN (SELECT value FROM json_each(?1)) AND position IS NOT NULL
         ORDER BY position",
        stack_ids,
        |r| r.get(1),
    )
}

/// Errors unless the layer positions of the stack are exactly 1..n.
fn check_positions(conn: &Connection, stack_id: i64) -> Result<()> {
    let positions: Vec<i64> = conn
        .prepare(
            "SELECT position FROM stack_member WHERE stack_id = ?1 AND position IS NOT NULL
             ORDER BY position",
        )?
        .query_map(params![stack_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if positions.iter().zip(1_i64..).any(|(p, want)| *p != want) {
        bail!("stack positions are not 1..n ({positions:?}); nothing was changed");
    }
    Ok(())
}

/// Writes `order` as positions 1..n, without tripping the unique index.
pub(crate) fn write_positions(conn: &Connection, stack_id: i64, order: &[i64]) -> Result<()> {
    conn.execute(
        "UPDATE stack_member SET position = position + ?2
         WHERE stack_id = ?1 AND position IS NOT NULL",
        params![stack_id, SHIFT * 4],
    )?;
    for (task, position) in order.iter().zip(1_i64..) {
        conn.execute(
            "UPDATE stack_member SET position = ?2 WHERE stack_id = ?1 AND task_id = ?3",
            params![stack_id, position, task],
        )?;
    }
    check_positions(conn, stack_id)
}

// ---- git: is a member built on another -----------------------------------------------------

/// A member's git facts: where it started and where its branch is now.
#[derive(Debug, Clone)]
pub struct Tip {
    pub task: i64,
    pub branch: Option<String>,
    pub start_sha: Option<String>,
    /// The commit of `refs/heads/<branch>`; `None` when the branch is gone.
    pub tip: Option<String>,
}

impl Tip {
    pub fn load(conn: &Connection, repo: &Path, task: i64) -> Result<Tip> {
        let (branch, start_sha): (Option<String>, Option<String>) = conn.query_row(
            "SELECT branch, start_sha FROM task WHERE id = ?1",
            params![task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let tip = match (&start_sha, &branch) {
            (Some(_), Some(b)) => branch_tip(repo, b)?,
            _ => None,
        };
        Ok(Tip {
            task,
            branch,
            start_sha,
            tip,
        })
    }

    fn started(&self) -> bool {
        self.start_sha.is_some()
    }

    fn tip(&self) -> Result<&str> {
        self.tip.as_deref().with_context(|| {
            let b = self.branch.as_deref().unwrap_or("(none recorded)");
            format!(
                "T-{} started, but its branch {b} no longer exists, so sr cannot tell what is \
                 built on it; take T-{} out of the stack first, or restore the branch",
                self.task, self.task
            )
        })
    }
}

/// Runs git, returning its exit code (0 or 1 for the questions asked here) and stdout; any
/// other exit is an error.
fn git_answer(repo: &Path, args: &[&str]) -> Result<(i32, String)> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    match out.status.code() {
        Some(c @ (0 | 1)) => Ok((c, String::from_utf8_lossy(&out.stdout).trim().to_owned())),
        _ => bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            repo.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

pub(crate) fn branch_tip(repo: &Path, branch: &str) -> Result<Option<String>> {
    let rev = format!("refs/heads/{branch}^{{commit}}");
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options", &rev])
        .output()
        .context("running git rev-parse")?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|s| !s.is_empty()))
}

fn is_ancestor(repo: &Path, ancestor: &str, of: &str) -> Result<bool> {
    Ok(git_answer(
        repo,
        &[
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            ancestor,
            of,
        ],
    )?
    .0 == 0)
}

/// The local trunk refs that exist, which never count as a member's own work.
pub fn trunk_refs(repo: &Path, trunk: &str) -> Vec<String> {
    [
        format!("refs/remotes/origin/{trunk}"),
        format!("refs/heads/{trunk}"),
    ]
    .into_iter()
    .filter(|r| crate::git::ref_exists(repo, r))
    .collect()
}

/// Whether `later`'s branch contains a commit of `member`'s own range (`start_sha..tip`, minus
/// anything on the trunk). A common ancestor of the two tips that is on neither the member's
/// start nor the trunk is such a commit. A task that has not started has an empty range and
/// builds on nothing; a started task whose branch is gone is an error, not a guess.
pub fn built_on(repo: &Path, later: &Tip, member: &Tip, trunk_refs: &[String]) -> Result<bool> {
    built_on_except(repo, later, member, trunk_refs, &[])
}

/// [`built_on`], where a shared commit that is contained in one of `recorded` (the assembled
/// commits either task started from or had merged in) is not the member's own work.
pub fn built_on_except(
    repo: &Path,
    later: &Tip,
    member: &Tip,
    trunk_refs: &[String],
    recorded: &[String],
) -> Result<bool> {
    let (Some(start), true) = (&member.start_sha, later.started()) else {
        return Ok(false);
    };
    let (later_tip, member_tip) = (later.tip()?, member.tip()?);
    let (code, bases) = git_answer(
        repo,
        &[
            "merge-base",
            "--all",
            "--end-of-options",
            later_tip,
            member_tip,
        ],
    )?;
    if code == 1 {
        return Ok(false);
    }
    for base in bases.lines().filter(|l| !l.is_empty()) {
        if is_ancestor(repo, base, start)? {
            continue;
        }
        let mut assembled = false;
        for r in recorded {
            if is_ancestor(repo, base, r)? {
                assembled = true;
                break;
            }
        }
        if assembled {
            continue;
        }
        let mut on_trunk = false;
        for t in trunk_refs {
            if is_ancestor(repo, base, t)? {
                on_trunk = true;
                break;
            }
        }
        if !on_trunk {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuses an `order` (bottom to top) in which a task sits below a task it is built on, for the
/// pairs that involve a task in `involved`.
fn check_order(
    repo: &Path,
    refs: &[String],
    order: &[Tip],
    involved: &HashSet<i64>,
    name: &str,
) -> Result<()> {
    for (i, lower) in order.iter().enumerate() {
        for (j, upper) in order.iter().enumerate().skip(i + 1) {
            if !(involved.contains(&lower.task) || involved.contains(&upper.task)) {
                continue;
            }
            if built_on(repo, lower, upper, refs)? {
                bail!(
                    "T-{lo} would sit at position {pl} below T-{up} at position {pu} in stack \
                     {name}, but T-{lo}'s branch is built on T-{up}'s work. Add them in \
                     dependency order (T-{up} first), or move T-{lo} along with it",
                    lo = lower.task,
                    up = upper.task,
                    pl = i + 1,
                    pu = j + 1,
                );
            }
        }
    }
    Ok(())
}

// ---- commands ------------------------------------------------------------------------------

pub(crate) struct Where {
    pub ws: i64,
    pub repo: std::path::PathBuf,
    pub default_base: String,
}

pub(crate) fn locate(ctx: &Ctx, workspace: Option<&str>) -> Result<Where> {
    let ws = app::resolve_workspace(&ctx.conn, workspace)?;
    let (repo, default_base): (String, String) = ctx.conn.query_row(
        "SELECT r.path, r.default_base FROM workspace w JOIN repo r ON r.id = w.repo_id
         WHERE w.id = ?1",
        params![ws],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(Where {
        ws,
        repo: repo.into(),
        default_base,
    })
}

pub(crate) fn refuse_worker(ctx: &Ctx, what: &str) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!(
            "refusing `{what}`: {why}. Stack membership is the Director's; a worker never \
             reorders or empties a stack"
        );
    }
    Ok(())
}

pub(crate) fn require_stack(conn: &Connection, ws: i64, name: &str) -> Result<Stack> {
    find(conn, ws, name)?.with_context(|| {
        format!("no stack {name} in this workspace; create it with `sr stack add {name} T-n...`")
    })
}

/// A design stack's members join by themselves and stay until the stack is pushed or canceled.
fn refuse_design_membership(stack: &Stack, what: &str) -> Result<()> {
    if stack.is_design() {
        bail!(
            "stack {} is a design stack: its tasks join as they finish and its order is the order \
             in which they join, so `{what}` is refused. Cancel a task with `sr task cancel`, or \
             cancel the stack task T-{} to abandon the stack",
            stack.name,
            stack.carrier
        );
    }
    Ok(())
}

/// Refuses a change to the layers of a stack that is closed, or pushed unless it is a design
/// stack, which changes after its push (D-43).
fn require_changeable(conn: &Connection, stack: &Stack, closed_ok: bool, what: &str) -> Result<()> {
    if !stack.is_design() && is_pushed(conn, stack.id)? {
        bail!(
            "stack {} is pushed; layer members are fixed after the push, so `{what}` is refused",
            stack.name
        );
    }
    if !closed_ok && is_closed(conn, stack)? {
        bail!(
            "stack {} is {} (its stack task T-{} is closed); `{what}` is refused",
            stack.name,
            state_of(conn, stack)?,
            stack.carrier
        );
    }
    Ok(())
}

/// The oldest design doc task of the design `task` is linked to, if it links to a design doc.
pub(crate) fn design_root_of(conn: &Connection, task: i64) -> Result<Option<i64>> {
    match crate::design::link_of(conn, task)? {
        Some((_, d)) if d.origin == "doc" => {
            Ok(crate::design::chain(conn, d.task_id)?.first().copied())
        }
        _ => Ok(None),
    }
}

/// Why `task` cannot join `stack`, if it cannot. `stack` is `None` for a stack being created.
fn ineligible(
    conn: &Connection,
    ws: i64,
    name: &str,
    task: i64,
    stack: Option<&Stack>,
) -> Result<Option<String>> {
    let row: Option<(String, bool, i64)> = conn
        .query_row(
            "SELECT kind, legacy, workspace_id FROM task WHERE id = ?1",
            params![task],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((kind, legacy, task_ws)) = row else {
        return Ok(Some(format!("no such task T-{task}")));
    };
    if task_ws != ws {
        return Ok(Some(format!(
            "T-{task} is in another workspace than stack {name}"
        )));
    }
    if !matches!(kind.as_str(), "build" | "debug" | "misc") {
        return Ok(Some(format!(
            "T-{task} is a {kind} task; only build, debug and misc tasks can join a stack"
        )));
    }
    if legacy {
        return Ok(Some(format!(
            "T-{task} was created before the pipeline (legacy) and cannot join a stack"
        )));
    }
    let st = status::task_status(conn, task)?;
    if matches!(st, Status::Done | Status::Canceled) {
        return Ok(Some(format!("T-{task} is {st}")));
    }
    if let Some(other) = stack_of(conn, task)? {
        let way_out = if other.is_design() {
            "a design stack's tasks cannot leave it".to_owned()
        } else {
            format!("`sr stack remove {} T-{task}` first", other.name)
        };
        return Ok(Some(format!(
            "T-{task} is already in stack {} (s{}); {way_out}",
            other.name, other.id
        )));
    }
    let root = design_root_of(conn, task)?;
    match (stack.filter(|s| s.is_design()), root) {
        (Some(s), Some(r)) if s.design_task_id == Some(r) => {}
        (Some(s), _) => {
            return Ok(Some(format!(
                "stack {name} takes only tasks of design T-{}; T-{task} is not one",
                s.design_task_id.unwrap_or_default()
            )));
        }
        (None, Some(r)) if stack.is_none_or(|s| s.kind == Kind::ByHand) => {
            return Ok(Some(format!(
                "T-{task} is linked to design T-{r}, whose tasks join that design's stack by \
                 themselves (`sr task add --design`); a stack made by hand takes none"
            )));
        }
        _ => {}
    }
    Ok(None)
}

pub struct AddArgs<'a> {
    pub name: &'a str,
    pub tasks: &'a [String],
    pub at: Option<usize>,
    pub trunk: Option<&'a str>,
    pub workspace: Option<&'a str>,
}

/// `sr stack add`: creates the stack if the name is new, then adds the tasks.
pub fn add(ctx: &mut Ctx, a: AddArgs) -> Result<()> {
    refuse_worker(ctx, "sr stack add")?;
    let w = locate(ctx, a.workspace)?;
    crate::jj::refuse_stacks_in_workspace(&ctx.conn, w.ws)?;
    validate_name(a.name)?;
    let mut tasks = Vec::new();
    for t in a.tasks {
        let id = store::parse_task_id(t)?;
        if tasks.contains(&id) {
            bail!("T-{id} is listed twice");
        }
        tasks.push(id);
    }
    if tasks.is_empty() {
        bail!("name at least one task to add");
    }
    for t in &tasks {
        crate::feature::guard_owner(ctx, *t, "sr stack add")?;
    }
    let existing = find(&ctx.conn, w.ws, a.name)?;
    if existing.as_ref().is_some_and(Stack::is_design) && a.at.is_some() {
        bail!(
            "stack {} is a design stack: its order is the order its tasks join, so --at is refused",
            a.name
        );
    }
    let (members, trunk) = match &existing {
        Some(s) => {
            if a.trunk.is_some() {
                bail!(
                    "stack {} exists with trunk {}; --trunk applies only when a stack is created",
                    s.name,
                    s.trunk
                );
            }
            require_changeable(&ctx.conn, s, false, "sr stack add")?;
            (layer_members(&ctx.conn, s.id)?, s.trunk.clone())
        }
        None => {
            let trunk = a
                .trunk
                .map_or_else(|| w.default_base.clone(), str::to_owned);
            flow::check_base_name(&w.repo, &trunk)?;
            (Vec::new(), trunk)
        }
    };
    let at = match a.at {
        Some(k) if (1..=members.len() + 1).contains(&k) => k,
        Some(k) => bail!(
            "--at {k} is out of range: stack {} has {} member(s), so 1 to {} is valid",
            a.name,
            members.len(),
            members.len() + 1
        ),
        None => members.len() + 1,
    };
    for t in &tasks {
        if let Some(why) = ineligible(&ctx.conn, w.ws, a.name, *t, existing.as_ref())? {
            bail!("{why}; nothing was added");
        }
    }

    let mut order = members.clone();
    order.splice(at - 1..at - 1, tasks.iter().copied());
    let tips = order
        .iter()
        .map(|t| Tip::load(&ctx.conn, &w.repo, *t))
        .collect::<Result<Vec<_>>>()?;
    let refs = trunk_refs(&w.repo, &trunk);
    let involved: HashSet<i64> = tasks.iter().copied().collect();
    if !existing.as_ref().is_some_and(Stack::is_design) {
        check_order(&w.repo, &refs, &tips, &involved, a.name)?;
    }

    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (stack, created) = match (existing, find(&tx, w.ws, a.name)?) {
        (None, None) => {
            let title = format!("Stack {}", a.name);
            tx.execute(
                "INSERT INTO task(workspace_id, title, kind, brief, round_rules)
                 VALUES (?1, ?2, 'stack', '', 'cap')",
                params![w.ws, title],
            )?;
            let carrier = tx.last_insert_rowid();
            store::add_event(
                &tx,
                carrier,
                None,
                "created",
                "coordinator",
                Some(&title),
                None,
            )?;
            tx.execute(
                "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id, kind)
                 VALUES (?1, ?2, ?3, ?4, 'by_hand')",
                params![w.ws, a.name, trunk, carrier],
            )?;
            let id = tx.last_insert_rowid();
            store::add_event(
                &tx,
                carrier,
                None,
                "stack_created",
                "coordinator",
                Some(&format!("stack {} (s{id}), trunk {trunk}", a.name)),
                None,
            )?;
            let s = Stack {
                id,
                workspace_id: w.ws,
                name: a.name.to_owned(),
                trunk: trunk.clone(),
                carrier,
                kind: Kind::ByHand,
                design_task_id: None,
            };
            (s, true)
        }
        (Some(before), Some(now)) if before.id == now.id => (now, false),
        _ => bail!(
            "stack {} was created or changed while sr was checking; rerun the command",
            a.name
        ),
    };
    if !created {
        if layer_members(&tx, stack.id)? != members || is_pushed(&tx, stack.id)? {
            bail!(
                "stack {} changed while sr was checking; rerun the command",
                stack.name
            );
        }
        for t in &tasks {
            if let Some(why) = ineligible(&tx, w.ws, a.name, *t, Some(&stack))? {
                bail!("{why}; nothing was added");
            }
        }
    } else {
        for t in &tasks {
            if let Some(why) = ineligible(&tx, w.ws, a.name, *t, None)? {
                bail!("{why}; nothing was added");
            }
        }
    }
    insert_members(&tx, &stack, &order, &tasks, at)?;
    if created {
        // The new stack task takes its members' goal, when they all share one.
        let goals = tasks
            .iter()
            .map(|t| crate::goal::goal_of(&tx, *t))
            .collect::<Result<HashSet<_>>>()?;
        if let [shared] = goals.into_iter().collect::<Vec<_>>()[..] {
            crate::goal::inherit(&tx, stack.carrier, shared)?;
        }
    }
    tx.commit()?;

    if created {
        decisions::record_chat(&ctx.conn, stack.carrier, "stack add");
        outln!(
            "stack {} (s{}), stack task T-{}",
            stack.name,
            stack.id,
            stack.carrier
        );
    }
    for (offset, t) in tasks.iter().enumerate() {
        outln!(
            "T-{t}  position {}  stack {} (s{})",
            at + offset,
            stack.name,
            stack.id
        );
    }
    Ok(())
}

/// Inserts `added` (already in `order`, the final order) and records the events.
fn insert_members(
    conn: &Connection,
    stack: &Stack,
    order: &[i64],
    added: &[i64],
    at: usize,
) -> Result<()> {
    for (i, t) in added.iter().enumerate() {
        conn.execute(
            "INSERT INTO stack_member(stack_id, task_id, position) VALUES (?1, ?2, ?3)",
            params![stack.id, t, SHIFT * 2 + i as i64],
        )?;
    }
    write_positions(conn, stack.id, order)?;
    for (i, t) in added.iter().enumerate() {
        let position = at + i;
        store::add_event(
            conn,
            stack.carrier,
            None,
            "stack_member_added",
            "coordinator",
            Some(&format!("T-{t} at position {position}")),
            None,
        )?;
        store::add_event(
            conn,
            *t,
            None,
            "stack_joined",
            "coordinator",
            Some(&format!(
                "stack {} (s{}), position {position}",
                stack.name, stack.id
            )),
            None,
        )?;
    }
    Ok(())
}

/// What `sr task add --stack` checks before it writes anything.
pub fn prepare_task_add(ctx: &Ctx, ws: i64, name: &str, kind: &str) -> Result<Stack> {
    refuse_worker(ctx, "sr task add --stack")?;
    crate::jj::refuse_stacks_in_workspace(&ctx.conn, ws)?;
    if kind == "doc" {
        bail!("a doc task has no branch and cannot join a stack");
    }
    let stack = require_stack(&ctx.conn, ws, name)?;
    require_changeable(&ctx.conn, &stack, false, "sr task add --stack")?;
    Ok(stack)
}

/// Appends the new task `id` as the top member of `stack`, inside `task add`'s transaction;
/// returns its position.
pub fn append_new_task(conn: &Connection, stack: &Stack, id: i64) -> Result<usize> {
    require_changeable(conn, stack, false, "sr task add --stack")?;
    let mut order = layer_members(conn, stack.id)?;
    order.push(id);
    let at = order.len();
    insert_members(conn, stack, &order, &[id], at)?;
    Ok(at)
}

// ---- design stacks: where a design's task goes -------------------------------------------

/// Where `sr task add --design` puts a build or debug task.
pub enum DesignJoin {
    /// An open stack that takes it.
    Existing(Stack),
    /// There is none: create a design stack for the design rooted at `root`.
    Create { root: i64, ws: i64 },
}

/// What a design join did, for the output of `sr task add`.
pub struct Joined {
    pub stack: Stack,
    pub position: usize,
    pub created: bool,
}

fn open_stack_of_design(conn: &Connection, root: i64, repo: i64) -> Result<Option<Stack>> {
    let found: Vec<Stack> = conn
        .prepare(&format!(
            "SELECT {STACK_COLS} FROM stack s JOIN workspace w ON w.id = s.workspace_id
             WHERE s.kind = 'design' AND s.design_task_id = ?1 AND w.repo_id = ?2
             ORDER BY s.id DESC"
        ))?
        .query_map(params![root, repo], stack_from_row)?
        .collect::<rusqlite::Result<_>>()?;
    for s in found {
        if !is_closed(conn, &s)? {
            return Ok(Some(s));
        }
    }
    Ok(None)
}

/// The newest open, unpushed stack from before design stacks that holds a live task of a design
/// in `chain`.
fn open_old_stack_of_design(conn: &Connection, chain: &[i64], repo: i64) -> Result<Option<Stack>> {
    let found: Vec<Stack> = conn
        .prepare(&format!(
            "SELECT {STACK_COLS} FROM stack s JOIN workspace w ON w.id = s.workspace_id
             WHERE s.kind = 'before' AND w.repo_id = ?1 ORDER BY s.id DESC"
        ))?
        .query_map(params![repo], stack_from_row)?
        .collect::<rusqlite::Result<_>>()?;
    for s in found {
        if is_closed(conn, &s)? || is_pushed(conn, s.id)? {
            continue;
        }
        for t in layer_members(conn, s.id)? {
            let live = !matches!(
                status::task_status(conn, t)?,
                Status::Done | Status::Canceled
            );
            let root = design_root_of(conn, t)?;
            if live && root.is_some_and(|r| chain.first() == Some(&r)) {
                return Ok(Some(s));
            }
        }
    }
    Ok(None)
}

fn workspace_path(conn: &Connection, ws: i64) -> Result<String> {
    Ok(conn.query_row(
        "SELECT path FROM workspace WHERE id = ?1",
        params![ws],
        |r| r.get(0),
    )?)
}

/// Decides, before the task is written, which stack a task of the design whose doc task is
/// `design_task` joins. `named` is the task's `--stack`, which may only name that stack.
pub fn plan_design_join(
    conn: &Connection,
    ws: i64,
    design_task: i64,
    named: Option<&str>,
) -> Result<DesignJoin> {
    let repo: i64 = conn.query_row(
        "SELECT repo_id FROM workspace WHERE id = ?1",
        params![ws],
        |r| r.get(0),
    )?;
    crate::jj::refuse_stacks_in_workers(conn, repo)?;
    let chain = crate::design::chain(conn, design_task)?;
    let root = *chain.first().context("a design has a doc task")?;
    let open = open_stack_of_design(conn, root, repo)?;
    if let Some(name) = named {
        let wanted = require_stack(conn, ws, name)?;
        match (&wanted.kind, &open) {
            (Kind::Design, Some(o)) if o.id == wanted.id => {}
            (Kind::Design, _) => bail!(
                "stack {name} is the design stack of another design; a design's task joins its own \
                 stack and takes no other"
            ),
            (Kind::ByHand, _) => bail!(
                "stack {name} was made by hand and takes no design's task; a design's task joins \
                 that design's stack by itself, so leave out --stack"
            ),
            (Kind::Before, Some(o)) => bail!(
                "this design has the open stack {} (s{}); a design's task joins it by itself, so \
                 --stack {name} is refused",
                o.name,
                o.id
            ),
            (Kind::Before, None) => return Ok(DesignJoin::Existing(wanted)),
        }
    }
    let target = match open {
        Some(o) => Some(o),
        None => open_old_stack_of_design(conn, &chain, repo)?,
    };
    match target {
        Some(stack) => {
            if stack.workspace_id != ws {
                let path = workspace_path(conn, stack.workspace_id)?;
                bail!(
                    "this design's stack {} (s{}) is in workspace {path}, and a stack's tasks share \
                     its workspace; rerun with `--workspace {path}`",
                    stack.name,
                    stack.id
                );
            }
            Ok(DesignJoin::Existing(stack))
        }
        None => Ok(DesignJoin::Create { root, ws }),
    }
}

/// The first free name `design-t<root>`, `design-t<root>-2`, ...: a name is never reused in a
/// workspace, even after its stack closed.
fn free_design_name(conn: &Connection, ws: i64, root: i64) -> Result<String> {
    let mut n = 1;
    loop {
        let name = if n == 1 {
            format!("design-t{root}")
        } else {
            format!("design-t{root}-{n}")
        };
        if find(conn, ws, &name)?.is_none() {
            return Ok(name);
        }
        n += 1;
    }
}

/// Puts the new task `id` in the stack `plan` chose, creating it first when there is none. Runs
/// inside `task add`'s transaction, after the task is written.
pub fn apply_design_join(conn: &Connection, plan: DesignJoin, id: i64) -> Result<Joined> {
    match plan {
        DesignJoin::Existing(stack) => {
            let position = append_new_task(conn, &stack, id)?;
            Ok(Joined {
                stack,
                position,
                created: false,
            })
        }
        DesignJoin::Create { root, ws } => {
            let (repo, trunk): (String, String) = conn.query_row(
                "SELECT r.path, r.default_base FROM workspace w JOIN repo r ON r.id = w.repo_id
                 WHERE w.id = ?1",
                params![ws],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            flow::check_base_name(Path::new(&repo), &trunk)?;
            let name = free_design_name(conn, ws, root)?;
            let title = format!("Stack {name}");
            conn.execute(
                "INSERT INTO task(workspace_id, title, kind, brief, round_rules)
                 VALUES (?1, ?2, 'stack', '', 'cap')",
                params![ws, title],
            )?;
            let carrier = conn.last_insert_rowid();
            store::add_event(
                conn,
                carrier,
                None,
                "created",
                "coordinator",
                Some(&title),
                None,
            )?;
            crate::feature::bind_new(conn, carrier, root)?;
            let design = crate::design::link_of(conn, id)?.map_or(root, |(_, d)| d.task_id);
            crate::goal::inherit(conn, carrier, crate::goal::design_goal(conn, design)?)?;
            conn.execute(
                "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id, kind,
                                   design_task_id)
                 VALUES (?1, ?2, ?3, ?4, 'design', ?5)",
                params![ws, name, trunk, carrier, root],
            )?;
            let sid = conn.last_insert_rowid();
            store::add_event(
                conn,
                carrier,
                None,
                "stack_created",
                "coordinator",
                Some(&format!(
                    "design stack {name} (s{sid}) of design T-{root}, trunk {trunk}"
                )),
                None,
            )?;
            let stack = Stack {
                id: sid,
                workspace_id: ws,
                name,
                trunk,
                carrier,
                kind: Kind::Design,
                design_task_id: Some(root),
            };
            let position = append_new_task(conn, &stack, id)?;
            Ok(Joined {
                stack,
                position,
                created: true,
            })
        }
    }
}

/// After `sr task cancel` of a stack task: the stack's open tasks, which now finish as tasks
/// outside a stack do.
pub fn freed_lines(conn: &Connection, carrier: i64) -> Result<Vec<String>> {
    let Some(stack) = of_carrier(conn, carrier)? else {
        return Ok(Vec::new());
    };
    let mut open = Vec::new();
    for t in layer_members(conn, stack.id)? {
        if !matches!(
            status::task_status(conn, t)?,
            Status::Done | Status::Canceled
        ) {
            let holds_others = recorded_bases(conn, t)?
                .iter()
                .any(|b| b.assembly.is_some() || b.how == BaseHow::Merged);
            open.push(if holds_others {
                format!("T-{t} (its branch also holds other tasks' assembled work)")
            } else {
                format!("T-{t}")
            });
        }
    }
    if open.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![format!(
        "freed from stack {}: {}; they finish as tasks outside a stack do",
        stack.name,
        open.join(", ")
    )])
}

/// `sr stack move`.
pub fn move_to(
    ctx: &mut Ctx,
    name: &str,
    task: &str,
    to: usize,
    workspace: Option<&str>,
) -> Result<()> {
    refuse_worker(ctx, "sr stack move")?;
    let w = locate(ctx, workspace)?;
    crate::jj::refuse_stacks_in_workspace(&ctx.conn, w.ws)?;
    let id = store::parse_task_id(task)?;
    let stack = require_stack(&ctx.conn, w.ws, name)?;
    crate::feature::guard_owner(ctx, stack.carrier, "sr stack move")?;
    refuse_design_membership(&stack, "sr stack move")?;
    require_changeable(&ctx.conn, &stack, false, "sr stack move")?;
    let members = layer_members(&ctx.conn, stack.id)?;
    let Some(from) = members.iter().position(|t| *t == id).map(|p| p + 1) else {
        bail!("T-{id} is not a member of stack {name}");
    };
    if !(1..=members.len()).contains(&to) {
        bail!(
            "--to {to} is out of range: stack {name} has {} member(s), so 1 to {} is valid",
            members.len(),
            members.len()
        );
    }
    if from == to {
        bail!("T-{id} is already at position {to}");
    }
    let mut order = members.clone();
    order.remove(from - 1);
    order.insert(to - 1, id);
    let tips = order
        .iter()
        .map(|t| Tip::load(&ctx.conn, &w.repo, *t))
        .collect::<Result<Vec<_>>>()?;
    let refs = trunk_refs(&w.repo, &stack.trunk);
    check_order(&w.repo, &refs, &tips, &HashSet::from([id]), name)?;

    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    if layer_members(&tx, stack.id)? != members || is_pushed(&tx, stack.id)? {
        bail!("stack {name} changed while sr was checking; rerun the command");
    }
    write_positions(&tx, stack.id, &order)?;
    store::add_event(
        &tx,
        stack.carrier,
        None,
        "stack_member_moved",
        "coordinator",
        Some(&format!("T-{id} from position {from} to {to}")),
        None,
    )?;
    tx.commit()?;
    outln!("T-{id}  position {to}  stack {name} (s{})", stack.id);
    Ok(())
}

/// `sr stack remove`.
pub fn remove(ctx: &mut Ctx, name: &str, task: &str, workspace: Option<&str>) -> Result<()> {
    refuse_worker(ctx, "sr stack remove")?;
    let w = locate(ctx, workspace)?;
    let id = store::parse_task_id(task)?;
    let stack = require_stack(&ctx.conn, w.ws, name)?;
    crate::feature::guard_owner(ctx, stack.carrier, "sr stack remove")?;
    refuse_design_membership(&stack, "sr stack remove")?;
    require_changeable(&ctx.conn, &stack, true, "sr stack remove")?;
    let members = layer_members(&ctx.conn, stack.id)?;
    if !members.contains(&id) {
        bail!("T-{id} is not a member of stack {name}");
    }
    let dependents = dependents(&ctx.conn, &w.repo, &stack, id)?;
    if !dependents.is_empty() {
        bail!(
            "{} built on T-{id}'s work, so T-{id} cannot leave stack {name}. Cancel or \
             rebuild them first, or remove them too (the dependents first)",
            if dependents.len() == 1 {
                format!("T-{} is", dependents[0])
            } else {
                format!(
                    "{} are",
                    dependents
                        .iter()
                        .map(|d| format!("T-{d}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        );
    }

    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    remove_in_tx(&tx, &stack, id, &members, false)?;
    tx.commit()?;
    outln!("T-{id} removed from stack {name} (s{})", stack.id);
    Ok(())
}

/// The layer members built on `task`'s work. A closed stack never assembles, and a started
/// member whose branch is gone cannot be checked; both give none, so removing it stays possible.
pub fn dependents(conn: &Connection, repo: &Path, stack: &Stack, task: i64) -> Result<Vec<i64>> {
    let member = Tip::load(conn, repo, task)?;
    let branchless = member.started() && member.tip.is_none();
    if is_closed(conn, stack)? || branchless {
        return Ok(Vec::new());
    }
    let refs = trunk_refs(repo, &stack.trunk);
    let after: Option<i64> = conn.query_row(
        "SELECT base_task_id FROM task WHERE id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    let mut out = Vec::new();
    for other in layer_members(conn, stack.id)?
        .into_iter()
        .filter(|t| *t != task)
    {
        // The member was started after `other`, so what they share is `other`'s work, not the
        // member's; if `other` merged the member's commits too, assembly leaves it out.
        if stack.is_design() && after == Some(other) {
            continue;
        }
        let later = Tip::load(conn, repo, other)?;
        let recorded: Vec<String> = if stack.is_design() {
            recorded_bases(conn, task)?
                .into_iter()
                .chain(recorded_bases(conn, other)?)
                .map(|b| b.commit)
                .collect()
        } else {
            Vec::new()
        };
        if built_on_except(repo, &later, &member, &refs, &recorded)? {
            out.push(other);
        }
    }
    Ok(out)
}

/// Takes `task` out of `stack` inside the caller's IMMEDIATE transaction; writes nothing if the
/// layer order is no longer `seen` or the stack got pushed. `canceled` marks a cancel.
fn remove_in_tx(
    tx: &Connection,
    stack: &Stack,
    task: i64,
    seen: &[i64],
    canceled: bool,
) -> Result<()> {
    if layer_members(tx, stack.id)? != seen || (!stack.is_design() && is_pushed(tx, stack.id)?) {
        bail!(
            "stack {} changed while sr was checking; rerun the command",
            stack.name
        );
    }
    if stack.is_design() && layer_was_pushed(tx, stack.id, task)? {
        bail!(
            "T-{task}'s layer was pushed meanwhile; rerun the command, which now refuses the \
             cancel"
        );
    }
    let was = match seen.iter().position(|t| *t == task) {
        Some(i) => format!("was position {}", i + 1),
        None => "a fix".to_owned(),
    };
    let why = if canceled { ", canceled" } else { "" };
    tx.execute(
        "DELETE FROM stack_member WHERE stack_id = ?1 AND task_id = ?2",
        params![stack.id, task],
    )?;
    let order: Vec<i64> = seen.iter().copied().filter(|t| *t != task).collect();
    write_positions(tx, stack.id, &order)?;
    store::add_event(
        tx,
        stack.carrier,
        None,
        "stack_member_removed",
        "coordinator",
        Some(&format!("T-{task} ({was}{why})")),
        None,
    )?;
    store::add_event(
        tx,
        task,
        None,
        "stack_left",
        "coordinator",
        Some(&format!("stack {} (s{}){why}", stack.name, stack.id)),
        None,
    )?;
    Ok(())
}

/// Why `sr task done` refuses `task`, a member of an open stack.
pub fn done_refusal(conn: &Connection, task: i64, m: &Membership) -> Result<String> {
    let (name, carrier) = (&m.stack.name, m.stack.carrier);
    let way_out = if m.stack.is_design() {
        format!(
            "It closes when all the stack's work is on the trunk and no PR is open, at the next \
             `sr watch --once` or `sr stack show {name}`. Until its layer is pushed, `sr task \
             cancel T-{task}` drops it, and canceling the stack task T-{carrier} abandons the \
             stack (before its push it frees its tasks)."
        )
    } else if m.position.is_some() && !is_pushed(conn, m.stack.id)? {
        format!(
            "To close it on its own, take it out first with `sr stack remove {name} T-{task}`, or \
             cancel the stack task T-{carrier} to abandon the stack."
        )
    } else {
        format!("To abandon the stack, cancel the stack task T-{carrier}.")
    };
    let at = match (m.position, m.fixes) {
        (Some(k), _) => format!("position {k}"),
        (None, Some(t)) => format!("fix of T-{t}"),
        (None, None) => "member".to_owned(),
    };
    Ok(format!(
        "T-{task} is in stack {name} ({at}); a stacked task closes {closes}.\n{way_out}",
        closes = if m.stack.is_design() {
            "with its stack"
        } else {
            "when the stack is pushed"
        }
    ))
}

/// What `sr task cancel` decided about a member of an open stack.
pub struct CancelPlan {
    stack: Stack,
    layers: Vec<i64>,
}

/// Checks that `task`, a member of an open stack, may be canceled: the stack is not pushed and
/// no layer member is built on it. `None` when the task is in no open stack.
pub fn plan_cancel(conn: &Connection, task: i64) -> Result<Option<CancelPlan>> {
    let Some(m) = open_membership(conn, task)? else {
        return Ok(None);
    };
    let (name, carrier) = (&m.stack.name, m.stack.carrier);
    if m.stack.is_design() {
        if layer_was_pushed(conn, m.stack.id, task)? {
            bail!(
                "T-{task}'s layer is in a push of stack {name}, so its PR is open or merged; \
                 undoing it is a new task. Cancel the stack task T-{carrier} to abandon the \
                 stack"
            );
        }
    } else if is_pushed(conn, m.stack.id)? {
        bail!(
            "stack {name} is pushed; layer members are fixed after the push. Cancel the stack \
             task T-{carrier} to abandon the stack"
        );
    }
    let fixes: Vec<String> = conn
        .prepare("SELECT task_id FROM stack_member WHERE fixes_task_id = ?1 ORDER BY seq")?
        .query_map(params![task], |r| r.get::<_, i64>(0))?
        .map(|r| r.map(|t| format!("T-{t}")))
        .collect::<rusqlite::Result<_>>()?;
    if !fixes.is_empty() {
        bail!(
            "{} fix{} T-{task} in stack {name}; cancel {} first, or cancel the stack task \
             T-{carrier}",
            fixes.join(", "),
            if fixes.len() == 1 { "es" } else { "" },
            if fixes.len() == 1 { "it" } else { "them" },
        );
    }
    let repo: String = conn.query_row(
        "SELECT r.path FROM task t JOIN workspace w ON w.id = t.workspace_id
         JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    // Read before the git checks, so a member added meanwhile fails the transaction's re-check.
    let layers = layer_members(conn, m.stack.id)?;
    let deps = if m.position.is_some() {
        dependents(conn, Path::new(&repo), &m.stack, task)?
    } else {
        Vec::new()
    };
    if !deps.is_empty() {
        let list = deps
            .iter()
            .map(|d| format!("T-{d}"))
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "{list} {} built on T-{task}'s work in stack {name}, so T-{task} cannot be canceled \
             while they are in it. Cancel them first, top down, or cancel the stack task \
             T-{carrier} to abandon the stack",
            if deps.len() == 1 { "is" } else { "are" },
        );
    }
    Ok(Some(CancelPlan {
        layers,
        stack: m.stack,
    }))
}

/// Writes the `canceled` event for `task` and takes it out of its stack, in one transaction
/// that re-checks the layer order and the pushed state first.
pub fn cancel_member(
    conn: &mut Connection,
    plan: &CancelPlan,
    task: i64,
    detail: Option<&str>,
    replaced: Option<&crate::goal::Replacement>,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    remove_in_tx(&tx, &plan.stack, task, &plan.layers, true)?;
    store::add_event(&tx, task, None, "canceled", "coordinator", detail, None)?;
    if let Some(r) = replaced {
        crate::goal::write_replacement(&tx, r)?;
    }
    tx.commit()?;
    Ok(())
}

/// What canceling the stack task of a pushed design stack did to the stack's members.
pub struct CanceledAfterPush {
    /// Members whose PR was merged: their work is on the trunk.
    pub done: Vec<i64>,
    /// Members whose layers were in a push and whose PRs are still open: canceled with the stack.
    pub canceled: Vec<i64>,
    /// Every recorded PR of the stack that is not recorded merged; sr never closes them.
    pub open_prs: Vec<i64>,
}

/// Cancels the stack task `carrier` of a pushed design stack. Members with a merged PR are
/// recorded done and the other members that were in a push are canceled with it, since their
/// work is in open PRs on sr's branches; members never pushed are left to finish alone. One
/// transaction; no GitHub call.
pub fn cancel_design_after_push(
    conn: &mut Connection,
    stack: &Stack,
    detail: Option<&str>,
    replaced: Option<&crate::goal::Replacement>,
) -> Result<CanceledAfterPush> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    store::add_event(
        &tx,
        stack.carrier,
        None,
        "canceled",
        "coordinator",
        detail,
        None,
    )?;
    if let Some(r) = replaced {
        crate::goal::write_replacement(&tx, r)?;
    }
    let mut out = CanceledAfterPush {
        done: Vec::new(),
        canceled: Vec::new(),
        open_prs: Vec::new(),
    };
    for t in layer_members(&tx, stack.id)? {
        if matches!(
            status::task_status(&tx, t)?,
            Status::Done | Status::Canceled
        ) {
            continue;
        }
        if let Some((pr, _)) = merged_pr(&tx, stack.id, t)? {
            store::add_event(
                &tx,
                t,
                None,
                "done",
                "coordinator",
                Some(&format!(
                    "stack {} canceled; its PR #{pr} merged and its work is on the trunk",
                    stack.name
                )),
                None,
            )?;
            out.done.push(t);
        } else if layer_was_pushed(&tx, stack.id, t)? {
            store::add_event(
                &tx,
                t,
                None,
                "canceled",
                "coordinator",
                Some(&format!(
                    "stack {} canceled; its work is in open PRs, which sr leaves to the user",
                    stack.name
                )),
                None,
            )?;
            out.canceled.push(t);
        }
    }
    let merged: HashSet<i64> = {
        let mut stmt = tx.prepare("SELECT pr_number FROM stack_merged WHERE stack_id = ?1")?;
        let rows = stmt.query_map(params![stack.id], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut seen = HashSet::new();
    for pr in crate::push::all_recorded_prs(&tx, stack.id)? {
        if !merged.contains(&pr) && seen.insert(pr) {
            out.open_prs.push(pr);
        }
    }
    tx.commit()?;
    Ok(out)
}

// ---- send-back -----------------------------------------------------------------------------

const MAX_NOTE_BYTES: usize = crate::pipeline::MAX_REPORT_BYTES;

/// A send-back's note or report: non-blank and at most 64 KiB.
pub(crate) fn check_text(text: &str, what: &str) -> Result<()> {
    if text.trim().is_empty() {
        bail!("the {what} is empty");
    }
    if text.len() > MAX_NOTE_BYTES {
        bail!(
            "the {what} is {} bytes; the limit is {MAX_NOTE_BYTES}",
            text.len()
        );
    }
    Ok(())
}

fn read_note(path: &Path) -> Result<String> {
    read_text(path, "note")
}

/// A UTF-8 regular file of 1 byte to 64 KiB, non-blank; `what` names it in errors.
pub(crate) fn read_text(path: &Path, what: &str) -> Result<String> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() > MAX_NOTE_BYTES as u64 {
        bail!(
            "the {what} is {} bytes; the limit is {MAX_NOTE_BYTES}",
            meta.len()
        );
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!("the {what} {} is not valid UTF-8", path.display()))?;
    check_text(&text, what)?;
    Ok(text)
}

/// `sr stack send-back`.
pub fn send_back_cmd(
    ctx: &mut Ctx,
    name: &str,
    task: &str,
    file: &Path,
    agent: &str,
    workspace: Option<&str>,
) -> Result<()> {
    refuse_worker(ctx, "sr stack send-back")?;
    let w = locate(ctx, workspace)?;
    crate::jj::refuse_stacks_in_workspace(&ctx.conn, w.ws)?;
    let id = store::parse_task_id(task)?;
    let stack = require_stack(&ctx.conn, w.ws, name)?;
    require_changeable(&ctx.conn, &stack, false, "sr stack send-back")?;
    let note = read_note(file)?;
    let report = match assemble::stop_report_for(&ctx.conn, &stack, id)? {
        Some(stop) => Some(stop),
        None => gate_report(&ctx.conn, &stack)?,
    };
    send_back(ctx, &stack, id, &note, report.as_deref(), agent, None)
}

/// The gate report, while the stack task is at `gate_failed`.
fn gate_report(conn: &Connection, stack: &Stack) -> Result<Option<String>> {
    let facts = crate::pipeline::load(conn, stack.carrier)?;
    if crate::pipeline::derive_stage(&facts) != Some(crate::pipeline::Stage::GateFailed) {
        return Ok(None);
    }
    crate::gate::failure_report(conn, stack)
}

/// Sends `task`, a build or debug member of `stack` at `awaiting_assembly`, back to its builder
/// with `note`; `report` (gate or assembly output) is shown above it. Checks run before writes.
pub fn send_back(
    ctx: &mut Ctx,
    stack: &Stack,
    task: i64,
    note: &str,
    report: Option<&str>,
    agent: &str,
    merging: Option<&str>,
) -> Result<()> {
    ctx.ingest();
    check_text(note, "note")?;
    if let Some(r) = report {
        check_text(r, "report")?;
    }
    require_changeable(&ctx.conn, stack, false, "sr stack send-back")?;
    let Some(m) = membership(&ctx.conn, task)?.filter(|m| m.stack.id == stack.id) else {
        bail!("T-{task} is not a member of stack {}", stack.name);
    };
    if let Some((pr, _)) = merged_pr(&ctx.conn, stack.id, task)? {
        bail!(
            "T-{task}'s PR #{pr} is merged; a fix to merged work is a new task (`sr task add`), \
             so nothing is sent back"
        );
    }
    refuse_unfinished_push(&ctx.conn, stack)?;
    let t = flow::load_task(&ctx.conn, task)?;
    if t.kind == "misc" {
        bail!(
            "T-{task} is a misc task; send-back uses the builder fix round of build and debug \
             tasks"
        );
    }
    if let Some(moved) = flow::check_ready_head(&ctx.conn, task)? {
        bail!(
            "T-{task}: {moved}; it goes back to review, so nothing is sent back. Run \
             `sr task advance T-{task}`"
        );
    }
    let facts = crate::pipeline::load(&ctx.conn, task)?;
    let stage = crate::pipeline::derive_stage(&facts);
    let st = status::task_status(&ctx.conn, task)?;
    if stage != Some(crate::pipeline::Stage::AwaitingAssembly) || st != Status::Ready {
        bail!(
            "T-{task} is at stage {} (status {st}); only a member at awaiting_assembly can be \
             sent back. `sr task show T-{task}` says what it waits for",
            stage.map_or("-", |s| s.as_str())
        );
    }
    crate::bind::guard_task(ctx, &t)?;
    let started = flow::start_builder(
        ctx,
        &t,
        &facts,
        agent,
        Some(&flow::FollowUp::SendBack {
            stack: &stack.name,
            position: m.position,
            note,
            report,
            merging,
        }),
        &Default::default(),
    )?;
    let at = m
        .position
        .map_or_else(|| m.place(), |k| format!("position {k}"));
    record_send_back(&mut ctx.conn, stack, task, &started, note, report, &at).with_context(|| {
        format!(
            "the builder was started ({}), but recording the send-back failed; it has the note \
             in its spec",
            started.dispatch_id
        )
    })
}

fn record_send_back(
    conn: &mut Connection,
    stack: &Stack,
    task: i64,
    started: &flow::BuilderStart,
    note: &str,
    report: Option<&str>,
    at: &str,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO stack_send_back(stack_id, task_id, attempt_id, note, report)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![stack.id, task, started.attempt_id, note, report],
    )?;
    store::add_event(
        &tx,
        task,
        Some(started.attempt_id),
        "findings_sent",
        "sr",
        Some(&format!(
            "stack send-back note sent to {} via {}",
            started.dispatch_id, started.how
        )),
        None,
    )?;
    store::add_event(
        &tx,
        task,
        Some(started.attempt_id),
        "stack_send_back",
        "coordinator",
        Some(&format!(
            "stack {}, sent to {} via {}",
            stack.name, started.dispatch_id, started.how
        )),
        None,
    )?;
    store::add_event(
        &tx,
        stack.carrier,
        None,
        "stack_send_back",
        "coordinator",
        Some(&format!("T-{task} at {at}")),
        None,
    )?;
    tx.commit()?;
    Ok(())
}

// ---- list and show -------------------------------------------------------------------------

#[derive(Serialize)]
struct ListRow {
    id: i64,
    name: String,
    /// `before`, `by_hand` or `design`.
    kind: &'static str,
    /// The design doc task of a design stack.
    design: Option<String>,
    workspace: String,
    stack_task: String,
    trunk: String,
    members: i64,
    state: &'static str,
}

/// `sr stack list`.
pub fn list(ctx: &mut Ctx, workspace: Option<&str>, all: bool, json: bool) -> Result<()> {
    let ws = if all {
        None
    } else {
        Some(app::list_scope(&ctx.conn, workspace)?)
    };
    let stacks: Vec<(Stack, String, i64)> = ctx
        .conn
        .prepare(&format!(
            "SELECT {STACK_COLS}, w.path,
                    (SELECT count(*) FROM stack_member m WHERE m.stack_id = s.id)
             FROM stack s JOIN workspace w ON w.id = s.workspace_id
             WHERE ?1 IS NULL OR s.workspace_id IN (SELECT value FROM json_each(?1)) ORDER BY s.id"
        ))?
        .query_map(params![ws], |r| {
            Ok((stack_from_row(r)?, r.get(7)?, r.get(8)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let rows = stacks
        .into_iter()
        .map(|(s, workspace, members)| {
            Ok(ListRow {
                state: state_of(&ctx.conn, &s)?,
                id: s.id,
                kind: s.kind.as_str(),
                design: s.design_task_id.map(|t| format!("T-{t}")),
                name: s.name,
                workspace,
                stack_task: format!("T-{}", s.carrier),
                trunk: s.trunk,
                members,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if json {
        outln!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        outln!("no stacks");
        return Ok(());
    }
    outln!(
        "{:<5} {:<24} {:<7} {:<16} {:<8} {:<9} {:<7}{}",
        "ID",
        "NAME",
        "TASK",
        "TRUNK",
        "MEMBERS",
        "STATE",
        "DESIGN",
        if all { " WORKSPACE" } else { "" }
    );
    for r in rows {
        outln!(
            "{:<5} {:<24} {:<7} {:<16} {:<8} {:<9} {:<7}{}",
            format!("s{}", r.id),
            r.name,
            r.stack_task,
            r.trunk,
            r.members,
            r.state,
            r.design.as_deref().unwrap_or("-"),
            if all {
                format!(" {}", r.workspace)
            } else {
                String::new()
            }
        );
    }
    Ok(())
}

#[derive(Serialize)]
struct FixJson {
    task: String,
    seq: i64,
    title: String,
    status: Status,
    stage: Option<&'static str>,
    branch: Option<String>,
    tip: Option<String>,
}

#[derive(Serialize)]
struct MemberJson {
    position: i64,
    task: String,
    title: String,
    kind: String,
    status: Status,
    stage: Option<&'static str>,
    branch: Option<String>,
    base: Option<String>,
    base_kind: Option<String>,
    after: Option<String>,
    /// `None` until the task has started.
    base_is_predecessor: Option<bool>,
    tip: Option<String>,
    layer_branch: String,
    /// The layer's PR, once the stack is pushed.
    pr_number: Option<i64>,
    pr_url: Option<String>,
    fixes: Vec<FixJson>,
    /// A design stack's member: `joined`, `ready_to_join` or `not_finished`.
    join: Option<&'static str>,
}

#[derive(Serialize)]
struct ShowJson {
    id: i64,
    name: String,
    kind: &'static str,
    /// The design doc task of a design stack.
    design: Option<String>,
    workspace: String,
    trunk: String,
    stack_task: String,
    state: &'static str,
    assembled: bool,
    /// The latest complete assembly; `None` until one completes.
    assembly: Option<assemble::AssemblyJson>,
    pushed: bool,
    /// The assembly of the latest push, and the GitHub stack it made; from the database.
    pushed_assembly: Option<i64>,
    gh_stack_number: Option<i64>,
    /// `ready`, `draft` or `none` (a repo that refuses drafts) for the latest complete push.
    pr_mode: Option<String>,
    /// Why the stack's ready PRs need attention, from the database alone.
    ready_flag: Option<String>,
    members: Vec<MemberJson>,
}

struct Row {
    task: i64,
    title: String,
    kind: String,
    branch: Option<String>,
    start_sha: Option<String>,
    base: String,
    base_kind: String,
    base_task_id: Option<i64>,
}

fn load_row(conn: &Connection, task: i64) -> Result<Row> {
    Ok(conn.query_row(
        "SELECT title, kind, branch, start_sha, coalesce(base, ''), base_kind, base_task_id
         FROM task WHERE id = ?1",
        params![task],
        |r| {
            Ok(Row {
                task,
                title: r.get(0)?,
                kind: r.get(1)?,
                branch: r.get(2)?,
                start_sha: r.get(3)?,
                base: r.get(4)?,
                base_kind: r.get(5)?,
                base_task_id: r.get(6)?,
            })
        },
    )?)
}

/// `sr stack show`.
pub fn show(ctx: &mut Ctx, name: &str, workspace: Option<&str>, json: bool) -> Result<()> {
    let w = locate(ctx, workspace)?;
    let stack = require_stack(&ctx.conn, w.ws, name)?;
    let ws_path: String = ctx.conn.query_row(
        "SELECT path FROM workspace WHERE id = ?1",
        params![stack.workspace_id],
        |r| r.get(0),
    )?;
    match assemble::resolve_pending(&mut ctx.conn, &w.repo, &stack) {
        Ok(assemble::Pending::Nothing) => {}
        Ok(assemble::Pending::Adopted(n)) => errln!(
            "sr: assembly {n} of stack {name} was interrupted; sr finished it with the shas it              had recorded"
        ),
        Ok(assemble::Pending::Abandoned(text)) => errln!("sr: warning: {text}"),
        Err(e) => {
            errln!("sr: warning: a pending assembly of stack {name} could not be resolved: {e:#}")
        }
    }
    // Only the coordinator reads GitHub, and only here and in `sr watch --once` may a landed
    // design stack close.
    if stack.is_design()
        && !json
        && flow::worker_context(&ctx.conn)?.is_none()
        && is_pushed(&ctx.conn, stack.id)?
        && !is_closed(&ctx.conn, &stack)?
    {
        match crate::stack_cleanup::close_if_landed(ctx, &w.repo, &stack) {
            Ok(crate::stack_cleanup::Closing::Waiting(why)) => {
                errln!("sr: note: stack {name} stays open: {why}")
            }
            Ok(crate::stack_cleanup::Closing::NeedsUser(why)) => {
                errln!("sr: attention: stack {name} needs you: {why}")
            }
            Ok(_) => {}
            Err(e) => errln!("sr: warning: could not check whether stack {name} landed: {e:#}"),
        }
    }
    let state = state_of(&ctx.conn, &stack)?;
    let complete = assemble::latest_complete(&ctx.conn, stack.id)?;
    let assembled = complete.is_some();
    let pushed = is_pushed(&ctx.conn, stack.id)?;
    let layers = layer_members(&ctx.conn, stack.id)?;
    let push_rows = crate::push::push_rows(&ctx.conn, stack.id)?;
    let last_push = push_rows.iter().rev().find(|r| r.pushed_at.is_some());
    let design_facts = if stack.is_design() {
        crate::gate::load_facts(&ctx.conn, stack.carrier)?.design
    } else {
        None
    };
    let merged_tasks = merged_tasks(&ctx.conn, stack.id)?;
    let pr_of_task = if stack.is_design() {
        crate::push::recorded_prs_by_task(&ctx.conn, &stack)?
    } else {
        std::collections::BTreeMap::new()
    };
    let mut members = Vec::new();
    for (i, task) in layers.iter().enumerate() {
        let position = i as i64 + 1;
        let row = load_row(&ctx.conn, *task)?;
        let join = stack.is_design().then(|| match &design_facts {
            _ if merged_tasks.contains(task) => "merged",
            Some(d) if d.passed.contains(task) => "ready_to_join",
            Some(d) if d.unjoined.iter().any(|(t, _)| t == task) => "not_finished",
            _ if complete
                .as_ref()
                .is_some_and(|c| c.layers.iter().any(|l| l.task == *task)) =>
            {
                "joined"
            }
            _ => "not_finished",
        });
        let predecessor = i.checked_sub(1).map(|p| layers[p]);
        let started = row.start_sha.is_some();
        let base_is_predecessor = started.then(|| match predecessor {
            Some(p) => row.base_kind == "local" && row.base_task_id == Some(p),
            None => row.base_kind == "remote" && row.base == stack.trunk,
        });
        let pr_number = if stack.is_design() {
            pr_of_task.get(task).copied()
        } else {
            last_push
                .and_then(|r| r.prs.as_ref())
                .and_then(|p| p.get(i))
                .copied()
                .flatten()
        };
        let pr_url: Option<String> = ctx.conn.query_row(
            "SELECT pr_url FROM task WHERE id = ?1",
            params![task],
            |r| r.get(0),
        )?;
        let pr_url =
            pr_url.filter(|u| pr_number.is_some_and(|n| u.ends_with(&format!("/pull/{n}"))));
        let facts = status::load_facts(&ctx.conn, *task)?;
        let tip = row
            .branch
            .as_deref()
            .map(|b| branch_tip(&w.repo, b))
            .transpose()?
            .flatten();
        let mut fixes = Vec::new();
        let fix_rows: Vec<(i64, i64)> = ctx
            .conn
            .prepare("SELECT task_id, seq FROM stack_member WHERE fixes_task_id = ?1 ORDER BY seq")?
            .query_map(params![task], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (fix, seq) in fix_rows {
            let fr = load_row(&ctx.conn, fix)?;
            let ff = status::load_facts(&ctx.conn, fix)?;
            fixes.push(FixJson {
                task: format!("T-{fix}"),
                seq,
                title: fr.title,
                status: status::derive(&ff),
                stage: ff.stage.map(|s| s.as_str()),
                tip: fr
                    .branch
                    .as_deref()
                    .map(|b| branch_tip(&w.repo, b))
                    .transpose()?
                    .flatten(),
                branch: fr.branch,
            });
        }
        members.push(MemberJson {
            position,
            task: format!("T-{}", row.task),
            title: row.title,
            kind: row.kind,
            status: status::derive(&facts),
            stage: facts.stage.map(|s| s.as_str()),
            branch: row.branch,
            base: started.then(|| row.base.clone()),
            base_kind: started.then(|| row.base_kind.clone()),
            after: row.base_task_id.map(|t| format!("T-{t}")),
            base_is_predecessor,
            tip,
            layer_branch: complete
                .as_ref()
                .and_then(|c| c.layers.iter().find(|l| l.task == *task))
                .map_or_else(
                    || layer_branch(stack.id, &stack.name, position, *task),
                    |l| l.branch.clone(),
                ),
            pr_number,
            pr_url,
            fixes,
            join,
        });
    }
    let doc = ShowJson {
        id: stack.id,
        name: stack.name.clone(),
        kind: stack.kind.as_str(),
        design: stack.design_task_id.map(|t| format!("T-{t}")),
        workspace: ws_path,
        trunk: stack.trunk.clone(),
        stack_task: format!("T-{}", stack.carrier),
        state,
        assembled,
        assembly: complete.as_ref().map(assemble::AssemblyJson::from),
        pushed,
        pushed_assembly: last_push.map(|r| r.assembly),
        gh_stack_number: last_push.and_then(|r| r.gh_stack),
        pr_mode: last_push.and_then(|r| r.pr_mode.clone()),
        ready_flag: crate::ready::flag_reason(&ctx.conn, &stack)?,
        members,
    };
    if json {
        outln!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(());
    }
    let assembled = match &complete {
        Some(c) => format!("yes (assembly {}, top {})", c.n, assemble::short(c.top())),
        None => "no".to_owned(),
    };
    outln!(
        "{}  s{}  trunk {}  stack task {}  state {}  assembled: {assembled}",
        doc.name,
        doc.id,
        doc.trunk,
        doc.stack_task,
        doc.state,
    );
    if let Some(d) = &doc.design {
        outln!(
            "design stack of {d}: its tasks join as they finish (`sr task advance {}`)",
            doc.stack_task
        );
    }
    if let Some(a) = doc.pushed_assembly {
        outln!(
            "pushed: assembly {a}, GitHub stack {}{}",
            doc.gh_stack_number
                .map_or_else(|| "none".to_owned(), |n| format!("#{n}")),
            doc.pr_mode
                .as_deref()
                .map_or_else(String::new, |m| format!(", PRs: {m}"))
        );
    }
    if stack.is_design() {
        for r in crate::ready::rows_for_show(&ctx.conn, stack.id)? {
            outln!("{r}");
        }
    }
    if let Some(why) = &doc.ready_flag {
        outln!("needs attention: {why}");
    }
    if doc.members.is_empty() {
        outln!(
            "no members; add tasks with `sr stack add {} T-n...`",
            doc.name
        );
    }
    for m in &doc.members {
        let base = match (&m.base, m.base_kind.as_deref(), &m.after) {
            (_, _, Some(after)) => format!("after {after}"),
            (Some(b), Some(kind), None) => format!("{b} ({kind})"),
            _ => "-".to_owned(),
        };
        let flag = if m.base_is_predecessor == Some(false) {
            "  base is not the predecessor"
        } else {
            ""
        };
        let flag = match m.join {
            Some(j) => format!("{flag}  {j}"),
            None => flag.to_owned(),
        };
        outln!(
            "{:>2} {:<6} {:<15} {:<20} {:<12} {:<22} {:<9} {}{}",
            m.position,
            m.task,
            m.status.as_str(),
            m.stage.unwrap_or("-"),
            m.branch.as_deref().unwrap_or("-"),
            base,
            m.tip.as_deref().map_or_else(
                || "-".to_owned(),
                |t| format!("tip {}", &t[..t.len().min(7)])
            ),
            m.layer_branch,
            flag
        );
        if let Some(n) = m.pr_number {
            outln!(
                "     PR #{n}{}",
                m.pr_url
                    .as_deref()
                    .map_or_else(String::new, |u| format!(" {u}"))
            );
        }
        for f in &m.fixes {
            outln!(
                "     fix {} (#{})  {}  {}",
                f.task,
                f.seq,
                f.status.as_str(),
                f.stage.unwrap_or("-")
            );
        }
    }
    Ok(())
}

// ---- default base at `sr task start` --------------------------------------------------------

/// What a stack's layer member starts from when no base flag is given.
pub enum StartDefault {
    /// Position 1 of a stack from before design stacks, or a design stack with no assembly yet:
    /// the stack's trunk.
    Trunk { stack: String, trunk: String },
    /// Later positions of a stack from before design stacks: after the member below.
    After { stack: String, pred: i64 },
    /// A design stack's member: the top of the latest complete assembly.
    Assembled {
        stack: String,
        trunk: String,
        commit: String,
        assembly: i64,
    },
}

pub fn start_default(conn: &Connection, task: i64) -> Result<Option<StartDefault>> {
    let Some(stack) = stack_of(conn, task)? else {
        return Ok(None);
    };
    if is_closed(conn, &stack)? {
        return Ok(None);
    }
    let layers = layer_members(conn, stack.id)?;
    if !layers.contains(&task) {
        return Ok(None);
    }
    if stack.is_design() {
        return Ok(Some(match assemble::latest_complete(conn, stack.id)? {
            Some(done) => StartDefault::Assembled {
                stack: stack.name,
                trunk: stack.trunk,
                commit: done.top().to_owned(),
                assembly: done.n,
            },
            None => StartDefault::Trunk {
                stack: stack.name,
                trunk: stack.trunk,
            },
        }));
    }
    Ok(Some(match layers.iter().position(|t| *t == task) {
        Some(0) => StartDefault::Trunk {
            stack: stack.name,
            trunk: stack.trunk,
        },
        Some(i) => StartDefault::After {
            stack: stack.name,
            pred: layers[i - 1],
        },
        None => unreachable!("checked above"),
    }))
}

/// The open design stack `task` is a member of, if any.
pub fn open_design_stack_of(conn: &Connection, task: i64) -> Result<Option<Stack>> {
    Ok(open_membership(conn, task)?
        .map(|m| m.stack)
        .filter(Stack::is_design))
}

// ---- recorded bases ------------------------------------------------------------------------

/// How a recorded base came about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseHow {
    /// The task started from this commit.
    Start,
    /// The task last had this commit merged in.
    Merged,
}

impl BaseHow {
    fn as_str(self) -> &'static str {
        match self {
            BaseHow::Start => "start",
            BaseHow::Merged => "merged",
        }
    }
}

/// An assembled commit a design stack's task started from or last had merged in.
#[derive(Debug, Clone)]
pub struct RecordedBase {
    pub commit: String,
    /// The completed assembly the commit belongs to, if any.
    pub assembly: Option<i64>,
    pub how: BaseHow,
}

/// The task's recorded bases, newest first.
pub fn recorded_bases(conn: &Connection, task: i64) -> Result<Vec<RecordedBase>> {
    Ok(conn
        .prepare(
            "SELECT commit_sha, assembly, how FROM stack_base WHERE task_id = ?1
             ORDER BY id DESC",
        )?
        .query_map(params![task], |r| {
            Ok(RecordedBase {
                commit: r.get(0)?,
                assembly: r.get(1)?,
                how: if r.get::<_, String>(2)? == "merged" {
                    BaseHow::Merged
                } else {
                    BaseHow::Start
                },
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Appends a recorded base of `task` in `stack`.
pub fn record_base(
    conn: &Connection,
    stack: &Stack,
    task: i64,
    commit: &str,
    assembly: Option<i64>,
    how: BaseHow,
) -> Result<()> {
    conn.execute(
        "INSERT INTO stack_base(stack_id, task_id, commit_sha, assembly, how)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![stack.id, task, commit, assembly, how.as_str()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit(dir: &Path, file: &str) -> String {
        std::fs::write(dir.join(file), file).unwrap();
        git(dir, &["add", file]);
        git(dir, &["commit", "-q", "-m", file]);
        git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn names_are_validated_at_the_boundaries() {
        for ok in ["a", "0", "a-b", "9-", &"a".repeat(40)] {
            validate_name(ok).unwrap();
        }
        for bad in [
            "",
            "-a",
            "A",
            "a_b",
            "a/b",
            "a.b",
            "a b",
            "ä",
            "a\nb",
            &"a".repeat(41),
        ] {
            let err = validate_name(bad).unwrap_err().to_string();
            assert!(err.contains("not a stack name"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn layer_branches_are_valid_refs_and_carry_the_stack_id() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        assert_eq!(
            layer_branch(7, "pr-groups", 3, 128),
            "sr/stack/s7-pr-groups/3-t-128"
        );
        for name in ["a".to_owned(), "a".repeat(40), "9-".to_owned()] {
            let b = layer_branch(12, &name, 1, 5);
            git(
                dir.path(),
                &["check-ref-format", &format!("refs/heads/{b}")],
            );
        }
        assert_ne!(layer_branch(1, "x", 1, 1), layer_branch(2, "x", 1, 1));
    }

    #[test]
    fn built_on_follows_the_member_range_and_ignores_the_trunk() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        git(d, &["init", "-q", "-b", "main"]);
        let base = commit(d, "base");
        let tip = |task, branch: &str, start: Option<&str>| Tip {
            task,
            branch: Some(branch.to_owned()),
            start_sha: start.map(str::to_owned),
            tip: Some(git(d, &["rev-parse", branch])),
        };
        git(d, &["checkout", "-q", "-b", "a", "main"]);
        commit(d, "a1");
        git(d, &["checkout", "-q", "-b", "b", "a"]);
        commit(d, "b1");
        git(d, &["checkout", "-q", "-b", "c", "main"]);
        commit(d, "c1");
        git(d, &["checkout", "-q", "main"]);
        let refs = trunk_refs(d, "main");
        assert_eq!(refs, ["refs/heads/main"]);

        let a = tip(1, "a", Some(&base));
        let b = tip(2, "b", Some(&git(d, &["rev-parse", "a"])));
        let c = tip(3, "c", Some(&base));
        assert!(built_on(d, &b, &a, &refs).unwrap(), "b contains a's commit");
        assert!(!built_on(d, &a, &b, &refs).unwrap(), "a has nothing of b");
        assert!(
            !built_on(d, &c, &a, &refs).unwrap(),
            "siblings share only the trunk"
        );
        assert!(!built_on(d, &a, &c, &refs).unwrap());

        // A task that has not started builds on nothing and nothing builds on it.
        let idle = Tip {
            task: 4,
            branch: None,
            start_sha: None,
            tip: None,
        };
        assert!(!built_on(d, &idle, &a, &refs).unwrap());
        assert!(!built_on(d, &b, &idle, &refs).unwrap());

        // Both merge a new trunk commit: still not built on each other.
        commit(d, "trunk2");
        for br in ["a", "c"] {
            git(d, &["checkout", "-q", br]);
            git(d, &["merge", "-q", "--no-edit", "main"]);
        }
        git(d, &["checkout", "-q", "main"]);
        let a = tip(1, "a", Some(&base));
        let c = tip(3, "c", Some(&base));
        assert!(!built_on(d, &c, &a, &refs).unwrap());
        assert!(
            built_on(d, &c, &a, &[]).unwrap(),
            "without the trunk it would count"
        );

        // A started task whose branch is gone fails closed.
        let gone = Tip {
            tip: None,
            ..a.clone()
        };
        let err = built_on(d, &c, &gone, &refs).unwrap_err().to_string();
        assert!(
            err.contains("T-1 started") && err.contains("no longer exists"),
            "{err}"
        );
    }
}
