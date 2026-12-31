//! SQLite store: connection setup and embedded migrations.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, Row, params};

/// Ordered migrations; index + 1 is the `user_version` after applying it.
/// A migration that rebuilds `task` must recreate trigger `task_legacy_fixed` (0005).
const MIGRATIONS: &[&str] = &[
    include_str!("migrations/0001_init.sql"),
    include_str!("migrations/0002_failed_start.sql"),
    include_str!("migrations/0003_attempt_terminal.sql"),
    include_str!("migrations/0004_done_when.sql"),
    include_str!("migrations/0005_pipeline.sql"),
    include_str!("migrations/0006_models_usage.sql"),
    include_str!("migrations/0007_lean.sql"),
    include_str!("migrations/0008_doc.sql"),
    include_str!("migrations/0009_pinned_base_step_invalid.sql"),
    include_str!("migrations/0010_local_bind.sql"),
    include_str!("migrations/0011_validation_amendment.sql"),
    include_str!("migrations/0012_build_cache.sql"),
    include_str!("migrations/0013_user_decisions.sql"),
    include_str!("migrations/0014_adjudication.sql"),
    include_str!("migrations/0015_cleanup_hint.sql"),
    include_str!("migrations/0016_local_base.sql"),
    include_str!("migrations/0017_stacks.sql"),
    include_str!("migrations/0018_stack_send_back.sql"),
    include_str!("migrations/0019_stack_gate.sql"),
    include_str!("migrations/0020_watch.sql"),
    include_str!("migrations/0021_plan_review.sql"),
    include_str!("migrations/0022_design.sql"),
    include_str!("migrations/0023_auto_approval.sql"),
    include_str!("migrations/0024_round_decision.sql"),
    include_str!("migrations/0025_design_check.sql"),
    include_str!("migrations/0026_design_stacks.sql"),
    include_str!("migrations/0027_stack_merged.sql"),
    include_str!("migrations/0028_stack_ready.sql"),
    include_str!("migrations/0029_projects.sql"),
    include_str!("migrations/0030_handoffs_needs.sql"),
    include_str!("migrations/0031_feature_chat.sql"),
    include_str!("migrations/0032_plan_converging.sql"),
    include_str!("migrations/0033_extra_worktrees.sql"),
    include_str!("migrations/0034_question_closed.sql"),
    include_str!("migrations/0035_repo_jj.sql"),
    include_str!("migrations/0036_task_pinned.sql"),
    include_str!("migrations/0037_plan_marks.sql"),
    include_str!("migrations/0038_prompt_test.sql"),
    include_str!("migrations/0039_prompt_test_projects_fixed.sql"),
    include_str!("migrations/0040_page_indexes.sql"),
    include_str!("migrations/0041_work_goals.sql"),
];

/// `ids` as the `?1` of `IN (SELECT value FROM json_each(?1))`.
pub(crate) fn id_list(ids: &[i64]) -> String {
    serde_json::Value::from(ids).to_string()
}

/// Runs `sql`, whose `?1` is [`id_list`] and whose first column is the id a row belongs to.
/// Each id's rows keep the query's order. No ids, no query.
pub(crate) fn by_id<T>(
    conn: &Connection,
    sql: &str,
    ids: &[i64],
    mut row: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<HashMap<i64, Vec<T>>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(params![id_list(ids)])?;
    let mut out: HashMap<i64, Vec<T>> = HashMap::new();
    while let Some(r) = rows.next()? {
        out.entry(r.get(0)?).or_default().push(row(r)?);
    }
    Ok(out)
}

/// Default DB path: `$SR_DB`, else `~/.local/share/overseer/sr.db`.
pub fn default_path() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("SR_DB") {
        return Ok(PathBuf::from(p));
    }
    let home = std::env::var_os("HOME").context("HOME is not set; set SR_DB")?;
    Ok(PathBuf::from(home).join(".local/share/overseer/sr.db"))
}

/// Opens (creating if needed) the DB at `path` and applies pending migrations.
pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        create_private_dir(dir)?;
    }
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    configure(&conn)?;
    migrate(&conn)?;
    Ok(conn)
}

/// In-memory DB with the full schema, for tests.
pub fn open_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    configure(&conn)?;
    migrate(&conn)?;
    Ok(conn)
}

/// In-memory DB at schema `version`, for upgrade tests; [`migrate_for_test`] finishes it.
#[cfg(test)]
pub(crate) fn open_memory_at(version: usize) -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    configure(&conn)?;
    for (i, sql) in MIGRATIONS[..version].iter().enumerate() {
        apply(&conn, i + 1, sql)?;
    }
    Ok(conn)
}

#[cfg(test)]
pub(crate) fn migrate_for_test(conn: &Connection) -> Result<()> {
    migrate(conn)
}

fn configure(conn: &Connection) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(())
}

fn migrate(conn: &Connection) -> Result<()> {
    let current: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let current = usize::try_from(current).context("negative user_version")?;
    if current > MIGRATIONS.len() {
        anyhow::bail!(
            "database schema version {current} is newer than this sr ({}); upgrade sr",
            MIGRATIONS.len()
        );
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current) {
        apply(conn, i + 1, sql)?;
    }
    Ok(())
}

/// Applies migration `n` by SQLite's procedure for rebuilding a table: foreign keys off (the
/// pragma is a no-op inside a transaction), the migration, `foreign_key_check` before commit.
fn apply(conn: &Connection, n: usize, sql: &str) -> Result<()> {
    let was_on: bool = conn.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let res = (|| -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(sql)
            .with_context(|| format!("applying migration {n}"))?;
        let broken: Vec<String> = tx
            .prepare("PRAGMA foreign_key_check")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?;
        if let Some(table) = broken.first() {
            anyhow::bail!(
                "migration {n} breaks foreign keys in {table} ({} row(s)); rolled back",
                broken.len()
            );
        }
        tx.pragma_update(None, "user_version", n as i64)?;
        tx.commit()?;
        Ok(())
    })();
    if was_on {
        conn.pragma_update(None, "foreign_keys", "ON")?;
    }
    res
}

