# T-49: per-repo "done when", automatic done detection, releasing reported workers

Status: approved by the user via the coordinator.

## Problem

Cleanup (D-12) removes a task's worktree and branch only once the work has landed on the
trunk, so a pushed branch with an open PR is never cleaned up. Cleanup also runs only from
`sr task done|cancel|cleanup`, and its `terminals` step blocks on any worker whose terminal is
still live, including one that already sent `worker_done`. T-19, T-25 and T-29 each needed a
manual `sr task cleanup`.

## Summary of the change

1. A per-repo setting `done_when`: `pushed`, `pr` or `merged`, set by `sr init --done-when`
   or `sr repo set --done-when`.
2. Cleanup's "may I remove this" test follows the setting; every other D-12 rule stays.
3. Each `sr` command run from the coordinator workspace checks a bounded number of that
   workspace's `review` tasks against the setting and, when one meets it, closes it as done
   (event says why) and runs cleanup.
4. At close, cleanup releases (`worker-release`) a worker that reported an outcome through
   `worker_done` even while its terminal is live, and proceeds once Orca confirms the release.
   A live worker with no reported outcome still blocks.
5. D-13 records it; D-4 and D-12 get `Superseded by` lines; README, `--help` and the
   coordinator skill are updated.

## Design

### 1. The setting

Values and what "met" means for a task's branch tip `T` (the local `sr/t-<n>` ref):

| `done_when` | met when |
|---|---|
| `merged` | `T` has landed on the trunk: today's content test (`cleanup::unlanded`), unchanged. |
| `pushed` | `T` is on the task's remote branch: after a fetch of that branch, `T` equals or is an ancestor of it. Landed on the trunk also counts. |
| `pr` | `pushed`, and `gh` reports a PR (open or merged, not closed-unmerged) from that branch in the same repo. Landed on the trunk also counts. |

"Landed also counts" covers the normal end of a PR: after a merge the remote branch is often
deleted, and the work is then provably on the trunk. So `merged` ⊂ `pr` ⊂ `pushed` in what
they accept.

**The remote branch.** The branch's upstream when it is configured and lives on `origin`
(`git rev-parse --symbolic-full-name sr/t-<n>@{upstream}` yields `refs/remotes/origin/<rb>`),
else `origin/sr/t-<n>`. Only `origin` is considered, the same remote the trunk check uses.
It is fetched first with an explicit refspec:
`git fetch --quiet --no-tags origin +refs/heads/<rb>:refs/remotes/origin/<rb>`.

- Fetch fails because the remote has no such branch (`couldn't find remote ref`): not
  pushed. The landed fallback still runs.
- Any other fetch failure (network, auth, timeout): unknown, so the work is kept and the
  reason recorded. A stale remote-tracking ref never counts.
- The ancestry check runs in the existing `Scratch` repo (alternates, no replace refs,
  grafts or config) with commit ids resolved via `--no-replace-objects`, exactly like the
  landed test, so a replace ref or graft cannot fake "on the remote" either. The D-12
  threat-model limit (whoever can write `.git/objects` can forge it) applies unchanged.

**Repos without a remote.** `pushed` and `pr` are refused for them: `sr init` / `sr repo set`
fail with "`<repo>` has no origin remote, so `pushed`/`pr` cannot be checked; use
`--done-when merged`". If a repo loses its `origin` after the setting was stored, cleanup and
detection treat the test as unknown and keep everything, with that message. Rationale: with
no remote there is nothing that holds the work once the local branch goes.

**PR lookup.** `gh pr list --head <rb> --state all --json number,state,url,isCrossRepository,headRefOid --limit 20`,
run in the repo root with `GH_PROMPT_DISABLED=1`. A PR counts when `isCrossRepository` is
false and `state` is `OPEN` or `MERGED`. The PR's `headRefOid` is not trusted for safety;
the git check against the fetched remote branch is the gate. The first matching PR's URL is
stored in the existing `task.pr_url` column and shown by `sr task show`. `gh` missing, not
authenticated, or failing: unknown, work kept, reason recorded. The `gh` binary is
`$SR_GH` if set, else `gh` (tests use a fake).

