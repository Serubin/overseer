//! A generated database for the status page's speed tests.

use std::path::Path;

use rusqlite::{Connection, params};

/// Tasks in one unit; every count below grows with the number of units.
const UNIT: usize = 100;
/// Events per task, as in the live database.
pub const EVENTS_PER_TASK: usize = 60;

/// Filler event kinds, repeated in the live mix. None of them changes what a row shows.
const FILLER: [&str; 20] = [
    "worker_state",
    "worker_state",
    "worker_state",
    "worker_state",
    "worker_state",
    "worker_state",
    "worker_state",
    "worker_state",
    "worker_state",
    "worker_state",
    "worker_state",
    "worker_state",
    "note",
    "worker_released",
    "answered",
    "question",
    "wait_opened",
    "wait_closed",
    "cleanup_worktree",
    "cleanup_branch",
];

/// The tasks of one unit that tests look at.
#[derive(Debug, Clone, Copy, Default)]
pub struct Shapes {
    /// The first of a chain of design docs, each replaced by the next.
    pub design_root: i64,
    pub design_head: i64,
    /// Linked to the first design, and to the newest.
    pub on_old_design: i64,
    pub on_head_design: i64,
    /// A waiver of step 1 carried across two amendments, and a declined one after them.
    pub waived: i64,
    /// The hand-made stack's fix member, and the layer member it fixes.
    pub fix: i64,
    pub fixed: i64,
    /// A design stack marked ready by hand, with a merged, a canceled and a closed member.
    pub flagged_stack: i64,
    pub merged: i64,
    pub canceled: i64,
    pub closed: i64,
    /// A design stack whose PRs are ready, pushed again since.
    pub pushed_stack: i64,
    /// A design stack whose member passed at a commit the assembly left out.
    pub left_out_stack: i64,
    pub left_out: i64,
}

struct Gen<'a> {
    db: &'a Connection,
    ws: i64,
    /// Rows made so far that need a unique name.
    n: i64,
}