/// Creates `dir` (and parents) with owner-only permissions on new directories.
pub fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(conn: &Connection) -> i64 {
        conn.execute(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind) VALUES (1, 't', 'misc')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task_event(task_id, kind, actor) VALUES (1, 'note', 'test')",
            [],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// Why `task.legacy` is not fixed on `conn`, if it is not.
    fn legacy_guard_missing(conn: &Connection) -> Option<String> {
        let on: Option<String> = conn
            .query_row(
                "SELECT tbl_name FROM sqlite_master \
                 WHERE type = 'trigger' AND name = 'task_legacy_fixed'",
                [],
                |r| r.get(0),
            )
            .ok();
        if on.as_deref() != Some("task") {
            return Some(format!(
                "trigger task_legacy_fixed is missing (on {on:?}); a migration that rebuilds \
                 `task` must recreate it from 0005_pipeline.sql"
            ));
        }
        conn.execute("UPDATE task SET legacy = 1 - legacy WHERE id = 1", [])
            .ok()
            .map(|_| "task_legacy_fixed exists but let task.legacy change".to_owned())
    }

    #[test]
    fn task_legacy_trigger_survives_every_migration() {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        migrate(&conn).unwrap();
        seed(&conn);
        if let Some(why) = legacy_guard_missing(&conn) {
            panic!("{why}");
        }
        conn.execute_batch("DROP TRIGGER task_legacy_fixed")
            .unwrap();
        let why = legacy_guard_missing(&conn).expect("a dropped trigger is caught");
        assert!(why.contains("is missing"), "{why}");
    }

    #[test]
    fn migrations_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/sr.db");
        open(&p).unwrap();
        let conn = open(&p).unwrap();
        let v: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v as usize, MIGRATIONS.len());
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn done_when_applies_on_a_0003_db_and_rejects_other_values() {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        for (i, sql) in MIGRATIONS.iter().take(3).enumerate() {
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", (i + 1) as i64)
                .unwrap();
        }
        seed(&conn);
        migrate(&conn).unwrap();
        let unset: Option<String> = conn
            .query_row("SELECT done_when FROM repo WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(unset, None);
        for ok in ["pushed", "pr", "merged"] {
            conn.execute("UPDATE repo SET done_when = ?1", [ok])
                .unwrap();
        }
        assert!(
            conn.execute("UPDATE repo SET done_when = 'landed'", [])
                .is_err()
        );
    }

    #[test]
    fn task_event_is_append_only() {
        let conn = open_memory().unwrap();
        let id = seed(&conn);
        let upd = conn.execute("UPDATE task_event SET body = 'x' WHERE id = ?1", [id]);
        assert!(upd.unwrap_err().to_string().contains("append-only"));
        let del = conn.execute("DELETE FROM task_event WHERE id = ?1", [id]);
        assert!(del.unwrap_err().to_string().contains("append-only"));
    }

    #[test]
    fn orca_message_tables_are_append_only() {
        let conn = open_memory().unwrap();
        conn.execute(
            "INSERT INTO orca_message(id, type, raw) VALUES ('m1', 'status', '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orca_message_applied(message_id) VALUES ('m1')",
            [],
        )
        .unwrap();
        for sql in [
            "UPDATE orca_message SET body = 'x'",
            "DELETE FROM orca_message",
            "UPDATE orca_message_applied SET applied_at = 'x'",
            "DELETE FROM orca_message_applied",
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains("append-only"), "{sql}: {err}");
        }
    }

    #[test]
    fn wait_closes_once_and_never_reopens() {
        let conn = open_memory().unwrap();
        let ev = seed(&conn);
        conn.execute(
            "INSERT INTO wait(task_id, kind, opened_event_id) VALUES (1, 'external', ?1)",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute("UPDATE wait SET kind = 'dependency'", [])
                .is_err()
        );
        assert!(conn.execute("DELETE FROM wait", []).is_err());
        conn.execute(
            "UPDATE wait SET closed_at = 'now', closed_event_id = ?1",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute("UPDATE wait SET closed_at = NULL", [])
                .is_err()
        );
        assert!(
            conn.execute("UPDATE wait SET closed_at = 'later'", [])
                .is_err()
        );
    }

    #[test]
    fn question_answer_is_write_once() {
        let conn = open_memory().unwrap();
        seed(&conn);
        conn.execute(
            "INSERT INTO question(task_id, kind, text) VALUES (1, 'question', 'q?')",
            [],
        )
        .unwrap();
        assert!(conn.execute("UPDATE question SET text = 'z'", []).is_err());
        conn.execute(
            "UPDATE question SET answer = 'a', answered_at = 'now', answered_by = 'me'",
            [],
        )
        .unwrap();
        assert!(
            conn.execute("UPDATE question SET answer = 'b'", [])
                .is_err()
        );
        assert!(conn.execute("DELETE FROM question", []).is_err());
    }

    #[test]
    fn pipeline_migration_follows_done_when_on_a_version_4_db() {
        assert_eq!(MIGRATIONS[3], include_str!("migrations/0004_done_when.sql"));
        assert_eq!(MIGRATIONS[4], include_str!("migrations/0005_pipeline.sql"));
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        for sql in &MIGRATIONS[..4] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 4).unwrap();
        seed(&conn);
        conn.execute_batch(
            "UPDATE repo SET done_when = 'pushed';
             UPDATE task SET start_sha = 'abc';
             INSERT INTO done_probe(task_id, checked_at, outcome, detail)
               VALUES (1, '2026-11-22T00:00:00Z', 'unmet', 'd');
             INSERT INTO attempt(task_id, orca_dispatch_id, outcome)
               VALUES (1, 'ctx_1', 'succeeded');",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let v: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v as usize, MIGRATIONS.len());
        let row: (String, String, String, Option<String>) = conn
            .query_row(
                "SELECT r.done_when, t.start_sha, p.outcome, a.role
                 FROM repo r, task t, done_probe p, attempt a",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(row, ("pushed".into(), "abc".into(), "unmet".into(), None));
    }

    #[test]
    fn models_usage_migration_marks_only_settled_attempts_and_fixes_the_model() {
        let conn = open_memory_at(5).unwrap();
        seed(&conn);
        conn.execute_batch(
            "INSERT INTO attempt(task_id, orca_dispatch_id, outcome) VALUES (1, 'done', 'succeeded');
             INSERT INTO attempt(task_id, orca_dispatch_id, liveness) VALUES (1, 'gone', 'exited');
             INSERT INTO attempt(task_id, orca_dispatch_id, orca_state) VALUES (1, 'live', 'ready');",
        )
        .unwrap();
        migrate_for_test(&conn).unwrap();
        let marked: Vec<String> = conn
            .prepare(
                "SELECT a.orca_dispatch_id FROM attempt_usage_scan s JOIN attempt a ON a.id = s.attempt_id
                 WHERE s.state = 'not_collected' ORDER BY a.id",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(marked, ["done", "gone"]);
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, config_role, model, effort)
             VALUES (1, 'new', 'planner', 'm', 'high')",
            [],
        )
        .unwrap();
        for col in ["model = 'x'", "effort = 'low'", "config_role = 'builder'"] {
            let sql = format!("UPDATE attempt SET {col} WHERE orca_dispatch_id = 'new'");
            assert!(conn.execute(&sql, []).is_err(), "{col}");
        }
        assert!(
            conn.execute(
                "INSERT INTO attempt(task_id, orca_dispatch_id, config_role) VALUES (1, 'bad', 'boss')",
                [],
            )
            .is_err()
        );
    }

    #[test]
    fn pipeline_migration_keeps_waits_and_their_triggers() {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn).unwrap();
        let before = MIGRATIONS
            .iter()
            .position(|m| *m == include_str!("migrations/0005_pipeline.sql"))
            .unwrap();
        for sql in &MIGRATIONS[..before] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", before as i64)
            .unwrap();
        let ev = seed(&conn);
        conn.execute(
            "INSERT INTO wait(task_id, kind, reason, opened_event_id) VALUES (1, 'external', 'ci', ?1)",
            [ev],
        )
        .unwrap();
        migrate(&conn).unwrap();
        let (kind, reason): (String, String) = conn
            .query_row("SELECT kind, reason FROM wait WHERE id = 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((kind.as_str(), reason.as_str()), ("external", "ci"));
        assert!(conn.execute("DELETE FROM wait", []).is_err());
        assert!(
            conn.execute("UPDATE wait SET kind = 'dependency'", [])
                .is_err()
        );
        conn.execute(
            "INSERT INTO wait(task_id, kind, opened_event_id) VALUES (1, 'plan_approval', ?1)",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO wait(task_id, kind, opened_event_id) VALUES (1, 'bogus', ?1)",
                [ev],
            )
            .is_err()
        );
        let open: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'wait_open'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(open, 1);
    }

    #[test]
    fn plans_decisions_and_verdicts_are_append_only() {
        let conn = open_memory().unwrap();
        let ev = seed(&conn);
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, role) VALUES (1, 'ctx_r', 'reviewer')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id)
             VALUES (1, 1, 'p', 'abc', '[]', ?1)",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id)
                 VALUES (1, 1, 'p2', 'def', '[]', ?1)",
                [ev],
            )
            .is_err(),
            "one row per revision"
        );
        conn.execute(
            "INSERT INTO plan_decision(plan_id, decision, actor, event_id)
             VALUES (1, 'approved', 'coordinator', ?1)",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO plan_decision(plan_id, decision, actor, event_id)
                 VALUES (1, 'changes_requested', 'coordinator', ?1)",
                [ev],
            )
            .is_err(),
            "one decision per revision"
        );
        conn.execute(
            "INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body, event_id)
             VALUES (1, 1, 'reviewer', 1, 'pass', 'h', '{}', ?1)",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body, event_id)
                 VALUES (1, 1, 'reviewer', 1, 'fail', 'h', '{}', ?1)",
                [ev],
            )
            .is_err(),
            "one verdict per attempt"
        );
        for sql in [
            "UPDATE plan SET body = 'x'",
            "DELETE FROM plan",
            "UPDATE plan_decision SET decision = 'changes_requested'",
            "DELETE FROM plan_decision",
            "UPDATE verdict SET result = 'fail'",
            "DELETE FROM verdict",
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains("append-only"), "{sql}: {err}");
        }
        for sql in [
            "UPDATE attempt SET role = 'validator'",
            "UPDATE attempt SET role = NULL",
            "UPDATE attempt SET plan_id = 1",
            "UPDATE attempt SET head_sha = 'h2'",
            "UPDATE attempt SET base_sha = 'b2'",
            "UPDATE attempt SET untracked_at_start = '[\"x\"]'",
        ] {
            assert!(conn.execute(sql, []).is_err(), "{sql}");
        }
    }

    #[test]
    fn amendments_and_suspect_flags_are_append_only() {
        let conn = open_memory().unwrap();
        let ev = seed(&conn);
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_b')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id)
             VALUES (1, 1, 'p', 'abc', '[]', ?1)",
            [ev],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id, amends)
             VALUES (1, 2, 'p2', 'def', '[]', ?1, 1)",
            [ev],
        )
        .unwrap();
        let amends: Option<i64> = conn
            .query_row("SELECT amends FROM plan WHERE revision = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(amends, None, "planner revisions amend nothing");
        assert!(
            conn.execute("UPDATE plan SET amends = NULL WHERE revision = 2", [])
                .is_err(),
            "the amended revision is fixed"
        );
        conn.execute(
            "INSERT INTO step_suspect(task_id, plan_id, attempt_id, step, evidence, event_id)
             VALUES (1, 1, 1, 2, 'why', ?1)",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO step_suspect(task_id, plan_id, attempt_id, step, evidence, event_id)
                 VALUES (1, 1, 1, 2, 'again', ?1)",
                [ev],
            )
            .is_err(),
            "one flag per attempt, revision and step"
        );
        for sql in [
            "UPDATE step_suspect SET evidence = 'x'",
            "DELETE FROM step_suspect",
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains("append-only"), "{sql}: {err}");
        }
    }

    fn counts(conn: &Connection, tables: &[&str]) -> Vec<i64> {
        tables
            .iter()
            .map(|t| {
                conn.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
                    .unwrap()
            })
            .collect()
    }

    const V7_TABLES: [&str; 13] = [
        "repo",
        "workspace",
        "workspace_claude_config",
        "task",
        "attempt",
        "task_event",
        "question",
        "wait",
        "plan",
        "plan_decision",
        "verdict",
        "done_probe",
        "lean_file",
    ];

    #[test]
    fn doc_migration_keeps_every_row_trigger_and_foreign_key() {
        let conn = open_memory_at(7).unwrap();
        let ev = seed(&conn);
        conn.execute_batch(
            "INSERT INTO workspace_claude_config(workspace_id, path) VALUES (1, '/c.json');
             INSERT INTO task(workspace_id, parent_id, title, kind, legacy, start_sha)
               VALUES (1, 1, 'legacy build', 'build', 1, 'abc'), (1, 1, 'debug', 'debug', 0, NULL);
             INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role, model)
               VALUES (1, 'ctx_1', 'reviewer', 'reviewer', 'm'), (2, 'ctx_2', NULL, 'builder', 'm');
             INSERT INTO question(task_id, attempt_id, kind, text) VALUES (1, 1, 'question', 'q?');
             INSERT INTO wait(task_id, kind, opened_event_id) VALUES (1, 'external', 1), (1, 'plan_approval', 1);
             INSERT INTO plan(task_id, revision, body, sha256, steps, event_id) VALUES (3, 1, 'p', 'abc', '[]', 1);
             INSERT INTO plan_decision(plan_id, decision, actor, event_id) VALUES (1, 'approved', 'c', 1);
             INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body, event_id)
               VALUES (1, 1, 'reviewer', 1, 'pass', 'h', '{}', 1);
             INSERT INTO done_probe(task_id, checked_at, outcome, detail) VALUES (1, 'now', 'met', 'd');
             INSERT INTO lean_file(task_id, worktree, path, sha256) VALUES (1, '/w', '/w/s.json', 'abc');",
        )
        .unwrap();
        let before = counts(&conn, &V7_TABLES);
        type TaskRow = (i64, String, i64, Option<String>, Option<i64>);
        let rows = |c: &Connection| -> Vec<TaskRow> {
            c.prepare("SELECT id, kind, legacy, start_sha, parent_id FROM task ORDER BY id")
                .unwrap()
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let tasks_before = rows(&conn);
        migrate_for_test(&conn).unwrap();

        assert_eq!(counts(&conn, &V7_TABLES), before);
        assert_eq!(rows(&conn), tasks_before);
        assert!(
            conn.execute("UPDATE attempt SET lean = 'on'", []).is_err(),
            "the lean column stays append-only"
        );
        let broken: i64 = conn
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(broken, 0);
        let on: i64 = conn
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
        assert_eq!(on, 1, "foreign keys are back on after the rebuild");
        assert!(
            conn.execute(
                "INSERT INTO task(workspace_id, title, kind) VALUES (99, 't', 'misc')",
                [],
            )
            .is_err(),
            "foreign keys are enforced"
        );

        // Triggers on the rebuilt tables.
        if let Some(why) = legacy_guard_missing(&conn) {
            panic!("{why}");
        }
        let err = conn
            .execute("DELETE FROM task", [])
            .unwrap_err()
            .to_string();
        assert!(err.contains("never deleted"), "{err}");
        assert!(conn.execute("DELETE FROM wait", []).is_err());
        assert!(
            conn.execute("UPDATE wait SET kind = 'dependency'", [])
                .is_err()
        );
        assert!(conn.execute("UPDATE attempt SET model = 'x'", []).is_err());

        // The new kind, wait kind, review flag and attempt column.
        for bad in ["spec", "docs", ""] {
            assert!(
                conn.execute(
                    "INSERT INTO task(workspace_id, title, kind) VALUES (1, 't', ?1)",
                    [bad],
                )
                .is_err(),
                "{bad}"
            );
        }
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind, review) VALUES (1, 'd', 'doc', 0)",
            [],
        )
        .unwrap();
        let doc_task = conn.last_insert_rowid();
        let err = conn
            .execute("UPDATE task SET review = 1 WHERE id = ?1", [doc_task])
            .unwrap_err()
            .to_string();
        assert!(err.contains("fixed at creation"), "{err}");
        assert!(
            conn.execute(
                "INSERT INTO task(workspace_id, title, kind, review) VALUES (1, 'b', 'build', 1)",
                [],
            )
            .is_err(),
            "only doc tasks have a review"
        );
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind, review) VALUES (1, 'r', 'doc', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO wait(task_id, kind, opened_event_id) VALUES (1, 'doc_approval', ?1)",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO wait(task_id, kind, opened_event_id) VALUES (1, 'bogus', ?1)",
                [ev],
            )
            .is_err()
        );
        conn.execute(
            "INSERT INTO doc(task_id, revision, body, sha256, event_id) VALUES (?1, 1, 'd', 'abc', ?2)",
            rusqlite::params![doc_task, ev],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, doc_id) VALUES (?1, 'ctx_d', 1)",
            [doc_task],
        )
        .unwrap();
        assert!(
            conn.execute(
                "UPDATE attempt SET doc_id = NULL WHERE orca_dispatch_id = 'ctx_d'",
                []
            )
            .is_err(),
            "doc_id is part of the attempt's fixed identity"
        );
        let open: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'wait_open'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(open, 1);
    }

    #[test]
    fn doc_migration_rolls_back_when_it_breaks_a_foreign_key() {
        let conn = open_memory_at(7).unwrap();
        seed(&conn);
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute(
            "INSERT INTO question(task_id, kind, text) VALUES (404, 'question', 'orphan')",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        let err = migrate_for_test(&conn).unwrap_err().to_string();
        assert!(err.contains("breaks foreign keys in question"), "{err}");
        let v: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, 7, "rolled back");
        let on: i64 = conn
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
        assert_eq!(on, 1, "foreign keys are restored after a failure");
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name IN ('doc', 'task_new')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }

    #[test]
    fn docs_decisions_and_doc_verdicts_are_append_only() {
        let conn = open_memory().unwrap();
        let ev = seed(&conn);
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, role) VALUES (1, 'ctx_r', 'reviewer')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO doc(task_id, revision, body, sha256, event_id) VALUES (1, 1, 'd', 'abc', ?1)",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO doc(task_id, revision, body, sha256, event_id) VALUES (1, 1, 'd2', 'def', ?1)",
                [ev],
            )
            .is_err(),
            "one row per revision"
        );
        assert!(
            conn.execute(
                "INSERT INTO doc(task_id, revision, body, sha256, event_id) VALUES (1, 0, 'd', 'x', ?1)",
                [ev],
            )
            .is_err(),
            "revisions start at 1"
        );
        conn.execute(
            "INSERT INTO doc_decision(doc_id, decision, actor, event_id)
             VALUES (1, 'approved', 'coordinator', ?1)",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO doc_decision(doc_id, decision, actor, event_id)
                 VALUES (1, 'changes_requested', 'coordinator', ?1)",
                [ev],
            )
            .is_err(),
            "one decision per revision"
        );
        conn.execute(
            "INSERT INTO doc_verdict(task_id, attempt_id, doc_id, result, body, event_id)
             VALUES (1, 1, 1, 'pass', '{}', ?1)",
            [ev],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO doc_verdict(task_id, attempt_id, doc_id, result, body, event_id)
                 VALUES (1, 1, 1, 'fail', '{}', ?1)",
                [ev],
            )
            .is_err(),
            "one verdict per attempt"
        );
        for sql in [
            "UPDATE doc SET body = 'x'",
            "DELETE FROM doc",
            "UPDATE doc_decision SET decision = 'changes_requested'",
            "DELETE FROM doc_decision",
            "UPDATE doc_verdict SET result = 'fail'",
            "DELETE FROM doc_verdict",
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains("append-only"), "{sql}: {err}");
        }
    }

    #[test]
    fn attempt_identity_and_outcome_are_fixed() {
        let conn = open_memory().unwrap();
        seed(&conn);
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_1')",
            [],
        )
        .unwrap();
        assert!(
            conn.execute("UPDATE attempt SET orca_dispatch_id = 'ctx_2'", [])
                .is_err()
        );
        conn.execute("UPDATE attempt SET orca_state = 'ready'", [])
            .unwrap();
        conn.execute("UPDATE attempt SET outcome = 'failed'", [])
            .unwrap();
        assert!(
            conn.execute("UPDATE attempt SET outcome = 'succeeded'", [])
                .is_err()
        );
        assert!(conn.execute("DELETE FROM attempt", []).is_err());
    }

    #[test]
    fn pinned_base_and_step_invalid_columns_are_append_only() {
        let conn = open_memory().unwrap();
        let ev = seed(&conn);
        conn.execute_batch(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id)
               VALUES (1, 1, 'p', 'abc', '[]', 1);
             INSERT INTO attempt(task_id, orca_dispatch_id, role, base_pin_sha, base_pin_ref,
                                 base_pin_local, base_pin_at)
               VALUES (1, 'ctx_1', 'validator', 'abc', 'origin/main', 0, 't');
             INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body,
                                 event_id, failed_steps, invalid_steps)
               VALUES (1, 1, 'validator', 1, 'fail', 'h', '{}', 1, 0, 1);",
        )
        .unwrap();
        for col in [
            "base_pin_sha = 'x'",
            "base_pin_ref = 'x'",
            "base_pin_local = 1",
            "base_pin_at = 'x'",
        ] {
            assert!(
                conn.execute(&format!("UPDATE attempt SET {col}"), [])
                    .is_err(),
                "{col}"
            );
        }
        assert!(
            conn.execute(
                "INSERT INTO attempt(task_id, orca_dispatch_id, base_pin_local) VALUES (1, 'ctx_2', 2)",
                []
            )
            .is_err()
        );
        let (failed, invalid): (Option<i64>, i64) = conn
            .query_row("SELECT failed_steps, invalid_steps FROM verdict", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((failed, invalid), (Some(0), 1));
        assert!(
            conn.execute("UPDATE verdict SET invalid_steps = 0", [])
                .is_err()
        );

        conn.execute(
            "INSERT INTO verdict_decision(verdict_id, decision, note, actor, event_id)
             VALUES (1, 'revise', 'fix it', 'coordinator', ?1)",
            [ev],
        )
        .unwrap();
        for sql in [
            "UPDATE verdict_decision SET note = 'x'",
            "DELETE FROM verdict_decision",
            "INSERT INTO verdict_decision(verdict_id, decision, actor, event_id)
             VALUES (1, 'accepted', 'c', 1)",
            "INSERT INTO verdict_decision(verdict_id, decision, actor, event_id)
             VALUES (1, 'maybe', 'c', 1)",
        ] {
            assert!(conn.execute(sql, []).is_err(), "{sql}");
        }
    }

    #[test]
    fn local_base_migration_keeps_old_tasks_remote_and_checks_the_new_columns() {
        let conn = open_memory_at(15).unwrap();
        seed(&conn);
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_old')",
            [],
        )
        .unwrap();
        migrate_for_test(&conn).unwrap();
        let (kind, after): (String, Option<i64>) = conn
            .query_row("SELECT base_kind, base_task_id FROM task", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((kind.as_str(), after), ("remote", None));
        let source: Option<String> = conn
            .query_row("SELECT base_pin_source FROM attempt", [], |r| r.get(0))
            .unwrap();
        assert_eq!(source, None);

        for sql in [
            "UPDATE task SET base_kind = 'sideways'",
            "UPDATE task SET base_task_id = 1",
            "UPDATE task SET base_kind = 'local', base_task_id = 99",
        ] {
            assert!(conn.execute(sql, []).is_err(), "{sql}");
        }
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind, base_kind, base_task_id)
             VALUES (1, 'u', 'misc', 'local', 1)",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO task(workspace_id, title, kind, base_kind, base_task_id)
                 VALUES (1, 'v', 'misc', 'remote', 1)",
                [],
            )
            .is_err()
        );
    }

    #[test]
    fn the_base_is_fixed_once_the_task_has_a_start_commit() {
        let conn = open_memory().unwrap();
        seed(&conn);
        conn.execute(
            "UPDATE task SET base = 'main', base_kind = 'remote', start_sha = 'abc' WHERE id = 1",
            [],
        )
        .unwrap();
        for col in ["base = 'x'", "base_kind = 'local'"] {
            assert!(
                conn.execute(&format!("UPDATE task SET {col} WHERE id = 1"), [])
                    .is_err(),
                "{col}"
            );
        }
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind) VALUES (1, 'u', 'misc')",
            [],
        )
        .unwrap();
        assert!(
            conn.execute("UPDATE task SET base_task_id = 2 WHERE id = 1", [])
                .is_err()
        );
        // Before a start commit exists, the worktree step may still set all of it.
        conn.execute(
            "UPDATE task SET base = 'b', base_kind = 'local', base_task_id = 1, start_sha = 'd'
             WHERE id = 2",
            [],
        )
        .unwrap();
        // Other columns stay writable.
        conn.execute("UPDATE task SET title = 'renamed' WHERE id = 2", [])
            .unwrap();
    }

    #[test]
    fn the_pin_source_is_checked_and_append_only() {
        let conn = open_memory().unwrap();
        seed(&conn);
        for source in ["origin", "no_origin", "local", "predecessor", "start_sha"] {
            conn.execute(
                "INSERT INTO attempt(task_id, orca_dispatch_id, base_pin_source)
                 VALUES (1, ?1, ?1)",
                [source],
            )
            .unwrap();
        }
        assert!(
            conn.execute(
                "INSERT INTO attempt(task_id, orca_dispatch_id, base_pin_source)
                 VALUES (1, 'ctx_bad', 'guess')",
                [],
            )
            .is_err()
        );
        assert!(
            conn.execute("UPDATE attempt SET base_pin_source = 'local'", [])
                .is_err()
        );
    }

    #[test]
    fn a_revision_request_needs_its_note() {
        let conn = open_memory().unwrap();
        let ev = seed(&conn);
        conn.execute_batch(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id)
               VALUES (1, 1, 'p', 'abc', '[]', 1);
             INSERT INTO attempt(task_id, orca_dispatch_id, role) VALUES (1, 'ctx_1', 'validator');
             INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body, event_id)
               VALUES (1, 1, 'validator', 1, 'fail', 'h', '{}', 1);",
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO verdict_decision(verdict_id, decision, actor, event_id)
                 VALUES (1, 'revise', 'c', ?1)",
                [ev],
            )
            .is_err()
        );
        conn.execute(
            "INSERT INTO verdict_decision(verdict_id, decision, actor, event_id)
             VALUES (1, 'accepted', 'c', ?1)",
            [ev],
        )
        .unwrap();
    }

    #[test]
    fn local_bind_migration_keeps_old_rows_and_fixes_attempt_run() {
        let conn = open_memory_at(9).unwrap();
        seed(&conn);
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_old')",
            [],
        )
        .unwrap();
        migrate_for_test(&conn).unwrap();
        let runs = |sql: &str| -> Option<String> { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(runs("SELECT orca_run_id FROM task"), None);
        assert_eq!(runs("SELECT orca_run_id FROM attempt"), None);

        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, orca_run_id) VALUES (1, 'ctx_new', 'run_a')",
            [],
        )
        .unwrap();
        for sql in [
            "UPDATE attempt SET orca_run_id = 'run_b' WHERE orca_dispatch_id = 'ctx_new'",
            "UPDATE attempt SET orca_run_id = 'run_b' WHERE orca_dispatch_id = 'ctx_old'",
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains("append-only"), "{sql}: {err}");
        }
        conn.execute("UPDATE attempt SET orca_state = 'ready'", [])
            .unwrap();
        conn.execute("UPDATE task SET orca_run_id = 'run_a'", [])
            .unwrap();
        conn.execute("UPDATE task SET orca_run_id = NULL", [])
            .unwrap();
    }

    /// `(name, sql)` of every trigger and index on `attempt`, sorted.
    fn attempt_schema(conn: &Connection) -> Vec<(String, String)> {
        let mut stmt = conn
            .prepare(
                "SELECT name, coalesce(sql, '') FROM sqlite_master
                 WHERE tbl_name = 'attempt' AND type IN ('trigger', 'index') ORDER BY name",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn attempt_rows(conn: &Connection) -> Vec<String> {
        let mut stmt = conn.prepare("SELECT * FROM attempt ORDER BY id").unwrap();
        let n = stmt.column_count();
        stmt.query_map([], |r| {
            let vals: Vec<rusqlite::types::Value> =
                (0..n).map(|i| r.get(i)).collect::<rusqlite::Result<_>>()?;
            Ok(format!("{vals:?}"))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    #[test]
    fn migration_0014_keeps_attempt_triggers_and_rows() {
        let conn = open_memory_at(13).unwrap();
        seed(&conn);
        conn.execute_batch(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id)
               VALUES (1, 1, 'p', 'abc', '[]', 1);
             INSERT INTO attempt(task_id, orca_dispatch_id, role, plan_id, config_role, model,
                                 effort, base_pin_sha, base_pin_local, orca_run_id, outcome)
               VALUES (1, 'ctx_1', 'validator', 1, 'validator', 'm', 'high', 'abc', 1, 'run_a',
                       'succeeded');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_2');
             INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body, event_id)
               VALUES (1, 1, 'validator', 1, 'fail', 'h', '{}', 1);",
        )
        .unwrap();
        let schema = attempt_schema(&conn);
        let rows = attempt_rows(&conn);
        assert!(
            schema.iter().any(|(n, _)| n == "attempt_identity_fixed")
                && schema.iter().any(|(n, _)| n == "attempt_no_delete"),
            "{schema:?}"
        );
        assert!(
            conn.execute(
                "INSERT INTO attempt(task_id, orca_dispatch_id, role) VALUES (1, 'ctx_3', 'adjudicator')",
                [],
            )
            .is_err(),
            "the old CHECK refuses the new role"
        );

        apply(&conn, 14, MIGRATIONS[13]).unwrap();
        assert_eq!(attempt_schema(&conn), schema, "triggers and indexes");
        assert_eq!(attempt_rows(&conn), rows, "rows");
        let broken: Vec<String> = conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(broken.is_empty(), "{broken:?}");

        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role)
             VALUES (1, 'ctx_3', 'adjudicator', 'adjudicator')",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO attempt(task_id, orca_dispatch_id, role) VALUES (1, 'ctx_4', 'bogus')",
                [],
            )
            .is_err()
        );
        for sql in [
            "UPDATE attempt SET role = 'builder' WHERE orca_dispatch_id = 'ctx_1'",
            "UPDATE attempt SET outcome = 'failed' WHERE orca_dispatch_id = 'ctx_1'",
            "DELETE FROM attempt",
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains("append-only"), "{sql}: {err}");
        }
        let refused: Option<i64> = conn
            .query_row("SELECT refused_steps FROM verdict", [], |r| r.get(0))
            .unwrap();
        assert_eq!(refused, None, "old verdicts are not adjudicated");

        conn.execute_batch(
            "INSERT INTO adjudication(task_id, verdict_id, plan_id, head_sha, signal_ok, event_id)
               VALUES (1, 1, 1, 'h', 1, 1);
             INSERT INTO adjudication_ruling(adjudication_id, step, step_sha256, ruling)
               VALUES (1, 1, 'x', 'real');",
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO adjudication_ruling(adjudication_id, step, step_sha256, ruling)
                 VALUES (1, 2, 'x', 'not_real')",
                [],
            )
            .is_err(),
            "a not_real ruling needs a reason and an action"
        );
        for sql in [
            "UPDATE adjudication SET real_count = 5",
            "DELETE FROM adjudication",
            "UPDATE adjudication_ruling SET why = 'x'",
            "DELETE FROM adjudication_ruling",
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains("append-only"), "{sql}: {err}");
        }
    }

    fn attempt_columns(conn: &Connection) -> Vec<String> {
        conn.prepare("SELECT name FROM pragma_table_info('attempt') ORDER BY cid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn migration_0021_keeps_attempt_triggers_and_columns() {
        let conn = open_memory_at(20).unwrap();
        seed(&conn);
        conn.execute_batch(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id)
               VALUES (1, 1, 'p', 'abc', '[]', 1);
             INSERT INTO attempt(task_id, orca_dispatch_id, role, plan_id, config_role, model,
                                 effort, base_pin_sha, base_pin_local, base_pin_source,
                                 orca_run_id, outcome)
               VALUES (1, 'ctx_1', 'validator', 1, 'validator', 'm', 'high', 'abc', 1, 'origin',
                       'run_a', 'succeeded');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_2');",
        )
        .unwrap();
        let schema = attempt_schema(&conn);
        let columns = attempt_columns(&conn);
        let rows = attempt_rows(&conn);
        assert!(
            conn.execute(
                "INSERT INTO attempt(task_id, orca_dispatch_id, role) VALUES (1, 'ctx_3', 'plan_reviewer')",
                [],
            )
            .is_err(),
            "the old CHECK refuses the new role"
        );

        apply(&conn, 21, MIGRATIONS[20]).unwrap();
        assert_eq!(attempt_schema(&conn), schema, "triggers and indexes");
        assert_eq!(attempt_columns(&conn), columns, "columns");
        assert_eq!(attempt_rows(&conn), rows, "rows");
        let broken: Vec<String> = conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(broken.is_empty(), "{broken:?}");

        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role, plan_id)
             VALUES (1, 'ctx_3', 'plan_reviewer', 'plan-reviewer', 1)",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO attempt(task_id, orca_dispatch_id, role) VALUES (1, 'ctx_4', 'bogus')",
                [],
            )
            .is_err()
        );
        for sql in [
            "UPDATE attempt SET role = 'builder' WHERE orca_dispatch_id = 'ctx_1'",
            "UPDATE attempt SET base_pin_source = 'local' WHERE orca_dispatch_id = 'ctx_1'",
            "UPDATE attempt SET outcome = 'failed' WHERE orca_dispatch_id = 'ctx_1'",
            "DELETE FROM attempt",
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains("append-only"), "{sql}: {err}");
        }

        let required: i64 = conn
            .query_row("SELECT review_required FROM plan", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            required, 0,
            "plans from before the migration need no review"
        );
        conn.execute(
            "INSERT INTO plan_verdict(task_id, attempt_id, plan_id, result, body, event_id)
             VALUES (1, 3, 1, 'pass', '{}', 1)",
            [],
        )
        .unwrap();
        for sql in [
            "UPDATE plan_verdict SET result = 'fail'",
            "DELETE FROM plan_verdict",
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains("append-only"), "{sql}: {err}");
        }
    }

    fn snapshot_tasks(conn: &Connection) -> Vec<Vec<rusqlite::types::Value>> {
        let mut stmt = conn.prepare("SELECT * FROM task ORDER BY id").unwrap();
        let n = stmt.column_count();
        stmt.query_map([], |r| (0..n).map(|i| r.get(i)).collect())
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn stack_migration_keeps_every_task_row_column_and_trigger() {
        let conn = open_memory_at(16).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind, brief, worktree, branch, base, pr_url,
                              start_sha, orca_run_id, target_dir, target_root, target_dev,
                              target_ino, base_kind)
               VALUES (1, 'b', 'build', 'brief', '/w/1', 'sr/t-1', 'main', 'https://pr/1', 'aaa',
                       'run_1', '/t/1', '/t', 7, 8, 'remote');
             INSERT INTO task(workspace_id, title, kind, legacy) VALUES (1, 'old', 'debug', 1);
             INSERT INTO task(workspace_id, title, kind, parent_id) VALUES (1, 'm', 'misc', 1);
             INSERT INTO task(workspace_id, title, kind, review) VALUES (1, 'd', 'doc', 1);
             INSERT INTO task(workspace_id, title, kind, branch, base, start_sha, base_kind,
                              base_task_id)
               VALUES (1, 'after', 'build', 'sr/t-5', 'sr/t-1', 'bbb', 'local', 1);
             INSERT INTO task_event(task_id, kind, actor) VALUES (1, 'note', 'test');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_1');",
        )
        .unwrap();
        let before = snapshot_tasks(&conn);
        assert_eq!(before.len(), 5);
        // Only the rebuild is compared: later migrations add `task` columns.
        apply(&conn, 17, MIGRATIONS[16]).unwrap();
        assert_eq!(
            snapshot_tasks(&conn),
            before,
            "rows and column order survive"
        );
        migrate_for_test(&conn).unwrap();

        let fk: Vec<String> = conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(fk.is_empty(), "{fk:?}");
        for trigger in [
            "task_no_delete",
            "task_legacy_fixed",
            "task_review_fixed",
            "task_base_fixed",
        ] {
            let on: Option<String> = conn
                .query_row(
                    "SELECT tbl_name FROM sqlite_master WHERE type = 'trigger' AND name = ?1",
                    [trigger],
                    |r| r.get(0),
                )
                .ok();
            assert_eq!(on.as_deref(), Some("task"), "{trigger}");
        }
        for (sql, want) in [
            ("DELETE FROM task WHERE id = 3", "never deleted"),
            ("UPDATE task SET legacy = 0 WHERE id = 2", "legacy is fixed"),
            ("UPDATE task SET review = 0 WHERE id = 4", "review is fixed"),
            ("UPDATE task SET base = 'x' WHERE id = 1", "base is fixed"),
            (
                "UPDATE task SET base_task_id = 3 WHERE id = 5",
                "base is fixed",
            ),
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains(want), "{sql}: {err}");
        }
        // The CHECKs on the rebuilt table still hold, and kind 'stack' is new.
        for bad in [
            "INSERT INTO task(workspace_id, title, kind) VALUES (1, 'x', 'bogus')",
            "INSERT INTO task(workspace_id, title, kind, review) VALUES (1, 'x', 'build', 1)",
            "INSERT INTO task(workspace_id, title, kind, base_task_id) VALUES (1, 'x', 'build', 1)",
            "INSERT INTO task(workspace_id, title, kind, base_kind) VALUES (1, 'x', 'build', 'both')",
        ] {
            assert!(conn.execute(bad, []).is_err(), "{bad}");
        }
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind) VALUES (1, 'Stack s', 'stack')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (6, 'ctx_2')",
            [],
        )
        .unwrap();
    }

    /// Schema 17 with workspaces 1 and 2, stack task 1 and build tasks 2 to 5 in workspace 1,
    /// task 6 (build) and 7 (stack) in workspace 2, doc task 8; stack 1 holds tasks 2 and 3.
    fn stacked() -> Connection {
        let conn = open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main'), ('/r2', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r'),
                                                                   ('x::/r2', 2, '/r2');
             INSERT INTO task(workspace_id, title, kind) VALUES
               (1, 'Stack s', 'stack'), (1, 'a', 'build'), (1, 'b', 'debug'), (1, 'c', 'misc'),
               (1, 'd', 'build'), (2, 'e', 'build'), (2, 'Stack t', 'stack'), (1, 'spec', 'doc');
             INSERT INTO stack(workspace_id, name, trunk, carrier_task_id) VALUES (1, 's', 'main', 1);
             INSERT INTO stack_member(stack_id, task_id, position) VALUES (1, 2, 1), (1, 3, 2);",
        )
        .unwrap();
        conn
    }

    fn refuses(conn: &Connection, sql: &str, want: &str) {
        let err = conn.execute(sql, []).unwrap_err().to_string();
        assert!(err.contains(want), "{sql}: {err}");
    }

    #[test]
    fn stack_names_and_members_are_checked_in_sql() {
        let conn = stacked();
        for bad in ["", "Up", "-x", "a/b", "a.b", "a b", &"a".repeat(41)] {
            let err = conn
                .execute(
                    "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id)
                     VALUES (2, ?1, 'main', 7)",
                    [bad],
                )
                .unwrap_err()
                .to_string();
            assert!(err.contains("CHECK"), "{bad:?}: {err}");
        }
        conn.execute(
            "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id)
             VALUES (2, ?1, 'main', 7)",
            [&"a".repeat(40)],
        )
        .unwrap();
        refuses(
            &conn,
            "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id) VALUES (1, 's', 'm', 1)",
            "UNIQUE",
        );
        refuses(&conn, "UPDATE stack SET trunk = 'x'", "fixed once created");
        refuses(&conn, "DELETE FROM stack", "never deleted");

        // The carrier is a stack task of the stack's own workspace.
        refuses(
            &conn,
            "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id) VALUES (1, 'u', 'm', 4)",
            "needs a stack task",
        );
        refuses(
            &conn,
            "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id) VALUES (1, 'u', 'm', 7)",
            "needs a stack task",
        );

        // Members: not a doc or stack task, same workspace, once.
        refuses(
            &conn,
            "INSERT INTO stack_member(stack_id, task_id, position) VALUES (1, 8, 3)",
            "cannot be a stack member",
        );
        refuses(
            &conn,
            "INSERT INTO stack_member(stack_id, task_id, position) VALUES (1, 1, 3)",
            "cannot be a stack member",
        );
        refuses(
            &conn,
            "INSERT INTO stack_member(stack_id, task_id, position) VALUES (1, 6, 3)",
            "stack's workspace",
        );
        refuses(
            &conn,
            "INSERT INTO stack_member(stack_id, task_id, position) VALUES (1, 4, 2)",
            "UNIQUE",
        );
        refuses(
            &conn,
            "INSERT INTO stack_member(stack_id, task_id, position) VALUES (1, 2, 3)",
            "UNIQUE",
        );
        refuses(
            &conn,
            "INSERT INTO stack_member(stack_id, task_id, position) VALUES (1, 4, 0)",
            "CHECK",
        );
        refuses(
            &conn,
            "UPDATE stack_member SET task_id = 8 WHERE task_id = 3",
            "cannot be a stack member",
        );
    }

    #[test]
    fn stack_fix_members_need_a_layer_of_the_same_stack() {
        let conn = stacked();
        // position and fixes_task_id are both set or both NULL; seq follows fixes_task_id.
        for sql in [
            "INSERT INTO stack_member(stack_id, task_id, position, fixes_task_id, seq)
             VALUES (1, 4, 3, 2, 1)",
            "INSERT INTO stack_member(stack_id, task_id) VALUES (1, 4)",
            "INSERT INTO stack_member(stack_id, task_id, position, seq) VALUES (1, 4, 3, 1)",
            "INSERT INTO stack_member(stack_id, task_id, fixes_task_id) VALUES (1, 4, 2)",
            "INSERT INTO stack_member(stack_id, task_id, fixes_task_id, seq) VALUES (1, 4, 2, 0)",
        ] {
            refuses(&conn, sql, "CHECK");
        }
        conn.execute(
            "INSERT INTO stack_member(stack_id, task_id, fixes_task_id, seq) VALUES (1, 4, 2, 1)",
            [],
        )
        .unwrap();
        refuses(
            &conn,
            "INSERT INTO stack_member(stack_id, task_id, fixes_task_id, seq) VALUES (1, 5, 2, 1)",
            "UNIQUE",
        );
        // A fix of a fix is refused, and so is a fix of a layer in another stack.
        refuses(
            &conn,
            "INSERT INTO stack_member(stack_id, task_id, fixes_task_id, seq) VALUES (1, 5, 4, 1)",
            "layer member of the same stack",
        );
        conn.execute_batch(
            "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id) VALUES (2, 't', 'm', 7);
             INSERT INTO task(workspace_id, title, kind) VALUES (2, 'f', 'build');
             INSERT INTO stack_member(stack_id, task_id, position) VALUES (2, 6, 1);",
        )
        .unwrap();
        refuses(
            &conn,
            "INSERT INTO stack_member(stack_id, task_id, fixes_task_id, seq) VALUES (2, 9, 2, 1)",
            "layer member of the same stack",
        );
        // A fix may not outlive its layer: the deferred foreign key stops the delete at commit.
        refuses(
            &conn,
            "DELETE FROM stack_member WHERE task_id = 2",
            "FOREIGN KEY",
        );
        conn.execute("DELETE FROM stack_member WHERE task_id = 3", [])
            .unwrap();
    }

    #[test]
    fn stack_assembly_layer_and_push_rows_only_move_forward() {
        let conn = stacked();
        conn.execute_batch(
            "INSERT INTO stack_assembly(stack_id, n, state, trunk_sha) VALUES (1, 1, 'pending', 't1');
             INSERT INTO stack_assembly(stack_id, n, state, trunk_sha) VALUES (1, 2, 'pending', 't2');
             INSERT INTO stack_layer(stack_id, assembly, position, task_id, branch, sha, tree,
                                     source_tip, merge_base)
               VALUES (1, 1, 1, 2, 'sr/stack/s1-s/1-t-2', 'a', 'b', 'c', 'd');
             INSERT INTO stack_push(stack_id, assembly, plan_sha256, approved_by)
               VALUES (1, 1, 'plan', 'user');",
        )
        .unwrap();
        refuses(
            &conn,
            "INSERT INTO stack_assembly(stack_id, n, state, trunk_sha) VALUES (1, 3, 'done', 't')",
            "CHECK",
        );
        refuses(
            &conn,
            "INSERT INTO stack_layer(stack_id, assembly, position, task_id, branch, sha, tree,
                                     source_tip, merge_base)
             VALUES (1, 9, 1, 2, 'b', 'a', 'b', 'c', 'd')",
            "FOREIGN KEY",
        );
        refuses(&conn, "UPDATE stack_layer SET sha = 'x'", "append-only");
        refuses(&conn, "DELETE FROM stack_layer", "append-only");
        refuses(&conn, "DELETE FROM stack_assembly", "append-only");
        refuses(
            &conn,
            "UPDATE stack_assembly SET trunk_sha = 'x' WHERE n = 1",
            "only changes state",
        );
        refuses(
            &conn,
            "UPDATE stack_assembly SET state = 'pending' WHERE n = 1",
            "only changes state",
        );
        conn.execute(
            "UPDATE stack_assembly SET state = 'complete' WHERE n = 1",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE stack_assembly SET state = 'abandoned' WHERE n = 2",
            [],
        )
        .unwrap();
        for to in ["abandoned", "complete", "pending"] {
            refuses(
                &conn,
                &format!("UPDATE stack_assembly SET state = '{to}' WHERE n = 1"),
                "only changes state",
            );
        }

        refuses(&conn, "DELETE FROM stack_push", "append-only");
        refuses(
            &conn,
            "UPDATE stack_push SET plan_sha256 = 'x'",
            "written once",
        );
        refuses(
            &conn,
            "UPDATE stack_push SET approved_by = 'x'",
            "written once",
        );
        refuses(
            &conn,
            "UPDATE stack_push SET pushed_shas = '{not json'",
            "CHECK",
        );
        conn.execute(
            "UPDATE stack_push SET branches_pushed_at = 'now', pushed_shas = '[\"a\"]'",
            [],
        )
        .unwrap();
        for sql in [
            "UPDATE stack_push SET branches_pushed_at = 'later'",
            "UPDATE stack_push SET pushed_shas = '[]'",
            "UPDATE stack_push SET branches_pushed_at = NULL",
        ] {
            refuses(&conn, sql, "written once");
        }
        conn.execute(
            "UPDATE stack_push SET pr_numbers = '[1]', gh_stack_number = 9",
            [],
        )
        .unwrap();
        refuses(
            &conn,
            "UPDATE stack_push SET gh_stack_number = 10",
            "written once",
        );
        refuses(
            &conn,
            "UPDATE stack_push SET pr_numbers = '[2]'",
            "written once",
        );
    }

    /// Every value of every column of `table` at the schema `conn` has, as text.
    fn dump(conn: &Connection, table: &str, columns: &[String]) -> Vec<Vec<String>> {
        let cols = columns.join(", ");
        let mut stmt = conn
            .prepare(&format!("SELECT {cols} FROM {table} ORDER BY id"))
            .unwrap();
        stmt.query_map([], |r| {
            (0..columns.len())
                .map(|i| {
                    let v: rusqlite::types::Value = r.get(i)?;
                    Ok(format!("{v:?}"))
                })
                .collect()
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    fn column_names(conn: &Connection, table: &str) -> Vec<String> {
        conn.prepare(&format!(
            "SELECT name FROM pragma_table_info('{table}') ORDER BY cid"
        ))
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn stage_of(conn: &Connection, task: i64) -> String {
        let f = crate::status::load_facts(conn, task).unwrap();
        format!("{:?} {:?}", f.stage, crate::status::derive(&f))
    }

    /// Stages as today's code reads an older database: with empty stand-ins for later schema.
    fn stages_before_0023(conn: &Connection, tasks: i64) -> Vec<String> {
        conn.execute_batch(
            "CREATE TEMP TABLE interrupt(id, task_id);
             CREATE TEMP TABLE interrupt_answer(interrupt_id);
             CREATE TEMP TABLE round_decision(id, task_id, scope, decision, decided_by,
                                              failure_event_id, event_id);
             ALTER TABLE task ADD COLUMN round_rules TEXT NOT NULL DEFAULT 'legacy';
             ALTER TABLE task ADD COLUMN result_check INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE task ADD COLUMN plan_converging INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE stack ADD COLUMN kind TEXT NOT NULL DEFAULT 'before';
             ALTER TABLE stack ADD COLUMN design_task_id INTEGER;
             ALTER TABLE question ADD COLUMN closed_at TEXT;
             CREATE TEMP TABLE design_check(id, task_id, attempt_id, result, event_id);",
        )
        .unwrap();
        let stages = (1..=tasks).map(|t| stage_of(conn, t)).collect();
        conn.execute_batch(
            "DROP TABLE temp.interrupt; DROP TABLE temp.interrupt_answer;
             DROP TABLE temp.round_decision; DROP TABLE temp.design_check;
             ALTER TABLE task DROP COLUMN round_rules;
             ALTER TABLE task DROP COLUMN result_check;
             ALTER TABLE task DROP COLUMN plan_converging;
             ALTER TABLE stack DROP COLUMN kind;
             ALTER TABLE stack DROP COLUMN design_task_id;
             ALTER TABLE question DROP COLUMN closed_at;",
        )
        .unwrap();
        stages
    }

    #[test]
    fn migration_0022_keeps_every_task_stage_and_marks_them_user() {
        let conn = open_memory_at(21).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'planning', 'build');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'plan approval', 'build');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'building', 'debug');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'review', 'build');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'misc', 'misc');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'doc', 'doc');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'stack', 'stack');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'planner running', 'build');
             INSERT INTO task_event(task_id, kind, actor) VALUES (1, 'created', 'test');
             INSERT INTO attempt(task_id, orca_dispatch_id, role, orca_state, liveness)
               VALUES (8, 'ctx_p', 'builder', 'ready', 'live');",
        )
        .unwrap();
        for (task, decided) in [(2, false), (3, true), (4, true)] {
            let ev = crate::store::add_event(&conn, task, None, "plan_submitted", "t", None, None)
                .unwrap();
            conn.execute(
                "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id)
                 VALUES (?1, 1, 'p', 'abc', '[]', ?2)",
                rusqlite::params![task, ev],
            )
            .unwrap();
            let plan = conn.last_insert_rowid();
            if decided {
                conn.execute(
                    "INSERT INTO plan_decision(plan_id, decision, actor, event_id)
                     VALUES (?1, 'approved', 'coordinator', ?2)",
                    rusqlite::params![plan, ev],
                )
                .unwrap();
            } else {
                crate::store::open_wait(&conn, task, "plan_approval", "r1", None, None, "sr")
                    .unwrap();
            }
        }
        conn.execute_batch(
            "INSERT INTO attempt(task_id, orca_dispatch_id, role, plan_id, orca_state, liveness)
               VALUES (3, 'ctx_b', 'builder', 2, 'ready', 'live');
             INSERT INTO attempt(task_id, orca_dispatch_id, role, plan_id, outcome)
               VALUES (4, 'ctx_c', 'builder', 3, 'succeeded');",
        )
        .unwrap();

        let task_columns = column_names(&conn, "task");
        let repo_columns = column_names(&conn, "repo");
        let stages: Vec<String> = stages_before_0023(&conn, 8);
        let tasks = dump(&conn, "task", &task_columns);
        let repos = dump(&conn, "repo", &repo_columns);
        let distinct: std::collections::BTreeSet<&String> = stages.iter().collect();
        assert!(
            distinct.len() >= 4,
            "the seed spans several stages: {stages:?}"
        );

        migrate_for_test(&conn).unwrap();

        let after: Vec<String> = (1..=8).map(|t| stage_of(&conn, t)).collect();
        assert_eq!(after, stages, "no task changes stage");
        assert_eq!(
            dump(&conn, "task", &task_columns),
            tasks,
            "no task value changes"
        );
        assert_eq!(
            dump(&conn, "repo", &repo_columns),
            repos,
            "no repo value changes"
        );
        let flows: Vec<String> = conn
            .prepare("SELECT plan_approval FROM task ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            flows,
            vec!["user"; 8],
            "every existing task keeps the old flow"
        );
        let designs: i64 = conn
            .query_row(
                "SELECT count(*) FROM task WHERE design_doc != 0 OR revises_task_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(designs, 0);
        let repo_flow: String = conn
            .query_row("SELECT plan_approval FROM repo", [], |r| r.get(0))
            .unwrap();
        assert_eq!(repo_flow, "auto", "tasks added afterwards get the new flow");
        let broken: Vec<String> = conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(broken.is_empty(), "{broken:?}");
    }

    #[test]
    fn migration_0022_tables_and_triggers_refuse_what_they_should() {
        let conn = open_memory().unwrap();
        seed(&conn);
        conn.execute_batch(
            "INSERT INTO task(workspace_id, title, kind, design_doc) VALUES (1, 'design', 'doc', 1);
             INSERT INTO task(workspace_id, title, kind, plan_approval)
               VALUES (1, 'build', 'build', 'auto');
             INSERT INTO doc(task_id, revision, body, sha256, event_id) VALUES (2, 1, 'b', 'a', 1);
             INSERT INTO design(origin, task_id, doc_id, goal, sections, sha256)
               VALUES ('doc', 2, 1, 'g', '{}', 'a');
             INSERT INTO design_item(design_id, n, text) VALUES (1, 1, 'one');",
        )
        .unwrap();
        refuses(
            &conn,
            "INSERT INTO design_link(task_id, design_id, event_id) VALUES (3, 1, 1)",
            "must be approved",
        );
        conn.execute_batch(
            "INSERT INTO doc_decision(doc_id, decision, actor, event_id)
               VALUES (1, 'approved', 'coordinator', 1);
             INSERT INTO design_link(task_id, design_id, event_id) VALUES (3, 1, 1);
             INSERT INTO design_link_item(link_id, design_id, n) VALUES (1, 1, 1);",
        )
        .unwrap();
        refuses(
            &conn,
            "INSERT INTO design_link_item(link_id, design_id, n) VALUES (1, 1, 2)",
            "FOREIGN KEY",
        );
        for table in ["design", "design_item", "design_link", "design_link_item"] {
            for sql in [
                format!("UPDATE {table} SET n = n"),
                format!("DELETE FROM {table}"),
            ] {
                let sql = if table == "design" || table == "design_link" {
                    sql.replace("SET n = n", "SET id = id")
                } else {
                    sql
                };
                refuses(&conn, &sql, "append-only");
            }
        }
        refuses(
            &conn,
            "UPDATE task SET plan_approval = 'user' WHERE id = 3",
            "fixed at creation",
        );
        refuses(
            &conn,
            "UPDATE task SET design_doc = 1 WHERE id = 3",
            "fixed at creation",
        );
        refuses(
            &conn,
            "INSERT INTO task(workspace_id, title, kind, plan_approval) VALUES (1, 'x', 'misc', 'auto')",
            "only a build or debug task",
        );
        refuses(
            &conn,
            "INSERT INTO task(workspace_id, title, kind, design_doc) VALUES (1, 'x', 'build', 1)",
            "only a doc task",
        );
        refuses(
            &conn,
            "INSERT INTO task(workspace_id, title, kind, revises_task_id) VALUES (1, 'x', 'doc', 2)",
            "can only revise another design doc",
        );
        refuses(
            &conn,
            "INSERT INTO design(origin, task_id, doc_id, goal, sections, sha256)
             VALUES ('doc', 3, 1, 'g', '{}', 'a')",
            "needs a revision of a design doc task",
        );
        refuses(
            &conn,
            "INSERT INTO design(origin, task_id, source, goal, sections, sha256)
             VALUES ('request', 2, 'words', 'g', '{}', 'a')",
            "belongs to a build or debug task",
        );
        refuses(
            &conn,
            "INSERT INTO repo(path, default_base, plan_approval) VALUES ('/q', 'main', 'maybe')",
            "CHECK",
        );
    }

    #[test]
    fn migration_0024_upgrades_a_live_database() {
        let conn = seed_0022();
        apply(&conn, 23, MIGRATIONS[22]).unwrap();
        let schema = attempt_schema(&conn);
        let columns = attempt_columns(&conn);
        let rows = attempt_rows(&conn);

        apply(&conn, 24, MIGRATIONS[23]).unwrap();
        assert_eq!(attempt_schema(&conn), schema, "triggers and indexes");
        assert_eq!(attempt_columns(&conn), columns, "columns");
        assert_eq!(attempt_rows(&conn), rows, "rows");
        let rules: Vec<String> = conn
            .prepare("SELECT round_rules FROM task ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rules,
            ["agent", "legacy", "legacy", "legacy", "legacy"],
            "only the task that had not started"
        );
        refuses(
            &conn,
            "UPDATE task SET round_rules = 'agent' WHERE id = 2",
            "fixed at creation",
        );
        for (kind, rules, want) in [
            ("doc", "agent", "only a build or debug task"),
            ("build", "cap", "only a doc or stack task"),
        ] {
            refuses(
                &conn,
                &format!(
                    "INSERT INTO task(workspace_id, title, kind, plan_approval, round_rules)
                     VALUES (1, 't', '{kind}', 'auto', '{rules}')"
                ),
                want,
            );
        }

        conn.execute_batch(
            "INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role)
               VALUES (1, 'ctx_d', 'round_decider', 'round-decider');",
        )
        .unwrap();
        let decider = conn.last_insert_rowid();
        let ev = crate::store::add_event(&conn, 1, None, "round_decided", "t", None, None).unwrap();
        let insert = |attempt: i64, by: &str, count: i64| {
            format!(
                "INSERT INTO round_decision(task_id, scope, decision, decided_by, actor,
                                            attempt_id, failure_event_id, lifetime_count, reason,
                                            event_id)
                 VALUES (1, 'build', 'retry', '{by}', 'a', {attempt}, {ev}, {count}, 'r', {ev})"
            )
        };
        refuses(
            &conn,
            &insert(1, "agent", 2),
            "names a round_decider attempt",
        );
        refuses(&conn, &insert(decider, "agent", 4), "CHECK");
        refuses(&conn, &insert(decider, "user", 2), "CHECK");
        conn.execute(&insert(decider, "agent", 2), []).unwrap();
        refuses(&conn, &insert(decider, "agent", 2), "UNIQUE");
        for sql in [
            "UPDATE round_decision SET decision = 'replan'",
            "DELETE FROM round_decision",
            "DELETE FROM attempt",
        ] {
            refuses(&conn, sql, "append-only");
        }
        let broken: Vec<String> = conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(broken.is_empty(), "{broken:?}");
    }

    #[test]
    fn migration_0025_upgrades_a_live_database() {
        let conn = open_memory_at(24).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'unstarted', 'build');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'no design', 'build');
             INSERT INTO task(workspace_id, title, kind, worktree, branch, start_sha)
               VALUES (1, 'started', 'build', '/r/w3', 'sr/t-3', 'aaa');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'attempted', 'debug');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'closed', 'build');
             INSERT INTO task(workspace_id, title, kind, legacy) VALUES (1, 'old', 'debug', 1);
             INSERT INTO task_event(task_id, kind, actor) VALUES (5, 'canceled', 'test');
             INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role, orca_state)
               VALUES (4, 'ctx_4', 'round_decider', 'round-decider', 'ready');",
        )
        .unwrap();
        for task in [1, 3, 4, 5, 6] {
            conn.execute(
                "INSERT INTO design(origin, task_id, source, goal, sections, sha256)
                 VALUES ('request', ?1, 'r', 'g', '{}', 'h')",
                [task],
            )
            .unwrap();
            let design = conn.last_insert_rowid();
            let ev = crate::store::add_event(&conn, task, None, "design_linked", "t", None, None)
                .unwrap();
            conn.execute(
                "INSERT INTO design_link(task_id, design_id, event_id) VALUES (?1, ?2, ?3)",
                [task, design, ev],
            )
            .unwrap();
        }
        let objects = |conn: &Connection| -> Vec<(String, String)> {
            conn.prepare(
                "SELECT name, coalesce(sql, '') FROM sqlite_master
                 WHERE type IN ('trigger', 'index') ORDER BY name",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        let before = objects(&conn);
        let tasks = snapshot_tasks(&conn);
        let columns = attempt_columns(&conn);
        let rows = attempt_rows(&conn);

        apply(&conn, 25, MIGRATIONS[24]).unwrap();

        let after = objects(&conn);
        for object in &before {
            assert!(after.contains(object), "{} is lost or changed", object.0);
        }
        assert_eq!(attempt_columns(&conn), columns);
        assert_eq!(attempt_rows(&conn), rows);
        let upgraded = snapshot_tasks(&conn);
        assert_eq!(upgraded.len(), tasks.len());
        for (old, new) in tasks.iter().zip(&upgraded) {
            assert_eq!(&new[..old.len()], &old[..], "a task row changed");
        }
        let checked: Vec<i64> = conn
            .prepare("SELECT id FROM task WHERE result_check = 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(checked, [1], "only the task that had not started");
        let fk: Vec<String> = conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(fk.is_empty(), "{fk:?}");

        conn.execute_batch(
            "INSERT INTO task(workspace_id, title, kind) VALUES (1, 'c', 'check');
             INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role)
               VALUES (7, 'ctx_c', 'design_checker', 'design-checker');",
        )
        .unwrap();
        for refused in [
            "UPDATE task SET result_check = 0 WHERE id = 1",
            "INSERT INTO task(workspace_id, title, kind, result_check)
             VALUES (1, 'm', 'misc', 1)",
            "DELETE FROM task WHERE id = 1",
            "DELETE FROM attempt",
        ] {
            assert!(conn.execute(refused, []).is_err(), "{refused}");
        }
    }

    #[test]
    fn migration_0026_upgrades_a_live_database() {
        let conn = open_memory_at(25).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main'), ('/r2', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r'),
                                                                   ('x::/r2', 2, '/r2');
             INSERT INTO task(workspace_id, title, kind) VALUES
               (1, 'Stack s', 'stack'), (1, 'a', 'build'), (1, 'b', 'build');
             INSERT INTO task(workspace_id, title, kind, design_doc) VALUES
               (1, 'design', 'doc', 1), (2, 'other repo design', 'doc', 1);
             INSERT INTO stack(workspace_id, name, trunk, carrier_task_id) VALUES (1, 's', 'main', 1);
             INSERT INTO stack_member(stack_id, task_id, position) VALUES (1, 2, 1), (1, 3, 2);
             INSERT INTO stack_assembly(stack_id, n, state, trunk_sha) VALUES (1, 1, 'complete', 'aaaaaaa');
             INSERT INTO stack_layer(stack_id, assembly, position, task_id, branch, sha, tree,
                                     source_tip, merge_base)
               VALUES (1, 1, 1, 2, 'sr/stack/s1-s/1-t-2', 'bbb', 'ccc', 'ddd', 'eee');",
        )
        .unwrap();
        let layer = |conn: &Connection| -> Vec<String> {
            conn.prepare("SELECT stack_id || ' ' || sha || ' ' || tree FROM stack_layer")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let members = |conn: &Connection| -> Vec<String> {
            conn.prepare("SELECT stack_id || ' ' || task_id || ' ' || position FROM stack_member")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let (layers_before, members_before) = (layer(&conn), members(&conn));

        apply(&conn, 26, MIGRATIONS[25]).unwrap();

        assert_eq!(layer(&conn), layers_before);
        assert_eq!(members(&conn), members_before);
        let (kind, design): (String, Option<i64>) = conn
            .query_row(
                "SELECT kind, design_task_id FROM stack WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((kind.as_str(), design), ("before", None));
        refuses(&conn, "UPDATE stack SET trunk = 'x'", "fixed once created");

        // A design stack names a design doc task of its own repo; the others name none.
        conn.execute_batch(
            "INSERT INTO task(workspace_id, title, kind) VALUES (1, 'Stack d', 'stack');",
        )
        .unwrap();
        for (kind, design, want) in [
            ("design", "NULL", "names its design doc task"),
            ("by_hand", "4", "only a design stack"),
            ("design", "2", "design doc task of its own repo"),
            ("design", "5", "design doc task of its own repo"),
            ("bogus", "NULL", "CHECK"),
        ] {
            refuses(
                &conn,
                &format!(
                    "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id, kind,
                                       design_task_id)
                     VALUES (1, 'd', 'main', 6, '{kind}', {design})"
                ),
                want,
            );
        }
        conn.execute(
            "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id, kind, design_task_id)
             VALUES (1, 'd', 'main', 6, 'design', 4)",
            [],
        )
        .unwrap();

        // Recorded bases name a member of a design stack, and are append-only.
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind) VALUES (1, 'c', 'build')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO stack_member(stack_id, task_id, position) VALUES (2, 7, 1)",
            [],
        )
        .unwrap();
        refuses(
            &conn,
            "INSERT INTO stack_base(stack_id, task_id, commit_sha, how)
             VALUES (1, 2, 'abcdef0', 'start')",
            "belongs to a design stack",
        );
        refuses(
            &conn,
            "INSERT INTO stack_base(stack_id, task_id, commit_sha, how)
             VALUES (2, 2, 'abcdef0', 'start')",
            "names a member",
        );
        refuses(
            &conn,
            "INSERT INTO stack_base(stack_id, task_id, commit_sha, how)
             VALUES (2, 7, 'abcdef0', 'rebased')",
            "CHECK",
        );
        refuses(
            &conn,
            "INSERT INTO stack_base(stack_id, task_id, commit_sha, assembly, how)
             VALUES (2, 7, 'abcdef0', 9, 'start')",
            "FOREIGN KEY",
        );
        conn.execute(
            "INSERT INTO stack_base(stack_id, task_id, commit_sha, how)
             VALUES (2, 7, 'abcdef0', 'start')",
            [],
        )
        .unwrap();
        refuses(&conn, "UPDATE stack_base SET how = 'merged'", "append-only");
        refuses(&conn, "DELETE FROM stack_base", "append-only");
        let broken: Vec<String> = conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(broken.is_empty(), "{broken:?}");
    }

    /// A version 22 database: an unstarted task, one planning, one with a plan reviewer running,
    /// one built and one done, all `auto`.
    fn seed_0022() -> Connection {
        let conn = open_memory_at(22).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind, plan_approval)
               VALUES (1, 'unstarted', 'build', 'auto');
             INSERT INTO task(workspace_id, title, kind, plan_approval, worktree)
               VALUES (1, 'planning', 'build', 'auto', '/r/w2');
             INSERT INTO task(workspace_id, title, kind, plan_approval, worktree)
               VALUES (1, 'reviewing', 'build', 'auto', '/r/w3');
             INSERT INTO task(workspace_id, title, kind, plan_approval, worktree)
               VALUES (1, 'building', 'debug', 'auto', '/r/w4');
             INSERT INTO task(workspace_id, title, kind, plan_approval, worktree)
               VALUES (1, 'done', 'build', 'auto', '/r/w5');
             INSERT INTO task_event(task_id, kind, actor) VALUES (5, 'done', 'test');
             INSERT INTO attempt(task_id, orca_dispatch_id, role, orca_state, liveness)
               VALUES (2, 'ctx_p', 'builder', 'ready', 'live');",
        )
        .unwrap();
        for task in [3, 4] {
            let ev = crate::store::add_event(&conn, task, None, "plan_submitted", "t", None, None)
                .unwrap();
            conn.execute(
                "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id, review_required)
                 VALUES (?1, 1, 'p', 'abc', '[]', ?2, 1)",
                rusqlite::params![task, ev],
            )
            .unwrap();
            let plan = conn.last_insert_rowid();
            if task == 3 {
                conn.execute(
                    "INSERT INTO attempt(task_id, orca_dispatch_id, role, plan_id, orca_state,
                                         liveness)
                     VALUES (3, 'ctx_pr', 'plan_reviewer', ?1, 'ready', 'live')",
                    [plan],
                )
                .unwrap();
            } else {
                conn.execute(
                    "INSERT INTO plan_decision(plan_id, decision, actor, event_id)
                     VALUES (?1, 'approved', 'coordinator', ?2)",
                    rusqlite::params![plan, ev],
                )
                .unwrap();
            }
        }
        conn
    }

    #[test]
    fn migration_0023_moves_started_auto_tasks_to_user_and_keeps_stages() {
        let conn = seed_0022();
        let stages = stages_before_0023(&conn, 5);
        migrate_for_test(&conn).unwrap();
        let after: Vec<String> = (1..=5).map(|t| stage_of(&conn, t)).collect();
        assert_eq!(after, stages);
        let flows: Vec<String> = conn
            .prepare("SELECT plan_approval FROM task ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(flows, ["auto", "user", "user", "user", "auto"]);
        let logged: i64 = conn
            .query_row(
                "SELECT count(*) FROM task_event WHERE kind = 'plan_approval_kept'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(logged, 3);
        refuses(
            &conn,
            "UPDATE task SET plan_approval = 'auto' WHERE id = 2",
            "fixed at creation",
        );
    }

    #[test]
    fn migration_0023_tables_refuse_updates_and_deletes() {
        let conn = seed_0022();
        migrate_for_test(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO wait(task_id, kind, reason, opened_event_id)
               VALUES (1, 'user_input', 'I-1', 1);
             INSERT INTO interrupt(id, task_id, rule, why, raised_by, wait_id, event_id)
               VALUES (1, 1, 'design', 'w', 'sr', last_insert_rowid(), 1);
             INSERT INTO interrupt_answer(interrupt_id, answer, actor, event_id)
               VALUES (1, 'a', 'coordinator', 1);",
        )
        .unwrap();
        for sql in [
            "UPDATE interrupt SET why = 'x'",
            "DELETE FROM interrupt",
            "UPDATE interrupt_answer SET answer = 'x'",
            "DELETE FROM interrupt_answer",
        ] {
            refuses(&conn, sql, "append-only");
        }
        refuses(
            &conn,
            "INSERT INTO interrupt(task_id, rule, why, raised_by, wait_id, event_id)
             VALUES (1, 'money', 'w', 'sr', 1, 1)",
            "CHECK constraint",
        );
    }

    #[test]
    fn migration_0028_backfills_completed_pushes_and_guards_its_tables() {
        let conn = open_memory_at(27).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES
               (1, 'Stack s', 'stack'), (1, 'Stack d', 'stack'), (1, 'a', 'build');
             INSERT INTO task(workspace_id, title, kind, design_doc)
               VALUES (1, 'design', 'doc', 1);
             INSERT INTO stack(workspace_id, name, trunk, carrier_task_id) VALUES (1, 's', 'main', 1);
             INSERT INTO stack(workspace_id, name, trunk, carrier_task_id, kind, design_task_id)
               VALUES (1, 'd', 'main', 2, 'design', 4);
             INSERT INTO stack_assembly(stack_id, n, state, trunk_sha) VALUES
               (1, 1, 'complete', 'aaaaaaa'), (1, 2, 'complete', 'aaaaaaa'),
               (2, 1, 'complete', 'aaaaaaa');
             INSERT INTO stack_push(stack_id, assembly, plan_sha256, approved_by,
                                    branches_pushed_at, pushed_shas, pr_numbers, gh_stack_number)
               VALUES (1, 1, 'p1', 'coordinator', 'now', '{}', '[1,2]', 7);
             INSERT INTO stack_push(stack_id, assembly, plan_sha256, approved_by,
                                    branches_pushed_at, pushed_shas)
               VALUES (1, 2, 'p2', 'coordinator', 'now', '{}');",
        )
        .unwrap();
        apply(&conn, 28, MIGRATIONS[27]).unwrap();
        let rows: Vec<(Option<String>, Option<String>)> = conn
            .prepare("SELECT completed_at, pr_mode FROM stack_push ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(rows[0].0.is_some() && rows[0].1.as_deref() == Some("ready"));
        assert_eq!(rows[1], (None, None), "an unfinished push stays unfinished");

        // The new columns are written once, like the rest of a push's results.
        conn.execute(
            "UPDATE stack_push SET completed_at = 'now', pr_mode = 'none' WHERE id = 2",
            [],
        )
        .unwrap();
        refuses(
            &conn,
            "UPDATE stack_push SET completed_at = 'x'",
            "written once",
        );
        refuses(
            &conn,
            "UPDATE stack_push SET pr_mode = 'draft' WHERE id = 2",
            "written once",
        );
        refuses(
            &conn,
            "INSERT INTO stack_push(stack_id, assembly, plan_sha256, approved_by, pr_mode)
             VALUES (2, 1, 'q', 'c', 'bogus')",
            "CHECK",
        );

        // A ready row belongs to a design stack and names what it was shown.
        let ins = |stack: i64, kind: &str, plan: &str, by: &str| {
            format!(
                "INSERT INTO stack_ready(stack_id, assembly, kind, plan_sha256, by, tasks)
                 VALUES ({stack}, 1, '{kind}', {plan}, '{by}', '[3]')"
            )
        };
        refuses(
            &conn,
            &ins(1, "ready", "'p'", "coordinator"),
            "design stack",
        );
        refuses(
            &conn,
            &ins(2, "ready", "NULL", "coordinator"),
            "names the plan",
        );
        refuses(&conn, &ins(2, "ready", "'p'", "push"), "names the plan");
        refuses(&conn, &ins(2, "undo", "'p'", "push"), "names no plan");
        refuses(&conn, &ins(2, "redo", "NULL", "push"), "CHECK");
        conn.execute(&ins(2, "ready", "'p'", "coordinator"), [])
            .unwrap();
        conn.execute(&ins(2, "undo", "NULL", "push"), []).unwrap();
        refuses(&conn, "DELETE FROM stack_ready", "append-only");
        refuses(&conn, "UPDATE stack_ready SET words = 'x'", "written once");
        refuses(&conn, "UPDATE stack_ready SET tasks = '[]'", "written once");
        conn.execute(
            "UPDATE stack_ready SET done_at = 'now', gh_stack_number = 7 WHERE id = 1",
            [],
        )
        .unwrap();
        refuses(
            &conn,
            "UPDATE stack_ready SET done_at = 'later' WHERE id = 1",
            "written once",
        );
        refuses(
            &conn,
            "UPDATE stack_ready SET gh_stack_number = 8 WHERE id = 1",
            "written once",
        );

        // A PR sr stack ready opened is recorded once and never changed.
        conn.execute(
            "INSERT INTO stack_ready_pr(ready_id, stack_id, task_id, branch, pr_number)
             VALUES (1, 2, 3, 'b', 11)",
            [],
        )
        .unwrap();
        refuses(
            &conn,
            "INSERT INTO stack_ready_pr(ready_id, stack_id, task_id, branch, pr_number)
             VALUES (2, 2, 3, 'b', 12)",
            "ready row of its own stack",
        );
        refuses(
            &conn,
            "INSERT INTO stack_ready_pr(ready_id, stack_id, task_id, branch, pr_number)
             VALUES (1, 2, 3, 'c', 11)",
            "UNIQUE",
        );
        refuses(
            &conn,
            "UPDATE stack_ready_pr SET pr_number = 5",
            "append-only",
        );
        refuses(&conn, "DELETE FROM stack_ready_pr", "append-only");
    }

    #[test]
    fn migration_0032_adds_plan_converging_and_keeps_stages() {
        let conn = open_memory_at(31).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind, plan_approval, round_rules, worktree)
               VALUES (1, 'stopped', 'build', 'user', 'agent', '/r/w1');
             INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role, outcome)
               VALUES (1, 'ctx_author', 'builder', 'planner', 'succeeded');",
        )
        .unwrap();
        // Four failed plan reviews, each on its own revision of one cycle.
        for n in 1..=4 {
            let ev = |kind: &str| {
                crate::store::add_event(&conn, 1, None, kind, "t", None, None).unwrap()
            };
            let plan_ev = ev("plan_submitted");
            conn.execute(
                "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id, review_required)
                 VALUES (1, ?1, 'b', 's', '[]', ?2, 1)",
                rusqlite::params![n, plan_ev],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role, plan_id, outcome)
                 VALUES (1, ?1, 'plan_reviewer', 'plan-reviewer', ?2, 'succeeded')",
                rusqlite::params![format!("ctx_pr{n}"), n],
            )
            .unwrap();
            let attempt = conn.last_insert_rowid();
            let verdict_ev = ev("plan_review_verdict");
            conn.execute(
                "INSERT INTO plan_verdict(task_id, attempt_id, plan_id, result, body, event_id)
                 VALUES (1, ?1, ?2, 'fail', '{}', ?3)",
                rusqlite::params![attempt, n, verdict_ev],
            )
            .unwrap();
        }
        // Today's code reads the older schema with the later question column as a stand-in.
        let stage = |conn: &Connection| {
            conn.execute_batch("ALTER TABLE question ADD COLUMN closed_at TEXT")
                .unwrap();
            let st = stage_of(conn, 1);
            conn.execute_batch("ALTER TABLE question DROP COLUMN closed_at")
                .unwrap();
            st
        };
        // Today's code reads the older schema with the new column as a stand-in.
        conn.execute_batch(
            "ALTER TABLE task ADD COLUMN plan_converging INTEGER NOT NULL DEFAULT 0",
        )
        .unwrap();
        let before = stage(&conn);
        conn.execute_batch("ALTER TABLE task DROP COLUMN plan_converging")
            .unwrap();
        assert!(before.contains("StuckPlanReviewLimit"), "{before}");

        apply(&conn, 32, MIGRATIONS[31]).unwrap();

        assert_eq!(stage(&conn), before, "a stopped task stays stopped");
        let flag: i64 = conn
            .query_row("SELECT plan_converging FROM task WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(flag, 0, "an existing task keeps the cap");
        refuses(
            &conn,
            "UPDATE task SET plan_converging = 1 WHERE id = 1",
            "fixed at creation",
        );
        refuses(
            &conn,
            "INSERT INTO task(workspace_id, title, kind, plan_converging)
             VALUES (1, 'd', 'doc', 1)",
            "can converge",
        );
        refuses(
            &conn,
            "INSERT INTO task(workspace_id, title, kind, plan_converging)
             VALUES (1, 'b', 'build', 1)",
            "can converge",
        );
        refuses(
            &conn,
            "INSERT INTO task(workspace_id, title, kind, round_rules, plan_converging)
             VALUES (1, 'b', 'build', 'agent', 2)",
            "CHECK",
        );
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind, round_rules, plan_converging)
             VALUES (1, 'b', 'build', 'agent', 1)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn migration_0033_adds_extra_worktrees_and_probes() {
        let conn = open_memory_at(32).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind, worktree)
               VALUES (1, 't', 'build', '/r/w1');
             INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role)
               VALUES (1, 'ctx_a', 'builder', 'builder');",
        )
        .unwrap();
        apply(&conn, 33, MIGRATIONS[32]).unwrap();
        let add = |admin: &str, stamp: &str, state: &str| {
            conn.execute(
                "INSERT INTO task_extra_worktree(task_id, repo_id, path, admin_id, stamp, state)
                 VALUES (1, 1, '/x', ?1, ?2, ?3)",
                rusqlite::params![admin, stamp, state],
            )
        };
        add("base", "line", "recorded").unwrap();
        assert!(
            add("base", "line", "recorded").is_err(),
            "one row per registration"
        );
        add("base", "other line", "kept").unwrap();
        assert!(add("b", "l", "bogus").is_err());
        assert!(add("b", "", "recorded").is_err(), "a stamp is never empty");
        assert!(add("", "l", "recorded").is_err());
        conn.execute(
            "INSERT INTO worktree_probe(attempt_id, tool_use_id, taken_at, snapshot)
             VALUES (1, 'tu', 5, '{}')",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO worktree_probe(attempt_id, tool_use_id, taken_at, snapshot)
                 VALUES (1, 'tu', 6, '{}')",
                [],
            )
            .is_err()
        );
    }
    const MIGRATION_0034: &str = include_str!("migrations/0034_question_closed.sql");

    fn index_of_0034() -> usize {
        MIGRATIONS
            .iter()
            .position(|m| *m == MIGRATION_0034)
            .expect("0034 is registered")
    }

    #[test]
    fn migration_0034_follows_its_predecessor() {
        let at = index_of_0034();
        let has_0033 = MIGRATIONS.contains(&include_str!("migrations/0033_extra_worktrees.sql"));
        let want = if has_0033 {
            include_str!("migrations/0033_extra_worktrees.sql")
        } else {
            include_str!("migrations/0032_plan_converging.sql")
        };
        assert_eq!(MIGRATIONS[at - 1], want);
        assert_eq!(
            MIGRATIONS[at + 1],
            include_str!("migrations/0035_repo_jj.sql"),
            "0035 follows 0034"
        );
    }

    const MIGRATION_0036: &str = include_str!("migrations/0036_task_pinned.sql");
    const MIGRATION_0037: &str = include_str!("migrations/0037_plan_marks.sql");

    fn index_of_0037() -> usize {
        MIGRATIONS
            .iter()
            .position(|m| *m == MIGRATION_0037)
            .expect("0037 is registered")
    }

    #[test]
    fn migration_0037_follows_0036_and_precedes_0038() {
        let at = index_of_0037();
        assert_eq!(MIGRATIONS[at - 1], MIGRATION_0036);
        assert_eq!(MIGRATIONS[at + 1], MIGRATION_0038);
    }

    const MIGRATION_0038: &str = include_str!("migrations/0038_prompt_test.sql");

    fn index_of_0038() -> usize {
        MIGRATIONS
            .iter()
            .position(|m| *m == MIGRATION_0038)
            .expect("0038 is registered")
    }

    #[test]
    fn migration_0038_follows_0037_and_precedes_0039() {
        let at = index_of_0038();
        assert_eq!(MIGRATIONS[at - 1], MIGRATION_0037);
        assert_eq!(MIGRATIONS[at + 1], MIGRATION_0039);
    }

    /// The `EXPLAIN QUERY PLAN` lines of a reader's query.
    fn query_plan(conn: &Connection, sql: &str) -> Vec<String> {
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(["[1,2]"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// Whether some line reads all of `attempt` or `task_event`, under its name or alias.
    fn scans_workers_or_events(plan: &[String]) -> bool {
        plan.iter().any(|l| {
            ["attempt", "task_event", "a", "e"]
                .iter()
                .any(|t| l == &format!("SCAN {t}") || l.starts_with(&format!("SCAN {t} ")))
        })
    }

    #[test]
    fn page_indexes_find_a_tasks_workers() {
        let conn = open_memory().unwrap();
        for sql in [
            crate::status::PLAIN_ATTEMPTS_SQL,
            crate::view::LAST_WORKERS_SQL,
            crate::pipeline::ATTEMPTS_SQL,
        ] {
            let plan = query_plan(&conn, sql);
            assert!(
                plan.iter().any(|l| l.contains("attempt_task")),
                "{sql}: {plan:#?}"
            );
            assert!(!scans_workers_or_events(&plan), "{sql}: {plan:#?}");
        }
    }

    #[test]
    fn page_indexes_find_a_workers_events() {
        let conn = open_memory().unwrap();
        let plan = query_plan(&conn, crate::pipeline::ATTEMPTS_SQL);
        let events = plan
            .iter()
            .filter(|l| l.contains("task_event_attempt"))
            .count();
        assert_eq!(events, 4, "first, last, done and scope events: {plan:#?}");
        assert!(!scans_workers_or_events(&plan), "{plan:#?}");
    }

    #[test]
    fn page_indexes_upgrade_a_database_with_rows() {
        let conn = open_memory_at(39).unwrap();
        seed(&conn);
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_1')",
            [],
        )
        .unwrap();
        migrate_for_test(&conn).unwrap();
        let indexes: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index'
                 AND name IN ('attempt_task', 'task_event_attempt')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 2);
    }

    const MIGRATION_0039: &str = include_str!("migrations/0039_prompt_test_projects_fixed.sql");
    const MIGRATION_0040: &str = include_str!("migrations/0040_page_indexes.sql");

    #[test]
    fn migration_0040_follows_0039_and_precedes_0041() {
        let at = MIGRATIONS
            .iter()
            .position(|m| *m == MIGRATION_0040)
            .expect("0040 is registered");
        assert_eq!(MIGRATIONS[at - 1], MIGRATION_0039);
        assert_eq!(MIGRATIONS[at + 1], MIGRATION_0041);
    }

    #[test]
    fn migration_0039_follows_0038() {
        let at = MIGRATIONS
            .iter()
            .position(|m| *m == MIGRATION_0039)
            .expect("0039 is registered");
        assert_eq!(MIGRATIONS[at - 1], MIGRATION_0038);
    }

    const MIGRATION_0041: &str = include_str!("migrations/0041_work_goals.sql");

    #[test]
    fn migration_0041_keeps_tasks_and_guards_its_tables() {
        let at = MIGRATIONS
            .iter()
            .position(|m| *m == MIGRATION_0041)
            .expect("0041 is registered");
        assert_eq!(MIGRATIONS[at - 1], MIGRATION_0040);
        assert_eq!(at + 1, MIGRATIONS.len(), "0041 is the newest migration");
        let conn = open_memory_at(at).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(id, path, default_base) VALUES (1, '/a', 'main'), (2, '/b', 'main');
             INSERT INTO workspace(id, orca_id, repo_id, path)
               VALUES (1, 'a', 1, '/a'), (2, 'b', 2, '/b');
             INSERT INTO project(id, name, director_workspace_id) VALUES (1, 'Mira', 2);
             UPDATE workspace SET project_id = 1 WHERE id = 2;
             INSERT INTO task(id, workspace_id, title, kind)
               VALUES (1, 1, 'a', 'misc'), (2, 1, 'b', 'build'), (3, 2, 'c', 'misc');",
        )
        .unwrap();
        let tasks = |conn: &Connection| -> Vec<(i64, String, String)> {
            conn.prepare("SELECT id, title, kind FROM task ORDER BY id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let before = tasks(&conn);
        migrate_for_test(&conn).unwrap();
        assert_eq!(tasks(&conn), before);

        conn.execute_batch(
            "INSERT INTO work_goal(id, name, summary, repo_id) VALUES (1, 'g', 's', 1);
             INSERT INTO task_label(task_id, goal_id) VALUES (1, 1);
             INSERT INTO task_link(kind, from_task_id, to_task_id) VALUES ('replaces', 2, 1);
             INSERT INTO work_map_log(actor, action) VALUES ('sr', 'x');",
        )
        .unwrap();
        for bad in [
            "UPDATE work_map_log SET action = 'y'",
            "DELETE FROM work_map_log",
            "DELETE FROM work_goal",
            "INSERT INTO task_label(task_id, goal_id) VALUES (3, 1)",
            "UPDATE task_label SET task_id = 3 WHERE task_id = 1",
            "UPDATE work_goal SET project_id = 1, repo_id = NULL",
            "UPDATE work_goal SET repo_id = 2",
            "INSERT INTO work_goal(name, summary) VALUES ('g', 's')",
            "INSERT INTO work_goal(name, summary, repo_id, project_id) VALUES ('g', 's', 1, 1)",
            "INSERT INTO task_link(kind, from_task_id, to_task_id) VALUES ('after', 1, 1)",
            "INSERT INTO task_link(kind, from_task_id, to_task_id) VALUES ('replaces', 3, 1)",
        ] {
            assert!(conn.execute_batch(bad).is_err(), "{bad}");
        }
        // The one move there is: from a repo to a project that repo is in.
        conn.execute_batch(
            "UPDATE workspace SET project_id = 1 WHERE id = 1;
             UPDATE work_goal SET project_id = 1, repo_id = NULL;",
        )
        .unwrap();
        assert!(
            conn.execute_batch("UPDATE work_goal SET repo_id = 1, project_id = NULL")
                .is_err()
        );
    }

    #[test]
    fn migration_0037_marks_old_verdicts_unmarked() {
        let at = index_of_0037();
        let conn = open_memory_at(at).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 't', 'build');
             INSERT INTO task_event(task_id, kind, actor) VALUES (1, 'plan_submitted', 'w');
             INSERT INTO plan(task_id, revision, body, sha256, steps, event_id, review_required)
               VALUES (1, 1, 'b', 's', '[]', 1, 1);
             INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role, plan_id, outcome)
               VALUES (1, 'ctx_old', 'plan_reviewer', 'plan-reviewer', 1, 'succeeded');
             INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role, plan_id, outcome)
               VALUES (1, 'ctx_bad', 'plan_reviewer', 'plan-reviewer', 1, 'succeeded');
             INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role, plan_id, outcome)
               VALUES (1, 'ctx_new', 'plan_reviewer', 'plan-reviewer', 1, 'succeeded');
             INSERT INTO plan_verdict(task_id, attempt_id, plan_id, result, body, event_id)
               VALUES (1, 1, 1, 'pass', '{}', 1);",
        )
        .unwrap();
        apply(&conn, at + 1, MIGRATIONS[at]).unwrap();

        let marked: i64 = conn
            .query_row("SELECT marked FROM plan_verdict WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(marked, 0, "a verdict from before the marks reads unmarked");

        // Each insert has its own attempt, so only the CHECK can refuse the bad value.
        let insert = |attempt: i64, marked: i64| {
            conn.execute(
                "INSERT INTO plan_verdict(task_id, attempt_id, plan_id, result, body, event_id, marked)
                 VALUES (1, ?1, 1, 'pass', '{}', 1, ?2)",
                rusqlite::params![attempt, marked],
            )
        };
        let err = insert(2, 2).unwrap_err().to_string();
        assert!(err.contains("CHECK constraint failed"), "{err}");
        insert(3, 1).unwrap();
        let first: i64 = conn
            .query_row(
                "SELECT min(id) FROM plan_verdict WHERE marked = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(first, 2);

        for sql in [
            "UPDATE plan_verdict SET marked = 1 WHERE id = 1",
            "DELETE FROM plan_verdict WHERE id = 1",
        ] {
            let err = conn.execute(sql, []).unwrap_err().to_string();
            assert!(err.contains("append-only"), "{sql}: {err}");
        }
    }

    #[test]
    fn prompt_test_triggers_refuse_update_delete_late_insert_wrong_kind_and_second_open() {
        let conn = open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'a', 'build');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'b', 'misc');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'c', 'debug');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'd', 'build');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'e', 'build');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (4, 'ctx_one');",
        )
        .unwrap();
        let propose = |n: i64| {
            conn.execute(
                "INSERT INTO prompt_test(change, measure, size, if_better, if_no_difference,
                                         if_worse, digest)
                 VALUES ('prove-claims', 'all-findings', 5, 'a', 'b', 'c', ?1)",
                rusqlite::params![format!("{n:064}")],
            )
            .unwrap();
        };
        propose(1);
        propose(2);
        let group = |task: i64, pair: i64, arm: &str| {
            format!(
                "INSERT INTO prompt_test_task(task_id, test_id, repo_id, pair_no, arm)
                 VALUES ({task}, 1, 1, {pair}, '{arm}')"
            )
        };
        refuses(&conn, &group(1, 0, "today"), "is not open");
        refuses(
            &conn,
            "UPDATE prompt_test SET started_at = 'now' WHERE id = 1",
            "only after the user approved",
        );
        conn.execute_batch(
            "UPDATE prompt_test SET approved_at = 'now' WHERE id IN (1, 2);
             UPDATE prompt_test SET started_at = 'now' WHERE id = 1;",
        )
        .unwrap();
        refuses(
            &conn,
            "UPDATE prompt_test SET started_at = 'now' WHERE id = 2",
            "another prompt test is open",
        );
        refuses(
            &conn,
            "UPDATE prompt_test SET size = 6 WHERE id = 1",
            "proposal is fixed",
        );
        refuses(
            &conn,
            "UPDATE prompt_test SET approved_at = 'later' WHERE id = 1",
            "set once",
        );
        refuses(&conn, "DELETE FROM prompt_test WHERE id = 1", "append-only");
        refuses(
            &conn,
            "UPDATE prompt_test SET stopped_at = 'now' WHERE id = 2",
            "only a started prompt test stops",
        );

        refuses(&conn, &group(2, 0, "today"), "only a build or debug task");
        refuses(
            &conn,
            &group(4, 0, "today"),
            "before the task has any attempt",
        );
        conn.execute_batch(&group(1, 0, "today")).unwrap();
        refuses(&conn, &group(3, 0, "today"), "UNIQUE constraint failed");
        conn.execute_batch(&group(3, 0, "changed")).unwrap();
        refuses(
            &conn,
            "UPDATE prompt_test_task SET arm = 'changed' WHERE task_id = 1",
            "keeps its prompt test group",
        );
        refuses(
            &conn,
            "DELETE FROM prompt_test_task WHERE task_id = 1",
            "keeps its prompt test group",
        );
        conn.execute_batch("INSERT INTO repo(path, default_base) VALUES ('/s', 'main');")
            .unwrap();
        refuses(
            &conn,
            "INSERT INTO prompt_test_task(task_id, test_id, repo_id, pair_no, arm)
             VALUES (5, 1, 2, 1, 'today')",
            "is not the task",
        );

        conn.execute_batch(
            "UPDATE prompt_test SET stopped_at = 'now', stop_reason = 'done' WHERE id = 1",
        )
        .unwrap();
        refuses(&conn, &group(5, 1, "today"), "is not open");
        refuses(
            &conn,
            "UPDATE prompt_test SET stop_reason = 'other' WHERE id = 1",
            "set once",
        );
    }

    #[test]
    fn migration_0034_closes_open_questions_on_closed_tasks() {
        let at = index_of_0034();
        let conn = open_memory_at(at).unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'done', 'build');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'canceled', 'build');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 'open', 'build');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'ctx_1');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (2, 'ctx_2');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (3, 'ctx_3');
             INSERT INTO task_event(task_id, kind, actor) VALUES (1, 'done', 'coordinator');
             INSERT INTO task_event(task_id, kind, actor) VALUES (2, 'done', 'coordinator');
             INSERT INTO task_event(task_id, kind, actor) VALUES (2, 'canceled', 'coordinator');
             INSERT INTO question(task_id, attempt_id, kind, text) VALUES (1, 1, 'question', 'q1');
             INSERT INTO question(task_id, attempt_id, kind, text) VALUES (1, 1, 'escalation', 'q2');
             INSERT INTO question(task_id, attempt_id, kind, text, answer, answered_at, answered_by)
               VALUES (1, 1, 'question', 'q3', 'yes', '2026-01-01T00:00:00Z', 'coordinator');
             INSERT INTO question(task_id, attempt_id, kind, text) VALUES (2, 2, 'question', 'q4');
             INSERT INTO question(task_id, attempt_id, kind, text) VALUES (3, 3, 'question', 'q5');
             INSERT INTO task_event(task_id, kind, actor) VALUES (1, 'wait_opened', 'sr');
             INSERT INTO wait(task_id, kind, reason, attempt_id, question_id, opened_event_id)
               VALUES (1, 'user_input', 'Q-1', 1, 1, last_insert_rowid());
             INSERT INTO task_event(task_id, kind, actor) VALUES (2, 'wait_opened', 'sr');
             INSERT INTO wait(task_id, kind, reason, attempt_id, question_id, opened_event_id)
               VALUES (2, 'user_input', 'Q-4', 2, 4, last_insert_rowid());
             INSERT INTO needs_you(task_id, kind, ref_id, pin, asker, user_here, question, choices,
                                   decision, decision_text, decision_via, decided_at, decision_seq)
               VALUES (2, 'question', 4, 'Q-4', 'chief', 0, 'q', '[]',
                       'answer', 'use sqlite', 'chief', '2026-12-28T10:00:00Z', 1);
             INSERT INTO task_event(task_id, kind, actor) VALUES (3, 'wait_opened', 'sr');
             INSERT INTO wait(task_id, kind, reason, attempt_id, question_id, opened_event_id)
               VALUES (3, 'user_input', 'Q-5', 3, 5, last_insert_rowid());",
        )
        .unwrap();
        apply(&conn, at + 1, MIGRATIONS[at]).unwrap();

        let state = |q: i64| -> (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) {
            conn.query_row(
                "SELECT answer, closed_at, closed_by, closed_reason FROM question WHERE id = ?1",
                [q],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        let (a, at1, by, why) = state(1);
        assert!(a.is_none() && at1.is_some());
        assert_eq!(by.as_deref(), Some("sr"));
        assert_eq!(why.as_deref(), Some("T-1 was already done"));
        assert_eq!(state(2).3.as_deref(), Some("T-1 was already done"));
        assert_eq!(state(3).0.as_deref(), Some("yes"), "an answer stays");
        assert!(state(3).1.is_none());
        assert_eq!(
            state(4).3.as_deref(),
            Some("T-2 was already canceled"),
            "the latest closing event names how it closed"
        );
        assert!(
            state(5).1.is_none(),
            "a question on an open task stays open"
        );

        let events = |kind: &str| -> Vec<String> {
            conn.prepare("SELECT body FROM task_event WHERE kind = ?1 ORDER BY id")
                .unwrap()
                .query_map([kind], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            events("question_closed"),
            [
                "Q-1 closed: T-1 was already done",
                "Q-2 closed: T-1 was already done",
                "Q-4 closed: T-2 was already canceled\nN-1 held the user's answer, not relayed: use sqlite"
            ]
        );
        assert_eq!(
            events("wait_closed"),
            ["user_input: Q-1 closed", "user_input: Q-4 closed"]
        );
        let waits: Vec<(i64, Option<String>)> = conn
            .prepare(
                "SELECT w.question_id, e.body FROM wait w
                 LEFT JOIN task_event e ON e.id = w.closed_event_id
                 WHERE w.closed_at IS NOT NULL ORDER BY w.id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            waits,
            [
                (1, Some("user_input: Q-1 closed".to_owned())),
                (4, Some("user_input: Q-4 closed".to_owned()))
            ]
        );
        let open: i64 = conn
            .query_row(
                "SELECT count(*) FROM wait WHERE closed_at IS NULL AND question_id = 5",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(open, 1, "the wait of a running task's question stays");
    }

    #[test]
    fn question_settles_once_as_answered_or_closed() {
        let conn = open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 't', 'build');
             INSERT INTO question(task_id, kind, text) VALUES (1, 'question', 'a');
             INSERT INTO question(task_id, kind, text) VALUES (1, 'question', 'b');
             INSERT INTO question(task_id, kind, text) VALUES (1, 'question', 'c');",
        )
        .unwrap();
        let now = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";
        let append_only = "append-only";
        // Closed rows need who and a reason; answered rows must not look closed.
        for bad in [
            format!("UPDATE question SET closed_at = {now}, closed_by = 'x' WHERE id = 1"),
            format!(
                "UPDATE question SET closed_at = {now}, closed_by = 'x', closed_reason = '  ' WHERE id = 1"
            ),
            format!("UPDATE question SET closed_at = {now}, closed_reason = 'r' WHERE id = 1"),
            "UPDATE question SET closed_by = 'x', closed_reason = 'r' WHERE id = 1".to_owned(),
            format!(
                "UPDATE question SET closed_at = {now}, closed_by = 'x', closed_reason = 'r',
                 answer = 'a', answered_at = {now} WHERE id = 1"
            ),
            format!(
                "UPDATE question SET answer = 'a', answered_at = {now}, closed_by = 'x' WHERE id = 1"
            ),
            format!(
                "UPDATE question SET text = 'z', closed_at = {now}, closed_by = 'x', closed_reason = 'r' WHERE id = 1"
            ),
            "UPDATE question SET text = 'z' WHERE id = 1".to_owned(),
        ] {
            refuses(&conn, &bad, append_only);
        }
        conn.execute(
            &format!(
                "UPDATE question SET closed_at = {now}, closed_by = 'coordinator',
                 closed_reason = 'worker ended' WHERE id = 1"
            ),
            [],
        )
        .unwrap();
        conn.execute(
            &format!("UPDATE question SET answer = 'yes', answered_at = {now}, answered_by = 'c' WHERE id = 2"),
            [],
        )
        .unwrap();
        // Settled once: neither a second close, a late answer, nor an edit.
        for bad in [
            format!("UPDATE question SET answer = 'late', answered_at = {now} WHERE id = 1"),
            format!(
                "UPDATE question SET closed_at = {now}, closed_by = 'x', closed_reason = 'r' WHERE id = 1"
            ),
            format!(
                "UPDATE question SET closed_at = {now}, closed_by = 'x', closed_reason = 'r' WHERE id = 2"
            ),
            "UPDATE question SET closed_reason = 'other' WHERE id = 1".to_owned(),
            "UPDATE question SET answer = 'other' WHERE id = 2".to_owned(),
        ] {
            refuses(&conn, &bad, append_only);
        }
        refuses(&conn, "DELETE FROM question WHERE id = 3", append_only);
    }
}
