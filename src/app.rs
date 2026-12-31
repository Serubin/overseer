//! Command implementations. Every command ingests Orca state first.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::config::{self, ConfigRole};
use crate::done::{self, DoneWhen};
use crate::lean;
use crate::orca::{self, Orca};
use crate::pipeline::{self, Role};
use crate::project::{self, Scope};
use crate::status::{self, Status};
use crate::{
    adjudicate, bind, cleanup, db, decisions, detect, doc, flow, git, goal, hint, ingest, spec,
    store, trust, usage, view, wake,
};

pub struct Ctx {
    pub conn: Connection,
    pub orca: Orca,
    pub db_path: PathBuf,
    /// Whether a successful ingest reclaims the build output of parked tasks. `sr ui` and
    /// `sr gc` turn it off.
    pub auto_reclaim: bool,
    /// Whether an ingest tells the user about a run Orca forgot. `sr ui` and
    /// `sr watch --once` turn it off: nobody reads their stderr.
    pub tell_forgotten: bool,
    /// Whether an ingest in this process read Orca's worker list.
    pub ingested: bool,
}

impl Ctx {
    pub fn open(db_path: PathBuf) -> Result<Self> {
        let conn = db::open(&db_path)?;
        Ok(Ctx {
            conn,
            orca: Orca::from_env(),
            db_path,
            auto_reclaim: true,
            tell_forgotten: true,
            ingested: false,
        })
    }

    /// Ingest failures are reported but do not block reading local state.
    pub fn ingest(&mut self) {
        self.try_ingest();
    }

    /// Reads Orca's state, then records the token usage of attempts that settled. Deletes
    /// nothing. Returns whether Orca was asked: it is not when `sr` knows no run.
    pub(crate) fn read_orca(&mut self) -> Result<bool> {
        let stats = ingest::ingest(&mut self.conn, &self.orca)?;
        self.ingested = true;
        self.tell_forgotten(&stats.forgotten);
        if let Err(e) = usage::record_settled(&self.conn) {
            errln!("sr: warning: recording token usage failed: {e:#}");
        }
        Ok(stats.called_orca)
    }

    /// Like `ingest`, returning whether Orca's state was read. Then cleans up what that state
    /// shows to be finished with; that never fails the command.
    pub fn try_ingest(&mut self) -> bool {
        match self.read_orca() {
            Ok(_) => {
                self.reclaim_parked();
                crate::rerun::sweep(&self.conn);
                true
            }
            Err(e) => {
                errln!("sr: warning: Orca ingest failed, state may be stale: {e:#}");
                false
            }
        }
    }

    /// Deletes the build output of parked and closed tasks (D-23), on fresh Orca state and only
    /// for the coordinator: a worker's command never reclaims.
    fn reclaim_parked(&self) {
        if !self.auto_reclaim || !config::load().is_ok_and(|c| c.build.auto_reclaim) {
            return;
        }
        if self.is_coordinator() {
            crate::reclaim::auto(&self.conn);
        }
    }

    fn is_coordinator(&self) -> bool {
        cwd_top()
            .and_then(|top| crate::worker::context_at(&self.conn, &top))
            .is_ok_and(|w| w.is_none())
    }

    /// Warns the coordinator, once per run, that Orca forgot it.
    fn tell_forgotten(&self, runs: &[String]) {
        if !self.tell_forgotten || runs.is_empty() || !self.is_coordinator() {
            return;
        }
        let mut named = Vec::new();
        let mut of_workspace = false;
        for run in runs {
            // A failed insert repeats the warning rather than losing it.
            if !wake::first_told(&self.conn, "run_forgotten", run).unwrap_or(true) {
                continue;
            }
            let paths = workspace_paths(&self.conn, run).unwrap_or_default();
            if paths.is_empty() {
                named.push(run.clone());
            } else {
                of_workspace = true;
                named.push(format!("{run} ({})", paths.join(", ")));
            }
        }
        if named.is_empty() {
            return;
        }
        let (noun, its) = if named.len() == 1 {
            ("run", "its")
        } else {
            ("runs", "their")
        };
        let hint = if of_workspace {
            ". `sr role claim director` from that repo's chat gives it a new run"
        } else {
            ""
        };
        errln!(
            "sr: warning: Orca no longer knows {noun} {}; sr skips {its} workers and leaves \
             their tasks as last recorded{hint}",
            named.join(", ")
        );
    }

    /// Ingests, then runs automatic done detection (D-13) for the acting workspace, skipping
    /// `exclude`. Returns whether Orca's state was read; stale state never closes a task.
    pub fn sync(&mut self, exclude: Option<i64>) -> bool {
        let fresh = self.try_ingest();
        if fresh {
            match detection_workspace(&self.conn) {
                Ok(Some(ws)) => {
                    let scope = project::scope_of(&self.conn, ws)
                        .map_or_else(|_| vec![ws], |s| s.ids().to_vec());
                    let closed = detect::run(&mut self.conn, &self.orca, &scope, exclude);
                    crate::watch::on_done(self, &closed);
                }
                Ok(None) => {}
                Err(e) => errln!("sr: warning: automatic done detection skipped: {e:#}"),
            }
        }
        fresh
    }

    pub(crate) fn data_dir(&self) -> PathBuf {
        self.db_path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    }
}

