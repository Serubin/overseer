//! How fast the status page is, on a generated database.

#[path = "support/page_data.rs"]
mod page_data;

use std::io::{BufRead, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant, SystemTime};

use page_data::{EVENTS_PER_TASK, Shapes, generate};
use rusqlite::Connection;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::types::Value;
use sr::status::Status;
use sr::ui::GroupBy;
use sr::ui_refresh::OrcaState;
use sr::view::TaskRow;

/// Keeps the user's own config out of the pages built in this process.
fn isolate() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let none = std::env::temp_dir().join("sr-page-speed-no-config/config.toml");
        // SAFETY: every test calls this first, so nothing reads the environment meanwhile.
        unsafe { std::env::set_var("SR_CONFIG", none) };
    });
}

struct Data {
    dir: tempfile::TempDir,
    units: Vec<Shapes>,
}

impl Data {
    fn new(tasks: usize) -> Data {
        isolate();
        let dir = tempfile::tempdir().unwrap();
        let units = generate(&dir.path().join("sr.db"), tasks);
        Data { dir, units }
    }

    fn open(&self) -> Connection {
        sr::db::open(&self.dir.path().join("sr.db")).unwrap()
    }
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn load(db: &Connection) -> String {
    let orca = OrcaState::new(SystemTime::now());
    sr::ui::page(db, GroupBy::Repo, "token", SystemTime::now(), &orca).unwrap()
}

/// How many SQL statements one page load runs on a read-only connection.
fn statements(data: &Data) -> usize {
    let mut db = data.open();
    db.pragma_update(None, "query_only", "ON").unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ran);
    db.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(move |_: TraceEvent<'_>| {
            counter.fetch_add(1, Ordering::Relaxed);
        }),
    )
    .unwrap();
    load(&db);
    ran.load(Ordering::Relaxed)
}

#[test]
fn rare_shapes_are_present() {
    let data = Data::new(200);
    let db = data.open();
    let rows = sr::view::tasks(&db, None).unwrap();
    let row = |id: i64| -> &TaskRow {
        let id = format!("T-{id}");
        rows.iter().find(|r| r.id == id).unwrap()
    };
    let t = |id: i64| Some(format!("T-{id}"));
    for s in &data.units {
        let fix = row(s.fix).stack.as_ref().expect("fix member");
        assert_eq!(fix.fixes, t(s.fixed), "fix chip");

        let replaced_twice = count(
            &db,
            &format!(
                "SELECT count(*) FROM task a JOIN task b ON b.revises_task_id = a.id
                 JOIN task c ON c.revises_task_id = b.id WHERE a.id = {}",
                s.design_root
            ),
        );
        assert_eq!(replaced_twice, 1);
        let old = row(s.on_old_design).design.as_ref().unwrap();
        assert!(old.outdated);
        assert_eq!(old.newer, t(s.design_head));
        assert!(!row(s.on_head_design).design.as_ref().unwrap().outdated);

        let amendments = |decision: &str| {
            count(
                &db,
                &format!(
                    "SELECT count(*) FROM plan p JOIN plan_decision d ON d.plan_id = p.id
                     WHERE p.task_id = {} AND p.amends IS NOT NULL AND d.decision = '{decision}'",
                    s.waived
                ),
            )
        };
        assert!(amendments("approved") >= 2);
        assert_eq!(amendments("changes_requested"), 1);
        assert_eq!(row(s.waived).waived_steps, [1]);

        for (member, status) in [
            (s.merged, Status::Done),
            (s.canceled, Status::Canceled),
            (s.closed, Status::Done),
        ] {
            assert_eq!(row(member).status, status, "T-{member}");
            assert!(row(member).stack.as_ref().unwrap().open);
        }
        let merged = format!(
            "SELECT count(*) FROM stack_merged WHERE task_id = {}",
            s.merged
        );
        assert_eq!(count(&db, &merged), 1);

        let by_hand = format!(
            "SELECT count(*) FROM task_event WHERE task_id = {} AND kind = 'stack_ready_by_hand'",
            s.flagged_stack
        );
        assert_eq!(count(&db, &by_hand), 1);
        assert_eq!(row(s.flagged_stack).status, Status::NeedsAttention);
        assert_eq!(row(s.pushed_stack).status, Status::NeedsAttention);

        let left = format!(
            "SELECT count(*) FROM task_event WHERE task_id = {} AND kind = 'stack_left_out'",
            s.left_out
        );
        assert_eq!(count(&db, &left), 1);
        // Without the event the new commit would make the stack ready to review.
        assert_eq!(row(s.left_out).status, Status::Ready);
        assert_eq!(row(s.left_out_stack).status, Status::Waiting);
    }
}

