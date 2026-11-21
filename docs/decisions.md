# Decision log

Overseer (`sr` CLI).

Append-only. A later entry supersedes an earlier one by naming it; entries are never edited
except to add a `Superseded by` line.

## D-1: Rust for the CLI and UI

- **Date:** 2026-11-20
- **Decision:** `sr` is written in Rust: clap, rusqlite (bundled), serde, askama, tiny_http.
- **Why:** User preference. Go was the alternative; the language is not where the risk is.
  askama auto-escapes HTML, which matters because the UI renders agent-written text.

## D-2: `sr` owns the work; Orca owns the workers

- **Date:** 2026-11-20
- **Decision:** The SQLite DB is the source of truth for tasks, kinds, dependencies, waits,
  plans and decisions. Orca is the source of truth for worker lifecycle and messages (`ask`,
  `reply`, `worker_done`, escalations, retries). `sr` ingests `orca orchestration inbox
  --json` and `worker-list --json` idempotently, keyed by Orca message and dispatch ids, on
  every command. `sr` never calls `orca orchestration check`.
- **Why:** Workers already follow CLAUDE.md, which routes questions and completion through
  Orca. Making them also call `sr` for the same events would put correctness in the hands of
  an LLM remembering two commands. Orca's own task DAG and gates are not used for the graph.
- **Consequence:** Orca Tasks and Runs still exist underneath: one Run per coordinator
  workspace (always passed as `--run`), one `attempt` row per dispatch, retries via
  `--retry-of`.

## D-3: `waiting` is one derived status with reasons

- **Date:** 2026-11-20
- **Decision:** Status is derived, never stored. A task is `waiting` while it has any open
  `wait` row; each wait has a kind (`dependency`, `user_input`, `external`) and several can be
  open at once. The UI shows the kinds as chips and separates "needs you" from "blocked". Full
  status set: `todo`, `waiting`, `in_progress`, `needs_attention`, `failed`, `done`,
  `canceled`.
- **Why:** User was unsure between one status with a reason and separate statuses. A task can
  wait on CI and on the user at the same time; separate status fields could disagree.
- **Superseded by:** D-9 (adds `review` to the status set).

## D-4: What "done" means depends on the kind

- **Date:** 2026-11-20
- **Decision:** `build` is done when its PR merges (checked with `gh`). `debug` and `misc` are
  done when the worker proposes it and, where needed, the user confirms. On done, the worktree
  is removed and terminals released, but only if the work has landed and the tree is clean.
- **Why:** User's definition.

## D-5: Topology: coordinator workspace, task worktrees in `.claude/worktrees`

- **Date:** 2026-11-20
- **Decision:** One Orca workspace per coordinator, with the coordinator as its only chat.
  Each task gets a git worktree at `<repo>/.claude/worktrees/<task>`, created by `sr` with
  `git worktree add`, then attached in Orca with `orca worktree set --parent-worktree
  <coordinator workspace> --display-name <task title>`. Workers for the task start in it with
  `worker-start --worktree path:<task worktree>`. `sr init` sets the repo's
  `externalWorktreeVisibility` to `show` so task worktrees appear.
- **Why:** User prefers `.claude/worktrees` and wants the workspace as the organizing unit.
  The spike showed the shape works: Orca resolves the path and nests it under the parent.
- **Trade-off accepted:** Showing non-Orca worktrees also surfaces any other `.claude/worktrees`
  in the repo, including ad-hoc ones. Orca's guidance is to let `worker-start` create
  checkouts; going around it means repo setup hooks do not run for task worktrees. User: "run
  with it and see how it goes, we can always tweak later."
- **Revisit if:** the sidebar gets cluttered, or a repo needs setup hooks.

## D-6: `sr` makes new worktrees trusted for every Claude account

- **Date:** 2026-11-20
- **Decision:** Before starting a worker, `sr` marks the task worktree trusted in each
  per-account Claude config (`~/.claude-personal/.claude.json`, `~/.claude-work/.claude.json`),
  configured at `sr init`.