/// The paths of the workspaces whose stored run is `run`.
fn workspace_paths(conn: &Connection, run: &str) -> Result<Vec<String>> {
    Ok(conn
        .prepare("SELECT path FROM workspace WHERE orca_run_id = ?1 ORDER BY path")?
        .query_map(params![run], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn cwd() -> Result<PathBuf> {
    std::env::current_dir().context("reading the current directory")
}

// ---- init -------------------------------------------------------------------------------

pub struct InitArgs {
    pub workspace: Option<String>,
    pub claude_configs: Vec<PathBuf>,
    pub base: Option<String>,
    pub objective: Option<String>,
    pub done_when: Option<DoneWhen>,
    /// `--new-project <name>` or `--project <name>` (D-46).
    pub project: Option<project::InitArg>,
}

fn refuse_feature_worktree(conn: &Connection, path: &str) -> Result<()> {
    let hit: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM feature_chat WHERE worktree = ?1)",
        params![path],
        |r| r.get(0),
    )?;
    if hit {
        bail!(
            "{path} is a feature chat's worktree, not a workspace; run `sr init` in the repo \
             itself"
        );
    }
    Ok(())
}

pub fn init(ctx: &mut Ctx, args: InitArgs) -> Result<()> {
    if args.workspace.is_none() {
        refuse_feature_worktree(&ctx.conn, &cwd_top()?)?;
    }
    let (cur, source) = match &args.workspace {
        Some(sel) => (
            ctx.orca
                .json(["worktree", "show", "--worktree", sel.as_str(), "--json"])?,
            "orca worktree show".to_owned(),
        ),
        None => {
            let sel = toplevel_selector()?;
            (
                show_toplevel(&ctx.orca, &sel)?,
                format!("orca worktree show --worktree {sel}"),
            )
        }
    };
    let wt = cur
        .get("worktree")
        .with_context(|| format!("{source}: no worktree in output"))?;
    let field = |k: &str| wt.get(k).and_then(Value::as_str).map(str::to_owned);
    let orca_id = field("id").with_context(|| format!("{source}: no id"))?;
    let ws_path = field("path").with_context(|| format!("{source}: no path"))?;
    refuse_feature_worktree(&ctx.conn, &ws_path)?;
    let ws_name = field("displayName").unwrap_or_else(|| ws_path.clone());
    let orca_repo_id = field("repoId");
    let branch = field("branch").map(|b| b.strip_prefix("refs/heads/").unwrap_or(&b).to_owned());
    let project_plan = match &args.project {
        Some(arg) => Some(project::plan_init(ctx, arg, &orca_id)?),
        None => None,
    };

    let repo_path = git::repo_root(Path::new(&ws_path))?;
    let remote = git::origin_url(Path::new(&repo_path));
    let stored: Option<String> = ctx
        .conn
        .query_row(
            "SELECT done_when FROM repo WHERE path = ?1",
            params![repo_path],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let done_when = match (args.done_when, stored.as_deref()) {
        (Some(d), _) => d,
        (None, Some(s)) => DoneWhen::parse(s)?,
        (None, None) => bail!(
            "{repo_path} has no done-when setting; pass --done-when pushed|pr|merged (pushed: \
             the task branch is on origin; pr: a PR is open or merged for it; merged: it landed \
             on the base)"
        ),
    };
    done::check_remote(done_when, &repo_path, remote.as_deref())?;
    let stored_jj: Option<String> = ctx
        .conn
        .query_row(
            "SELECT jj FROM repo WHERE path = ?1",
            params![repo_path],
            |r| r.get(0),
        )
        .optional()?;
    if stored_jj.as_deref().is_some_and(|m| m != "off") {
        crate::jj::check(&repo_path)?;
    }
    let base = match args.base {
        Some(b) => b,
        None => git::default_base(Path::new(&repo_path)).unwrap_or_else(|| "main".into()),
    };
    let configs = if args.claude_configs.is_empty() {
        trust::default_configs()?
    } else {
        args.claude_configs
    };
    let configs = configs
        .iter()
        .map(|c| {
            std::path::absolute(c)
                .with_context(|| format!("resolving {}", c.display()))
                .map(|p| p.to_string_lossy().into_owned())
        })
        .collect::<Result<Vec<_>>>()?;

    let mut trust_lines = Vec::new();
    for c in &configs {
        let line = match trust::trust_root(Path::new(c), &repo_path)? {
            trust::Trusted::Added => format!("{c} (repo root trusted now)"),
            trust::Trusted::AlreadyTrusted => format!("{c} (repo root already trusted)"),
        };
        trust_lines.push(line);
    }

    ctx.orca.run([
        "repo",
        "set",
        "--repo",
        &format!("path:{repo_path}"),
        "--external-worktree-visibility",
        "show",
        "--json",
    ])?;

    let existing_run: Option<String> = ctx
        .conn
        .query_row(
            "SELECT orca_run_id FROM workspace WHERE orca_id = ?1",
            params![orca_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let run_id = match (&project_plan, existing_run) {
        (Some(project::InitPlan::Join { run, .. }), _) => run.clone(),
        (_, Some(r)) => r,
        (_, None) => {
            let objective = args
                .objective
                .unwrap_or_else(|| format!("Overseer Director for {ws_path}"));
            let out = ctx.orca.json([
                "orchestration",
                "run-create",
                "--objective",
                &objective,
                "--json",
            ])?;
            orca::parse_run_id(&out)?
        }
    };

    let tx = ctx.conn.transaction()?;
    tx.execute(
        "INSERT INTO repo(orca_repo_id, path, remote, default_base, done_when)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(path) DO UPDATE SET orca_repo_id = excluded.orca_repo_id,
           remote = excluded.remote, default_base = excluded.default_base,
           done_when = excluded.done_when",
        params![orca_repo_id, repo_path, remote, base, done_when.as_str()],
    )?;
    let repo_id: i64 = tx.query_row(
        "SELECT id FROM repo WHERE path = ?1",
        params![repo_path],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO workspace(orca_id, repo_id, path, branch, orca_run_id) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(orca_id) DO UPDATE SET path = excluded.path, branch = excluded.branch,
           orca_run_id = excluded.orca_run_id",
        params![orca_id, repo_id, ws_path, branch, run_id],
    )?;
    let ws_id: i64 = tx.query_row(
        "SELECT id FROM workspace WHERE orca_id = ?1",
        params![orca_id],
        |r| r.get(0),
    )?;
    match &project_plan {
        Some(project::InitPlan::New { name }) => {
            tx.execute(
                "INSERT INTO project(name, director_workspace_id) VALUES (?1, ?2)",
                params![name, ws_id],
            )?;
            let pid = tx.last_insert_rowid();
            tx.execute(
                "UPDATE workspace SET project_id = ?2 WHERE id = ?1",
                params![ws_id, pid],
            )?;
            goal::move_repo_goals(&tx, repo_id, pid)?;
        }
        Some(project::InitPlan::Join { project, run }) => {
            project::join(&tx, ws_id, project, run)?;
            goal::move_repo_goals(&tx, repo_id, project.id)?;
        }
        None => {}
    }
    tx.execute(
        "DELETE FROM workspace_claude_config WHERE workspace_id = ?1",
        params![ws_id],
    )?;
    for c in &configs {
        tx.execute(
            "INSERT INTO workspace_claude_config(workspace_id, path) VALUES (?1, ?2)",
            params![ws_id, c],
        )?;
    }
    tx.commit()?;
    ctx.ingest();

    outln!("workspace  {ws_name} ({ws_path}) [{orca_id}]");
    if args.workspace.is_none() {
        outln!(
            "           from `{source}`; pass --workspace <selector> if this is not the Director"
        );
    }
    outln!(
        "repo       {repo_path} (base {base}{})",
        remote.map(|r| format!(", origin {r}")).unwrap_or_default()
    );
    outln!("done when  {}", done_when.as_str());
    let gate: Option<String> = ctx
        .conn
        .query_row(
            "SELECT gate FROM repo WHERE id = ?1",
            params![repo_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    print_gate(gate.as_deref(), &repo_path);
    if let Some(p) = project::of_workspace(&ctx.conn, ws_id)? {
        let home = if p.director_workspace == ws_id {
            "the Director's workspace".to_owned()
        } else {
            format!(
                "a member; the Director's workspace is {}",
                project_home(&ctx.conn, &p)?
            )
        };
        outln!("project    {} ({home})", p.name);
    }
    outln!("orca run   {run_id}");
    if configs.is_empty() {
        outln!(
            "trust      none: no ~/.claude-*/.claude.json found; workers may stop at the trust prompt"
        );
    }
    for c in &trust_lines {
        outln!("trust      {c}");
    }
    Ok(())
}

fn project_home(conn: &Connection, p: &project::Project) -> Result<String> {
    Ok(conn.query_row(
        "SELECT path FROM workspace WHERE id = ?1",
        params![p.director_workspace],
        |r| r.get(0),
    )?)
}

/// `path:<toplevel of cwd>`, so a nested worktree never resolves to a registered ancestor.
fn toplevel_selector() -> Result<String> {
    let here = cwd()?;
    let top = git::toplevel(&here).with_context(|| {
        format!(
            "{} is not inside a git worktree; pass --workspace <selector>",
            here.display()
        )
    })?;
    Ok(format!("path:{top}"))
}

fn show_toplevel(orca: &Orca, sel: &str) -> Result<Value> {
    let budget = orca::wait_budget();
    orca::retry_until(budget, orca::is_selector_not_found, || {
        orca.json(["worktree", "show", "--worktree", sel, "--json"])
    })
    .map_err(|e| {
        if orca::is_selector_not_found(&e) {
            e.context(format!(
                "Orca has no worktree at {} after {}s; pass --workspace <selector> to choose one",
                sel.trim_start_matches("path:"),
                budget.as_secs_f32()
            ))
        } else {
            e.context(format!("resolving {sel} in Orca"))
        }
    })
}

// ---- repo settings ----------------------------------------------------------------------

struct RepoRow {
    id: i64,
    path: String,
    remote: Option<String>,
    base: String,
    done_when: Option<String>,
    /// The gate commands, one per line.
    gate: Option<String>,
    sync_base: bool,
    /// `auto` or `user`: the flow tasks added from now on get (D-34).
    plan_approval: String,
    /// `off`, `checkout` or `workers`; see [`crate::jj`].
    jj: String,
}

/// What `sr repo set` changes; at least one field is set.
pub struct RepoSet {
    pub done_when: Option<DoneWhen>,
    /// The gate commands, one per `--gate`.
    pub gate: Vec<String>,
    pub clear_gate: bool,
    /// `--sync-base on|off`.
    pub sync_base: Option<bool>,
    /// `--plan-approval auto|user`.
    pub plan_approval: Option<&'static str>,
    /// `--jj off|checkout|workers`.
    pub jj: Option<crate::jj::Mode>,
}

fn commands_word(n: usize) -> String {
    format!("{n} command{}", if n == 1 { "" } else { "s" })
}

/// `gate       <first command>` and one indented line per further command, or `unset` and the
/// mise proposal when it applies.
fn print_gate(gate: Option<&str>, repo_path: &str) {
    match gate {
        Some(text) => {
            let mut lines = text.lines();
            outln!("gate       {}", lines.next().unwrap_or(""));
            for l in lines {
                outln!("           {l}");
            }
        }
        None if crate::gate::mise_check_task(Path::new(repo_path)) => {
            outln!("gate       unset; {}", crate::gate::mise_proposal())
        }
        None => outln!("gate       unset"),
    }
}

fn repo_of_workspace(conn: &Connection, ws: i64) -> Result<RepoRow> {
    Ok(conn.query_row(
        "SELECT r.id, r.path, r.remote, r.default_base, r.done_when, r.gate, r.sync_base,
                r.plan_approval, r.jj
         FROM workspace w JOIN repo r ON r.id = w.repo_id WHERE w.id = ?1",
        params![ws],
        |r| {
            Ok(RepoRow {
                id: r.get(0)?,
                path: r.get(1)?,
                remote: r.get(2)?,
                base: r.get(3)?,
                done_when: r.get(4)?,
                gate: r.get(5)?,
                sync_base: r.get(6)?,
                plan_approval: r.get(7)?,
                jj: r.get(8)?,
            })
        },
    )?)
}

/// Said wherever the setting is shown: a task copies it when added and keeps it.
const PLAN_APPROVAL_NOTE: &str = "applies to tasks added later";

/// `sr repo set`: changes only settings, with no Orca calls. Everything is checked before
/// anything is written.
pub fn repo_set(ctx: &mut Ctx, workspace: Option<&str>, set: RepoSet) -> Result<()> {
    let ws = resolve_workspace(&ctx.conn, workspace)?;
    let r = repo_of_workspace(&ctx.conn, ws)?;
    let touches_gate = !set.gate.is_empty() || set.clear_gate;
    if touches_gate && let Some(why) = crate::flow::worker_context(&ctx.conn)? {
        bail!(
            "refusing `sr repo set --gate`: {why}. The gate runs repo commands with the user's \
             permissions; setting it is the Director's, and a worker never changes it"
        );
    }
    if set.sync_base.is_some()
        && let Some(why) = crate::flow::worker_context(&ctx.conn)?
    {
        bail!(
            "refusing `sr repo set --sync-base`: {why}. Base sync moves a branch of the user's              checkout; setting it is the Director's"
        );
    }
    if set.plan_approval.is_some()
        && let Some(why) = crate::flow::worker_context(&ctx.conn)?
    {
        bail!(
            "refusing `sr repo set --plan-approval`: {why}. Who approves plans is the user's \
             setting, kept by the Director; a worker never changes it"
        );
    }
    if set.jj.is_some()
        && let Some(why) = crate::flow::worker_context(&ctx.conn)?
    {
        bail!(
            "refusing `sr repo set --jj`: {why}. How sr treats jj is the user's setting, kept by \
             the Director; a worker never changes it"
        );
    }
    if let Some(m) = set.jj
        && m != crate::jj::Mode::Off
    {
        crate::jj::check(&r.path)?;
    }
    if let Some(m) = set.jj
        && (m == crate::jj::Mode::Workers) != (r.jj == crate::jj::Mode::Workers.as_str())
    {
        crate::jj::refuse_switch(&ctx.conn, r.id, &r.path, m != crate::jj::Mode::Workers)?;
    }
    if let Some(d) = set.done_when {
        done::check_remote(d, &r.path, r.remote.as_deref())?;
    }
    if set.sync_base == Some(true) && r.remote.is_none() {
        bail!(
            "{} has no origin remote, so there is nothing to sync the base from",
            r.path
        );
    }
    let new_gate: Option<Vec<String>> = if set.gate.is_empty() {
        None
    } else {
        for v in &set.gate {
            if v.contains('\n') {
                bail!("--gate takes one command per flag; a value holds a newline (repeat --gate)");
            }
            if v.trim().is_empty() {
                bail!("--gate needs a command");
            }
        }
        Some(crate::gate::parse_commands(&set.gate.join("\n"))?)
    };
    let tx = ctx.conn.transaction()?;
    if let Some(d) = set.done_when {
        tx.execute(
            "UPDATE repo SET done_when = ?2 WHERE id = ?1",
            params![r.id, d.as_str()],
        )?;
    }
    if let Some(cmds) = &new_gate {
        tx.execute(
            "UPDATE repo SET gate = ?2 WHERE id = ?1",
            params![r.id, cmds.join("\n")],
        )?;
    } else if set.clear_gate {
        tx.execute("UPDATE repo SET gate = NULL WHERE id = ?1", params![r.id])?;
    }
    if let Some(on) = set.sync_base {
        tx.execute(
            "UPDATE repo SET sync_base = ?2 WHERE id = ?1",
            params![r.id, on],
        )?;
    }
    if let Some(p) = set.plan_approval {
        tx.execute(
            "UPDATE repo SET plan_approval = ?2 WHERE id = ?1",
            params![r.id, p],
        )?;
    }
    if let Some(m) = set.jj {
        tx.execute(
            "UPDATE repo SET jj = ?2 WHERE id = ?1",
            params![r.id, m.as_str()],
        )?;
    }
    tx.commit()?;
    if let Some(m) = set.jj {
        outln!("{}: jj {} -> {}", r.path, r.jj, m.as_str());
        match m {
            crate::jj::Mode::Checkout => {
                outln!("experimental: sr now notices when jj rewrites a task's branch");
            }
            crate::jj::Mode::Workers => {
                outln!("experimental: sr now gives workers jj workspaces");
            }
            crate::jj::Mode::Off => {}
        }
    }
    if let Some(p) = set.plan_approval {
        outln!("{}: plan approval {} -> {p}", r.path, r.plan_approval);
        outln!("{PLAN_APPROVAL_NOTE}");
    }
    if let Some(on) = set.sync_base {
        let word = |b: bool| if b { "on" } else { "off" };
        outln!(
            "{}: sync base {} -> {}",
            r.path,
            word(r.sync_base),
            word(on)
        );
        if on {
            outln!("it runs from `sr watch --once` only; see the README, \"Watches\"");
        }
    }
    if let Some(d) = set.done_when {
        outln!(
            "{}: done when {} -> {}",
            r.path,
            r.done_when.as_deref().unwrap_or("unset"),
            d.as_str()
        );
    }
    if touches_gate {
        let old = r
            .gate
            .as_deref()
            .map_or_else(|| "unset".to_owned(), |g| commands_word(g.lines().count()));
        match &new_gate {
            Some(cmds) => {
                outln!("{}: gate {old} -> {}", r.path, commands_word(cmds.len()));
                for c in cmds {
                    outln!("  {c}");
                }
            }
            None => outln!("{}: gate {old} -> unset", r.path),
        }
    }
    Ok(())
}

pub fn repo_show(ctx: &mut Ctx, workspace: Option<&str>, json: bool) -> Result<()> {
    let ws = resolve_workspace(&ctx.conn, workspace)?;
    let r = repo_of_workspace(&ctx.conn, ws)?;
    if json {
        let gate: Option<Vec<&str>> = r.gate.as_deref().map(|g| g.lines().collect());
        let last = sync_base_last(&ctx.conn, r.id)?;
        let v = serde_json::json!({
            "path": r.path, "origin": r.remote, "base": r.base, "done_when": r.done_when,
            "gate": gate, "sync_base": r.sync_base, "sync_base_last": last,
            "plan_approval": r.plan_approval, "jj": r.jj,
        });
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    outln!("repo       {}", r.path);
    outln!("origin     {}", r.remote.as_deref().unwrap_or("none"));
    outln!("base       {}", r.base);
    match r.done_when.as_deref() {
        Some(d) => outln!("done when  {d}"),
        None => outln!("done when  unset; {}", done::SET_HINT),
    }
    print_gate(r.gate.as_deref(), &r.path);
    outln!("plan approval {}; {PLAN_APPROVAL_NOTE}", r.plan_approval);
    if r.jj == "off" {
        outln!("jj         off");
    } else {
        outln!("jj         {} (experimental)", r.jj);
    }
    match (r.sync_base, sync_base_last(&ctx.conn, r.id)?) {
        (false, _) => outln!("sync base  off"),
        (true, None) => outln!("sync base  on; not run yet"),
        (true, Some(l)) => outln!(
            "sync base  on; last {}: {} ({})",
            l["outcome"].as_str().unwrap_or(""),
            l["detail"].as_str().unwrap_or(""),
            l["checked_at"].as_str().unwrap_or("")
        ),
    }
    Ok(())
}

/// The last base-sync outcome of the repo, if it ever ran.
fn sync_base_last(conn: &Connection, repo: i64) -> Result<Option<Value>> {
    Ok(conn
        .query_row(
            "SELECT checked_at, outcome, detail FROM repo_sync WHERE repo_id = ?1",
            params![repo],
            |r| {
                Ok(serde_json::json!({
                    "checked_at": r.get::<_, String>(0)?,
                    "outcome": r.get::<_, String>(1)?,
                    "detail": r.get::<_, String>(2)?,
                }))
            },
        )
        .optional()?)
}

// ---- workspace / task resolution ---------------------------------------------------------

pub fn resolve_workspace(conn: &Connection, explicit: Option<&str>) -> Result<i64> {
    if let Some(w) = explicit {
        return lookup_workspace(conn, w)?
            .with_context(|| format!("no workspace {w}; run `sr init` there"));
    }
    let top = cwd_top()?;
    workspace_at(conn, &top)?
        .with_context(|| format!("{top} is not an sr workspace; run `sr init` or pass --workspace"))
}

/// The paths of the workspaces `sr task cleanup --all` covers from here without a flag.
fn scope_paths(conn: &Connection) -> Vec<String> {
    let Ok(Some(cur)) = current_workspace(conn) else {
        return Vec::new();
    };
    let ids = project::scope_of(conn, cur.id).map_or_else(|_| vec![cur.id], |s| s.ids().to_vec());
    ids.into_iter()
        .filter_map(|id| workspace_ref(conn, id).ok().map(|w| w.path))
        .collect()
}

/// What a list shows: the named workspace alone, else the current workspace's project (D-46).
pub fn list_scope(conn: &Connection, explicit: Option<&str>) -> Result<Scope> {
    let ws = resolve_workspace(conn, explicit)?;
    match explicit {
        Some(_) => Ok(Scope::one(ws)),
        None => crate::project::scope_of(conn, ws),
    }
}

/// Finds a workspace by Orca id or path, tolerating a trailing slash or a relative path.
fn lookup_workspace(conn: &Connection, sel: &str) -> Result<Option<i64>> {
    let mut candidates = vec![sel.to_owned()];
    let trimmed = sel.trim_end_matches('/');
    if !trimmed.is_empty() && trimmed != sel {
        candidates.push(trimmed.to_owned());
    }
    if let Ok(p) = std::fs::canonicalize(sel) {
        candidates.push(p.to_string_lossy().into_owned());
    }
    for c in candidates {
        let id = conn
            .query_row(
                "SELECT id FROM workspace WHERE orca_id = ?1 OR path = ?1",
                params![c],
                |r| r.get(0),
            )
            .optional()?;
        if id.is_some() {
            return Ok(id);
        }
    }
    Ok(None)
}

pub(crate) fn cwd_top() -> Result<String> {
    let here = cwd()?;
    Ok(git::toplevel(&here).unwrap_or_else(|| here.to_string_lossy().into_owned()))
}

/// The workspace registered at `top`, or owning the task worktree or feature worktree at `top`.
fn workspace_at(conn: &Connection, top: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM workspace WHERE path = ?1
             UNION ALL SELECT workspace_id FROM task WHERE worktree = ?1
             UNION ALL SELECT workspace_id FROM feature_chat WHERE worktree = ?1 LIMIT 1",
            params![top],
            |r| r.get(0),
        )
        .optional()?)
}

struct WorkspaceRef {
    id: i64,
    path: String,
    orca_id: String,
}

impl std::fmt::Display for WorkspaceRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} [{}]", self.path, self.orca_id)
    }
}

fn workspace_ref(conn: &Connection, id: i64) -> Result<WorkspaceRef> {
    Ok(conn.query_row(
        "SELECT id, path, orca_id FROM workspace WHERE id = ?1",
        params![id],
        |r| {
            Ok(WorkspaceRef {
                id: r.get(0)?,
                path: r.get(1)?,
                orca_id: r.get(2)?,
            })
        },
    )?)
}

/// The acting workspace: `$SR_WORKSPACE`, else the one enclosing the current directory.
/// `Ok(None)` outside every registered workspace; an unknown `$SR_WORKSPACE` is an error.
fn current_workspace(conn: &Connection) -> Result<Option<WorkspaceRef>> {
    let id = match std::env::var("SR_WORKSPACE") {
        Ok(w) if !w.is_empty() => Some(
            lookup_workspace(conn, &w)?
                .with_context(|| format!("SR_WORKSPACE={w} is not an sr workspace"))?,
        ),
        _ => workspace_at(conn, &cwd_top()?)?,
    };
    id.map(|id| workspace_ref(conn, id)).transpose()
}

/// The id of the acting workspace, as `current_workspace` finds it.
pub(crate) fn current_workspace_id(conn: &Connection) -> Result<Option<i64>> {
    Ok(current_workspace(conn)?.map(|w| w.id))
}

/// The workspace automatic done detection may act on: the acting one, run as coordinator.
fn detection_workspace(conn: &Connection) -> Result<Option<i64>> {
    let ws = current_workspace(conn)?.map(|w| w.id);
    detect::acting_workspace(conn, ws, &cwd_top()?)
}

fn task_title_and_workspace(conn: &Connection, task_id: i64) -> Result<(String, WorkspaceRef)> {
    let (title, ws_id): (String, i64) = conn.query_row(
        "SELECT title, workspace_id FROM task WHERE id = ?1",
        params![task_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((title, workspace_ref(conn, ws_id)?))
}

pub use crate::feature::Owner;

/// A state-changing command's permission to act on a task in another workspace.
pub struct CrossWorkspace<'a> {
    /// What the caller is doing, e.g. `task start`; goes into the error and the event.
    pub action: &'a str,
    /// `--confirm-workspace`: must name the task's workspace by path or Orca id.
    pub confirm: Option<&'a str>,
    /// The id came from `$SR_TASK` or the enclosing worktree rather than the command line.
    pub implicit: bool,
    /// Whether the owner guard runs after the workspace check; every caller chooses.
    pub owner: Owner,
}

/// Refuses to act on a task outside the current workspace unless `confirm` names its
/// workspace. Returns the `cross_workspace` event body when the action does cross.
pub(crate) fn check_workspace(
    ctx: &Ctx,
    task_id: i64,
    x: &CrossWorkspace,
) -> Result<Option<String>> {
    let cross = workspace_check(&ctx.conn, task_id, x)?;
    match x.owner {
        Owner::Guard => crate::feature::guard_owner(ctx, task_id, x.action)?,
        Owner::Display => crate::feature::guard_display(ctx, task_id, x.action)?,
        Owner::Skip(_) => {}
    }
    Ok(cross)
}

fn workspace_check(conn: &Connection, task_id: i64, x: &CrossWorkspace) -> Result<Option<String>> {
    let (title, target) = task_title_and_workspace(conn, task_id)?;
    if let Some(sel) = x.confirm {
        let named = lookup_workspace(conn, sel)?
            .with_context(|| format!("--confirm-workspace {sel}: no such sr workspace"))?;
        if named != target.id {
            let named = workspace_ref(conn, named)?;
            bail!(
                "--confirm-workspace names {named}, but T-{task_id} ({title:?}) is in workspace {target}; \
                 check the task id"
            );
        }
    }
    let current = current_workspace(conn)?;
    if let Some(c) = &current
        && project::same_scope(conn, c.id, target.id)?
    {
        return Ok(None);
    }
    let here = match &current {
        Some(c) if c.id == target.id => return Ok(None),
        None if x.implicit => return Ok(None),
        Some(c) => format!("the current workspace {c}"),
        None => format!(
            "the current directory {}, which is in no sr workspace",
            cwd_top()?
        ),
    };
    if x.confirm.is_none() {
        bail!(
            "refusing `{}`: T-{task_id} ({title:?}) belongs to workspace {target}, not {here}. \
             If you meant that task, rerun with --confirm-workspace {}",
            x.action,
            target.path
        );
    }
    let from = match &current {
        Some(c) => format!("from workspace {c}"),
        None => format!("from outside any workspace (cwd {})", cwd_top()?),
    };
    Ok(Some(format!("{} {from}", x.action)))
}

pub(crate) fn record_cross(
    conn: &Connection,
    task_id: i64,
    actor: &str,
    body: Option<String>,
) -> Result<()> {
    if let Some(b) = body {
        errln!("sr: acting on T-{task_id} in another workspace: {b}");
        store::add_event(
            conn,
            task_id,
            None,
            "cross_workspace",
            actor,
            Some(&b),
            None,
        )?;
    }
    Ok(())
}

/// Task for a worker-side command: explicit id, else `$SR_TASK`, else the enclosing task worktree.
pub(crate) fn resolve_task(conn: &Connection, explicit: Option<&str>) -> Result<(i64, bool)> {
    if let Some(t) = explicit {
        return Ok((store::parse_task_id(t)?, false));
    }
    if let Ok(t) = std::env::var("SR_TASK")
        && !t.is_empty()
    {
        return Ok((store::parse_task_id(&t)?, true));
    }
    let here = cwd()?;
    if let Some(top) = git::toplevel(&here) {
        let id: Option<i64> = conn
            .query_row(
                "SELECT id FROM task WHERE worktree = ?1",
                params![top],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = id {
            return Ok((id, true));
        }
    }
    bail!("no task given, SR_TASK is unset, and this is not a task worktree")
}

pub(crate) fn require_task(conn: &Connection, id: i64) -> Result<()> {
    if !store::task_exists(conn, id)? {
        bail!("no such task T-{id}");
    }
    Ok(())
}

// ---- task add / list / show / done / cancel ----------------------------------------------

pub fn read_brief(brief: Option<String>, brief_file: Option<PathBuf>) -> Result<String> {
    match (brief, brief_file) {
        (Some(_), Some(_)) => bail!("pass --brief or --brief-file, not both"),
        (Some(b), None) => Ok(b),
        (None, Some(p)) if p.as_os_str() == "-" => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            Ok(s)
        }
        (None, Some(p)) => {
            std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))
        }
        (None, None) => Ok(String::new()),
    }
}

pub struct TaskAdd<'a> {
    pub workspace: Option<&'a str>,
    pub title: &'a str,
    pub kind: &'a str,
    pub brief: &'a str,
    pub review: bool,
    pub local_bind: bool,
    /// Join this existing stack as its top member.
    pub stack: Option<&'a str>,
    /// The design the task is judged against, or the request that stands in for one (D-34).
    pub design: crate::design::AddDesign<'a>,
    /// The handoff (H-n) whose words the task carries (D-47).
    pub handoff: Option<&'a str>,
    /// Its goal and names, for display.
    pub labels: goal::AddFlags<'a>,
}