### 2. Schema / migration (`0004_done_when.sql`)

```sql
ALTER TABLE repo ADD COLUMN done_when TEXT CHECK (done_when IN ('pushed', 'pr', 'merged'));
-- The commit a task's worktree was created from; NULL for tasks started before 0004.
ALTER TABLE task ADD COLUMN start_sha TEXT;
-- Latest automatic done check per task; a throttle cache, not history (events are history).
CREATE TABLE done_probe (
    task_id    INTEGER PRIMARY KEY REFERENCES task(id),
    checked_at TEXT NOT NULL,
    outcome    TEXT NOT NULL CHECK (outcome IN ('met', 'unmet', 'unknown')),
    detail     TEXT NOT NULL
);
```

- Existing repos get `done_when = NULL` (unset). No default is guessed: the brief asks for
  an explicit choice, and silently picking `merged` would hide the new setting.
- `start_sha` is written by `create_worktree` (the resolved `start_ref` commit).
- `done_probe` is mutable on purpose (upsert per task); only events are append-only.

### 3. CLI and messages

- `sr init --done-when <pushed|pr|merged>`. Without the flag: keeps the stored value if
  there is one; if there is none, init fails before any Orca call with:
  `sr: <repo> has no done-when setting; pass --done-when pushed|pr|merged (pushed: the task branch is on origin; pr: a PR is open or merged for it; merged: it landed on <base>)`.
  With the flag on an already-registered repo, it updates the value (init stays rerunnable).
  Init prints `done when  <value>` in its summary.
- `sr repo set --done-when <value> [--workspace <path|id>]`: updates only the setting for
  the current (or named) workspace's repo, no Orca calls, prints old → new. This is the
  cheap way to set it on an existing repo. Events are per task, so the change is printed
  rather than recorded; `sr repo show` displays the current value.
- `sr repo show [--workspace] [--json]`: path, origin, base, done_when.
- Unset setting, by command:
  - `sr task done|cancel`: the close still happens (cleanup never blocks the close); the
    `terminals` step still runs; `worktree`/`branch`/`trust` are skipped with
    `done-when is not set for <repo>; set it with sr repo set --done-when pushed|pr|merged`,
    and the same line is printed.
  - `sr task cleanup`: same.
  - Auto-detect: prints that line once to stderr per command and does nothing else.
- `sr task done --help`, `cancel`, `cleanup` and the top-level help say the removal test
  follows the repo's done-when setting instead of "landed on the repo's base".
- Auto-close event: `done`, actor `sr`, body e.g.
  `auto: sr/t-12 at 1a2b3c4 is on origin/sr/t-12 and PR https://…/pull/42 is open (done when pr)`.
  Output line on the user's command (stdout for plain commands, stderr when `--json` is
  given, so JSON stays clean): `T-12 done (auto: …)`, followed by the usual `cleanup …` lines.
- Cleanup event wording: `removed <wt>; its work is on origin/sr/t-12` or
  `kept sr/t-12: 1a2b3c4 is not on origin/sr/t-12 (done when pushed)`.

### 4. Cleanup's removal test (`cleanup.rs`)

Replace `trunk_ref` + `unlanded(base, tip)` with a `Gate`:

```rust
enum Gate {
    Landed { trunk: String },                          // merged
    OnRemote { trunk: Option<String>, remote: String, pr: bool }, // pushed / pr
}
impl Gate { fn unmet(&self, repo: &Path, branch: &str, tip: &str) -> Result<Option<String>>; }
```

- Built once per cleanup run: resolves the setting, fetches the trunk (as today) and the
  remote branch. A trunk fetch failure no longer kills `pushed`/`pr` outright: the remote
  branch check alone can still pass; only `merged` needs the trunk.
- `remove_worktree` and `delete_branch` call `gate.unmet(...)` where they call `unlanded`
  today. Everything else in those functions is unchanged: clean tree, in-progress markers,
  ignored files, nested/bare repo scan, checked-out / rebasing / bisecting checks, and the
  compare-and-swap `update-ref -d <ref> <tested sha>`.
- The branch step deletes only the local `refs/heads/sr/t-<n>`. The remote branch is never
  touched. Because the gate re-tests the exact sha the CAS delete uses, a local branch whose
  tip is not on the remote is never deleted.
