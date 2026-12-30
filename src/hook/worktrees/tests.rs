use std::cell::Cell;
use std::process::Command;

use super::*;
use crate::extras;

const HANDLE: &str = "term_w";

fn adds(cmd: &str) -> Vec<Option<String>> {
    counted_adds(cmd, Some(Path::new("/w")), Some(Path::new("/home/u")))
        .into_iter()
        .map(|a| a.literal.map(|p| p.display().to_string()))
        .collect()
}

#[test]
fn extra_worktree_counts_only_a_command_that_runs_git_worktree_add() {
    for none in [
        "grep -rn 'git worktree add' src",
        "echo git worktree add x",
        "echo \"git worktree add x\"",
        "git commit -m \"git worktree add y\"",
        "git commit -m 'git worktree add y' && ls",
        "cat <<'EOF'\ngit worktree add x\nEOF\n",
        "cat <<-EOF\n\tgit worktree add x\n\tEOF\nls",
        "# git worktree add x\nls",
        "echo $(git worktree add x)",
        "echo `git worktree add x`",
        "bash -c 'git worktree add x'",
        "eval 'git worktree add x'",
        "git worktree list",
        "git worktree remove x",
        "git add worktree",
        "xargs git worktree add",
        "git --git-dir x worktree add y",
        "git worktree add",
        "git worktree add -b",
        "echo 'unterminated git worktree add x",
    ] {
        assert!(adds(none).is_empty(), "{none:?} counted");
    }
}

#[test]
fn extra_worktree_reads_the_path_of_each_counted_command() {
    let one = |c: &str| {
        let v = adds(c);
        assert_eq!(v.len(), 1, "{c:?}: {v:?}");
        v.into_iter().next().unwrap()
    };
    let abs = Some("/tmp/x".to_owned());
    assert_eq!(one("git worktree add /tmp/x"), abs);
    assert_eq!(one("git worktree add --detach /tmp/x HEAD"), abs);
    assert_eq!(one("git worktree add -b feat /tmp/x main"), abs);
    assert_eq!(one("git worktree add -B feat /tmp/x"), abs);
    assert_eq!(one("git worktree add --reason why --lock /tmp/x"), abs);
    assert_eq!(one("git worktree add -- /tmp/x"), abs);
    assert_eq!(one("git worktree add '/tmp/x'"), abs);
    assert_eq!(one("FOO=1 git worktree add /tmp/x"), abs);
    assert_eq!(one("git -c core.x=1 --no-pager worktree add /tmp/x"), abs);
    assert_eq!(one("git worktree add ../base"), Some("/base".to_owned()));
    assert_eq!(one("git worktree add base"), Some("/w/base".to_owned()));
    assert_eq!(
        one("git -C /r worktree add base"),
        Some("/r/base".to_owned())
    );
    assert_eq!(
        one("git -C /r -C sub worktree add b"),
        Some("/r/sub/b".to_owned())
    );
    assert_eq!(one("cd /r && git worktree add b"), Some("/r/b".to_owned()));
    assert_eq!(one("cd /r; git worktree add b"), Some("/r/b".to_owned()));
    assert_eq!(
        one("(cd /r && git worktree add b)"),
        Some("/r/b".to_owned())
    );
    assert_eq!(
        one("(cd /r); git worktree add b"),
        Some("/w/b".to_owned()),
        "a subshell's cd does not leak"
    );
    assert_eq!(one("git worktree add ~/x"), Some("/home/u/x".to_owned()));
    assert_eq!(one("if true; then git worktree add /tmp/x; fi"), abs);
    assert_eq!(one("git worktree add /tmp/x 2>&1 | tail -1"), abs);
    assert_eq!(one("git worktree add /tmp/x &>/dev/null"), abs);
    assert_eq!(one("git worktree add >/dev/null /tmp/x"), abs);
    assert_eq!(one("git worktree add 2> /dev/null /tmp/x"), abs);
    assert_eq!(one("git worktree add 2>&1 /tmp/x"), abs);
    assert_eq!(one("ls\\\n && git worktree add /tmp/x"), abs);
    for dynamic in [
        "git worktree add \"$S/base\"",
        "git worktree add $S/base",
        "git worktree add `pwd`/base",
        "git worktree add \"$(pwd)/base\"",
        "git worktree add /tmp/*",
        "git worktree add /tmp/{a,b}",
        "git worktree add ~other/x",
        "git worktree add /tmp/x?",
        "cd \"$S\" && git worktree add base",
        "cd /r || cd /s; git worktree add b",
        "cd /r & git worktree add b",
        "echo x | cd /r; git worktree add b",
        "cd -; git worktree add b",
        "pushd /r; git worktree add b",
        "git -C \"$S\" worktree add b",
    ] {
        assert_eq!(one(dynamic), None, "{dynamic}");
    }
    assert_eq!(
        one("git worktree add \\$S/base"),
        Some("/w/$S/base".to_owned())
    );
    assert_eq!(
        one("git worktree add '$S/base'"),
        Some("/w/$S/base".to_owned())
    );
    assert_eq!(adds("git worktree add /a; git worktree add /b").len(), 2);
    assert_eq!(
        adds("git worktree add /a && git worktree add \"$X\"").len(),
        2
    );
}

