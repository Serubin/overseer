//! Projects (D-46): a named group of repos with one Director and one Orca run. Every member
//! workspace stores the Director's run in `workspace.orca_run_id`, so the readers of that
//! column need no change; the scope of a command is the members of the current workspace's
//! project, or the workspace alone when it is in none.

use anyhow::{Context, Result, bail};
use rusqlite::types::{ToSql, ToSqlOutput};
use rusqlite::{Connection, OptionalExtension, params};

use crate::app::Ctx;
use crate::orca::{self, Caller};
use crate::{bind, flow, store};

/// The workspaces a command covers. Bound as a JSON array, so a query filters with
/// `workspace_id IN (SELECT value FROM json_each(?1))`; `None` in its place means every one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope(Vec<i64>);

impl Scope {
    /// Exactly this workspace, whatever its project.
    pub fn one(ws: i64) -> Self {
        Scope(vec![ws])
    }

    pub fn from_ids(ids: Vec<i64>) -> Self {
        Scope(ids)
    }

    pub fn ids(&self) -> &[i64] {
        &self.0
    }

    /// `ids` as the JSON array a `json_each` filter binds.
    pub fn ids_json(ids: &[i64]) -> String {
        serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_owned())
    }

    pub fn contains(&self, ws: i64) -> bool {
        self.0.contains(&ws)
    }
}

impl ToSql for Scope {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        let json = serde_json::to_string(&self.0)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        Ok(ToSqlOutput::from(json))
    }
}

/// A stored project.
#[derive(Debug, Clone)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub director_workspace: i64,
}

fn project_of_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: r.get(0)?,
        name: r.get(1)?,
        director_workspace: r.get(2)?,
    })
}

pub fn by_name(conn: &Connection, name: &str) -> Result<Option<Project>> {
    Ok(conn
        .query_row(
            "SELECT id, name, director_workspace_id FROM project WHERE name = ?1",
            params![name.trim()],
            project_of_row,
        )
        .optional()?)
}

