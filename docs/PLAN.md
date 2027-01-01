# Overseer plan

Overseer coordinates Claude workers on top of Orca. One coordinator runs per Orca workspace and
manages many tasks: it surfaces questions, deconflicts work, and keeps worktrees current with
`main`. A deterministic Rust CLI, `sr`, owns the state in SQLite; the coordinator LLM only
drives `sr`. A small local web UI shows swimlanes, who is on what, and who needs the user,
grouped by repo or workspace.

Decisions behind this plan are in [decisions.md](decisions.md).

## Topology

```
Repo
└─ Coordinator workspace          the coordinator is the only chat here
   ├─ T-1  .claude/worktrees/t-1   child of the coordinator workspace in Orca
   │   ├─ worker: build
   │   └─ worker: debug
   └─ T-2  .claude/worktrees/t-2
       └─ worker: misc
```

- `sr task start` runs `git worktree add` from `origin/<base>`, marks the path trusted in each
  per-account Claude config, attaches it with `orca worktree set --parent-worktree
  <coordinator> --display-name <title>`, then `orca orchestration worker-start --worktree
  path:<worktree> --run <run> --spec-file <spec>`.
- A task keeps its worktree for life; several workers can run in it, one after another or at
  once.

## Source of truth

- **Orca:** worker lifecycle and messages (`ask`, `reply`, `send`, `worker_done`, escalations,
  retries).
- **`sr`:** tasks, kinds, dependencies, waits, plans, decisions, notes.
- Every `sr` command first ingests `orca orchestration inbox --json` and `worker-list --json`,
  idempotently, keyed by Orca message and dispatch ids. `sr` never calls `check`. Run as
  the coordinator, a command then closes `review` tasks that meet the repo's `done_when`
  rule and cleans them up (D-13).
- Workers follow CLAUDE.md unchanged and write only notes and decisions through `sr`. They
  find their task from `SR_TASK=T-n` in the spec.

## Data model

SQLite, WAL, `busy_timeout`, global at `~/.local/share/overseer/sr.db`.