// ---- the hooks against a throwaway repo ----------------------------------------------------

struct Fx {
    dir: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    wt: PathBuf,
    db: PathBuf,
    orca: std::cell::RefCell<OrcaPaths>,
    clock: Cell<i64>,
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

impl Fx {
    fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let wt = repo.join(".claude/worktrees/t-1");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "sr/t-1",
                wt.to_str().unwrap(),
            ],
        );
        let db = root.join("sr.db");
        let conn = db::open(&db).unwrap();
        conn.execute(
            "INSERT INTO repo(path, default_base) VALUES (?1, 'main')",
            params![repo.to_str().unwrap()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::r', 1, ?1)",
            params![repo.to_str().unwrap()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind, worktree) VALUES (1, 't', 'build', ?1)",
            params![wt.to_str().unwrap()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, orca_task_id, role, config_role, terminal)
             VALUES (1, 'ctx_b', 'task_a', NULL, 'builder', ?1)",
            params![HANDLE],
        )
        .unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        Fx {
            dir,
            root,
            repo,
            wt,
            db,
            orca: std::cell::RefCell::new(Ok(Vec::new())),
            clock: Cell::new(0),
        }
    }

    fn conn(&self) -> Connection {
        db::open(&self.db).unwrap()
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn input(&self, event: &str, tool: &str, id: &str, cmd: &str) -> Vec<u8> {
        json!({
            "hook_event_name": event, "tool_name": tool, "tool_use_id": id,
            "cwd": self.wt, "tool_input": {"command": cmd},
        })
        .to_string()
        .into_bytes()
    }

    fn deps_run<T>(&self, f: impl FnOnce(&ToolDeps<'_>) -> T) -> T {
        let top = self.wt.to_str().unwrap().to_owned();
        let base = Deps {
            hooks_enabled: &|| Ok(true),
            open: &|| Ok(Some(db::open(&self.db)?)),
            refresh: &|_| Ok(()),
            toplevel: &|_| Some(top.clone()),
        };
        let orca = || self.orca.borrow().clone();
        let skew = self.clock.get();
        f(&ToolDeps {
            base: &base,
            orca: &orca,
            home: Some(self.home()),
            now: &move || unix_now() + skew,
        })
    }

    fn env(&self) -> Env {
        Env {
            handle: Some(HANDLE.to_owned()),
            worktree_id: None,
        }
    }

    fn pre(&self, id: &str, cmd: &str) -> Option<String> {
        let raw = self.input("PreToolUse", "Bash", id, cmd);
        self.deps_run(|d| pre_with(&raw, &self.env(), d)).unwrap()
    }

    fn post(&self, id: &str, cmd: &str) {
        let raw = self.input("PostToolUse", "Bash", id, cmd);
        self.deps_run(|d| post_with(&raw, &self.env(), d)).unwrap();
    }

    /// Runs `cmd` between its pre and post events, in the task worktree, as the shell would.
    fn call(&self, id: &str, cmd: &str) {
        self.pre(id, cmd);
        self.sh(cmd);
        self.post(id, cmd);
    }

    fn sh(&self, cmd: &str) {
        let _ = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(&self.wt)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("S", &self.root)
            .output()
            .unwrap();
    }

    fn rows(&self) -> Vec<extras::Row> {
        extras::rows(&self.conn(), 1).unwrap()
    }

    fn events(&self, kind: &str) -> Vec<String> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT body FROM task_event WHERE kind = ?1 ORDER BY id")
            .unwrap();
        stmt.query_map(params![kind], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn probes(&self) -> i64 {
        self.conn()
            .query_row("SELECT COUNT(*) FROM worktree_probe", [], |r| r.get(0))
            .unwrap()
    }
}

#[test]
fn extra_worktree_records_a_detached_and_a_branch_checkout() {
    let fx = Fx::new();
    let abs = fx.root.join("scratch-base");
    fx.call(
        "a",
        &format!("git worktree add --detach {} HEAD", abs.display()),
    );
    fx.call("b", "git worktree add -b feat ../../../../sibling HEAD");
    fx.call("c", "git worktree add \"$S/viavar\" HEAD");
    let rows = fx.rows();
    assert_eq!(rows.len(), 3, "{rows:?}");
    let by = |leaf: &str| rows.iter().find(|r| r.path.ends_with(leaf)).unwrap();
    let detached = by("scratch-base");
    assert_eq!(
        (
            detached.state.as_str(),
            detached.branch.as_deref(),
            detached.branch_state.as_str()
        ),
        ("recorded", None, "none")
    );
    let branch = by("sibling");
    assert_eq!(branch.branch.as_deref(), Some("refs/heads/feat"));
    assert!(branch.branch_created);
    assert_eq!(branch.branch_state, "pending");
    assert_eq!(branch.path, fx.root.join("sibling").display().to_string());
    assert!(
        by("viavar").stamp.starts_with(&"0".repeat(40)),
        "the stamp is the creation entry of the reflog"
    );
    assert_eq!(fx.probes(), 0, "each probe is deleted by its result event");
    assert_eq!(fx.events("extra_worktree_recorded").len(), 3);
}

#[test]
fn extra_worktree_sibling_relative_path_is_recorded_outside_claude_worktrees() {
    let fx = Fx::new();
    // From the task worktree, `../../../x` leaves `<repo>/.claude/worktrees` for the repo's dir.
    fx.call("a", "git worktree add ../../../../out/rel HEAD");
    let rows = fx.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].path, fx.root.join("out/rel").display().to_string());
}

