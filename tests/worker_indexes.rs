//! The queries behind `sr task list` find a task's workers and a worker's events by index.

use std::sync::{Arc, Mutex};

use rusqlite::trace::{TraceEvent, TraceEventCodes};

#[test]
fn task_list_reads_workers_and_events_by_index() {
    let mut conn = sr::db::open_memory().unwrap();
    conn.execute_batch(
        "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
         INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
         INSERT INTO task(workspace_id, title, kind, legacy)
           VALUES (1, 'pipeline', 'build', 0), (1, 'plain', 'misc', 0);
         INSERT INTO attempt(task_id, orca_dispatch_id, role)
           VALUES (1, 'ctx_1', 'builder'), (2, 'ctx_2', NULL);
         INSERT INTO task_event(task_id, attempt_id, kind, actor)
           VALUES (1, 1, 'worker_done', 'test'), (2, 2, 'worker_done', 'test');",
    )
    .unwrap();

    let ran = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&ran);
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(move |e: TraceEvent<'_>| {
            if let TraceEvent::Stmt(s, _) = e {
                log.lock().unwrap().extend(s.expanded_sql());
            }
        }),
    )
    .unwrap();
    assert_eq!(sr::view::tasks(&conn, None).unwrap().len(), 2);
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        None::<fn(TraceEvent<'_>)>,
    )
    .unwrap();

    let mut used = [("attempt_task", 0), ("task_event_attempt", 0)];
    for sql in ran.lock().unwrap().iter() {
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map([], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for line in &plan {
            let scanned = line.strip_prefix("SCAN ").and_then(|l| l.split(' ').next());
            assert!(
                !matches!(scanned, Some("attempt" | "task_event" | "a" | "e")),
                "{sql}\n{plan:#?}"
            );
            for (index, n) in &mut used {
                *n += usize::from(line.contains(&format!("INDEX {index} ")));
            }
        }
    }
    assert!(used.iter().all(|(_, n)| *n > 0), "{used:?}");
}