- For `pr`, the PR lookup happens once per run (in `Gate` construction); the remote check is
  per tip, since the worktree `HEAD` and the branch tip are tested separately as today.

### 5. Releasing reported workers at close (`release_terminals`)

Today an attempt blocks unless Orca reports `liveness = exited` (or the start failed, or it
was already released, or `--worker-ended` covers a forgotten one). New rule, per attempt:

- Already released / failed start / `exited`: as today, does not block.
- **Reported** (`attempt.outcome` is `succeeded` or `failed`, i.e. set by `worker_done`, or by
  Orca's own settled state which comes from it) and possibly live: call
  `orca orchestration worker-release --dispatch <id> --json`. Orca documents that release
  closes only the coordinator-owned agent terminal of a settled worker and answers
  `released`, `already_released`, `retained` (no owned terminal / kept open by the user) or
  `release_pending`, exiting 1 only for `release_unknown`.
  - `released` or `already_released`: record `worker_released` (body says it was released
    while live after `worker_done`); does not block.
  - `retained`, `release_pending`, `release_unknown`, an unparseable answer, or an error:
    blocks, with Orca's answer in the event and the hint to close the terminal or wait for
    Orca's auto-release (about 2 minutes after `worker_done` on current runtimes), then rerun
    `sr task cleanup`. Exception: `retained` for a dispatch Orca reports with no owned
    terminal and `liveness = exited` is already covered by the `exited` rule.
- **Not reported** and possibly live: blocks, unchanged (including the `dispatch_not_found` /
  `terminal_handle_stale` / `--worker-ended` handling).
- Order: classify every attempt first. If any not-reported attempt blocks, nothing is
  released (unchanged). Otherwise reported-live attempts are released and checked, then the
  remaining settled ones as today. If a reported-live release does not confirm, the
  `terminals` step reports `skipped` with the reason and steps 2–4 are skipped.

The exact JSON field carrying the release status is not known yet (I could not call release
without releasing something). First implementation step: read it from a real release of a
settled test worker, or from Orca's source/help if that settles it; parsing is strict (an
unknown shape blocks). If the field cannot be determined, I will ask before guessing.

`status.rs`: `may_be_live` is unchanged (it is still true for a reported, live worker);
a new `AttemptFacts::reported()` (`outcome.is_some()`) names the release rule.
`reported_but_not_exited_worker_may_be_live` stays; the D-12 tests below change.

### 6. Automatic done detection (`detect.rs`, new)

Runs from `Ctx::ingest` callers, after a **successful** ingest only (stale Orca state can
neither rule out a worker nor close a task), and never from `sr ui` (a page refresh must not
delete worktrees) or `sr init` / `sr repo set`.

- **Where:** only when the acting workspace is the coordinator workspace itself: resolved
  from `SR_WORKSPACE` or cwd, with `SR_TASK` unset and the cwd not inside a task worktree.
  A worker's `sr note` from its own worktree must not close and remove sibling worktrees,
  or its own cwd.
- **Candidates:** open tasks in that workspace with status `review` (latest attempt reported
  success, D-9), a branch, and `start_sha` either NULL or different from the branch tip
  (the branch has commits of its own; a no-op debug task is never auto-closed as "merged"
  because its untouched tip is an ancestor of the trunk). For a NULL `start_sha` (pre-0004
  tasks), `merged` is not auto-detected; `pushed`/`pr` still are, since a remote branch is
  a deliberate push. Status `failed`, `waiting`, `needs_attention`, `in_progress` and `todo`
  are left to the coordinator.
  Once T-50's `ready` status (review plus a passed validation gate) exists, `ready` tasks are
  candidates too; whichever of T-49 and T-50 merges second wires that in.
- **Bounded:** at most 2 tasks per command, oldest probe first (never-probed first); a task
  is re-probed only after its TTL: 120 s after `met`/`unmet`, 300 s after `unknown`.
  Overrides for tests: `SR_DETECT_TTL_SECS`, `SR_DETECT_MAX`.