#[test]
fn extra_worktree_a_failing_command_is_still_recorded() {
    let fx = Fx::new();
    let cmd = format!(
        "git worktree add {} HEAD && false",
        fx.root.join("base").display()
    );
    let raw = fx.input("PostToolUseFailure", "Bash", "a", &cmd);
    fx.pre("a", &cmd);
    fx.sh(&cmd);
    fx.deps_run(|d| post_with(&raw, &fx.env(), d)).unwrap();
    assert_eq!(fx.rows().len(), 1);
}

#[test]
fn extra_worktree_words_inside_other_commands_take_no_snapshot_and_record_nothing() {
    let fx = Fx::new();
    for (i, cmd) in [
        "grep -rn 'git worktree add' src",
        "echo git worktree add x",
        "git commit -q --allow-empty -m \"git worktree add\"",
        "cat <<'EOF'\ngit worktree add x\nEOF\n",
    ]
    .iter()
    .enumerate()
    {
        let id = format!("n{i}");
        fx.pre(&id, cmd);
        assert_eq!(fx.probes(), 0, "{cmd:?} took a snapshot");
        // Another actor makes a worktree in the same window.
        git_in(
            &fx.repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                fx.root.join(format!("foreign{i}")).to_str().unwrap(),
            ],
        );
        fx.post(&id, cmd);
    }
    assert!(fx.rows().is_empty());
}

