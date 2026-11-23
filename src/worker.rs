//! Whether an `sr` command runs as a worker rather than as the coordinator.

use std::path::PathBuf;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

/// Why a command run from `cwd_top` looks like a worker, if it does: `SR_TASK` set, a cwd
/// that is a task worktree, Orca's `ORCA_WORKTREE_ID` naming a task worktree, or
/// `ORCA_TERMINAL_HANDLE` naming a terminal an attempt ran in. Orca's variables survive a
/// `cd` out of the worktree, so a worker at the repo root is still caught.
pub fn context_at(conn: &Connection, cwd_top: &str) -> Result<Option<String>> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(t) = env("SR_TASK") {
        return Ok(Some(format!("SR_TASK={t} is set")));
    }
    if let Some(t) = task_at_worktree(conn, cwd_top)? {
        return Ok(Some(format!("{cwd_top} is the worktree of T-{t}")));
    }
    if let Some(id) = env("ORCA_WORKTREE_ID") {
        let path = id.split_once("::").map_or(id.as_str(), |(_, p)| p);
        if let Some(t) = task_at_worktree(conn, path)? {
            return Ok(Some(format!(
                "ORCA_WORKTREE_ID names {path}, the worktree of T-{t}"
            )));
        }
    }
    if let Some(term) = env("ORCA_TERMINAL_HANDLE") {
        let task: Option<i64> = conn
            .query_row(
                "SELECT task_id FROM attempt WHERE terminal = ?1 LIMIT 1",
                params![term],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(t) = task {
            return Ok(Some(format!(
                "ORCA_TERMINAL_HANDLE={term} is a worker terminal of T-{t}"
            )));
        }
    }
    Ok(None)
}

/// The task whose worktree is `path`. Paths compare canonicalized, so `/tmp` and
/// `/private/tmp` or a symlinked path still match; a path that no longer exists compares as is.
fn task_at_worktree(conn: &Connection, path: &str) -> Result<Option<i64>> {
    let canon = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    let want = canon(path);
    let mut stmt =
        conn.prepare_cached("SELECT id, worktree FROM task WHERE worktree IS NOT NULL")?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .find(|(_, wt)| canon(wt) == want)
        .map(|(id, _)| id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_worktree_matches_through_symlinks_and_tmp_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap().join("wt");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind, branch, worktree)
             VALUES (1, 't', 'misc', 'sr/t-1', ?1)",
            params![link.to_str().unwrap()],
        )
        .unwrap();
        let real = real.to_str().unwrap();
        assert_eq!(task_at_worktree(&conn, real).unwrap(), Some(1));
        assert_eq!(task_at_worktree(&conn, "/elsewhere").unwrap(), None);
        if std::fs::canonicalize("/tmp").is_ok_and(|p| p != std::path::Path::new("/tmp")) {
            let tmp = tempfile::tempdir_in("/tmp").unwrap();
            let alias = tmp.path().to_str().unwrap();
            let canonical = std::fs::canonicalize(alias).unwrap();
            conn.execute("UPDATE task SET worktree = ?1", params![alias])
                .unwrap();
            assert_eq!(
                task_at_worktree(&conn, canonical.to_str().unwrap()).unwrap(),
                Some(1)
            );
        }
        conn.execute("UPDATE task SET worktree = '/gone/wt'", [])
            .unwrap();
        assert_eq!(task_at_worktree(&conn, "/gone/wt").unwrap(), Some(1));
    }
}
