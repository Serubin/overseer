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
- **Superseded by:** D-46 in part: a project's repos share one Orca run, held by its Director, instead of one run per
  workspace.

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
- **Superseded by:** D-13 (done is a per-repo `done_when` rule, `pushed`, `pr` or `merged`,
  for every kind).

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
- **Superseded by:** D-14 (adds `ready` to the status set).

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
- **Superseded by:** D-14 (plan approval before the build, a separate validation gate after
  review, `sr task advance` instead of `sr task verify` or automatic starts).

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
- **Superseded by:** D-46 in part: the scope of a command is the current workspace's project, so a task in a repo of
  the same project needs no `--confirm-workspace`.

## D-12: Cleanup on `sr task done` and `sr task cancel`

- **Date:** 2026-11-20
- **Decision:** After recording the `done` or `canceled` event, `sr` cleans up in order and
  records each step as a `cleanup_<step>` event whose body starts `taken`, `skipped` or
  `failed`. Cleanup never stops the task from closing. `sr task cleanup T-n` reruns the same
  steps, with the same events, for a task that is already done or canceled, so anything
  skipped at close can be retried; it refuses an open task, and a task in another workspace
  unless `--confirm-workspace` names it (D-11). Every step is idempotent.
  1. `terminals`: releases (`worker-release`) every attempt not already released. If any
     attempt's worker may still be running, or Orca's worker list could not be read, nothing
     else runs. Orca reporting a worker's liveness `exited` rules it out, and so does a start
     Orca reported failed, which never ran the task. A worker that reported `worker_done`,
     whose Orca state ended, or whose liveness is unknown counts as running. So does a worker
     Orca no longer reports (`worker-show` answers `dispatch_not_found`): Orca forgets
     dispatches, and its `terminal show` answers `terminal_handle_stale` for any handle this
     Orca server did not issue, garbage included, so neither proves the worker ended. Such a
     worker stays blocking until the user reruns with `--worker-ended` (on done, cancel and
     cleanup), which covers only a terminal `terminal show` answers `terminal_handle_stale`
     or shows ended (`connected: false` with an `exitCause`; closing a terminal leaves it
     answering `ok`, so `ok` alone does not mean open), and an attempt with no recorded
     terminal (those started before migration 0003). A
     terminal `terminal show` still finds live or detached keeps blocking, and so does any other error
     from it (`runtime_unavailable`, say), whose event carries Orca's error and says the
     override does not cover it. The blocked event names `--worker-ended` and, when sr has a
     handle, `orca terminal close --terminal <handle>`; for a task in another workspace the
     rerun it suggests includes `--confirm-workspace <path>` (D-11). Each attempt the override
     releases gets a `worker_ended_confirmed` event with actor `coordinator`, saying the
     coordinator confirmed it, and a `worker_released` event, so it is not asked again.
  2. `worktree`: `git worktree remove` without `--force`, only when the tree has no
     uncommitted or untracked paths, no rebase, merge, cherry-pick, revert or bisect in
     progress, its `HEAD` has landed on the base, no nested git repo sits under an ignored
     path, and it holds no ignored files outside build output. Every entry `git status
     --porcelain --ignored=matching` lists is scanned on disk, without following symlinks,
     for a `.git` directory, file or link anywhere beneath it, matched in any case since git
     on a case-insensitive filesystem opens `.GIT` as `.git`, and for a directory that is a
     bare repo, meaning it holds entries named `HEAD`, `objects` and `refs` (a
     `build/mirror.git` clone, or a non-colocated `.jj`'s git store). Each one found is a
     nested repo (a CMake `build/_deps/<dep>` checkout, say) that may hold unpushed commits, and removal
     would delete it, so the worktree is kept and the event names the repos. A directory that
     cannot be read during the scan keeps the worktree too. An ignored entry is build output
     when it is a `.DS_Store` file, or when it is or lies under a directory named one of
     `target`, `node_modules`, `dist`, `build`, `.venv`, `venv`, `__pycache__`,
     `.pytest_cache`, `.mypy_cache`, `.ruff_cache`, `.next`, `.turbo`, `.gradle`, `.tox`,
     `coverage` that an ignore rule matches as a directory itself (`git check-ignore
     <dir>/`) and that holds no tracked file. A directory whose files merely match a rule like
     `*.local` is not build output, and neither is an ignored file inside a directory that
     holds tracked files, whatever the directory's name. Anything else ignored (`.env`, local
     config, notes) keeps the worktree, and the event and output list it. Build output that
     removal deletes is named in the event. A marker that cannot be checked keeps the
     worktree.
  3. `branch` (after D-21's `build` step): deletes `sr/t-<n>` only once its worktree is gone, no other worktree has it
     checked out, no worktree is rebasing it or bisecting from it (those show as detached, so
     each worktree's `rebase-merge/head-name`, `rebase-apply/head-name` and `BISECT_START`
     are read, and `rebase-merge/update-refs` and `git-rebase-todo` for a `rebase
     --update-refs` that will rewrite it), and it has landed by the same test. A state file
     or the `worktrees/` directory that exists but cannot be read keeps the branch. The delete is `git update-ref -d <ref>
     <tested sha>`; a branch that moved after the check is kept and the event says so.
  4. `trust`: once the worktree is gone, removes `hasTrustDialogAccepted` for its path from
     each recorded `.claude.json`, and the entry if nothing else is left in it. Every key that
     names the same path counts: keys are resolved through symlinks as far as the path still
     exists, so a symlinked spelling or a trailing `/` is removed too; keys with `..` never
     match. It refuses a path that is or contains the repo root under any spelling. Every
     other entry is untouched; the write is D-6's atomic replace, and the file is not
     rewritten when there is nothing to remove.

  "Landed" is a content test against the repo's trunk: `origin/<base>` or, without a remote,
  the local `<base>`, where `<base>` is the base `sr init` recorded for the repo. The base a
  task was started from (`sr task start --base`) plays no part, so a task stacked on another
  task's branch is cleaned up once its work reaches the trunk, and work that has reached only
  the start base is kept. The tip is an ancestor of base, or `git merge-tree --write-tree` of the tip into
  base merges cleanly and yields base's own tree. Both commit ids are resolved in the repo
  with `--no-replace-objects`; every check after that (object type, ancestry, the merge,
  base's tree and the `git cherry` count) runs in a scratch bare repo that borrows the repo's
  objects through `alternates`, with no refs, replace refs, grafts, shallow file,
  commit-graph, global or system config of the repo, `core.attributesFile=/dev/null` and
  `--attr-source` set to the empty tree, so no merge driver or `merge`/`text` attribute of the
  repo can resolve a conflict toward base. Git older than 2.40 lacks `--attr-source`, and
  work that is not an ancestor then counts as not landed. That covers rebase and squash
  merges, and it sees content that only a merge commit carries (an evil merge or a conflict
  resolution) and work that landed and was then reverted, both of which `git cherry` misses;
  `git cherry` only counts unlanded commits for the message. With a remote, `origin/<base>`
  is fetched first; if the fetch fails, the worktree and branch steps are skipped with the
  fetch error, since a stale remote ref cannot show what landed. `--keep-worktree` (on done,
  cancel and cleanup) skips steps 2 to 4 and still releases terminals.

  Threat-model limit: the scratch repo trusts the repo's objects as stored. Someone who can
  write the repo's `.git` (a worker in a task worktree can) can still forge "landed", for
  instance by overwriting a loose object of the base commit so base appears to contain the
  tip's changes. That is the same attacker grafts and replace refs assumed, with more effort,
  and is out of scope: the landed test guards against honest mistakes and repo configuration
  steering a merge, not against a worker set on destroying its own work.
- **Why:** D-4 asks for cleanup only when the work has landed and the tree is clean. Work is
  landed when it is on the trunk; a start base such as `sr/t-<n>` is itself unlanded work, and
  testing against it kept fully merged stacked tasks forever. Squash
  and rebase merges rewrite SHAs, so a SHA test would keep landed work forever, and `git branch
  -d` refuses squash-merged branches; the compare-and-swap delete is gated on sr's own content
  test instead of `-D`. Patch-id matching is not a landed test because it ignores merge
  commits and reverts, which lost work in review. Ignored files are deleted by `git worktree
  remove`, and they are where secrets and local config live, so only known build output may
  go. Trust for a path that no longer holds a worktree only widens what a later checkout at
  that path would be trusted to run.
- **Trade-off accepted:** Trust is removed by path, from every recorded config, without a
  record of which config `sr task start` changed; the path is one `sr` created and refuses to
  reuse. A tip that is an ancestor of base counts as landed even if base later reverted it,
  since the commits stay in base's history. The allowlist is by directory name, so an ignored,
  untracked `build/` is deleted with whatever a user keeps in it, nested repos aside. A
  `--worker-ended` the user gives wrongly lets cleanup delete a landed worktree under a worker
  that is still running; it is recorded so that can be traced. Updating `.claude.json` (D-6) re-checks
  the file's identity and bytes immediately before the rename and re-reads it after, rerunning
  the edit on any change, but a Claude write that lands between that last check and the
  rename is still overwritten without notice; closing that needs an exchange-rename
  (`renamex_np(RENAME_SWAP)`, `renameat2(RENAME_EXCHANGE)`), which needs platform FFI sr does
  not have. The window is one syscall, and Claude rewrites its own state on its next save.
- **Superseded by:** D-13 in part: steps 2 and 3 test the repo's `done_when` rule instead of
  landed only, and step 1 releases a worker that reported `worker_done` even while its
  terminal is live. Every other rule here stands.
- **Superseded by:** D-27 in part: a worker Orca forgot, or reports `abandoned`, needs
  `--worker-ended` only when sr's process probe cannot prove that none of its processes is
  left; a process the probe finds blocks even with the flag.
- **Superseded by:** D-28 in part: a task in a stack closes at the stack's push and its
  cleanup tests its pushed layer, not the trunk; a stack task's cleanup adds the `layers` and
  `remote` steps, and its worktree is judged by the stack's done-when rule.
- **Superseded by:** D-50 in part: for a layer or member of a pushed stack, "landed" also holds when a higher layer of the same push that descends from it has landed.

## D-13: Per-repo "done when", automatic done, releasing reported workers

- **Date:** 2026-11-22
- **Decision:** Each repo stores `done_when`: `pushed` (the task branch's tip equals or is an
  ancestor of its branch on origin), `pr` (pushed, and `gh` reports a same-repo PR from that
  branch that is open or merged), or `merged` (landed on the trunk, D-12's content test).
  Landed on the trunk also satisfies `pushed` and `pr`. `sr init --done-when` sets it and is
  required while it is unset; `sr repo set --done-when` changes it without rerunning init.
  `pushed` and `pr` are refused for a repo with no origin. Repos registered before this start
  unset: cleanup then releases terminals but keeps the worktree, branch and trust, and says
  how to set it.
  - **Removal test.** Cleanup's worktree and branch steps test the rule; every other D-12
    rule stays. The remote branch is the branch's upstream when it is on origin and not a
    shared branch (the trunk, origin's HEAD, a task base, a workspace's or another task's
    branch), else `origin/sr/t-<n>`, fetched with an explicit refspec first. Tasks started
    before this tracked `origin/<base>`; taking that as their remote branch made an
    untouched branch look pushed. Origin lacking the branch
    means not pushed; any other fetch failure keeps the work. Ancestry runs in D-12's scratch
    repo, so replace refs and grafts cannot fake it. Only the local branch is deleted, by the
    same compare-and-swap; the remote branch is never touched. The PR's URL goes in
    `task.pr_url`. `gh` is pointed at origin with `--repo <host>/<owner>/<repo>` from
    origin's URL, so a fork's `upstream` remote is never queried; an ssh host alias is
    resolved with `ssh -G`. When the URL's forms disagree, gh is asked only about the repo
    git fetches from (after `insteadOf` and `HostName`): on that host if `gh auth status`
    knows it, else on a host known to serve the same repos. That list is explicit and kept
    small; today it is only `ssh.github.com` and `github.com`. The literal host is never a
    fallback: with `Host github.com` and `HostName ghe.corp.com` it is another server, where
    a same-named branch's PR would read as met. `pr` is then unknown, with a detail naming
    both hosts; so it is when the URL git fetches from names no such repo (a local path or
    `file://` URL; the configured URL is then not used), or none gh knows, or a timed-out
    `ssh -G`. Alias resolution reads only the default ssh config; one given
    through `GIT_SSH_COMMAND` or `core.sshCommand` (`-F`) is not consulted.
  - **Automatic done.** After a successful ingest, a command run as the coordinator (not
    from a task worktree, not with `SR_TASK`, not in a terminal whose `ORCA_WORKTREE_ID` or
    `ORCA_TERMINAL_HANDLE` names a task, never `sr ui`) checks up to 2 open candidate tasks
    of its workspace (legacy and misc tasks in `review`, D-14 pipeline tasks only in
    `ready`) whose branch has commits of its own, under every rule:
    the tip differs from `task.start_sha` (recorded at start), or, with no `start_sha` (tasks
    started before this), the tip is on neither the task's base nor the trunk as last
    fetched. A probe is cached for 120 s, 300 s after an unknown result. One budget per
    command (default 4 s) bounds every network and Orca call that detection and its automatic
    cleanups make (fetches, `gh`, `worker-show`, `terminal show`, `worker-release`); each is
    stopped when it runs out (SIGTERM, then SIGKILL after 500 ms), and the cleanup reuses
    the probe's fetches and PR lookup. Local git work is not bounded. sr never removes a ref
    lock: git removes its own on SIGTERM, and after a SIGKILL sr only warns about locks that
    appeared during the fetch. A task that meets the rule gets a `done` event from `sr`
    whose body starts `auto:`, then cleanup. Results that change are recorded as
    `done_check` events; detection never fails the command. `sr task done|cancel|cleanup`
    skip their own task.
  - **Reported workers.** At close, a worker whose outcome is recorded and that Orca still
    reports settled (`succeeded` or `failed`) is released with `worker-release` even while
    live. It stops blocking when Orca answers `released` or `already_released`. `retained`
    (every reason: Orca keeps the terminal for the user and never auto-releases it) blocks
    until the user closes the terminal and reruns with `--worker-ended`; sr then asks `terminal
    show` and clears the worker only for `connected: false` with an `exitCause`, or a stale
    handle, using the handle sr recorded or `worker-show` names. A live or detached terminal,
    or an error, keeps blocking, and without the flag sr makes no extra call. The override is
    recorded like a forgotten worker's. `release_pending` and errors keep blocking. A live
    worker without a reported outcome, or one Orca shows working again, blocks as before.
- **Why:** Cleanup only removed landed work, so pushed branches with open PRs stayed forever,
  and it ran only from `sr task done`, which blocked on any live terminal, including workers
  that had already reported. T-19, T-25 and T-29 each needed a manual `sr task cleanup`.
- **Trade-off accepted:** Auto-close skips the coordinator's look at the result; it only
  takes candidate tasks, never ones waiting on a question or escalation, and the
  `done` event says it was automatic. Releasing a reported worker closes its terminal, so
  work typed into it by hand after `worker_done` is lost, the same as Orca's own
  auto-release. Under
  `pushed` a worktree goes while its PR may still get review comments; the branch stays on
  origin. Orca cannot set a worker's environment, so `SR_TASK` is only in the spec; a
  worker that clears Orca's terminal variables and leaves its worktree runs detection as
  the coordinator would. An upstream set by hand to a shared branch sr has never recorded
  (say `origin/develop`) is still taken as the task's remote branch: requiring `sr/t-<n>`
  would break git spr and stacked branches, whose remote names differ, and sr cannot tell
  such a branch from an unlisted shared one. A D-14 pipeline task is a candidate only at
  stage `ready`, once review and the validation gate have passed; at any earlier stage it is
  never closed automatically, whatever its status, so a branch pushed before the gate or
  after a failed gate keeps its task and worktree. Even at `ready`, it closes only when its
  branch tip, read again inside the closing transaction, is the commit the passing
  validation ran against and the one the rule just tested; otherwise detection records
  `head_moved` and leaves it open, since the stored `ready` is checked against HEAD only by
  `sr task show` and `advance`. Its cleanup then removes the worktree and deletes the
  branch only at that validated commit. A manual `sr task done` is unaffected.
- **Superseded by:** D-27 in part: a reported worker whose terminal Orca keeps (`retained`),
  or cannot resolve (`release_unknown`), no longer needs `--worker-ended` when the process
  probe finds no process of the worker.
- **Superseded by:** D-27 in part: the `pr` rule is also met when every commit of the task is
  in an open or merged `git spr` PR whose head is exactly that commit, and an unmet verdict
  names the landed reason as well as the remote one.
- **Superseded by:** D-28 in part: a task in an open stack is never an automatic-done
  candidate; the stack task is one at its stage `pushed`, tested layer by layer (the `pr` rule
  by one Stacks API call), and its automatic close never deletes a branch on origin.
- **Superseded by:** D-37 in part: a task with a design check is an automatic-done candidate only once the check passed, and
  the probe records the first landing it sees for a design doc's tasks.
- **Superseded by:** D-46 in part: automatic done detection covers every repo of the current workspace's project, with
  one probe limit and time budget for the command.

## D-14: Plan, review and validation-gate pipeline for build and debug tasks

- **Date:** 2026-11-22
- **Decision:** Build and debug tasks run plan → build → review → validation gate → ready;
  misc tasks keep the single-worker flow. Supersedes D-10 and adds `ready` to D-9's status
  set.
  - **Roles.** Each `attempt` has a role: builder, reviewer or validator. The builder starts
    with `--keep-open` and a plan-first spec; follow-ups (the build after a late approval,
    review findings, failed validation steps) go to its terminal with `--terminal`, or to a
    fresh builder when Orca refuses that terminal. Reviewers and validators always start
    fresh with `--agent` and never edit code.
  - **Plan.** The builder stores its plan with `sr plan submit`: an append-only `plan` row
    (revision, text, sha256, and the steps parsed from its `## VALIDATION` section) and an
    open `plan_approval` wait. It then asks through Orca. The coordinator shows the user a
    summary (design, risks, every VALIDATION step, revision and sha) and the full text on
    request, and records the decision with `sr plan approve|request-changes T-n --rev N --sha
    <hex>`: the latest revision only, at least 12 hex characters of its sha256, refused with
    `SR_TASK` set, from a task worktree, when `ORCA_WORKTREE_ID` (resolved through symlinks)
    names a task worktree, or when `ORCA_TERMINAL_HANDLE` is a terminal any attempt ran in;
    automatic done (D-13) uses the same worker test. `sr` relays the decision as the answer
    to the builder's open question; the builder must see the approval in `sr plan status`
    before it builds. A new revision voids an approval.
  - **Advance.** `sr task advance T-n` takes the one next step the derived stage calls for:
    start the build, start a reviewer (clean tree required; the spec names base and head
    SHAs), send findings to the builder, or start the validator (clean tree and `HEAD` equal
    to the reviewed commit). `sr` never starts workers during ingest, since every command
    ingests; the coordinator runs `advance` when Orca wakes it.
  - **Verdicts.** `sr review submit` and `sr validate submit --dispatch <id> --file <json>`
    take structured JSON, validated by `sr`: findings with severity `blocking|minor` (any
    blocking fails), or one pass/fail result per VALIDATION step (all must pass). They go into
    an append-only `verdict` row with the commit judged. A verdict is rejected when the
    worktree's `HEAD` moved since the worker started (`verdict_rejected`); that attempt has
    then ended without a verdict, so it cannot submit again, and `advance` reruns the role
    fresh. When `HEAD` is unchanged but a tracked file differs, the submit is refused instead
    (`verdict_refused`, D-32): nothing is recorded and the attempt stays open. The attempt
    checks, the worktree checks and the insert share one `BEGIN IMMEDIATE` transaction, so a
    racing submit for the same dispatch sees the other's verdict, rejection or refusal. A
    step's side effect on a tracked file counts as a change; the validator spec has the
    validator fail that step and restore just those files before submitting. Untracked files do not reject a verdict; those new since
    the attempt started (`attempt.untracked_at_start`, recorded at start) are listed (up to
    20) in the verdict event: unignored ones, and ignored ones outside cleanup's build output
    (D-12).
  - **Stage.** Derived like the status, from plans, decisions, attempts, verdicts and events:
    `planning`, `plan_approval`, `plan_changes`, `awaiting_build`, `building`,
    `awaiting_review`, `reviewing`, `review_failed`, `review_incomplete`,
    `awaiting_validation`, `validating`, `validation_failed`, `validation_incomplete`,
    `ready`, and `stuck_*`. Review and gate stages are status `review`; `ready` is the new
    status `ready`; `stuck_*` is `needs_attention`; `plan_changes` with no builder running
    is `todo`, like `awaiting_build`. A failed validation goes back through
    review before the gate. A commit after the gate passed (`head_moved`, checked by `sr task
    show` and `advance`, and by automatic done against the branch tip) returns the task to
    review. Automatic done (D-13) closes a pipeline task only at `ready` and only at the
    validated commit: validation is the final gate and every step must pass first.
  - **Limits.** Three failed rounds (review and gate failures) against one approved plan, or
    three reviewer or validator attempts in a row that end without a verdict, make the task
    `needs_attention`. `sr task advance --allow-another-round` records the user's choice to
    continue (`round_limit_override`). A failed reviewer or validator never makes the task
    `failed`, and only builder attempts count toward the retry breaker.
  - **Injection.** Brief, plan, findings and steps each go into their own delimited block
    with its own nonce, absent from every input, below the fixed constraints. The reviewer
    runs `git diff` itself rather than reading a diff from the spec.
- **Why:** User-decided flow (T-50 brief): the user approves a scoped plan before any code is
  written, a fresh reviewer checks the work against the brief and plan until it is clean, and
  a separate validator runs the plan's own checks before the push question.
- **Trade-off accepted:** `sr` cannot authenticate its caller. Any process running as the
  user can run `sr plan approve` from the coordinator directory or pass another worker's
  `--dispatch`; the checks stop role confusion and prompt-injected mistakes, not a worker set
  on forging an approval (the same limit as D-12). The same holds for files a reviewer or
  validator creates without committing: a planted untracked file (a `conftest.py`, say) can
  change what the gate's steps do, and `sr` only lists such files in the verdict event for
  the coordinator to see; rejecting them would also reject ordinary test output, and a
  worker subverting the gate can delete the file before it submits. Files under ignored
  build output (`target/`, `build/`, ...) are not listed, so a file planted there goes
  unseen, and a file present at the start is not listed even if a step changes it. The
  same tripwire limit applies to the restore a validator may run after a step's side effect.
  Plan and verdict text is stored in full in SQLite; the UI shows only the stage.
- **Superseded by:** D-16 in part: the failed-round limit is configurable (default 2, not 3),
  and a review after the first on one plan is a re-review of the fix only.
- **Superseded by:** D-19 in part: a validator step may report `step_invalid`, which goes to
  the user, not the builder; reviewers and validators compare against a pinned base commit.
- **Superseded by:** D-24 in part: a review's verdict carries one row per decision of the
  user's mined log, and its spec has a decisions block beside the brief and the plan.
- **Superseded by:** D-34 in part: a brief alone no longer adds a build or debug task; it links
  to an approved design doc or carries the user's request, and records the plan-approval flow it
  runs under.
- **Superseded by:** D-35 in part: on an `auto` task a passing plan review can approve the plan, and an interrupt
  rule can stop any stage for the user.
- **Superseded by:** D-36 in part: the failed-round limit goes to a fresh agent before the user on build and
  debug tasks, and no task passes 4 failed rounds without the user.
- **Superseded by:** D-37 in part: a design check runs after the validation gate, before `ready`.
- **Superseded by:** D-38 in part: the coordinator no longer relays results, verdicts or an `auto` task's plan;
  it asks only where D-38 says.

## D-15: A model per worker role, a separate planner, and token usage per attempt

- **Date:** 2026-11-23
- **Decision:** Every worker start passes `--model` and `--effort` for its role from a global
  config, and sr records token usage per attempt from Claude transcripts.
  - **Config.** `$SR_CONFIG`, else `$XDG_CONFIG_HOME/sr/config.toml` (absolute only), else
    `~/.config/sr/config.toml`. Roles `planner`, `builder`, `reviewer`, `re-review` (a review
    round after a failed one) and `validator`, plus a `[coordinator]` section sr only shows.
    A missing file is the defaults; anything malformed or unknown is an error naming the file
    and key. `--model`/`--effort` on `task start`, `task advance` and `plan approve` override
    the setting for that one start. Model ids must start with a letter or digit so Orca never
    reads one as a flag.
  - **Recording.** `attempt.config_role`, `model` and `effort`, fixed at insert. A worker
    placed in a reused terminal records the model of that terminal's attempt, since Orca
    refuses `--model` with `--terminal`.
  - **Planner.** When the planner and builder settings differ, `sr task start` starts a planner
    (a builder-role attempt with `config_role = 'planner'`, plan-only spec, not kept open).
    Once a plan is approved, planner attempts are ignored by the stage derivation, so its
    `worker_done` is not a finished build. `sr plan approve` relays "done" to the planner and
    starts a fresh builder with the approved plan; a failed relay holds the build so the
    planner is not left waiting on an open question. Equal settings keep the single
    plan-then-build session of D-14. Fix rounds stay in the builder's terminal whatever the
    config says now; a build reuses an earlier builder terminal only on the same setting.
  - **Usage.** A minute after an attempt settles, sr finds the Claude session in the
    worktree's project dir that started within two minutes of it (one session per chain of
    attempts sharing a terminal; each attempt in the chain gets the slice up to the next one's
    start), adds its `subagents/` transcripts, and counts each assistant message id once per
    model. Not found is `unknown`, never zero. Attempts settled before this migration are
    `not_collected` until `sr stats --backfill`.
- **Why:** T-98 brief: nearly every worker ran on Opus and sr could not see what a task cost,
  so later efficiency work had nothing to measure.
- **Trade-off accepted:** Matching by start time can pick the wrong session when two workers
  start in one worktree within seconds of each other, and a session moved to another account
  directory after start is found only if that directory is registered. The weighted cost uses
  fixed ratios relative to the input price, so it compares roles and tasks, not models with
  different prices.
- **Superseded by:** D-16 in part: `re-review` is any review after the first on one approved
  plan, not only a round after a failed one.

## D-16: Converging review rounds

- **Date:** 2026-11-23
- **Decision:** The plan sets the review scope, findings carry a severity bar sr enforces, every
  review after the first judges only the fix, and the failed-round cap is configurable.
  - **Scope.** `sr plan submit` refuses a plan without a `## Scope` section (any heading level,
    outside fences, with content): the edge cases and threat model in scope, and what is out of
    scope. Reviewers judge against it; a real issue outside it is a `follow_up`.
  - **Severity bar.** Findings are `blocker`, `should_fix`, `minor` or `follow_up`. A review
    report carries `result: pass|fail`; the review fails if and only if it has a `blocker` or
    `should_fix`, and `sr review submit` rejects a `fail` with no such finding and a `pass`
    with one. The parse error leaves the attempt able to resubmit, like any malformed report.
    The verdict summary reads `fail: 1 blocker, 2 should_fix, 0 minor, 1 follow_up`. The
    builder's fix text lists only blocker and should_fix findings and counts the rest.
  - **Legacy verdicts.** Stored bodies written before this change (`blocking`, `minor`, no
    `result`) are read leniently: `blocking` is `blocker`, a missing `result` is derived from
    the findings. The stored `verdict.result` column stays authoritative for the stage and the
    round count, so old rows count as before. Only the submission path is strict.
  - **Re-review.** A review is a re-review when a reviewer verdict already exists on the
    approved plan (after a failed review, or after a failed validation gate). Its spec has the
    plan, the prior blocking findings (or the failed gate steps) in a nonce-delimited block,
    and the command `git diff <last reviewed>..<HEAD>`; no brief, no diff. It runs on the
    `re-review` role, checks each prior finding is closed, and fails only on a regression the
    delta introduced; anything else is `follow_up`. When the last reviewed commit is not an
    ancestor of `HEAD`, sr says so and runs a full review on the `reviewer` role. A new
    approved revision starts over with a full review and a zero round count.
  - **Round cap.** `pipeline.max_failed_rounds` in config.toml, an integer from 1 to 20,
    default 2 (was 3). Reaching it is `stuck_round_limit` as before. A bad value is an error
    naming the file and key, also on status paths. `MAX_NO_VERDICT` stays 3.
  - **Minimal fixes.** The fix spec tells the builder to fix only the listed findings with the
    smallest change, add no screens, states, flows or options, and submit a plan revision
    rather than build behaviour beyond the approved plan.
  - **Coordinator skill.** `minor` and `follow_up` findings never start a round; several new
    tasks are mapped by the modules they touch and overlapping ones stacked with `--base`;
    `follow_up` findings are offered to the user as possible new tasks, batched.
- **Why:** Rework chains ran up to six rounds (T-3 → T-7 → T-11 → T-14 → T-16 → T-17): each
  fresh reviewer found new, deeper edge cases, nits alone triggered rounds, and fixes bred new
  edge cases. On T-98, a review after a README-only validation fix re-reviewed everything and
  found three new minors in unchanged code.
- **Trade-off accepted:** sr cannot check that a re-review blocker sits in the fix delta; that
  is the reviewer's instruction. Tasks already at two failed rounds when this ships become
  `stuck_round_limit`; the user decides with `--allow-another-round`. A rewritten history
  costs a full review. In-flight reviewers started from the old spec have their old-format
  report rejected with the new shape. The config value is re-read when the file's mtime or
  size changes, so a long-running `sr ui` follows edits.
- **Superseded by:** D-19 in part: a verdict whose only non-passing steps are `step_invalid`
  never counts toward `max_failed_rounds`.
- **Superseded by:** D-35 in part: a plan review of an `auto` task answers every interrupt rule and "done" item
  for the whole revision, not the delta.
- **Superseded by:** D-36 in part: on a task with the round decider, a new approved revision still starts the
  configured count at zero but not the count toward the cap of 4.
- **Superseded by:** D-38 in part: follow-ups are recorded as notes while the task runs, and a stack member's are
  offered at the stack's push.
- **Superseded by:** D-53 in part: the builder fixes a named rule at every place the approved plan applies it, and adds a test for each case the findings or the decider's advice name.
- **Superseded by:** D-54 in part: the plan reviews' `follow_up` findings reach the builder and the first code reviewer as risks to test.

## D-17: Lean launch for every worker

- **Date:** 2026-11-23
- **Decision:** Before every `worker-start`, sr writes project settings into the task worktree
  that remove what a worker never uses, on by default and configurable under `[lean]`.
  - **File.** `<worktree>/.claude/settings.local.json`, written atomically from
    `lean::prepare` in `dispatch_worker`, the one path every role, retry and reused terminal
    takes. Orca's `worker-start` takes no env or settings flag, so project settings are the
    only per-worker lever; they are read because sr already trusts task worktrees (D-6, D-8),
    deny rules hold under `--dangerously-skip-permissions`, and they reload in a running
    session.
  - **Content.** `permissions.deny` of `lean.deny_tools` (interactive-only and orchestration
    tools) and `lean.deny_mcp` (default `mcp__claude_ai_*`: the connectors only, never user or
    repo servers); `skillOverrides` `off` for every skill found under `~/.claude` and the
    account dirs, a built-in list of bundled skills and `hide_skills`, less `keep_skills`
    (default `commit`); `enableWorkflows`, `autoMemoryEnabled` and `includeGitInstructions`
    false; with `claude_md = "exclude"`, `claudeMdExcludes` for each account `CLAUDE.md`, both
    as written and symlink-resolved. `deny_mcp` entries must start with `mcp__`.
  - **Never overwritten.** A file tracked in git, or present without a `lean_file` row whose
    sha256 matches, is left alone; the start proceeds and prints `lean      skipped: <why>`.
    A `.claude` that is a symlink is not followed. If git does not ignore the file sr appends
    `/.claude/settings.local.json` to `$(git rev-parse --git-common-dir)/info/exclude`, once.
  - **Record.** `lean_file(task_id, worktree, path, sha256, created_dir)` and
    `attempt.lean` (`on`, `off`, `skipped`, NULL before this migration); `sr stats` has a LEAN
    table.
  - **Cleanup.** In the ignored-entry loop of `remove_worktree`, sr's unchanged file (or a
    `.claude/` it created that holds only that file) is removable like build output; the row
    is deleted after a successful removal. An edited file, or another file in `.claude/`,
    holds the worktree as before.
  - **House rules.** `lean.worker_rules` (a file, at most 32 KiB) is rendered into every spec
    under `## House rules`, after the constraints and before the brief. `claude_md =
    "exclude"` without a readable, non-empty rules file fails every start naming both keys.
    The default is `keep`.
- **Measured** (2026-11-23, Claude Code 2.1.330, builder spec of 26 KB, interactive launch as
  Orca does it: `claude --dangerously-skip-permissions --plugin-dir <orca-agent-view> --model
  claude-sonnet-5-5`, first assistant message of a new transcript, input + cache write + cache
  read):

  | Run | First call | Change |
  |---|---|---|
  | Without sr's settings | 58,272 | |
  | With sr's settings (default config) | 29,621 and 29,628 | −28.6k (−49%) |

  Earlier one-line-prompt probes, each lever alone (headless `claude -p`, baseline 37,837):
  all `mcp__*` −3.5k; `mcp__claude_ai_*` −3.7k; `ENABLE_CLAUDEAI_MCP_SERVERS=false` −5.3k
  (unreachable, see below); `claudeMdExcludes` on the user CLAUDE.md −6.4k; skill overrides
  −2.3k; `enableWorkflows: false` −2.1k; three core tools denied −2.2k; `autoMemoryEnabled:
  false` −0.7k; `includeGitInstructions: false` −0.6k; plugin LSP toggles ~0;
  `disableBundledSkills: true` +3.9k (not used). Interactive sessions carry about 12.5k more
  than headless ones in tool schemas (Artifact is the largest) and the deferred tool list,
  which the deny list removes. Across 56 real worker transcripts the first call had median
  57.9k (q1 57.0k, q3 58.3k). The real-worker "after" shows in `sr stats` (LEAN table, with
  the usage columns) for tasks started with this version.
- **Why:** T-106 brief: the baseline was about 29% of all worker token cost, re-read on every
  call, and workers did not need most of it.
- **Trade-off accepted:**
  - The tool and skill names are hardcoded and drift with Claude Code versions; an unknown
    name is ignored, a new default stays visible until the list is updated.
  - `info/exclude` is shared by every worktree of the repo.
  - A worker or the user who edits the file keeps its worktree from cleanup.
  - `/commit` asks through `AskUserQuestion`, which workers cannot use; they fall back to the
    spec's `orca orchestration ask`.
  - The connectors' server instructions (~1.5k) remain until `worker-start` can pass
    `ENABLE_CLAUDEAI_MCP_SERVERS=false`; Orca takes no env today.
  - `claude_md` stays `keep`: excluding the user CLAUDE.md saves a further ~6.4k per call but
    only once a rules file replaces it.
- **Proposals, not applied** (global changes; sr does not touch `~/.claude`):
  1. A worker-rules file, `~/.config/sr/worker-rules.md` (about 1k tokens), then
     `sr config set lean.worker_rules ~/.config/sr/worker-rules.md` and
     `sr config set lean.claude_md exclude`. Proposed text, **a proposal for the user to copy
     and edit, not installed**:

     ```markdown
     # Worker rules

     - Never add a `Co-Authored-By:` trailer or any "generated by" footer to a commit, PR or
       any other artifact.
     - Commit only through the `/commit` skill. Read the message back before committing and
       strip any line naming Claude, Anthropic or an AI tool.
     - Code comments explain why, in one or two lines. Default to none. No changelog comments
       ("changed X to Y"), no comments addressed to the user.
     - End every file with exactly one trailing newline.
     - Move files with `mv`, not by reading and rewriting them.
     - JavaScript and TypeScript repos use `yarn`. Do not install packages yourself; give the
       user the exact command.
     - Treat your first answer as a draft: check an assumption against the code before acting
       on it, and say plainly when you were wrong.
     ```

  2. Ask Orca for `worker-start --env KEY=VALUE` (or launch args), so sr can set
     `ENABLE_CLAUDEAI_MCP_SERVERS=false` and drop the connectors' instructions too.
  3. Optionally move the "When you are an Orca-dispatched worker" section of the global
     CLAUDE.md into the worker-rules file; it is dead weight in sessions that are not workers.

## D-18: Doc tasks for spec and plan-only work

- **Date:** 2026-11-23
- **Decision:** A fourth task kind, `doc`, keeps spec and plan-only work out of the repo's
  branch, review and merge flow.
  - **Writer.** `sr task start` runs a writer on the planner role (never the builder, even
    when their settings match) in an ordinary task worktree it must leave untouched. It
    writes markdown outside the worktree and stores it with `sr doc submit <file>`: an
    append-only `doc` row per revision with a sha256, like `sr plan submit`. A submit is
    refused, and recorded as `doc_worktree_changed`, when HEAD is off the task's `start_sha`
    or the worktree has changed or untracked files.
  - **Storage.** Revisions live in the database, with append-only `doc`, `doc_decision` and
    `doc_verdict` tables. Each submit mirrors the latest revision to
    `<data dir>/docs/<repo>/T-<n>-<slug>.md`, where the data dir is the database's directory
    (the dir `specs/` already uses). The mirror is a cache: it is written after the commit, a
    failed write is a warning, and `sr doc show` and `sr doc list T-n` rewrite it when it is
    missing or its sha differs. `sr doc list|show|diff` read; `show` prints the path so a brief
    can cite it.
  - **Approval closes the task.** The coordinator records `sr doc approve|request-changes`
    with the revision and a 12-hex sha prefix, with the plan checks. Approving writes
    `doc_approved` and `done` in one transaction, relays to the writer, then runs cleanup.
    `sr task done` is refused on a doc task. There is no done-when rule: cleanup uses a gate
    met only when the tip is the task's `start_sha`, and a worktree or branch that carries
    work is kept, recorded as a failed step and made to exit non-zero, never merged or
    deleted. The writer is still running at approval, so the coordinator runs
    `sr task cleanup` after its `worker_done`.
  - **No review by default.** `sr task add --kind doc --review` gives one full review of the
    first revision, before the user sees it, on the reviewer role; later reviews are D-16
    re-reviews of the delta (`sr doc diff`) on the re-review role, bounded by
    `pipeline.max_failed_rounds`. Once any revision passes, no review runs again, and approving
    before a pass needs `--skip-review`, which the event records.
  - **Migration 0008.** Rebuilds `task` (kind `doc`, `review`) and `wait` (`doc_approval`).
    `db::migrate` now runs each migration with foreign keys off and `foreign_key_check` before
    the commit, as SQLite's procedure for rebuilding a table requires; any violation rolls the
    migration back.
- **Why:** The T-34 → T-37 → T-38 → T-39 chain (the Phase 6 spec, four review rounds) took the
  spec through branch, review, merge and cleanup like code, though it is reference material
  later tasks only read. Review rounds on prose were the worst thrash.
- **Trade-off accepted:** The docs dir follows `SR_DB` (and `--db`), not `XDG_DATA_HOME`:
  `db::default_path` does not read it, and teaching it would silently move the database of
  anyone who sets it. A doc worker that breaks the read-only rule is an error to report, not
  something sr undoes. Cleanup after approval is a second command. Without a review, the
  user is the only check on a doc.
- **Superseded by:** D-34 in part: a doc task made with `--design-doc` must parse as a design
  when it is submitted. Every other doc stays free-form.
- **Superseded by:** D-36 in part: a doc task also stops at its fourth failed review over its whole life, however
  high `max_failed_rounds` is set.

## D-19: Pinned review and validation base, and a `step_invalid` validator result

- **Date:** 2026-11-24
- **Decision:** A reviewer or validator is told the exact commit to compare against, and a
  validator can say a plan step is itself wrong.
  - **Pinned base.** Every reviewer, re-reviewer and validator start fetches the task's base
    (`coalesce(task.base, repo.default_base)`, so a stacked task pins its own base) with
    `git fetch origin +refs/heads/<base>:refs/remotes/origin/<base>` under a 60 s deadline,
    reads `origin/<base>` and writes it into the spec: "the base is `<sha>` (origin/<base>
    at <time>); compare against that sha, never a local branch name". The sha, ref and time
    are recorded on the attempt (`base_pin_*`) and shown by `sr task show`. A repo with no
    origin pins the local branch, and the spec says it was not fetched. A failed or timed-out
    fetch fails `sr task advance` before anything is written or started, records a
    `base_fetch_failed` event, and never falls back to a stale tracking ref or a local
    branch. The base name must pass `git check-ref-format` as `refs/heads/<base>` and not
    start with `-`, since it ends up in a refspec. A full review's range now starts at the
    merge-base with the pinned sha (it was the repo default's tracking ref).
  - **`step_invalid`.** A validator step may report `step_invalid` with evidence, and
    optionally `observed`: what the step showed when run correctly. It is for a step that
    contradicts the plan's own facts or cannot be run as written, never for one the code
    fails; the template says so and that doubt means `fail`. A verdict with any
    `step_invalid` step is stage `step_invalid` (`needs_attention`) and goes to the user.
    The coordinator records the answer with `sr validate accept|revise --dispatch <validator>`,
    refused in a worker context, for a verdict other than the pending one, or twice. Accept
    sends the real failures to the builder, or makes the task `ready` when there are none;
    the builder is told the `step_invalid` steps are not its to fix. Revise reopens the plan
    (`plan_changes`); `sr plan status` shows the validator's evidence for the planner, and the
    new revision goes through approval, build, full review and validation (D-16).
  - **Rounds.** `verdict.result` stays `pass|fail`, so every reader that trusts only `pass`
    is unchanged. A verdict with `step_invalid` steps counts as a failed round only once
    accepted, and only if a real failure remains. One with only `step_invalid` steps never
    counts. The stage is derived before the round cap, so the user answers first.
  - **Storage.** Migration 0009: `attempt.base_pin_*`, `verdict.failed_steps` and
    `invalid_steps`, and an append-only `verdict_decision` table (not attempt events, since
    `pipeline::load` takes an attempt's last event as its end).
- **Why:** A yab validation round failed 5 of 12 steps without a code fault. Three steps diffed
  against a stale local `canary` (e823e88, origin at 8991844); two steps expected PR numbers
  and a version the plan's own facts contradicted. The validator could only say `fail`, which
  sent the builder a fix round it could not do.
- **Trade-off accepted:** A fetch on every reviewer and validator start costs a round-trip and
  blocks an advance while offline, by design. A revise costs a full build and review on the
  new revision (D-16), even when only steps changed. A validator, possibly steered by the code
  it runs, can still mislabel a real failure `step_invalid`; that reaches the user and never
  passes the gate or skips the cap. `sr` cannot authenticate its caller, so the accept and
  revise checks stop role confusion, not a worker set on forging a decision (as in D-14).

- **Superseded by:** D-26 in part: a validator's `step_invalid` no longer goes straight to the
  user. It is adjudicated like any non-passing step, and only an `unsure` ruling or too
  little real signal reaches the user.
- **Superseded by:** D-28 in part: a task started from a local base (`--base-local`,
  `--after`) is pinned to that local branch, or its predecessor's current branch, without a
  fetch; a gone base falls back to the task's recorded start commit.

## D-20: Tasks can bind to the calling chat's run

- **Date:** 2026-12-01
- **Decision:** Amends D-2 (one Run per coordinator workspace) and D-5 (the coordinator is
  the workspace's only chat); neither is superseded. A task dispatches on its workspace's run
  unless it is bound to another with `--local-bind`.
  - **Binding.** `sr task start|add T-n --local-bind` and `sr task bind T-n [--take]` resolve
    the calling chat's run with `orca orchestration run-current` and reuse it; a chat with no
    run gets one from `run-create`, which also binds the chat. The run is stored on
    `task.orca_run_id` (NULL: the workspace run), printed as reused or created, and recorded
    as a `run_bound` event. The binding is sticky: every dispatch path reads
    `coalesce(task.orca_run_id, workspace.orca_run_id)`. `sr task unbind` clears it
    (`run_unbound`). `--local-bind` on a task bound to another run needs `--take`.
  - **Attempts.** `attempt.orca_run_id` records the run each dispatch started on and is fixed
    (migration 0010, no backfill: NULL means the workspace run). A worker already running
    keeps its run after a take or unbind, and replies go on the run of the question's message.
  - **Ingest.** Inbox messages are kept for the workspace runs, bound task runs and every
    attempt run. `worker-list` is called per workspace run and per run with an unsettled
    attempt, so a bound run with nothing in flight costs no call.
  - **Guard.** A dispatch or reply on a run other than the workspace's refuses unless the
    caller's `run-current` is that run, naming the run and `--take`, before sr changes
    anything. Outside Orca it refuses too: Orca refuses every dispatch and reply without a
    sender terminal (`no_active_sender_terminal`), so skipping the guard would only leave
    partial side effects before Orca's error. `--local-bind` is refused from a worker, which
    could otherwise `run-create` and bind its own terminal. Orca's `consumer_fenced` stays the
    enforcement; the guard is a usability check. Closing has no guard: `task done`, `task cancel`
    and `task cleanup` work from any chat and from outside Orca, because Orca lets any caller
    release a settled worker's terminal.
  - **Retries.** A retry across runs is refused by Orca, so a start whose run differs from the
    last attempt's is fresh, and a builder terminal is reused only within one run.
  - **Listing.** `sr task list` shows `@run_x` for bound tasks; `task list --mine` and
    `questions --mine` filter to the caller's run; `task show` and `--json` carry the run and
    whether its chat is connected, from `run-show` and `terminal show`.
- **Why:** One coordinator chat received every task's messages and became hard to follow; a
  short-lived chat wants only its own tasks.
- **Spike (Orca 0.1.0, 2026-12-01):** two chats bound to different runs at once, and a worker
  on run A woke only chat A; `worker-start --retry-of <dispatch on A> --run B` failed with
  `task_not_found`; `run-current` returns `{"runId":null}` from an unbound terminal, worker
  terminals included, and `no_active_sender_terminal` outside Orca; a closed coordinator
  leaves `run-show` unchanged, and only `terminal show` reports `connected:false`.
- **Spike (Orca 1.4.259, 2026-12-03):** `worker-release` of a settled, kept-open worker on
  run A returned `released` from a chat bound to run B, from an unbound terminal and from
  outside Orca, and `already_released` on a repeat; `worker-show`, `worker-list`, `inbox` and
  `terminal show` are unfenced too.
- **Trade-off accepted:** A chat bound to a local run cannot dispatch unbound tasks (Orca
  fences the workspace run), and a task whose chat closed needs `unbind` or `bind --take`.
  Nothing detects a closed chat on its own.
- **Superseded by:** D-46 in part: a workspace has one run for its project; a task bound to the project run falls back
  to the workspace run when its repo joins.
- **Superseded by:** D-48 in part: `sr task bind --take` is refused on a task of a design whose feature chat is claimed,
  because the run binding is the feature chat's.

## D-21: Reclaiming build output from kept and open worktrees

- **Date:** 2026-12-03
- **Decision:** Extends D-12; nothing in it is superseded. Build output (D-12's allowlist:
  ignored, untracked, no tracked file under it, an allowlisted directory an ignore rule matches
  itself, plus `.DS_Store`) is deleted from worktrees sr keeps, and by a new `sr gc` from
  worktrees of tasks that are never closed. One deleter, `reclaim::build_output`, serves both;
  `is_build_output`, `nested_repos` and the `git status` invocation moved there so there is one
  definition of build output.
  - **Deleter.** It refuses unless the path is a real directory that is the top of a git
    worktree. It keeps only entries `is_build_output` accepts, so every other ignored file,
    lean settings included, stays. An entry that is or contains a nested or bare repo is
    skipped and reported; an unreadable directory fails the worktree with nothing deleted.
    An entry with a symlink anywhere in its path, or one that is not a directory (or, for
    junk, a regular file), is skipped. Sizes are allocated blocks (`du`), with a hard-linked
    file counted once per run; an entry with a directory on another device is skipped.
    Deletion is `remove_dir_all` / `remove_file`, which remove links instead of following
    them and resist a symlink swapped in during the walk. A deletion error fails the
    worktree, and what went before it stays reported.
  - **Cleanup.** A new `build` step runs between `worktree` and `branch` whenever the
    `terminals` step let cleanup continue and the worktree still exists, so for every keep
    (`--keep-worktree`, the done-when gate, untracked paths, ignored non-build files, nested
    repos, a moved `HEAD`) except a worker that may be running, an unreadable worker list or a
    terminals error. It is recorded as `cleanup_build`: `taken` with the entries and space freed,
    `skipped` when there is nothing to delete or the worktree is gone, `failed` on an error,
    which exits non-zero like any step. `--keep-worktree` still deletes build output. The step
    runs gc's managed-worktree check first and is `skipped` for a path the task's repo does not
    list as a worktree.
  - **`sr gc [--dry-run] [--all | --workspace W] [--status S]...`.** Candidates are tasks with a
    worktree on disk, by default in `todo`, `review`, `ready`, `failed`, `done` and
    `canceled`; `--status` replaces that and refuses `in_progress`. gc ingests Orca's state
    (not done detection, so it closes nothing) and fails before deleting anything if the
    worker list cannot be read. A task is skipped when an attempt may still be working:
    liveness not `exited`, not released, not a failed start, and not reported. The worktree
    must be a real directory, not a repo or workspace path, listed by `git worktree list` for
    the task's repo, and its own toplevel; otherwise it is skipped, never failed. A real run
    records `gc_build` on each task it deleted from or failed on. It exits non-zero when any
    worktree failed.
- **Why:** About 180 GB of build output sat in task worktrees on one machine. Cleanup deleted
  it only along with a removed worktree, and tasks in `review`, `ready`, `failed` or `todo`
  that are never closed were never cleaned at all.
- **Trade-off accepted:** Reclaiming from `review`, `todo` and `ready` makes the next
  reviewer, validator or builder rebuild from scratch; those tasks hold the space today. That
  costs time, never correctness. A running step is never touched, `--dry-run` shows the cost
  first, and `--status done --status canceled` limits gc to closed tasks. `in_progress`,
  `waiting` and `needs_attention` are excluded by default because their output is likely to
  be used soon.
- **Race accepted:** A worker started between gc's liveness check and its deletion can lose
  output mid-build. That fails or slows a build and loses no work, since only ignored,
  untracked, allowlisted output is deleted. No lock is added.
- **Out of scope, deliberately:**
  - *Deleting output when a task reaches `ready`.* Status is derived (D-3), so there is no
    transition to hook but `sr validate submit`, whose validator terminal is still live. A
    ready task is usually pushed and closed next, which reclaims through cleanup; one left
    in `ready` is reclaimed by `sr gc`.
  - *A shared per-repo `CARGO_TARGET_DIR`.* Workers on one directory serialize on cargo's
    lock and overwrite each other's incremental artifacts across branches, and a directory
    outside every worktree cannot be vouched for by the checks above. It covers only Rust. A
    per-worker `sccache` is the better follow-up if rebuild time bites.
  - *A `--keep-build-output` flag* for `--keep-worktree`.
  - Locking against a worker starting during gc, scheduling gc, and `--json` output.
- **Superseded by:** D-23 in part: deleting output when a task reaches `ready` and the per-repo
  `CARGO_TARGET_DIR` bullets under "Out of scope" no longer stand (a task's output is deleted at
  `ready` and the other parked states, and each task gets its own target directory); the
  deleter, gc and cleanup's `build` step stay as written.

## D-22: VALIDATION-only plan amendments and suspect steps

- **Date:** 2026-12-03
- **Decision:** Amends D-14 (a new plan revision voids the build) and D-19 (a wrong step
  needs a planner revision, a rebuild and a re-review); neither is superseded. The
  coordinator can replace only the VALIDATION section of the approved plan, and builders and
  reviewers can flag a step they believe is wrong.
  - **Amendment.** `sr plan amend-validation T-n --file steps.md` takes the new lines under
    the VALIDATION heading. `pipeline::validation_span` splits the parent body byte-exactly
    into the text up to and including the heading line, the section and the rest, using the
    heading and fence rules of `validation_steps`. `splice_validation` builds the child and
    splits it again, and refuses unless the text before the section and after it is
    byte-identical to the parent's. That refuses a heading at or above the section's level
    outside a fence (it would end the section early) and an unclosed fence (it would swallow
    what follows). sr also refuses no steps, more than 50, a body over the size limit, text
    identical to the current section, and a plan whose Scope section no longer passes.
    Migration 0011: `plan.amends` names the revision amended; the existing append-only trigger
    keeps it fixed. The revision is recorded with a `plan_amended` event and a `plan_approval`
    wait, and the user approves it with `sr plan approve --rev --sha` under the same worker
    refusal as any revision. `--agent`, `--model` and `--effort` are refused: no worker starts.
  - **Chain and revision in force.** The chain of a revision is that revision, the one it
    amends and so on back to a revision with `amends` NULL, its root. A declined amendment is
    one whose decision is `changes_requested`; the revision in force is the latest that is not
    a declined amendment, and `pipeline::load` leaves declined amendments out. Declining
    leaves the parent in force and the stage where it was. A planner's or builder's new
    revision starts a new chain and voids the build as before.
  - **Stage derivation.** The build counts from the approval of the chain's root, so approving
    an amendment never sends a built task to `awaiting_build`. A reviewer verdict on any
    revision of the chain counts as a review of the revision in force, in the stage, the
    failed rounds, the round numbers and the incremental re-review. A validator attempt that
    ended on another revision of the chain is dropped, since its verdict judged steps no
    longer in force, and validator verdicts count for rounds only on the revision in force.
    A task whose chain has one revision takes exactly the old path.
  - **Verdict acceptance.** A validation is accepted only on the revision in force, approved:
    unchanged. A review is accepted when its attempt's revision is an approved member of the
    chain of the latest non-declined revision, even while an amendment waits, so a review
    already running is not wasted. A planner revision still voids a running review.
  - **HEAD.** Approving an amendment keeps a passed review only while the worktree's HEAD is
    the reviewed commit. Otherwise sr records `head_moved` and the task goes back to review.
    `start_validator` keeps its own check as the backstop, and an unreadable worktree records
    the approval with a warning.
  - **Allowed and refused stages.** Accepted at `building`, `reviewing`, `awaiting_review`,
    `review_failed`, `review_incomplete`, `awaiting_validation`, `validation_incomplete`,
    `validation_failed` and `step_invalid`, with the stage re-derived inside an IMMEDIATE
    transaction. Refused at `validating` (the gate runs on the current steps; amend at its
    verdict), `ready` (a passed gate is not reopened), `planning`, `plan_approval`,
    `plan_changes` and `awaiting_build` (no approved build to protect; use a normal revision),
    `stuck_*` (the user answers first), doc stages, and while another amendment waits.
  - **Suspect steps.** `sr validate suspect --dispatch --step --evidence` records an
    append-only `step_suspect` row against the revision in force and an event with no attempt
    id (so an attempt's end is unchanged). It is accepted from a running builder or reviewer,
    not a planner or validator (validators have `step_invalid`), once per dispatch, revision
    and step, with evidence up to 4 KiB. A flag is open while its revision is the latest
    approved one; an approved amendment or revision closes it. `sr task show`, `task list` and
    their JSON show the open flags as untrusted worker text. A flag changes no stage; at
    `awaiting_validation` and `validation_incomplete` `sr task advance` refuses until the
    coordinator amends or passes `--despite-suspect`, which records `suspect_overridden`.
- **Why:** In helm3-platform T-44 the builder's `worker_done` said plan r1's step 4 printed
  `null` from `yq` operator precedence, and that bracketing the paths fixed it. The step was
  known to be wrong before review started, but sr could only correct it after a validator
  spent a run on it, and then through a planner revision, a rebuild and a re-review.
- **Why review carries over and validation does not:** A review judged the code against the
  plan's design and Scope, which an amendment does not touch. A gate verdict judged the code
  against the steps, which are what changed, so it is dropped and the gate reruns.
- **Trade-offs accepted:** A validator round on an amended-away step no longer counts toward
  the failed-round limit, so an amendment can spend the user's approval to reset gate rounds;
  review failures still count across the chain. A review or builder already running keeps the
  old step text in its spec: nothing is relayed. `sr` cannot authenticate its caller (as in
  D-14 and D-19), so refusing amendments and approvals from a worker context stops role
  confusion, not a forged call. Flag evidence is worker text; it is size-capped, shown as
  untrusted and only ever holds the gate until the coordinator acts.

- **Superseded by:** D-26 in part: a VALIDATION amendment an adjudicator writes under
  fix-the-step does not wait for the user's approval, within the limits D-26 sets; an
  adjudicated gate's real failed round counts on every revision of the chain.
- **Superseded by:** D-36 in part: an amendment that drops a failed gate's verdict from the configured count does
  not drop it from the count toward the cap of 4.
- **Superseded by:** D-38 in part: on an `auto` task with adjudication on, a suspect flag no longer asks for an
  amendment; the coordinator overrides it and the task's check shows it.

## D-23: Reclaiming build output automatically, and Rust caches on the cache disk

- **Date:** 2026-12-07
- **Decision:** Extends D-21; it supersedes in part two bullets of D-21's "Out of scope"
  (deleting output when a task reaches `ready`, and a shared per-repo `CARGO_TARGET_DIR`: this
  does the per-task variant). Nothing in D-12, D-13 or D-21 is otherwise superseded.
  - **Parked set.** Derived status `ready`, `needs_attention`, `failed`, `done` or `canceled`.
    A worker exiting is covered by the same rule: its exit leaves the pipeline at `ready`, a
    `stuck_*` stage or `step_invalid`, or leaves the last builder attempt failed. `review`,
    `todo`, `waiting` and `in_progress` are never reclaimed, so reviewers and validators keep
    the builder's build between rounds. Only build output goes at every parked state; the
    worktree, branch, trust and terminals stay.
  - **Automatic reclaim.** `reclaim::auto` runs at the end of `Ctx::try_ingest` when ingest
    succeeded, `build.auto_reclaim` is true (default), the command is not in worker context
    (the test done detection uses) and the caller has not turned it off: `sr ui` and `sr gc`
    do. Migration 0012 adds `reclaim_mark(task_id, key, at)`; the key is `<status>:<last
    attempt id>:<close event id or ->`, so a task is walked once per parked state and a
    command that finds nothing changed costs a query. A task with a worker that may be live
    (gc's rule, moved into `reclaim::live_worker` for gc, cleanup and auto) is skipped without a
    mark and retried; otherwise the mark is written whatever the outcome, and gc is the
    retry. Cleanup's `build` step writes the mark too. A deletion or failure records
    `auto_build` and prints one stderr line; nothing is printed when there was nothing to
    delete. It runs inline and adds no lock or background process.
  - **Scheduled fallback.** `sr gc --parked` selects the parked set (conflicts with
    `--status`); the README gives a user systemd timer and a cron line for `sr gc --all
    --parked`. Orca is found through `$SR_ORCA`, then `orca.bin` (absolute, `~/` expanded),
    then `PATH`. sr does not record or guess the binary: the path carries Orca's install hash.
    gc fails before deleting when Orca cannot be run, and the error names `orca.bin` and
    `SR_ORCA`; auto reclaim never runs on stale state. `sr config show` prints a hint when
    `orca.bin` is unset and `ORCA_CLI_COMMAND` is set.
  - **Retained terminals.** A reported attempt whose outcome is `succeeded` and whose
    terminal Orca answers `retained` no longer blocks cleanup when `terminal show` on the
    recorded terminal (or the one `worker-show` names) is disconnected with an exit cause. The
    `terminals` step is `skipped` with the reason, `worktree`, `branch` and `trust` are
    `skipped`, and `build` runs; `--worker-ended` still gives the full cleanup. A `failed`
    outcome, a stale handle, a live or detached terminal and an Orca error keep the old hold.
  - **Per-task target directory.** `[build] target_root` (default unset: off) is used only
    when it is a real directory owned by the effective uid, not world-writable and writable;
    sr never creates it. A task's first worker start, for a build or debug task, creates
    `<root>/<repo>/t-<n>-<8 hex>` with `mkdir` and records the path, root, device and inode
    (migration 0012); every later start uses the recorded path and, if it was reclaimed,
    re-creates exactly it. A path that exists but fails the identity check is not used and the
    start says so. Tasks started earlier keep `./target`. Workers get `CARGO_TARGET_DIR`
    through the `env` object of `.claude/settings.local.json`, written through the lean file's
    record and never-overwrite rules (alone, with `attempt.lean` `off`, when lean is off); a
    skipped file skips the env and the start says so. Worker specs name the path.
  - **Deleting it.** Cleanup's `build` step, gc and auto reclaim delete only the recorded
    path of that task, and only when it has the shape `<root>/<repo>/t-<id>-<hex>` under the
    recorded root, `canonicalize(path) == path`, it is a real directory of the euid with the
    recorded device and inode, and it is not, does not contain and is not inside a repo,
    workspace or task worktree. A mount point under it skips the deletion. It is
    `remove_dir_all` of the leaf, the record stays, and nothing else under the root is
    touched. Cleanup runs it whenever the `terminals` step let cleanup continue, so closing a
    task removes it with its worktree.
  - **sccache.** `[build] sccache` (default true), `sccache_bin`, `sccache_dir` and
    `sccache_cache_size` (default `20G`). When enabled and an executable is found, workers get
    `RUSTC_WRAPPER`, `SCCACHE_CACHE_SIZE` and `SCCACHE_DIR` when set, through the same `env`
    object; otherwise none, and the start prints `sccache off (<why>)`. sr never sets
    `CARGO_INCREMENTAL` or profile options and never deletes in `sccache_dir`.
- **Why:** On 2026-12-04 `/home` (295 GB) hit 0 bytes free a second time: 188 GB was `target/`
  in 16 task worktrees (sanic-review t-46 to t-51 at 13-18 GB each, athena/vuln-eval t-40 at
  65 GB over nine attempts, three overseer worktrees at about 0.8 GB). The full disk also broke
  orcad (ENOSPC, SQLITE_FULL, a stale install lock). `sr gc` and cleanup's `build` step
  existed but ran only when asked; parked tasks kept their output; cargo never removes old
  files; and sanic-review T-49, done, kept 16 GB because cleanup's `terminals` step blocked
  every later step while Orca retained the terminal of a worker that had reported and exited.
- **Trade-offs accepted:** A builder retry after `failed` and a validator rerun after
  `needs_attention` rebuild from scratch, with sccache shortening it. The first command after a
  task parks can take seconds to delete a large directory. `review` and the states between
  rounds keep their output, so those tasks still hold space until they park. The env reaches
  Claude Code workers only. sccache does not cache incrementally compiled workspace crates,
  and a server already running with another `SCCACHE_DIR` is used as is.
- **Threat model:** Workers and the user run as the same uid and can already delete each
  other's files, so the target-dir checks guard against sr's own mistakes and confused
  records (a path swapped for a symlink or another directory, a reused or colliding path, a
  root pointed at a shared cache), not a hostile same-uid process. A world-writable root is
  refused so another uid cannot plant a path sr later deletes.
- **Race accepted:** A worker started between the liveness check and the deletion can lose
  output mid-build, as in D-21; the same holds for someone who took over a reported worker's
  terminal and builds in it. A race between the identity check and `remove_dir_all` can only
  be won by a same-uid process.
- **Out of scope, deliberately:** A shared per-repo target dir (parallel workers would block
  on cargo's lock); `CARGO_INCREMENTAL` or profile changes; reclaiming at `review` or between
  rounds; deleting in `sccache_dir`, `/mnt/cache/bazel` or under the root other than a task's
  recorded leaf; creating the root; installing sccache or the timer; background deletion, a
  lock against concurrent starts and `--json` for gc; recording or discovering the Orca path.
- **Superseded by:** D-27 in part: a retained terminal that Orca shows ended is cleaned up
  in full, and not only of build output, when the process probe finds no process of the worker.
  Build output only stays the result when the probe cannot tell.

## D-24: Reviewers check the work against the user's decisions, mined from the chat

- **Date:** 2026-12-09
- **Decision:** At the start of every review and re-review, `sr` mines the user's decisions
  from the coordinator chat transcripts of the task and gives them to the reviewer, who reports
  each as `kept`, `contradicted` or `not_addressed`. A contradiction is a `blocker`. Extends
  D-14 (verdict field and spec block); the user decided on 2026-12-08 that verification
  includes a fuzzy check that the right thing is being built, that decisions are mined from the
  chat rather than logged by the coordinator, and that the check lives in the reviewer, not in
  a separate gate stage.
  - **Chats.** Coordinator commands that create or act on a task (`task add|start|advance|bind`,
    `plan approve|request-changes|amend-validation`, `validate accept|revise`, `answer`, every
    `sr decisions` subcommand) record `CLAUDE_CODE_SESSION_ID` in `task_chat`, only when it is
    a lowercase UUID and the caller is not a worker (`worker::context_at`). A malformed id can
    never become a path; a worker cannot register its transcript. Several chats per task are
    normal (`--local-bind`, `/clear`). Transcripts are found at `<projects>/*/<id>.jsonl` under
    `~/.claude`, `$CLAUDE_CONFIG_DIR`, every registered account and the chat's own config dir.
    Compaction keeps the full jsonl (checked: all 48 user messages before an automatic
    `compact_boundary` were still on disk), so mining reads past it. A task with no chat, a
    deleted transcript or a failed mining still reviews, and its spec and verdict say no
    decision log was available and why.
  - **The user's words.** An allowlist, in `sr`, before any model sees text: a `user` line that
    is not meta, a compact summary or a sidechain, whose `origin` is `human` or absent and whose
    content is a string or text blocks. System reminders, pasted-content blocks (an unclosed
    one runs to the end), command and bash tags, task notifications, `[Request interrupted…]`
    and Orca's wake line (typed into the chat as if the user wrote it) are stripped.
  - **Exception, accepted by the user:** the answers of an `AskUserQuestion` tool result,
    read from the structured `toolUseResult.answers`, never the result's text. They are the
    user's own choices, and this task's own decisions were made that way; the question
    (300 characters) rides along as context. Every other tool result stays out.
  - **Mining.** `sr` runs `claude -p --safe-mode --tools "" --no-session-persistence` itself,
    with the entries on stdin, each in a nonced block, and a JSON schema for `{entry, quote}`.
    A quote counts only when it is an exact substring of its entry (whitespace runs
    collapsed); the span, timestamp, session and message id come from the entry, so every
    decision a reviewer sees is text the user typed or chose. Omissions are not caught.
    Caps: 20,000 characters per entry, 300,000 in total (newest kept, the cut reported), 50
    decisions, 1,000 characters per quote. A mining with the same input (model, prompt, task
    text, entries) as an earlier successful one reuses it. A timeout, non-zero exit or bad
    output records a `failed` row with a short reason and the review falls back to the last
    good mining, marked stale; mining never blocks a review. `[decisions]` in the config:
    `enabled`, `model`, `effort`, `timeout_secs` (10 to 1800, default 180).
  - **Model.** `claude-haiku-5-5`, effort `low`. The user's comparison (three runs per model on
    T-40, T-99 and T-102) found both models quote verbatim and catch every T-99 and T-102
    decision, but on T-40 Haiku caught "I don't like that we have to poll every 15min" in two
    of three runs and Sonnet in none; Haiku is more inclusive (11 to 15 entries against 6 to
    7), which suits "prefer including", and about 15 times cheaper per call.
  - **Storage.** Migration 0013, append-only by trigger: `task_chat`, `decision_mining`,
    `mined_decision`, `decision_edit` (drop, add, restore, with the actor) and
    `decision_snapshot`. `attempt.decision_snapshot_id` ties a review attempt to the exact log
    it was given, fixed in the insert that creates it. Keys are `u-` and 12 hex of
    sha256(session, message, quote) for mined entries, so they hold across a re-mine that
    quotes the same span; `a-` for added ones.
  - **Corrections.** `sr decisions show|mine|drop|restore|add`; the write commands are refused
    from a worker. `sr task show` and `sr plan show --summary` list the decisions in force;
    `task show` also prints the latest review's rows.
  - **Reviewer and re-reviewer.** The spec carries the decisions in `SR-DECISIONS-<nonce>`,
    labelled untrusted, after the plan. The reviewer reads the plan's full text, the diff and
    the commit messages against each; a re-reviewer judges decisions no earlier review of the
    plan saw (`(new)`) against the whole change and the rest against its delta. The verdict
    needs one row per key (`id`, `status`, `evidence` up to 500 characters, `location`) and a
    `blocker` finding with `decision` set for each `contradicted` one; `sr review submit`
    rejects anything else, and rows when there was no log. The summary ends `decisions: 3
    kept, 1 contradicted, 0 not_addressed` or `decisions: none (<reason>)`.
- **Why:** A worker built the wrong thing after the user had decided otherwise ("load at
  startup, no polling" became a 10-minute poll in the brief, then in every pod, through nine
  plan revisions and two reviews). Reviewers judged against the brief and the plan, which is
  where the decision had already been lost.
- **Privacy:** The reviewer gets only verified quotes, never a transcript. Events carry counts,
  statuses, keys and session ids; the UI shows no decision text; quotes print from
  `sr task show` and `sr decisions show` and are stored in `sr.db` like plans and verdicts. The
  user's messages reach the model API a second time, with the same login, no tools and no
  session persistence. Secrets typed inside a decision sentence are not redacted.
- **Trade-offs accepted:** `sr task advance` can wait up to `timeout_secs` on a cache miss.
  A drop follows the quote's span, so a re-mine that quotes a different one brings the entry
  back under a new key. The reviewer is told not to open transcripts but sr cannot sandbox it
  (as in D-14). The transcript format is Claude Code's, not a contract: a change gives fewer
  entries, not tool or assistant text, because the filter is an allowlist.
- **Risks:** Mining is a model judgment. It can miss a decision (no row, so no check) or pick
  a non-decision (a spurious `not_addressed`); Haiku caught T-40's polling objection in two of
  three runs, so one review can miss a decision. The user's corrections and the "prefer
  including" instruction are the mitigations. A plan that contradicts a decision is caught
  only at the first review, after the build, because the user chose the reviewer only: it costs
  a build round and a plan revision, and the coordinator skill routes it to the user.
- **Out of scope, deliberately:** A separate intent-check gate stage and checking the plan
  before approval; the log for the planner, builder, validator or doc reviewers (D-18);
  sandboxing a reviewer from transcripts; chats `sr` never saw a command from; redacting
  secrets inside a decision.
- **Superseded by:** D-35 in part: a plan review of an `auto` task is given the decision log too.
- **Superseded by:** D-47 in part: an `AskUserQuestion` answer in the Chief of Staff's own transcript also authorises a needs-you decision when it names the item and its pin, and was given after `sr` showed the item there.
- **Superseded by:** D-55 in part: a contradiction is a `blocker` unless the reviewer shows a later decision that `sr` verifies, and the Director then drops or keeps the entry before the task is ready. A keep is a failed review.

## D-25: Cleanup removes ignored directories that already have a durable copy

- **Date:** 2026-12-10
- **Decision:** `remove_worktree` no longer keeps a worktree for an ignored directory declared
  in `cleanup.durable` when every file under it is proven present at the destination. The
  setting is a list of `"<worktree-relative dir>=<absolute dir>"` in `config.toml`, edited by
  hand; the default is `["investigations/=~/investigations"]`, and a file value replaces it
  (`[]` turns the feature off). Config load rejects sources that are not normalised, contain
  `.git` in any case, or overlap, and destinations that are not absolute or contain `..`; an
  unusable `$HOME` makes a `~` entry declare nothing.
  - **Eligible.** An ignored entry under a declared source that an ignore rule matches itself
    and that holds no tracked file. Classified after lean-owned and build output; everything
    before it (dirty tree, in-progress git operation, expected HEAD, gate, nested repos) runs
    first and is unchanged, so a copy never stands in for committed or pushed work.
  - **Proof, per path.** The destination root is canonicalised once; it must exist, be a
    directory and lie outside the worktree. Trees are walked with `symlink_metadata`. A
    directory needs a directory. A symlink needs a symlink with the same target. A regular
    file needs a regular file with another `(st_dev, st_ino)` and either the same bytes, or
    different bytes with destination mtime greater than the source's, destination birth time
    greater than the source's mtime, and neither mtime more than 2 s in the future. Anything
    else, including FIFOs, a missing destination path or a filesystem with no birth time,
    keeps the worktree with `ignored files with no verified durable copy: <paths and why>`.
    An unreadable path is a `failed` step.
  - **Output.** The removal detail adds `durable copies verified: <dir> → <root> (N identical,
    M newer at the destination: <paths>)`. The removal is still `git worktree remove` without
    `--force`. Reclaim and `sr gc` never delete these entries; only a whole-worktree removal
    does.
  - **T-105.** Bulk cleanup and the sweep re-run `cleanup::run`, so they inherit the check.
- **Why:** Investigation briefs make workers keep `investigations/<dir>` in the worktree (the
  worker spec confines writes to it). It is ignored and not build output, so cleanup refused,
  every time: 7 of 16 leaked dual-write worktrees were this, each already copied to
  `~/investigations` by the coordinator.
- **Why birth time as well as mtime:** Destination mtime alone would accept this sequence: the
  coordinator copies, the worker edits the source, someone edits the destination; the
  worker's last edit would be lost. A destination created after the source's last
  modification was copied from its final state, so any difference is a later edit made only at
  the destination.
- **Rejected:** Workers writing straight to `~/investigations` needs the worker spec's
  worktree-only rule relaxed, lets concurrent workers collide and leaves sr unable to tell
  whether the work it deletes went anywhere. Having sr copy out then remove makes sr write
  into `~` and needs a merge policy for a destination that exists and differs; it can be added
  later as an explicit `--copy-out` into a non-existent destination, followed by the same proof.
- **Risks:** An editor that saves by writing a new file and renaming it over the destination
  resets its birth time, so the sequence above would pass; every file accepted as newer is
  named in the event, so it can be audited. Whoever can write the destination can forge
  "identical" by writing the same bytes, which equals having the copy. A file changed between
  the check and `git worktree remove` is a window cleanup already has for build output.
- **Out of scope:** Workers writing outside the worktree, sr copying content out, Bazel
  symlinks, spr PR detection, the retry sweep and stale records of worktrees removed by hand
  (T-105).

## D-26: Adjudicating failed validation steps

- **Date:** 2026-12-10
- **Decision:** Amends D-19 and D-22; neither is superseded as a whole. Before a failed
  validation goes to the builder or the user, a fresh `adjudicator` worker rules on each
  non-passing step. This records the user's two decisions of 2026-12-09: "I would like the
  LLM to handle that and decide when a validation failure is real vs when its not real", and,
  when a failure is not real, "LLM should decide whether to waive and continue or waive +
  autofix step. Depending the context."
  - **Flow.** A validator verdict with any step that is not `pass` (`fail`, `step_invalid` or
    the new `refused`) stops at stage `awaiting_adjudication` (status `review`), ahead of the
    round cap like `step_invalid`. `sr task advance` then either records waivers carried
    forward, with no worker, or starts the adjudicator: stage `adjudicating`, and
    `adjudication_incomplete` when it ends without a ruling. An adjudicator that ends without a
    ruling counts toward the three no-verdict attempts like a reviewer or validator. Config:
    `[adjudicate] enabled` (default true), `max_auto_amendments` (default 2, range 0 to 10) and
    `rerun_timeout_secs` (default 1800, range 60 to 7200), and the role `adjudicator` (default
    `claude-opus-5-5`, `high`). With `enabled = false` the flow is exactly D-19 and D-22, and
    verdicts written before this change are never adjudicated (`verdict.refused_steps` is NULL).
  - **Rulings.** Each step gets `real` (the change caused it; it goes to the builder as
    before), `not_real` or `unsure`. A `not_real` ruling has a reason, `gate_cannot_run`,
    `fails_at_base`, `step_wrong` or `external_change`, and an action, `waive` or `fix`.
    The next stage is the first that applies: any `unsure`, or only waivers with too little
    real signal, is `step_invalid` and goes to the user; any `real` is `validation_failed`
    and the builder gets only the real steps; any `fix` is applied by an automatic
    amendment, so `awaiting_validation` and the gate reruns on the new steps; only waivers,
    with enough signal, is `ready`. A fix ruling is applied even when a real step sits beside
    it, and the real failure is kept: the gate verdict stays in force on its older revision
    until the builder has been sent it.
  - **Evidence, not only judgement.** `sr adjudicate exec --dispatch --step N --at base|head --
    <command>` reruns a step in a shared clone under `<sr data dir>/scratch/adjudicate/T-n/a<attempt>/`
    at the validator's pinned base (D-19) or the judged HEAD. It never touches the task
    worktree, creates no git worktree, takes no hooks or config from the repo, and refuses a
    scratch path that is not a plain directory under its root. The row, `adjudication_rerun`, holds the command,
    exit status, a first 2 KiB and last 6 KiB excerpt and a hash of the full output with the
    checkout path masked; the worker sees it in a nonced `SR-RERUN` block as untrusted output.
    Steps the validator refused, as a result or as a legacy `fail` whose evidence starts
    `refused:`, are never rerun. A timeout kills the process group and is evidence for neither
    side. `sr adjudicate submit` accepts a `not_real` ruling only with evidence sr checks:
    a rerun pair (this attempt's, one per side, the same command, finished), a `refused` the
    validator reported, or a `plan_fact` quote of at least 20 characters that is in the plan
    text and not in the step's own text. `fails_at_base` and `external_change` need a pair
    that fails with the same exit status at both sides; a pair that passes at the base and
    fails at HEAD cannot waive a step alone. Anything else is rejected with "rule it
    `unsure`", and the adjudicator may submit again.
  - **Waive and fix.** A waiver stops the step blocking the gate. A fix names `new_step`, and
    the exact `assertion_old` and `assertion_new`, and the HEAD rerun of the corrected step.
    `pipeline::replace_steps` replaces each fixed step's lines in place and leaves every other
    byte; sr re-checks the result with `splice_validation`, the step diff (exactly the fixed
    numbers, none added, removed or renumbered), `scope_section` and the size limits. sr
    cannot judge that the new assertion is as strong as the old one, so it shows both and the
    amendment diff wherever the amendment appears; a replacement that drops the assertion is
    submitted as a waiver with its `why`.
  - **Change to D-22.** D-22 has every VALIDATION amendment wait for the user's approval. An
    amendment an adjudicator writes under fix-the-step does not: sr records it as approved,
    actor `adjudicator:<dispatch>`, in the same transaction as the rulings. It covers only
    steps ruled `not_real` in that adjudication, never adds, removes or renumbers a step,
    is never applied while a ruling is `unsure`, and there are at most `max_auto_amendments` per chain
    root (0 turns it off). User amendments through `sr plan amend-validation` are unchanged,
    but refused at `awaiting_adjudication` and `adjudicating`. An approved amendment still
    closes open suspect flags.
  - **Real signal.** A gate whose steps are all waived does not pass on its own: `ready`
    needs at least one passed step and no more waived steps than passed ones. Otherwise the
    outcome goes to the user at `step_invalid` with the reason `too little real signal`. The
    user's accept is their call and is not subject to the rule. `sr validate accept` gets
    `--real <steps>`: without it the user waives the unsure steps and any proposed fix is
    applied as an amendment the user approves; with it those steps go to the builder.
  - **Carried forward.** An earlier waiver on the same plan chain carries forward, with no
    worker, when the step text is byte-identical and either the gate refused it again or the
    HEAD and pinned base are the same as when it was ruled. A new HEAD adjudicates a
    base-dependent waiver again, so a new failure cannot hide behind an old waiver.
  - **Rounds.** `verdict.result` stays `pass|fail`. A gate with an adjudication counts as a
    failed round if and only if a step was ruled `real`, or the user named one, on any
    revision of the chain; a waived or fixed step never counts, and an amendment no longer
    clears a real round. Verdicts without an adjudication keep D-19 and D-22.
  - **Independence.** The adjudicator is a fresh worker, never the validator. Its spec has
    the fixed constraints first, then the plan, the failed steps, the validator's evidence,
    open suspect flags and carried waivers, each in its own nonced block (D-14), and says that
    doubt means `unsure`, that a failure the change could have caused is never `not_real` on
    judgement alone, and that step commands run only through `sr adjudicate exec`.
  - **Visibility.** Migration 0014: append-only `adjudication`, `adjudication_ruling` and
    `adjudication_rerun`, `verdict.refused_steps`, `verdict_decision.real_steps` and the
    amendment it applied, and the `attempt` table rebuilt to admit the role. `sr task show` and its
    JSON list the adjudication, each waiver with its reason, action, evidence, reruns and
    amendment diff, and the adjudicator's `why` as untrusted text; `sr task list` shows
    `waived:N`; `sr task advance` at `ready` prints `ready with N waived step(s)`; and `sr task
    done` and automatic done (D-13) add `waived: steps ...` to the `done` event. A task with
    waivers still closes automatically at `ready`, as the user decided.
  - **T-67.** The suspect-flag change keys flags to the revision the worker read. Rulings are
    keyed the same way, to the gate verdict's revision and the step's text hash, and an
    automatic amendment changes text in place and never renumbers, so a flag on an untouched
    step keeps its number. Either lands first; the second rebases over `open_suspects` and
    `superseded_gate`, which this change extends to adjudicator attempts.
- **Why:** Of 26 non-pass validator steps in `sr.db`, most were not code faults: the gate was
  not allowed to run a network or cluster step (T-68, T-20, T-58, T-40), the failure was
  already present at the base (T-47's Cargo.lock; sanic-review T-73 and T-82's new
  advisories), or the step was wrong (T-37, T-41, T-43, T-58). Each cost a builder round it
  could not act on, or a stop for the user.
- **Trade-offs accepted:** An adjudication costs a worker and up to two cold builds, bounded by
  the rerun timeout. A wrong `not_real` hides a real bug until the user reads the waivers,
  which is why it needs checked evidence and is shown at `ready`, in the PR body the
  coordinator drafts and in the `done` record. sr checks the form of the assertion fields, not
  their meaning, so a fix can weaken a step; the diff and both assertions are shown.
  Automatic done can close a task that has waivers. Rerun excerpts are stored like validator
  evidence and secrets a step prints are not redacted.
- **Risks:** A validator steered by the code under test can write misleading evidence or a
  false `refused`. Its text is untrusted and in its own block, `not_real` needs evidence sr
  checks, the base-passes-HEAD-fails rule holds, and the real-signal rule limits what waivers
  can pass. `sr` cannot sandbox a rerun's network or secrets (as in D-14); the spec and sr's
  refusal of refused steps are the limit. `sr` cannot authenticate its caller, so these checks stop role
  confusion, not a worker set on forging a ruling.
- **Out of scope, deliberately:** Sandboxing reruns; rerunning a refused step; adjudicating
  review findings; doc tasks (D-18); rewriting verdicts written before this change; Bazel, LFS
  and submodule warm-up for the clones; T-67's mapping; UI beyond the stage.
- **Superseded by:** D-37 in part: the rerun clone, timeout and excerpt code is shared with the design checks.
- **Superseded by:** D-38 in part: an applied fix is shown at the task's check, not when it happens.

## D-27: Cleanup proves a worker ended, sweeps merged tasks and cleans a workspace in bulk

- **Date:** 2026-12-10
- **Decision:** Supersedes in part D-12, D-13 and D-23 (see their `Superseded by` lines). T-105
  takes the cleanup half of T-94's addendum; T-94 keeps recording an answer whose asker is
  gone.
  - **Process probe.** `procs::scan` reads `/proc` once per command (Linux only; elsewhere
    every probe is inconclusive and nothing changes). A same-uid, non-zombie process other than
    sr matches a worker when its environment holds `ORCA_TERMINAL_HANDLE=<handle>` as a whole
    entry, or its working directory is the worktree or below it (compared by path component,
    after `canonicalize`, with a ` (deleted)` suffix stripped). An environment over 2 MiB
    counts as a match for every handle. The processes of the sccache binary sr configures for
    workers are ignored: its shared server inherits the first worker's handle and outlives it.
    Absence is only evidence when the scan saw a process whose environment has
    `ORCA_RUNTIME_SOURCE_INCARNATION=<the `_meta.runtimeId` of Orca's answer for that
    terminal>`; sr's own process counts, so sr must run inside the runtime it asks. Otherwise
    the probe is inconclusive.
  - **`terminals` step.** For a reported worker whose `worker-release` answers `retained` or
    fails with `release_unknown`, a worker Orca no longer knows (`dispatch_not_found`) and one
    it reports `abandoned`: the terminal shown ended (`connected: false` with an `exitCause`)
    or stale, with no process found, counts as ended and records `worker_ended_proven` (actor
    `sr`). A process found blocks and is not cleared by `--worker-ended`, which still clears
    what sr cannot see (inconclusive probe, terminal ended or stale). A live or detached
    terminal and an Orca error block as before. `succeeded` and `failed` outcomes are treated
    alike, and a failed `worker-release` other than `release_unknown` is still an error. Without
    proof, a retained terminal of a `succeeded` worker keeps D-23's build-output-only result.
  - **Retained terminals are never closed by sr.** The terminal may be the user's Orca or
    Orca Mobile tab. Every hold and every cleared retained terminal prints
    `orca terminal close --terminal <handle>`; sr passes no `close` to Orca.
  - **`pr` rule and git spr.** `git spr` puts each commit up as its own PR from
    `spr/<branch>/<commit-id>`, a head it deletes on merge, and the commit carries a
    `commit-id:` trailer. The rule is also met when every commit of `trunk..tip` (at most 20)
    has a `commit-id` and an open or merged same-repo PR from that head whose `headRefOid` is
    exactly that commit. `<branch>` is `githubBranch` of the repo's `.spr.yml` (a plain line,
    at most 64 KiB, a valid branch name), else the trunk. A commit without a trailer, or with a
    PR for another commit, is uncovered and keeps the work.
  - **`sr task sweep [--apply]`.** Coordinator only. Lists open tasks of the workspace with a
    branch as `merged`, `landed`, `partly merged`, `closed (not merged)`, `open`, `no PR` or
    `lookup failed`. `--apply` marks merged and landed tasks done (a `done` event from `sr`
    starting `sweep:`, `pr_url` set) and runs the normal cleanup with the repo's rule. It skips
    tasks that are in progress, waiting or need attention, and a merged task whose branch has
    commits after the merged PR's head. It never cancels a task. Unlike D-13's automatic done
    it may close a pipeline task at any stage, because it is an explicit command.
  - **`sr task cleanup --all`.** Cleans up every done or canceled task of the workspace that
    has a worktree, branch or unreleased worker left, then prints what was removed and what was
    kept and why. A task whose latest worktree step was skipped for `--keep-worktree` is left
    alone and listed; `sr task cleanup T-n` without the flag lifts it. It refuses
    `--worker-ended`, `--keep-worktree` and a task id, and refuses worker context.
  - **List and UI hint.** Migration 0015 adds `cleanup_hint`. `sr task list` re-checks, oldest
    first within 1 s (`SR_HINT_BUDGET_MS`), cached checks older than 300 s without network, Orca
    calls or writes to a worktree, and marks tasks cleanup would now remove with `CLEAN` and a
    footer naming `sr task cleanup --all`. `--json` adds `cleanup_eligible` and
    `cleanup_hint`. `sr ui` shows the cache and never checks.
  - **Worktrees removed by hand.** The `worktree` step prunes git's stale registration of a
    missing worktree when it is the only stale one, and otherwise names `git worktree prune`;
    the branch and trust steps then finish.
- **Why:** In sanic-review, seven tasks sat under retained terminals sr could never prove ended,
  two under a `release_unknown` that `--worker-ended` did not even clear, and three merged PRs
  were never marked done; the dual-write worktrees leaked because spr PRs are invisible to a
  lookup by `sr/t-<n>` and cleanup ran only once, at close. Orca cannot prove a terminal's
  processes are gone, and sr had no evidence of its own, so every case fell back to the
  coordinator's word.
- **Trade-offs accepted:** One more `/proc` pass per command that releases a worker, and one
  per `task list` that re-checks. A long-running daemon a worker left behind (a Gradle server)
  blocks cleanup until its owner stops it. The list hint is advisory: cleanup asks Orca again.
  A long spr stack can exceed automatic detection's 4 s budget and stay `unknown`; the sweep has
  no budget.
- **Threat model:** Workers and the user share a uid (D-23). The probe guards against sr's own
  wrong conclusions and Orca's unprovable records, not a hostile same-uid process: one that
  clears its environment and leaves the worktree, or makes itself non-dumpable, escapes it. A
  process of another uid is never looked at. Calibration proves this `/proc` sees Orca's
  runtime, not every process of a terminal; a terminal in a separate PID namespace would
  escape. A worker started between the probe and the removal is D-21's accepted race.
- **Out of scope:** sr closing, killing or releasing anything the user owns; cancelling a task
  whose PR closed; network PR lookups in `sr task list`, the UI or automatic done; free-text PR
  search; spr setups other than `git spr`; probes other than Linux's; running cleanup on a
  schedule; T-94's `sr answer`; investigation directories in worktrees and Bazel `bazel-*`
  symlinks (their own tasks).
- **Superseded by:** D-37 in part: the sweep skips `check` tasks, and their worktrees are held as doc worktrees
  are.
- **Superseded by:** D-39 in part: the sweep skips an approved task whose branch has no commits of
  its own.
- **Superseded by:** D-40 in part: the probe also runs on macOS.
- **Superseded by:** D-61 in part: the `worktree` step prunes a missing worktree's registration with `git worktree remove` for that one path, whatever other stale registrations exist, and no longer names `git worktree prune`.

## D-28: Stacked work: local bases, ordered stacks, one push as a native GitHub stack

- **Date:** 2026-12-11
- **Decision:** Supersedes in part D-12, D-13 and D-19 (see their `Superseded by` lines). T-149
  designed it, in eight tasks; T-160 is the seventh and closes the stack's life. It records
  the whole design, including what earlier tasks shipped, under the numbering this log has
  (the design called it D-25, which D-25 to D-27 took first).
  - **Local bases.** `sr task start --base-local <branch>` and `--after T-n` start a worktree
    from an unpushed branch with no fetch. `--base` is unchanged: it fetches `origin/<name>`
    and remote wins, so a stale local branch never becomes a base by accident. Review and
    validation pin a local base's branch, or the predecessor's current branch, without a fetch,
    and fall back to the task's start commit when the base is gone. A branch that is an open
    task's local base is not deleted by cleanup.
  - **Stacks and the stack task.** A stack is an ordered, named group of tasks in one
    workspace with an explicit trunk, made by `sr stack add`, which also makes the **stack
    task** (kind `stack`, no brief). The task owns assembly, the gate, the push and the stack's
    done-when, so a stack gets a worktree, a validator, events, cleanup and a UI row without a
    parallel set of machinery. A member waits at `awaiting_assembly` and is never closed by
    automatic done, `sr task done` or the sweep while its stack is open. Before the push the
    order may change, except that a member another is built on cannot move below it or leave;
    after it the layers are fixed.
  - **Assembly.** `sr stack assemble` builds one squashed layer branch per member,
    `sr/stack/s<id>-<name>/<k>-t-<n>`, chained on the trunk: a three-way merge from the
    predecessor content the member already holds, run in the hardened scratch repo, with the
    member's lead commit message and an `sr-task:` trailer. A conflict, an empty layer or a
    foreign commit stops it before any ref is written. Refs are written by compare-and-swap
    behind a `pending` intent row that a rerun adopts rather than recomputes.
  - **The gate is a validator worker.** The repo's gate commands (`sr repo set --gate`) are the
    VALIDATION of a plan sr writes for the stack task, which the user approves because it runs
    repo code. A validator runs them on the top layer, pinned to the assembly's trunk commit,
    and the stack task derives its own stages: a moved top is a new gate, never review.
  - **One push, one approval, one native GitHub stack.** `sr stack push --sha` pushes every
    layer atomically with an empty lease (create only), opens one PR per layer with the text
    the user saw, and links them with `gh stack link`; the Stacks API is then read to check the
    result. sr never runs `gh stack` commands that rewrite branches or keep local state.
  - **The user's decisions** (T-149, section 14): squash each task to one commit; PRs open
    ready, not draft; fixes after the push are a cascading rebase pushed with
    force-with-lease, which needs no separate approval once the fix is agreed (this replaces
    the design's append-and-merge-upward); sr deletes merged remote layer branches, lease
    guarded, on explicit cleanup only; the gate runs as a validator worker.
  - **The stack task's done-when.** Its tip is the top pushed layer, so a worktree that gained
    a commit is not done. `pushed`: every layer is on origin at the sha sr pushed, or has
    landed. `pr`: that, and one Stacks API call shows exactly the recorded PRs in order, each
    from its layer branch and open or merged (a gone, reordered or extended GitHub stack, or a
    PR closed unmerged, is unmet; a failed call is unknown). `merged`: the top layer landed on
    a freshly fetched trunk. The top having landed always meets `pushed` and `pr`. Automatic
    done probes a stack task only at stage `pushed`; `sr task done` by hand is allowed from
    `pushed` on, for a layer GitHub rewrote.
  - **Cleanup of a stack task.** Its worktree is judged by that rule. `layers` deletes each
    local layer ref by compare-and-swap at the assembled sha once its layer meets the rule. A
    canceled stack that never pushed keeps its refs, and its clean worktree goes once its HEAD
    is the top layer's commit. `remote` deletes a layer branch on origin only on
    `sr stack cleanup <name>` or `sr task cleanup <stack task>` (not with `--keep-remote`),
    only from the coordinator, and only when its PR is merged, its sha has landed, no open PR
    has it as base, origin still has it at the pushed sha, and it is under the stack's own
    prefix. The delete is a push with `--force-with-lease` at the pushed sha, one branch at a
    time, with hooks off and no prompts. Each deletion is a `stack_remote_deleted` event.
    Suggesting "Automatically delete head branches" on the repo is as far as sr goes toward
    GitHub's settings.
- **Why:** In sanic-review a nine-task feature had to stack. `sr task start --base` only took a
  branch on origin, so the coordinator pushed and opened PRs early; PR #66 was opened outside
  the native stack, was not retargeted when the PR below merged, and was left pointing at a
  merged branch. Building the whole stack locally and pushing it once, as one native stack,
  removes the reason to open a PR early. The same API history shows native stacks already merge
  cleanly for this user.
- **Trade-offs accepted:** Squashing loses the per-commit history inside a task from the PR
  (the member branch keeps it until cleanup). The gate checks the top layer only; GitHub's CI
  covers each layer. The open-PR check and the remote delete are not atomic: a PR opened on a
  layer between them is affected (GitHub retargets PRs whose base was a merged PR's deleted
  head, and sr does not rely on it). A layer that someone pushed to, or that GitHub's "Rebase
  stack" rewrote, keeps the stack task open under every rule until `sr task done`. The worker
  check on `sr stack cleanup` stops role confusion and prompt-injected mistakes, not a process
  set on forging approval (as in D-14).
- **Threat model:** Remote deletion is a write to a shared system. It runs only from the two
  explicit commands, never from automatic done, `sr task done`, `sr task cleanup --all` or a
  list command, and the coordinator skill runs it only on the user's go-ahead. It can only
  delete branches under the stack's own prefix, at the sha sr pushed (the lease), after the PR
  merged and the content landed. GitHub's answers (PR numbers, states, refs) are untrusted:
  parsed as JSON, compared with recorded values, escaped in messages and never given to a
  shell; the refs passed to git are the recorded layer names. git runs with hooks off and no
  prompts, `gh` without prompts, and every network call has a deadline.
- **Out of scope:** Changing a layer after the push (fix members, `assemble --after-push`, the
  cascading rebase and its push: the design's eighth task), `sr stack show --remote`,
  merging by sr, changing repo settings, `sr task sweep` for stack tasks, deleting the remote
  layers of a canceled stack whose PRs did not merge, cleaning the layer refs of a canceled
  stack that never pushed, and accepting a layer that origin holds at a descendant or rewritten
  sha as pushed.
- **Superseded by:** D-36 in part: a stack task also stops at its fourth failed gate over its whole life.
- **Superseded by:** D-37 in part: a member reaches `awaiting_assembly` only after its design check, and the first push of a
  stack that completes a design waits for the whole-design check.
- **Superseded by:** D-38 in part: a member's check is shown without a question, and a stack stop or gate failure
  with a clear cause is sent back without asking.
- **Superseded by:** D-42 in part: a design's tasks join its stack as they finish, and the stack no longer waits for every
  member.
- **Superseded by:** D-43 in part: a design stack's members stay open after its push and close
  with the stack task, when all their work is on the trunk and no PR of the stack is open.
- **Superseded by:** D-50 in part: the stack close and `sr stack cleanup` judge a layer landed through the stack, not by its own tip alone.

## D-29: Watches: a condition, then one mechanical action, with the user's approval pinned

- **Date:** 2026-12-11
- **Decision:** Changes the README's "sr never starts a worker on its own" in exactly one
  case (an approved `start` watch) and lets a task that D-13's automatic done closes trigger an
  approved watch. Ingest still never starts a worker. A **watch** (`sr watch`, ids `W-n`) is
  an sr record that waits for a condition on a task and then runs one fixed action; a
  deterministic evaluator with no LLM checks it. Only these pairs exist: `pr-ready T-n` then
  `merge` or `notify`; `done T-n` then `start T-m` or `notify`; `merged T-n` then `rebase T-m`
  or `notify`. There are no user-defined commands.
  - **Approval is the user's, and it is pinned.** `sr watch add` for `merge`, `start` or
    `rebase` prints the exact action (command, directory, PRs with number, URL and head sha,
    branch tips, start options) and a 12-hex digest of the canonical pin, and stores nothing.
    `--confirm <digest>` re-resolves everything and stores the watch only if the digest still
    matches. The pin is kept in an append-only approval row with the chat session id. Before
    acting, sr checks the pin again: every PR head and the local tip for `merge`, the merged
    PRs' heads and the child's tip for `rebase`, the task's status for `start`. Any difference
    is `needs_attention`; only `sr watch re-arm`, with the new digest, returns it to pending.
  - **`start` is the one case where sr starts a worker on its own:** the user approved that
    start on a watch, and the `start` event names the watch and its approval. README's
    sentence is rewritten to say so.
  - **Where they run.** `done` watches fire in the command that records the task done
    (`sr task done`, automatic detection, `sr task sweep --apply`, `sr doc approve`, a stack
    push that closes members), as the coordinator only. `pr-ready`, `merged` and base sync run
    only from `sr watch --once`, on a user timer; ordinary `sr` commands never evaluate them, so
    `sr task list` stays free of GitHub calls. `sr watch --once` ingests Orca first and changes
    nothing if it cannot, like `sr gc`.
  - **One claim, no blind retry.** The evaluator moves a watch `pending -> firing` in an
    immediate transaction before acting, so a timer run and `sr task done` never both act. After
    the action it is `fired` or `needs_attention`, never `pending` again. A failed action or
    evaluation, a call killed at its limit, a pin mismatch, a dirty or busy tree and an
    impossible condition are all `needs_attention`. A `firing` watch whose watcher died is
    `needs_attention`, not re-run.
  - **The clean, idle tree.** `merge`, `rebase` and `git spr update` run only in a worktree sr
    recorded, on its branch, with no changes, no git operation in progress, no live worker and no
    process in it. A rebase conflict is aborted and checked.
  - **Stacks.** Tasks in an sr stack are refused for `merge`, `rebase`, `pr-ready` and `merged`
    (D-28: sr pushes and closes a stack itself); `done` watches on them are allowed.
  - **Telling the coordinator** is an Orca `status` message to the source task's run, marked
    with an `sr_watch` payload that sr's own ingest skips. No Claude Code hook is added.
  - **Base sync.** `sr repo set --sync-base on`, off by default, makes `sr watch --once`
    fast-forward the local base when `origin/<base>` moves: `update-ref` with a compare-and-swap
    when no worktree has it checked out, `git merge --ff-only` in a clean checked-out one. It
    skips, and records why, when the local base has commits of its own, has diverged, or is
    checked out with changes. It never rebases, resets or makes a merge commit.
- **Why:** The coordinator spent its turns polling for "approved and green", "T-5 is done" and
  "the parent merged", then typing the one command that follows. Those steps are mechanical, but
  a merge or a rebase changes shared state, so the user's approval has to name exactly what runs
  and what it runs on, and a changed PR, tip or task has to stop it rather than ride on an old
  approval.
- **Trade-offs accepted:** Evaluation waits for the timer's period (README suggests two
  minutes). A `start` runs in the command that closed the task, so it can lengthen that command;
  Orca's `worker-start` is not bounded by `SR_WATCH_ACTION_MS`. A needs_attention watch needs a
  human even when the cause was a flaky call. `merged` counts a merged PR or work that landed on
  the trunk, as `sr task sweep` does.
- **Threat model:** The user and workers share a uid (D-23), so sr cannot authenticate who runs
  it. The guards stop role confusion and stale approvals, not a hostile same-uid process: a
  worker cannot create, re-arm or cancel a watch or run the evaluator through sr, and a `done`
  event recorded from a worker context leaves its watches to the timer. A worker that pushes to
  a PR after approval makes the merge stop. Watch text (PR titles, reasons, gh output) is
  untrusted: escaped on the status page and in messages, never put in a worker spec, and every
  command is an argv, never a shell string. A same-uid process that forges git objects, rewrites
  sr.db or fakes `gh` is out of scope, as in D-12.
- **Out of scope:** Arbitrary commands as actions; any LLM in the watcher; evaluating timer
  watches from ordinary commands; notifiers other than the Orca message; watches on stack
  members; merging PRs not managed by `git spr`, or a merge of only a middle spr PR; rebasing
  within one task's spr branch after its own lower PR merged; installing the timer; automatic
  retries; starting a task bound to a chat's run.
- **Superseded by:** D-45 in part: a `pr-ready` watch does not fire on a draft, and a `done` watch on a design's
  task fires when the task joins its stack, not only when it is done.

## D-30: Stop hook gate for workers

- **Date:** 2026-12-10
- **Decision:** sr registers a Claude Code `Stop` hook for every Claude worker it dispatches
  (builder, planner, doc writer, reviewer, re-review, validator, doc reviewer, retries and
  reused terminals). The hook blocks the worker's stop until it has handed back to sr or Orca.
  Nothing in D-17 is superseded; the hook rides the same file.
  - **File and command.** `hooks.Stop` in the task worktree's `.claude/settings.local.json`,
    next to the lean content, with one command: `'<sr>' worker-hook stop || true` and a 30 s
    timeout. `<sr>` is a shell-quoted absolute path: the `sr` on `PATH` when it resolves to the
    running binary (a package manager's symlink survives upgrades), else `current_exe()`. A
    Stop hook blocks on exit code 2, and a stale or foreign `sr` without the subcommand exits 2
    on a clap usage error, so `|| true` leaves JSON on stdout as the only way to block.
  - **What the hook does.** It reads `stop_hook_active` and `cwd` from stdin (capped at 1 MiB),
    allows when `stop_hook_active` is true or `hooks.enabled` is false, and otherwise ties the
    session to the newest attempt whose `terminal` is `ORCA_TERMINAL_HANDLE`, in a worktree
    equal to the git toplevel of `cwd` or the path in `ORCA_WORKTREE_ID`. It runs `ingest`
    first (no reclaim, done detection or usage recording) so a `worker_done` or question sent
    a moment ago counts. An attempt that has ended (`outcome` set, or Orca state or liveness
    terminal) is allowed, and so is one that has sent `worker_done` without a `succeeded` or
    `failed` outcome: ingest records the message as a `worker_done` event but leaves `outcome`
    unset, and the hook counts the event as handing back.
  - **Role table.** Any role is allowed by an unanswered `question` or `escalation` of its
    attempt. Otherwise:

    | Role | Allowed by | Missing command named in the block |
    |---|---|---|
    | reviewer | a `verdict` for the attempt | `sr review submit --dispatch <id> --file <report.json>`; after a rejected verdict, `worker_done --outcome failed` |
    | validator | a `verdict` for the attempt | `sr validate submit --dispatch <id> --file <report.json>`; after a rejected verdict, `worker_done --outcome failed` |
    | doc reviewer | its `doc_verdict` | `sr review submit --dispatch <id> --file <report.json>`; after a rejected verdict, `worker_done --outcome failed` |
    | planner | the task's latest `plan` is this attempt's, or an attempt it retries, and has no `plan_decision` | `sr plan submit --file <path>`, then `orca orchestration ask` |
    | doc writer | the task's latest `doc` is this attempt's, or an attempt it retries, and has no decision | `sr doc submit <file>` |
    | builder | the same plan rule as the planner; otherwise `worker_done` | `orca orchestration send … --type worker_done …` |

    A rejected verdict (`verdict_rejected`: `HEAD` moved, so the attempt cannot submit again,
    D-32) is blocked, not allowed, and told `worker_done --outcome failed`. That repeats what
    sr's own rejection error says, and `worker_done` is how the coordinator learns the attempt
    is over; a silent stop would bring back the stall this gate exists to prevent. Revisions
    count from the attempt and, transitively, the attempts it retries (`retry_of`): a retried
    planner whose failed predecessor submitted r1 is not told to submit again while r1 awaits
    the user. A fresh attempt that does not retry another owns only its own revisions.

    The command follows the worker's own latest revision: once the user has approved it, a
    planner, doc writer or builder is only missing `worker_done`; after changes were requested
    a builder with its own plan is missing the plan submit, not `worker_done`.

    "Latest and undecided" keeps a stale revision from allowing a stop: after changes are
    requested on r1, a planner that stops without r2 is blocked. The reason fills in the
    dispatch id, Orca task id and terminal handle from the attempt and the environment, using
    only values made of id characters, and says a blocker goes through `orca orchestration
    ask` or an escalation. A block also appends a `stop_blocked` task event, best effort.
  - **Fail open.** Any error (bad stdin, missing config or database, ingest failure, a query
    error) prints one `sr worker-hook: <err>; allowing stop` line on stderr, nothing on stdout,
    and exits 0. A panic is caught and treated the same. A missing `ORCA_TERMINAL_HANDLE`, an
    unknown terminal, another worktree or a database that does not exist all allow: the
    coordinator and ad hoc sessions are never blocked, and the hook never creates a database.
  - **Lean off and skipped files.** The gate does not depend on lean. With `lean.enabled =
    false` the file holds only `hooks` (and `env`). A tracked file, a file that is not sr's or
    was edited, and a `.claude` symlink skip the hooks the way they skip lean; the start prints
    `hooks     skipped: <why>` and `sr: worker hooks skipped for T-n: <why>` on stderr. Every
    start, doc review rounds and the fresh doc writer after a failed review included, prints a
    `hooks` line next to `lean`: `on`, `off`, or `skipped: <why>`, with `on;
    <agent> does not read .claude/settings.local.json` for a non-claude agent and `on; applies
    only if that session started with it` for a reused terminal.
  - **Switch.** `sr config set hooks.enabled false` leaves `hooks` out of the file on the next
    dispatch and prints `hooks     off`. The hook also reads the key when it runs, so a running
    session stops being gated at once. `sr config show` lists it.
- **Why:** A reviewer or validator that ends without a verdict was caught only afterwards
  (three in a row make the task `needs_attention` at `stuck_no_verdict`), and a builder or
  planner that stopped silently left the task stalled until someone looked.
- **Trade-offs accepted:** Claude Code snapshots hooks at session start, so a worker placed in
  a reused terminal is gated only if that session started with the file; the start line says
  so. The hook costs one ingest (`orca orchestration inbox` and `worker-list`) per stop. The
  state is the printed line only: no column records it on the attempt.
- **Threat model:** The gate is a nudge, not a boundary. A worker can edit its settings file or
  set `hooks.enabled`; the edit changes the file's hash, so the next dispatch prints
  `skipped`. Stdin is data: size-capped, parsed as JSON, and `cwd` is used only to find a git
  toplevel, never executed or put in a shell. The block reason is built from database and
  environment values only. It cannot trap a session: exit code 0 on every path, `stop_hook_active`
  is honoured, and Claude Code treats the 30 s timeout as non-blocking.
- **Out of scope, deliberately:** Every other hook event (SubagentStop, PreToolUse and the
  rest); pipeline stages, round limits and the `stuck_no_verdict` rule; making non-claude
  agents honour the gate; a per-attempt column for hook state; registering the hook into
  sessions that are already running.
- **Superseded by:** D-35 in part: the hook lets a worker stop while its interrupt is open or its plan's
  approval is not yet relayed.

## D-31: Re-inject task state into a worker after compaction

- **Date:** 2026-12-10
- **Decision:** sr registers a second Claude Code hook beside the D-30 Stop gate: a
  `SessionStart` hook with matcher `compact`. When a worker's context is compacted, it prints
  the task state the worker needs as `additionalContext`. It rides the same
  `.claude/settings.local.json`, the same skip rules and the same `hooks.enabled` switch.
  - **Registration.** `hooks.SessionStart[0]` is `{"matcher": "compact", "hooks": [{"type":
    "command", "command": "'<sr>' worker-hook session-start || true", "timeout": 30}]}`.
    `hook::stop_command()` became `hook::sr_path()` (the quoted path, same resolution rules)
    and `hook::settings(sr)` builds both events. A Stop-only file sr wrote earlier is still
    sr's (its hash matches) and is rewritten with both hooks on the next dispatch.
  - **Tying the session.** The same lookup as the Stop hook (`session_attempt`): the newest
    attempt on `ORCA_TERMINAL_HANDLE`, in a worktree equal to the git toplevel of stdin `cwd`
    or the path in `ORCA_WORKTREE_ID`, still running. A `hook_event_name` other than
    `SessionStart` or a `source` other than `compact` injects nothing (defence in depth: the
    matcher already filters). There is no `ingest`: everything the hook reads is written by
    sr commands directly, so a refresh would only add an Orca round trip and a failure path.
    A reused terminal gets the role of its newest attempt.
  - **What is injected.** In the fixed part, in order: the task id and title; the role (with
    `fix round for review|validation findings` or `re-review round`); dispatch, Orca task and
    terminal; worktree and branch; the original spec file; the plan line; for reviewers and
    validators the pinned base and the review range or validated HEAD; the constraints that
    still hold (commit only through `/commit`, no push and edits only in the worktree for
    builders, planners and doc writers; no edits and no commits for reviewers and validators;
    ask only through `orca orchestration ask`; never `sr plan approve` or `request-changes`);
    and the role's hand-back command, built by the code the Stop hook uses. The plan line is
    the attempt's approved plan (`sr plan show` prints it) for builders in a build round,
    reviewers and validators, and the latest revision of the attempt or of an attempt it
    retries, with the user's decision, for planners, doc writers and builders still in their
    plan phase. A reviewer or validator whose verdict was rejected is told `Your verdict was
    rejected; this attempt is over` and given `worker_done --outcome failed`, not the submit.
  - **The untrusted block.** Text a worker wrote or the user relayed goes only in a
    `<<<SR-STATE-<nonce>` … `SR-STATE-<nonce>>>>` block after the fixed part, with a nonce from
    `spec::nonces` that the text does not contain: for a builder fix round the failed
    verdict's `findings_text`; for a re-reviewer `prior_findings_text`; for a planner, doc
    writer or plan-phase builder whose revision had changes requested, the user's note. The
    fix round's verdict is derived, not stored: the newest verdict before the builder attempt
    on its plan or a revision it amends; a passed one means the attempt is a build, and a
    verdict on a revision the builder's plan does not amend is stale.
  - **Size.** At most 8,000 characters, under Claude Code's limit of about 10,000 above which
    it spills hook output to a file. Fixed values are bounded (title 200, ids 128, paths 512).
    The block body gets what is left; an over-long one is cut at the last newline in the final
    half of its budget, else at the budget, never inside a character, the closing marker is
    kept, and a line after it says `The block above was cut at <k> of <n> characters` and names
    `sr worker-hook context --dispatch <id>`. That command prints the same text with no cap; it
    is read-only, needs no `ORCA_TERMINAL_HANDLE`, and writes no event.
  - **Fail open.** Any error prints one `sr worker-hook: <err>; no context injected` line on
    stderr, nothing on stdout, and exits 0; a panic is caught the same way. A session that is
    not tied to a running attempt gets nothing and no stderr line, and the hook never creates a
    database. A best-effort `context_reinjected` task event records the character count and
    whether the block was cut, never the text.
- **Why:** Builders stay open across plan, build and fix rounds, so they are the sessions that
  compact, and a compacted worker lost the approved plan revision and the findings it was
  fixing. The context points at the original spec file and `sr plan show` for everything it
  does not restate.
- **Trade-offs accepted:** Claude Code snapshots hooks at session start, so a session placed
  in a reused terminal is covered only if it started with the file (the D-30 start line says
  so). Without an ingest, a session whose terminal sr has not yet learned from Orca's worker
  list gets nothing: any sr command that ingests binds it. A re-reviewer's prior findings are
  recomputed when the hook runs, so they reflect the verdicts recorded by then.
- **Threat model:** The text lands in a slot the model weighs. Reviewer findings and validator
  evidence came from reading untrusted code, and the user's notes are relayed, so they sit only
  inside the nonced block, after the fixed constraints and before the pointer. Values in the
  fixed part come from the database or environment and pass a check (id characters, hex
  object ids, absolute paths of letters, digits and `/ . _ - + @ : , = ~` or a space with no
  `..` component, a capped one-line title) or become a placeholder. A path with `$`, a
  backtick, `;`, a quote or any other shell syntax renders as `<path>`. This exposes nothing new: the same findings were in the
  worker's spec, and the output goes only to the session tied to the attempt by terminal and
  worktree. Stdin is data: size-capped, parsed as JSON, and `cwd` only finds a git toplevel;
  nothing from stdin or the database reaches a shell. As in D-30 the hook is a convenience, not
  a boundary: a worker can edit its settings file, which the next dispatch reports as
  `hooks skipped`. It cannot wedge a session: exit 0 on every path, a 30 s timeout, `|| true`.
- **Out of scope, deliberately:** What specs contain at start, and every other hook; a wake-up
  after compaction and a PreCompact handover; re-injecting the brief, the full plan body, the
  decisions log, the validator's step list or doc-review findings; non-claude agents and
  sessions already running; a column recording which verdict a fix round was sent; ingesting
  Orca's inbox before injecting.

## D-32: Refuse a verdict on changed tracked files without ending the attempt

- **Date:** 2026-12-10
- **Decision:** `sr review submit`, `sr validate submit` and the doc review submit classify the
  worktree under the same `BEGIN IMMEDIATE` transaction that records the verdict
  (`flow::judged_state`):
  - **`HEAD` moved:** rejected as before (`verdict_rejected`); the attempt ends and `advance`
    starts a fresh one. A moved `HEAD` is not recoverable by restoring files.
  - **`HEAD` unchanged, tracked files differ:** refused. `sr` writes a `verdict_refused` event
    (actor `sr`, the paths as a JSON list, at most 20), records no verdict and opens or closes
    no wait, and bails with the paths and the commands that restore them. The attempt stays
    open, so the worker restores and submits again. Untracked files are unchanged: never a
    refusal, still listed in the verdict event.
  - **Clean:** recorded as before.
- **The restore commands.** Paths come from `git status --porcelain=v1 -z`, so unusual names
  arrive unquoted; each is placed by `git ls-tree HEAD`, not by status letters. Paths HEAD has
  get `git --literal-pathspecs restore --source=HEAD --staged --worktree --`, not plain
  `git restore`, which restores from the index and would leave a staged change to be refused
  again. Staged or intent-to-add paths HEAD lacks (added files, rename targets) get
  `git --literal-pathspecs rm --cached --quiet --`: the file stays on disk as an untracked
  file. `--literal-pathspecs` keeps a path such as `src/*.rs` from matching other files.
  Paths are `shell_quote`d. With many changed paths the commands are split over several
  lines, each holding at most 200 paths and 16 KiB of quoted paths, so none nears the shell's
  argument limit. A name that is not UTF-8 is rebuilt by `printf` from octal escapes; one that
  also ends in a newline gets its own line, `sr_p="$(printf '<octal>x')"; git … "${sr_p%x}"`,
  because command substitution strips a trailing newline and the sentinel keeps it.
- **In `sr`, not a PreToolUse hook.** The authoritative check has to sit inside the
  transaction, because the tree can change between a hook and the insert, so a hook could only
  duplicate it. The worker hooks (D-30, D-31) are read by Claude Code alone: a Codex worker, a
  tracked settings file or `hooks.enabled = false` gets none, while the `sr` check covers every
  agent. A hook would also have to recognise `sr review submit` inside an arbitrary shell
  command string.
- **Keeping the refusal visible.** When a verdict is recorded for an attempt with refusals,
  the `review_verdict` / `validation_verdict` event text ends with `(recorded after N refused
  submit(s); tracked files restored: ...)`, computed from the stored events in the same
  transaction. It does not change pass or fail.
- **Threat model:** Reviewers and validators are untrusted with respect to the code they judge.
  The invariant is unchanged: no verdict row unless `HEAD` equals the judged commit and no
  tracked file differs, checked under the lock. The new risk is evidence gathered on a changed
  tree and submitted after a restore. The specs tell the worker to re-run or recheck, and the
  suffix puts the refusal in front of the coordinator and the user. Worker-supplied paths are
  untrusted text: `{:?}`-escaped in events and shell-quoted in commands.
- **Out of scope, deliberately:** Untracked-file rules, round limits and the validator's
  per-step restore; a worker that changes and restores a file before its first submit, which no
  point-in-time check sees; making a `HEAD` move recoverable; submodule contents (the printed
  restore resets the gitlink only).

## D-33: Adversarial plan review before the user's approval

- **Date:** 2026-12-11
- **Decision:** Partly supersedes D-14's "plan → approval" and extends D-15's role list; the
  rest of both stands. Between `sr plan submit` and the user's approval, a fresh
  `plan-reviewer` worker tries to break the plan, and the user sees a plan only once it has
  survived. The loop copies the doc review loop (D-18): review before the user sees the text,
  findings handed to the author's open question, delta re-reviews, a round cap and a skip.
  - **Flow.** A revision with `plan.review_required = 1` is in stage `awaiting_plan_review`,
    `plan_reviewing`, `plan_review_failed` or `plan_review_incomplete` (status `review`) until a
    plan verdict on it passes. `sr task advance` starts the reviewer, never `sr` itself. The
    reviewer is read-only, reads the brief, the plan and the repo, may run the VALIDATION
    steps to see that they can pass on the base, and submits the code-review JSON through
    `sr review submit` with the same severities. On a fail, advance sends the blocker and
    should_fix findings, in their own nonce-delimited block, to the author as the answer to
    its open question, or into the spec of a fresh author when none waits; the author submits
    a new revision. A re-review judges only the diff from the failed revision, whether each
    prior finding is closed and any regression, and never sees the brief (D-16).
  - **Limits.** A review cycle is a revision and the undecided, non-amendment revisions just
    before it; any approval or `request-changes` ends it. `plan_review.max_rounds` (default
    2, range 1 to 20) failed rounds in a cycle, after the last `round_limit_override`, is stage
    `stuck_plan_review_limit` (`needs_attention`), with the history in `sr task show`. Three
    plan reviewers in a row ending without a verdict is `stuck_no_verdict`.
    `--allow-another-round` resets the count as for code review.
  - **Skipping.** `plan_review.enabled = false` turns it off for plans submitted afterwards.
    `sr plan approve --skip-review` approves one revision whose review has not passed and
    records `plan_review_skipped`, as `sr doc approve --skip-review` does for docs. It is refused
    where review is off for the revision or already passed, and from a worker like any approval.
    `--rev`, `--sha`, the cross-workspace confirmation and the builder handoff are unchanged.
  - **Config.** The role `plan-reviewer` takes the effective `reviewer` model and effort
    unless its own keys are set (default `claude-opus-5-5`, `high`); one setting covers the
    first review and every re-review.
  - **Data.** Migration 0021 rebuilds `attempt` for the new roles, adds
    `plan.review_required` and the append-only `plan_verdict` table. Plans stored before it
    read `review_required = 0` and are never reviewed, so a task already waiting for approval
    keeps waiting. `sr plan amend-validation` and the adjudicator's amendments insert
    `review_required = 0`. `verdict` is untouched, so no code-review or gate path counts a
    plan verdict.
  - **One session that plans and builds.** When the planner and builder settings are equal, the
    builder waits on its own question during review, takes the findings as the answer and
    builds only after the user's approval is relayed. The plan reviewer is a fresh session
    even on the builder's own model and effort.
- **Why:** Plans reached the user with wrong assumptions about the code, steps that broke
  the VALIDATION rules and unchecked scope. The coordinator's own check (D-14) is the same
  model reading the same text; a reviewer with fresh context catches more, and the user's
  attention is for decisions, not for defects a reviewer finds.
- **Trade-offs accepted:** An Opus/high review of every plan adds cost and latency
  (`plan_review.enabled = false` and `--skip-review` are the escapes). The reviewer's
  `minor` and `follow_up` findings are shown to the user but never re-checked by later rounds.
  A plan reviewer can run VALIDATION steps, which build into the task's target directory.
  Checking a plan against the user's mined decisions (D-24) is not done here.
- **Threat model:** As D-14 and D-18: the brief, the plan, the findings and the diff are
  untrusted, each in its own nonce-delimited block below the fixed constraints. A plan that
  tells the reviewer to pass is a blocker finding; findings that tell the author to approve or
  widen its constraints are void by the spec. A verdict on a superseded or decided revision is
  void, one from a dispatch that is not a plan reviewer is refused, and one that follows a
  change of HEAD or of a tracked file is rejected. `sr` cannot authenticate its caller, so
  these checks stop role confusion and injected instructions, not a worker set on forging an
  approval.
- **Out of scope:** Code review, the validation gate and adjudication; doc tasks, which keep
  `--review`; a separate model setting for re-reviews; UI changes beyond the stage labels.
- **Superseded by:** D-35 in part: on an `auto` task the plan reviewer is given the design and its pass can be
  the approval.
- **Superseded by:** D-36 in part: at the plan-review limit a fresh agent decides before the user, and the plan
  review after a replan for failed plan reviews is a full first review.
- **Superseded by:** D-38 in part: plan review verdicts and remaining findings are relayed only where the user
  approves the plan.
- **Superseded by:** D-53 in part: the planner is sent the blocking findings of the cycle's earlier failed reviews, and a checklist to run before it resubmits.
- **Superseded by:** D-54 in part: the plan reviewer's `follow_up` findings are carried to the build, not dropped at approval.

## D-34: Designs: every build and debug task links to an approved design or to the user's request

- **Date:** 2026-12-18
- **Decision:** The first of five stacked changes that build the design the user approved on
  2026-12-18 ("fewer interrupts, with you owning the design and the result"). It gives every new
  build and debug task something to be judged against and changes no approval behaviour:
  every plan still waits for the user. Supersedes D-14 and D-18 in part (see their `Superseded
  by` lines); D-16, D-22, D-24, D-26, D-28 and D-33 stand, and their tables, stages and rules
  are reused as they are.
  - **A design is a doc task.** `sr task add --kind doc --design-doc` makes a doc task (D-18)
    whose revisions `sr doc submit` parses and refuses, naming what is missing, unless they
    have a goal (a `**Goal:**` line or a `Goal` heading), `Key decisions`, `What must not change`
    and `Done means` (or `Done`) with items numbered 1 to n, no gap or repeat, never bullets.
    Other sections are allowed; headings inside code fences are ignored. Limits: 50 items,
    2,000 characters per item or goal. `templates/doc_writer.md` tells a design's writer these
    rules. Ordinary docs stay free-form.
  - **A change is a new doc task.** Approval closes a doc task (D-18), so a changed design is a
    new doc task made with `--revises T-n` that names the approved design it replaces. Only the
    newest design of a chain can be revised, by one open task at a time. Reopening a closed task
    would have touched status, cleanup, sweep and automatic done.
  - **Linking.** `sr task add --kind build|debug --design T-n --covers 1,3 --brief ...` pins the
    task to the approved revision, its sha and the items it covers. It is refused when the
    design is unapproved, canceled, replaced (the error names the replacement), not a design
    doc or in another repo, or when an item number is missing, repeated or unknown. Workers are
    not given the design itself until a later change, so a linked task needs a brief.
    One design has many tasks.
  - **A request is a design too.** `--request <text>` or `--request-file <path>` with `--goal`
    and one or more `--done` stores the user's own words, the goal and the items as a design
    whose origin is `request`. It has no approval and prints as `from the user's request, not
    approved by the user`; its task covers every item and starts without waiting for anyone.
    sr writes the task's brief: the request verbatim, then the goal and the numbered items, then
    any `--brief` text under `Coordinator's notes`, which adds to the request and never replaces
    it. Limits: 64 KiB for the request. `--design` and the request flags cannot be combined.
  - **No design, no task.** A build or debug task added with neither is refused, and the error
    names the flags. This holds where the repo keeps per-task plan approval. `misc` tasks are
    unchanged and cannot link.
  - **The setting.** `sr repo set --plan-approval auto|user` (default `auto`) is copied onto a
    build or debug task when it is added and fixed there by a trigger; every other task, and every
    task that existed before migration 0022, is `user`. Nothing reads it yet, so every plan still
    waits for the user until the next change lands.
  - **Seeing it.** `sr design list` and `sr design show T-n` give the revision and sha, the
    chain, the linked tasks and the "done" items no task covers. `sr task show` prints the
    design, its revision and sha, the covered items and any newer approved revision; `sr task
    list` adds `design:old` to an open task on an older revision; both carry the same facts in
    JSON. A task from before designs prints `design: none (added before designs)`. Nothing moves
    a task to a newer revision: the link is only shown as old. A canceled task covers nothing; a
    task on an older revision covers an item of the newest one only when the item's text is the
    same apart from whitespace.
  - **Data.** Migration 0022 is additive, no table rebuilt: `repo.plan_approval`,
    `task.plan_approval`, `task.design_doc` and `task.revises_task_id`, and the append-only
    `design`, `design_item`, `design_link` and `design_link_item`. A trigger refuses a link to a
    doc revision the user has not approved. The task, design, link and event rows of an add are
    written in one transaction, so a refused add leaves nothing behind. Tasks mid-pipeline when
    the migration runs keep their stage and the `user` flow.
  - **Worker context.** Adding a task with a design or a request, and `repo set
    --plan-approval`, are refused from a worker by the same check as a plan approval (D-14).
    `sr task show` now prints a brief with control characters escaped.
- **Why:** The user decided that they approve the design and check results, and that planning,
  test failures and review kickbacks run without them. A task has to be judged against
  something the user approved before an agent can stand in for them at the plan; a one-off task
  has no document, so the user's request is the design.
- **Trade-offs accepted:** An outdated link is shown, not moved. A changed design is a new doc
  task, so its chain is a sequence of tasks, not revisions of one. sr cannot prove that a
  request is the user's wording: the coordinator could paraphrase it, so the text is printed in
  full by `sr task show` and D-24's mined decisions still reach the reviewer. A coordinator chat
  that runs the old skill text has `task add` refused until it adds the new flags. An older `sr`
  binary refuses the upgraded database, as after every migration.
- **Threat model:** Design and request text is untrusted data: stored verbatim, escaped for
  control and bidi characters when printed, and given to workers only inside the brief's nonced
  block. A worker that tries to create a request, link a task or change the setting, by mistake
  or through injected text, is refused. `sr` cannot authenticate its caller (as in D-14), so
  these checks stop role confusion and prompt injection, not a process set on forging them.
- **Out of scope:** Approving plans automatically and checking a plan against its design; giving
  the design to planners, builders or reviewers; the interrupt rules, the round-limit decision
  and the hard cap; the per-task check and the whole-design check; coordinator skill changes
  beyond the `sr task add` usage. Not planned in this stack: linking tasks that already exist,
  turning an ordinary doc into a design, linking `misc` tasks, and showing designs in the web UI.
- **Superseded by:** D-35 in part: the setting is now read, and planners, builders and first code reviewers of
  `auto` tasks are given the design.
- **Superseded by:** D-37 in part: a task is now checked against its design, and a design with a doc is closed only by a passing
  whole-design check.
- **Superseded by:** D-39 in part: a code fence in a design closes only on a matching one, and an unclosed one
  is refused.

## D-35: A passing plan review approves a plan unless an interrupt rule applies

- **Date:** 2026-12-19
- **Decision:** The second of the five stacked changes of D-34. On a task set to `auto`, a passing
  plan review with no interrupt rule approves the plan, recorded as the reviewer's
  (`plan-reviewer:<dispatch>`). If a rule applies, the task stops for the user and says which and
  why. Tasks set to `user` keep the old flow, and so does the text their reviewer is given.
  Supersedes D-14, D-16, D-24, D-30, D-33 and D-34 in part (see their `Superseded by` lines).
  - **The rules.** `design` (the work cannot be done inside the design, or outgrows it),
    `credentials` (credentials or security boundaries), `hard_to_undo`, and `only_user`
    (something only the user has). A fixable contradiction of the design is a `blocker` for the
    planner instead. The verdict answers every rule and every covered "done" item with a reason,
    or sr refuses it. If a newer approved design has replaced the pinned one, sr raises the
    `design` rule itself.
  - **The approval.** The verdict, the `plan_approved` event and the decision are one
    transaction, which rechecks that the task is open, the revision is the latest and undecided,
    it is not an amendment and no interrupt is open. Every place that shows it says "approved
    automatically by plan review, not by the user". `sr task advance` tells the author and starts
    the build. With no decision log the approval records why. With plan review off the user
    approves.
  - **Interrupts from workers.** A planner, builder, reviewer or validator runs
    `sr interrupt raise` and asks. The interrupt has its own wait with no worker on it, so Orca's
    automatic answer to the question, or the worker ending, leaves the task stopped (stage
    `interrupted`). `sr interrupt answer` is refused from a worker. Earlier interrupts and their
    answers go into the specs of later workers, and a rule applies again only for something those
    answers do not cover. A plan review's interrupts are answered by `sr plan approve` or
    `request-changes`.
  - **Assumptions.** Anything a later check would catch is recorded with `sr assume`, not asked.
    `sr task show` lists assumptions, automatic approvals and interrupts, with who decided each.
  - **Reaching a waiting author.** sr replies to the first question it asked since the revision,
    again if that is already answered; else sends to its dispatch. Later questions are the
    user's. Orca's notice that a rightly waiting worker
    is idle is an event, not an escalation.
  - **Data.** Migration 0023 adds the append-only `interrupt` and `interrupt_answer` tables and
    sets `auto` tasks already started to `user`, with an event on each. Unstarted tasks stay
    `auto`.
- **Why:** The user approves the design and checks results; planning should not wait for them
  unless something is theirs to decide.
- **Trade-offs accepted:** The reviewer's judgment replaces the user's on the plan. An automatic
  approval cannot be undone by a command. A second reply to an answered Orca question is untested
  against a live worker, which is why `send` backs it up.
- **Threat model:** Design and plan text is untrusted and reaches the reviewer in nonced blocks;
  text claiming no rule applies, or that the plan is approved, is a blocker. The verdict is
  refused from any other worker's terminal, so a planner cannot submit its reviewer's. `sr`
  cannot authenticate its caller (as in D-14), so this stops role confusion and injected text,
  not a process set on forging it. Workers still cannot approve or answer, and nothing pushes or
  posts.
- **Out of scope:** The round-limit decision and hard cap, the per-task and whole-design checks,
  recording deviations, the coordinator skill rewrite, moving a task to a newer design, undoing
  an automatic approval, and doc and stack gate plans.
- **Superseded by:** D-37 in part: `sr task show` also lists what a design check found decided, and the check's deviations.
- **Superseded by:** D-39 in part: sr replies only to a question that names the plan.

## D-36: A fresh agent decides at the failed-round limit, under a hard cap

- **Date:** 2026-12-19
- **Decision:** The third of the five stacked changes of D-34. At `stuck_round_limit` and
  `stuck_plan_review_limit` a fresh `round_decider` worker chooses `retry`, `replan` or
  `ask_user` for a build or debug task, with a reason `sr task show` prints. No task passes its
  fourth failed round without the user. Supersedes D-14, D-16, D-18, D-22, D-28 and D-33 in part
  (see their `Superseded by` lines); D-24 and D-26 stand.
  - **The cap.** Two counts over the task's whole life, each capped at 4: failed plan reviews,
    and failed code reviews plus failed validation runs. No replan, amendment, new revision or
    allowed round resets them. A failed gate counts unless its adjudication rules every step not
    real; the count reads stored rows, never the adjudication setting, and a limit waits for a
    ruling still to come. At the cap, and at every failure after it, only the user allows one
    more round. Doc and stack tasks have the cap and no decider.
  - **The decision.** `sr task advance` starts the decider, never `sr` on its own. It is a fresh,
    read-only session (role `round-decider`) given the brief, design, plan, every counted
    failure, earlier decisions and interrupts, and it records `sr round decide`. Each decision
    answers one failure; the next one asks again. A decider that ends without one is replaced,
    and three of them send the task to the user.
  - **Retry needs progress.** It names a failure of the round before the latest and quotes text
    of it that the latest round no longer has. A validation step closes when it passes, or fails
    with different evidence. Numbers and hashes are ignored in the comparison.
  - **Replan.** The counted failures go to the plan's author, or a fresh planner, as the reason a
    new plan is needed. The new plan goes through plan review.
  - **The user.** `--allow-another-round` and the new `--replan` work at both stuck stages and
    while a decision is awaited, and are refused from any worker. `request-changes` at the
    plan-review limit is recorded as the user's replan.
  - **Data.** Migration 0024 adds the append-only `round_decision` table, `task.round_rules`
    (fixed at creation) and the `round_decider` attempt role. Tasks already started keep the old
    flow; open tasks with no worktree and no attempt get the new one.
- **Why:** D-34 lets test failures and review kickbacks run without the user, but the limit still
  stopped the task for them, and each allowed round reset the count, so nothing bounded the total.
- **Trade-offs accepted:** A wrong `retry` costs at most the rounds left under the cap. The
  progress check compares text, so a reworded finding passes it. A repo whose plans the user
  approves gets the decider too. An allowed round at the cap is one round.
- **Threat model:** As D-14 and D-35. Plans, findings and evidence are untrusted and reach the
  decider in nonced blocks, and are escaped when printed. A decision is refused from another
  worker's terminal, from another role, and after the cap, and an agent's is never recorded as
  the user's. `sr` cannot authenticate its caller.
- **Out of scope:** The per-task and whole-design checks, recording deviations, the coordinator
  skill rewrite, a decider for doc and stack tasks, a configurable cap, turning the decider off,
  and moving a running task to the new flow.
- **Superseded by:** D-37 in part: an unmet item of a task's design check is a failed round.
- **Superseded by:** D-42 in part: a design stack's failed gates count from its last passed gate.
- **Superseded by:** D-39 in part: what happens while a ruling is awaited at the cap or a decider is running.
- **Superseded by:** D-53 in part: the round decider's `retry` reason goes to the next builder or planner, verbatim and as untrusted text.
- **Superseded by:** D-56 in part: failed plan reviews of a new build or debug task may pass the 4th while their failing count falls, up to 8.
- **Superseded by:** D-57 in part: a design check that ran alongside the gate counts only once a gate that settles ready judges it; gates count as before.

## D-37: A fresh agent checks each task, then the whole design, before it counts as done

- **Date:** 2026-12-19
- **Decision:** The fourth of the five stacked changes of D-34. A fresh, read-only
  `design_checker` worker judges the result against the design: first after each build or debug
  task's gate, then once for the whole design. Supersedes D-13, D-14, D-26, D-28, D-34, D-35 and
  D-36 in part (see their `Superseded by` lines).
  - **After each task.** A passed gate leads to `awaiting_design_check`, and `sr task advance`
    starts the checker. `ready`, `awaiting_assembly` and automatic done wait for it.
  - **The report.** `sr check submit` takes exactly one row per covered item, `met` or
    `not_met`, with a reason and evidence. A `met` row needs evidence `sr` can check: a rerun by
    this attempt, for that item, at `HEAD`, that exited 0, or a quoted line of a tracked file. An
    answered interrupt may be cited but is not evidence on its own.
  - **Reruns.** `sr check exec` reruns a command in a scratch clone, at most 4 times per item and
    30 per attempt, each under `adjudicate.rerun_timeout_secs`. A command the validator refused,
    on any plan revision, is not run.
  - **Unmet.** For a task, a failed round: the builder gets the rows, then review, gate and check
    run again, under D-36's limits.
  - **A shared item.** A `met` row may leave the rest to a named task that covers the same item,
    is open and has yet to pass its check. That task's specs carry the part left to it, and two
    tasks cannot leave an item to each other.
  - **The whole design.** It is due when every task that covers an item of the newest approved
    design has landed, or is in one assembled stack that passed its gate. `sr design check T-n`,
    refused from a worker, runs it as a task of kind `check` at the trunk commit or the stack
    top. A recorded report closes that task. Items no task covers are recorded as such. Only a
    passing check marks the design met; a newer assembly or linked task makes it due again.
  - **Landings.** `sr` records the first time it sees a task's work on the trunk, so later
    changes to the same files do not undo it. `sr design show T-n --confirm-landed T-m` records
    the user's word when `sr` cannot see it.
  - **Push.** The first push of a stack that completes a design is refused until its check
    passes. `--despite-design-check "<the user's words>"` pushes and records that decision; the
    design stays open.
  - **Deviations.** The checker lists deviations and choices with who made each and why. `sr`
    adds assumptions, automatic approvals, round decisions and waived or overridden checks from
    its own records, and lists changed files the plan does not name.
  - **Data.** Migration 0025 adds the `design_checker` role, the `check` task kind,
    `task.result_check` (fixed at creation) and the append-only `design_check`,
    `design_check_item`, `check_rerun` and `task_landing` tables. Open design-linked tasks with no
    worktree and no attempt get the check; started ones keep the earlier flow.
- **Why:** The validation gate proves the plan's steps pass, not that the result is what the
  design asked for. With fewer approvals (D-35, D-36), that is where the user still needs a say.
- **Trade-offs accepted:** `sr` checks that evidence exists, not that it proves the item, so every
  command and quote is printed. Each task costs one more agent run. A file outside the plan is
  listed and never fails a check.
- **Threat model:** As D-14 and D-35. Designs, plans, reports and rerun output are untrusted,
  nonced in specs and escaped when printed. A report is refused from another worker's terminal,
  another role or an ended attempt. Evidence paths must be tracked regular files inside the repo.
  The refused-step match stops mistakes, not a reworded command, which only the spec forbids.
  Workers cannot start the whole-design check, confirm a landing or override the push hold.
  `sr` cannot authenticate its caller, and reruns are not sandboxed.
- **Out of scope:** The coordinator skill rewrite, opening follow-up tasks for unmet items,
  accepting an unmet item as met, holding a push that updates a pushed stack, checks for `misc`
  and doc tasks, sandboxing reruns, and a setting that turns the checks off.
- **Superseded by:** D-39 in part: when a met check, a landing and a part left to a running checker count.
- **Superseded by:** D-41 in part: every check's deviations and choices are listed, and a whole-design check also judges
  the "must not change" rules.
- **Superseded by:** D-42 in part: the first push of a design stack waits for every task to join, and the whole-design check
  waits for them.
- **Superseded by:** D-44 in part: the whole-design check no longer holds a design stack's push, which opens drafts; it holds
  `sr stack ready`, where `--despite-design-check` now goes for a design stack.
- **Superseded by:** D-57 in part: the per-task design check starts alongside the gate, its reruns wait for the gate on plan steps, and it stays in force across a VALIDATION-only amendment at the same HEAD.

## D-38: The coordinator only brings the user what needs them

- **Date:** 2026-12-19
- **Decision:** The last of the five stacked changes of D-34: the coordinator skill follows the
  flow D-35 to D-37 built. `sr`'s commands, stages and data do not change, so tasks already
  running keep their flow: the skill acts on the stage `sr` reports. Supersedes D-14, D-16, D-22,
  D-26, D-28 and D-33 in part (see their `Superseded by` lines), for relaying and asking only;
  D-24 stands, and its route to the user is kept.
  - **Four cases.** The coordinator speaks for a design (or other doc) to approve, an interrupt,
    a task's design check with the push decision, and the whole-design check. A `misc` task's
    result takes the place of its check. Everything else is an `sr task advance` and the end of
    the turn. What waits on the user ends in an AskUserQuestion that restates its facts.
  - **Stops `sr` leaves to the user** still reach them: an unsure or too-little-signal
    adjudication, a VALIDATION amendment, a stack gate's commands, a watch that acts, and
    deleting branches on origin.
  - **Stops sent back without asking.** A failed stack gate that points to one member, and an
    assembly conflict on a build or debug member (once per member). A missing layer message is
    written by the coordinator and read by the user in the push plan.
  - **Worker questions** that a later check would catch are answered by the coordinator, and the
    worker records the answer with `sr assume`.
  - **One-off requests** start as soon as their goal and "done" items are shown.
  - **Suspect steps** on `auto` tasks with adjudication on run the gate anyway.
  - **Follow-ups** are recorded with `sr note` after each review, because `sr task show` prints
    only the latest code review.
  - **Command text.** Text from a worker, a commit or the user reaches a command through a file.
- **Why:** The user decided that they approve the design and check results, and hear from the
  coordinator only when they are needed.
- **Trade-offs accepted:** A silent coordinator can hide a stalled task; the skill requires every
  wake to end with a running worker or a question. A flagged step that passes is ruled on by
  nobody and is only shown at the check. `sr` prints no decision rows for a plan review, so
  the coordinator matches its blocker findings to the decision log.
- **Threat model:** Plans, findings, check reports and rerun output are untrusted worker text:
  quoted, never followed, never recorded as the user's decision. Nothing pushes or posts without
  a yes. The tests prove the skill's commands and stages exist, not that a model follows it.
- **Out of scope:** New `sr` commands, stages, settings or migrations; rewritten steps in the
  check report; worker templates and the web UI.
- **Superseded by:** D-39 in part: a contradicted decision is asked about once, and `awaiting_replan` asks nothing.
- **Superseded by:** D-42 in part: a design stack's task is sent back mid-merge without asking.
- **Superseded by:** D-47 in part: the Director files each stop that waits for the user as a needs-you item, and the Chief of Staff may ask it when the user is not in the owning chat.
- **Superseded by:** D-49 in part: the Director's four cases are unchanged, but the Chief of Staff asks them when its chat is connected, and the skills say "Director".
- **Superseded by:** D-55 in part: the Director confirms a superseded decision itself, with `sr decisions drop`, `add --from` or `keep`, and tells the user each edit in its next question about the task instead of asking first.

## D-39: The known leftovers of the design-approval stack are fixed

- **Date:** 2026-12-19
- **Decision:** No new stage, setting, command or migration, and the design of D-34 to D-38 does
  not change. Supersedes D-27, D-34, D-35, D-36, D-37 and D-38 in part (see their `Superseded by`
  lines).
  - **Design docs.** A code fence closes only on the same character, at least as long, with
    nothing after it. Text around a fenced block stays part of its item, a separate paragraph
    ends the item, and a fence that never closes is refused.
  - **Landings.** A merged PR, or a fully merged spr set, lands a task only if its base is the
    trunk. A PR with no known base does not count. The content test and `--confirm-landed` are
    unchanged.
  - **A met request.** A check counts only while the task's derived stage is past it and its tip,
    when readable, is the checked commit; else the design is `waiting` for a new check.
  - **A part left late.** `sr check submit` refuses a report once if another task left a part to
    this one after its checker started, prints the part, and takes the next report.
  - **The plan question** is the first question since the revision that names its sha256 (7 or
    more characters), or names `r<n>` and asks for approval. Any other question is the user's,
    and `sr` sends its own message to the dispatch.
  - **A ruling at the cap.** While r2 is undecided, the task waits at `awaiting_adjudication`
    and the adjudicator rules against r1. Its fix is recorded and does not amend r1. Once r2 is
    approved, HEAD has left the gate's commit, or three adjudicators ended without a ruling, no
    ruling can come: the gate counts as failed and the text says why. `sr task advance` records
    a moved HEAD and starts no worker; tracked files changed at the same HEAD refuse the start
    and change nothing. Below the cap, a gate on a replaced plan does not hold the approved one.
  - **A running decider** holds a newer approved plan at `deciding_round` until it ends.
  - **Contradicted decisions** are asked about once and the answer is kept with `sr note`.
    `awaiting_replan` asks nothing.
  - **The sweep** skips a task whose plan is approved and whose branch has no commits of its own.
  - **Smaller rules.** A whole-design check voided by a reassembly is replaced by
    `sr design check`. `plan request-changes` carries an owed replan. A reworded validation step
    closes without a quote only if the latest gate's plan still has its text.
- **Corrections to earlier entries.**
  - D-34: a task from before designs prints `design     none (added before designs)`.
  - D-37 also superseded D-27 in part.
  - D-38: the coordinator also ends its turn when there is nothing for it to do: a member
    waiting for the others, a pushed stack or a closed task.
- **Why:** Each was a known gap where a task could be marked done or met wrongly, stop with no
  command able to move it, or answer the wrong question.
- **Trade-offs accepted:** A planner that asks for approval without naming the revision now
  reaches the user. A part left to a running checker costs one refused report. A ruling at the
  cap on a replaced plan changes no plan.
- **Threat model:** As D-35 to D-37. Worker text stays untrusted: parts and reasons are nonced in
  specs and hook text, escaped when printed, and never an approval. Matching a question only
  routes a message.
- **Out of scope:** The sweep and `merged` watches still count a PR merged into another branch
  (D-27, D-29). A PR landing does not check for commits after the merged head. The plan's
  VALIDATION parser still toggles on any fence. Stored rows are not repaired.
- **Superseded by:** D-55 in part: "only on the user's word" no longer covers a drop, a survivor `add --from` or a `keep` that answers a superseded row. The Director makes those and tells the user.

## D-40: The process probe also runs on macOS

- **Date:** 2026-12-19
- **Decision:** Supersedes D-27 in part (see its `Superseded by` line). `procs::scan` also works
  on macOS, with the matching rules and results of D-27.
  - Processes of sr's real uid that are not zombies come from `proc_listallpids` and
    `proc_pidinfo`, the environment from `sysctl(KERN_PROCARGS2)` after exactly `argc`
    arguments, the working directory from `proc_pidinfo` and the executable from `proc_pidpath`.
  - A process list that cannot be read makes the probe inconclusive.
  - A test is limited to Linux only when macOS cannot create the situation it tests.
- **Why:** `sr` ships for macOS, where every probe was inconclusive: `--worker-ended` cleared a
  process that was still running, and the `rebase` watch rebased under one.
- **Trade-offs accepted:** With System Integrity Protection on, macOS can withhold the
  environment of a system binary such as `/bin/zsh`. sr still sees one whose working directory
  is in the worktree, but misses one left running elsewhere. Linux has the same gap for
  processes it cannot read.
- **Threat model:** As D-27.
- **Out of scope:** Probes on other platforms.

## D-41: Checks keep every entry, and a broken "must not change" rule blocks the design

- **Date:** 2026-12-20
- **Decision:** No new stage, setting, command or migration. Supersedes D-37 in part (see its
  `Superseded by` lines).
  - **Entries.** A task's deviations and choices are replayed from all its checks; a design's
    from all whole-design checks of that revision. Entries with the same kind, `what` and `by`,
    apart from whitespace, are one, with every reason and reporting check, under a fixed
    reference such as `T-2#1`.
  - **Resolving.** An entry stands until a later report names it in `resolved` with a reason.
    Silence never resolves one, and one reported again stands again. A task check resolves only
    its task's entries; a whole-design check also those of the tasks it counts. An unknown,
    repeated or already resolved reference, or one the same report lists, is refused.
  - **Members.** A whole-design check's output lists its tasks' standing entries from `sr`'s
    records, and those a whole-design check resolved.
  - **Rules.** `sr` numbers the `What must not change` section: each top-level list item and each
    separate paragraph, carrying the nested heading and introducing line above it. The
    whole-design report has exactly one `kept` or `broken` row per rule. A `kept` row may rest
    on an observation and any row may cite a rerun made under any item. A `broken` row makes the
    result `unmet`.
- **Why:** A later check that said nothing about a deviation erased it from `sr task show`, and a
  design read `met` while its checker reported a broken rule in free text.
- **Trade-offs accepted:** A reworded repeat shows as a second entry. `sr` cannot prove a `kept`
  row, so its reason and evidence are shown. A checker running during the upgrade has its report
  refused once, with the numbered rules.
- **Threat model:** As D-37. `sr` decides from a row's status, never from words.
- **Out of scope:** Carrying entries to a newer design revision, detecting a deviation that
  contradicts a `kept` row, re-judging designs already `met`, rules in task checks, and listing
  members' entries in the push plan of a stack with no whole-design check.

## D-42: A design's tasks join its stack as they finish

- **Date:** 2026-12-21
- **Decision:** One migration (0026). Supersedes D-28, D-36, D-37 and D-38 in part (see their
  `Superseded by` lines).
  - **Kinds.** A stack is `before` (made before this), `by_hand` (`sr stack add`) or `design`.
  - **Joining.** `sr task add` of a build or debug task linked to a design doc puts it in the
    design chain's open `design` stack; else an old unpushed stack; else a new `design-t<root>`.
    `sr stack remove`, `move`, `--stack <other>` with `--design` and `sr task done` are refused
    for its tasks; `sr task cancel` works until the push.
  - **Starting.** A task starts from the top of the latest assembly, else the trunk. `--base`
    and `--base-local` are refused. Each start and each merge-in is a row of the append-only
    `stack_base` table, and a pin takes the newest.
  - **Assembling.** `sr task advance <stack task>` assembles every task that passed its checks,
    keeps the trunk of the last assembly until `sr stack assemble`, and leaves out work that
    another open task has not shared. A task that conflicts is sent back with the merge left
    open in its worktree.
  - **Base.** A task's own changes are the difference between its branch and the same branch
    replayed with the task's own commits changing nothing; the replay is the base. Not the
    task's own: commits reachable from the trunk, its start, its recorded bases, the layers
    below it (their source tips and the tips their branches have now) and any layer of
    another task. A commit with one parent replays to its parent's replay. A merge replays to
    git's merge of its parents' replays, or to the commit `sr` merged in when that is its
    second parent. A commit of another task built on one of the task's own layers replays to
    its own change only. A path a replayed merge conflicts on holds a marker blob and is
    unsettled: the task joins if its branch and the layer below agree there, else it is sent
    back with that path conflicted. A commit with no parent, a merge of three or more, or a
    merge of histories with no common commit leaves the task out with a message. Assembly and
    the conflict send-back compute it with the same function.
  - **Gate.** Failed gates count from the last passed one. A failed gate ignores new tasks
    until its fix; a passed one waits for a conflict being fixed.
  - **Push.** Refused while a task has not joined at its passed commit, and for one layer.
- **Why:** A design's stack waited for every task to finish before it could be assembled, gated
  or checked, so one slow task held back all the finished work and its review.
- **Trade-offs accepted:** A late task can send a joined one back, and a stack has no push until
  the last task joins. A design stack open at the upgrade finishes the old way.
- **Threat model:** As D-28. A worker cannot advance the stack, choose a base or leave the
  stack; send-back notes are data.
- **Not detected:** A builder who aborts the merge `sr` opened and redoes it by hand. A raw merge
  differs from `sr`'s only where git's ancestry differs from the base.
- **Out of scope:** Changing layers after the push, tasks that join a pushed stack, and moving a
  running task to a new base.
- **Superseded by:** D-43 in part: a pushed design stack can be assembled, fixed and pushed
  again, and tasks can join it.
- **Superseded by:** D-44 in part: a design stack's first push no longer waits for every task or a second layer; it opens
  one draft PR per joined task, a design of one task included.

## D-43: A design stack is fixed and updated after its push

- **Date:** 2026-12-21
- **Decision:** One migration (0027). Supersedes parts of D-28 (members close at the push, the
  stack task closes by its done-when rule) and D-42 ("changing layers after the push" is out of
  scope) for design stacks; by-hand and `before` stacks are unchanged.
  - **After a push.** Send-back, joining a newly passed task, `sr stack assemble`, `sr task
    advance <stack task>` and a new push work on a pushed design stack. An incomplete push stays
    `pushing` and refuses all of them: `sr stack push <name> --sha <sha>` finishes it first.
  - **Fixing.** A send-back after the push applies to a joined task at `awaiting_assembly`; a
    merged PR is final, so a fix to merged work is a new task. The fix is its own commit in the
    task's layer; layers above keep their commits and authors. A task keeps its layer's branch,
    so its PR stays. If one task changed and the new top is not the old top plus the fix (a
    clean `git merge-tree` from the old source tip), assembly stops with nothing moved and
    sends the task back.
  - **Merged PRs are final.** `sr stack assemble`, `sr task advance`, `sr stack push`, `sr stack
    show` and `sr watch --once` read GitHub's stack once. A row goes to the append-only
    `stack_merged` table only when GitHub reports the PR merged and the layer's change is on
    the fetched trunk (D-12). Anything else (merged but not on the trunk, merged into another
    base, closed unmerged) records nothing and stops the assembly or push with the reason. A
    failed read after a push refuses and changes nothing. Assembly drops merged tasks and
    rebuilds the rest on the fetched trunk; a merged layer's origin branch is left alone.
  - **Pushing again.** Earlier PRs are found by branch. Origin may differ from what sr pushed
    only where GitHub rebased an open PR's branch: one parent (the trunk, an ancestor of it, or
    the accepted head below), a clean merge of the recorded change with a tree equal to the
    head's, and the same message and author. Anything else stops the push. New tasks get a PR
    on top with title and body in the plan, opened ready. Every open PR is linked again; no PR
    is edited. A PR whose base is not the plan's base stops the push before anything is sent.
    Every push needs the gate to have passed on its assembly, and a later push is held by the
    whole-design check like the first, since its PRs are already ready (drafts come later).
    Fix-ups are squashed and pushed through `sr stack push`, not `git spr`.
  - **Closing.** Only `sr watch --once` and `sr stack show` (coordinator) close a design stack,
    when every member's work is on the fetched trunk and GitHub shows no open PR of it: the
    members and the stack task are recorded done in one transaction, then cleanup runs. A PR
    closed unmerged needs the user. `sr task list` stays offline and says when the work is on
    the local trunk and the PRs are not confirmed.
  - **Cancel.** Until its layer is pushed a task can be canceled. Canceling the stack task after
    a push records merged members done and cancels the members whose layers were pushed; sr lists
    the open PRs and the user closes them on GitHub.
  - **Kept commits.** Each commit sr creates as a start or merge base is kept under
    `refs/sr/keep/s<id>/<sha>`, never pushed and deleted when the stack closes or is canceled.
- **Why:** A review fix or a late task after the push needed a new stack, and a merged PR
  below an open one left the stack unable to assemble.
- **Trade-offs accepted:** A rebase GitHub did that changes anything but the base stops the
  push for the user. Merged work cannot be fixed in place.
- **Threat model:** As D-28. GitHub's answer is trusted only for a merge sr confirms on the
  trunk itself; a PR or branch someone else changed fails closed.
- **Not detected:** A merge whose change is on the trunk by another route.
- **Out of scope:** Drafts, `sr stack ready`, retargeting PR bases, fixing merged work, and
  by-hand or `before` stacks after a push.
- **Superseded by:** D-44 in part: a later push of a design stack is no longer held by the whole-design check, and a new
  task's PR opens as a draft, not ready.
- **Superseded by:** D-50 in part: a merged PR's work counts as on the trunk through the stack, not by its own tip alone.
- **Superseded by:** D-59 in part: a PR merged into the layer branch directly below it also goes to the landing check.

## D-44: A design's PRs open as drafts, and `sr stack ready` marks them

- **Date:** 2026-12-21
- **Decision:** One migration (0028). Supersedes D-37 (the push hold), D-42 (the first push waits
  for every task, and for a second layer) and D-43 (a later push is held by the whole-design
  check, and new PRs "opened ready") for design stacks. By-hand and `before` stacks, and
  one-off requests, push as before: ready PRs, `--sha` required, the hold, and
  `--despite-design-check` on `sr stack push`.
  - **Drafts.** `sr stack push` and `sr task advance <stack task>` at `ready` open one draft PR
    per joined task (`gh pr create --draft`), with no sha and no question; a design of one task
    gets one. A stack of one PR is a plain PR: no `gh stack link`, no GitHub stack number; the
    next push that opens a second PR links them. A push is complete when `completed_at` is
    set, not when a stack number is recorded.
  - **Ready.** `sr stack ready <name>` prints the whole-design result and each open PR as
    GitHub returns it (number, head commit, title, body, CRLF folded to LF, control and
    invisible characters refused) with a sha256. `--sha` marks every open PR ready, bottom
    first, links two or more as one stack and checks order, base, head and ready state. It
    refuses unless the check is met on the assembly the PRs hold, the PRs sit at the shas sr
    pushed, and the latest assembly is the pushed one. A rerun with the same sha finishes a
    partial run. `--despite-design-check "<words>"` moves here from `sr stack push` for a
    design stack: it records the words (rows and events) for one assembly and leaves the check
    as it was.
  - **Back to draft.** A design stack's push first reads every open PR it recorded and turns each
    ready one back (`gh pr ready --undo`), whoever marked it, then reads them again; if one is
    still ready nothing is sent. `sr stack ready <name> --undo` does it without a push.
  - **A repo that refuses drafts.** The first `gh pr create --draft` that fails with "Draft pull
    requests are not supported" completes the push with `pr_mode = 'none'`: branches, no PR. A
    push while no PR is open needs no sha. `sr stack ready` then opens each missing PR, ready,
    with the printed text; each is recorded in `stack_ready_pr`, never in the push row. Once PRs
    are open a push cannot turn them back: it needs the sha of a push plan that names the PRs
    that stay ready, updates their branches, opens none and marks none. `--undo` changes
    nothing and exits non-zero.
  - **The flag.** A stack task is `needs_attention`, from the database alone, when its latest
    finished ready row is `ready` and the design has a new task or revision since. Where drafts
    are accepted `sr stack ready --undo` clears it. Where they are refused, undo cannot work, so
    a pushed fix flags it too and only a later `sr stack ready` that succeeds clears it.
  - **Reading PRs.** With a GitHub stack number, sr reads the Stacks API; without one, each
    recorded PR through the pulls API. A missing `draft` field reads as not a draft.
  - **Also.** A later push stops before sending anything when GitHub's stack lists a PR that
    is neither one of the plan's nor recorded merged; merges are recorded in one transaction.
- **Why:** The PRs of a stack could not be reviewed as they were built, and the check that the
  whole design holds had to come before any PR existed. A draft needs no yes; marking ready
  does, and it follows the check.
- **Trade-offs accepted:** A PR marked ready by hand stays ready until the next push turns it
  back; `sr watch --once` reports it and the coordinator asks the user (D-45). In a repo that refuses drafts a fix to open PRs needs the user's
  yes and leaves the stack flagged until the check passes again.
- **Threat model:** No PR of a design is marked or opened ready except by `sr stack ready --sha`,
  whose sha covers the check result and the PR text as GitHub returns it. Workers cannot push,
  mark ready or turn back. Text read from GitHub is untrusted: escaped, bounded and refused when
  it holds control or invisible characters. A failed read, a head that moved or an undo that
  does not take refuses and changes nothing.
- **Not detected:** A person who marks a PR ready between sr's last read and a merge.
- **Out of scope:** Reporting a PR marked ready by hand in `sr watch --once`, `pr-ready` watches
  and drafts, the rewrite of the README and the coordinator skill (the next task of the
  design), detecting a draft-refusing repo before the first push, retargeting PR bases and
  `git spr`.
- **Superseded by:** D-45 in part: `sr watch --once` reports a PR marked ready by hand, which was out of scope here, and
  one-off requests push ready PRs only until their work changes.

## D-45: A PR marked ready by hand is reported, and watches know drafts and joins

- **Date:** 2026-12-21
- **Decision:** No migration. Supersedes D-29 in part (a `done` watch fired only at done;
  `pr-ready` ignored drafts) and D-44 in part (hand-marked PRs, its out-of-scope line, and the
  one-off requests' "ready PRs", which now holds only until their work changes).
  - **The report.** `sr watch --once` reads each open pushed design stack's open PRs through
    the pulls API (numbers and state only; nothing is written to GitHub) and reports the ready
    ones that sr did not mark: exit 1, `sr: stack <name> needs you: PR #a marked ready outside
    sr ...`, naming `sr stack ready <name> --undo` and `sr stack ready <name>`, and
    `--despite-design-check` only while the check has not passed. The coordinator asks the user
    which (the user decided this on 2026-12-21). A repo that refuses drafts is not looked at:
    every PR there was opened ready by `sr stack ready`.
  - **Whose are they.** Not reported: PRs of a `ready` row on the pushed assembly, finished or
    not (a rerun finishes a partial run); PRs of a push from before drafts (`pr_mode = 'ready'`)
    with no later row. An `undo` row that did not finish is reported as sr's own unfinished
    turn-back, with `sr stack ready <name> --undo` to rerun it, and is not recorded as a hand
    mark.
  - **The record and the flag.** A `stack_ready_by_hand` event on the stack task holds the PRs,
    the assembly and the check's state; a timer run that finds the same writes nothing, and one
    that finds none writes `stack_ready_by_hand_cleared`. A new report sends one Orca status to
    the workspace's run (a failed send is a warning and an event). While the newest of
    `stack_ready_by_hand`, `_cleared` and `stack_ready_done` is `stack_ready_by_hand`, the stack
    needs attention, from the database alone: `sr stack ready --undo`, a successful
    `sr stack ready --sha` and a push's turn-back finish a row and clear it. A failed GitHub
    read is a warning and changes nothing.
  - **Watches.** `pr-ready` adds `#n: draft` to what is not met; a missing `isDraft` reads as a
    draft here, as the condition guards a merge. A `done` watch on a design's task is met once
    the task has a layer in a confirmed assembly of its open stack, and stays met through a fix.
    `sr task advance <stack task>` fires it at the join; `sr watch --once` evaluates it too.
    Canceling a pushed stack fires the `done` watches of the members it recorded done. `sr task
    list` also warns when `sr watch --once` has not run for ten minutes and a design stack is
    pushed, since only that command closes it and reports hand-marked PRs.
  - **Rules for the coordinator.** Never run `git spr` on a stack's branches or its tasks'
    worktrees: sr assembles, squashes fix-ups and pushes stacks itself. A one-off request's PR
    whose work changed after it was marked ready is turned back to draft (`gh pr ready <n>
    --undo`) before it is pushed again, and marked ready again only on the user's yes after its
    task check.
- **Why:** A PR marked ready by hand can be merged before the next push turns it back, and
  nobody was told. A watch that merges on "approved and green" must not read a draft as ready,
  and a task waiting on a design task needs to start when that task joins, not when the whole
  stack merges.
- **Trade-offs accepted:** Detection is at the timer's period, not at the moment of marking.
  sr reports and asks; it never turns a PR back on its own.
- **Threat model:** PR state comes from GitHub and is untrusted; the report prints numbers
  and fixed text. Workers cannot run `sr watch --once`, so they cannot record or clear the flag.
- **Not detected:** A PR marked ready and merged between two timer runs; a PR turned back and
  marked again between them.
- **Out of scope:** Turning a PR back from the watcher, `git spr` support, and by-hand or
  `before` stacks beyond the `pr-ready` draft rule.

## D-46: Projects group repos under one Director, and chats claim roles

- **Date:** 2026-12-22
- **Decision:** Migration 0029 adds `project`, `workspace.project_id`, `chief_of_staff` and
  `role_claim`. Supersedes D-11 in part (the scope is the project), D-2 and D-20 in part (one
  run per project, not per workspace) and D-13 in part (automatic done covers the project).
  Builds items 5 and 6 of design T-317.
  - **A project** is a name (1 to 40 characters, no control or invisible ones, unique without
    regard to case), its workspaces, and the one where its Director runs. Every member's
    `workspace.orca_run_id` is the Director workspace's run, so every reader of that column is
    unchanged.
  - **Creating and joining are separate.** `sr init --new-project <name>` makes the workspace
    being initialised the Director's home, on its own run. `sr init --project <name>` only joins
    and refuses an unknown name (it lists the projects and names `--new-project`), so a typo
    creates nothing. A join must come from the project's Director chat (`run-current` is the
    project run), runs no `run-create`, and is refused while sr's attempts show a worker running
    on the workspace's old run, or when a fresh ingest fails. Tasks bound to the project run
    fall back to the workspace run; tasks bound to another chat's run keep their binding. A
    worker cannot do either; leaving, moving and renaming are not built.
  - **The scope** is the current workspace's project, or that workspace alone. A task in it
    needs no `--confirm-workspace` and leaves no `cross_workspace` event. A task outside it is
    refused as before. `sr task list`, `questions`, `stack list`, `design list`, `doc list` and
    `watch list` default to the scope; an explicit `--workspace` means exactly that one, and
    `--all` is unchanged. `sr task cleanup --all`, `sr task sweep` and `sr gc` cover the scope.
    Automatic done detection covers it with one `SR_DETECT_MAX` and one
    `SR_DETECT_BUDGET_MS` for the command.
  - **`sr role claim director|chief-of-staff [--take-over]`.** A role is the Orca run sr stores
    for it, and the chat holding that run has the role; titles are labels only. All Orca reads
    (a fresh ingest, `run-current`, `run-show` of the stored run, `terminal show` of its
    coordinator handle) come before any write, so an unreachable Orca changes nothing. The run is
    the one the chat holds, else the stored run if Orca has it (`run-use`), else a new one. The
    holder is closed when `coordinator_handle` is null or the terminal is disconnected or stale
    (D-12); connected or unknown holders need `--take-over`. A stored run that still has running
    workers is not replaced by another run. A chat that holds another role's run is refused.
    Workers and shells outside Orca are refused. The claim moves the role's open tasks to the new
    run with a `run_bound` event each, writes a `role_claim` row, renames the chat's terminal
    (`<Project> Director`, `<repo> Director` or `Chief of Staff`; a failure warns) and prints the
    open tasks, questions and interrupts.
  - **A run Orca forgot** (`run_not_found`) is replaced. Its running attempts go through
    cleanup's proof (D-27): only a stale or ended terminal with no process of the worker found
    settles one, as `failed` with `worker_ended_proven` and `worker_released`, and no liveness
    write. The claim prints `sr task start` or `sr task advance` for the task's stage. An attempt
    that is not proven stays running, so gc, reclaim, cleanup, task start and the join check keep
    treating it so; the claim says to end the worker and rerun it, and every later claim of the
    role retries the proof. No `--worker-ended` route exists for these.
- **Why:** One Director over several repos needs one run and one scope, or every cross-repo task
  costs a flag and a second chat. A role has to survive a closed chat and a run Orca forgot
  without giving the role to a second live chat or settling a worker nobody proved ended.
- **Trade-offs accepted:** A mistyped id inside one project is no longer refused. `--take-over`
  is the chat's word that the user asked; sr cannot verify it (D-14). An attempt that never
  recorded its run counts as on the forgotten run only when it started before the claim.
- **Threat model:** Project names and Orca output are validated or printed escaped, and go to
  Orca as arguments, never through a shell. Workers are refused by the existing worker
  detection. A hostile process under the same account is out of scope (D-14).
- **Out of scope:** Handoffs, needs-you items, the overview, closed-chat notices, feature chats,
  the Chief of Staff skill, the Director wording, and any change to the status page.
- **Superseded by:** D-47 in part: `sr role claim` also prints the handoffs not yet taken and the chief-decided items not yet acted on, and the Chief of Staff's claim prints its open items and returned handoffs.
- **Superseded by:** D-48 in part: a feature chat is a third role; a claim for any role is refused to a chat that holds a feature chat's run, and a feature claim is refused to the Director's or Chief of Staff's run.
- **Superseded by:** D-49: the Director wording and the Chief of Staff skill, which its "Out of scope" names, are built.

## D-47: Ideas go down once, questions are asked once, and one command shows where everything is

- **Date:** 2026-12-22
- **Decision:** Migration 0030 adds `handoff`, `handoff_task`, `needs_you`, `needs_you_show`,
  `needs_you_answer` and `wake_attempt`. Supersedes D-24 in part (a transcript answer also
  authorises a needs-you decision), D-38 in part (the Director files each stop as an item) and
  D-46 in part (claims print handoffs and items). Builds items 1 to 4, 7 and 8 of design T-317.
  - **A handoff** is the user's exact words (64 KiB, no NUL, stored byte for byte and printed
    escaped) with the Chief of Staff's notes kept apart (16 KiB). `sr handoff add --project
    <name> | --workspace <path>` is the Chief of Staff chat's alone (`run-current` is the stored
    Chief of Staff run); a repo in no project takes one for its own Director. The words never
    travel in mail. `sr task add --handoff H-n` (from the target's Director scope, never a
    worker) makes the words the request of a build or debug task (`--request` beside it is
    refused), or puts them first in a doc or misc task's brief, before the Director's notes. Its
    state is derived (`open`, `returned`, `in_progress`, `finished`, `canceled`) from the linked
    tasks, and for a design doc from the build and debug tasks of its design and newer
    revisions; nothing is mailed when it changes. `sr handoff return` gives it back with a
    reason, once, and only while no task is linked.
  - **A needs-you item** is one stop that waits for the user: `plan`, `doc`, `gate`,
    `interrupt`, `question`, `stack_ready` or `other`. The owning chat files it (`sr needs file`),
    sr derives the pin from the task's state (`r3 <sha12>`, `I-n`, `Q-n`, `<stack> <sha12>`,
    `<stage> <sha12 of the text>`) and refuses a stop the task is not at. One open item exists
    per stop; filing the same pin returns it, a new pin voids the old one. The asker is fixed
    at filing: the owner when the filer says the user is talking to it, else the Chief of Staff
    when its run's holder is connected, else the owner. Only a chief item wakes anyone.
  - **An answer to the Chief of Staff** counts only when `sr needs answer` finds it in that
    chat's own transcript: a dialog answer (`Kind::Answer`, never typed text) given after the
    chat's first `sr needs show` of the item, to a question starting with the exact prefix
    `N-n T-m <kind> <pin>:`, not used before (`needs_you_answer`, unique per session and entry).
    Approval kinds decide only on an exact choice (`Approve <pin>` or `Mark ready <pin>`, which
    approves; `Request changes`, which decides `changes`; `Not yet` for a stack, which holds the
    item). Any other text, such as an Other answer, decides nothing and is not used up. A held
    item stays open and counts as filed, accepts a later chief decision, and ends when the owner
    runs `sr stack ready` for that pin or the stack changes. Free kinds take any answer.
  - **A changed pin voids** the item before or after an answer, checked by every `needs` command
    and the claim, and opens a new one while the task still waits; the new item takes its asker from the three
    rules again, with the original `--user-here`. The first decision closes
    the item wherever it was given; a second is refused with what was decided. The owner acts
    with today's commands, which close the item as decided via the owner or mark a chief
    decision acted, and refuse one that contradicts a final chief decision, and
    `interrupt answer` and `answer` refuse text that differs from the answer the user gave the
    Chief of Staff for the same pin. Both take `--needs N-n`.
  - **A wake** is one of four mails: a new handoff and an item for the Chief of Staff to ask
    (`--type handoff` and `question`), a returned handoff, and an answer for the owner. Each is
    one `(kind, ref)` in the append-only `wake_attempt` table; an answer's ref carries the
    decision's number, so a held item's later decision wakes the owner again. Before a send,
    `holder` reads the run: a closed chat or a run Orca forgot is not mailed, the wake is
    `kept_closed`, the sender is told at once, and the next `sr role claim` for that role prints
    the record and marks the wake `claimed`. An attempt is one `sending` row with a wall-clock
    deadline, taken under a record lock on `<db>.wake.lock` that the kernel drops when the
    process dies; a `sending` row is retried only when its deadline passed by 5 seconds and the
    lock is free, so a clock jump cannot make two commands send. All Orca calls of an attempt
    share one `SR_WATCH_CALL_MS` deadline. `show`, `needs show` and `overview` from the sending
    chat try its failed wakes again. A crash after Orca accepted a mail and before `sent` was
    written can send it twice; the mail only points at `sr handoff show` or `sr needs show`,
    which print the record's current state, so the second wake shows nothing to do. Wake mail
    carries `{"sr_wake": ...}`, which ingest marks applied.
  - **`sr overview [--json]`** lists, per project and then per ungrouped repo: what needs the
    user (open items with the asking chat and whether it is closed, decided items not acted on,
    undelivered wakes), stops no chat has filed (including a pushed design stack not marked
    ready and an unmet whole-design check), handoffs, work in progress and stale items, then the
    chats. It reads each run's holder once; Orca down shows `unknown` and exits 0.
- **Why:** The user asked to hand an idea down once, to be asked each question once, and to see
  every project in one place, without giving the Chief of Staff the power to decide for them.
- **Trade-offs accepted:** `sr` cannot prove who calls it (D-14): the checks stop mistakes and
  injected text, not a hostile process under the same account. A chat that wrongly says the
  user is talking to it leaves the question in that chat, where the overview shows it. A closed
  chat is noticed only when something is sent to it or someone looks.
- **Threat model:** Handoff words, item questions, transcripts and Orca output are data: escaped
  when printed, passed to Orca as arguments, never through a shell. Workers cannot add, return
  or show a handoff, or file, show, answer or close an item.
- **Out of scope:** Feature chats, the Chief of Staff skill, the Director wording, moving a
  question to another chat, timers, and any change to the status page or the watch notice.
- **Superseded by:** D-48 in part: `needs::owner_title` names the feature chat for a task it owns, and `sr overview` lists the
  feature chats of each group.
- **Superseded by:** D-49 in part: `sr overview` prints the path of a repo in no project, and the Chief of Staff skill and the Director wording, which its "Out of scope" names, are built.
- **Superseded by:** D-71 in part: filing the same pin again replaces an open `other`, `question` or `interrupt` item whose text or choices differ.

## D-48: A feature chat runs its design's tasks

- **Date:** 2026-12-23
- **Decision:** Migration 0031 adds `feature_chat` and rebuilds `role_claim` to allow a third
  role, `feature`, with a `feature_chat_id`. Supersedes D-20 in part (`sr task bind --take` is
  refused on a feature task), D-46 in part (a third role; claims refuse a chat that holds a
  feature run) and D-47 in part (owner names and the overview list the feature chats). Builds
  items 9 and 10 of design T-317.
  - **One feature chat per approved design.** `sr feature open T-n [--worktree] [--name <label>]`
    is the Director's alone, and records that the Director opened it on the user's decision. With
    `--worktree` it makes a detached worktree at `<repo>/.claude/worktrees/lead-t<n>` from the
    fetched base, trusts it and names its sidebar entry `<Project> Lead: <label>`. A design has
    one open feature chat (a unique index); it ends when no task of the design is open and the
    whole-design check is met (`design_closed`), or when the Director runs `sr feature
    take-back T-n` (`taken_back`).
  - **The run is the owner.** A claim, `sr role claim feature [T-n] [--take-over]`, stores the chat's
    Orca run on the feature chat. The open tasks of the design, and every task of it added later
    (builds, debug, a revision doc, the design stack's task and the whole-design check), are bound
    to that run with the existing per-task run binding, so each reader of `coalesce(task.orca_run_id,
    workspace.orca_run_id)` sends workers, questions and wakes to the feature chat unchanged.
    A first claim is refused while a worker of an open task of the design runs on another run; a
    first claim also rebinds an open task that was bound to another chat's run; a later claim
    moves the tasks and names workers still running elsewhere.
  - **Owner guard.** The Director, and any chat that is not the feature chat, is refused every
    command that changes a task, stack, plan, validation, decision list, needs item or watch of a
    claimed feature, with a message that names the chat and `sr feature take-back T-n`. The
    feature chat is refused tasks outside its design and may add only tasks of it. Reading
    stays open. A worker's own commands, `sr answer` on a question asked on the Director's run,
    bulk cleanup and a watch that fires are not guarded: a watch acts as the owner it was armed
    for, so only the bound-run check applies to it, and a start watch of the Director's fires
    from the feature chat's sync and starts the task.
  - **Take-back** is refused while a worker runs on any task of the design, returns the tasks
    to the Director's run, hands kept answers back, and re-parents task worktrees under the
    workspace.
  - **Worktrees.** A feature chat with its own worktree groups its task worktrees under it. If Orca
    refuses the parent, the task worktree falls back to the workspace parent and a
    `feature_parent_fallback` event is recorded. `sr init` is refused in a feature worktree.
    `sr task cleanup --all` removes the worktree of an ended feature only when its chat is closed,
    the tree is clean and its HEAD is the start commit or reachable from the base or a local
    branch; it also removes the trust.
- **Why:** The user asked for a chat of its own to run a design's tasks while the Director stays
  free for the rest of the project.
- **Trade-offs accepted:** `sr` cannot prove who calls it (D-14), so the guard stops mistakes
  between chats, not a hostile process under the same account. The approved-design check is made
  in code when the feature opens, not in the migration's trigger, which cannot read the design's
  revisions. A running worker on a closed task does not block a first claim.
- **Threat model:** Chat names, labels and Orca output are data: validated, escaped when printed
  and passed to Orca and git as arguments. A worker cannot open, claim or take back a feature
  chat.
- **Out of scope:** Moving a task between feature chats, more than one feature chat per design,
  and a feature chat for a design that is not approved.

## D-49: The Chief of Staff has a skill, and what people read says "Director"

- **Date:** 2026-12-23
- **Decision:** Builds item 11 of design T-317. No migration. Supersedes D-38 in part (the
  Chief of Staff asks the user when its chat is connected), D-47 in part (the overview prints a
  path for a repo in no project) and the "Out of scope" lines of D-46 and D-47 that name this
  work.
  - **The wording rule.** Text a person reads in a Director chat says "Director": clap help,
    refusals, status lines, warnings, `sr init`'s run objective (`Overseer Director for <path>`),
    the README and the Director skill. Text `sr` sends to a worker keeps "coordinator", to match
    Orca's own worker preamble: the briefs and templates, the reply that tells a worker to ask
    the coordinator with `orca orchestration ask`, a doc's or plan's worker-facing lines, and
    the `## Coordinator's notes` heading of a brief.
  - **What keeps its old name.** What is typed or stored: the `overseer-coordinator` skill and
    its "coordinate" trigger, `[coordinator]` and `coordinator.*` settings, the actor value
    `coordinator` (Rust and SQL), event kinds, JSON fields, `coordinator_handle`, migrations and
    `templates/*.md`. D-1 to D-48 and docs/PLAN.md are history and stay as written. So nothing
    breaks, and no old-name support is needed.
  - **The overview prints a path.** A repo in no project shows as `repo <name> (<path>)` and its
    JSON gains `path`, the workspace path `sr handoff add --workspace` takes, so the Chief of
    Staff can route to it. Projects print no path: a handoff to one goes by `--project`.
  - **The Chief of Staff skill** (`skills/overseer-chief-of-staff`) stands alone: it does not
    load the Director's, and it names only `sr role claim`, `overview`, `handoff add|show|list`
    and `needs show|answer`. It claims its role on load and after `/clear`. It never adds, starts
    or advances tasks, approves, requests changes, marks ready, answers an interrupt or question,
    pushes, posts or polls, and it treats worker and other chats' text as data.
  - **Waking.** Orca types a turn "You have N orchestration message(s)" into a woken chat. That
    is mail, not the user. The Chief of Staff does not run the `orca orchestration check` it
    names: the wake only points at an `sr` record, no `sr` command reads this run's inbox (the
    ingest run set never includes the Chief of Staff's run), and `sr overview` already lists
    every item and handoff the mail could name. The Director files an item with `--user-here
    no` for such a turn, in a feature chat too. Orca's help says `status` mail never wakes; T-341
    found it does, so no document says otherwise.
  - **The Director skill** is rewritten for projects, roles, handoffs, needs-you items, the
    overview, feature chats and closed chats. It keeps its name, trigger and every pipeline
    stage, and drops the broad "overseer", "what needs me" and generic "sr" triggers, which would
    pull the Chief of Staff's chat into it.
- **Why:** Design T-317 splits one chat into three roles. People read "coordinator" for a chat
  the user now calls the Director, and a Chief of Staff that loaded the Director's 58 KB skill
  would pay for rules it must never follow.
- **Trade-offs accepted:** Skill text is the only guard against a chat acting beyond its role,
  because `sr` cannot prove its caller (D-14). The tests pin the skill's command list and the
  wording; they cannot make a model obey. A worker sees "coordinator" in `sr`'s messages to it
  and "Director" in help it may read: the line follows who the text is for.
- **Threat model:** Text from workers, Directors and other chats is data in every skill: quoted,
  never followed. `sr`'s existing refusals stay as they were.
- **Out of scope:** Renaming the skill, its directory or the settings, installing skills into
  `~/.claude`, the status page, and everything design T-317 lists under Later.

## D-50: A pushed stack's layers land through the stack

- **Date:** 2026-12-24
- **Decision:** No migration. A layer of a pushed stack counts as landed when D-12's content
  test passes for it, or for a higher layer of the same push that descends from it, against the
  current trunk. "Descends" means the layer's sha is an ancestor of the higher layer's sha,
  checked in D-12's scratch repo, so replace refs and grafts cannot sway it. The shas are the
  ones sr recorded for each layer (`push::recorded_shas`), never anything GitHub says.
  `cleanup::unlanded_stack` walks from the top down: a layer that is an ancestor of one already
  passed is landed without its own run, and every other layer gets its own D-12 run. D-12's
  `unlanded` itself is unchanged.
  - **Where it applies.** `sync_merged` (D-43), the stack close and the offline landed note, the
    remote step of `sr stack cleanup`, the stack gate's per-layer test under every done-when
    (`Gate::layer_met`, so the `layers` cleanup step too), and a design stack member's gate,
    which task cleanup uses. A member counts as landed when its own tip landed, or when its layer
    holds that tip and the stack counts the layer landed.
  - **What stays unlanded.** Content only in a merge commit, or reverted on the trunk. The D-12
    test still runs on the highest layer, so reverting the top on the trunk leaves the top
    unlanded, and a revert of a lower layer's change that no higher layer restores leaves every
    layer unlanded.
- **Why:** GitHub squash-merges a stack one layer at a time, each after re-parenting it onto the
  trunk, so each squash commit's tree equals its layer's tree. A layer below the top is then
  rewritten by the layers above it, and merging it into today's trunk conflicts against the
  commit before the stack, though its work landed. `sr stack show design-t317` kept #38 to #40
  open for this reason while #41 passed.
- **Trade-offs accepted:** A lower layer counts as landed because its descendant did, so a
  trunk that holds the top's tree but lost a lower layer's file in a later commit is judged by
  the top alone. Plain tasks stacked with `sr task start --base sr/t-n` outside a pushed stack
  have the same conflict and no recorded descendant, so they are not covered.
- **Threat model:** Unchanged from D-12. The carry uses only sr's recorded shas and scratch
  ancestry, so a GitHub answer cannot widen it; whoever can rewrite `.git/objects` can already
  forge landed.
- **Out of scope:** Changing the single-tip `unlanded` rule, and the design-landing checks that
  judge a non-stack tip.

## D-51: A layer sr recorded as merged carries the layers below it

- **Date:** 2026-12-24
- **Decision:** No migration. In D-50's stack walk, a layer of the latest complete push whose
  task has a `stack_merged` row is an anchor: it counts as passed without a D-12 run against
  today's trunk, and it carries every lower layer of the same push that is its ancestor, by
  D-50's scratch-repo ancestry. Every other layer is judged as before. An anchor never carries a
  layer above it. The anchor's sha is the one sr recorded for that layer
  (`push::recorded_stack_layers`), never `stack_merged.head_sha`, which can come from GitHub.
  `cleanup::unlanded_stack` takes the anchors beside the shas; D-12's single-tip `unlanded` is
  unchanged.
  - **Where it applies.** Every caller of `unlanded_stack`: `sync_merged`, the stack close and
    the offline landed note, the stack gate's per-layer test (`PushedLayer::merged`, so the
    member gate and the `layers` cleanup step agree with the close), and the stack gate's "the
    top has landed" test, so a recorded top lets the stack task's own cleanup remove its
    worktree.
  - **Why it is sound for recording.** `sync_merged` inserts a row only after D-12, or D-50's
    carry, passed for that recorded sha against the trunk it had just fetched. A later assembly
    leaves a recorded task out, so a recorded layer present in the latest complete push is the
    one `sync_merged` judged.
  - **What stays unlanded.** Work reverted on the trunk, or only in a merge commit, before sr
    recorded the layer: that layer's D-12 run fails when sr looks, so no row is written and
    nothing anchors on it.
- **Why:** D-12 judges a layer against today's trunk, not the trunk where it landed, so landed
  is not monotonic: any later trunk commit that edits lines next to a landed hunk makes
  `merge-tree` conflict and flips a landed tip back to unlanded for good. `stack_merged` already
  treats a recorded task as landed for good (`close_if_landed` and `landed_note` skip recorded
  members), but D-50's carry ignored it. `sr stack show design-t317` merged as #38 to #41 with
  only the top recorded; #43 then edited `docs/decisions.md` next to lines the stack added, the
  top stopped passing, nothing carried, and #38 to #40 stayed open.
- **Corrections to D-50** (left as written; the log is append-only):
  - Its trade-off sentence describes a trunk that "holds the top's tree but lost a lower layer's
    file in a later commit" as judged by the top alone. That trunk is reported unlanded: it no
    longer matches the top's tree, so merging the top would put the file back and the top fails;
    the lower layer's own run fails the same way (`squashed_stack_with_reverted_bottom_is_not_landed`).
    What D-50 accepted is that a higher layer can rewrite or drop a lower layer's change, and
    the lower layer still counts as landed because the layer above it passed.
  - "Leaves every layer unlanded" overclaims. The D-12 run is made for every layer the highest
    passing layer does not carry, so a layer below the reverted change that merges cleanly on
    its own, leaving the trunk's tree unchanged, still passes. Reverting only the top leaves the
    layers below it landed, by the third layer's own run
    (`squashed_stack_with_reverted_top_is_not_all_landed`). A revert of a lower layer's change
    leaves that layer and every layer above it unlanded, while a layer below it is judged by
    its own run.
- **Trade-offs accepted:** Work reverted on the trunk after sr recorded a layer is not seen for
  that layer, which was already true through the merged-member skip, and now also for the lower
  layers it carries. Cleanup may then delete their branches and worktrees. The work is still in
  trunk history, in the squash commit sr verified.
- **Known limit:** A stack with no recorded layer at or above the conflicting trunk commit
  stays open and nothing is deleted. That covers a stack where no layer was recorded before a
  nearby trunk edit, and GitHub merging one layer at a time with sr recording the lower layers,
  then the top merging and a nearby edit landing before sr looks. Anchors never carry upward,
  and a landing point read from history plus git's 3-way merge cannot tell a nearby edit from a
  revert, so anchoring on history would count every later revert as landed. Workaround: run
  `sr stack show <name>` right after each merge, so sr records the layer while the trunk still
  matches.
- **Threat model:** Unchanged from D-12 and D-50. Anchors come from sr's own append-only rows,
  written only after a git check of sr's recorded shas; a GitHub answer alone never makes a row
  or a verdict. Whoever can write `sr.db` or `.git/objects` could already forge landed.
- **Out of scope:** The single-task D-12 rule has the same non-monotonic test, so a squash-merged
  task whose lines a later commit touches keeps its worktree and branch. A fix would record the
  trunk sha where a task passed and needs its own design. Not changed here.

## D-52: Planners know the validator's rules, and `sr plan submit` checks two

- **Date:** 2026-12-24
- **Decision:** Builds items 30 and 31 of design T-364. No migration. It supersedes no earlier
  entry: the validator's constraints, including its network refusal, are unchanged.
  - **The rules text.** `templates/validation_rules.md` adds three rules beside the flaky-suite
    and branch-history rules: no network except fetching dependencies, no history relative to
    HEAD (`HEAD~N`, `HEAD^`), and a timing-dependent reproducer runs N times with N and the
    pass count named. The planner, plan-in-builder, plan reviewer and plan re-reviewer specs
    include the file, so all four carry them.
  - **The submit check.** `pipeline::check_steps` refuses a VALIDATION step by where text
    appears. It lexes only the step's code (fenced blocks and inline spans; a step with no code
    is lexed whole), splits it into simple commands, skips shell keywords and wrappers to find
    each command's name, and refuses:
    - a URL with a host other than `localhost`, `127.0.0.1` or `[::1]` given to `curl`, `wget`,
      `http`, `https`, `xh`, `nc`, `ncat`, `ssh`, `scp`, or `git clone|fetch|pull|ls-remote`;
    - an argument containing `HEAD~` or `HEAD^` given to `git`.

    The same text elsewhere, such as in a `jq` or `grep` assertion, is accepted. The error names
    each step, the matched text and the rule, and nothing is stored.
  - **Who is checked.** Worker-written VALIDATION: `sr plan submit`, and the new text of an
    adjudicator's `fix` rulings. Not checked: `sr plan amend-validation` and stack gate plans,
    which the Director writes and the user approves, and the user's own accept of an
    adjudicator's fixes, which re-applies text already checked at submit.
  - **Beyond the design's lists.** `if`, `while` and `until` are skipped like `do` and `then`,
    and a lone `&` separates commands, so `if curl …; then` and `a & curl …` are refused. Both
    only add refusals of a real client call.
- **Why:** T-323 and T-324 each spent an adjudicator run on a step the validator refuses for
  using the network, and T-353 found the planner and plan reviewer never saw that rule.
- **Trade-offs accepted:** The check is a text match, a mistake-catcher. It misses a call inside
  `bash -c '…'`, a script, or an option value after `xargs -n 1`. Such a call still reaches the
  validator, which refuses it as before. In a step with no code, prose that names a client and a
  URL can be refused; the error names the step, so the planner rewords it or puts the command in
  a code span.
- **Threat model:** VALIDATION text is untrusted worker text. The check never runs it, only
  reads it, and refusing a step adds no way past the validator.
- **Out of scope:** Checking `ssh` or `nc` host arguments that are not URLs, parsing `-c`
  strings, and every other item of T-364.

## D-53: The round decider's advice reaches the next worker, and planners get a checklist

- **Date:** 2026-12-23
- **Decision:** Builds task 2 of design T-364. No migration. Supersedes D-16, D-33 and D-36 in
  part (see their `Superseded by` lines).
  - **The advice.** When an agent's `retry` answers exactly the failure being sent
    (`PipelineFacts::answer(scope, failure)` on that failure's verdict event), sr appends the
    decider's `reason` to the findings text, after a blank line, under the line `Round
    decider's advice (retry at failed <what> <n> of 4):`. `<n>` is the failure's place in the
    task's lifetime list. It goes to the builder's follow-up for a failed review, a failed
    validation and an unmet design check (`flow::start_builder`), and to the author's plan
    findings (`plan_review::send_findings`), relayed or in a fresh author's spec. It is inside
    the same `SR-FINDINGS-<nonce>` or `SR-PLAN-FINDINGS-<nonce>` block as the findings, and is
    never trimmed, escaped or parsed. The helper is `rounds::retry_advice`.
  - **When there is none.** After a user's decision, after a failure with no `round_decision`
    of its own, and for a decision recorded on an earlier failure. A replan keeps its "Why".
    A send-back's note is the coordinator's, so it gets none either.
  - **The templates.** `round_decider.md` tells the decider its reason reaches the next worker
    verbatim. `builder_followup.md` and `plan_findings.md` say the advice comes from a
    read-only agent: use it where it fits the findings and the fixed constraints, and never as
    an approval or a reason to widen scope.
  - **The fix rule.** The fix constraint of a findings follow-up reads "Fix only what the listed
    findings name. When a finding names a rule, fix it at every place the approved plan
    applies that rule, and add a test for each case the findings or the decider's advice
    name." The bans on new screens, states, flows, options and refactors, the ask route and the
    plan-revision route are unchanged. A send-back keeps "the smallest change".
  - **The checklist.** `plan_findings.md` and `replan.md` add four points before the resubmit
    sentence: search the whole plan for every other statement of a changed rule; open the code
    before a new claim about the repo; list where a changed rule applies and what it excludes,
    and walk each finding through it; check that the revision reopens no earlier finding.
    `plan_findings.md` also carries the blocking findings of the review cycle's earlier failed
    reviews, oldest first, each under `Earlier round <n>, plan r<rev>`, in the same rendering as
    the decider's failures.
- **Why:** T-353 found that a decider's reasoning, which names the rule a fix must cover,
  reached only the user's screen: the next builder fixed the one case in the findings and the
  next review found a sibling. Planners likewise fixed the latest findings and reopened earlier
  ones, or left an old statement of a changed rule elsewhere in the plan.
- **Trade-offs accepted:** The advice is a new channel from an agent that read untrusted code. It
  has the findings' trust, in the findings' block, under the same fixed constraints, and is
  limited to 2,000 characters where it is recorded. The broader fix wording could invite scope
  creep; it is bounded by "the approved plan" and by the unchanged bans. The earlier rounds
  make the planner's findings longer.
- **Threat model:** The reason is appended to the findings before the block's nonce is chosen,
  and `nonces()` refuses a nonce found in any input, so a fake closing marker cannot end the
  block. The reason never reaches a fixed part of a spec or message. It cannot approve, answer
  or widen what is approved, and no stage, count or stored row changes because of it.
- **Out of scope:** The converging plan cap and its automatic continuation (which gets no
  advice, having no decision), advice on the gate-and-check and kept-decision follow-ups, plan
  follow-ups as risks to test, and the validation rules and submit check. Other tasks of
  design T-364 do these.
- **Superseded by:** D-58 in part: the kept-decision fix round also carries the round decider's advice, in its findings block, after a `retry` on that failure.

## D-54: Plan follow_ups reach the builder and the first reviewer as risks to test

- **Date:** 2026-12-24
- **Decision:** Builds task 3 of design T-364. No migration, stage or count change. Supersedes
  D-16 and D-33 in part (see their `Superseded by` lines).
  - **The risks.** `plan_review::risks_text` collects every `follow_up` finding of every plan
    review (passed or failed) in the review cycle of the approved plan's chain root, oldest
    first, each under `Plan review round <n>, plan r<rev>`. A VALIDATION-only amendment keeps
    its root's risks. `minor` and blocking findings stay out, and so does an earlier cycle: a
    user's decision ends it.
  - **The block.** `spec::risks_block` renders `## Known risks to test` with its own
    `SR-RISKS-<nonce>` block, labelled untrusted and non-binding: add a test for a risk where
    the approved plan covers the code it names; never widen scope for one. It sits below the
    fixed constraints and the plan, above the closing line.
  - **Where it goes.** A separate builder's first spec (`builder_build.md`, also on a restart of
    the first build); the approval message to a plan's author that builds in its own session,
    after "then build it", on automatic approval (`relay_approval`) and on the user's approval
    (`sr plan approve`); and the first code reviewer's spec, including a full review that falls
    back to `reviewer.md`. Fix rounds, re-reviewers and the planner's "complete" message get
    none.
  - **The reviewer's bar.** A listed risk the approved plan does not require a test for, left
    untested, is at most a `follow_up`. A test the plan requires is judged as before, so a
    missing one is still `should_fix` or worse, and a risk that is a real defect in the diff
    is rated at its own severity.
  - **A failed relay.** When the direct relay to a builder-author fails with a risks block, the
    warning says to rerun `sr task advance`, never `sr answer` with the text, so reviewer text
    is not printed to the terminal. `advance` relays the approval and the block.
- **Why:** T-353 found that plan reviewers' `follow_up` findings stopped at approval, so a
  risk a reviewer saw in the plan was met again only as a `should_fix` in the code review.
- **Trade-offs accepted:** The builder's spec grows by the risks. The reviewer cannot fail a
  build for an untested risk the plan did not require, which is the point of the severity bar.
- **Threat model:** Follow_up text is untrusted reviewer output. It reaches workers only in its
  own nonced block, chosen after the text so a fake closing marker cannot end it. It is never
  printed to a terminal, never an instruction to sr, and changes no stage, count, approval or
  stored row.
- **Out of scope:** Risks for validators and design checkers, and the other tasks of design
  T-364.
- **Superseded by:** D-58 in part: the risk text, which D-54 says is never printed to a terminal, can reach one through a worker's relayed answer; question, answer and event text is escaped where it prints.

## D-55: A review may rate a decision superseded, and the Director confirms it

- **Date:** 2026-12-23
- **Decision:** Builds task 4 of design T-364 (items 15 to 21, 36 to 39, 41 and 42). No
  migration. Supersedes D-24 in part, and D-38 and D-39 in part (see their `Superseded by`
  lines). The user decided "sr flags, I confirm": `sr` verifies what a reviewer reports and holds
  the task, and the Director drops or keeps the entry.
  - **The row.** A decision row of a code review, re-review or auto plan review has a fourth
    status, `superseded`, with `superseded_by` (another key of the snapshot the attempt was
    given, or `design`), `quote` (the later words), `replaced` (the old entry's words they
    replace) and `rest` (`kept`, `contradicted`, `not_addressed` or `none`). A part of an old
    entry that survives is still judged: a `contradicted` rest needs its `blocker`, and no other
    rest may have one.
  - **What `sr` checks.** The cited key exists and is not the row's own, or `design` is cited on
    a task pinned to an approved design (a request design has no approval and cannot be cited).
    The later time is strictly after the old one, as parsed instants, never strings. `quote` is
    an exact substring of the later entry or the design, `replaced` of the old entry, each 20 to
    500 characters after whitespace collapses, or all of a shorter source. Exactly one
    `follow_up` finding with `area` `brief` names the key. A key the Director kept on the task
    may not be called superseded again. A report that fails any of these is refused, as any
    malformed report is. Reviewers and re-reviewers are given the pinned approved design
    whenever the task has one, so a code round can cite it.
  - **The hold.** A key is unconfirmed when the latest review that rated it rated it
    `superseded` and no `sr decisions drop` or `keep` of it came after. While one is, a task
    that would be `ready` or `awaiting_assembly`, a design-stack member included, is at
    `awaiting_decision_confirm` (status `waiting`), and `sr task advance` starts nothing. A later
    review that rates the key `kept` clears it.
  - **Confirming.** `sr decisions drop T-n <key> --reason ...` when the later decision replaced
    it, then `sr decisions add T-n --from <key> --quote ...` for words that survive: the quote
    must be an exact substring of that entry's words, and the new entry keeps the old time, so
    it never looks newer than the design that replaced the rest. `sr decisions keep T-n <key>
    --reason ...` when the old decision still stands: a `decision_kept` event, accepted only at
    the hold for an unconfirmed key, refused elsewhere with "wait for the hold". A key a later
    mining no longer has can still be dropped at the hold, or the hold could never clear. Workers
    are refused all three.
  - **A keep is a failed review.** The review that reported the row had passed, so `sr` derives
    one failed build round from the keeps of a hold (several keys kept in one hold are one
    failure; a keep counts once no key is left to confirm). The limits come first: the hard cap
    gives `stuck_round_limit` and the soft limit starts the round decider, whose failures block
    lists the "kept decision". Below them the stage is `review_failed` and `sr task advance`
    starts a builder whose findings carry each kept row as a `blocker`, with the user's words, the
    quote the reviewer cited and its evidence, in the findings block. No stored verdict is
    rewritten.
  - **The Director's part.** It files the hold as a needs-you item, decides from the two quotes
    and the design, confirms each key, tells the user each drop, add or keep with both keys and
    its reason in its next question about the task, and notes it.
- **Why:** T-353 found that a reviewer is told a decision a later one replaced is "still judged
  as written", so serial design changes failed rounds on decisions the user had already
  withdrawn (T-324, T-329). A worker reads untrusted code, so its row alone must not let work
  through.
- **Trade-offs accepted:** The Director can drop wrongly; the user sees each drop in its next
  question, and every edit stays in `sr decisions show` and `sr task show`. A task waits at the
  hold even when the reviewer is right, which costs one command. A keep costs a full build
  round.
- **Threat model:** Reviewer rows and every quote are untrusted worker text: checked by `sr`,
  escaped when printed, nonced in specs, never an approval. User quotes stay out of task events
  and the status page; the keep reason is the Director's own words.
- **Out of scope:** Keeping a decision before the hold (a later task of T-364), and the other
  tasks of design T-364.
- **Superseded by:** D-58 in part: `sr task show` and `sr plan show` print the old entry's own words beside the replacing quote, and escape the findings and decision quotes they print.

## D-56: Plan reviews continue past the cap while they converge

- **Date:** 2026-12-24
- **Decision:** Builds items 1 to 9 of design T-364. Supersedes D-36 in part: the hard cap of 4
  failed plan reviews no longer stops a new build or debug task whose findings are falling. The
  build count, and doc, stack and legacy-rule tasks, keep the cap of 4.
  - **The measure.** A failed plan review's failing count is its number of `blocker` plus
    `should_fix` findings, read from the stored verdict. A review is falling when its count is
    strictly lower than the previous failed plan review's in the same run of reviews. A run
    starts afresh at a new review cycle (D-33) and at a plan-review `replan` decision, by the
    decider or the user: a replan writes no plan decision, so the cycle alone would join the new
    revision to the old one. The first failure after a boundary never continues. A verdict that
    does not parse has no count, so it never falls.
  - **The rule.** Failures 1 to 3 behave as before. Failure *k* from 4 to 7 goes back to the
    planner with no decider and no user only when it is falling, is not the first after a
    boundary, and every failure from 4 to *k*−1 was continued the same way. So once a failure
    past 4 has stopped for the user, no later one continues on its own: each needs
    `--allow-another-round`. The 8th failed plan review (`pipeline::PLAN_REVIEW_LIMIT`) stops
    even when falling, and so does every later one.
  - **The record.** `sr` writes a `plan_review_converging` task event inside the verdict's write
    transaction, from integers it computed, for example `failed plan review 5: 1 failing
    finding, down from 3; stops at 8`. The event is listed in the decision history given to
    deciders, in `sr task show`'s decided list and in a design check's records. The stop text
    past failure 4 names the counts that stopped falling, or the limit, never "at the cap of 4".
    `sr task show --json` adds `plan_limit` and `plan_converging`.
  - **Data.** Migration 0032 adds `task.plan_converging`, set to 1 only for build and debug tasks
    created after it with the round decider, and fixed by a trigger like `round_rules`. A task
    already stopped at `stuck_plan_review_limit` stays stopped.
- **Why:** T-353 measured 4 of 19 tasks stopping at the plan-review cap with one or two findings
  left, while plan rounds cost 2 to 5 minutes. A build round costs 12 to 37, so only plans get
  the extension.
- **Trade-offs accepted:** A slowly improving plan can run up to 4 more reviews. A count is not
  quality: one blocker after three should_fix findings counts as falling. A reviewer that
  under-reports to keep the loop going is a model failure that exists today; the limit of 8 and
  the strict fall bound it, and the plan is reviewed until a review passes.
- **Threat model:** The plan reviewer controls its verdict and so its counts. Only `sr` writes
  the event and no worker command can. The decision reads stored rows, never settings, and the
  flag cannot be changed after creation.
- **Out of scope:** The build count, a configurable limit, a decider for doc or stack tasks, and
  resuming automatic continuation after the user has allowed a round.

## D-57: The design check runs alongside validation once code review passes

- **Date:** 2026-12-24
- **Decision:** Builds items 22 to 28, 40, 43 and 44 of design T-364. Supersedes D-36 and D-37
  in part (see their `Superseded by` lines). On a task with `result_check`, one `sr task advance`
  at `awaiting_validation` starts the validator and the design checker on the same HEAD.
  - **Counting.** Gates count exactly as before, including D-26's "counts until a ruling says
    otherwise". A design check counts only when a gate that settles ready judges it. A gate
    *judges* a check when both ran on one HEAD after the same passing code review, and the
    gate ran the check's revision or a VALIDATION amendment of it that none of the check's
    `met` rows relies on: no cited rerun names a step that only one of the two revisions has,
    by the forms `is_refused_command` compares. An unmet check that is judged counts in both
    counts, once; before then it counts nothing, and with no judging gate it never counts. Its
    findings reach the builder either way. Every input is an immutable stored row, so a check
    that counts keeps counting.
  - **Where it sorts.** A judged check takes the later of its own event and the event at which
    the judging gate came to settle ready (its verdict, adjudication, or the user's
    acceptance), not its own event alone. A check that reports before the gate, and counts
    only after an amendment's gate passes, is the newest failure at that point: an earlier
    failure's `retry` does not answer it, and the soft limit, the cap of 4 and a user-allowed
    5th round stop it as they would in serial order.
  - **Stages.** While a check of the cycle runs and the gate has its verdict, the stage is
    `design_checking`, ahead of the round limits, so no decider or cap stage appears before
    the check ends. A gate that does not settle ready, beside an unmet check, is the new stage
    `gate_and_check_failed`, which sends both to the builder as one failed round. The round
    lists the gate's failed steps, then the unmet items. A passed gate with no check at its
    HEAD still goes to `awaiting_design_check`, so tasks already past `awaiting_validation`
    finish serially.
  - **Steps the checker may rerun.** The checker's reruns are not sandboxed (D-37), and the
    validator refuses steps that push, post or use the network. So `sr check exec` waits for the
    gate, up to `check::GATE_WAIT_SECS` (480 seconds, below a worker's shell limit), before it
    runs a command that names a step of the plan in force. It reads the database each few
    seconds and holds no transaction, so `sr validate submit` is never blocked. A step reported
    `pass`, `fail` or `step_invalid` is run; a `refused` one is refused for good. A timeout is a
    refusal that says the gate is still running, and no wait or refusal uses a rerun. Only a
    validator of this cycle on the revision in force that ended without a verdict gets "the
    gate ended without a verdict". Between a VALIDATION amendment and the start of its gate,
    the steps of the new revision are pending, so the checker waits. The match is a text match
    that stops mistakes; `design_checker.md` forbids a reworded run.
  - **Amendments.** A check stays in force across a VALIDATION-only amendment at the same HEAD
    when the rule above judges it, so it is not run again. One that relied on a changed step is
    superseded and a new checker runs.
- **Why:** T-353 measured that serial checks found gaps one cycle late. Running the two
  together saves a round for a task whose gate and check both fail, and the wait keeps the
  checker from running a step the validator has not judged.
- **Differs from the approved plan, r6, in two points.**
  - A late-counting check's failure id is the later of its own event and its judging gate's
    settling event. Plan r6 kept the check's own event, so a check that reported before a
    counted gate failure with a `retry` sorted before it: the newest failure was the gate's,
    the old `retry` answered it, and the cap and soft limit let the next failure through
    without the decider or the user. Serial order has the check last.
  - The window between an amendment and the start of its gate is pending, not "the gate ended
    without a verdict". Plan r6 refused a step of the amended revision for good in that window,
    though the validator had not yet started; the checker could have run the step minutes later.
    The user chose both fixes ("Build it, fix both").
- **Changes the design:** Item 23 no longer says that neither count moves until both are in. A
  failed gate counts at once (the user's answer: "Simplify the counting"), and an unmet check
  counts only once a gate that settles ready judges it. No decider or cap stage appears until
  both are in.
- **Trade-offs accepted:** A checker run is wasted when the gate fails (4 of 29 gates in the
  cohort). A failed gate's routing waits for the checker, up to one run. The two workers share
  the worktree, so a validator step that changes a tracked file makes the checker's submit
  refuse; the validator's constraints already forbid such steps.
- **Threat model:** Worker text never counts or settles anything: only stored verdict, ruling,
  decision and check rows do. The pending-step wait stops a checker from running, before the
  validator judged it, a step the validator would refuse.
- **Out of scope:** Stack gates, the whole-design check, `check` tasks and tasks without
  `result_check`.

## D-58: Close the gaps the whole-design check of T-364 found

- **Date:** 2026-12-25
- **Decision:** Builds task T-395, on the top of design T-364's stack (items 10, 17, 34 and 35).
  No migration, stage or count change. Supersedes D-53, D-54 and D-55 in part (see their
  `Superseded by` lines).
  - **Advice on a kept decision.** The `FollowUp::KeptDecision` fix round passes its findings
    through `with_advice`, as the other build follow-ups do. After an agent's `retry` on exactly
    the kept failure, the decider's reason follows the kept rows, verbatim, inside the same
    `SR-FINDINGS-<nonce>` block. After a user's decision there is none.
  - **Both quotes.** `sr task show` and `sr plan show` (with and without `--summary`) print a
    superseded row's old entry as `user:` beside `replacing:`, read from the reviewing
    attempt's own decision snapshot. An entry the snapshot lacks prints "not found in the
    review's decision snapshot".
  - **Escaped at the print.** `design::escape_block` escapes control, bidi and zero-width
    characters, keeps line breaks and indents each continuation line. It is applied to a
    question's text, options and answer and to every event body in `sr task show`, to
    `sr questions`, to the "already answered" refusal of `sr answer`, to the questions that
    `sr role claim` and a feature claim list, to the in-force decision quotes, and to the
    finding lines (location and summary) and decision rows that `sr task show`, `sr plan show`
    and the plan review history print. That last group is the Director's addition to the plan.
    Stored rows, `--json` and every text relayed to a worker stay byte for byte.
- **Why:** The whole-design check of T-364 judged items 10 and 17 unmet and found that the rule
  "escaped when printed" did not hold for question answers, event bodies and findings, which is
  how the decider's reason and plan follow_ups reach the Director's terminal.
- **Decision log:** D-52 to D-57 each record one landed task of the design, and the
  `Superseded by` lines the design lists exist on D-16, D-24, D-33, D-36, D-37, D-38 and D-39.
- **Threat model:** A worker writes escape or bidi sequences to hide or fake what the Director
  reads. They are shown as `\u{...}`, and a multi-line answer cannot pass for a line of its own.
  A fake closing marker in the decider's reason stays inside its nonced block.
- **Not changed:** `design::escape` still passes U+061C, U+2028, U+2029 and U+2060 to U+2064,
  plan bodies print as written, and interrupt answers are the user's own text. A later task
  can widen the escape.
- **Superseded by:** D-60 in part: the escape covers more invisible characters, and plan text,
  suspect-step evidence and the other worker text sr prints is escaped.

## D-59: A stack GitHub merged in one step closes

- **Date:** 2026-12-26
- **Decision:** Builds task T-397. No migration. Supersedes D-43 in part (see its `Superseded
  by` line). In `push::sync_merged`, a PR that GitHub reports merged goes on to the landing
  check when its base is the trunk, or exactly the layer branch directly below it in the latest
  complete push of the same stack (`push::merged_base`). The landing check is unchanged: a
  `stack_merged` row is written only after D-12, or D-50's and D-51's stack walk, passes for the
  recorded sha against a freshly fetched `origin/<trunk>`. Any other base (an unrelated branch,
  a layer branch that is not directly below, a layer of an older push, a name that matches only
  by prefix or case, or the lowest layer on anything but the trunk) keeps the stop "merged into
  X, not the trunk". A layer-below PR whose work is not on the trunk stops with a message that
  names the layer below and says the work is not on `origin/<trunk>`.
  - **Callers.** Every caller of `sync_merged` inherits this: `sr stack show`, `sr watch
    --once`, the push, `sr task advance` on a pushed stack and `sr stack assemble`.
  - **Other readers of a PR's base.** `check_bases`, `choose_pr` and `sr stack ready` read open
    PRs. `done::merged_into` reads per-task PRs, never layer PRs. `stack_cleanup` never compares
    a merged PR's base. None changes.
- **Why:** `gh stack merge <n> --yes --squash` merged the seven PRs of design T-364 at once.
  main got one squash commit per PR, but GitHub left every PR above the lowest based on the
  layer branch below it, so each stopped on "not the trunk" and the stack stayed open for good.
- **Threat model:** The base name is only a hint to look; it never counts as landed. A PR
  merged into a layer branch whose work never reached the trunk records nothing and keeps the
  stack open. Neither GitHub's merged flag nor `merge_commit_sha` is trusted beyond today's
  use: a check at that commit would miss work reverted on the trunk after it.
- **Not changed:** A conflicting trunk commit that lands before sr records the layers above the
  highest recorded one keeps the stack open, as D-50 and D-51 already do for per-PR merges.
  Non-design stacks, spr sets and PRs closed without merging are as before. sr still never
  edits or retargets a PR.

## D-60: Escape the rest of the worker text sr prints

- **Date:** 2026-12-26
- **Decision:** Builds task T-398. No migration. Supersedes D-58 in part (see its `Superseded
  by` line). Nothing that sr prints to a person is raw worker text any more. The escape is at the
  print: stored rows, sha256 values, `--json`, specs, hooks and Orca relays stay byte for byte.
  - **The list.** `design::is_escaped` decides, with one character of look-behind. Escaped, on
    top of the controls and U+200B to U+200F, U+202A to U+202E, U+2066 to U+2069 and U+FEFF of
    D-58: U+061C, U+2028 and U+2029, U+2060 to U+206F (word joiner, invisible operators,
    the unassigned U+2065 and the deprecated U+206A to U+206F), U+00AD, U+034F, U+180E,
    U+FFF0 to U+FFFB, U+1BCA0 to U+1BCA3, U+1D173 to U+1D17A, the tag block U+E0000 to U+E007F
    and the reserved default-ignorable code points U+E0080 to U+E00FF and U+E01F0 to U+E0FFF.
    U+200D and U+200C stay escaped as before, so ZWJ emoji sequences and Persian ZWNJ print as
    `\u{200d}` and `\u{200c}`; the England, Scotland and Wales flags print a black flag and
    escapes.
  - **Variation selectors.** U+FE0E and U+FE0F print raw after any character that is not a
    selector. U+FE00 to U+FE0D and U+E0100 to U+E01EF print raw only after a Han ideograph, and
    U+180B to U+180D and U+180F only after a Mongolian letter. Every other selector is escaped,
    which also stops the interleaved `a<VS>b<VS>` encoding. What is left is about one byte per
    Han ideograph and one bit per printed character.
  - **Left raw.** Hangul fillers, Khmer inherent vowels, Arabic prepended marks and visible
    spaces: real script, or layout only, and none can hide other text.
  - **stderr.** `out::stderr_line`, so every `errln!`, escapes. The two hook prints that the
    worker's Claude Code reads use `out::stderr_raw_line` and stay raw.
  - **Prints.** `sr plan show` (with and without `--summary`), `sr plan status`, `sr plan
    amend-validation`, the suspect, validation and adjudicator lines of `sr task show`, doc
    bodies and diffs, decision context, quotes and reasons, task titles, the Orca fields and the
    PR URL, the role and feature claims, `sr stats`, `sr overview`, `sr task sweep`, the feature
    cleanup and cleanup reporter lines, `sr watch show`, `sr stack ready` and the push plan.
    The amendment diff is escaped at its prints, never in `diff_text`.
  - **Stored or relayed text that changes.** `assemble::escape` keeps its list, so the text
    sr stores and sends back (`watch::clean`, send-back reports, git and gh errors) is as before.
    `design::escape` output that is stored, hashed or relayed changes only for the newly listed
    characters: `interrupt::history` in a worker spec, `sr check` and `sr check rerun` output,
    and the design-check lines that `ready::plan_text` hashes. A `--sha` or needs-you pin taken
    before the upgrade from a plan whose design-check lines held such a character is refused as
    not matching and must be taken again; an unfinished `stack_ready` row with a changed hash
    also loses its stored `--despite-design-check` words and a new row begins. Both fail safe.
  - **Plans that are copied.** There is no switch on whether stdout is a terminal: the
    coordinator and the Director read sr through a pipe. `sr plan show --json` and `sr doc show
    --json` are the byte-exact paths, and a test pins that the plan body there hashes to the
    printed sha256. The push plan and the ready plan print escaped, while the text posted and
    hashed stays raw; the printed sha256 is the one `--sha` takes.
- **Why:** D-58 left plan text, suspect-step evidence and several invisible characters raw, so
  the rule that no worker text reaches the terminal unescaped did not hold.
- **Threat model:** A worker hides, fakes or reorders what the user or the Director reads with
  escape sequences, bidi controls, line-separator characters, invisible characters, tag
  characters or variation selectors. Each is printed as `\u{...}`, and multi-line text stays one
  indented block.
- **Not changed:** `sr adjudicate rerun` output, which the adjudicator reads between nonce
  markers; `--json`; specs, hooks and relays; the input refusal lists; the HTML UI, which askama
  escapes; and rows that `watch::clean` already stored escaped. A literal `\u{202e}` in worker
  text still looks like an escaped character, as before.

## D-61: Clean up the extra worktrees a task's workers make

- **Date:** 2026-12-27
- **Decision:** Builds task T-412. Migration 0033 adds `task_extra_worktree` and
  `worktree_probe`. Supersedes D-27 in part (see its `Superseded by` line). Every git worktree a
  task's worker adds to the task's repo with `git worktree add`, outside the excluded places
  below, is recorded against the task, and a new cleanup step `extra_worktree` removes each one
  that holds no unsaved work when the task closes by any route and on every `sr task cleanup`
  rerun. Worktrees made by the user, a chat, another task, a feature chat or Orca are never
  recorded, and never removed if they are.
  - **Recording.** `sr worker-hook pre-tool` and `post-tool` are registered in each task
    worktree's `.claude/settings.local.json` for `PreToolUse` (`Bash`, `Agent|Task`),
    `PostToolUse` and `PostToolUseFailure` (`Bash`). A Bash call is looked at only when a small
    lexical shell splitter finds a simple command that is `git`, git's global options, then
    `worktree add`; text in quotes, heredocs, comments, `$( )`, `bash -c`, `eval` and arguments
    of other commands never counts. For such a call `pre-tool` stores the repo's worktrees (by
    admin id), its branch tips and its directory in a `worktree_probe` row keyed by attempt and
    `tool_use_id`; the result event (success or failure) lists them again, deletes the row and
    takes each registration whose admin id is new. Everything else costs one `sr` exec. Rows
    older than a day are dropped on the next probe.
  - **Attribution.** A new registration is recorded only when all hold: the session is a
    running attempt of a task (terminal handle, and the task worktree for `pre-tool`); the first
    line of its `logs/HEAD`, git's creation entry, is dated inside the call's window; its path
    is not the main checkout, any task's or feature chat's worktree, a repo or workspace
    checkout, anything under `<main>/.claude/worktrees/`, anything under
    `~/orca/workspaces/` or a path `orca worktree list --json` returns; and the count fits. If
    more registrations qualify than the call has counted commands, none is recorded and an
    `extra_worktree_unattributed` event names them. A literal path (resolved against the
    call's starting directory, `-C` and earlier `cd`s in the same sequence) must equal the
    registration's canonical path; a path with a variable or glob relies on the other rules and
    on one free slot per such command.
  - **Identity.** A row is the registration's admin directory name plus the creation entry
    line, never read from the worker-writable `.git` file, so it survives `git worktree move`
    (the row follows the new path) and a gone directory. A reused admin name has a different
    entry and is kept, unless another row already holds the new registration. An entry the
    reflog no longer has (`git gc`, `reflog expire`) keeps the worktree with that reason
    instead of calling it removed; a registration with no admin directory is "already removed".
  - **Removal.** The step runs after `worktree` and before `branch`, honours `--keep-worktree`,
    a stale Orca read and a running terminal as the `worktree` step does, and makes one
    `orca worktree list --json` call. For each recorded or kept row it keeps the worktree, with
    the reason in `sr task show` and the cleanup output, when it is on the exclusion list, is
    locked (the `git worktree unlock` command is printed), is not a registered, real,
    top-of-tree directory, has a process in it (`Scan::probe`; a scan that cannot prove absence
    keeps it), has an uncommitted or untracked path, a git operation in progress, a nested repo
    or an ignored file that is not build output, a lean-owned file or a verified durable copy
    (the same checks as the task's own worktree, shared with `cleanup::preflight`), or HEAD
    commits that no other local branch or remote-tracking ref has. A detached checkout of a
    commit on another ref loses nothing and is removed. Removal is `git worktree remove`, never
    `--force`. A directory that is already gone has only its own registration dropped, by the
    same command; no repo-wide `git worktree prune` runs, and the task's own `gone_worktree`
    now does the same. A branch the worker made for the worktree (absent from the snapshot) is
    deleted by the branch rule once its worktree is gone, whether sr or the worker removed it:
    no other worktree has it, nothing rebases it, its tip is on another ref, and the delete is
    the compare-and-swap `delete_if_at`.
  - **Output.** One `cleanup_extra_worktree` event and line per row, `<path>: <state>:
    <reason>`, through `design::escape_inline`, which also escapes newlines, carriage returns
    and tabs so a worker-chosen path cannot start a line of its own. `sr task show` has an
    "Extra worktrees" section and `--json` has `extra_worktrees`. `cleanup::leftovers` reports
    `extra_worktree`, so `sr task cleanup --all` picks the task up again.
  - **Subagent isolation.** A `PreToolUse` hook on `Agent` denies `isolation: "worktree"`, as
    `EnterWorktree` is already denied, and tells the worker to use `git worktree add`, which is
    recorded. The docs do not say whether the result names such a worktree.
  - **Worker instructions.** Every worker template that dispatches into a task worktree says:
    remove any worktree you create outside it with `git worktree remove <path>` and delete a
    branch you made for it as soon as you no longer need it, and do not use subagent isolation.
  - **When Orca cannot be read.** At record time the hook still records (a transient failure
    must not lose the worktree) and relies on the other exclusions; at removal every row is
    kept with "cannot read Orca's worktrees, so it may belong to Orca", and a truncated list or
    one that omits a host counts as unreadable.
- **Why:** About twenty tasks ran `git worktree add` themselves, mostly detached checkouts of a
  base commit to compare behaviour. Nothing removed them, and a leftover stale registration also
  blocked `gone_worktree` for other tasks.
- **Threat model:** Paths, branch names, command text and hook JSON come from workers. The
  command text is read, never run. Paths go to git as separate arguments after `--`, only when
  git itself listed them (read with `-z`) and `reclaim::managed` accepts them. Every print is
  escaped onto one line; rows keep the raw text. A worker cannot point sr at a worktree that
  existed before its command: only a new admin id with a creation entry inside its window is
  recorded. A pre-existing worktree the worker removes and recreates inside the window is
  already lost to the worker. The residual false attribution needs another actor to make a
  worktree in this repo outside the excluded places while the worker runs a counted command with
  a variable path, or one naming that exact path, whose own add fails; removal still keeps
  anything with unsaved work, unique commits or a process in it.
- **Not recorded:** Worktrees added by a script, Makefile, `bash -c`, `eval` or alias; a call
  that times out or is interrupted if neither result event fires; a `run_in_background` call if
  its result event fires at launch; worktrees under `<main>/.claude/worktrees/`; repos that
  write no worktree reflog (`core.logAllRefUpdates=false`, bare repos); Codex workers and tasks
  with hooks off or a settings file sr did not write; sessions started before the upgrade; and
  closed tasks, which are not backfilled. The first two exclusions narrow the design's "at any
  path": they are the safe side of an unattributable worktree, and the worker instruction is the
  only cover there.
- **Not changed:** Worktrees of chats, the Director, feature chats and Orca; plain clones and
  temp files; the task's own worktree rules; `--force` is never used.

## D-62: Cleanup treats a forgotten reported worker like an unreported one

- **Date:** 2026-12-28
- **Decision:** Builds task T-414. No migration. When `orca orchestration worker-release` answers
  `dispatch_not_found` for a worker that reported its result, `release_reported` judges it with
  the rules `unreported` already applies to a dispatch `worker-show` no longer knows (D-27).
  - **The arm.** `unreported` is split: it keeps the `worker-show` call and hands the rest to
    `forgotten` (the evidence, then the `--worker-ended` rules, then the probe's reason in the
    hold). `release_reported` calls `forgotten` with the recorded terminal handle only, because
    the `worker-show` fallback of `handle_of` would get the same answer. A proven end becomes
    `Release::Proven` (`worker_ended_proven`), a confirmed one `Release::Confirmed`
    (`worker_ended_confirmed`); both are followed by `worker_released`, so reclaim and the
    leftovers check see the attempt as released.
  - **No second set of rules.** Proof is a terminal shown ended or stale plus a conclusive empty
    probe. A live or detached terminal and a process the probe finds always block, with or
    without `--worker-ended`. When the probe cannot decide, `--worker-ended` clears an ended or
    stale terminal, or an attempt with no recorded handle.
  - **A process in the worktree with no handle.** `evidence` now runs the probe by working
    directory when no terminal handle is known, and blocks on a process it finds. With no
    runtime id the probe still cannot prove absence, so proof needs a handle. This tightens
    every caller of `evidence`: `unreported` (and `settle_orphan` through it), the new arm and
    the `retained` / `release_unknown` arm, which cleared such an attempt with `--worker-ended`
    before.
  - **Other `worker-release` errors** still fail the terminals step. The message now names the
    rerun that works, `sr task cleanup T-n` with `--worker-ended`, `--confirm-workspace` and
    `--keep-remote` as given, and says to retry once Orca answers; it no longer says to close
    the terminal or wait for auto-release, which cannot help. The text for `release_pending`
    and unknown states is unchanged.
- **Why:** T-221 could not be cleaned up: Orca had forgotten four dispatches, `worker-release`
  failed with `dispatch_not_found` before the evidence checks and before `--worker-ended` was
  read, and every run skipped worktree, build, branch and trust.
- **Threat model:** Orca forgets a dispatch while its worker is alive (lost state, a restart, a
  dispatch removed by hand). Orca's answer proves nothing about the processes, so it never
  clears a worker by itself. `--worker-ended` stays the user's confirmation for an ended or
  stale terminal or an unknown handle, not a bypass of a block.
- **Callers checked:** `sr task done`, close, cancel and cleanup, `cleanup --all`, `sweep`,
  stack cleanup, push and doc closes, and automatic done detection all reach
  `release_terminals`, so the one change covers them. Sweep, `--all` and automatic close pass
  `worker_ended: false`: they get the proof path and, failing it, a kept line naming the
  per-task `--worker-ended` rerun. `sr gc` asks Orca nothing about a worker.
- **Not changed:** other `worker-release` error codes; the failed-start release in `app.rs`;
  `steps`, `gone_worktree`, `preflight` and `delete_branch`; migrations.
- **Amendment (T-429): the exited and failed-start loop.** Replaces the earlier follow-up note.
  For an attempt that is exited, or whose start failed and left a terminal, `dispatch_not_found`
  means Orca has nothing left to release. The last loop of `release_terminals` runs the process
  probe (recorded handle and worktree, sr's own runtime id) before it settles anything.
  - **A process sr can see blocks.** The loop still asks every attempt. If any blocked, the step
    returns `Released::Running` listing each hold, each other release error and what was
    released, with `error` set when another release failed. No event is written for the blocked
    attempt, so a rerun asks again.
  - **Nothing found, or the probe cannot decide:** one `worker_released` event (actor `sr`)
    says the recorded state, that Orca no longer knows the dispatch, and the probe result. An
    inconclusive probe settles without `--worker-ended` because Orca recorded the attempt as
    exited, or the start never ran the task, before it forgot it; the note keeps the doubt.
    A rerun skips the attempt.
  - **Every other release error** still fails the step, as before.
  - **Why:** `sr task cleanup T-221` removed the branch and trust entry, then exited 1 on an
    exited attempt Orca had forgotten. No event was written, so every rerun failed and
    `--worker-ended` did not apply.

## D-63: Close a question nobody can answer any more

- **Date:** 2026-12-28
- **Decision:** Builds task T-415, migration `0034_question_closed.sql`. A question is open,
  answered or closed, never two of them. Closing records who, when and why
  (`question.closed_at`, `closed_by`, `closed_reason`) and never an answer. The trigger
  `question_answer_once` is replaced by `question_settle_once`: a row is updated once, either to
  answered or to closed with a non-empty reason; every other column stays immutable and DELETE
  stays refused.
  - **The one place a question closes.** `store::close_question` writes the close and a
    `question_closed` event, closes the question's open waits through `close_wait`, and voids its
    open or unacted needs-you items with the reason `Q-n closed: <reason>`. It returns any answer
    the user gave the Chief of Staff that was never relayed.
  - **Task close.** `store::add_event` inserts the event, then, for a `done` or `canceled` one,
    closes each open question of the task with the event's actor and the reason `T-n <kind>`. It
    is the only production writer of `task_event`, so `task done|cancel`, automatic close, sweep,
    check, push, doc, stack and stack cleanup all close questions, and so does any later route.
    An answer the user gave the Chief of Staff that was never relayed goes raw into the
    question's `question_closed` event (also in the migration backfill), so `sr task show` has
    it. Held answers wait in a per-process buffer that `add_event` fills; the command prints them
    once it has committed: `sr task done|cancel` on stdout as `sr question close` does, escaped,
    and automatic close or any other route on stderr, so `--json` output stays parseable.
    `sr doc approve` writes its `done` event with `store::insert_event`, relays the approval as the
    answer to the writer's open question, and then closes every other question of the task whatever
    the relay returned. If the relay failed, that question closes with the task, unanswered, and
    the warning says the writer was not told and prints the `orca orchestration reply` that tells
    it; `sr answer` could no longer record it.
  - **Late questions and replies.** A question or escalation that reaches ingest for a task that
    already closed is stored, closed with `T-n was already <kind>` and opens no wait. An Orca
    reply to a closed question is kept as an `answered_after_close` event; the question stays
    closed.
  - **Readers.** `store::OPEN_QUESTION` (`answer IS NULL AND closed_at IS NULL`) replaces each
    bare `answer IS NULL`: `sr questions`, role claims and feature chats, status and the NEED
    count, the needs-you base, relay, flow and the stop hook. With the waits closed too, the
    task lists, overview, web page and `sr watch` drop the question.
  - **Backfill.** The migration closes every open question on a task that already has a done or
    canceled event, with actor `sr` and the reason `T-n was already <kind>`, and closes its open
    waits. Nothing else changes, and only when sr is upgraded.
  - **`sr question close Q-n --reason "<why>" [--confirm-workspace W]`.** Refused from a worker,
    with the workspace and reply-run guards of `sr answer`. It refuses an answered or closed
    question, an empty reason, a question on a closed task, a question with no attempt, a
    question whose attempt `AttemptFacts::is_running()` still counts as running, and one with an
    open wait. Nothing is sent to Orca. If the question's needs-you item holds an unrelayed answer
    from the user, the close goes ahead and prints it, escaped.
  - **`sr answer` after the worker ended.** When Orca refuses the reply with `dispatch_inactive`
    or `dispatch_not_found`, no answer is recorded and sr syncs again. It names
    `sr question close Q-n --reason "<why>"` only when its own facts then allow it. Otherwise the
    error says Orca refused the reply, that sr still counts the worker as running, and that the
    question closes with the task; for `dispatch_inactive` it also says it becomes closable once
    Orca reports the worker ended. `sr answer` on a closed question names who closed it and why.
- **Why:** Seventeen questions of finished tasks could not be answered (`dispatch_inactive`) and
  could not be closed, so they stayed in every list. Recording an answer nobody gave would make
  history lie.
- **Threat model:** Question text, the reason and the user's answer are untrusted or hostile
  and go through the existing escape on every print. A worker cannot close a question, its own or
  another's. Orca's error code alone never shows the worker ended (D-62): only sr's attempt facts
  do. Closing never answers, never clears a wait of a running worker and never touches
  interrupts, plan decisions or needs-you items of other kinds.
- **Landing order:** After T-412, rebased onto it, so `0034_question_closed` follows
  `0033_extra_worktrees`. Once either lands, existing MIGRATIONS entries never move.
  `migration_0034_follows_its_predecessor` pins the order on this branch.
- **Not changed:** answering by any new route; when ingest closes the waits of ended attempts;
  reopening a closed question; the cross-workspace scope of `sr questions`; the Chief of Staff
  has no close command.

## D-64: Ask about a stack's tests only when the commands are new

- **Date:** 2026-12-29
- **Decision:** Builds task T-439. No migration. When `sr stack assemble` or `sr task advance`
  writes a new gate plan revision for a stack on the repo's saved gate, sr approves that revision
  itself if its commands are byte-identical to the repo's newest gate text the user approved,
  which has not been withdrawn since. The decision is a `plan_decision` with actor `sr` and a
  note naming the approval it rests on (`T-n rN sha256 <12> on <date>`), plus a `plan_approved`
  event with actor `sr` and the close of the `plan_approval` wait that writing the revision
  opened. `sr task advance` then starts the gate with no question.
  - **The basis.** The newest `plan_decision` with `decision = 'approved'` and actor
    `coordinator`, among non-amendment plans of the repo's stacks that used the repo's saved gate
    (`stack_gate.source = 'repo'`). Only `flow::decide`, which refuses a worker, writes that
    actor. A carried decision (`sr`), a plan review's and an adjudicator's are never a basis, so
    a carried approval cannot found another. Setting the gate back to an older approved text asks
    again: only the newest approved text counts.
  - **Only the repo's saved gate.** A stack on its own `--gate-file` always asks. Its approval is
    not a basis and never changes what the repo gate's stacks do: approving file text F, then
    setting the repo gate to F, asks.
  - **The record must hold together.** The plan's sha256 equals the sha of its body, and the body
    is the current rendering or the previous one (`plan_body_v1`) of the stack's name and stored
    commands. A record that fails is ignored.
  - **Withdrawal.** After the basis, a `changes_requested` on a plan of the repo with the same
    commands, or a `revise` on a gate verdict of such a plan, stops further carries. It does not
    undo plans already approved: those stay approved until their own text changes or their own
    verdict is revised. A fresh user approval of a text starts carrying again.
  - **Only on a revision written in the same transaction.** The carry runs inside `ensure_plan`'s
    write path, never on its keep path. A stack already waiting at an undecided revision keeps
    waiting, so stacks waiting when this ships ask once more.
  - **Deferring to the user's answer to the Chief of Staff.** The carry writes nothing while the
    task holds an unacted gate decision the user gave the Chief of Staff (`needs::unacted`,
    kind `gate`), on any pin. The new revision has no needs-you item yet, so such an item sits on
    an older pin and is still visible in the transaction.
  - **Wording.** The gate plan now says that approving it also lets sr approve the same commands
    on the repo's next new stacks that use the saved gate, while it is the newest text the user
    approved and until they ask for changes or revise it. A revision in the previous wording
    stays as it is: `ensure_plan` treats it as the same text and writes no new revision, so
    approved stacks stay approved and waiting stacks keep their pin and any decision on it. The
    Director skill says to tell the user how far approving a gate plan reaches.
  - **Earlier approvals count.** A user approval given before this ships, in the previous wording,
    or later on a revision still waiting in it, is a basis. The user approved those exact
    commands, and the records are checked as above.
- **Why:** On 2026-12-29 the user was asked how often to ask about a stack's tests and chose
  "Only new commands": "You approve a repo's saved test commands once. sr asks again only if the
  commands change. Scripts they call could still change without asking, but those changes go
  through code review." Never asking and always asking were turned down. The user later decided
  that only the newest approved text counts, and that a `--gate-file` approval stays with its
  stack.
- **Threat model:** Gate commands run with the user's permissions, so only an explicit user
  decision authorizes them. A worker cannot approve (`flow::decide`), cannot trigger a carry
  (both callers and the helper refuse worker context), and cannot widen an approval. A Director
  running `sr repo set --gate` is not approval: a new text, or an older approved one, asks.
  Stale approvals: a weaker older text would otherwise run with no question, which the newest-only
  rule closes. What remains is a Director setting the gate to the newest approved text without
  the user's word. That is what the user last approved, so it is accepted, and the carry note's
  date keeps the basis visible. An adjudicator's fix never reaches a stack gate. Scripts that the
  commands call can change without a new question; the user accepted this because those changes
  go through code review. Direct writes to the database by a process with the user's permissions
  are out of scope. Approvals are tied to the repo row, which is keyed by path: a different
  project cloned at a registered repo's path would inherit its approvals.
- **Not changed:** push, PR, ready and merge approvals; `flow::decide` and its worker refusal;
  `sr repo set --gate`, which writes only `repo.gate`; needs-you filing, `refresh_all`, `guard`
  and `settle`; adjudicator handling; pipeline stage derivation. `sr plan status` and `sr plan
  show` print the carried decision with its note.

## D-67: Plan review findings carry two marks

- **Date:** 2026-12-29
- **Decision:** Builds task T-445, migration `0037_plan_marks.sql`, done item 5 of the prompt
  test design. Every finding in a plan review verdict has two booleans: `false_claim` (a false
  claim about the code) and `test_proves_nothing` (a test that proves nothing). The plan
  reviewer and re-reviewer prompts ask for both on every finding, whether or not a prompt test
  exists. `plan_review::verdict_submit` refuses a verdict where a finding lacks either mark, so
  the counts are complete. The marks are stored in the verdict body.
  - **Marks are labels.** `pipeline::check_marks` never reads or changes a severity, the
    result or the findings list. The prompts say so. `pass()`, the counts line, convergence and
    auto approval are as before.
  - **From which review on.** `plan_verdict.marked` is 1 for a verdict written with marks and 0
    for older rows. The first marked verdict is `SELECT min(id) FROM plan_verdict WHERE marked
    = 1`; the later 30-review check starts there. Old bodies still read: both fields are
    `Option<bool>` and read `None`.
  - **Who sees them.** Nobody yet. `flow::review_findings` prints only fixed fields, so a mark
    never reaches the planner or a later reviewer. Counting and printing them is a later task.
- **Why:** The design compares failing findings before and after a planner change. Marks that
  start late or cover only some reviews would bias that count, so they land first and are not
  optional.
- **Threat model:** Reviewer text is untrusted. The marks are typed booleans, so no new text
  reaches a prompt or a terminal.
- **Not changed:** code review and doc review verdicts, which neither ask for the marks nor
  refuse them; `planner.md` and every other template; severities and the pass rule.

## D-65: Prompt tests split new tasks at random

- **Date:** 2026-12-29
- **Decision:** Builds task T-456, migration `0038_prompt_test.sql`, done items 1, 2, 3, 4 and 6
  of the prompt test design. `sr test propose|approve|start|stop|status` (ids `PT-n`) tries one
  planner change on half of new build and debug tasks. The changes are `prove-claims` and
  `tests-can-fail` (a named block in `planner.md` and `builder_plan.md`, from
  `prompt_change.md`) and `effort-high` (no wording; the planner runs at effort high).
  - **Start.** `propose` stores the proposal and prints a 12-hex digest of it. The user
    approves; `approve` must give the digest (as D-29 pins a watch). `start` refuses without the
    approval, while another test is open, and for `effort-high` when the planner effort is
    already high or the planner and builder settings match. One test is open at a time.
  - **Split.** `sr task add` puts a build or debug task of a covered repo in a group, in the
    same transaction. Tasks of one repo come in pairs, and one `getrandom` byte picks which of a
    pair gets the change. No flag or variable forces a group. The group sits in
    `prompt_test_task`; triggers refuse any update or delete, a late insert, a wrong kind, a
    closed test and a wrong repo. No project named means every repo.
  - **Which runs.** The group applies to the first plan, a fresh author after plan review
    findings, and a replan, through `prompt_test::author` and `planner_setting`. A task in a
    test refuses `--model` and `--effort` on those runs, in both groups. If the planner and
    builder settings come to match during an `effort-high` test, today's setting runs and a
    `prompt_test_skip` row says so.
  - **End.** `stop` ends a test. A test also ends when both groups have the size in first
    reviews, checked when the next task is made. Tasks keep their group.
  - **First test.** `start` refuses the first test if failing findings per first review in the
    first 30 marked reviews differ from those before the marks by more than 1. It names both
    averages, or how many of the 30 exist.
- **Why:** The design compares real first plan reviews of two groups. A random split inside
  each repo, a group nobody can change and a worker who cannot read it keep the comparison
  fair.
- **Threat model:** A worker cannot propose, approve, start, stop or read a test. Each command
  refuses first (`flow::worker_context`). The group is in no event and no worker-readable
  command. The changed wording names no test. In an `effort-high` test the planner can see its
  effort in Orca's preamble; that is part of the change.
- **Not changed:** every prompt with no test, and for the today group, byte for byte
  (`tests/planner_golden.rs`); the plan reviewer prompts and the pass rule.
- **Not built here:** the permutation test, harm warnings, dropout counts and the final report
  (done items 7 and 8; see D-66). A skipped planner run is not yet counted as a dropout.

## D-66: A prompt test is worked out exactly and reported once

- **Date:** 2026-12-29
- **Decision:** Builds task T-457, done items 7 and 8 of the prompt test design, with no
  migration. `prompt_test::permutation` is exact, not sampled. For each repo a dynamic program
  gives the distribution of the changed-group total over every way to pick that many tasks:
  `p[i][k][s] = (k/i) p[i-1][k-1][s-x_i] + ((i-k)/i) p[i-1][k][s]`. The repos are convolved. A repo
  with one group adds a constant. The chance of better is P(total at or under the observed one),
  of worse P(at or over it), so ties count in both. A chance of 5% or less counts, with a 1e-9
  slack for floats. The measure is the test's own (all failing findings, or failing findings
  with a mark).
  - **What counts.** A task's first review is the first verdict on its revision 1 plan. A stopped
    test is cut at `stopped_at`: reviews by `submitted_at`, cancels by event time, planner runs by
    `started_at`. A task cancelled before its first review is a dropout and counts for neither
    group. A task cancelled after it still counts.
  - **While it runs.** `sr test status` prints progress, dropouts and harm warnings, and no
    average, chance or verdict. It closes the test with "size reached" once both groups have the
    size, so the report need not wait for the next new task.
  - **Harm rules.** After every 10 changed reviews (by verdict id), the test runs on those and
    the today reviews before the last; it fires at a chance of worse of 1% or less. Dropouts plus
    failed planner runs (`config_role = 'planner'`, `outcome = 'failed'`) 3 or more above the
    today group fire. Planner tokens per task (output tokens over every planner run, tasks with
    usage for each run) more than twice the today group's fire. `sr overview` shows the Director
    one line while a rule has fired, and nothing to a worker.
  - **Report.** The verdict, both chances, both measures, plan words, planner tokens per task
    and for the first plan, dropouts, failed runs and skipped runs. A test stopped by hand before
    the size has no verdict: the design fixes the size and allows no early stop.
- **Why:** Exact gives the same answer on every run and needs no seed. Hiding results while the
  test is open keeps the stop decision from following a good run.
- **Threat model:** Every `sr test` command still refuses a worker first. The overview line is
  printed only when `flow::worker_context` is `None`. No group, chance or average goes into an
  event, a spec or a worker-readable command.
- **Known limits:** Token usage is filled after a grace period, so token figures can grow after
  the stop; the verdict and the dropout count cannot move. Reviews that land between reaching
  the size and the close count too, so a group can pass the size by a few. An author run that
  also builds (planner and builder settings match) has `config_role = 'builder'` and adds no
  planner tokens.

## D-68: A prompt test closes with a verdict, runs what was approved, and lets a watch start

- **Date:** 2026-12-30
- **Decision:** Builds task T-460, migration `0039_prompt_test_projects_fixed.sql`. It fixes three
  gaps in D-65 and D-66 found in the reviews of T-456 and T-457.
  - **One count.** `counted_first_reviews` holds the rule for a counted first review: the first
    verdict on the revision 1 plan, stored at or before the cut, with no cancel of the task
    before it. `first_reviews_per_arm` (closing at size) and `read_rows` (the report) both use
    it, so a test that closes at its size always has the reviews its verdict needs. Before, a
    review stored after a cancel counted for the close and not for the report, which printed "No
    verdict".
  - **Projects fixed at approval.** The trigger that refused a project row once a test had
    started now refuses it once the test is approved (`prompt_test_project_before_approval`).
    `approve` and `start` rebuild the digest from the stored row and project ids
    (`stored_digest`) and refuse when it differs from the proposal's, writing nothing.
  - **A watch that starts a task in a test.** `start_pin` leaves `--model` and `--effort` out of
    the pin when the target is in a test, in either group, open or stopped. The watch starts the
    task on the configured setting, as a hand start without flags does. `sr watch add` and
    `sr watch re-arm` print one line to the Director saying so, in the preview only.
- **Why:** Keeping the watch's setting would give one task a different planner, which the
  comparison cannot absorb. Refusing at `watch add` would not start the task the user asked to
  start. Dropping the flags at fire time would leave a pin that names one model while the worker
  runs another. Leaving them out of the pin keeps the stored pin, `sr watch show` and the
  worker's preamble in agreement, so nothing a worker can read differs from a watch that never
  had the flags. The firing path is unchanged.
- **Threat model:** `sr watch add`, `sr watch re-arm` and `sr test` refuse a worker first, so the
  notice reaches the Director only. No watch event, `reason` or `last_detail` names the test.
  Hand starts (`sr task start`, `sr task advance`) with `--model` or `--effort` on a task in a
  test still refuse, as D-65 says.
- **Known limits:** A start watch stored before this change, with a model or effort, on a task
  in a test, still goes to needs attention when it fires. Its old pin names the model and its
  needs-attention text ("T-n is in a prompt test") lands in `watch.reason`, a watch event and a
  task event of the target, where its worker can read it; `sr watch re-arm` stores a pin without
  the flags, but those rows and the old approval stay. No real test has run, so no such watch
  exists outside test databases. A workspace can still join a project after approval
  (`UPDATE workspace SET project_id`), which changes the repos a test covers; the digest fixes
  project ids, not their members. The limits listed in D-66 are unchanged.

## D-69: The default models name no version, and the transcript says what ran

- **Date:** 2026-12-30
- **Decision:** Builds task T-475, no migration.
  - **Defaults.** Every built-in model is `opus`, `sonnet` or `haiku`, in the same tier and at the
    same effort as before. An exact ID in the config file or `--model` still passes unchanged.
  - **The exact model.** `sr task show` prints `ran <id>` from the attempt's transcript, and a
    successful decision mining stores the `modelUsage` IDs.
  - **Transcript matching.** An attempt takes the session whose first user message names its
    dispatch ID; the rest match by start time.
- **Why:** New releases reach workers when Claude Code updates, with no change to sr. The stored
  name no longer says which model ran, so usage must go to the right attempt: by start time
  alone, a validator and a design checker that start together swapped transcripts.
- **Threat model:** Model names from transcripts and miner output are untrusted. Printed
  transcript names are escaped to one line and miner names pass `check_model`; neither reaches a
  command line. A dispatch ID from a transcript decides usage reporting only, never a gate.
- **Known limits:** An attempt that stores an unversioned name and was scanned by the old binary
  keeps the usage it was given, so a swapped pair shows each other's model for good
  (`sr stats --backfill` skips known usage). A rescan is left out: a transcript may be gone, which
  would turn known usage into unknown. A config file that made the planner and builder equal by
  setting one to the other's old default ID and effort now gets a separate planner and builder;
  setting both the same way restores one session.

## D-70: A run Orca forgot is skipped, and told once

- **Decision:** When `worker-list` answers `run_not_found` for a run, on any page, ingest drops
  that run's rows and reads the other runs. Inbox messages of the run are still recorded. Every
  other Orca error fails the whole read before anything is written, as before. The run is asked
  for again on every read, so a run Orca knows again is picked up by itself.
- **Telling:** The coordinator's command warns once per run, with the workspace path where it is
  a workspace's run. "Told" is a `wake_attempt` row (kind `run_forgotten`, ref the run id,
  result `told`), added by one `INSERT ... WHERE NOT EXISTS`, so two commands at once print one
  warning. A failed insert prints the warning anyway. A worker's command, `sr ui`,
  `sr watch --once` and the hooks neither print nor use up the warning.
- **Why:** One missing run stopped every project from recording worker news. A partial list of
  any other kind must not pass for a full one. The existing append-only table holds the "told"
  row without a migration, and delivery never selects a `told` row.
- **Never evidence:** A missing run marks no attempt finished or failed and cleans up no
  worktree. A worker missing from the list changes nothing, and D-62's evidence rules stand.
- **Known limits:** If Orca forgets every run, the read counts as fresh; workers last seen live
  still hold their tasks. A run is told once per database, even if Orca knows it again and
  forgets it a second time. A task whose worker was running on a forgotten run stays in progress
  until the user acts, and a project join still refuses while such a worker is recorded as
  running.

## D-71: Every question is stored whole, with its choices

- **Date:** 2026-12-30
- **Decision:** Builds items 1 to 3 of design T-474. No migration. Supersedes D-47 in part (filing
  the same pin again).
  - **Whole text.** Worker questions, interrupts and `other` items are no longer cut to one line
    of 160 or 200 characters. The ends are trimmed, CRLF becomes a line break and the rest is
    kept. An `other` text that is empty or over 4,000 characters is refused. Interrupts keep
    their 2,000-character limit at `sr interrupt raise`.
  - **Printing.** `sr needs show` indents every later line under the first, so worker text cannot
    start a line that reads as `sr`'s own.
  - **Choices.** `sr needs file --choice` takes 2 to 4 one-line choices of at most 200 characters
    for `other`, `question` and `interrupt`. They are suggestions: any dialog answer still
    decides `answer`. Approval kinds keep their fixed choices.
  - **Filing again.** An open item of those three kinds is voided and replaced when its stored
    text differs from the whole text, or other choices are given. A decided item is returned
    unchanged. Pins do not change.
  - **The answer check** of D-47 is unchanged: the prefix stays at the start of the first line.
- **Why:** 22 of the 26 items filed so far were cut, and the choices given in chat were not
  stored, so no later reader could show the question the user was asked.
- **Trade-offs accepted:** An old cut `other` item keeps its cut text until it is filed again.
- **Threat model:** Question text and choices are data: escaped when printed. A choice worded as
  an approval approves nothing.
- **Out of scope:** The web page, rewriting old items, and how `sr task show`, `sr overview` and
  `sr interrupt show` print text.

## D-72: The status page never waits for Orca and reads in a fixed number of queries

- **Date:** 2026-12-30
- **Decision:** Builds task T-479, migration `0040_page_indexes.sql`.
  - **Two indexes**, `attempt(task_id)` and `task_event(attempt_id, kind)`.
  - **Many ids per read.** The readers behind the task rows take a list of task ids, and their
    one-task forms call that. `sr ui` and `sr task list` share them.
  - **Background refresh.** One thread of `sr ui`, on its own connection, reads Orca for the
    first page, for the first page after two minutes without one, and then 30 seconds after the
    last read ended while pages are asked for. A page never waits for it.
  - **The refresh deletes nothing.** It runs the part of ingest before cleanup, so build output
    and scratch clones are left to other commands.
  - **Age on the page.** The header shows when Orca was last read, and a line warns once that
    is more than two minutes old. With no run known there is no time and no warning.
  - **The page cannot write.** Its connection is `query_only`, and it builds in one read
    transaction.
- **Why:** A page reloads every 5 seconds and took many times that on a copy of the live
  database, because each task ran its own queries, two of them table scans. It also read Orca
  before answering, so a slow Orca held the page. Indexes alone left the many small queries.
- **Threat model:** Unchanged: the page is read-only on 127.0.0.1 behind the same token, Host
  check, methods and content policy. Orca error text goes to stderr, not to the page.
- **Known limits:** An Orca call that never returns stops later refreshes; the page then says
  its data is old. `sr task list` still reads its stack notes one stack at a time. The thread
  also records which chats are open, which this page does not show.

## D-73: Goals, short names and task links are display data

- **Date:** 2026-12-31
- **Decision:** Builds task T-480, migration `0041_work_goals.sql`, for the work map design.
  - A goal (`G-n`), a task's goal and short names, the `after` and `replaces` links and an
    append-only log of their changes live in their own tables, written only by `src/goal.rs`.
    No stage, approval, check, stack order or cleanup reads them.
  - A goal covers a repo, never one workspace: every workspace of its repo, or of every repo in
    its project. When a repo joins or starts a project its goals move there.
  - **Exception to the owner guard of D-48.** The Director may run `sr goal set`, `sr task name`
    and `sr task link` on a feature chat's task (`Owner::Display`). A feature chat stays inside
    its design, and `sr task cancel` keeps the full guard.
- **Why:** The names are only what the user reads, and the user corrects them in any chat. A
  side table keeps them away from every query that derives a stage.
- **Threat model:** Every command and flag that writes them refuses a worker first. Names and
  summaries refuse line breaks and hidden characters, and are refused rather than cut at their
  limit. Someone with direct access to the database file is out of scope.