#[test]
fn extra_worktree_a_foreign_worktree_beside_a_failed_literal_add_is_not_recorded() {
    let fx = Fx::new();
    let cmd = "git worktree add /nonexistent/x ; sleep 0";
    fx.pre("a", cmd);
    fx.sh(cmd);
    git_in(
        &fx.repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            fx.root.join("foreign").to_str().unwrap(),
        ],
    );
    fx.post("a", cmd);
    assert!(fx.rows().is_empty());
    let said = fx.events("extra_worktree_unattributed");
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("foreign"), "{said:?}");
}

#[test]
fn extra_worktree_two_new_registrations_for_one_command_record_none() {
    let fx = Fx::new();
    let cmd = "git worktree add \"$S/mine\" HEAD";
    fx.pre("a", cmd);
    fx.sh(cmd);
    git_in(
        &fx.repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            fx.root.join("foreign").to_str().unwrap(),
        ],
    );
    fx.post("a", cmd);
    assert!(fx.rows().is_empty());
    let said = fx.events("extra_worktree_unattributed");
    assert_eq!(said.len(), 1);
    assert!(
        said[0].contains("mine") && said[0].contains("foreign"),
        "{said:?}"
    );
}

#[test]
fn extra_worktree_a_registration_older_than_the_window_is_not_recorded() {
    let fx = Fx::new();
    let cmd = "git worktree add \"$S/mine\" HEAD";
    fx.pre("a", cmd);
    fx.sh(cmd);
    // The window opens an hour after git wrote the creation entry.
    fx.conn()
        .execute("UPDATE worktree_probe SET taken_at = taken_at + 3600", [])
        .unwrap();
    fx.post("a", cmd);
    assert!(fx.rows().is_empty());
}

#[test]
fn extra_worktree_an_unknown_result_event_or_session_records_nothing() {
    let fx = Fx::new();
    let cmd = "git worktree add \"$S/mine\" HEAD";
    fx.pre("a", cmd);
    fx.sh(cmd);
    fx.post("other-id", cmd);
    assert!(fx.rows().is_empty());
    assert_eq!(fx.probes(), 1, "the real probe is untouched");
    let raw = fx.input("PostToolUse", "Bash", "a", cmd);
    let stranger = Env {
        handle: Some("term_other".to_owned()),
        worktree_id: None,
    };
    fx.deps_run(|d| post_with(&raw, &stranger, d)).unwrap();
    assert!(fx.rows().is_empty());
    let raw = fx.input("PreToolUse", "Bash", "b", cmd);
    fx.deps_run(|d| pre_with(&raw, &stranger, d)).unwrap();
    assert_eq!(fx.probes(), 1, "an unknown session takes no snapshot");
    fx.post("a", cmd);
    assert_eq!(fx.rows().len(), 1, "the owner's own event still records");
}

#[test]
fn extra_worktree_stale_probe_rows_are_dropped() {
    let fx = Fx::new();
    fx.pre("old", "git worktree add /tmp/never-made-by-the-test-x");
    fx.conn()
        .execute("UPDATE worktree_probe SET taken_at = taken_at - 90000", [])
        .unwrap();
    fx.pre("new", "git worktree add /tmp/never-made-by-the-test-y");
    let ids: Vec<String> = fx
        .conn()
        .prepare("SELECT tool_use_id FROM worktree_probe")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(ids, ["new"]);
}