pub fn task_add(ctx: &mut Ctx, a: TaskAdd) -> Result<()> {
    let TaskAdd {
        workspace,
        title,
        kind,
        brief,
        review,
        local_bind,
        stack,
        design,
        handoff,
        labels,
    } = a;
    if labels.is_set() {
        goal::refuse_worker(&ctx.conn, "sr task add with a goal or a name")?;
    }
    ctx.sync(None);
    if title.trim().is_empty() {
        bail!("title is empty");
    }
    if review && kind != "doc" {
        bail!("--review is only for doc tasks (--kind doc)");
    }
    if kind == "stack" {
        bail!("a stack task is created by `sr stack add`, not `sr task add`");
    }
    if design.is_set()
        && let Some(why) = crate::flow::worker_context(&ctx.conn)?
    {
        bail!(
            "refusing to add a task with a design or a request: {why}. The design a task is \
             judged against is set by the Director from the user's words; a worker never \
             creates one"
        );
    }
    let ws = resolve_workspace(&ctx.conn, workspace)?;
    let labels = goal::prepare_add(ctx, ws, &labels)?;
    let from_handoff = match handoff {
        Some(h) => {
            if let Some(why) = crate::flow::worker_context(&ctx.conn)? {
                bail!("refusing --handoff: {why}. A worker never takes a handoff");
            }
            if design.request.is_some() {
                bail!(
                    "--handoff supplies the request: the handoff's words, verbatim. Drop \
                     --request and --request-file"
                );
            }
            Some(crate::handoff::for_add(&ctx.conn, h, ws)?)
        }
        None => None,
    };
    let composed;
    let with_words;
    let (design, brief) = match &from_handoff {
        // The words are the request (D-34); the flags still say the goal and the done items.
        Some(h) if matches!(kind, "build" | "debug") && design.design.is_none() => {
            with_words = design.with_request(&h.words);
            (&with_words, brief)
        }
        Some(h) => {
            composed = crate::handoff::brief_with_words(h, brief);
            (&design, composed.as_str())
        }
        None => (&design, brief),
    };
    let plan = crate::design::plan_add(kind, design, brief)?;
    // A task linked to a design doc joins that design's stack, which the transaction picks.
    let joining = stack
        .filter(|_| plan.link.is_none())
        .map(|name| crate::stack::prepare_task_add(ctx, ws, name, kind))
        .transpose()?;
    // Resolved before the insert, so a failed resolve adds no task.
    let bind_resolved = local_bind
        .then(|| bind::resolve_for_new_task(ctx, title.trim()))
        .transpose()?;
    let from_feature = crate::feature::caller_feature(ctx)?;
    let tx = ctx
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let resolved = crate::design::resolve(&tx, ws, &plan)?;
    let design_root = crate::feature::root_of_add(&tx, &resolved)?;
    if let Some(f) = &from_feature
        && design_root != Some(f.design)
    {
        bail!(
            "this chat is the feature chat for design T-{}; it adds that design's tasks (`sr task \
             add --design T-{}`) and its revisions. Ask the Director for any other task",
            f.design,
            f.design
        );
    }
    let design_join = resolved
        .link
        .as_ref()
        .filter(|(d, _)| d.origin == "doc")
        .map(|(d, _)| crate::stack::plan_design_join(&tx, ws, d.task_id, stack))
        .transpose()?;
    let plan_approval = if matches!(kind, "build" | "debug") {
        repo_of_workspace(&tx, ws)?.plan_approval
    } else {
        "user".to_owned()
    };
    // A build or debug task with a design or a request is checked against it (D-37).
    let result_check =
        matches!(kind, "build" | "debug") && (plan.link.is_some() || plan.request.is_some());
    tx.execute(
        "INSERT INTO task(workspace_id, title, kind, brief, review, plan_approval, design_doc,
                          revises_task_id, round_rules, result_check, plan_converging)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                 CASE WHEN ?3 IN ('build', 'debug') THEN 'agent'
                      WHEN ?3 = 'doc' THEN 'cap' ELSE 'legacy' END, ?9,
                 CASE WHEN ?3 IN ('build', 'debug') THEN 1 ELSE 0 END)",
        params![
            ws,
            title.trim(),
            kind,
            plan.brief,
            review,
            plan_approval,
            plan.design_doc,
            resolved.revises,
            result_check
        ],
    )?;
    let id = tx.last_insert_rowid();
    store::add_event(
        &tx,
        id,
        None,
        "created",
        "coordinator",
        Some(title.trim()),
        None,
    )?;
    crate::design::write_add(&tx, id, &plan, &resolved)?;
    if let Some(h) = &from_handoff {
        crate::handoff::link(&tx, h, id)?;
    }
    let bound = bind_resolved
        .map(|res| bind::apply_bind(&tx, id, res, false))
        .transpose()?;
    if bound.is_none()
        && let Some(root) = design_root
    {
        crate::feature::bind_new(&tx, id, root)?;
    }
    let design_task = resolved
        .link
        .as_ref()
        .map(|(d, _)| d.task_id)
        .or(resolved.revises);
    let stack_task = match stack {
        Some(name) => crate::stack::find(&tx, ws, name)?.map(|s| s.carrier),
        None => None,
    };
    let labelled = goal::apply_add(&tx, labels, id, design_task, stack_task)?;
    let position = joining
        .as_ref()
        .map(|s| crate::stack::append_new_task(&tx, s, id))
        .transpose()?;
    let joined = design_join
        .map(|j| crate::stack::apply_design_join(&tx, j, id))
        .transpose()?;
    crate::prompt_test::assign_new_task(&tx, id, ws, kind)?;
    tx.commit()?;
    decisions::record_chat(&ctx.conn, id, "task add");
    outln!("T-{id}");
    crate::design::print_added(&ctx.conn, id)?;
    labelled.print(&ctx.conn, id)?;
    if let (Some(s), Some(p)) = (&joining, position) {
        outln!("stack {} (s{}), position {p}", s.name, s.id);
    }
    if let Some(j) = &joined {
        if j.created {
            outln!(
                "stack {} (s{}), stack task T-{}, position {}",
                j.stack.name,
                j.stack.id,
                j.stack.carrier,
                j.position
            );
        } else {
            outln!(
                "stack {} (s{}), position {}",
                j.stack.name,
                j.stack.id,
                j.position
            );
        }
    }
    if let Some(b) = &bound {
        bind::print_bound(&format!("T-{id}"), b);
    }
    Ok(())
}

pub fn task_list(
    ctx: &mut Ctx,
    workspace: Option<&str>,
    all: bool,
    mine: bool,
    json: bool,
) -> Result<()> {
    ctx.sync(None);
    let ws = if all || (mine && workspace.is_none()) {
        None
    } else {
        Some(list_scope(&ctx.conn, workspace)?)
    };
    let ws = ws.as_ref();
    let held = match hint::refresh(&ctx.conn, ws) {
        Ok(h) => Some(h),
        Err(e) => {
            errln!("sr: warning: cleanup hint skipped: {e:#}");
            None
        }
    };
    let mut rows = view::tasks(&ctx.conn, ws)?;
    if let Err(e) = hint::annotate(&ctx.conn, &mut rows, held.as_ref()) {
        errln!("sr: warning: cleanup hint skipped: {e:#}");
    }
    for r in rows.iter_mut().filter(|r| r.kind == "stack") {
        let id: i64 = r.id.trim_start_matches("T-").parse().unwrap_or_default();
        let flag = crate::stack::of_carrier(&ctx.conn, id)
            .ok()
            .flatten()
            .and_then(|st| crate::ready::flag_reason(&ctx.conn, &st).ok().flatten());
        r.stack_note = flag.or_else(|| {
            crate::stack_cleanup::landed_note(&ctx.conn, id, Path::new(&r.repo))
                .ok()
                .flatten()
        });
    }
    if mine {
        let ids: Vec<String> = bind::mine_tasks(&ctx.conn, &bind::mine_run(ctx)?)?
            .into_iter()
            .map(|id| format!("T-{id}"))
            .collect();
        rows.retain(|r| ids.contains(&r.id));
    }
    if json {
        outln!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        outln!("no tasks");
        if let Some(line) = crate::watch::stale_timer_line(&ctx.conn, ws)? {
            outln!("{line}");
        }
        return Ok(());
    }
    outln!(
        "{:<6} {:<16} {:<6} {:<20} {:<5} TITLE",
        "ID",
        "STATUS",
        "KIND",
        "STAGE",
        "NEED"
    );
    let footers = hint::footers(&rows, &scope_paths(&ctx.conn));
    let show_repo = ws.is_some_and(|s| s.ids().len() > 1);
    for r in rows {
        let waits = if r.waits.is_empty() {
            String::new()
        } else {
            format!("  [{}]", r.waits.join(","))
        };
        let need = if r.needs_you > 0 {
            r.needs_you.to_string()
        } else {
            "-".into()
        };
        let waits = if r.suspect_steps.is_empty() {
            waits
        } else {
            let steps: Vec<String> = r.suspect_steps.iter().map(usize::to_string).collect();
            format!("{waits}  suspect:{}", steps.join(","))
        };
        let waits = if r.waived_steps.is_empty() {
            waits
        } else {
            let steps: Vec<String> = r.waived_steps.iter().map(usize::to_string).collect();
            format!("{waits}  waived:{}", steps.join(","))
        };
        let waits = match &r.design {
            Some(d) if d.outdated && !matches!(r.status, Status::Done | Status::Canceled) => {
                format!("{waits}  design:old")
            }
            _ => waits,
        };
        let waits = match &r.stack {
            Some(st) => format!("{waits}  stack:{}", st.short()),
            None => waits,
        };
        let waits = if show_repo {
            let name = Path::new(&r.repo)
                .file_name()
                .map_or_else(|| r.repo.clone(), |n| n.to_string_lossy().into_owned());
            format!("{waits}  repo:{name}")
        } else {
            waits
        };
        let waits = match &r.run {
            Some(run) => format!("{waits}  @{run}"),
            None => waits,
        };
        let waits = if r.cleanup_eligible == Some(true) {
            format!("{waits}  CLEAN")
        } else {
            waits
        };
        let waits = r
            .watches
            .iter()
            .fold(waits, |acc, w| format!("{acc}  {}", w.short()));
        let waits = match &r.stack_note {
            Some(n) => format!("{waits}  ({n})"),
            None => waits,
        };
        outln!(
            "{:<6} {:<16} {:<6} {:<20} {:<5} {}{}",
            r.id,
            r.status.as_str(),
            r.kind,
            r.stage.map_or("-", |s| s.as_str()),
            need,
            crate::design::escape(&r.title),
            waits
        );
    }
    for f in footers {
        outln!("{f}");
    }
    for f in crate::watch::attention_footers(&ctx.conn, ws)? {
        outln!("{f}");
    }
    if let Some(line) = crate::watch::stale_timer_line(&ctx.conn, ws)? {
        outln!("{line}");
    }
    Ok(())
}