pub fn names(conn: &Connection) -> Result<Vec<String>> {
    Ok(conn
        .prepare("SELECT name FROM project ORDER BY name")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// The project workspace `ws` belongs to.
pub fn of_workspace(conn: &Connection, ws: i64) -> Result<Option<Project>> {
    Ok(conn
        .query_row(
            "SELECT p.id, p.name, p.director_workspace_id
             FROM workspace w JOIN project p ON p.id = w.project_id WHERE w.id = ?1",
            params![ws],
            project_of_row,
        )
        .optional()?)
}

/// The workspace ids of project `project`, in registration order.
pub fn members(conn: &Connection, project: i64) -> Result<Vec<i64>> {
    Ok(conn
        .prepare("SELECT id FROM workspace WHERE project_id = ?1 ORDER BY id")?
        .query_map(params![project], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// What a command covers when run from `ws`: its project's members, or `ws` alone.
pub fn scope_of(conn: &Connection, ws: i64) -> Result<Scope> {
    Ok(match of_workspace(conn, ws)? {
        Some(p) => Scope(members(conn, p.id)?),
        None => Scope::one(ws),
    })
}

/// Whether two workspaces are the same one or members of one project.
pub fn same_scope(conn: &Connection, a: i64, b: i64) -> Result<bool> {
    Ok(a == b || scope_of(conn, a)?.contains(b))
}

/// The run every member of the project shares: its Director workspace's.
pub fn run_of(conn: &Connection, project: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT w.orca_run_id FROM project p JOIN workspace w ON w.id = p.director_workspace_id
             WHERE p.id = ?1",
            params![project],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

/// A project name goes into a chat title: 1 to 40 characters, no control or invisible ones.
pub fn validate_name(raw: &str) -> Result<String> {
    validate_text(raw, "a project name", 40)
}

/// `validate_name`'s rules for any short line, of at most `max` characters; `what` words the
/// error.
pub fn validate_text(raw: &str, what: &str, max: usize) -> Result<String> {
    let name = raw.trim();
    let chars = name.chars().count();
    if chars == 0 || chars > max {
        bail!("{what} is 1 to {max} characters (got {chars})");
    }
    if let Some(c) = name.chars().find(|c| is_hidden(*c)) {
        bail!(
            "{what} cannot hold control or invisible characters (found U+{:04X})",
            u32::from(c)
        );
    }
    Ok(name.to_owned())
}

fn is_hidden(c: char) -> bool {
    c.is_control()
        || c.is_whitespace() && c != ' '
        || matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{115F}'
                | '\u{1160}'
                | '\u{17B4}'
                | '\u{17B5}'
                | '\u{180B}'..='\u{180F}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF0}'..='\u{FFFB}'
                | '\u{E0000}'..='\u{E0FFF}'
        )
}

/// `sr init --new-project` or `--project`.
#[derive(Debug, Clone)]
pub enum InitArg {
    New(String),
    Join(String),
}

/// What `sr init` does about the project, decided before anything is written.
pub(crate) enum InitPlan {
    New { name: String },
    Join { project: Project, run: String },
}

/// The path of workspace `id`.
fn path_of(conn: &Connection, id: i64) -> Result<String> {
    Ok(conn.query_row(
        "SELECT path FROM workspace WHERE id = ?1",
        params![id],
        |r| r.get(0),
    )?)
}

/// Dispatches still running on `run` for tasks of workspace `ws`, by sr's attempts.
pub(crate) fn running_on_run(conn: &Connection, ws: i64, run: &str) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT orca_dispatch_id FROM attempt
         WHERE task_id IN (SELECT id FROM task WHERE workspace_id = ?1)
           AND coalesce(orca_run_id, ?2) = ?2 AND {} ORDER BY id",
        bind::RUNNING_SQL
    );
    Ok(conn
        .prepare(&sql)?
        .query_map(params![ws, run], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Checks `sr init --new-project` and `--project` for the workspace Orca calls `orca_id`.
/// Refusals come first so a refused init changes nothing.
pub(crate) fn plan_init(ctx: &mut Ctx, arg: &InitArg, orca_id: &str) -> Result<InitPlan> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!("`sr init --project` and `--new-project` are the Director's, not a worker's: {why}");
    }
    let existing: Option<(i64, Option<i64>, Option<String>)> = ctx
        .conn
        .query_row(
            "SELECT id, project_id, orca_run_id FROM workspace WHERE orca_id = ?1",
            params![orca_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match arg {
        InitArg::New(raw) => {
            let name = validate_name(raw)?;
            if let Some((ws, Some(_), _)) = &existing
                && let Some(p) = of_workspace(&ctx.conn, *ws)?
            {
                bail!(
                    "this workspace is already in project {}; leaving or moving a project is not \
                     supported",
                    p.name
                );
            }
            if by_name(&ctx.conn, &name)?.is_some() {
                bail!(
                    "a project named {name} exists (names compare without regard to case); join \
                     it with `sr init --project {name}` from its Director's chat"
                );
            }
            Ok(InitPlan::New { name })
        }
        InitArg::Join(raw) => {
            let name = raw.trim();
            let Some(project) = by_name(&ctx.conn, name)? else {
                let have = names(&ctx.conn)?;
                bail!(
                    "no project named {name:?}; existing projects: {}. To create one, use \
                     `sr init --new-project <name>`",
                    if have.is_empty() {
                        "none".to_owned()
                    } else {
                        have.join(", ")
                    }
                );
            };
            if let Some((_, Some(pid), _)) = &existing
                && *pid != project.id
            {
                bail!(
                    "this workspace is already in another project; leaving or moving a project is \
                     not supported"
                );
            }
            let run = run_of(&ctx.conn, project.id)?
                .with_context(|| format!("project {} has no Orca run", project.name))?;
            let director = path_of(&ctx.conn, project.director_workspace)?;
            match orca::current_run(&ctx.orca)? {
                Caller::Bound(r) if r == run => {}
                Caller::OutsideOrca => bail!(
                    "joining {} must come from its Director's chat (workspace {director}); this \
                     shell has no Orca terminal",
                    project.name
                ),
                other => bail!(
                    "joining {} must come from its Director's chat (workspace {director}), which \
                     holds run {run}; this chat holds {}",
                    project.name,
                    match other {
                        Caller::Bound(r) => r,
                        _ => "no run".to_owned(),
                    }
                ),
            }
            if let Some((ws, _, Some(old))) = &existing
                && *old != run
            {
                if !ctx.try_ingest() {
                    bail!(
                        "could not read Orca's worker list, so a worker running on {old} cannot be \
                         ruled out; nothing was changed"
                    );
                }
                let running = running_on_run(&ctx.conn, *ws, old)?;
                if !running.is_empty() {
                    bail!(
                        "worker(s) {} still run on this workspace's run {old}; join once they end",
                        running.join(", ")
                    );
                }
            }
            Ok(InitPlan::Join { project, run })
        }
    }
}

/// Moves workspace `ws` onto the project run and into the project; tasks bound to that run
/// fall back to the workspace run, which is now the same.
pub(crate) fn join(tx: &Connection, ws: i64, project: &Project, run: &str) -> Result<()> {
    tx.execute(
        "UPDATE workspace SET project_id = ?2, orca_run_id = ?3 WHERE id = ?1",
        params![ws, project.id, run],
    )?;
    let bound: Vec<i64> = tx
        .prepare("SELECT id FROM task WHERE workspace_id = ?1 AND orca_run_id = ?2")?
        .query_map(params![ws, run], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in bound {
        tx.execute(
            "UPDATE task SET orca_run_id = NULL WHERE id = ?1",
            params![id],
        )?;
        store::add_event(
            tx,
            id,
            None,
            "run_unbound",
            "coordinator",
            Some(&format!(
                "{run} (its workspace joined project {}, which uses that run)",
                project.name
            )),
            None,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_and_checked() {
        assert_eq!(validate_name("  Mira ").unwrap(), "Mira");
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name(&"x".repeat(41)).is_err());
        assert!(validate_name(&"x".repeat(40)).is_ok());
        for bad in ["a\nb", "a\u{202E}b", "a\u{200B}b", "a\u{1b}[31mb", "a\tb"] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(validate_name("Home lab").unwrap(), "Home lab");
    }

    #[test]
    fn scope_is_the_project_or_the_workspace() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(id, path, default_base) VALUES (1, '/a', 'main'), (2, '/b', 'main');
             INSERT INTO workspace(id, orca_id, repo_id, path, orca_run_id)
               VALUES (1, 'a', 1, '/a', 'run_x'), (2, 'b', 2, '/b', 'run_x'), (3, 'c', 1, '/c', 'run_y');
             INSERT INTO project(id, name, director_workspace_id) VALUES (1, 'Mira', 1);
             UPDATE workspace SET project_id = 1 WHERE id IN (1, 2);",
        )
        .unwrap();
        assert_eq!(scope_of(&conn, 2).unwrap().ids(), &[1, 2]);
        assert_eq!(scope_of(&conn, 3).unwrap().ids(), &[3]);
        assert!(same_scope(&conn, 1, 2).unwrap());
        assert!(!same_scope(&conn, 1, 3).unwrap());
        assert_eq!(run_of(&conn, 1).unwrap().as_deref(), Some("run_x"));
        assert!(by_name(&conn, "mira").unwrap().is_some());
    }
}
