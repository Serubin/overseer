//! SQLite store: connection setup and embedded migrations.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::Connection;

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
];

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
}