- **Never blocks long:** every network call (git fetch, `gh`) gets a deadline from a
  per-command budget, default 4 s total (`SR_DETECT_BUDGET_MS`); on timeout the child is
  killed and the probe is `unknown: timed out`. Fetches run with `GIT_TERMINAL_PROMPT=0`
  (and `GIT_SSH_COMMAND=ssh -o BatchMode=yes` when the user has not set one), `gh` with
  `GH_PROMPT_DISABLED=1`, both with stdin closed, so nothing can wait on a prompt. Implemented as a
  small `run_with_deadline` (spawn, reader threads for stdout/stderr, `try_wait` poll,
  `kill` on deadline) in `git.rs` and reused for `gh`.
- **Never fails the command:** every error is caught. The probe row is upserted; a
  `done_check` event (`unknown: …` / `unmet: …`) is added only when the outcome or detail
  differs from the previous probe, so repeated commands do not spam the log. A one-line
  warning goes to stderr only for `unknown`.
- **On `met`:** in one `BEGIN IMMEDIATE` transaction, re-derive status (still open, still
  `review`), then add the `done` event (actor `sr`, body `auto: …`). A concurrent command
  that already closed it wins and this one does nothing. Then `cleanup::run` with
  `keep_worktree = false`, `worker_ended = false`, `orca_state_fresh = true`. Cleanup
  re-runs its own gate (it never trusts the probe), and a reported-but-live worker is
  released by section 5. A blocked step is recorded as usual and `sr task cleanup` retries.

### 7. Docs

- `docs/decisions.md`: D-13 "Per-repo done-when, automatic done, releasing reported workers"
  (decision, why, trade-offs). Add `Superseded by: D-13 (…)` lines to D-4 (the done
  definition) and D-12 (the landed-only removal test and the reported-but-live rule in
  step 1); no other edits to old entries, per the log's rule.
- `docs/PLAN.md`: `repo` row gains `done_when`; `task` row gains `start_sha`; `done_probe`
  added; source-of-truth section notes detection.
- `README.md`: init flag, `sr repo set|show`, cleanup conditions, auto-detect and its
  limits, the env vars (`SR_GH`, `SR_DETECT_*`).
- `skills/overseer-coordinator/SKILL.md`: init with `--done-when`, what auto-close does,
  that a reported worker no longer blocks, and that `review` tasks may close themselves.
- clap doc comments for the changed and new commands.

## Edge cases

- **Remote branch deleted after merge:** not pushed; landed fallback decides.
- **Force-pushed/rewritten remote branch** (spr amend): local tip not an ancestor of the new
  remote tip → kept. The coordinator can `sr task cleanup` after updating the local branch.
- **Local branch ahead of remote** (unpushed commits): not contained → kept.
- **Worktree `HEAD` detached or different from the branch tip:** both are tested
  independently, as today.
- **Upstream on another remote:** ignored; falls back to `origin/sr/t-<n>`.
- **PR from a fork with the same branch name:** filtered out by `isCrossRepository`.
- **PR closed unmerged:** does not count for `pr` (the work may be abandoned).
- **`gh` absent or unauthenticated:** `pr` is unknown; `pushed` and `merged` repos never call
  `gh`.
- **Setting changed while tasks are open:** each check reads the current value.
- **Concurrent `sr` commands:** the immediate transaction makes the auto-close single; cleanup
  steps are already idempotent and the branch delete is CAS.