#[test]
fn a_page_runs_the_same_statements_however_many_tasks() {
    let small = Data::new(200);
    let large = Data::new(2000);
    for (data, tasks) in [(&small, 200), (&large, 2000)] {
        let db = data.open();
        assert_eq!(count(&db, "SELECT count(*) FROM task"), tasks);
        assert_eq!(
            count(&db, "SELECT count(*) FROM task_event"),
            tasks * EVENTS_PER_TASK as i64
        );
        assert_eq!(count(&db, "SELECT count(DISTINCT kind) FROM task"), 6);
        let open = count(
            &db,
            "SELECT count(*) FROM task t WHERE NOT EXISTS (SELECT 1 FROM task_event e
             WHERE e.task_id = t.id AND e.kind IN ('done', 'canceled'))",
        );
        let percent = open * 100 / tasks;
        assert!((10..=20).contains(&percent), "{percent}% open");
    }
    assert_eq!(statements(&small), statements(&large));
}

#[test]
fn every_count_grows_with_the_tasks() {
    let small = Data::new(200);
    let large = Data::new(2000);
    let (small, large) = (small.open(), large.open());
    for sql in [
        "SELECT count(*) FROM stack",
        "SELECT count(*) FROM adjudication",
        "SELECT count(*) FROM interrupt",
        "SELECT count(*) FROM design_link",
        "SELECT count(*) FROM task WHERE revises_task_id IS NOT NULL",
        "SELECT count(*) FROM watch",
        "SELECT count(*) FROM cleanup_hint",
    ] {
        let (a, b) = (count(&small, sql), count(&large, sql));
        assert!(a > 0 && b >= 10 * a, "{sql}: {a} then {b}");
    }
    // Longer design chains, and more amendments and reruns per task.
    for sql in [
        "WITH RECURSIVE chain(id, n) AS (
           SELECT id, 1 FROM task WHERE design_doc = 1 AND revises_task_id IS NULL
           UNION ALL SELECT t.id, n + 1 FROM task t JOIN chain ON t.revises_task_id = chain.id)
         SELECT max(n) FROM chain",
        "SELECT max(n) FROM (SELECT count(*) AS n FROM plan WHERE amends IS NOT NULL
                             GROUP BY task_id)",
        "SELECT max(n) FROM (SELECT count(*) AS n FROM adjudication GROUP BY task_id)",
        "SELECT max(n) FROM (SELECT count(*) AS n FROM check_rerun GROUP BY task_id)",
    ] {
        let (a, b) = (count(&small, sql), count(&large, sql));
        assert!(b > a, "{sql}: {a} then {b}");
    }
}

