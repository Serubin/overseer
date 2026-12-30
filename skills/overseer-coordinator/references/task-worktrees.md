# Task worktrees and cleanup

`sr task start` creates `<repo>/.claude/worktrees/t-<n>` on branch `sr/t-<n>` from
`origin/<base>` (local `<base>` when there is no remote), attaches it under this workspace in
Orca, and starts the worker. Starting again after a failed attempt, including a start that failed before the worker ran,
retries the same Orca task with `--retry-of`; pass `--fresh` to start a new Orca task from the current brief instead.
Several workers may run in one task worktree.

`sr task done` and `sr task cancel` close the task, then clean up (D-12, D-13): they release
the task's settled worker terminals, and remove the worktree, delete the local `sr/t-<n>` and
drop the worktree's trust entries only when the tree is clean and its work meets the repo's
done-when rule. For `pushed` and `pr` the tip must be on the task's branch on origin; the
remote branch is never deleted. Work that landed on the repo's base from `sr init` always
counts, whatever `--base` the task was started from (rebase and squash merges count; content
only in a merge commit, or reverted on the base, does not). While the rule is unset, cleanup
keeps the work and says to run `sr repo set --done-when`. A worker that sent `worker_done` is
released even if its terminal is still live, and stops blocking once Orca confirms the
release. `release_pending` clears by itself. A terminal Orca keeps (`retained`) or cannot
resolve (`release_unknown`), and a dispatch Orca forgot (also when the worker had reported) or
reports `abandoned`, count as ended on their own (D-27) when Orca shows the terminal ended or
stale and sr's process probe finds no process of the worker; the step records
`worker_ended_proven`, for a `succeeded` and a `failed` worker alike. sr never closes a terminal
for you: the step prints `orca terminal close --terminal <handle>` if you want the tab gone.
When the probe is inconclusive, a `succeeded`
worker's `retained` terminal that Orca shows ended still lets the build output go: `worktree`,
`branch` and `trust` are skipped ("only build output is reclaimed"). Any other worker whose
terminal is still live, or whose liveness Orca has not reported, stops all cleanup; so does an
Orca worker list sr could not read, which fails the terminals step. The
worktree is also kept when it holds ignored files other than ignored build directories
(an ignored `.env` or notes file, even inside a tracked `build/`; an ignored dir declared in
`cleanup.durable` is the exception, see below), or a nested git repo under
any ignored path (such as `build/_deps/foo`), and the worktree and branch
are kept, with the step failed, when fetching what the rule needs fails or `gh` cannot be asked. The branch is kept while any worktree is rebasing it,
including as an `--update-refs` target, or when that cannot be checked. `--keep-worktree` keeps the worktree, branch and trust but
still releases terminals and deletes build output. Whenever the worktree is kept and no worker
may be running, the `build` step deletes its ignored build output (`target/`, `node_modules/`
and the like; never other ignored files) and reports the space freed; the next build there
starts from scratch. Each step appears in `sr task show` as a `cleanup_*` event with the
reason anything was kept; once you have dealt with the reason, rerun it with
`sr task cleanup T-3`.

A worker's own `git worktree add` is recorded against the task by the worker hooks (D-61).
The `extra_worktree` step removes each recorded one that holds no unsaved work, is not in use
and is not locked, with the task's own worktree checks and never forces git. A kept one is
listed with its path and reason in `sr task show` and the cleanup output, and `--keep-worktree`
keeps it. Worktrees of chats, other tasks, feature chats and Orca are never touched. One sr
could not attribute to the task (a script, `bash -c`, hooks off, Codex) is left for you, so run
`git worktree list` before you close such a task.

**Investigation dirs (D-25).** A worker's `investigations/<dir>` is ignored, so it would keep
the worktree for good. `cleanup.durable` (default `["investigations/=~/investigations"]`, a
list you edit by hand in `config.toml`; `[]` turns it off) lets cleanup remove the worktree
once every file under that dir exists at the destination, byte-identical or edited there
after the copy. For misc and investigation tasks, copy `investigations/<dir>` to the
destination (`cp -r`, not `cp -p`, so the copy gets its own timestamps) **before**
`sr task done`. If cleanup kept the worktree with `ignored files with no verified durable
copy`, fix what it names (a missing file, a destination that is older or was created before
the worker's last edit), then rerun `sr task cleanup T-3`. sr only reads the destination; it
never copies for you.

A step that kept something on purpose (`skipped`) leaves the exit status at 0. A step that
errored (`failed`: Orca or `gh` unreachable, a fetch that failed or timed out, a malformed
done-when, a terminal Orca would not release) makes `sr task done`, `sr task cancel` and
`sr task cleanup` exit non-zero after every step has run. A non-zero `done` or `cancel` still
closed the task, and its message names the failed step: fix the cause, then run
`sr task cleanup T-3`.

**Merged PRs and kept worktrees.** `sr task list` ends with `3 kept worktrees can now be
cleaned up: run sr task cleanup --all` and marks those tasks `CLEAN`; run it (add
`--confirm-workspace <path>` when the footer says so). It cleans every done or canceled task
of the workspace that has something left and prints what it removed and what it kept and why;
it refuses `--worker-ended`, so give that per task once a kept line says the probe is
inconclusive. A task you closed with `--keep-worktree` is left alone and listed as kept on
request: run `sr task cleanup T-n` without the flag to lift it. When PRs merged and nobody ran
`sr task done` (a `git spr` stack included: each commit's PR counts), run `sr task sweep` to
list open tasks whose PRs merged or closed, or whose work landed, then `sr task sweep --apply`
to mark the merged and landed ones done and clean them up. It skips tasks that are in
progress, waiting or need attention, and a branch with commits after the merged PR's head. It
never cancels: for a closed PR it names `sr task cancel T-n --reason "$(cat reason.txt)"`, which is yours or
the user's call.

## Tasks that close themselves

Each `sr` command you run in this workspace also checks up to two `review` or `ready` tasks
against the done-when rule, and closes any that meet it: a `done` event whose reason starts
`auto:`, then cleanup, with the lines printed to stderr. So a task you are about to report on
may already be `done`; `sr task show` has the reason and the cleanup steps. Tasks waiting on
you, failed tasks, and tasks whose branch has no commits of its own are never closed this
way, whatever the rule; a task begun before done-when existed counts as having commits only
while its tip is not already on its base, so close a merged one with `sr task done`. A check
that fails (network, `gh`) is a warning and a `done_check` event, never a failed command. A
worker's `sr` command never closes tasks, even from the repo root, because Orca's terminal
environment names its worktree.