- **Ingest failed / Orca down:** no detection; cleanup on manual close behaves as today.
- **Worker reports `worker_done`, then gets new work on the same terminal** (a new dispatch):
  that is a new attempt with no outcome, so it blocks. Work the user types directly into a
  reported worker's terminal is invisible to Orca; releasing closes that terminal. Accepted
  trade-off (same as Orca's own auto-release); recorded in D-13.
- **Auto-close skips the coordinator's review step** (the skill's "show results before
  asking"). That is the requested behavior; the `done` event and the command's output say it
  happened automatically, and `sr task show` keeps the full record. Tasks waiting on a
  question or escalation are never candidates.

## Validation

All must pass before reporting:

1. `cargo test` (unit + `tests/cli.rs`).
2. `PATH=/opt/homebrew/opt/rust/bin:$PATH /opt/homebrew/bin/cargo-clippy clippy --all-targets -- -D warnings`.
3. New and changed tests (fake `orca` gains `worker-release` status variants; a fake `gh`
   script via `SR_GH`):
   - Unit (`db.rs`): migration 0004 applies on a 0003 DB; `done_when` CHECK rejects other
     values.
   - Unit (`cleanup.rs`): `Gate::OnRemote` — tip equal to remote, ancestor of remote, ahead
     of remote, remote branch missing, replace ref / graft making the tip look contained is
     rejected.
   - CLI `init`: fails without `--done-when` on a new repo with the listed choices; stores
     it; rerun without the flag keeps it; `pushed`/`pr` refused without origin.
   - CLI `repo set|show`: updates and prints old → new; refuses `pushed` with no origin.
   - CLI cleanup, `pushed`: pushed unmerged branch is removed (worktree, local branch,
     trust) and the remote branch still exists; unpushed extra commit keeps both; fetch of
     an unreachable origin keeps both; deleted remote branch but squash-landed → removed.
   - CLI cleanup, `pr`: fake `gh` open PR → removed and `pr_url` stored; no PR → kept;
     cross-repo PR only → kept; `gh` failing → kept with reason.
   - CLI cleanup, unset setting: close succeeds, terminals released, steps 2–4 skipped with
     the "set it with" message.
   - CLI release: reported + live + release `released` → cleanup proceeds (replaces
     `reported_worker_with_a_live_terminal_skips_cleanup` and
     `reported_worker_with_unknown_liveness_skips_cleanup`); release `retained` /
     `release_pending` → blocks with Orca's answer; live + not reported → still blocks
     (`running_worker_skips_all_cleanup` unchanged).
   - CLI auto-detect: `review` task with pushed branch is closed on `sr task list` with an
     `auto:` done event and cleaned up; `--json` output still parses; a second command within
     the TTL makes no fetch/gh call (counted in a fake log); a task with tip == `start_sha`
     is not closed; a `waiting` task is not closed; running from inside the task worktree or
     with `SR_TASK` set does nothing; `sr ui` path does nothing; fake `gh` that sleeps past
     the budget → command still succeeds within ~budget, `done_check` `unknown: timed out`
     recorded once across two commands; ingest failure → no detection.
   - All existing cleanup tests updated to init with `--done-when merged` and still pass
     with unchanged assertions (proves `merged` is today's behavior).
4. Manual check against a scratch repo with a bare local "origin" and the real `sr` binary
   (`SR_DB` and `SR_ORCA` pointed at a scratch DB and the test fake orca, `SR_GH` at a fake):
   init with `--done-when pushed`, add + start a task, commit in the worktree, simulate
   `worker_done`, push the branch, run `sr task list` → task auto-closed, worktree and local
   branch gone, `git ls-remote origin sr/t-1` still shows the branch. Repeat with an extra
   unpushed commit → kept with the reason. Transcript summarized in the `worker_done` report.
5. Release JSON shape confirmed (section 5) and recorded in the report, or the question
   asked before implementing that part.

Out of scope: pushing, PR creation, remote-branch deletion, verifier flow (D-10), the UI.

## Implementation notes

Where the build differs from the text above, and why:

- **Reported means settled too.** A worker counts as reported only while its outcome is
  recorded *and* Orca's state is `succeeded` or `failed`. `attempt.outcome` never clears, so
  outcome alone would let sr release a worker Orca shows working again (state `ready`) after
  a follow-up. Such a worker blocks as before.
- **Release state.** `worker-release --json` prints `{"result": {"dispatchId", "state",
  "reason", ...}}`, with `state` one of `released`, `already_released`, `retained`,
  `release_pending`, `release_unknown` (read from Orca's bundled CLI,
  `worker-release-agent-view.js`). Parsing is as in section 5.
- **Init check order.** `sr init` reads the workspace with the read-only `orca worktree
  show` first (the repo path comes from it), then refuses a missing `--done-when` before any
  Orca call that changes state (`repo set`, `run-create`).
- **Cleanup after a failed trunk fetch.** The gate fetches lazily, so with `merged` the
  branch step now reports "its worktree remains" rather than repeating the fetch error the
  worktree step already recorded.
- **`pr_url`** is stored by cleanup as well as by detection, and `sr task show` prints it.
- **Timeouts** read `timed out (sr gives network checks a fixed time budget)`, without the
  elapsed time, so a repeated timeout is the same `done_check` and is not recorded twice.
- `sr task start` now creates the worktree from the resolved start commit (`start_sha`)
  rather than the ref name, so the recorded sha is exactly what the branch started at.

### T-53 review follow-up

Each item was reproduced first; the regression test named fails on T-49's code.

- **Old tasks' upstream.** Tasks started before this change were created with
  `git worktree add -b sr/t-N … origin/<base>`, so their upstream is `origin/<base>`, and
  `pushed` took the trunk as the task's remote branch: an untouched branch auto-closed with
  "its work is on origin/main", and a push to `origin/sr/t-N` was never seen. An upstream is
  now ignored when it names a shared branch: the trunk, origin's HEAD, any task's base, any
  workspace's branch or another task's branch (`cleanup::shared_branches`); the gate then
  uses `origin/sr/t-N`. Detection now skips a NULL-`start_sha` task under every rule unless
  its tip is on neither its base nor the trunk as last fetched (local refs, no network; the
  ancestry runs in `Scratch`). Tests: `done::tests::upstream_on_the_trunk_or_a_shared_branch_is_not_the_remote_branch`,
  `old_task_tracking_the_trunk_is_judged_by_its_own_remote_branch`.
- **One budget.** Detection made one deadline for probes and a fresh one for each automatic
  cleanup, whose gate fetched again, and `worker-release` had no deadline. Now one deadline
  per command covers probes and cleanups; the cleanup takes the probe's `Gate`
  (`cleanup::run_with`), so its fetches and PR lookup are not repeated; and every Orca call
  in the terminals step (`worker-show`, `terminal show`, `worker-release`) runs under it
  (`Orca::run_by`/`json_by`). Local git work stays unbounded and the docs say so. If the
  budget runs out during cleanup, the terminals step blocks and `sr task cleanup` finishes.
  Test: `auto_close_reuses_its_lookups_and_one_budget_covers_the_release`.
- **Closed tasks** are excluded in the candidate query (`detect::open_rows`), so
  `task_status` no longer runs for every historical task. Test:
  `detect::tests::closed_tasks_are_not_probe_rows`.
- **Worker signal.** Orca's `worker-start` cannot set a worker's environment, but Orca
  exports `ORCA_WORKTREE_ID` (`<repo>::<path>`) and `ORCA_TERMINAL_HANDLE` to every terminal
  it opens. Detection treats the command as a worker's when the path is a task worktree or
  the handle is an attempt's recorded terminal, which survives a `cd`. Limit (README, D-13):
  a worker that clears its environment and leaves its worktree is not recognized. Test:
  added cases in `auto_detect_runs_only_as_the_coordinator_with_fresh_orca_state`.
- **Bounded output drain.** After the child exits, its output readers get at most 250 ms
  (never past the deadline) and the output read so far is returned, so a grandchild holding
  the pipes (an ssh ControlPersist master) cannot hang the command. A fetch killed at the
  deadline has `<ref>.lock` removed only for the refs it was updating and only when the lock
  did not exist before it started (`git::fetch_by`). Tests:
  `git::tests::output_by_does_not_wait_on_a_grandchild_holding_the_pipes`,
  `git::tests::only_locks_that_appeared_during_a_failed_fetch_are_removed`.
- **Tests per the plan.** The skip test now uses a `waiting` task (a live worker with an open
  question; a settled worker's question closes its wait, so `waiting` needs a live one) and
  keeps the failed case; `ui_never_runs_detection` serves one page with detection enabled
  and checks no probe ran; the old-task test covers NULL `start_sha` with upstream
  `origin/main` under `pushed`.
- **PR lookup on forks.** `gh pr list` now gets `--repo=<host>/<owner>/<repo>` parsed from
  origin's configured URL (else its `insteadOf`-rewritten one); an origin that names no such
  repo makes `pr` unknown rather than letting `gh` choose a remote. Test fixtures give origin
  a GitHub-shaped URL rewritten to the local bare repo. Tests:
  `done::tests::gh_repo_comes_from_origins_url`,
  `pr_lookup_names_origin_even_with_an_upstream_remote`.

### T-58: second T-53 review follow-up

Items 1, 2 and 4 were reproduced on T-53's code first: item 1 by its own lock test, which
asserted the removal; items 2 and 4 by the tests named, which fail against the old logic.

- **Lock files.** After a deadline kill, `fetch_by` removed any `<ref>.lock` that appeared
  while its fetch ran, which could be a concurrent `git fetch`'s or another `sr` command's
  live lock (T-53's own test asserted the removal). `output_by` now sends the process group
  SIGTERM, waits up to 500 ms (`git::GRACE`) for the whole group to exit (git removes its
  lock files on SIGTERM), then SIGKILLs what is left and fails with `git::TimedOut`. sr never
  removes a lock file. Only when SIGKILL was needed does `fetch_by` warn about each lock for
  its refs that appeared during the fetch, as possibly stale. Tests:
  `git::tests::output_by_lets_the_child_clean_up_on_sigterm`,
  `git::tests::locks_are_never_removed_and_reported_only_after_sigkill`.
- **ssh host aliases.** `git@github-work:acme/w.git` became `--repo=github-work/acme/w`, so
  `pr` was always unknown for alias users. Candidates are now the configured URL, its
  `insteadOf` rewrite, and for ssh URLs the `hostname` that `ssh -G <host>` resolves (`$SR_SSH`
  overrides the binary for tests). One distinct candidate is used as before with no extra
  call; when they disagree, the first whose host is in `gh auth status --json hosts` wins,
  and none makes `pr` unknown. A literal host gh knows is tried before its resolved one, so
  `Host github.com / HostName ssh.github.com` keeps working. Limit: an ssh config given only
  through `GIT_SSH_COMMAND`/`core.sshCommand` (`-F`) is not consulted. Test:
  `pr_lookup_resolves_an_ssh_host_alias_only_to_a_host_gh_knows`.
- **Upstream on an unlisted shared branch** (review nit): not changed, by the user's
  decision. Any upstream on origin that is not a known shared branch still counts, because
  git spr and stacked branches push under names other than `sr/t-<n>` and sr cannot tell
  such a branch from an unlisted shared one like `origin/develop`. T-53's exclusions and the
  `start_sha` guard stay. Recorded in D-13 and the README;
  `done::tests::upstream_on_origin_names_the_remote_branch` is unchanged.
- **`ORCA_WORKTREE_ID`** was matched to `task.worktree` as an exact string, so `/tmp` vs
  `/private/tmp` or a symlinked path missed a worker. Both sides (and the cwd's toplevel) are
  now canonicalized before comparing (`detect::worker_task`). Test:
  `detect::tests::worker_worktree_matches_through_symlinks_and_tmp_aliases`.

### T-62: third review follow-up

Items 1 and 2 were reproduced on 14b9157 first, by the tests named (item 2's fails in most
runs there: the old path raced the child it then killed).

- **gh host order.** With `Host github.com` + `HostName ghe.corp.com` and gh logged in to
  both, gh queried github.com while git fetched from GHE; likewise for an https URL that
  `insteadOf` rewrites to another host. Candidates now go URL by URL, the `insteadOf`
  rewrite before the configured URL, and within each the resolved `HostName` before the
  literal host (`done::gh_candidates`), so the host git fetches from is tried first and the
  literal one only when gh does not know it. `Host github.com / HostName ssh.github.com`
  still lands on github.com, since gh knows no `ssh.github.com`. This replaces T-58's
  "literal host first". Tests:
  `done::tests::gh_candidates_put_the_host_git_fetches_from_first`,
  `pr_lookup_prefers_the_host_ssh_resolves_to_and_names_an_ssh_timeout`.
- **Expired deadline.** `output_by` started the child even when the deadline had passed;
  it now fails with `TimedOut` (not forced) without spawning. Test:
  `git::tests::output_by_does_not_start_the_child_past_its_deadline`.
- **`ssh -G` timeout.** A timed-out `ssh -G` was taken as "no alias", and the following
  `gh` call timed out under a vaguer message. It is now an error naming it (`resolving ssh
  host <h> with ssh -G: timed out …`), so `pr` is unknown with that detail and gh is not
  called; any other `ssh -G` failure still leaves the host unresolved. Test: the CLI test
  above.
- **Docs.** Rewrapped the over-long README and D-13 lines; the `GIT_SSH_COMMAND` /
  `core.sshCommand` `-F` limit of alias resolution is now in D-13 and the README too.

### T-71: T-62 review follow-up

Item 1 was reproduced on 607ae33 first, by the tests named; item 3 by its unit test.

- **gh host fallback fails safe.** With `Host github.com` + `HostName ghe.corp.com` and gh
  logged in only to github.com, sr fell back to the literal host and queried
  github.com/acme/w, so a same-named branch's PR there closed a task whose origin is GHE.
  `done::first_known` now asks gh only about the first candidate (the repo git fetches
  from), on its own host or a `done::SAME_REPOS` twin (only `ssh.github.com` ↔
  `github.com`); otherwise `pr` is unknown, naming the fetch host and the other candidates.
  This replaces T-62's "literal one only when gh does not know it". The unit and CLI tests
  that asserted the old fallback or its message now assert the refusal. Tests:
  `done::tests::gh_falls_back_only_to_a_host_known_to_serve_the_same_repos`,
  `pr_lookup_falls_back_only_to_a_host_that_serves_the_same_repos` (which takes over the
  `ssh.github.com` case, with real host names, from
  `pr_lookup_prefers_the_host_ssh_resolves_to_and_names_an_ssh_timeout`). D-13 and the
  README state the rule.
- **Rewrap.** README's budget and "run as the coordinator" paragraphs, D-13's automatic-done
  line and T-62's notes above are rewrapped to the files' width; every line this branch
  touched is within it.
- **Dedupe.** Candidates are deduped by host/owner/repo, ignoring the ssh flag
  (`GhRepo::same_repo`), so an https URL `insteadOf`-rewritten to the same repo over ssh no
  longer counts as a disagreement and calls `gh auth status`. Test:
  `done::tests::gh_candidates_ignore_the_url_scheme_when_deduping`.

### T-75: T-71 follow-up

Item 1 was reproduced on 09826e1 first, by both tests named below.

- **Unparseable fetch URL.** When `git remote get-url origin` (the URL after `insteadOf`)
  named no host/owner/repo, `done::gh_candidates` skipped it and the configured URL became
  the only candidate: with `url."git+ssh://git@ghe.corp/".insteadOf "git@github.com:"` git
  fetched from GHE and gh was asked about github.com/acme/w. The fetch URL must now parse,
  or `pr` is unknown with a detail naming its kind (`file:// URL`, `local path`, `ext::
  URL`, ...), never the URL itself, so credentials in it are not recorded; a missing fetch
  URL is unknown too. `git+ssh://` and `ssh+git://`, which git treats as ssh, now parse as
  ssh. The configured URL still counts only as a further candidate. README and D-13 state
  it. Tests: `done::tests::an_unparseable_fetch_url_never_falls_back_to_the_configured_one`,
  `pr_lookup_never_falls_back_from_an_unparseable_fetch_url`.
- **Test harness.** Every CLI test's origin was `GH_ORIGIN` rewritten by `insteadOf` to the
  local bare repo, so all `pr` tests relied on the skip, not only T-71's. `setup` now
  rewrites it to `git@github.example:acme/widgets.git` and serves that through a fake ssh
  transport (`git-ssh`, set as `core.sshCommand` with `ssh.variant simple`, and as
  `GIT_SSH_COMMAND` for `sr`, which otherwise sets its own). The alias tests set the alias
  as origin with no rewrite; `pr_lookup_falls_back_only_to_a_host_that_serves_the_same_repos`
  now rewrites `https://github.com/` to `git@github.com:`, a real, parseable rewrite.
- **Blank lines.** Removed the doubled blank line in
  `pr_lookup_prefers_the_host_ssh_resolves_to_and_names_an_ssh_timeout`.