| Table | Contents |
|---|---|
| `repo` | id, path, remote, default base, `done_when` (D-13), `gate` (the stack gate's commands, one per line; null when unset), `plan_approval` (`auto` or `user`, default `auto`; copied onto build and debug tasks when they are added, D-34) |
| `workspace` | Orca id (`<repo-id>::<path>`), repo, path, branch, Orca run id |
| `task` | `T-n`, workspace, `parent_id` (cross-repo, unused), title, kind (`build`, `debug`, `misc`, `doc`, `stack`, `check`), brief, worktree, branch, `start_sha`, PR url, `plan_approval` (`auto` or `user`; `user` for every task from before D-34), `design_doc` and `revises_task_id` (a design doc and the design it replaces; fixed at creation) |
| `done_probe` | latest automatic done check per task; a throttle cache (D-13) |
| `attempt` | task, Orca dispatch id, Orca task id, `retry_of`, outcome |
| `task_event` | append-only lifecycle log with actor |
| `wait` | opened/closed by events; kind `dependency`, `user_input`, `external` |
| `question` | structured: stake, options with consequences, recommendation, cost of waiting, technical |
| `decision` | phase 3, not built; a per-task design-decision tree, append-only, supersedes rather than edits. Not the user-decision log of D-24 below |
| `edge` | phase 2; task blocks task |
| `plan` | build/debug plan revisions: text, sha256, VALIDATION steps (D-14) |
| `plan_decision` | the user's approve / changes-requested per revision |
| `verdict` | reviewer findings or validator step results, with the commit judged |
| `stack` | id, workspace, name (unique per workspace, `[a-z0-9][a-z0-9-]{0,39}`), trunk, `carrier_task_id` (the kind-`stack` task), created; never updated or deleted |
| `stack_member` | stack, task (in at most one stack), `position` (1..n, no gaps) for a layer member, or `fixes_task_id` and `seq` for a fix of a layer; rows change as members are added, moved and removed, each change also a `stack_*` event |
| `stack_assembly`, `stack_layer`, `stack_push` | assembly attempts (`pending`, `complete`, `abandoned`), the layer branches an assembly wrote, and approved push plans with their write-once results. `sr stack assemble` writes `stack_assembly` (an intent row `pending`, then `complete`, or `abandoned`) and one `stack_layer` row per layer (branch, sha, tree, the member tip it came from, the merge base it applied from); `sr stack push` inserts a `stack_push` row (the plan's sha256 and `approved_by`) before anything is pushed, then fills `branches_pushed_at` and `pushed_shas` (JSON `{branch: sha}`) after the atomic branch push, and `pr_numbers` (JSON list, bottom to top) and `gh_stack_number` once the PRs are linked and checked; each result column is written once |
| `design`, `design_item`, `design_link`, `design_link_item` | what a build or debug task is judged against (D-34): one `design` row per submitted design-doc revision or per user request (origin, goal, sections, sha256, the user's own words for a request), its numbered "done" items, and the link that pins a task to one design row and the items it covers; append-only, and a trigger refuses a link to a doc revision the user has not approved |
| `design_check`, `design_check_item`, `check_rerun`, `task_landing` | what a design checker reported per item with its evidence, the commands it reran, and the first time a task's work was seen on the trunk (D-37); append-only. `task.result_check` says whether a task is checked |
| `round_decision` | one answer to one failed round at a limit: retry, replan or ask the user, by an agent or the user, with the reason (D-36); append-only. `task.round_rules` says which flow a task runs under |
| `interrupt`, `interrupt_answer` | a rule that stopped a task for the user, who raised it, and the one answer (D-35); append-only |
| `stack_gate` | where each synthetic gate plan's commands came from: stack, the stack task's `plan` row (unique), `source` (`repo` or `file`) and the commands; append-only, and a trigger refuses a plan that is not the stack task's |
| `stack_send_back` | a coordinator's note (and optional gate or assembly report) that sent a stack member back to its builder, with the builder attempt it started; append-only |
| `task_chat`, `decision_mining`, `mined_decision`, `decision_edit`, `decision_snapshot` | the user's decisions mined from the coordinator chat for reviewers: chats seen per task, mining runs and their verified quotes, the user's drops and additions, and the log each review attempt was given (D-24) |

Event tables are append-only, enforced by triggers. Status is derived: `done`/`canceled` from
events; `needs_attention` on escalation or a tripped retry breaker; `failed` on a reported
failure; `waiting` while any wait is open; `in_progress` while a worker runs; `review` when
the latest attempt succeeded (D-9) or a build/debug task is in review or its validation gate;
`ready` when the gate passed (D-14); else `todo`.

## Security

- UI: 127.0.0.1 only, read-only, `Host` allowlist (DNS rebinding), per-launch token, strict
  CSP, no CORS, askama auto-escaping.
- Automatic approval (D-35): the plan verdict is the approval on an `auto` task, so it is refused
  from any other worker's terminal; interrupt answers are refused from workers; automatic
  approvals are recorded and worded as the reviewer's, never the user's.
- Designs (D-34): design and request text is untrusted data, stored verbatim and printed with
  control and bidi characters escaped; creating a request or a link, and changing the plan-approval
  setting, are refused from a worker.
- Specs: the brief goes in a delimited untrusted-data block; constraints (no posting,
  `/commit`, edit scope) live only in the fixed template; passed to Orca as a file.
- Git: nothing destructive runs automatically. Rebase only clean, idle worktrees; remove a
  worktree only once its work has landed and the tree is clean.
- Trust writes to `.claude.json` use an atomic replace and a re-read check, and only for
  worktrees of a repo whose root the user already trusts.

## Phases

0. **Spike.** Done; see decisions D-5 and D-6. A worker in a trusted `.claude/worktrees` task
   worktree started, asked, got the reply and sent `worker_done` with `outcome=succeeded`.
   `inbox --json` is a non-consuming read; each message carries a stable `id`, `type`
   (`question`, `worker_done`), and a payload with Orca `taskId` and `dispatchId`.
   `worker-list --json` gives per-dispatch `state`, `liveness` and `attention`, so failed
   starts and retries map onto `attempt` rows. `worker-start` without `--json` prints one
   `key=value` line; with `--json` it emits several JSON documents, so parse it as a stream.
1. **MVP: coordinate and start tasks.** `sr init`, `sr task add|list|show|start`, Orca ingest,
   `sr answer`, `sr note`, coordinator skill, worker spec template, read-only UI.
2. **Workgraph.** Blocking edges with cycle detection, automatic dependency waits,
   `sr ready`, `sr graph`, UI DAG, overlap warnings from each task's touched paths.
3. **Kinds, decisions, done.** Build and debug tasks build only from a user-approved plan
   (D-14; on `auto` tasks a passing plan review is the approval, D-35). Build tasks are done on merge. Debug and misc are done on proposal plus optional user
   confirmation. `sr decision add`, `sr decisions T-n`.
   Pipeline (D-14, superseding D-10's review flow): the builder plans first and stores a
   plan with a VALIDATION section; a plan review approves it, or on a `user` task the user does;
   the builder builds; a fresh reviewer reviews until clean; a fresh validator runs every
   VALIDATION step; a pass leads to the design check (D-37), and only a passed check makes the
   task `ready`, when the Director opens a draft PR and asks whether to mark it ready and merge it. `sr task advance` takes each step. At the failed-round limit a fresh agent
   decides, and no build or debug task passes its eighth failed round without the user (D-36,
   D-74).
   Designs (D-34, the first of five stacked changes toward fewer interrupts): every new build and
   debug task links to an approved design doc or carries the user's request as its design, and
   `sr design list|show` report which "done" items no task covers.
   Automatic approval (D-35, the second): a passing plan review approves an `auto` task's plan
   unless an interrupt rule applies.
   Round decision (D-36, the third): a fresh agent chooses retry, replan or ask the user at the
   failed-round limit, under a hard cap of 8 (4 for docs and stacks).
   Design checks (D-37, the fourth): a fresh agent judges each task's result against its design
   after the gate, then the whole design with `sr design check`; only that closes a design.
   Coordinator skill (D-38, the fifth): the coordinator speaks to the user for a design, an
   interrupt, a task's check and the whole-design check, and advances everything else silently.
   Leftovers (D-39): a landing needs a PR based on the trunk, `sr` answers only a question that
   names the plan, and a ruling or decision still to come holds a newer plan where it matters.
4. **Freshness and cleanup.** `sr sync` reports behind/ahead for every active worktree and
   non-main coordinator workspace, rebases only idle clean conflict-free worktrees, otherwise
   messages the worker or asks the user. Runs on coordinator wake and on an Orca automation.
   Cleanup on done.
5. **Cross-repo, later.** `parent_id` and per-task workspace are already in the schema.