#[test]
fn extra_worktree_nothing_is_recorded_for_somebody_elses_location() {
    let fx = Fx::new();
    let conn = fx.conn();
    let other_task = fx.root.join("elsewhere/task2");
    conn.execute(
        "INSERT INTO task(workspace_id, title, kind, worktree) VALUES (1, 'u', 'build', ?1)",
        params![other_task.to_str().unwrap()],
    )
    .unwrap();
    let feature = fx.repo.join("featwt");
    conn.execute(
        "INSERT INTO task(workspace_id, title, kind, design_doc) VALUES (1, 'd', 'doc', 1)",
        [],
    )
    .unwrap();
    let design = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO feature_chat(design_task_id, workspace_id, label, worktree, start_sha)
         VALUES (?2, 1, 'f', ?1, 'abc')",
        params![feature.to_str().unwrap(), design],
    )
    .unwrap();
    let orca_wt = fx.root.join("orca-knows");
    *fx.orca.borrow_mut() = Ok(vec![orca_wt.clone()]);
    for (i, target) in [
        other_task,
        feature,
        fx.repo.join(".claude/worktrees/chat-made"),
        orca_wt,
        fx.home().join("orca/workspaces/proj/wt"),
    ]
    .iter()
    .enumerate()
    {
        let cmd = format!("git worktree add \"$S/../{i}\" HEAD");
        let make = format!("git worktree add {} HEAD", target.display());
        let id = format!("x{i}");
        fx.pre(&id, &cmd);
        fx.sh(&make);
        fx.post(&id, &cmd);
    }
    assert!(fx.rows().is_empty(), "{:?}", fx.rows());
    // The same command in an ordinary place is recorded.
    fx.call("ok", "git worktree add \"$S/ordinary\" HEAD");
    assert_eq!(fx.rows().len(), 1);
}

#[test]
fn extra_worktree_an_unreadable_orca_list_still_records_and_the_removal_rechecks() {
    let fx = Fx::new();
    *fx.orca.borrow_mut() = Err("cannot read Orca's worktrees".to_owned());
    fx.call("a", "git worktree add \"$S/ordinary\" HEAD");
    assert_eq!(fx.rows().len(), 1);
}

#[test]
fn extra_worktree_agent_isolation_is_denied_and_plain_agents_run() {
    let fx = Fx::new();
    let call = |input: Value| {
        let raw = input.to_string().into_bytes();
        fx.deps_run(|d| pre_with(&raw, &fx.env(), d)).unwrap()
    };
    let denied = call(json!({
        "hook_event_name": "PreToolUse", "tool_name": "Agent", "tool_use_id": "g",
        "cwd": fx.wt, "tool_input": {"prompt": "p", "isolation": "worktree"},
    }))
    .expect("denied");
    let v: Value = serde_json::from_str(&denied).unwrap();
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(
        v["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains("git worktree add")
    );
    for input in [
        json!({"tool_name": "Agent", "tool_input": {"prompt": "p"}}),
        json!({"tool_name": "Agent", "tool_input": {"prompt": "p", "isolation": "none"}}),
        json!({"tool_name": "Read", "tool_input": {"isolation": "worktree"}}),
    ] {
        assert_eq!(call(input), None);
    }
}

#[test]
fn extra_worktree_the_new_hooks_register_in_the_settings() {
    let v = crate::hook::settings("'/opt/sr'");
    let cmd = |p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_owned);
    assert_eq!(
        cmd("/PreToolUse/0/hooks/0/command").as_deref(),
        Some("'/opt/sr' worker-hook pre-tool || true")
    );
    assert_eq!(v["PreToolUse"][0]["matcher"], "Bash");
    assert!(
        v["PreToolUse"][1]["matcher"]
            .as_str()
            .unwrap()
            .contains("Agent")
    );
    for event in ["PostToolUse", "PostToolUseFailure"] {
        assert_eq!(v[event][0]["matcher"], "Bash");
        assert_eq!(
            v[event][0]["hooks"][0]["command"],
            "'/opt/sr' worker-hook post-tool || true"
        );
    }
    let _ = &Fx::new().dir;
}