impl Gen<'_> {
    fn id(&self) -> i64 {
        self.db.last_insert_rowid()
    }

    fn run(&self, sql: &str, p: impl rusqlite::Params) -> i64 {
        self.db
            .execute(sql, p)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        self.id()
    }

    fn next(&mut self) -> i64 {
        self.n += 1;
        self.n
    }

    fn task(&mut self, kind: &str, title: &str) -> i64 {
        let n = self.next();
        self.run(
            "INSERT INTO task(workspace_id, title, kind, branch) VALUES (?1, ?2, ?3, ?4)",
            params![self.ws, format!("{title} {n}"), kind, format!("sr/gen-{n}")],
        )
    }

    fn event(&self, task: i64, attempt: Option<i64>, kind: &str, body: Option<&str>) -> i64 {
        self.run(
            "INSERT INTO task_event(task_id, attempt_id, kind, actor, body)
             VALUES (?1, ?2, ?3, 'gen', ?4)",
            params![task, attempt, kind, body],
        )
    }

    fn close(&self, task: i64, how: &str) {
        self.event(task, None, how, None);
    }

    /// A worker that is running, or one that reported success and exited.
    fn attempt(&mut self, task: i64, role: &str, running: bool) -> i64 {
        let n = self.next();
        let (outcome, state, liveness) = if running {
            (None, "ready", "live")
        } else {
            (Some("succeeded"), "succeeded", "exited")
        };
        let id = self.run(
            "INSERT INTO attempt(task_id, orca_dispatch_id, role, agent, model, outcome,
                                 orca_state, liveness)
             VALUES (?1, ?2, ?3, 'claude', 'sonnet', ?4, ?5, ?6)",
            params![task, format!("ctx_{n}"), role, outcome, state, liveness],
        );
        self.event(task, Some(id), "attempt_started", None);
        if !running {
            self.event(task, Some(id), "worker_done", None);
        }
        id
    }

    fn plan(&self, task: i64, revision: i64, amends: Option<i64>, approved: bool) -> i64 {
        let ev = self.event(task, None, "plan_submitted", None);
        let plan = self.run(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id, amends)
             VALUES (?1, ?2, 'plan', 'sha', '[\"one\",\"two\"]', ?3, ?4)",
            params![task, revision, ev, amends],
        );
        let ev = self.event(task, None, "plan_decided", None);
        let decision = if approved {
            "approved"
        } else {
            "changes_requested"
        };
        self.run(
            "INSERT INTO plan_decision(plan_id, decision, actor, event_id)
             VALUES (?1, ?2, 'user', ?3)",
            params![plan, decision, ev],
        );
        plan
    }

    fn verdict(&mut self, task: i64, plan: i64, role: &str, pass: bool, head: &str) -> i64 {
        let attempt = self.attempt(task, role, false);
        let ev = self.event(task, Some(attempt), "verdict", None);
        let result = if pass { "pass" } else { "fail" };
        self.run(
            "INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body,
                                 event_id, failed_steps)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}', ?7, ?8)",
            params![
                task,
                attempt,
                role,
                plan,
                result,
                head,
                ev,
                i64::from(!pass)
            ],
        )
    }

    /// A build task whose work passed review and validation at `head`.
    fn passed(&mut self, title: &str, head: &str) -> i64 {
        let task = self.task("build", title);
        let plan = self.plan(task, 1, None, true);
        self.attempt(task, "builder", false);
        self.verdict(task, plan, "reviewer", true, head);
        self.verdict(task, plan, "validator", true, head);
        task
    }

    /// A design doc, approved, closed; revising `revises`.
    fn design(&mut self, revises: Option<i64>) -> (i64, i64) {
        let n = self.next();
        let task = self.run(
            "INSERT INTO task(workspace_id, title, kind, design_doc, revises_task_id)
             VALUES (?1, ?2, 'doc', 1, ?3)",
            params![self.ws, format!("Design {n}"), revises],
        );
        let attempt = self.attempt(task, "builder", false);
        let ev = self.event(task, Some(attempt), "doc_submitted", None);
        let doc = self.run(
            "INSERT INTO doc(task_id, revision, body, sha256, attempt_id, event_id)
             VALUES (?1, 1, 'doc', ?2, ?3, ?4)",
            params![task, format!("doc{n}"), attempt, ev],
        );
        let ev = self.event(task, None, "doc_decided", None);
        self.run(
            "INSERT INTO doc_decision(doc_id, decision, actor, event_id)
             VALUES (?1, 'approved', 'user', ?2)",
            params![doc, ev],
        );
        let design = self.run(
            "INSERT INTO design(origin, task_id, doc_id, goal, sections, sha256)
             VALUES ('doc', ?1, ?2, 'goal', '[]', ?3)",
            params![task, doc, format!("design{n}")],
        );
        for item in 1..=3 {
            self.run(
                "INSERT INTO design_item(design_id, n, text) VALUES (?1, ?2, ?3)",
                params![design, item, format!("item {item}")],
            );
        }
        self.close(task, "done");
        (task, design)
    }

    fn link(&self, task: i64, design: i64, item: i64) {
        let ev = self.event(task, None, "design_linked", None);
        let link = self.run(
            "INSERT INTO design_link(task_id, design_id, event_id) VALUES (?1, ?2, ?3)",
            params![task, design, ev],
        );
        self.run(
            "INSERT INTO design_link_item(link_id, design_id, n) VALUES (?1, ?2, ?3)",
            params![link, design, item],
        );
    }

    /// An approved plan whose step 1 failed and was waived, then amendments: `approved` of them
    /// approved and one declined. `reruns` earlier gates were ruled on too.
    fn waived(&mut self, approved: i64, reruns: usize) -> i64 {
        let task = self.task("build", "Waived");
        let plan = self.plan(task, 1, None, true);
        self.attempt(task, "builder", false);
        for _ in 0..=reruns {
            let verdict = self.verdict(task, plan, "validator", false, "head");
            let ev = self.event(task, None, "adjudicated", None);
            let adj = self.run(
                "INSERT INTO adjudication(task_id, verdict_id, plan_id, head_sha,
                                          waived_count, signal_ok, event_id)
                 VALUES (?1, ?2, ?3, 'head', 1, 1, ?4)",
                params![task, verdict, plan, ev],
            );
            self.run(
                "INSERT INTO adjudication_ruling(adjudication_id, step, step_sha256, ruling,
                                                 reason, action)
                 VALUES (?1, 1, 'sha', 'not_real', 'step_wrong', 'waive')",
                params![adj],
            );
        }
        let mut last = plan;
        for n in 0..approved {
            last = self.plan(task, n + 2, Some(last), true);
        }
        self.plan(task, approved + 2, Some(last), false);
        task
    }

    fn stack(&mut self, kind: &str, design: Option<i64>) -> (i64, i64) {
        let carrier = self.task("stack", "Stack");
        let stack = self.run(
            "INSERT INTO stack(workspace_id, name, trunk, carrier_task_id, kind, design_task_id)
             VALUES (?1, ?2, 'main', ?3, ?4, ?5)",
            params![self.ws, format!("s{carrier}"), carrier, kind, design],
        );
        (stack, carrier)
    }

    fn member(&self, stack: i64, task: i64, position: i64) {
        self.run(
            "INSERT INTO stack_member(stack_id, task_id, position) VALUES (?1, ?2, ?3)",
            params![stack, task, position],
        );
    }

    fn fix(&self, stack: i64, task: i64, fixes: i64) {
        self.run(
            "INSERT INTO stack_member(stack_id, task_id, fixes_task_id, seq)
             VALUES (?1, ?2, ?3, 1)",
            params![stack, task, fixes],
        );
    }

    /// Assembly `n`, complete, with one layer per `(task, source tip)`.
    fn assembly(&self, stack: i64, n: i64, layers: &[(i64, &str)]) {
        self.run(
            "INSERT INTO stack_assembly(stack_id, n, state, trunk_sha)
             VALUES (?1, ?2, 'pending', 'trunk')",
            params![stack, n],
        );
        for (i, (task, tip)) in layers.iter().enumerate() {
            self.run(
                "INSERT INTO stack_layer(stack_id, assembly, position, task_id, branch, sha,
                                         tree, source_tip, merge_base)
                 VALUES (?1, ?2, ?3, ?4, 'layer', ?5, 'tree', ?6, 'base')",
                params![stack, n, i as i64 + 1, task, format!("layer{n}-{i}"), tip],
            );
        }
        self.run(
            "UPDATE stack_assembly SET state = 'complete' WHERE stack_id = ?1 AND n = ?2",
            params![stack, n],
        );
    }

    fn push(&self, stack: i64, assembly: i64, pr_mode: &str) {
        self.run(
            "INSERT INTO stack_push(stack_id, assembly, plan_sha256, approved_by,
                                    branches_pushed_at, completed_at, pr_mode)
             VALUES (?1, ?2, 'sha', 'user', 'now', 'now', ?3)",
            params![stack, assembly, pr_mode],
        );
    }

    fn watch(&mut self, source: i64, target: Option<i64>, fired: bool) {
        let action = if target.is_some() { "start" } else { "notify" };
        let state = if fired { "fired" } else { "pending" };
        let watch = self.run(
            "INSERT INTO watch(workspace_id, condition, source_task_id, action, target_task_id,
                               state)
             VALUES (?1, 'done', ?2, ?3, ?4, ?5)",
            params![self.ws, source, action, target, state],
        );
        if fired {
            self.run(
                "INSERT INTO watch_event(watch_id, kind, actor) VALUES (?1, 'fired', 'gen')",
                params![watch],
            );
        }
    }

    fn interrupt(&self, task: i64, answered: bool) {
        let ev = self.event(task, None, "interrupt_raised", None);
        let wait = self.run(
            "INSERT INTO wait(task_id, kind, reason, opened_event_id)
             VALUES (?1, 'user_input', 'interrupt', ?2)",
            params![task, ev],
        );
        let interrupt = self.run(
            "INSERT INTO interrupt(task_id, rule, why, raised_by, wait_id, event_id)
             VALUES (?1, 'design', 'why', 'gen', ?2, ?3)",
            params![task, wait, ev],
        );
        if answered {
            let ev = self.event(task, None, "interrupt_answered", None);
            self.run(
                "INSERT INTO interrupt_answer(interrupt_id, answer, actor, event_id)
                 VALUES (?1, 'yes', 'user', ?2)",
                params![interrupt, ev],
            );
            self.run(
                "UPDATE wait SET closed_event_id = ?2, closed_at = 'now' WHERE id = ?1",
                params![wait, ev],
            );
        }
    }

    /// One unit's shaped tasks. `large` lengthens the design chain and adds amendments and reruns.
    fn shapes(&mut self, large: bool) -> Shapes {
        let (depth, amendments, reruns) = if large { (5, 4, 3) } else { (3, 2, 1) };
        let mut s = Shapes::default();

        let (root, root_design) = self.design(None);
        let (mut head, mut head_design) = (root, root_design);
        for _ in 1..depth {
            (head, head_design) = self.design(Some(head));
        }
        (s.design_root, s.design_head) = (root, head);
        for i in 0..2 {
            let old = self.passed("On the old design", "h-old");
            self.link(old, root_design, 1 + i);
            self.close(old, "done");
            let new = self.task("build", "On the new design");
            self.link(new, head_design, 1 + i);
            (s.on_old_design, s.on_head_design) = (old, new);
        }

        s.waived = self.waived(amendments, reruns);

        // A hand-made stack: a layer, a canceled layer, a closed layer and a fix.
        let (stack, _) = self.stack("before", None);
        let first = self.passed("Layer", "h1");
        let dropped = self.passed("Dropped layer", "h2");
        let landed = self.passed("Landed layer", "h3");
        let fix = self.task("build", "Fix");
        for (i, task) in [first, dropped, landed].into_iter().enumerate() {
            self.member(stack, task, i as i64 + 1);
        }
        self.fix(stack, fix, first);
        self.close(dropped, "canceled");
        self.close(landed, "done");
        self.assembly(stack, 1, &[(first, "h1"), (landed, "h3")]);
        (s.fix, s.fixed) = (fix, first);

        let (stack, carrier) = self.stack("design", Some(root));
        let merged = self.passed("Merged member", "m1");
        let ready = self.passed("Passed member", "m2");
        let canceled = self.passed("Canceled member", "m3");
        let closed = self.passed("Closed member", "m4");
        let running = self.task("build", "Running member");
        self.attempt(running, "builder", true);
        let fixer = self.task("build", "Fixing member");
        for (i, task) in [merged, ready, canceled, closed, running]
            .into_iter()
            .enumerate()
        {
            self.member(stack, task, i as i64 + 1);
        }
        self.fix(stack, fixer, ready);
        self.close(merged, "done");
        self.close(canceled, "canceled");
        self.close(closed, "done");
        self.assembly(stack, 1, &[(merged, "m1"), (ready, "m2")]);
        self.push(stack, 1, "draft");
        self.run(
            "INSERT INTO stack_merged(stack_id, task_id, pr_number, head_sha)
             VALUES (?1, ?2, 1, 'mergedsha')",
            params![stack, merged],
        );
        self.event(
            carrier,
            None,
            "stack_ready_by_hand",
            Some("#1 on assembly 1, check met"),
        );
        (s.flagged_stack, s.merged, s.canceled, s.closed) = (carrier, merged, canceled, closed);

        let (stack, carrier) = self.stack("design", Some(root));
        let one = self.passed("Ready PR", "p1");
        let two = self.passed("Ready PR", "p2");
        self.member(stack, one, 1);
        self.member(stack, two, 2);
        self.assembly(stack, 1, &[(one, "p1"), (two, "p2")]);
        self.push(stack, 1, "none");
        let row = self.run(
            "INSERT INTO stack_ready(stack_id, assembly, kind, plan_sha256, by, design_id, tasks)
             VALUES (?1, 1, 'ready', 'sha', 'coordinator', ?2, '[]')",
            params![stack, head_design],
        );
        self.run(
            "UPDATE stack_ready SET done_at = 'now' WHERE id = ?1",
            params![row],
        );
        self.assembly(stack, 2, &[(one, "p1"), (two, "p2")]);
        self.push(stack, 2, "ready");
        self.close(one, "done");
        self.close(two, "done");
        s.pushed_stack = carrier;

        let (stack, carrier) = self.stack("design", Some(root));
        let kept = self.passed("Joined member", "k1");
        let left = self.passed("Left out member", "new-head");
        self.member(stack, kept, 1);
        self.member(stack, left, 2);
        self.assembly(stack, 1, &[(kept, "k1"), (left, "old-head")]);
        self.event(
            left,
            None,
            "stack_left_out",
            Some("new-head does not build with the layers below"),
        );
        (s.left_out_stack, s.left_out) = (carrier, left);

        let asking = self.task("build", "Interrupted");
        self.attempt(asking, "builder", false);
        self.interrupt(asking, false);
        let answered = self.task("debug", "Answered");
        self.interrupt(answered, true);
        self.close(answered, "done");

        let escalated = self.task("misc", "Escalated");
        let attempt = self.attempt(escalated, "builder", true);
        self.run(
            "INSERT INTO question(task_id, attempt_id, kind, text)
             VALUES (?1, ?2, 'escalation', 'stuck')",
            params![escalated, attempt],
        );
        self.watch(escalated, None, false);
        self.watch(answered, Some(asking), true);

        // A check task with reruns of its commands.
        let check = self.task("check", "Check");
        let attempt = self.attempt(check, "design_checker", false);
        let ev = self.event(check, Some(attempt), "design_checked", None);
        self.run(
            "INSERT INTO design_check(task_id, scope, design_id, attempt_id, result, head_sha,
                                      body, event_id)
             VALUES (?1, 'design', ?2, ?3, 'met', 'head', '{}', ?4)",
            params![check, head_design, attempt, ev],
        );
        for n in 1..=reruns as i64 {
            self.run(
                "INSERT INTO check_rerun(task_id, attempt_id, n, sha, command, exit_status,
                                         timed_out, duration_ms, excerpt, output_sha256)
                 VALUES (?1, ?2, ?3, 'head', 'true', 0, 0, 1, '', 'sha')",
                params![check, attempt, n],
            );
        }
        self.close(check, "done");
        self.task("check", "Waiting check");
        for kind in ["doc", "debug"] {
            let open = self.task(kind, "Running");
            self.attempt(open, "builder", true);
        }
        s
    }

    /// A closed task with nothing special about it. Every open task is a shape, so each
    /// database has the same sorts open.
    fn filler(&mut self, i: usize, hinted: bool) {
        let kind = ["build", "build", "build", "debug", "misc", "misc", "doc"][i % 7];
        let task = self.task(kind, "Work");
        if matches!(kind, "build" | "debug") {
            let plan = self.plan(task, 1, None, true);
            self.attempt(task, "builder", false);
            self.verdict(task, plan, "validator", true, "head");
        } else {
            self.attempt(task, "builder", false);
        }
        if hinted {
            self.run(
                "UPDATE task SET worktree = ?2 WHERE id = ?1",
                params![task, format!("/gen/worktree/{task}")],
            );
            self.run(
                "INSERT INTO cleanup_hint(task_id, checked_at, eligible, why)
                 VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 1, 'merged')",
                params![task],
            );
        }
        self.close(task, if i % 11 == 0 { "canceled" } else { "done" });
    }
}