/// Every row of every table.
fn contents(db: &Connection) -> Vec<(String, Vec<String>)> {
    let tables: Vec<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    tables
        .into_iter()
        .map(|table| {
            let mut stmt = db.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
            let columns = stmt.column_count();
            let mut rows: Vec<String> = stmt
                .query_map([], |r| {
                    let row: rusqlite::Result<Vec<Value>> =
                        (0..columns).map(|i| r.get(i)).collect();
                    Ok(format!("{:?}", row?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            rows.sort_unstable();
            (table, rows)
        })
        .collect()
}

#[test]
fn a_page_load_changes_no_row() {
    let data = Data::new(200);
    let db = data.open();
    let before = contents(&db);
    let page_db = data.open();
    page_db.pragma_update(None, "query_only", "ON").unwrap();
    let page = load(&page_db);
    assert!(page.contains("T-200"), "{page}");
    assert_eq!(contents(&db), before);
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the built `sr ui` on the database at `db`, and returns how long each load took.
fn load_times(db: &Path, loads: usize) -> Vec<Duration> {
    let home = db.parent().unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_sr"))
            .current_dir(home)
            .args(["ui", "--port", "0"])
            .env("SR_DB", db)
            .env("SR_CONFIG", home.join("config.toml"))
            .env("SR_ORCA", "/usr/bin/false")
            .env("HOME", home)
            .env_remove("SR_TASK")
            .env_remove("SR_WORKSPACE")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut first = String::new();
    std::io::BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    let url = first.trim().strip_prefix("sr ui: http://");
    let (host, path) = url.and_then(|u| u.split_once('/')).expect(&first);
    (0..loads)
        .map(|_| {
            let asked = Instant::now();
            let mut s = std::net::TcpStream::connect(host).unwrap();
            write!(
                s,
                "GET /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            // Bytes: a chunk boundary can split a character.
            let mut response = Vec::new();
            s.read_to_end(&mut response).unwrap();
            let took = asked.elapsed();
            let response = String::from_utf8_lossy(&response);
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert!(response.contains("T-2000"), "the whole page");
            took
        })
        .collect()
}

#[test]
#[ignore = "a timing test: run it with --release"]
fn release_page_under_500_ms() {
    let data = Data::new(2000);
    let times = load_times(&data.dir.path().join("sr.db"), 5);
    // Captured, unlike `outln!`, so it cannot split the harness's result line.
    #[expect(clippy::disallowed_macros)]
    {
        println!("page loads: {times:?}");
    }
    let mut sorted = times.clone();
    sorted.sort_unstable();
    let limit = Duration::from_millis(500);
    assert!(times[0] < limit, "first load: {times:?}");
    assert!(sorted[2] < limit, "median: {times:?}");
}

/// Writes the 200-task database, as schema 39 had it, for `scripts/compare-task-list.sh`.
#[test]
#[ignore = "writes $SR_COMPARE_DB"]
fn write_comparison_db() {
    let Some(path) = std::env::var_os("SR_COMPARE_DB") else {
        return;
    };
    isolate();
    let path = Path::new(&path);
    generate(path, 200);
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "DROP TABLE task_link; DROP TABLE task_label; DROP TABLE work_map_log;
         DROP TABLE work_goal;
         DROP INDEX attempt_task; DROP INDEX task_event_attempt; PRAGMA user_version = 39;",
    )
    .unwrap();
}

/// The script copies a database whether or not a process holds it open, and writes nothing to it.
#[test]
fn the_comparison_copies_a_closed_or_held_database() {
    let data = Data::new(200);
    let dir = data.dir.path();
    let stubs = dir.join("stubs");
    std::fs::create_dir(&stubs).unwrap();
    // `git` and `cargo` stand in for the base build: both sides run this build's `sr`.
    for (name, body) in [
        ("git", r#"[ "$4" != add ] || mkdir -p "$7""#),
        (
            "cargo",
            r#"mkdir -p "$CARGO_TARGET_DIR/debug" && ln -sf "$STUBS/sr" "$CARGO_TARGET_DIR/debug/sr""#,
        ),
        (
            "sr",
            r#"if [ "$1" = task ]; then "$REAL_SR" "$@" | tee -a "$SEEN"; else exec "$REAL_SR" "$@"; fi"#,
        ),
    ] {
        let path = stubs.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Characters that mean something in a database URI.
    let home = dir.join("a ?#% b");
    std::fs::create_dir(&home).unwrap();
    let db = home.join("sr.db");
    std::fs::rename(dir.join("sr.db"), &db).unwrap();
    let (wal, shm) = (home.join("sr.db-wal"), home.join("sr.db-shm"));
    let seen = dir.join("seen");

    let compare = || {
        let _ = std::fs::remove_file(&seen);
        let before = (std::fs::read(&db).unwrap(), std::fs::read(&wal).ok());
        let path = std::env::var_os("PATH").unwrap();
        let path = std::env::join_paths(
            std::iter::once(stubs.clone()).chain(std::env::split_paths(&path)),
        );
        let out = Command::new("sh")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/scripts/compare-task-list.sh"
            ))
            .arg("base")
            .arg(&db)
            .env("PATH", path.unwrap())
            .env("HOME", dir)
            .env("CARGO_TARGET_DIR", dir.join("target"))
            .env("STUBS", &stubs)
            .env("REAL_SR", env!("CARGO_BIN_EXE_sr"))
            .env("SEEN", &seen)
            .env_remove("SR_TASK")
            .env_remove("SR_WORKSPACE")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let after = (std::fs::read(&db).unwrap(), std::fs::read(&wal).ok());
        assert!(before == after, "the script wrote to the database");
        std::fs::read_to_string(&seen).unwrap()
    };

    assert!(!wal.exists(), "nothing holds it open");
    assert!(compare().contains("T-200"));
    assert!(!wal.exists() && !shm.exists());

    let held = Connection::open(&db).unwrap();
    held.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    held.execute(
        "UPDATE task SET title = 'only in the wal' WHERE id = 200",
        [],
    )
    .unwrap();
    assert!(wal.exists());
    assert!(compare().contains("only in the wal"));
}