#[test]
fn jj_forbidden_commands_are_read_lexically() {
    for cmd in [
        "jj op revert abc",
        "jj op restore abc",
        "jj op abandon ..abc",
        "jj operation revert abc",
        "jj workspace add ../x",
        "jj workspace remove t-2",
        "jj workspace forget t-2",
        "jj workspace rename t-9",
        "jj git push",
        "jj undo --allow-cross-workspace",
        "jj -R /r op revert abc",
        "jj --repository /r workspace forget t-2",
        "jj --at-op @- --color never git push",
        "jj --config x=y workspace add ../x",
        "jj op --color=never revert abc",
        "jj workspace --repository /r forget t-2",
        "jj op -R /r restore abc",
        "/usr/local/bin/jj op revert abc",
        "$JJ op revert abc",
        "FOO=1 jj workspace add ../x",
        "cd /r && jj git push",
        "ls; jj op abandon x",
        "echo hi | jj workspace forget t-2",
        "if true; then jj git push; fi",
        "jj git push 2>&1",
        "jj 2>&1 workspace add ../x",
    ] {
        assert!(forbidden_jj(cmd).is_some(), "{cmd:?} was allowed");
    }
    for cmd in [
        "jj undo",
        "jj op log",
        "jj operation log",
        "jj commit -m x",
        "jj git fetch",
        "jj workspace list",
        "jj workspace update-stale",
        "jj describe -m 'workspace add'",
        "echo jj op revert",
        "git push",
        "grep -rn 'jj git push' docs",
        "cargo test jj_workspace_add",
        "ls jj",
        "jj log -r 'x'",
        "jj",
        "# jj git push\nls",
        "echo 'unterminated jj git push",
    ] {
        assert!(forbidden_jj(cmd).is_none(), "{cmd:?} was denied");
    }
}

fn set_jj(fx: &Fx, mode: &str) {
    fx.conn()
        .execute("UPDATE repo SET jj = ?1", params![mode])
        .unwrap();
}

const JJ_DENIED: [&str; 5] = [
    "jj op revert abc",
    "cd /r && jj workspace forget t-2",
    "jj git push",
    "jj undo --allow-cross-workspace",
    "$JJ workspace rename t-9",
];

#[test]
fn jj_hook_denies_forbidden_commands_in_workers_mode() {
    let fx = Fx::new();
    set_jj(&fx, "workers");
    for (n, cmd) in JJ_DENIED.iter().enumerate() {
        let out = fx.pre(&format!("d{n}"), cmd).unwrap_or_default();
        assert!(out.contains("\"deny\""), "{cmd:?}: {out}");
        assert!(out.contains("forbids this command"), "{cmd:?}: {out}");
    }
    for cmd in [
        "jj undo",
        "jj op log",
        "jj commit -m x",
        "jj workspace list",
    ] {
        assert!(fx.pre("ok", cmd).is_none(), "{cmd:?} was denied");
    }
    let hooks_off = {
        let raw = fx.input("PreToolUse", "Bash", "x", "jj git push");
        fx.deps_run(|d| {
            let base = Deps {
                hooks_enabled: &|| Ok(false),
                open: d.base.open,
                refresh: d.base.refresh,
                toplevel: d.base.toplevel,
            };
            let off = ToolDeps {
                base: &base,
                orca: d.orca,
                home: d.home.clone(),
                now: d.now,
            };
            pre_with(&raw, &fx.env(), &off).unwrap()
        })
    };
    assert!(hooks_off.is_none(), "denied with hooks off");
    // A session that is not a task's worktree session is not held back.
    let raw = fx.input("PreToolUse", "Bash", "y", "jj git push");
    let other = Env {
        handle: Some("term_other".to_owned()),
        worktree_id: None,
    };
    assert!(
        fx.deps_run(|d| pre_with(&raw, &other, d))
            .unwrap()
            .is_none(),
        "denied for an unknown terminal"
    );
}

#[test]
fn jj_hook_allows_jj_commands_outside_workers_mode() {
    let fx = Fx::new();
    for mode in ["off", "checkout"] {
        set_jj(&fx, mode);
        for (n, cmd) in JJ_DENIED.iter().enumerate() {
            assert!(
                fx.pre(&format!("{mode}{n}"), cmd).is_none(),
                "{mode}: {cmd:?}"
            );
        }
    }
}