/// Fills a new database at `path` with `tasks` tasks, and returns each unit's shaped tasks.
pub fn generate(path: &Path, tasks: usize) -> Vec<Shapes> {
    assert_eq!(tasks % UNIT, 0, "tasks come in units of {UNIT}");
    let mut db = sr::db::open(path).unwrap();
    let tx = db.transaction().unwrap();
    for i in 1..=3 {
        tx.execute(
            "INSERT INTO repo(path, default_base) VALUES (?1, 'main')",
            params![format!("/gen/repo{i}")],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO workspace(orca_id, repo_id, path, orca_run_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                format!("repo{i}::/gen/repo{i}"),
                i,
                format!("/gen/repo{i}"),
                format!("run_{i}")
            ],
        )
        .unwrap();
    }
    let mut g = Gen {
        db: &tx,
        ws: 1,
        n: 0,
    };
    let mut units = Vec::new();
    for unit in 0..tasks / UNIT {
        g.ws = unit as i64 % 3 + 1;
        units.push(g.shapes(tasks >= 2000));
        let made: i64 = tx
            .query_row("SELECT count(*) FROM task", [], |r| r.get(0))
            .unwrap();
        for (k, i) in (made as usize..(unit + 1) * UNIT).enumerate() {
            g.filler(i, k < 12);
        }
    }
    pad_events(&tx, &g);
    tx.commit().unwrap();
    units
}

/// Brings every task to [`EVENTS_PER_TASK`] events, one per task in turn, as they interleave
/// in real use.
fn pad_events(db: &Connection, g: &Gen<'_>) {
    let mut short: Vec<(i64, Option<i64>, usize)> = db
        .prepare(
            "SELECT t.id, (SELECT min(a.id) FROM attempt a WHERE a.task_id = t.id),
                    (SELECT count(*) FROM task_event e WHERE e.task_id = t.id)
             FROM task t ORDER BY t.id",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as usize))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for round in 0..EVENTS_PER_TASK {
        for (task, attempt, events) in &mut short {
            assert!(*events <= EVENTS_PER_TASK, "T-{task} has {events} events");
            if *events < EVENTS_PER_TASK {
                g.event(
                    *task,
                    *attempt,
                    FILLER[round % FILLER.len()],
                    Some("filler"),
                );
                *events += 1;
            }
        }
    }
}