- **Why:** The spike found every worker blocked at Claude's trust prompt
  (`agent-trust-workspace`). Orca pre-trusts new worktrees in `~/.claude.json`, but workers run
  with `CLAUDE_CONFIG_DIR` set to a per-account dir, whose `.claude.json` has no such entries.
  Trust does not inherit from a trusted parent directory (`~/Devel` is trusted; a worktree under
  it was still blocked).
- **Open:** Running Claude sessions rewrite `.claude.json`, so a read-modify-write can lose the
  entry or clobber theirs. The implementation needs an atomic replace and a re-read check.

## D-7: Name: Overseer, CLI `sr`

- **Date:** 2026-11-20
- **Decision:** The project is Overseer; the CLI binary is `sr`. Replaces the working name
  `coord`.
- **Why:** User's choice.

## D-8: `sr init` trusts the repo root in every configured Claude account

- **Date:** 2026-11-20
- **Decision:** `sr init` marks the repo root trusted in each configured per-account
  `.claude.json` that does not trust it yet, using the same atomic replace and re-read check
  as worktree trust. Task worktrees are then trusted in every account. Extends D-6, whose
  rule that a worktree is trusted only where its repo root is trusted still holds.
- **Why:** User's choice. The first real config check found `~/.claude-work` not trusting the
  coordinator repo, so `sr` would have skipped that account and its workers would stop at the
  trust prompt.
- **Trade-off accepted:** Trusting the root lets that repo's project settings and hooks run
  under every configured account, not only the one the user trusted it from.

## D-9: `review` status when the latest attempt succeeded

- **Date:** 2026-11-20
- **Decision:** A task whose latest attempt succeeded (`worker_done` with
  `outcome=succeeded`) and that has no `done` or `canceled` event is `review`. It replaces the
  fallback to `todo` and has its own swimlane in the UI. Full status set: `todo`, `waiting`,
  `in_progress`, `review`, `needs_attention`, `failed`, `done`, `canceled`. Supersedes the
  status set in D-3.
- **Why:** User's choice. Until now a finished worker dropped its task back to `todo`.
  Nothing beyond the status is built yet; a verifier step is still being discussed with the
  user.

## D-10: Review flow: a verifier worker decides `ready`

- **Date:** 2026-11-20
- **Decision:** A successful `worker_done` puts the task in `review` (D-9). A verifier, a
  second worker with fresh context that may be another agent such as Codex, then starts in the
  same worktree, either via `sr task verify T-n` or automatically on entering `review`. Its
  spec carries the task's execution plan, verification plan and the diff against base. It does
  not edit code, and it reports a structured verdict through `worker_done`. A pass makes the
  derived status `ready`. A fail sends the findings to the builder as an Orca follow-up
  (`send`) and returns the task to `in_progress`; after N failed rounds it becomes
  `needs_attention`. At `ready` the coordinator asks the user whether to push and open the PR,
  which is the CLAUDE.md gate. Debug and misc tasks get a lighter check against the brief.
- **Why:** User-approved.
- **Status:** Planned for Phase 3; only `review` exists today. `ready` and `sr task verify`
  are not built.

## D-11: Acting on another workspace's task needs `--confirm-workspace`

- **Date:** 2026-11-20
- **Decision:** `sr task start|done|cancel`, `sr answer` and `sr note` resolve the current
  workspace (`SR_WORKSPACE`, else the workspace or task worktree enclosing the cwd) and refuse
  a task in a different workspace. `--confirm-workspace <path|orca-id>` allows it only when it
  names the task's own workspace, and the action is recorded as a `cross_workspace` event
  naming the acting workspace. Outside every workspace, typed ids need the flag; an implicit
  worker task (`SR_TASK` or the enclosing worktree) does not. `sr task show` is never refused
  and flags a task from elsewhere.
- **Why:** Ids are global across workspaces, and `sr task start T-5` from the coordinator
  workspace started another repo's task. Requiring the target workspace by name means a
  mistyped id fails unless the caller also names the workspace that id happens to live in.
- **Trade-off accepted:** The refusal prints the flag with the task's workspace filled in, so
  a careless caller can still paste it; the check makes the crossing deliberate and recorded,
  not impossible.