pub fn task_show(ctx: &mut Ctx, task: &str, json: bool) -> Result<()> {
    ctx.sync(None);
    let id = store::parse_task_id(task)?;
    require_task(&ctx.conn, id)?;
    let row = view::tasks(&ctx.conn, None)?
        .into_iter()
        .find(|r| r.id == format!("T-{id}"))
        .context("task vanished")?;
    let brief: String =
        ctx.conn
            .query_row("SELECT brief FROM task WHERE id = ?1", params![id], |r| {
                r.get(0)
            })?;
    let questions = view::questions(&ctx.conn, Some(id), None, false, None)?;
    let events = view::events(&ctx.conn, id, 30)?;
    let pipeline = flow::pipeline_view(&ctx.conn, id)?;
    let decisions = decisions::view(&ctx.conn, id)?;
    let doc = doc::view(&ctx.conn, &ctx.data_dir(), id)?;
    let design = crate::design::task_design(&ctx.conn, id)?;
    let design_doc = crate::design::design_doc_view(&ctx.conn, id)?;
    let attempts = view::attempts(&ctx.conn, id)?;
    let mut decided = crate::interrupt::decided(&ctx.conn, id)?;
    let check = crate::check::recorded_for(&ctx.conn, id)?;
    let work_map = goal::task_view(&ctx.conn, id)?;
    let usage_total = view::usage_total(&attempts);
    let extras = crate::extras::rows(&ctx.conn, id)?;
    let hooks_state: Option<String> = ctx
        .conn
        .query_row(
            "SELECT body FROM task_event WHERE task_id = ?1 AND kind = 'worker_hooks'
             ORDER BY id DESC LIMIT 1",
            params![id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let recording_off = hooks_state
        .as_deref()
        .is_some_and(|b| b != "on" && !b.starts_with("on; applies"));
    let (_, target) = task_title_and_workspace(&ctx.conn, id)?;
    let current = current_workspace(&ctx.conn).unwrap_or_else(|e| {
        errln!("sr: warning: {e:#}");
        None
    });
    let elsewhere = match &current {
        Some(c) => !project::same_scope(&ctx.conn, c.id, target.id)?,
        None => true,
    };
    let run_chat = row.run.as_deref().map(|r| bind::chat_status(ctx, r));
    // Nothing runs in jj `off` mode, and a closed task's worktree is not a worry.
    let jj_on = crate::jj::mode_of_task(&ctx.conn, id)? != crate::jj::Mode::Off;
    let rewritten = if jj_on && !matches!(row.status.as_str(), "done" | "canceled") {
        crate::jj::rewritten(&ctx.conn, id)?
    } else {
        None
    };
    let (base, base_kind, base_task): (Option<String>, String, Option<i64>) = ctx.conn.query_row(
        "SELECT base, base_kind, base_task_id FROM task WHERE id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let base_task = base_task.map(|p| format!("T-{p}"));
    if json {
        let mut task = serde_json::to_value(&row)?;
        if let Some(o) = task.as_object_mut() {
            o.insert("base".into(), base.clone().into());
            o.insert("base_kind".into(), base_kind.clone().into());
            o.insert("base_task".into(), base_task.clone().into());
        }
        let mut v = serde_json::json!({
            "task": task, "run_chat": run_chat, "brief": brief, "questions": questions, "events": events,
            "pipeline": pipeline,
            "decisions": decisions,
            "doc": doc,
            "design": design, "design_doc": design_doc,
            "decided": decided,
            "design_check": check.as_ref().map(|c| c.view(&ctx.conn)).transpose()?,
            "attempts": attempts, "usage_total": usage_total,
            "extra_worktrees": extras,
            "worker_hooks": hooks_state,
            "workspace": {"path": target.path, "orca_id": target.orca_id},
            "current_workspace": current.as_ref().map(|c| &c.path),
            "other_workspace": elsewhere,
        });
        if jj_on && let Some(o) = v.as_object_mut() {
            let rw = rewritten.as_ref().map(|r| {
                serde_json::json!({
                    "branch": r.branch, "worktree": r.worktree, "head": r.head, "tip": r.tip,
                })
            });
            o.insert("branch_rewritten".into(), rw.into());
        }
        work_map.add_json(&mut v);
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if elsewhere {
        let here = current.map_or_else(|| "no sr workspace".to_owned(), |c| c.to_string());
        outln!("!! {} is in workspace {target}; you are in {here}", row.id);
        outln!(
            "!! changing it from here needs --confirm-workspace {}\n",
            target.path
        );
    }
    outln!(
        "{}  {}  [{}] {}",
        row.id,
        row.status,
        row.kind,
        crate::design::escape(&row.title)
    );
    outln!("workspace  {target}");
    work_map.print();
    if let (Some(run), Some(chat)) = (&row.run, run_chat) {
        outln!("run       {run} (bound with --local-bind; chat {chat})");
    }
    if let Some(w) = &row.worktree {
        outln!("worktree   {w} ({})", row.branch.as_deref().unwrap_or("-"));
    }
    if let Some(rw) = &rewritten {
        outln!("!! branch  {}", rw.director_text());
    }
    if let Some(st) = &row.stack {
        let what = match (st.carrier, st.position, &st.fixes) {
            (true, _, _) => format!("the stack task, {} layer(s)", st.layers),
            (_, Some(k), _) => format!("position {k} of {}", st.layers),
            (_, None, Some(t)) => format!("fix of {t}"),
            _ => "member".to_owned(),
        };
        outln!(
            "stack      {} (s{}, {}) {what}{}",
            st.name,
            st.id,
            st.stack_task,
            if st.open { "" } else { ", closed" }
        );
    }
    if let Some(b) = &base {
        let after = base_task
            .as_ref()
            .map_or_else(String::new, |t| format!(", after {t}"));
        outln!("base       {b} ({base_kind}{after})");
    }
    if let Some(u) = &row.pr_url {
        outln!("pr         {}", crate::design::escape(u));
    }
    if !row.waits.is_empty() {
        outln!("waiting on {}", row.waits.join(", "));
    }
    if let Some(w) = &row.last_worker {
        outln!(
            "worker     {} {} state={} liveness={} outcome={}",
            crate::design::escape(&w.dispatch_id),
            crate::design::escape(w.agent.as_deref().unwrap_or("-")),
            crate::design::escape(w.state.as_deref().unwrap_or("-")),
            crate::design::escape(w.liveness.as_deref().unwrap_or("-")),
            crate::design::escape(w.outcome.as_deref().unwrap_or("-"))
        );
    }
    if let Some(p) = &pipeline {
        flow::print_pipeline(p);
    }
    if let Some(d) = &decisions {
        decisions::print_view(d);
    }
    if let Some(d) = &doc {
        doc::print_view(d);
    }
    if matches!(row.kind.as_str(), "build" | "debug") {
        outln!(
            "plan approval {}{}",
            row.plan_approval,
            if row.plan_approval == "auto" {
                " (a passing plan review approves, unless an interrupt rule applies)"
            } else {
                ""
            }
        );
    }
    // The check report below prints its deviations and choices.
    if check.is_some() {
        decided.retain(|d| !matches!(d.kind, "deviation" | "choice"));
    }
    crate::interrupt::print_decided(&decided);
    if let Some(c) = &check {
        for line in c.lines(&ctx.conn)? {
            outln!("{}", crate::design::escape(&line));
        }
    }
    match (&design, &design_doc) {
        (Some(d), _) => {
            for line in d.lines(true) {
                outln!("{line}");
            }
        }
        (None, Some(v)) => {
            outln!(
                "design doc {}",
                match (&v.revises, &v.replaced_by) {
                    (Some(r), Some(n)) => format!("revises {r}, replaced by {n}"),
                    (Some(r), None) => format!("revises {r}"),
                    (None, Some(n)) => format!("replaced by {n}"),
                    (None, None) => "(no earlier or later revision)".to_owned(),
                }
            );
        }
        (None, None) if matches!(row.kind.as_str(), "build" | "debug") => {
            outln!("design     none (added before designs)");
        }
        (None, None) => {}
    }
    if !attempts.is_empty() {
        outln!("\nattempts:");
        for a in &attempts {
            let ran = a
                .usage
                .ran()
                .map_or_else(String::new, |m| format!("ran {m}  "));
            outln!(
                "  {:<14} {:<9} {} effort {} {}  {ran}{}",
                a.dispatch_id,
                a.role,
                crate::design::escape(a.model.as_deref().unwrap_or("-")),
                crate::design::escape(a.effort.as_deref().unwrap_or("-")),
                crate::design::escape(a.outcome.as_deref().unwrap_or("-")),
                a.usage.describe()
            );
        }
        let unknown = match usage_total.unknown_attempts {
            0 => String::new(),
            n => format!(", {n} attempt(s) without usage"),
        };
        outln!(
            "  usage total {}{unknown}",
            usage::tokens_line(&usage_total.tokens)
        );
    }
    if !extras.is_empty() || recording_off {
        outln!("\nextra worktrees (recorded by the worker hooks):");
        if recording_off {
            outln!(
                "  the worker hooks were not on for this task ({}), so a worktree a worker made is not recorded or cleaned up",
                crate::design::escape_inline(hooks_state.as_deref().unwrap_or(""))
            );
        }
        for line in crate::extras::show_lines(&extras) {
            outln!("  {line}");
        }
    }
    if !brief.trim().is_empty() {
        outln!("\nbrief:\n{}", crate::design::escape(brief.trim_end()));
    }
    if !questions.is_empty() {
        outln!("\nquestions:");
        for q in &questions {
            let state = question_state_words(q, "      ").unwrap_or_else(|| "OPEN".to_owned());
            outln!(
                "  {} ({}) {} -- {}",
                q.id,
                q.kind,
                crate::design::escape_block(&q.text, "      "),
                state
            );
        }
    }
    outln!("\nevents:");
    for e in &events {
        outln!(
            "  {} {:<14} {:<12} {}",
            e.at,
            e.kind,
            e.actor,
            crate::design::escape_block(e.body.as_deref().unwrap_or(""), "      ")
        );
    }
    Ok(())
}

/// The workspace path a cleanup rerun must confirm, when this action crossed into it (D-11).
pub(crate) fn rerun_workspace(
    conn: &Connection,
    id: i64,
    cross: &Option<String>,
) -> Result<Option<String>> {
    if cross.is_none() {
        return Ok(None);
    }
    Ok(Some(task_title_and_workspace(conn, id)?.1.path))
}

/// What `sr task done` and `sr task cancel` pass to [`task_finish`].
pub struct FinishArgs<'a> {
    pub reason: Option<&'a str>,
    pub keep_worktree: bool,
    pub worker_ended: bool,
    pub confirm: Option<&'a str>,
    /// Cancel only: the task that replaces this one.
    pub replaced_by: Option<&'a str>,
}

/// Closes a task, then cleans up after it (`cleanup::run`); cleanup never blocks the close.
pub fn task_finish(ctx: &mut Ctx, task: &str, kind: &str, args: FinishArgs<'_>) -> Result<()> {
    let FinishArgs {
        reason,
        keep_worktree,
        worker_ended,
        confirm,
        replaced_by,
    } = args;
    if replaced_by.is_some() {
        goal::refuse_worker(&ctx.conn, "sr task cancel --replaced-by")?;
    }
    let id = store::parse_task_id(task)?;
    let fresh = ctx.sync(Some(id));
    require_task(&ctx.conn, id)?;
    let action = if kind == "done" {
        "task done"
    } else {
        "task cancel"
    };
    let cross = check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action,
            confirm,
            implicit: false,
            owner: Owner::Guard,
        },
    )?;
    let st = status::task_status(&ctx.conn, id)?;
    if matches!(st, Status::Done | Status::Canceled) {
        bail!("T-{id} is already {st}");
    }
    if kind == "done" && flow::load_task(&ctx.conn, id)?.kind == "doc" {
        bail!(
            "T-{id} is a doc task: approve its final revision with `sr doc approve`, or \
             `sr task cancel` it"
        );
    }
    if kind == "done" && flow::load_task(&ctx.conn, id)?.kind == "check" {
        bail!(
            "T-{id} is a design check: it closes when its report is recorded; `sr task cancel` \
             drops it"
        );
    }
    let is_stack = flow::is_stack_task(&ctx.conn, id)?;
    if kind == "done"
        && let Some(st) = crate::stack::of_carrier(&ctx.conn, id)?.filter(|s| s.is_design())
    {
        bail!(
            "T-{id} is the stack task of design stack {0}: it closes with its stack, when all the \
             work is on the trunk and no PR is open. `sr stack show {0}` (or `sr watch --once`) \
             closes it then; `sr task cancel` abandons the stack",
            st.name
        );
    }
    if kind == "done" && is_stack {
        let stage = pipeline::derive_stage(&pipeline::load(&ctx.conn, id)?);
        if stage != Some(pipeline::Stage::Pushed) {
            bail!(
                "T-{id} is a stack task at stage {}; it can be marked done once pushed. `sr task \
                 cancel` closes the stack",
                stage.map_or("-", pipeline::Stage::as_str)
            );
        }
    }
    let cancel_plan = match crate::stack::open_membership(&ctx.conn, id)? {
        Some(m) if kind == "done" => bail!("{}", crate::stack::done_refusal(&ctx.conn, id, &m)?),
        Some(_) => crate::stack::plan_cancel(&ctx.conn, id)?,
        None => None,
    };
    let replacement = replaced_by
        .map(|by| goal::plan_replacement(ctx, id, by))
        .transpose()?;
    let rerun_workspace = rerun_workspace(&ctx.conn, id, &cross)?;
    record_cross(&ctx.conn, id, "coordinator", cross)?;
    let waived = if kind == "done" {
        adjudicate::waived_detail(&ctx.conn, id)
    } else {
        None
    };
    let detail = match (reason, &waived) {
        (Some(r), Some(w)) => Some(format!("{r} ({w})")),
        (None, Some(w)) => Some(w.clone()),
        (r, None) => r.map(str::to_owned),
    };
    let design_stack = if kind == "canceled" {
        crate::stack::of_carrier(&ctx.conn, id)?.filter(|s| s.is_design())
    } else {
        None
    };
    let after_push = design_stack
        .clone()
        .filter(|s| crate::stack::is_pushed(&ctx.conn, s.id).unwrap_or(false));
    let mut merged_done: Vec<i64> = Vec::new();
    match &cancel_plan {
        Some(plan) => crate::stack::cancel_member(
            &mut ctx.conn,
            plan,
            id,
            detail.as_deref(),
            replacement.as_ref(),
        )?,
        None if after_push.is_some() => {
            let st = after_push.as_ref().expect("checked");
            let r = crate::stack::cancel_design_after_push(
                &mut ctx.conn,
                st,
                detail.as_deref(),
                replacement.as_ref(),
            )?;
            merged_done.clone_from(&r.done);
            for t in &r.done {
                outln!("T-{t} done (its PR merged and its work is on the trunk)");
            }
            for t in &r.canceled {
                outln!(
                    "T-{t} canceled (its work was in a pushed layer); its worktree stays until \
                     `sr task cleanup T-{t}`"
                );
            }
            if !r.open_prs.is_empty() {
                outln!(
                    "sr does not close PRs: close {} on GitHub",
                    r.open_prs
                        .iter()
                        .map(|n| format!("#{n}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        None => {
            let tx = rusqlite::Transaction::new_unchecked(
                &ctx.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            store::add_event(&tx, id, None, kind, "coordinator", detail.as_deref(), None)?;
            if let Some(r) = &replacement {
                goal::write_replacement(&tx, r)?;
            }
            tx.commit()?;
        }
    }
    outln!("T-{id} {kind}");
    store::print_held(&store::take_held());
    if let Some(w) = &waived {
        outln!("{w}");
    }
    if kind == "canceled" && is_stack {
        for line in crate::stack::freed_lines(&ctx.conn, id)? {
            outln!("{line}");
        }
    }
    if kind == "done" {
        // Before cleanup can delete the branch whose work is looked for.
        if let Err(e) = crate::check::probe_landing(&ctx.conn, id, None) {
            errln!("sr: warning: could not look for T-{id}'s work on the trunk: {e:#}");
        }
    }
    for line in crate::check::due_lines(&ctx.conn, &[id]) {
        outln!("{line}");
    }
    crate::rerun::remove_task_scratch(&ctx.conn, id);
    let confirm = rerun_flag(&rerun_workspace);
    let report = cleanup::run(
        &ctx.conn,
        &ctx.orca,
        id,
        &cleanup::Options {
            keep_worktree,
            orca_state_fresh: fresh,
            worker_ended,
            rerun_workspace,
            deadline: None,
            to_stderr: false,
            expect_tip: None,
            scan: Default::default(),
            remote_layers: false,
            stack_task: false,
        },
    );
    if let Some(st) = &design_stack
        && let Ok(path) = ctx.conn.query_row::<String, _, _>(
            "SELECT path FROM workspace WHERE id = ?1",
            params![st.workspace_id],
            |r| r.get(0),
        )
    {
        crate::assemble::drop_keep_refs(Path::new(&path), st.id);
    }
    if kind == "done" {
        crate::watch::on_done(ctx, &[id]);
    }
    crate::watch::on_done(ctx, &merged_done);
    if kind == "done"
        && is_stack
        && let Some(st) = crate::stack::of_carrier(&ctx.conn, id)?
    {
        outln!(
            "run `sr stack cleanup {}` to delete merged layer branches on origin",
            st.name
        );
    }
    if !report.failed.is_empty() {
        bail!(
            "T-{id} is {kind}, but cleanup failed at {}; {}",
            report.failed.join(", "),
            report.next_step(&format!(
                "sr task cleanup T-{id}{}{confirm}",
                cleanup::keep_remote(is_stack)
            ))
        );
    }
    Ok(())
}

/// The `--confirm-workspace` a rerun hint needs, if any.
pub(crate) fn rerun_flag(rerun_workspace: &Option<String>) -> String {
    rerun_workspace
        .as_deref()
        .map_or_else(String::new, |w| format!(" --confirm-workspace {w}"))
}

/// What `sr task cleanup T-n` and `sr stack cleanup` pass to [`task_cleanup`].
pub struct CleanupArgs<'a> {
    pub keep_worktree: bool,
    pub worker_ended: bool,
    /// Keep a stack task's layer branches on origin; refused for any other task.
    pub keep_remote: bool,
    pub confirm: Option<&'a str>,
}

/// Reruns cleanup for a closed task, e.g. after a skip; same steps and events as close. For a
/// stack task it also deletes the merged layer branches on origin, unless `keep_remote`.
pub fn task_cleanup(ctx: &mut Ctx, task: &str, args: CleanupArgs) -> Result<()> {
    let id = store::parse_task_id(task)?;
    let fresh = ctx.sync(Some(id));
    require_task(&ctx.conn, id)?;
    let is_stack = flow::is_stack_task(&ctx.conn, id)?;
    if args.keep_remote && !is_stack {
        bail!("--keep-remote applies only to the cleanup of a stack task; T-{id} is not one");
    }
    if is_stack {
        crate::stack_cleanup::refuse_worker(ctx, "sr task cleanup")?;
    }
    let cross = check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action: "task cleanup",
            confirm: args.confirm,
            implicit: false,
            owner: Owner::Guard,
        },
    )?;
    let st = status::task_status(&ctx.conn, id)?;
    if !matches!(st, Status::Done | Status::Canceled) {
        bail!("T-{id} is {st}; close it with `sr task done` or `sr task cancel`");
    }
    let rerun_workspace = rerun_workspace(&ctx.conn, id, &cross)?;
    record_cross(&ctx.conn, id, "coordinator", cross)?;
    let confirm = rerun_flag(&rerun_workspace);
    let report = cleanup::run(
        &ctx.conn,
        &ctx.orca,
        id,
        &cleanup::Options {
            keep_worktree: args.keep_worktree,
            orca_state_fresh: fresh,
            worker_ended: args.worker_ended,
            rerun_workspace,
            deadline: None,
            to_stderr: false,
            expect_tip: None,
            scan: Default::default(),
            remote_layers: is_stack && !args.keep_remote,
            stack_task: false,
        },
    );
    if !report.failed.is_empty() {
        bail!(
            "cleanup of T-{id} failed at {}; {}",
            report.failed.join(", "),
            report.next_step(&format!(
                "sr task cleanup T-{id}{}{confirm}",
                cleanup::keep_remote(is_stack && args.keep_remote)
            ))
        );
    }
    Ok(())
}

/// Cleans up every done or canceled task of a workspace that has something left, then prints
/// what was removed and what was kept and why. Tasks kept with `--keep-worktree` are left alone.
pub fn task_cleanup_all(ctx: &mut Ctx, confirm: Option<&str>) -> Result<()> {
    if let Some(why) = crate::worker::context_at(&ctx.conn, &cwd_top()?)? {
        bail!("sr task cleanup --all is a Director command, and this looks like a worker: {why}");
    }
    let scope = list_scope(&ctx.conn, confirm)?;
    let fresh = ctx.sync(None);
    let scan = cleanup::ScanCell::default();
    let (mut cleaned, mut kept, mut nothing_left, mut failed) =
        (Vec::new(), Vec::new(), 0, Vec::new());
    for row in view::tasks(&ctx.conn, Some(&scope))? {
        if !matches!(row.status, Status::Done | Status::Canceled) {
            continue;
        }
        let id = store::parse_task_id(&row.id)?;
        if cleanup::leftovers(&ctx.conn, id)?.is_empty() {
            nothing_left += 1;
            continue;
        }
        if cleanup::kept_on_request(&ctx.conn, id)? {
            kept.push((
                id,
                format!(
                    "kept on request (--keep-worktree); run `sr task cleanup T-{id}{}` to remove it",
                    cleanup::keep_remote(flow::is_stack_task(&ctx.conn, id)?)
                ),
            ));
            continue;
        }
        let cross = check_workspace(
            ctx,
            id,
            &CrossWorkspace {
                action: "task cleanup",
                confirm,
                implicit: false,
                owner: Owner::Skip("bulk housekeeping"),
            },
        )?;
        let rerun_workspace = rerun_workspace(&ctx.conn, id, &cross)?;
        record_cross(&ctx.conn, id, "coordinator", cross)?;
        outln!("T-{id}");
        let report = cleanup::run(
            &ctx.conn,
            &ctx.orca,
            id,
            &cleanup::Options {
                keep_worktree: false,
                orca_state_fresh: fresh,
                worker_ended: false,
                rerun_workspace,
                deadline: None,
                to_stderr: false,
                expect_tip: None,
                scan: scan.clone(),
                remote_layers: false,
                stack_task: false,
            },
        );
        if !report.failed.is_empty() {
            failed.push(format!("T-{id} at {}", report.failed.join(", ")));
        }
        let left = cleanup::leftovers(&ctx.conn, id)?;
        if left.is_empty() && report.failed.is_empty() && !report.terminals_held {
            cleaned.push((id, removed_line(&report)));
        } else {
            kept.push((id, format!("kept: {}", why_kept(&report, id))));
        }
    }
    let selected = cleaned.len() + kept.len();
    outln!(
        "summary  {selected} task(s): {} cleaned up, {} kept{}",
        cleaned.len(),
        kept.len(),
        if nothing_left > 0 {
            format!("; {nothing_left} done or canceled task(s) had nothing left")
        } else {
            String::new()
        }
    );
    let mut lines: Vec<(i64, String)> = cleaned.into_iter().chain(kept).collect();
    lines.sort_by_key(|l| l.0);
    for (id, line) in lines {
        outln!("  T-{id:<5} {line}");
    }
    crate::feature::cleanup_worktrees(ctx, scope.ids())?;
    if !failed.is_empty() {
        bail!("cleanup failed for {}; see above", failed.join("; "));
    }
    Ok(())
}

/// `removed worktree, branch, trust; build 13.2 GB` from a cleanup that took its steps.
fn removed_line(report: &cleanup::Report) -> String {
    let taken: Vec<&str> = report
        .steps
        .iter()
        .filter(|s| s.outcome == "taken" && s.step != "terminals" && s.step != "build")
        .map(|s| s.step.as_str())
        .collect();
    let mut line = if taken.is_empty() {
        "nothing left to remove".to_owned()
    } else {
        format!("removed {}", taken.join(", "))
    };
    let freed = report
        .steps
        .iter()
        .filter(|s| s.step == "build" && s.outcome == "taken")
        .find_map(|s| {
            let end = s.detail.find(" freed)")?;
            let start = s.detail[..end].rfind('(')?;
            Some(s.detail[start + 1..end].to_owned())
        });
    if let Some(f) = freed {
        line.push_str(&format!("; build {f}"));
    }
    line
}

/// The first reason a step kept something, on one line.
fn why_kept(report: &cleanup::Report, id: i64) -> String {
    let consequence =
        |d: &str| d.contains("its worktree remains") || d.contains("the worktree remains");
    let step = report
        .steps
        .iter()
        .find(|s| s.step == "terminals" && s.outcome != "taken" && report.terminals_held)
        .or_else(|| {
            // The stack task's layer refs and origin branches come after what the worktree kept.
            ["worktree|extra_worktree|branch|trust", "layers", "remote"]
                .iter()
                .find_map(|group| {
                    report.steps.iter().find(|s| {
                        group.split('|').any(|g| g == s.step)
                            && s.outcome != "taken"
                            && !consequence(&s.detail)
                            && !s.detail.ends_with("is already gone")
                    })
                })
        });
    let Some(step) = step else {
        return format!("see the step lines above or `sr task show T-{id}`");
    };
    let one = step.detail.lines().next().unwrap_or_default();
    match one.char_indices().nth(240) {
        Some((i, _)) => format!("{}…", &one[..i]),
        None => one.to_owned(),
    }
}

// ---- config -------------------------------------------------------------------------------

pub fn config_show(json: bool) -> Result<()> {
    let c = config::load()?;
    let entries = c.entries();
    let target = c.build.target_root_state();
    let sccache = c.build.sccache_state();
    if json {
        let target_json = match &target {
            config::TargetRoot::On(r) => serde_json::json!({"state": "on", "root": r}),
            config::TargetRoot::Off(why) => serde_json::json!({"state": "off", "reason": why}),
        };
        let sccache_json = match &sccache {
            config::Sccache::On { bin, dir, size } => {
                serde_json::json!({"state": "on", "bin": bin, "dir": dir, "size": size})
            }
            config::Sccache::Off(why) => serde_json::json!({"state": "off", "reason": why}),
        };
        let v = serde_json::json!({
            "path": c.path, "exists": c.exists, "settings": entries,
            "build_target_dir": target_json, "build_sccache": sccache_json,
        });
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let state = if c.exists {
        "exists"
    } else {
        "not found; defaults apply"
    };
    outln!("config  {} ({state})", c.path.display());
    outln!("{:<30} {:<24} SOURCE", "KEY", "VALUE");
    for e in entries {
        outln!("{:<30} {:<24} {}", e.key, e.value, e.source.as_str());
    }
    match &target {
        config::TargetRoot::On(r) => outln!("build target dir: on ({})", r.display()),
        config::TargetRoot::Off(why) => outln!("build target dir: off ({why})"),
    }
    outln!("build sccache: {}", sccache.describe());
    if c.orca_bin.is_empty()
        && let Some(cli) = std::env::var_os("ORCA_CLI_COMMAND").filter(|v| !v.is_empty())
    {
        outln!(
            "hint: orca.bin is unset; a shell outside Orca (cron, a timer) needs `sr config set \
             orca.bin {}`",
            cli.to_string_lossy()
        );
    }
    Ok(())
}

pub fn config_set(key: &str, value: &str) -> Result<()> {
    let path = config::path()?;
    config::set(&path, key, value)?;
    outln!("{key} = {value} in {}", path.display());
    Ok(())
}

// ---- task start ---------------------------------------------------------------------------

pub struct StartArgs {
    pub agent: String,
    pub base: Option<String>,
    /// `--base-local`: start from this local branch, nothing fetched.
    pub base_local: Option<String>,
    /// `--after`: start from the branch of this task, nothing fetched.
    pub after: Option<String>,
    pub fresh: bool,
    /// Bind the task to this chat's Orca run first (`--local-bind`).
    pub local_bind: bool,
    /// Allow `local_bind` to replace a run another chat bound.
    pub take: bool,
    pub confirm_workspace: Option<String>,
    pub overrides: config::Overrides,
}

struct StartRow {
    ws_run: Option<String>,
    title: String,
    kind: String,
    legacy: bool,
    brief: String,
    worktree: Option<String>,
    branch: Option<String>,
    ws_path: String,
    run_id: Option<String>,
    ws_id: i64,
    repo_path: String,
    remote: Option<String>,
    default_base: String,
}

/// Where a new worktree starts.
enum BaseChoice {
    /// The repo's base, fetched from origin when there is one.
    Default,
    /// `--base`: `origin/<name>` when there is an origin, else the local branch.
    Remote(String),
    /// `--base-local`: `refs/heads/<name>`, nothing fetched.
    Local(String),
    /// `--after`: the recorded branch of another task, nothing fetched.
    After { task: i64, branch: String },
    /// A design stack's member: the top of the latest assembly, nothing fetched. `assembly` is
    /// its number.
    Assembled {
        trunk: String,
        commit: String,
        assembly: i64,
    },
}

impl BaseChoice {
    fn is_local(&self) -> bool {
        matches!(self, BaseChoice::Local(_) | BaseChoice::After { .. })
    }
}

/// The workspace and repo of `id`.
fn workspace_and_repo(conn: &Connection, id: i64) -> Result<(i64, i64)> {
    Ok(conn.query_row(
        "SELECT w.id, w.repo_id FROM task t JOIN workspace w ON w.id = t.workspace_id
         WHERE t.id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// Resolves and checks the base `args` ask for, reading only; a refusal changes nothing.
/// The second value is the `cross_workspace` event body for an `--after` task in another
/// workspace; the third says which stack default applied, for the `worktree_created` event.
fn resolve_base(
    ctx: &Ctx,
    id: i64,
    args: &StartArgs,
    repo: &Path,
    default_base: &str,
) -> Result<(BaseChoice, Option<String>, Option<String>)> {
    if args.after.is_some() || crate::stack::start_default(&ctx.conn, id)?.is_some() {
        crate::jj::refuse_stacks_in_workers(&ctx.conn, workspace_and_repo(&ctx.conn, id)?.1)?;
    }
    if (args.base.is_some() || args.base_local.is_some())
        && let Some(st) = crate::stack::open_design_stack_of(&ctx.conn, id)?
    {
        bail!(
            "T-{id} is in design stack {}: it starts from the top of the latest assembly, or \
             the trunk when there is none, so --base and --base-local are refused. To build on \
             another member, use `--after T-n`",
            st.name
        );
    }
    if let Some(name) = &args.base {
        flow::check_base_name(repo, name)?;
        return Ok((BaseChoice::Remote(name.clone()), None, None));
    }
    if let Some(name) = &args.base_local {
        flow::check_base_name(repo, name)?;
        if !git::ref_exists(repo, &format!("refs/heads/{name}")) {
            bail!("no local branch {name}");
        }
        return Ok((BaseChoice::Local(name.clone()), None, None));
    }
    if let Some(after) = &args.after {
        let pred = store::parse_task_id(after)?;
        if let Some(st) = crate::stack::open_design_stack_of(&ctx.conn, id)?
            && crate::stack::membership(&ctx.conn, pred)?.is_none_or(|m| m.stack.id != st.id)
        {
            bail!(
                "T-{id} is in design stack {}; --after must name another member of it, and \
                 T-{pred} is not one",
                st.name
            );
        }
        let (choice, cross) =
            resolve_after(ctx, id, pred, args.confirm_workspace.as_deref(), repo)?;
        return Ok((choice, cross, None));
    }
    match crate::stack::start_default(&ctx.conn, id)? {
        Some(crate::stack::StartDefault::Assembled {
            stack,
            trunk,
            commit,
            assembly,
        }) => {
            flow::check_base_name(repo, &trunk)?;
            let note = format!(
                "stack {stack}: the top of assembly {assembly} ({})",
                crate::assemble::short(&commit)
            );
            Ok((
                BaseChoice::Assembled {
                    trunk,
                    commit,
                    assembly,
                },
                None,
                Some(note),
            ))
        }
        None => Ok((BaseChoice::Default, None, None)),
        Some(crate::stack::StartDefault::Trunk { stack, trunk }) => {
            flow::check_base_name(repo, &trunk)?;
            let note = format!("stack {stack}: trunk {trunk}");
            let choice = if trunk == default_base {
                BaseChoice::Default
            } else {
                BaseChoice::Remote(trunk)
            };
            Ok((choice, None, Some(note)))
        }
        Some(crate::stack::StartDefault::After { stack, pred }) => {
            let started: bool = ctx.conn.query_row(
                "SELECT branch IS NOT NULL FROM task WHERE id = ?1",
                params![pred],
                |r| r.get(0),
            )?;
            if !started {
                bail!("T-{id} is after T-{pred} in stack {stack}; start T-{pred} first");
            }
            let (choice, cross) = resolve_after(ctx, id, pred, None, repo)?;
            Ok((
                choice,
                cross,
                Some(format!("stack {stack}: after T-{pred}")),
            ))
        }
    }
}

/// `--after <pred>`: the predecessor's recorded branch, with the checks that make it a base.
fn resolve_after(
    ctx: &Ctx,
    id: i64,
    pred: i64,
    confirm: Option<&str>,
    repo: &Path,
) -> Result<(BaseChoice, Option<String>)> {
    require_task(&ctx.conn, pred)?;
    if pred == id {
        bail!("T-{id} cannot start after itself");
    }
    let (own_ws, own_repo) = workspace_and_repo(&ctx.conn, id)?;
    let (pred_ws, pred_repo) = workspace_and_repo(&ctx.conn, pred)?;
    if pred_repo != own_repo {
        bail!("T-{pred} is in another repo; its branch is not in this one");
    }
    let st = status::task_status(&ctx.conn, pred)?;
    if st == Status::Canceled {
        bail!("T-{pred} is canceled");
    }
    let (kind, branch): (String, Option<String>) = ctx.conn.query_row(
        "SELECT kind, branch FROM task WHERE id = ?1",
        params![pred],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if kind == "doc" {
        bail!("T-{pred} is a doc task; its branch is not work to build on");
    }
    let branch = branch.with_context(|| {
        format!("T-{pred} has no branch (it has not started), so nothing to start after")
    })?;
    if !git::ref_exists(repo, &format!("refs/heads/{branch}")) {
        bail!("T-{pred}'s branch {branch} no longer exists");
    }
    let cross = if pred_ws == own_ws {
        None
    } else {
        check_workspace(
            ctx,
            pred,
            &CrossWorkspace {
                action: &format!("task start --after T-{pred}"),
                confirm,
                implicit: false,
                owner: Owner::Skip("it only reads the predecessor; the started task is guarded"),
            },
        )?
    };
    Ok((BaseChoice::After { task: pred, branch }, cross))
}

pub fn task_start(ctx: &mut Ctx, task: &str, args: StartArgs) -> Result<()> {
    start_task(ctx, task, args, None)
}

/// `sr task start` as a watch runs it: the approved options, the watch's workspace named
/// instead of read from the current directory, and no sync (the watcher read Orca already).
pub(crate) fn task_start_for_watch(
    ctx: &mut Ctx,
    id: i64,
    args: StartArgs,
    workspace_id: i64,
) -> Result<()> {
    start_task(ctx, &format!("T-{id}"), args, Some(workspace_id))
}

fn start_task(ctx: &mut Ctx, task: &str, args: StartArgs, acting: Option<i64>) -> Result<()> {
    if acting.is_none() {
        ctx.sync(None);
    }
    let id = store::parse_task_id(task)?;
    require_task(&ctx.conn, id)?;
    if let Some(ws) = acting
        && workspace_and_repo(&ctx.conn, id)?.0 != ws
    {
        bail!("T-{id} is not in the watch's workspace");
    }
    // `--confirm-workspace` can only name one workspace: with a predecessor elsewhere it names
    // the predecessor's, so the task itself must already be in the current workspace.
    let mut own_confirm = args.confirm_workspace.as_deref();
    if let Some(after) = &args.after
        && let Ok(pred) = store::parse_task_id(after)
        && store::task_exists(&ctx.conn, pred)?
    {
        let (own_ws, own_repo) = workspace_and_repo(&ctx.conn, id)?;
        let (pred_ws, pred_repo) = workspace_and_repo(&ctx.conn, pred)?;
        if pred_repo == own_repo && pred_ws != own_ws {
            if current_workspace(&ctx.conn)?.is_none_or(|c| c.id != own_ws) {
                bail!(
                    "T-{pred} is in another workspace than T-{id}, and --confirm-workspace can \
                     name only one; start T-{id} from its own workspace to confirm T-{pred}'s"
                );
            }
            own_confirm = None;
        }
    }
    let cross = if acting.is_some() {
        None
    } else {
        check_workspace(
            ctx,
            id,
            &CrossWorkspace {
                action: "task start",
                confirm: own_confirm,
                implicit: false,
                owner: Owner::Guard,
            },
        )?
    };
    let st = status::task_status(&ctx.conn, id)?;
    if matches!(st, Status::Done | Status::Canceled) {
        bail!("T-{id} is {st}");
    }
    args.overrides.validate()?;
    crate::jj::refuse_agent_in_workers(&ctx.conn, id, &args.agent)?;
    match flow::load_task(&ctx.conn, id)?.kind.as_str() {
        "stack" => bail!("T-{id} is a stack task; it gets a worktree at assembly"),
        "check" => bail!("T-{id} is a design check; `sr task advance T-{id}` starts its checker"),
        _ => {}
    }
    let (has_worktree, repo_path, default_base): (bool, String, String) = ctx.conn.query_row(
        "SELECT t.worktree IS NOT NULL, r.path, r.default_base
         FROM task t JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
         WHERE t.id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if has_worktree && (args.base_local.is_some() || args.after.is_some()) {
        bail!(
            "T-{id} already has a worktree; the base is fixed when the worktree is created, so \
             --base-local and --after cannot change it"
        );
    }
    let (choice, base_cross, stack_note) = if has_worktree {
        (BaseChoice::Default, None, None)
    } else {
        resolve_base(ctx, id, &args, Path::new(&repo_path), &default_base)?
    };
    let mut args = args;
    if let Some(stage) = status::load_facts(&ctx.conn, id)?.stage {
        use crate::pipeline::Stage;
        match stage {
            Stage::AwaitingBuild => {
                bind_and_guard(ctx, id, &args, acting.is_some())?;
                record_cross(&ctx.conn, id, "coordinator", cross)?;
                crate::decisions::record_chat(&ctx.conn, id, "task start");
                let t = flow::load_task(&ctx.conn, id)?;
                return flow::advance(ctx, &t, &args.agent, None, false, &args.overrides);
            }
            Stage::PlanChanges | Stage::StuckNoPlan | Stage::DocChanges | Stage::StuckNoDoc
                if !status::load_facts(&ctx.conn, id)?
                    .attempts
                    .iter()
                    .any(|a| a.is_running()) =>
            {
                args.fresh = true;
            }
            Stage::Planning
            | Stage::Building
            | Stage::Reviewing
            | Stage::Validating
            | Stage::Adjudicating
            | Stage::Writing => {
                bail!("T-{id} already has a worker running (stage {stage})")
            }
            Stage::PlanApproval | Stage::PlanChanges | Stage::DocApproval | Stage::DocChanges => {
                bail!("T-{id} is at stage {stage}; `sr task show T-{id}` says what it waits for")
            }
            Stage::StepInvalid => bail!(
                "T-{id} is at stage step_invalid: a validation step is wrong or an adjudication \
                 left it to the user. `sr task show T-{id}` shows it and the answer to record \
                 (`sr validate accept` or `sr validate revise`)"
            ),
            other => bail!(
                "T-{id} is at stage {other} of its pipeline; use `sr task advance T-{id}` \
                 (`sr task show T-{id}` says what comes next)"
            ),
        }
    }
    crate::prompt_test::refuse_overrides(&ctx.conn, id, &args.overrides)?;
    bind_and_guard(ctx, id, &args, acting.is_some())?;
    record_cross(&ctx.conn, id, "coordinator", cross)?;
    if let Some(b) = base_cross {
        errln!("sr: starting T-{id} after a task in another workspace: {b}");
        store::add_event(
            &ctx.conn,
            id,
            None,
            "cross_workspace",
            "coordinator",
            Some(&b),
            None,
        )?;
    }
    crate::decisions::record_chat(&ctx.conn, id, "task start");
    let mut stage = "load";
    let res = start_steps(ctx, id, &args, &choice, stack_note.as_deref(), &mut stage);
    if let Err(e) = &res {
        let body = format!("{stage}: {e:#}");
        if let Err(log_err) =
            store::add_event(&ctx.conn, id, None, "start_failed", "sr", Some(&body), None)
        {
            errln!("sr: warning: could not record start_failed: {log_err:#}");
        }
    }
    res
}

/// `--local-bind`, then the guard for a task bound to another chat's run; both before sr
/// changes anything else.
fn bind_and_guard(ctx: &mut Ctx, id: i64, args: &StartArgs, fired: bool) -> Result<()> {
    if args.local_bind {
        bind::bind_local(ctx, id, args.take)?;
    }
    let t = flow::load_task(&ctx.conn, id)?;
    if fired {
        bind::guard_task_fired(ctx, &t)
    } else {
        bind::guard_task(ctx, &t)
    }
}

/// The steps of `task start`; `stage` names the step in progress for the failure event.
fn start_steps(
    ctx: &mut Ctx,
    id: i64,
    args: &StartArgs,
    choice: &BaseChoice,
    stack_note: Option<&str>,
    stage: &mut &'static str,
) -> Result<()> {
    let t = ctx.conn.query_row(
        "SELECT t.title, t.kind, t.brief, t.worktree, t.branch, w.path,
                coalesce(t.orca_run_id, w.orca_run_id), w.id,
                r.path, r.remote, r.default_base, t.legacy, w.orca_run_id
         FROM task t JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
         WHERE t.id = ?1",
        params![id],
        |r| {
            Ok(StartRow {
                ws_run: r.get(12)?,
                legacy: r.get(11)?,
                title: r.get(0)?,
                kind: r.get(1)?,
                brief: r.get(2)?,
                worktree: r.get(3)?,
                branch: r.get(4)?,
                ws_path: r.get(5)?,
                run_id: r.get(6)?,
                ws_id: r.get(7)?,
                repo_path: r.get(8)?,
                remote: r.get(9)?,
                default_base: r.get(10)?,
            })
        },
    )?;
    let run_id = t
        .run_id
        .clone()
        .context("workspace has no Orca run; rerun `sr init`")?;
    let task_ref = format!("T-{id}");
    let repo = Path::new(&t.repo_path);

    let (worktree, branch) = match (&t.worktree, &t.branch) {
        (Some(w), Some(b)) => {
            if !Path::new(w).is_dir() {
                bail!(
                    "{task_ref}'s worktree {w} is missing; sr will not recreate it over existing state"
                );
            }
            (w.clone(), b.clone())
        }
        _ => {
            *stage = "create_worktree";
            create_worktree(ctx, id, &t, repo, choice, stack_note)?
        }
    };

    attach_worktree(
        ctx,
        &Attach {
            id,
            ws_id: t.ws_id,
            repo_root: &t.repo_path,
            worktree: &worktree,
            ws_path: &t.ws_path,
            display: &format!("{task_ref}: {}", t.title),
            rerun: &format!("sr task start {task_ref}"),
        },
        stage,
    )?;

    type Prev = (
        i64,
        String,
        Option<String>,
        status::AttemptFacts,
        Option<String>,
        Option<String>,
    );
    let prev: Option<Prev> = ctx
        .conn
        .query_row(
            "SELECT id, orca_dispatch_id, orca_task_id, outcome, orca_state, liveness, config_role,
                    orca_run_id
             FROM attempt WHERE task_id = ?1
               AND coalesce(role, '') NOT IN ('round_decider', 'design_checker')
             ORDER BY id DESC LIMIT 1",
            params![id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    status::AttemptFacts::from_columns(r, 3)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )
        .optional()?;
    let (retry, retry_role) = match prev {
        Some((_, _, Some(_), facts, _, prev_run))
            if !args.fresh
                && facts.is_failed()
                && prev_run.as_ref().or(t.ws_run.as_ref()) != Some(&run_id) =>
        {
            let was = prev_run.or_else(|| t.ws_run.clone()).unwrap_or_default();
            outln!(
                "fresh     run changed since the last attempt ({was} -> {run_id}); Orca cannot \
                 retry across runs"
            );
            (None, None)
        }
        // A retry reuses the old spec, which would miss the answers to the task's interrupts.
        Some((aid, dispatch, Some(orca_task), facts, role, _))
            if !args.fresh
                && facts.is_failed()
                && crate::interrupt::of_task(&ctx.conn, id)?.is_empty() =>
        {
            let role = role
                .as_deref()
                .and_then(ConfigRole::parse)
                .unwrap_or(ConfigRole::Builder);
            (Some((aid, dispatch, orca_task)), Some(role))
        }
        _ => (None, None),
    };
    let pipeline = pipeline::uses_pipeline(&t.kind, t.legacy);
    let doc = t.kind == "doc";
    // A replan still waiting for its plan goes into the new author's spec.
    let replan = if pipeline {
        let facts = pipeline::load(&ctx.conn, id)?;
        crate::rounds::replan_block(&ctx.conn, id, &facts)?
    } else {
        None
    };
    // The old spec of a retry would miss it.
    let (retry, retry_role) = match replan {
        Some(_) => (None, None),
        None => (retry, retry_role),
    };

    *stage = "config";
    let cfg = config::load()?;
    let builder = args.overrides.apply(cfg.role(ConfigRole::Builder))?;
    let mut change = None;
    let setting = match retry_role {
        Some(ConfigRole::Planner) if pipeline => {
            crate::prompt_test::planner_setting(&ctx.conn, id, &cfg, &args.overrides)?
        }
        Some(r) => args.overrides.apply(cfg.role(r))?,
        None if doc => args.overrides.apply(cfg.role(ConfigRole::Planner))?,
        None if pipeline => {
            let a = crate::prompt_test::author(&ctx.conn, id, &cfg, &args.overrides)?;
            change = a.change;
            a.setting
        }
        None => builder,
    };
    let plan_only = setting.role == ConfigRole::Planner;
    let jj_workers = crate::jj::tip_mode(&ctx.conn, id)? == crate::jj::Mode::Workers;
    let rules = lean::rules(&cfg.lean)?;

    let spec = match &retry {
        Some(_) => None,
        None => {
            *stage = "write_spec";
            let target =
                crate::reclaim::target_for_start(&ctx.conn, &cfg.build, id, &t.kind, &t.repo_path);
            let target_dir = match &target {
                crate::reclaim::TargetUse::Dir(p) => Some(p.to_string_lossy().into_owned()),
                crate::reclaim::TargetUse::Off(_) => None,
            };
            let target_dir = target_dir.as_deref();
            let replan_info = replan.as_ref().map(|(rev, sha, block)| spec::ReplanInfo {
                rev: *rev,
                sha,
                block,
            });
            let author = replan_info.as_ref().map(spec::AuthorBlock::Replan);
            let design = crate::design::writer_info(&ctx.conn, id)?;
            let spec = if doc {
                spec::render_doc_writer(
                    &spec::TaskInfo {
                        house_rules: rules.as_deref(),
                        task_ref: &task_ref,
                        title: &t.title,
                        kind: &t.kind,
                        worktree: &worktree,
                        branch: &branch,
                        brief: &t.brief,
                        target_dir: None,
                        local_base: None,
                        jj_workers: false,
                    },
                    "",
                    design
                        .as_ref()
                        .map(|r| spec::DesignDocInfo {
                            revises: r.as_deref(),
                        })
                        .as_ref(),
                )?
            } else if plan_only {
                spec::render_planner_for(
                    &spec::TaskInfo {
                        house_rules: rules.as_deref(),
                        task_ref: &task_ref,
                        title: &t.title,
                        kind: &t.kind,
                        worktree: &worktree,
                        branch: &branch,
                        brief: &t.brief,
                        target_dir,
                        local_base: None,
                        jj_workers,
                    },
                    author.as_ref(),
                    change,
                )?
            } else if pipeline {
                spec::render_builder_plan_for(
                    &spec::TaskInfo {
                        house_rules: rules.as_deref(),
                        task_ref: &task_ref,
                        title: &t.title,
                        kind: &t.kind,
                        worktree: &worktree,
                        branch: &branch,
                        brief: &t.brief,
                        target_dir,
                        local_base: None,
                        jj_workers,
                    },
                    author.as_ref(),
                    change,
                )?
            } else {
                spec::render(&spec::SpecInput {
                    house_rules: rules.as_deref(),
                    task_ref: &task_ref,
                    title: &t.title,
                    kind: &t.kind,
                    worktree: &worktree,
                    branch: &branch,
                    brief: &t.brief,
                    target_dir,
                })?
            };
            let spec = if pipeline {
                spec::with_interrupts(&ctx.conn, id, spec, spec::Audience::Maker, true, None)?
            } else {
                spec
            };
            Some(write_spec(&ctx.data_dir(), &task_ref, &spec)?)
        }
    };
    *stage = "worker_start";
    let started = dispatch_worker(
        ctx,
        &Dispatch {
            task_id: id,
            run_as: RunAs::setting(&setting),
            worktree: &worktree,
            run_id: &run_id,
            role: Role::Builder,
            spec_path: spec.as_deref(),
            task_title: if doc {
                format!("{task_ref}: doc {}", t.title)
            } else if plan_only {
                format!("{task_ref}: plan {}", t.title)
            } else {
                format!("{task_ref}: {}", t.title)
            },
            retry: retry.as_ref().map(|(a, d, o)| (*a, d.as_str(), o.as_str())),
            placement: Placement::Agent {
                agent: &args.agent,
                keep_open: pipeline && !plan_only,
            },
            plan_id: None,
            doc_id: None,
            base_sha: None,
            base_pin: None,
            head_sha: None,
            untracked_at_start: None,
            decision_snapshot_id: None,
        },
    )?;
    outln!("{task_ref} {}", started.what);
    if let Some((rev, _, _)) = &replan {
        let t = flow::load_task(&ctx.conn, id)?;
        let how = format!("sent to a fresh author {}", started.dispatch_id);
        crate::rounds::record_sent(&ctx.conn, &t, Some(started.attempt_id), *rev, &how)?;
    }
    outln!(
        "role      {} on {} effort {} ({})",
        setting.role,
        setting.model,
        setting.effort,
        setting.source_label()
    );
    outln!("lean      {}", started.lean);
    outln!("hooks     {}", started.hooks);
    outln!("build     {}", started.build);
    outln!("worktree  {worktree} ({branch})");
    outln!("dispatch  {}", started.dispatch_id);
    Ok(())
}

/// Where a worker runs: a new agent terminal, or the terminal of an earlier worker.
pub(crate) enum Placement<'a> {
    Agent { agent: &'a str, keep_open: bool },
    Terminal(&'a str),
}

/// The config role a worker starts as, and the model and effort it runs on. A worker placed
/// in a reused terminal inherits that session's model; Orca takes no `--model` with
/// `--terminal`.
#[derive(Debug, Clone)]
pub(crate) struct RunAs {
    pub role: ConfigRole,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Where the setting came from, when sr passes it to Orca.
    pub source: Option<String>,
}

impl RunAs {
    pub fn setting(s: &config::Setting) -> Self {
        RunAs {
            role: s.role,
            model: Some(s.model.clone()),
            effort: Some(s.effort.clone()),
            source: Some(s.source_label()),
        }
    }

    pub fn inherited(role: ConfigRole, model: Option<String>, effort: Option<String>) -> Self {
        RunAs {
            role,
            model,
            effort,
            source: None,
        }
    }

    fn describe(&self) -> String {
        format!(
            "model={} effort={} ({}, {})",
            self.model.as_deref().unwrap_or("-"),
            self.effort.as_deref().unwrap_or("-"),
            self.role,
            self.source
                .as_deref()
                .unwrap_or("inherited from the terminal")
        )
    }

    /// What to change when Orca refuses a start that passed `--model`/`--effort`.
    fn refusal_hint(&self) -> Option<String> {
        let source = self.source.as_deref()?;
        Some(format!(
            "Orca refused the start with --model {} --effort {} ({} setting from {source}). If \
             that model does not take that effort, change it with \"sr config set {}.effort \
             <level>\" or pass --effort",
            self.model.as_deref().unwrap_or("-"),
            self.effort.as_deref().unwrap_or("-"),
            self.role,
            self.role
        ))
    }
}

pub(crate) struct Dispatch<'a> {
    pub task_id: i64,
    pub run_as: RunAs,
    pub worktree: &'a str,
    pub run_id: &'a str,
    pub role: Role,
    /// `None` only with `retry`, which reuses the failed Orca task's spec.
    pub spec_path: Option<&'a Path>,
    pub task_title: String,
    /// `(attempt id, dispatch id, Orca task id)` of the failed attempt to retry.
    pub retry: Option<(i64, &'a str, &'a str)>,
    pub placement: Placement<'a>,
    pub plan_id: Option<i64>,
    /// The doc revision a doc reviewer judges.
    pub doc_id: Option<i64>,
    pub base_sha: Option<&'a str>,
    /// The base a reviewer or validator was told to compare against.
    pub base_pin: Option<&'a flow::PinnedBase>,
    pub head_sha: Option<&'a str>,
    /// JSON list of loose untracked files when a reviewer or validator starts.
    pub untracked_at_start: Option<&'a str>,
    /// The decision log a reviewer was given (D-24).
    pub decision_snapshot_id: Option<i64>,
}

pub(crate) struct Started {
    pub attempt_id: i64,
    pub dispatch_id: String,
    pub what: &'static str,
    /// What the lean step did, as `sr task start` prints it.
    pub lean: String,
    /// What registering the worker hooks did, as `sr task start` prints it.
    pub hooks: String,
    /// sccache and the target directory, as `sr task start` prints them.
    pub build: String,
}

/// Runs `worker-start` and records the attempt. A start Orca reports failed is recorded,
/// its terminal released, and returned as an error.
pub(crate) fn dispatch_worker(ctx: &mut Ctx, d: &Dispatch<'_>) -> Result<Started> {
    if let Placement::Agent { agent, .. } = &d.placement {
        crate::jj::refuse_agent_in_workers(&ctx.conn, d.task_id, agent)?;
    }
    let task_ref = format!("T-{}", d.task_id);
    let cfg = config::load()?;
    lean::rules(&cfg.lean)?;
    let (kind, repo_path): (String, String) = ctx.conn.query_row(
        "SELECT t.kind, r.path FROM task t JOIN workspace w ON w.id = t.workspace_id
         JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
        params![d.task_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let target =
        crate::reclaim::target_for_start(&ctx.conn, &cfg.build, d.task_id, &kind, &repo_path);
    let sccache = cfg.build.sccache_state();
    let mut build_env: Vec<(String, String)> = Vec::new();
    if let crate::reclaim::TargetUse::Dir(p) = &target {
        build_env.push((
            "CARGO_TARGET_DIR".to_owned(),
            p.to_string_lossy().into_owned(),
        ));
    }
    build_env.extend(sccache.env());
    let hook_cmd = if cfg.hooks.enabled {
        Some(crate::hook::sr_path())
    } else {
        None
    };
    let hook_cmd_text = match &hook_cmd {
        Some(Ok(c)) => Some(c.as_str()),
        _ => None,
    };
    let (lean, env_out, mut hooks_out) = lean::prepare_with_env(
        Path::new(d.worktree),
        &cfg.lean,
        &lean::accounts_from_env(),
        &ctx.conn,
        d.task_id,
        &build_env,
        hook_cmd_text,
    );
    if let Some(Err(e)) = &hook_cmd {
        hooks_out = crate::hook::Outcome::Skipped(format!("{e:#}"));
    }
    if let lean::Outcome::Skipped(why) = &lean {
        errln!("sr: lean settings skipped for {task_ref}: {why}");
    }
    if let crate::hook::Outcome::Skipped(why) = &hooks_out {
        errln!("sr: worker hooks skipped for {task_ref}: {why}");
    }
    let hooks_line = match &d.placement {
        Placement::Agent { agent, .. } if *agent != "claude" => hooks_out.line(Some(agent), false),
        Placement::Terminal(_) => hooks_out.line(None, true),
        Placement::Agent { .. } => hooks_out.line(None, false),
    };
    let mut build = format!("{}; {}", sccache.start_line(), target.line());
    match (&env_out, &d.placement) {
        (lean::EnvOutcome::Skipped(why), _) => {
            build.push_str(&format!("; not applied: {why}"));
        }
        (lean::EnvOutcome::Written, Placement::Agent { agent, .. }) if *agent != "claude" => {
            build.push_str(&format!(
                "; {agent} does not read .claude/settings.local.json, so it keeps ./target"
            ));
        }
        (lean::EnvOutcome::Written, Placement::Terminal(_)) => {
            build.push_str("; applies if the reused terminal runs Claude Code");
        }
        _ => {}
    }
    let mut cmd: Vec<String> = vec!["orchestration".into(), "worker-start".into()];
    match (d.retry, d.spec_path) {
        (Some((_, dispatch, orca_task)), _) => cmd.extend([
            "--task".into(),
            orca_task.to_owned(),
            "--retry-of".into(),
            dispatch.to_owned(),
        ]),
        (None, Some(path)) => cmd.extend([
            "--spec-file".into(),
            path.to_string_lossy().into_owned(),
            "--task-title".into(),
            d.task_title.clone(),
        ]),
        (None, None) => bail!("internal: a new worker needs a spec"),
    }
    cmd.extend(["--worktree".into(), format!("path:{}", d.worktree)]);
    let agent = match d.placement {
        Placement::Agent { agent, keep_open } => {
            cmd.extend(["--agent".into(), agent.to_owned()]);
            if keep_open {
                cmd.push("--keep-open".into());
            }
            if let (Some(m), Some(e)) = (&d.run_as.model, &d.run_as.effort) {
                cmd.extend(["--model".into(), m.clone(), "--effort".into(), e.clone()]);
            }
            Some(agent)
        }
        Placement::Terminal(handle) => {
            cmd.extend(["--terminal".into(), handle.to_owned()]);
            None
        }
    };
    cmd.extend(["--run".into(), d.run_id.to_owned(), "--json".into()]);

    let hint = match d.placement {
        Placement::Agent { .. } => d.run_as.refusal_hint(),
        Placement::Terminal(_) => None,
    };
    let raw = ctx.orca.run_raw(&cmd)?;
    let ws = match orca::parse_worker_start(&raw.stdout) {
        Ok(ws) => ws,
        Err(e) => {
            let e = if raw.status.success() {
                e
            } else {
                match &hint {
                    Some(h) => anyhow::anyhow!("{}\n{h}", raw.failure_message()),
                    None => anyhow::anyhow!("{}", raw.failure_message()),
                }
            };
            return Err(e.context(format!("starting a worker for {task_ref}")));
        }
    };
    let failed = !raw.status.success() || ws.reported_failure();
    let label = match &d.placement {
        Placement::Agent { agent, .. } => (*agent).to_owned(),
        Placement::Terminal(h) => format!("terminal {h}"),
    };

    let tx = ctx.conn.transaction()?;
    tx.execute(
        "INSERT INTO attempt(task_id, orca_dispatch_id, orca_task_id, retry_of, agent, spec_path,
                             orca_state, outcome, failed_stage, last_error, role, plan_id,
                             base_sha, head_sha, untracked_at_start, config_role, model, effort,
                             terminal, lean, doc_id, base_pin_sha, base_pin_ref,
                             base_pin_local, base_pin_at, base_pin_source, orca_run_id,
                             decision_snapshot_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28)",
        params![
            d.task_id,
            ws.dispatch_id,
            ws.task_id,
            d.retry.map(|r| r.0),
            agent,
            d.spec_path.map(|p| p.to_string_lossy().into_owned()),
            failed.then(|| ws.state.clone().unwrap_or_else(|| "failed".into())),
            failed.then_some("failed"),
            ws.failed_stage,
            ws.last_error,
            (d.role != Role::Builder).then(|| d.role.as_str()),
            d.plan_id,
            d.base_sha,
            d.head_sha,
            d.untracked_at_start,
            d.run_as.role.as_str(),
            d.run_as.model,
            d.run_as.effort,
            match d.placement {
                Placement::Terminal(h) => Some(h),
                Placement::Agent { .. } => None,
            },
            lean.label(),
            d.doc_id,
            d.base_pin.map(|b| &b.sha),
            d.base_pin.map(|b| &b.refname),
            d.base_pin.map(|b| b.local),
            d.base_pin.map(|b| &b.at),
            d.base_pin.map(|b| b.source.as_str()),
            d.run_id,
            d.decision_snapshot_id,
        ],
    )?;
    let aid = tx.last_insert_rowid();
    let what = match (failed, d.retry.is_some(), d.role) {
        (true, _, _) => "start failed",
        (false, true, _) => "retry started",
        (false, false, Role::Builder) => "worker started",
        (false, false, Role::Reviewer) => "reviewer started",
        (false, false, Role::Validator) => "validator started",
        (false, false, Role::Adjudicator) => "adjudicator started",
        (false, false, Role::PlanReviewer) => "plan reviewer started",
        (false, false, Role::RoundDecider) => "round decider started",
        (false, false, Role::DesignChecker) => "design checker started",
    };
    let detail = if failed {
        format!(
            "{what}: {} ({label}) {} failedStage={} lastError={}",
            ws.dispatch_id,
            d.run_as.describe(),
            ws.failed_stage.as_deref().unwrap_or("-"),
            ws.last_error.as_deref().unwrap_or("-")
        )
    } else {
        format!(
            "{what}: {} ({label}) {}",
            ws.dispatch_id,
            d.run_as.describe()
        )
    };
    let kind = if failed {
        "attempt_failed"
    } else {
        "attempt_started"
    };
    store::add_event(&tx, d.task_id, Some(aid), kind, "sr", Some(&detail), None)?;
    store::add_event(
        &tx,
        d.task_id,
        Some(aid),
        "worker_hooks",
        "sr",
        Some(&hooks_line),
        None,
    )?;
    tx.commit()?;

    if failed {
        if let Some(rd) = &ws.release_dispatch {
            let released = ctx.orca.run([
                "orchestration",
                "worker-release",
                "--dispatch",
                rd.as_str(),
                "--json",
            ]);
            let note = match &released {
                Ok(_) => format!("released the terminal of {rd}"),
                Err(e) => format!("worker-release {rd} failed: {e:#}"),
            };
            if released.is_err() {
                errln!("sr: warning: {note}");
            }
            store::add_event(
                &ctx.conn,
                d.task_id,
                Some(aid),
                "worker_released",
                "sr",
                Some(&note),
                None,
            )?;
        }
        bail!(
            "{task_ref}: worker start failed at {} ({}); recorded as attempt {}, the next start retries it{}",
            ws.failed_stage.as_deref().unwrap_or("unknown stage"),
            ws.last_error.as_deref().unwrap_or("no error given"),
            ws.dispatch_id,
            hint.map(|h| format!("\n{h}")).unwrap_or_default()
        );
    }
    Ok(Started {
        attempt_id: aid,
        dispatch_id: ws.dispatch_id,
        what,
        lean: lean.line(),
        hooks: hooks_line,
        build,
    })
}

/// How long the "is the base only local?" probe may take after a failed fetch.
const HINT_PROBE: Duration = Duration::from_secs(15);

/// The remote start ref for `base`, fetched from origin; the error says how to use a local
/// branch instead when origin positively has no such branch and a local one exists.
pub(crate) fn fetch_remote_base(repo: &Path, base: &str) -> Result<String> {
    let r = format!("origin/{base}");
    let fetched = git::run(repo, &["fetch", "--quiet", "origin", base]);
    if fetched.is_ok() && git::ref_exists(repo, &format!("refs/remotes/{r}")) {
        return Ok(r);
    }
    let mut msg = match fetched {
        Err(e) => format!("{e:#}"),
        Ok(_) => format!("{r} does not exist after fetch"),
    };
    if git::ref_exists(repo, &format!("refs/heads/{base}"))
        && git::origin_lacks_branch(repo, base, Instant::now() + HINT_PROBE)
    {
        msg.push_str(&format!(
            "; to start from the local branch, pass `--base-local {base}` (or `--after T-n`)"
        ));
    }
    bail!(msg)
}

fn create_worktree(
    ctx: &Ctx,
    id: i64,
    t: &StartRow,
    repo: &Path,
    choice: &BaseChoice,
    stack_note: Option<&str>,
) -> Result<(String, String)> {
    let slug = crate::jj::workspace_name(id);
    let branch = format!("sr/{slug}");
    let worktree = repo.join(".claude/worktrees").join(&slug);
    if worktree.exists() {
        bail!(
            "{} already exists; sr will not reuse a path it did not record",
            worktree.display()
        );
    }
    let (base, start_ref) = match choice {
        BaseChoice::Assembled { trunk, commit, .. } => (trunk.as_str(), commit.clone()),
        BaseChoice::Local(name) => (name.as_str(), format!("refs/heads/{name}")),
        BaseChoice::After { branch, .. } => (branch.as_str(), format!("refs/heads/{branch}")),
        BaseChoice::Default | BaseChoice::Remote(_) => {
            let base = match choice {
                BaseChoice::Remote(name) => name.as_str(),
                _ => t.default_base.as_str(),
            };
            let start_ref = if t.remote.is_some() {
                fetch_remote_base(repo, base)?
            } else {
                if !git::ref_exists(repo, base) {
                    bail!("base {base} does not exist and the repo has no origin");
                }
                base.to_owned()
            };
            (base, start_ref)
        }
    };
    let wt = worktree.to_string_lossy().into_owned();
    let start_sha = git::run(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{start_ref}^{{commit}}"),
        ],
    )?;
    let mode = crate::jj::mode_of_task(&ctx.conn, id)?;
    if mode == crate::jj::Mode::Workers {
        crate::jj::add_workspace(repo, &slug, &branch, &worktree, &start_sha)?;
    } else {
        git::run(
            repo,
            &[
                "worktree",
                "add",
                "--no-track",
                "-b",
                &branch,
                &wt,
                &start_sha,
            ],
        )?;
    }
    let (kind, base_task) = match choice {
        BaseChoice::After { task, .. } => ("local", Some(*task)),
        c if c.is_local() => ("local", None),
        _ => ("remote", None),
    };
    let from = if choice.is_local() {
        format!("local {base} ({start_sha})")
    } else {
        start_ref
    };
    let after = base_task.map_or_else(String::new, |p| format!(", after T-{p}"));
    let after = match stack_note {
        Some(n) => format!("{after}; {n}"),
        None => after,
    };
    let tx = ctx.conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE task SET worktree = ?2, branch = ?3, base = ?4, base_kind = ?5,
                         base_task_id = ?6, start_sha = ?7, pinned_sha = ?8
         WHERE id = ?1",
        params![
            id,
            wt,
            branch,
            base,
            kind,
            base_task,
            start_sha,
            (mode == crate::jj::Mode::Workers).then_some(&start_sha)
        ],
    )?;
    // A design stack's member remembers the assembled commit it started from, or the trunk's.
    if let Some(st) = crate::stack::open_design_stack_of(&tx, id)?
        && matches!(
            choice,
            BaseChoice::Default | BaseChoice::Remote(_) | BaseChoice::Assembled { .. }
        )
    {
        let assembly = match choice {
            BaseChoice::Assembled { assembly, .. } => Some(*assembly),
            _ => None,
        };
        crate::assemble::keep_ref(repo, st.id, &start_sha)?;
        crate::stack::record_base(
            &tx,
            &st,
            id,
            &start_sha,
            assembly,
            crate::stack::BaseHow::Start,
        )?;
    }
    store::add_event(
        &tx,
        id,
        None,
        "worktree_created",
        "sr",
        Some(&format!("{wt} ({branch} from {from}){after}")),
        None,
    )?;
    tx.commit()?;
    Ok((wt, branch))
}

/// What `attach_worktree` needs to know about a task's worktree.
pub(crate) struct Attach<'a> {
    pub id: i64,
    pub ws_id: i64,
    pub repo_root: &'a str,
    pub worktree: &'a str,
    pub ws_path: &'a str,
    /// Orca's display name for the worktree.
    pub display: &'a str,
    /// The command that retries this, for the error when Orca never finds the worktree.
    pub rerun: &'a str,
}

/// Trusts the worktree in every configured Claude account, waits for Orca to discover it and
/// parents it under the workspace; `stage` names the step in progress for a failure event.
pub(crate) fn attach_worktree(ctx: &Ctx, a: &Attach, stage: &mut &'static str) -> Result<()> {
    *stage = "trust";
    trust_everywhere(ctx, a.id, a.ws_id, a.repo_root, a.worktree)?;

    *stage = "orca_discover_worktree";
    let worktree = a.worktree;
    let selector = format!("path:{worktree}");
    let budget = orca::wait_budget();
    orca::retry_until(budget, orca::is_selector_not_found, || {
        ctx.orca.json([
            "worktree",
            "show",
            "--worktree",
            selector.as_str(),
            "--json",
        ])
    })
    .map_err(|e| {
        if orca::is_selector_not_found(&e) {
            e.context(format!(
                "Orca did not pick up the worktree {worktree} within {}s; rerun `{}`",
                budget.as_secs(),
                a.rerun
            ))
        } else {
            e.context(format!("looking up {worktree} in Orca"))
        }
    })?;

    *stage = "orca_worktree_set";
    let set_parent = |parent: &str| {
        ctx.orca.run([
            "worktree",
            "set",
            "--worktree",
            selector.as_str(),
            "--parent-worktree",
            parent,
            "--display-name",
            a.display,
            "--json",
        ])
    };
    if let Some(feature_wt) = crate::feature::parent_for(&ctx.conn, a.id)? {
        match set_parent(&format!("path:{feature_wt}")) {
            Ok(_) => return Ok(()),
            Err(e) => {
                let body = format!("{feature_wt}: {e:#}");
                errln!(
                    "sr: warning: Orca refused the feature worktree as parent ({e:#}); grouping \
                     under the workspace instead"
                );
                store::add_event(
                    &ctx.conn,
                    a.id,
                    None,
                    "feature_parent_fallback",
                    "sr",
                    Some(&body),
                    None,
                )?;
            }
        }
    }
    let parent = format!("path:{}", a.ws_path);
    orca::retry_until(budget, orca::is_selector_not_found, || {
        set_parent(parent.as_str())
    })?;
    Ok(())
}

fn trust_everywhere(ctx: &Ctx, id: i64, ws_id: i64, repo_root: &str, worktree: &str) -> Result<()> {
    let configs: Vec<String> = ctx
        .conn
        .prepare("SELECT path FROM workspace_claude_config WHERE workspace_id = ?1 ORDER BY path")?
        .query_map(params![ws_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if configs.is_empty() {
        errln!(
            "sr: warning: no Claude configs recorded at `sr init`; the worker may stop at the trust prompt"
        );
        return Ok(());
    }
    let mut trusted = 0;
    for c in &configs {
        match trust::trust_worktree(Path::new(c), repo_root, worktree) {
            Ok(_) => trusted += 1,
            Err(e) if e.downcast_ref::<trust::RootUntrusted>().is_some() => {
                errln!("sr: warning: {e}");
                store::add_event(
                    &ctx.conn,
                    id,
                    None,
                    "trust_skipped",
                    "sr",
                    Some(&e.to_string()),
                    None,
                )?;
            }
            Err(e) => return Err(e),
        }
    }
    if trusted == 0 {
        bail!(
            "no configured Claude account trusts {repo_root}; trust the repo root in Claude first"
        );
    }
    store::add_event(
        &ctx.conn,
        id,
        None,
        "trusted",
        "sr",
        Some(&format!("{worktree} in {trusted} config(s)")),
        None,
    )?;
    Ok(())
}

pub(crate) fn write_spec(data_dir: &Path, task_ref: &str, spec: &str) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = data_dir.join("specs");
    db::create_private_dir(&dir)?;
    let path = dir.join(format!("{task_ref}-{}.md", spec::random_hex(4)?));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    f.write_all(spec.as_bytes())?;
    f.sync_all()?;
    Ok(path)
}

// ---- answer / note ------------------------------------------------------------------------

pub fn answer(
    ctx: &mut Ctx,
    question: &str,
    text: Option<&str>,
    needs: Option<&str>,
    confirm: Option<&str>,
) -> Result<()> {
    ctx.sync(None);
    let qid = store::parse_question_id(question)?;
    type QuestionRef = (i64, String, Option<String>, Option<String>, Option<i64>);
    let row: Option<QuestionRef> = ctx
        .conn
        .query_row(
            "SELECT q.task_id, q.orca_message_id, q.answer, w.orca_run_id, q.attempt_id
             FROM question q
             JOIN task t ON t.id = q.task_id JOIN workspace w ON w.id = t.workspace_id
             WHERE q.id = ?1",
            params![qid],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((task_id, msg_id, existing, ws_run, attempt)) = row else {
        bail!("no such question Q-{qid}")
    };
    let recorded;
    let text = match (needs, text) {
        (Some(n), None) => {
            recorded = crate::needs::recorded_answer(
                &ctx.conn,
                n,
                crate::needs::Kind::Question,
                qid,
                task_id,
            )?;
            recorded.as_str()
        }
        (Some(_), Some(_)) => bail!("pass the answer text or --needs N-n, not both"),
        (None, Some(t)) => t,
        (None, None) => bail!("give the user's answer, or --needs N-n to use the one recorded"),
    };
    let action = format!("answer Q-{qid}");
    let cross = check_workspace(
        ctx,
        task_id,
        &CrossWorkspace {
            action: &action,
            confirm,
            implicit: false,
            owner: Owner::Skip("answer applies the reply rule below"),
        },
    )?;
    crate::needs::guard_answer(
        &ctx.conn,
        task_id,
        crate::needs::Kind::Question,
        qid,
        &format!("Q-{qid}"),
        text,
    )?;
    if let Some(a) = existing {
        bail!(
            "Q-{qid} is already answered: {}",
            crate::design::escape_block(&a, "  ")
        );
    }
    if let Some(closed) = question_closed_words(&ctx.conn, qid)? {
        bail!("Q-{qid} is closed, not answerable: {closed}");
    }
    if msg_id.is_empty() {
        bail!("Q-{qid} has no Orca message to reply to");
    }
    if text.trim().is_empty() {
        bail!("answer is empty");
    }
    let mut cmd = vec![
        "orchestration",
        "reply",
        "--id",
        &msg_id,
        "--body",
        text,
        "--json",
    ];
    let run = bind::reply_run(&ctx.conn, &msg_id, attempt, ws_run.as_deref())?;
    if let Some(r) = run.as_deref() {
        bind::guard_reply(ctx, &format!("T-{task_id}"), r, ws_run.as_deref())?;
        cmd.extend(["--run", r]);
    }
    if run.is_none() || run.as_deref() == ws_run.as_deref() {
        crate::feature::guard_with(ctx, task_id, &action, run.as_deref())?;
    }
    record_cross(&ctx.conn, task_id, "coordinator", cross)?;
    crate::decisions::record_chat(&ctx.conn, task_id, "answer");
    if let Err(e) = ctx.orca.run(&cmd) {
        return Err(match orca::failure_code(&e) {
            Some(code @ ("dispatch_inactive" | "dispatch_not_found")) => {
                let code = code.to_owned();
                ended_worker_error(ctx, qid, &code)
            }
            _ => e,
        });
    }
    store::record_answer(&ctx.conn, qid, text, "coordinator")?;
    let tx = ctx
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::needs::settle_answer(
        &tx,
        task_id,
        crate::needs::Kind::Question,
        qid,
        &format!("Q-{qid}"),
        text,
    )
    .context("the reply already went to the worker")?;
    tx.commit()?;
    crate::relay::answered_by_hand(&ctx.conn, task_id, qid)?;
    outln!("Q-{qid} answered");
    Ok(())
}

/// How a settled question ended, escaped for printing; `None` while it is open.
fn question_state_words(q: &view::QuestionRow, indent: &str) -> Option<String> {
    if let Some(c) = &q.closed {
        return Some(format!(
            "closed by {} at {}: {}",
            crate::design::escape(c.by.as_deref().unwrap_or("?")),
            crate::design::escape(&c.at),
            crate::design::escape_block(c.reason.as_deref().unwrap_or(""), indent)
        ));
    }
    q.answer
        .as_deref()
        .map(|a| format!("answered: {}", crate::design::escape_block(a, indent)))
}

/// Who closed question `qid` and why, escaped for printing; `None` while it is not closed.
fn question_closed_words(conn: &Connection, qid: i64) -> Result<Option<String>> {
    let row: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT closed_at, closed_by, closed_reason FROM question
             WHERE id = ?1 AND closed_at IS NOT NULL",
            params![qid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(row.map(|(at, by, why)| {
        format!(
            "closed by {} at {at}: {}",
            crate::design::escape(by.as_deref().unwrap_or("?")),
            crate::design::escape_block(why.as_deref().unwrap_or(""), "  ")
        )
    }))
}

/// Why `sr question close` refuses a question.
struct CloseRefusal {
    why: String,
    /// The worker may still be waiting for the answer, so `sr answer` is the route.
    worker_may_wait: bool,
}

/// Why `sr question close` would refuse Q-`qid` now, from sr's own facts; `None` when it would
/// close. A question closes only once its worker has ended and nothing waits on it.
fn question_close_refusal(conn: &Connection, qid: i64) -> Result<Option<CloseRefusal>> {
    type Row = (i64, Option<String>, Option<String>, Option<i64>);
    let row: Option<Row> = conn
        .query_row(
            "SELECT task_id, answer, closed_at, attempt_id FROM question WHERE id = ?1",
            params![qid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((task, answer, closed, attempt)) = row else {
        bail!("no such question Q-{qid}")
    };
    let fixed = |why: String| {
        Ok(Some(CloseRefusal {
            why,
            worker_may_wait: false,
        }))
    };
    if let Some(a) = answer {
        return fixed(format!(
            "Q-{qid} is already answered: {}",
            crate::design::escape_block(&a, "  ")
        ));
    }
    if closed.is_some() {
        let words = question_closed_words(conn, qid)?.unwrap_or_default();
        return fixed(format!("Q-{qid} is already {words}"));
    }
    if let Some(kind) = store::closed_kind(conn, task)? {
        return fixed(format!(
            "T-{task} is already {kind}, so Q-{qid} was already closed with it; a question \
             left open on a closed task is not closed by hand"
        ));
    }
    let Some(attempt) = attempt else {
        return fixed(format!(
            "Q-{qid} has no attempt, so sr cannot tell that its worker ended"
        ));
    };
    let facts = conn.query_row(
        "SELECT outcome, orca_state, liveness FROM attempt WHERE id = ?1",
        params![attempt],
        |r| status::AttemptFacts::from_columns(r, 0),
    )?;
    let waiting: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM wait WHERE question_id = ?1 AND closed_at IS NULL)",
        params![qid],
        |r| r.get(0),
    )?;
    let why = if facts.is_running() {
        format!("sr counts the worker of Q-{qid} as running, so it may still be waiting")
    } else if waiting {
        format!("Q-{qid} still has an open wait, so its worker may still be waiting")
    } else {
        return Ok(None);
    };
    Ok(Some(CloseRefusal {
        why,
        worker_may_wait: true,
    }))
}

/// The error for a reply Orca refused because the dispatch is gone. It names `sr question
/// close` only when sr's own facts, after syncing again, would let it; Orca's code alone does
/// not show the worker ended (D-62).
fn ended_worker_error(ctx: &mut Ctx, qid: i64, code: &str) -> anyhow::Error {
    ctx.sync(None);
    let refusal = match question_close_refusal(&ctx.conn, qid) {
        Ok(r) => r,
        Err(e) => {
            return anyhow::anyhow!(
                "Orca refused the reply ({code}), and sr could not check whether Q-{qid} can be \
                 closed: {e:#}"
            );
        }
    };
    let task = ctx
        .conn
        .query_row(
            "SELECT task_id FROM question WHERE id = ?1",
            params![qid],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0);
    match refusal {
        None => anyhow::anyhow!(
            "Orca refused the reply ({code}) and sr's records show the worker ended; no answer was \
             recorded. Close the question instead: `sr question close Q-{qid} --reason \"<why>\"`"
        ),
        Some(r) if !r.worker_may_wait => anyhow::anyhow!(
            "Orca refused the reply ({code}) and no answer was recorded: {}",
            r.why
        ),
        Some(r) => {
            let clears = if code == "dispatch_inactive" {
                "it becomes closable once Orca reports the worker ended, and it closes with its \
                 task"
            } else {
                "it closes with its task"
            };
            anyhow::anyhow!(
                "Orca refused the reply ({code}), but sr cannot close Q-{qid} yet: {}. No answer was \
                 recorded; {clears} (`sr task done T-{task}` or `sr task cancel T-{task}`)",
                r.why
            )
        }
    }
}

/// `sr question close`: the Director closes a question whose worker has ended.
pub fn question_close(
    ctx: &mut Ctx,
    question: &str,
    reason: &str,
    confirm: Option<&str>,
) -> Result<()> {
    if let Some(why) = crate::flow::worker_context(&ctx.conn)? {
        bail!(
            "refusing `question close`: {why}. Closing a question is the Director's call; a \
             worker never closes one, its own or another's"
        );
    }
    ctx.sync(None);
    let qid = store::parse_question_id(question)?;
    let reason = reason.trim();
    if reason.is_empty() {
        bail!("--reason is empty: say why Q-{qid} can no longer be answered");
    }
    let row: Option<(i64, String, Option<String>, Option<i64>)> = ctx
        .conn
        .query_row(
            "SELECT q.task_id, coalesce(q.orca_message_id, ''), w.orca_run_id, q.attempt_id
             FROM question q
             JOIN task t ON t.id = q.task_id JOIN workspace w ON w.id = t.workspace_id
             WHERE q.id = ?1",
            params![qid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((task_id, msg_id, ws_run, attempt)) = row else {
        bail!("no such question Q-{qid}")
    };
    let action = format!("close Q-{qid}");
    let cross = check_workspace(
        ctx,
        task_id,
        &CrossWorkspace {
            action: &action,
            confirm,
            implicit: false,
            owner: Owner::Skip("closing applies the reply rule below"),
        },
    )?;
    let run = bind::reply_run(&ctx.conn, &msg_id, attempt, ws_run.as_deref())?;
    if let Some(r) = run.as_deref() {
        bind::guard_reply(ctx, &format!("T-{task_id}"), r, ws_run.as_deref())?;
    }
    if run.is_none() || run.as_deref() == ws_run.as_deref() {
        crate::feature::guard_with(ctx, task_id, &action, run.as_deref())?;
    }
    let tx = ctx
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(r) = question_close_refusal(&tx, qid)? {
        let route = if r.worker_may_wait {
            format!(". While it runs, answer it with `sr answer Q-{qid} <answer>`")
        } else {
            String::new()
        };
        bail!("refusing to close Q-{qid}: {}{route}", r.why);
    }
    record_cross(&tx, task_id, "coordinator", cross)?;
    let held = store::close_question(&tx, qid, "coordinator", reason)?;
    tx.commit()?;
    outln!("Q-{qid} closed");
    store::print_held(&held);
    Ok(())
}

pub fn note(ctx: &mut Ctx, task: Option<&str>, text: &str, confirm: Option<&str>) -> Result<()> {
    ctx.sync(None);
    if text.trim().is_empty() {
        bail!("note is empty");
    }
    let (id, from_worker) = resolve_task(&ctx.conn, task)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action: "note",
            confirm,
            implicit: from_worker,
            owner: if from_worker {
                Owner::Skip("a worker's note")
            } else {
                Owner::Guard
            },
        },
    )?;
    let actor = if from_worker { "worker" } else { "coordinator" };
    record_cross(&ctx.conn, id, actor, cross)?;
    store::add_event(&ctx.conn, id, None, "note", actor, Some(text), None)?;
    outln!("noted on T-{id}");
    Ok(())
}

/// Lists questions in the workspace `sr task list` would show, or in every workspace.
pub fn questions(
    ctx: &mut Ctx,
    workspace: Option<&str>,
    all_workspaces: bool,
    all: bool,
    mine: bool,
    json: bool,
) -> Result<()> {
    ctx.sync(None);
    let ws = if all_workspaces || (mine && workspace.is_none()) {
        None
    } else {
        Some(list_scope(&ctx.conn, workspace)?)
    };
    let run = mine.then(|| bind::mine_run(ctx)).transpose()?;
    let qs = view::questions(&ctx.conn, None, ws.as_ref(), !all, run.as_deref())?;
    if json {
        outln!("{}", serde_json::to_string_pretty(&qs)?);
        return Ok(());
    }
    if qs.is_empty() {
        outln!("no {}questions", if all { "" } else { "open " });
    }
    for q in qs {
        let opts = q
            .options
            .as_ref()
            .map(|o| format!("  options: {}", crate::design::escape_block(o, "    ")))
            .unwrap_or_default();
        let place = if all_workspaces || mine {
            format!(" [{}]", q.workspace)
        } else {
            String::new()
        };
        let state = question_state_words(&q, "    ")
            .filter(|_| all && q.closed.is_some())
            .map(|s| format!(" -- {s}"))
            .unwrap_or_default();
        outln!(
            "{} {}{place} ({}) {}{}{state}",
            q.id,
            q.task,
            q.kind,
            crate::design::escape_block(&q.text, "    "),
            opts
        );
    }
    Ok(())
}
