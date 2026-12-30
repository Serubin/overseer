# Operations

Setup that no skill or `--help` covers. Back to the [README](../README.md).

## Releases

Every merge to `main` ships a release. The [release workflow](../.github/workflows/release.yml)
checks the commit (fmt, clippy, tests) on GitHub's Linux runner, builds both Mac architectures on
a self-hosted runner labelled `local-release`, publishes a GitHub release and bumps the formula in
[Serubin/homebrew-tap](https://github.com/Serubin/homebrew-tap). You can also run it by hand on
`main`: `gh workflow run release.yml --ref main`.

- **Where it runs:** the tests run on `ubuntu-latest`. The build waits for them, then runs on
  `local-release`, a Mac that starts a fresh VM for each job. Only the release workflow, on
  `main`, may use that label. No pull-request workflow may.
- **Runner down or refusing:** releases need that runner up and its policy allowing this
  repository. If it is down, the build stays queued and holds the release slot, so later merges
  wait behind it. After 24 hours GitHub fails the queued job; see Recovery. If its policy refuses
  the job, the runner cancels the run.
- **Rust install:** the VM image has no Rust, so the build downloads a pinned `rustup-init`
  (`RUSTUP_INIT_VERSION` in the workflow) and checks its pinned SHA-256 before running it. To bump
  it, take the hash from the `.sha256` file beside the binary on `static.rust-lang.org`
  (`/rustup/archive/<version>/aarch64-apple-darwin/`), check it against a hash of your own
  download, and change both values together.
- **Version:** `YYYY.M.RUN`, such as `2026.12.57`. That is the UTC year and month, then the
  workflow run number. A build made elsewhere reports `0.0.0-dev`.
- **Order:** one release runs at a time. If several merges land during one, a run waiting in
  between is cancelled. Its commit ships with the next release, and its number is skipped.
- **Recovery:** use **Re-run failed jobs** on the failed run. It keeps the version, resumes a
  leftover draft, leaves a published release alone, and never moves the tap to an older version.
  GitHub allows re-runs for 30 days. After that, ship the next release.
- **Tap token:** `TAP_GITHUB_TOKEN` is a fine-grained token with `contents:write` on the tap. It
  is a secret of the `tap` environment, which is limited to `main`.

## Orca

`sr init` runs `orca repo set --repo path:<repo root> --external-worktree-visibility show`,
because Orca hides worktrees it did not create, and `sr` makes each task worktree itself. Orca's
setup hooks do not run for task worktrees.

## Claude trust

A worker stops at Claude's trust prompt in any directory its account does not trust. `sr init`
trusts the repo root in every `~/.claude-*/.claude.json` by default. Pass `--claude-config <path>`
once per config to choose them instead. If `sr task start` says no config trusts the root, rerun
`sr init`.

## Timers

Two jobs need a timer, because ordinary `sr` commands never run them:

- `sr watch --once` checks watches, syncs bases, closes landed design stacks and reports PRs
  marked ready by hand. Run it every 2 minutes. `sr task list` warns when it last ran over 10
  minutes ago.
- `sr gc --all --parked` deletes build output of parked tasks. Run it hourly.

A plain shell has no `orca` on `PATH`, and `sr gc` deletes nothing without Orca's worker list.
Once, from inside an Orca terminal, run `sr config set orca.bin "$ORCA_CLI_COMMAND"`.
`sr config show` prints the hint. `git` must be on the job's `PATH`.

Systemd user units, in `~/.config/systemd/user/`. `%h` is your home directory. For the gc job,
use the same files with `gc --all --parked` and `OnCalendar=hourly`.

```ini
# sr-watch.service
[Unit]
Description=Evaluate sr watches and sync repo bases

[Service]
Type=oneshot
ExecStart=%h/.cargo/bin/sr watch --once
```

```ini
# sr-watch.timer
[Unit]
Description=Run sr watch every two minutes

[Timer]
OnCalendar=*:0/2
Persistent=true

[Install]
WantedBy=timers.target
```

```sh
systemctl --user daemon-reload && systemctl --user enable --now sr-watch.timer
```

Or use cron:

```text
*/2 * * * * $HOME/.cargo/bin/sr watch --once >> $HOME/.local/state/sr-watch.log 2>&1
17 * * * * $HOME/.cargo/bin/sr gc --all --parked >> $HOME/.local/state/sr-gc.log 2>&1
```

Each network or Orca call of the watcher is killed after `SR_WATCH_CALL_MS`, and each action after
`SR_WATCH_ACTION_MS`. Set `SR_DB` or `SR_CONFIG` in the job only for a non-default path.

## Build caches

To keep Rust build output on another disk, set a target root and an sccache directory:

```sh
mkdir /path/to/cache/sr-target
sr config set build.target_root /path/to/cache/sr-target
sr config set build.sccache_dir /path/to/cache/sccache
sr config show
```

Each build or debug task then gets its own `CARGO_TARGET_DIR` under the root, so parallel workers
never wait on cargo's build lock. With sccache on your `PATH`, workers also get it as
`RUSTC_WRAPPER`. `sr config show` lists every `build.*` key and says whether each is on. sr
deletes only the directory it recorded for a task, and never clears the sccache cache.

## Repos you drive with jj

`sr repo set --jj off|checkout|workers` is experimental and off by default. With `off`, sr never
runs jj. A worker cannot set it.

`checkout` is for a repo whose own checkout you drive with jj. It needs jj 0.48 or newer and a
colocated repo (a `.jj` folder beside `.git`). `sr repo set` and `sr init` refuse and name the
check that fails.

When jj rewrites a task's branch from your checkout, git leaves the task worktree on a detached
HEAD at the old commit. sr then:

- blocks the worker's stop and its `worker_done`;
- refuses to start a review or validation;
- reports it in `sr task show` and `sr watch --once`, naming the
  `git -C <worktree> checkout <branch>` that fixes it.

sr never re-attaches the branch itself. A task counts as ready, and `sr task sweep` and auto-done
close it, only when the branch tip is the commit that passed. A rebase or bisect in progress, and
stack and check tasks (detached by design), are not reported.

`workers` is experimental too. `sr task start` makes each task a colocated jj workspace named
after the task, with the branch `sr/t-N` at the start commit. The worker commits with jj. sr moves
the branch, not the worker, each time it pins the work: when a review, validation or the gate
starts, and at `worker_done`. A pin refuses:

- a stale workspace (run `jj workspace update-stale`);
- a merge commit;
- a new commit that adds a file named like a secret, such as `.env*` or `*.pem`;
- a message that the repo's own commit-msg hook rejects.

In `workers` mode:

- The pre-tool hook denies `jj op revert|restore|abandon`, `jj workspace add|remove|forget|rename`,
  `jj git push` and `jj undo --allow-cross-workspace`. The hook is best effort. The sha pins are
  the real guard.
- Stacks, `--after`, design stacks, assembly and workers other than Claude are refused.
- Cleanup keeps a workspace whose working-copy commit is not empty or has a description. After a
  clean `git worktree remove` it runs `jj workspace forget t-N`. A failed forget shows as a
  leftover, and `sr task cleanup` retries it.
- `sr repo set --jj` cannot switch into or out of `workers` while a task of the repo still has a
  worktree or an open stack. Leaving also needs jj to answer `jj workspace list` with no workspace
  of a task in it.

## Prompt tests

A prompt test tries one planner change on half of new build and debug tasks, chosen at random
(D-65). The Director runs it; a worker cannot propose, approve, start, stop or read one.

```sh
sr test propose --change prove-claims --measure all-findings --size 40 \
  --if-better "Make it the default." --if-no-difference "Keep today's prompt." \
  --if-worse "Drop the change." [--project NAME]...   # stores PT-1, prints a digest
sr test approve PT-1 --digest <digest>                # after the user says yes
sr test start PT-1
sr test status [PT-1]
sr test stop PT-1 --reason "..."
```

- **Changes:** `prove-claims`, `tests-can-fail` (a block added to the planner prompt) and
  `effort-high` (the planner runs at effort high).
- **One at a time.** `start` refuses without the user's approval and while another test is
  open. For `effort-high` it also refuses a planner effort that is already high, and a planner
  setting equal to the builder's.
- **The split.** A new build or debug task in a covered repo joins a group when it is added.
  Tasks of a repo come in pairs; a coin decides which of the pair gets the change. The group
  never changes and no command shows it to a worker. `--model` and `--effort` are refused on
  the planner runs of a task in a test.
- **Fixed at approval.** No project can be added to a test once it is approved (a trigger
  refuses the row), and `approve` and `start` rebuild the digest from what is stored and refuse
  a test that no longer matches the proposal (D-68).
- **Watches.** A start watch for a task in a test keeps no `--model` or `--effort` in its pin:
  the task starts on the configured setting. The preview of `sr watch add` and `sr watch re-arm`
  says so.
- **The first test.** `start` refuses if failing findings per first review moved by more than 1
  between the reviews before the marks (D-67) and the first 30 after.
- **While it runs.** `sr test status` shows progress: first reviews per group, dropouts, tasks
  with no review yet and skipped runs. It shows no average, chance or verdict, so nobody stops
  early on a good run. It also prints a harm warning when a rule fires (D-66): the changed group
  has clearly more findings (checked after every 10 changed reviews, at 1%), 3 or more extra
  dropouts and failed planner runs, or more than twice the planner tokens per task.
  `sr overview` shows one line for it to the Director. If a review cannot be read, the line says
  the harm check could not run, and why.
- **The report.** When both groups have the size in counted first reviews (the ones the report
  uses: none stored after a cancel or after the stop), `sr test status` closes the
  test and prints the report. It has the verdict (better, worse or no clear difference), the
  chance of each tail, both measures, plan words and planner tokens per group, and what the
  verdict leads to. The chance comes from an exact test that shuffles groups only inside each
  repo. "Better" and "worse" need a chance of 5% or less. A test stopped by hand gets numbers
  and no verdict.
- With no test open, every prompt is what it was.

## Environment

`SR_DB`, `SR_ORCA`, `SR_CONFIG` and `SR_WORKSPACE` are in the
[Director skill](../skills/overseer-coordinator/references/setup.md#environment). The rest:

| Variable | Effect |
|---|---|
| `SR_ORCA_WAIT_MS` | How long `sr init` and `sr task start` wait for Orca to see a new worktree. Default 15000. |
| `SR_GH` | The `gh` binary to run. Default `gh`. |
| `SR_JJ` | The `jj` binary that `--jj checkout` and `--jj workers` use. Default `jj`. |
| `SR_GIT_SPR` | The `git-spr` binary a watch runs. Default `git spr`. |
| `SR_CLAUDE` | The `claude` binary that mines your decisions. Default `claude`. |
| `CLAUDE_CODE_SESSION_ID` | Set by Claude Code in a chat. Commands record it so reviews can read that chat's decisions. |
| `SR_USAGE_GRACE_MS` | How long after a worker settles `sr` waits before reading its transcripts. Default 60000. |
| `SR_DETECT_MAX` | Tasks checked for automatic done, per command. Default 2. 0 turns it off. |
| `SR_DETECT_BUDGET_MS` | Network and Orca time for those checks, per command. Default 4000. |
| `SR_DETECT_TTL_SECS` | How long a check result is reused. Default 120, or 300 after a failure. |
| `SR_HINT_BUDGET_MS` | Time `sr task list` spends re-checking closed tasks. Default 1000. |
| `SR_WATCH_CALL_MS` | Limit for one network or Orca call of `sr watch`. Default 30000. |
| `SR_WATCH_ACTION_MS` | Limit for one watch action. Default 300000. |
| `SR_PANIC_LOG` | A file that also gets each panic message, for when stderr is closed. |
