# Overseer

Overseer runs Claude workers on top of Orca. You give ideas to one **Chief of Staff** chat and
see the state of every project there. Each project has one **Director** chat that plans and
runs its work. The `sr` CLI owns the facts they share, in SQLite; Orca owns the workers and the
messages that wake a chat. A read-only local web page shows who is on what and what needs you.

The design is in [docs/PLAN.md](docs/PLAN.md) and the reasoning behind it in
[docs/decisions.md](docs/decisions.md) (cited below as D-n). The Director's operating rules are
in [skills/overseer-coordinator/SKILL.md](skills/overseer-coordinator/SKILL.md) and the Chief of
Staff's in [skills/overseer-chief-of-staff/SKILL.md](skills/overseer-chief-of-staff/SKILL.md).

## The three chats

- **Chief of Staff:** one chat for everything. It routes your ideas to a project's Director, asks
  you what needs you, and answers "where are we?". It creates no tasks, starts no workers, and
  pushes or posts nothing.
- **Director:** one chat per project (`Mira Director`). A project is a named group of repos; a
  repo in no project is its own project. The Director adds tasks, starts workers, answers their
  questions and runs the pipeline, as the one coordinating chat of a workspace always did.
- **Feature chat:** optional, for one large design (`Mira Lead: queue covers`). It does a
  Director's job for that design only.

You can open any chat from Orca's sidebar by its title and talk to it directly. `sr` holds what
the chats share, and Orca mail only wakes a chat and points at a record in `sr`:

| Event | Wakes |
|---|---|
| A new handoff | the project's Director |
| A returned handoff | the Chief of Staff |
| A new item the Chief of Staff must ask | the Chief of Staff |
| Your answer, given to the Chief of Staff | the chat that owns the work |

Everything else is only a record: items asked in their own chat, progress, passed checks, notes
and finished handoffs. No chat polls and `sr` runs no model to route or watch.

You approve designs and check results (D-38), and the Director's questions to you are the same
four cases as ever: a design to approve; an interrupt (something only you can decide or do); each
task's design check, with the push decision (for a `misc` task, its result); and the whole-design
check. Each is one **needs-you item**, asked once, by one chat. Plan verdicts, review kickbacks,
failed rounds and passed gates are not relayed. A repo that sets `sr repo set --plan-approval
user` also asks you to approve each plan. [Handoffs, needs-you items and the
overview](#handoffs-needs-you-items-and-the-overview) has the details.

Who decides what:

- **The Chief of Staff alone:** which project an idea belongs to, and how it groups what it shows.
- **The Director alone:** everything a coordinating chat may do without you, including opening a
  design stack's draft PRs and pushing fixes to them.
- **Always you:** design and doc approvals, marking PRs ready, interrupts, and every other stop
  the Director's skill reserves for you. No chat answers one from its own judgment.

## Install

Install with Homebrew (prebuilt for Apple silicon and Intel):

```sh
brew install serubin/tap/overseer
```

Every merge to `main` ships a release, versioned `YYYY.M.RUN` (see [Releases](#releases)).

Or build the current `main` from source (needs Rust, which Homebrew installs):

```sh
brew install --HEAD serubin/tap/overseer
brew upgrade --fetch-HEAD serubin/tap/overseer
```

Or build from a checkout. `cargo install` puts the binary in `~/.cargo/bin`; link it into
`~/.local/bin` if that is the directory on your `PATH`:

```sh
cargo install --path .
ln -s ~/.cargo/bin/sr ~/.local/bin/sr
sr --version
```

Install the two skills by symlinking them into the Claude skills directory, so the chats pick
up edits to the repo copies:

```sh
ln -s "$PWD/skills/overseer-coordinator" ~/.claude/skills/overseer-coordinator
ln -s "$PWD/skills/overseer-chief-of-staff" ~/.claude/skills/overseer-chief-of-staff
```

The Director's skill keeps its name, `overseer-coordinator`, and its trigger word "coordinate",
so an existing symlink keeps working. Start the Chief of Staff chat with "chief of staff"; it does
not load the Director's skill.

`sr` also needs `orca` and `git` on `PATH`, and `gh` (signed in) for a repo whose done-when
rule is `pr`.

## Releases

Merging to `main` ships; there is no manual step. [The release
workflow](.github/workflows/release.yml) checks the commit (fmt, clippy, tests), builds both
architectures, publishes a GitHub release and bumps `Formula/overseer.rb` in
[Serubin/homebrew-tap](https://github.com/Serubin/homebrew-tap). It can also be run by hand on
`main` (`gh workflow run release.yml --ref main`), which cuts a new release of the current
commit.

- **Version:** `YYYY.M.RUN`, for example `2026.12.57`: the UTC year and month the run was
  created and the workflow's run number. The release is named `v<version>`. A build outside the
  workflow, including `cargo install --path .` and `--HEAD`, reports `sr 0.0.0-dev`.
- **Order:** one release runs at a time. GitHub keeps only one run waiting, so when several
  merges land during a release, an intermediate run is cancelled before it starts. Its commit
  ships with the next release and its number is skipped.
- **Recovery:** use **Re-run failed jobs** on the failed run. It keeps the version and commit,
  resumes a leftover draft, leaves a published release as it is, and never moves the tap to an
  older version. GitHub allows re-runs for 30 days; after that, ship the next release instead.
- **Tap token:** `TAP_GITHUB_TOKEN`, a fine-grained PAT with contents:write on the tap, is a
  secret of the `tap` environment, which is restricted to `main`.

## Orca setup

`sr init` does the Orca and Claude setup for a repo. It is safe to rerun.

### Worktree visibility

`sr` creates each task worktree itself with `git worktree add` at
`<repo>/.claude/worktrees/t-<n>`, rather than letting Orca create it. Orca hides worktrees it
did not create, so `sr init` runs

```sh
orca repo set --repo path:<repo root> --external-worktree-visibility show
```

which makes task worktrees appear in Orca, nested under the Director workspace. The
trade-off is that any other worktree under the repo becomes visible too, and Orca's repo
setup hooks do not run for task worktrees (D-5).

### Trust

Workers run with `CLAUDE_CONFIG_DIR` pointing at a per-account directory, and Claude stops
at its trust prompt in any directory that account's `.claude.json` does not trust. Trust is
not inherited from a parent directory, and Orca only pre-trusts worktrees in `~/.claude.json`
(D-6). `sr` handles this in two steps:

1. **At `sr init`:** it records which Claude configs to manage, by default every
   `~/.claude-*/.claude.json` that exists (for example `~/.claude-personal/.claude.json` and
   `~/.claude-work/.claude.json`). It then marks the repo root trusted in each of them that
   does not trust it already (D-8). To choose the configs yourself, pass
   `--claude-config <path>` once per config; that replaces the default list.
2. **At `sr task start`:** it marks the new task worktree trusted in each recorded config
   whose repo root is trusted, and skips (with a warning) any that is not. If no recorded
   config trusts the root, the start fails; rerun `sr init` rather than editing
   `.claude.json` by hand.

Both writes are atomic same-directory replaces with a re-read check, because running Claude
sessions rewrite `.claude.json` concurrently. Trusting the repo root lets that repo's project
settings and hooks run under every configured account, not only the one you trusted it from
(D-8).

## Quickstart

Run these in the Director workspace: the Orca workspace the Director chat works in.
By default every task's workers wake that chat; [Local binding](#local-binding) lets a
shorter-lived chat coordinate chosen tasks instead.

### Register the workspace

```sh
sr init --done-when pr       # or pushed, or merged
```

It prints the workspace, repo, base branch, done-when rule, the repo gate (or a proposal for
one, below), Orca run and one `trust` line per Claude config.
The workspace comes from `orca worktree show --worktree path:<git toplevel of the current
directory>`. While Orca reports no worktree at that path, `sr init` retries for up to
`SR_ORCA_WAIT_MS`, so a just-created worktree has time to appear; any other Orca error fails at
once. If the workspace it prints is not the Director workspace, or Orca never finds one,
rerun with `--workspace path:/abs/path`. Other options:

| Flag | Default |
|---|---|
| `--workspace <selector>` | `path:<git toplevel>` |
| `--claude-config <path>` (repeatable) | every `~/.claude-*/.claude.json` |
| `--base <branch>` | origin's `HEAD`, else `main` or `master` |
| `--objective <text>` | `Overseer Director for <workspace path>` |
| `--done-when pushed\|pr\|merged` | required while the repo has none; a rerun without it keeps the stored rule |
| `--new-project <name>` | none; makes this workspace the Director's home of a new [project](#projects-and-roles) |
| `--project <name>` | none; joins this repo to an existing project, from its Director's chat |

`--done-when` says when a task's work is done, which decides what cleanup may remove and
when sr closes a task on its own (D-13):

- `pushed`: the task branch's tip is on its branch on origin: its upstream if that is on
  origin and is not a shared branch (the trunk, origin's HEAD, any task's base, any
  workspace's branch or another task's branch), else `sr/t-<n>`. Tasks started before
  done-when existed track `origin/<base>`, so for them this is `sr/t-<n>`. Any other upstream
  on origin counts, because git spr and stacked branches push under names other than
  `sr/t-<n>`; so an upstream set by hand to a shared branch sr does not know (say
  `origin/develop`) is taken as the task's branch.
- `pr`: pushed, and `gh` finds an open or merged PR from that branch in origin's repo. sr
  passes `gh --repo <host>/<owner>/<repo>` from origin's URL (https, ssh or `git@host:`
  form, before or after `insteadOf`), so a fork's `upstream` remote is never queried. An ssh
  host alias (`git@github-work:acme/w.git`) is resolved with `ssh -G`. When the forms
  disagree, gh is asked only about the repo git fetches from (after `insteadOf` and the
  alias's `HostName`): on that host if `gh auth status` is logged in to it, else on a host
  that serves the same repos. `ssh.github.com` and `github.com` are the only such pair. sr
  never falls back to the literal host, which may be a different server with a same-named
  repo; the check is then unknown, naming both hosts. It is also unknown, and the work kept,
  when the URL git fetches from names no such repo (a local path or `file://` URL, say, even
  if the configured URL does) or `ssh -G` times out. Alias resolution reads only the default
  ssh config: one given through `GIT_SSH_COMMAND` or `core.sshCommand` (`-F`) is not
  consulted.
- `merged`: the work has landed on the base.

Work that has landed on the base also counts for `pushed` and `pr`. A repo with no origin
can only use `merged`. To change the rule later without rerunning init:

```sh
sr repo set --done-when merged
sr repo set --gate "mise run check" --gate "cargo test --locked"   # the stack gate, in order
sr repo set --clear-gate
sr repo show                 # path, origin, base, done-when, gate, sync base, plan approval; --json
sr repo set --sync-base on   # fast-forward the local base from origin; off by default
sr repo set --plan-approval user   # tasks added from now on keep per-task plan approval
```

At least one of `--done-when`, `--gate`, `--clear-gate`, `--sync-base` and `--plan-approval` is
required. `--gate` and `--clear-gate` are refused from a worker: the gate runs repo commands with
your permissions (see [The gate](#the-gate)). `--plan-approval auto|user` (default `auto`, which
lets a passing plan review approve, D-35) is refused from a worker too; see [Designs](#designs).

### Add a task

```sh
sr task add "Short imperative title" --kind build --design T-5 --covers 1,3 --brief-file brief.md
sr task add "Short imperative title" --kind build --request-file request.md \
    --goal "..." --done "..." --done "..."
sr task add "Short imperative title" --brief "One-paragraph brief"      # a misc task
```

It prints the new task id, `T-n`. `--kind` is `build`, `debug`, `misc` (default `misc`) or `doc`
(see [Doc tasks](#doc-tasks); `--review` is for those only). A build or debug task needs a
design: `--design` and `--covers`, or the user's request (see [Designs](#designs)); without one
the add is refused and the error names the flags.
`--brief-file -` reads the brief from stdin. Write a brief a worker can finish without you:
the goal, what done looks like, what not to touch, and whether to commit. The brief goes into
the worker spec as untrusted data; the worker's fixed constraints come from
[templates/worker_spec.md](templates/worker_spec.md) and a brief cannot override them.

### Start a worker

```sh
sr task start T-1
```

The first start creates the worktree `<repo>/.claude/worktrees/t-1` on branch `sr/t-1` from
`origin/<base>` (or local `<base>` when there is no remote), trusts it, attaches it under the
Director workspace in Orca, and starts the worker. It waits up to `SR_ORCA_WAIT_MS` for
Orca to discover the new worktree, retrying only while Orca reports it not found; any other
Orca error fails at once. Options:

- `--agent <agent>`: the Orca agent to start (default `claude`).
- `--base <branch>`: base for a new worktree (default: the repo's base from `sr init`). With an
  origin it is fetched and the worktree starts at `origin/<branch>`, even when a local branch
  of that name exists. When origin has no such branch but a local one does, the error says to
  use `--base-local`. Cleanup still judges landed against the repo's base, not this one.
- `--base-local <branch>`: start from this local branch as it is, with no fetch, even when
  the repo has an origin. For work built on a branch that is not pushed.
- `--after T-n`: start from the branch of task T-n, as it is, with no fetch. T-n must have
  started and not be canceled (a done one is fine), and its branch must still exist. A task in
  another workspace of the repo needs `--confirm-workspace` naming that workspace, unless both
  are in one [project](#projects-and-roles); one in another repo is refused. `--base`, `--base-local` and `--after` exclude each other, and
  `--base-local` and `--after` are refused on a task that already has a worktree: the base is
  fixed when the worktree is created. `sr task show` prints it (`base`, `base_kind`,
  `base_task` in `--json`).
- `--fresh`: after a failed attempt, start a new Orca task instead of retrying the last one
  with `--retry-of`.
- `--model <id>`, `--effort <level>`: run this worker on another model or effort than its
  role's setting (see [Models per role](#models-per-role)). `sr task advance` takes them too.
- `--confirm-workspace <path|orca-id>`: act on a task from another workspace (see
  [Tasks in other workspaces](#tasks-in-other-workspaces)).

After starting workers, end the Director's turn. Orca wakes it when a worker asks or
finishes; do not poll.

### Local binding

By default a task dispatches on the workspace's single Orca run, so one Director chat
receives every task's messages. `--local-bind` binds a task to the calling chat's own run
instead, and that task's workers (planner, builder, reviewer, validator, doc writer) wake only
this chat (D-20).

```sh
sr task start T-3 --local-bind      # bind T-3 to this chat's run, then start it
sr task add "Title" --local-bind    # add a task already bound to this chat's run
sr task bind T-3 --take             # bind without starting; --take moves it from another chat
sr task unbind T-3                  # back to the workspace run
sr task list --mine                 # tasks on this chat's run
sr questions --mine                 # questions this chat can answer
```

- The run is `orca orchestration run-current`. A chat with no run gets a new one from
  `run-create`, which also binds the chat. `sr` prints the run and whether it was reused or
  created. A reused run may already carry this chat's other Orca work, whose messages then
  mix with the task's.
- The binding is sticky: `task advance`, `plan approve`, `doc` decisions, `answer` and a
  restart use the task's run without the flag, and they refuse unless the calling chat is the
  one bound to it, naming the run and `--take`. Run them from the same chat. Outside an Orca
  terminal they refuse too, since Orca cannot dispatch without one.
- `--local-bind` on a task bound to another run is refused unless `--take` is given. A worker
  already running keeps its run until it ends (Orca fixes the run per dispatch), so its
  questions are answered from the chat bound to that run; `sr` still ingests its messages.
- A failed attempt on another run than the next start's is not retried with `--retry-of` (Orca
  refuses a retry across runs); the start is a fresh one.
- `sr task show` prints the bound run and whether its chat is still connected. If a chat
  closed, `sr task unbind` or `sr task bind --take` from a live chat moves the task. A task of a
  design with a claimed [feature chat](#feature-chats) is the exception: it is refused both, and
  `sr feature take-back` returns it.
- `--local-bind` is refused from a worker. Tasks that never use it behave as before and make no
  extra Orca calls.

### Answer questions

```sh
sr questions                 # this workspace's open questions and escalations
sr answer Q-4 "Use the existing parser; do not add a dependency."
```

`sr questions` resolves the workspace as `sr task list` does: `--workspace`, else
`SR_WORKSPACE`, else the workspace or task worktree enclosing the current directory, and it
fails outside every registered workspace. `--all-workspaces` lists every workspace and labels
each row with its workspace path; `--all` adds answered questions; `--json` prints rows that
carry `workspace`. The flags combine.

`sr answer` records the answer and replies to the worker through Orca. Answering an
escalation clears `needs_attention`.

A question nobody can answer any more is closed, not answered, so history never shows an answer
that was not given. Closing a task (`sr task done|cancel`, automatic close, sweep) closes its open
questions and their waits, and a question that reaches sr after its task closed is closed on
arrival. For a task that is still open, the Director closes a question once its worker has ended:

```sh
sr question close Q-4 --reason "the worker ended; the task was redone from scratch"
```

Nothing is sent to Orca. `sr question close` is refused from a worker, for an answered or closed
question, with an empty reason, for a question on a closed task, for a question with no attempt, and
while sr still counts the worker as running or the question has an open wait (answer it with `sr answer`). If the user had already answered it through the
Chief of Staff, the close prints that answer, which was never relayed; closing the task does the
same (on stderr when sr closes the task itself) and keeps it in the question's closing event.
`sr doc approve` relays the approval to the writer, then closes every question of the task; if the
relay failed it says the writer was not told and prints the `orca orchestration reply` that tells
it. When Orca refuses an
`sr answer` because the dispatch is gone, `sr answer` names this command only if sr's own records
show the worker ended; otherwise the question closes with its task. `sr questions --all`,
`sr task show` and `--json` label a closed question with who closed it, when and why. Upgrading
closes the questions already left open on closed tasks.

### Check status

```sh
sr task list                 # this workspace; --all for every workspace, --json for parsing
sr task show T-1             # brief, worker state, questions, recent events; --json
```

Status is derived, never set by hand: `todo`, `in_progress`, `review`, `ready`, `waiting`,
`needs_attention`, `failed`, `done`, `canceled`. Build, debug and doc tasks also show a stage
(see [Build and debug pipeline](#build-and-debug-pipeline) and [Doc tasks](#doc-tasks)). The skill has the
[table of meanings](skills/overseer-coordinator/SKILL.md#status).

Notes: `sr note T-1 "text"` adds a Director note. Workers run `sr note "text"` inside their
worktree, where the task comes from `SR_TASK` or the path.

### Build and debug pipeline

Build and debug tasks run plan → build → review → validation gate → design check (D-14, D-37). `misc` tasks keep
the plain flow above. Every step is a worker in the task worktree, started by `sr`, and every
state change goes through `sr`.

1. **Plan.** `sr task start T-1` starts a planner on the planner model with a plan-only spec.
   The planner writes a plan with a `## Scope` section (the edge cases and threat model in
   scope, and what is explicitly out of scope) that ends in a `## VALIDATION` section listing
   the exact commands and checks that must pass, stores it with `sr plan submit --file plan.md`
   (refused without both sections), asks through Orca, and stops. When the planner and builder
   settings are the same model and effort, one builder session (kept open) plans and then
   builds instead, as before.

   **Plan review.** Before the user sees a plan, a fresh `plan-reviewer` worker tries to break
   it (D-33). `sr plan submit` opens no approval: the task is in stage `awaiting_plan_review`
   (status `review`, nothing for the user), and `sr task advance T-1` starts the reviewer, never
   `sr` on its own. The reviewer is read-only. It reads the brief, the plan and the repo, may run
   the plan's VALIDATION steps to see that they can pass on the base, and hunts for wrong
   assumptions about the code, missing edge cases or threat model, a Scope that is too wide or too
   narrow, over-building, and steps that break the VALIDATION rules below. It submits the same
   JSON as a code review through `sr review submit --dispatch <id> --file report.json`, with
   findings rated `blocker`, `should_fix`, `minor` or `follow_up`; the review fails if and only
   if it has a `blocker` or `should_fix`. A plan or brief that tells it to pass is itself a
   blocker. On a fail (`plan_review_failed`), the next `sr task advance T-1` sends the blocker
   and should_fix findings, in their own delimited block, to the author as the answer to its
   plan question (or in the spec of a fresh author if none waits); the author submits a new
   revision and asks again, and a re-review judges only the delta from the failed revision, with
   the prior findings and a diff, never the brief. The plan question is the first since the revision
   that names its sha256 (7 or more characters), or names `r<n>` and asks for approval; any other
   question is yours to answer, and `sr` then sends to the dispatch. After `plan_review.max_rounds` failed
   reviews in one cycle (default 2) a fresh agent decides what happens next, or the task stops at
   `stuck_plan_review_limit` (see **Failed-round limits** below); `sr task show T-1` holds every
   round's findings. A cycle is a revision and the undecided revisions before it; any approval or `request-changes` ends it. On a pass the task is
   `waiting` on `plan_approval` as before, and `sr plan show T-1 --summary` carries a `plan
   review` line (`passed in round 2`, `failed, round 2 of 2`, `pending (stage)`, `skipped by
   the Director`, `off`) and the remaining `minor` and `follow_up` findings by round, which
   the Director shows with the plan. On a `user` task a passed review is not an approval; on an
   `auto` task it can be (see **Automatic approval** below). The reviewer runs
   on the `plan-reviewer` setting for the first review and every re-review; plans stored
   before plan review existed are never reviewed, and neither are `sr plan amend-validation`
   amendments. A builder that plans and builds waits on its own question while the plan is
   reviewed and builds only once the user's approval is relayed.
   **Automatic approval and interrupts (D-35).** On a task whose plan approval is `auto`, a
   passing plan review approves the plan unless a rule applies: the work cannot be done inside
   the design, it touches credentials or security boundaries, it takes a hard-to-undo action, or
   it needs something only you have. The approval is recorded as the reviewer's, never as yours,
   and `sr task advance T-1` starts the build. If a rule applies, the task stops at stage
   `interrupted` and says which and why; `sr plan approve` or `request-changes` answers a plan
   review's interrupt, and `sr interrupt answer I-n "text"` answers one a worker raised with
   `sr interrupt raise`. Workers record smaller choices with `sr assume`, and `sr task show`
   lists them with every automatic approval and interrupt. Tasks already started when this
   shipped use `user`.

2. **Approve.** On an `auto` task the passing plan review is the approval and nothing is shown.
   On a `user` task the Director shows the user a summary (`sr plan show T-1 --summary`: the
   revision, sha256, the plan review and every VALIDATION step), and the full text on request,
   then records the user's decision:

   ```sh
   sr plan approve T-1 --rev 1 --sha 3f2a9c0b71d4
   sr plan request-changes T-1 --rev 1 --sha 3f2a9c0b71d4 "Add a fuzz test"
   ```

   `--rev` must be the latest revision and `--sha` at least 12 hex characters of its sha256,
   so the decision covers exactly the text the user saw. Both are refused from a task
   worktree, with `SR_TASK` set, when Orca's `ORCA_WORKTREE_ID` names a task worktree, or
   when `ORCA_TERMINAL_HANDLE` is a terminal a worker ran in: a worker never decides its own
   plan. `sr` relays the decision as the answer to the worker's question. After a planner,
   approve tells it its work is done and at once starts a fresh builder on the builder model,
   kept open, with the approved plan in its spec; `--agent`, `--model` and `--effort` on
   `sr plan approve` set up that builder. If the relay fails, approve does not start the
   builder and prints the `sr answer` and `sr task advance` commands to finish by hand; if
   the start fails, the decision stands and `sr task advance T-1` starts the build. A builder
   that wrote the plan confirms with `sr plan status` and builds it. A new revision voids an
   earlier approval and needs its own. Changes requested after the worker ended leave the
   task `todo`; `sr task start T-1` restarts it to revise the plan.

   Approval is refused while a required plan review has not passed. To approve anyway, the
   Director reruns it with `--skip-review` (only when the user says so): `sr plan approve T-1
   --rev 1 --sha 3f2a9c0b71d4 --skip-review` records a `plan_review_skipped` event with the
   stage and the failed rounds. It is refused where there is nothing to skip (review off for
   the revision, or already passed) and, like every approval, from a worker.
   `sr plan request-changes` works at any stage. Set `plan_review.enabled = false` to turn
   plan review off for newly submitted plans; `sr config show` lists `plan-reviewer.*` and
   `plan_review.*`.

   **VALIDATION rules.** Both specs that write a plan carry a *Writing VALIDATION steps* block
   ([`templates/validation_rules.md`](templates/validation_rules.md)): objective commands only,
   able to pass on the base (or compared with it), nothing about pipeline shape, and live or
   GUI evals only with explicit pass criteria. Where the user approves the plan, the Director
   checks its VALIDATION against these rules first.
3. **Build.** The builder implements the approved plan, commits, and sends `worker_done`.
4. **Review.** `sr task advance T-1` checks the worktree is clean, pins the base (below) and
   starts a fresh reviewer on the commits from the merge-base with it to `HEAD`, judged against
   the plan's Scope. The reviewer never
   edits code. It submits JSON with `sr review submit --dispatch <id> --file report.json`:
   `{"result":"pass|fail","findings":[...]}`, each finding rated `blocker`, `should_fix`,
   `minor` or `follow_up`. A review fails if and only if it has a `blocker` or `should_fix`
   finding, and sr rejects a `fail` without one or a `pass` with one. `blocker`: in scope and
   breaks correctness or security, misses a plan requirement, or a VALIDATION step cannot
   pass. `should_fix`: in scope, a real defect that does not break the change. `minor`: nits.
   `follow_up`: a real issue outside the plan's Scope or in code the change did not touch;
   it never fails a review. Verdicts stored before this bar read `blocking` as `blocker`.
   On a fail, the next `sr task advance` sends the blocker and should_fix findings (and a
   count of the others withheld) to the builder's terminal, or a fresh builder if that
   terminal is gone. The builder fixes only those findings with the smallest change; if a fix
   needs behaviour beyond the approved plan it submits a plan revision and asks.
   **Re-review.** Any review after the first on the same approved plan (after a failed review,
   or after a failed validation gate) runs on the `re-review` setting. Its spec holds the
   plan, the prior blocking findings (or the failed gate steps) and the delta from the last
   reviewed commit to `HEAD`, never the brief or the full diff. It checks that each prior
   finding is closed and fails only on a regression the delta introduced; anything else is
   `follow_up`. If the last reviewed commit is no longer an ancestor of `HEAD` (the builder
   amended or rebased), sr prints that and runs a full review on the `reviewer` setting.
5. **Validation gate.** Once a review passes, `sr task advance` starts a fresh validator at the
   reviewed commit, with the base pinned (below). It runs every VALIDATION step and submits one
   result per step with `sr validate submit`: `pass`, `fail`, `step_invalid` or `refused`. All
   must pass. A step that does not is adjudicated (below); a real failure goes back to the
   builder, and review runs again before the gate.
6. **Ready.** A passed gate leads to the [design check](#design-checks), and a passed check makes
   the task `ready`: the Director shows the check and asks about push and PR. A commit after
   the gate (seen by `sr task show` or `sr task advance`) sends the task back to review.

**Pinned base.** Before it starts a reviewer, re-reviewer or validator, `sr task advance`
fetches the task's base (`--base` at `sr task start`, else the repo's default) from origin
and puts the exact commit in the spec: "the base is `<sha>` (origin/main at 2026-11-24T10:11:12Z);
compare against that sha, never a local branch name". A validator step that says "diff against
`main`" is judged against that sha, not a stale local branch. The sha is recorded on the attempt
and shown by `sr task show` (and in `--json`, as `base` on the review and validation and
`base_pin` on each attempt). A repo with no origin pins the local branch, and the spec says it
was not fetched. If the fetch fails or takes over 60 seconds, `sr task advance` fails with
`could not fetch origin/<base>`, records `base_fetch_failed`, and starts nothing: fix the
remote and rerun it. There is no fallback to a stale tracking ref.

A task started with `--base-local` or `--after` is pinned to that local branch's current tip
without a fetch, and the spec says so ("local branch `sr/t-1` of T-1 at ..., not fetched"). With
`--after` a reviewer therefore sees only this task's work, even after the predecessor gained
fix commits. If the base branch has been deleted, the pin falls back to the task's start commit,
records `base_pin_fallback`, and the spec says the branch no longer exists. The build spec of
such a task tells the builder it may `git merge` the base to pick up later commits and must
never rebase onto it, since a rebase rewrites reviewed commits and voids their review.

**`step_invalid`.** A validator marks a step `step_invalid` only when the step itself is
wrong: it expects something the plan's own facts contradict, or cannot be run as written
(never for a step the code fails). Its evidence says which, and an optional `observed` holds
what the step showed when run correctly. A verdict with a `step_invalid` step is stage
`step_invalid` (`needs_attention`) and never goes to the builder. The Director shows the
user each step, its evidence and `observed`, and any real failures in the same verdict, then
records the answer for that validator:

```sh
sr validate accept T-1 --dispatch ctx_abc [--note "step 9's range is wrong"]
sr validate revise T-1 --dispatch ctx_abc "Steps 9 and 10 must expect #27-#29"
```

Accept leaves the plan as it is: real failures in the verdict go to the builder at the next
`sr task advance` (which tells it the `step_invalid` steps are not its to fix), or, with none,
the gate counts as passed (`awaiting_design_check` for a checked task, else `ready`). Revise puts the task at `plan_changes`: `sr task start T-1` starts the
planner, whose `sr plan status` shows the validator's evidence and the user's note, and the new
revision goes through approval, build, review and validation as usual. Both are refused from a
worker context, for a verdict other than the pending one, and a second time. `step_invalid`
never counts toward `pipeline.max_failed_rounds`; a real failure in the same verdict counts
once accepted.

**Adjudicating failed steps.** A validator step may also be `refused`: its constraints forbid
running it (network, cluster, a push). When a gate verdict has any step that is not `pass`
(`fail`, `step_invalid` or `refused`), the task waits at `awaiting_adjudication` and
`sr task advance` starts a fresh `adjudicator` worker (`[adjudicator]` model setting, default
`claude-opus-5-5`). It reruns steps with `sr adjudicate exec --dispatch <id> --step N --at
base|head -- <command>`, in a shared clone under the data dir at the validator's pinned base or the
judged `HEAD`, never in the task worktree, and rules each step with `sr adjudicate submit`. If
`HEAD` has left the gate's commit, `sr task advance` records the move and starts none:

- `real`: the change caused it; the builder gets only these (stage `validation_failed`).
- `not_real` (`gate_cannot_run`, `fails_at_base`, `step_wrong` or `external_change`): waived, or
  fixed. A fix replaces the step's text in an automatic VALIDATION amendment that needs no
  approval from the user, and the gate reruns on it; at most `adjudicate.max_auto_amendments`
  (default 2) per plan chain, and never while a step is `unsure`. A `not_real` ruling is accepted
  only with evidence `sr` checks: a rerun pair, a refusal, or an exact plan quote.
- `unsure`: stage `step_invalid`, to the user. `sr validate accept` waives the unsure steps and
  applies proposed fixes; `--real 3,5` sends those steps to the builder instead.

A gate that waives every step does not pass on its own: `ready` needs a passed step and no
more waived steps than passed ones. Only `real` steps count toward `pipeline.max_failed_rounds`.
Every waiver is listed by `sr task show` (and `waivers` in `--json`), `sr task list` shows
`waived:2`, `sr task advance` at `ready` prints them, and `sr task done` records them in the
`done` event. `[adjudicate] enabled = false` restores the flow above. See D-26.

**Amending VALIDATION.** When a step is already known to be wrong, the Director fixes it
before the gate, without a rebuild, a re-review or a planner run:

```sh
sr plan amend-validation T-1 --file steps.md   # the new lines under the VALIDATION heading
sr plan show T-1 --summary                     # the VALIDATION changes from the old revision
sr plan approve T-1 --rev 2 --sha 3f2a9c0b71d4
```

It records a revision that `amends` the approved one. `sr` splits the plan around the
`## VALIDATION` section and refuses unless the text before the heading, the heading itself and
the text after the section are byte-identical, so a heading at or above its level or an unclosed
code fence in the input is refused. The user approves it like any revision (`--rev`, `--sha`,
refused from a worker, `--confirm-workspace` across workspaces), and a decline leaves the
approved revision in force. Approving starts no worker: the build and a passed review stand
while `HEAD` is still the reviewed commit (otherwise `head_moved` is recorded and the task goes
back to review), the previous gate verdict is dropped so the next `sr task advance`
runs the gate on the new steps, and the round it used no longer counts toward
`max_failed_rounds` (it still counts toward the hard cap). Review verdicts
count across the whole amendment chain, so an amendment never resets the review round limit. It
is accepted at `building`, `reviewing`, `awaiting_review`, `review_failed`,
`review_incomplete`, `awaiting_validation`, `validation_incomplete`, `validation_failed`,
`gate_and_check_failed` and `step_invalid`, and refused while the gate runs, at `ready`, before a build is approved, at a
limit, and while another amendment waits. `sr plan show` marks an amendment `amends rN
(VALIDATION only)` and lists removed (`-`), added or changed (`+`) and renumbered steps; `--json`
adds `amends`, `declined` and `validation_diff`.

A builder or reviewer that believes a step is itself wrong flags it with
`sr validate suspect --dispatch <id> --step 2 --evidence "..."` (validators use `step_invalid`;
a step is flagged once per dispatch and revision, evidence at most 4 KiB). `sr task show`
prints a `suspect` line per flag (worker text, untrusted), `sr task list` adds `suspect:2`, and
`--json` carries `pipeline.suspect_steps` and `suspect_steps`. A flag changes no stage, but
`sr task advance` refuses to start the gate until the Director amends the step (which closes
the flags) or runs `sr task advance T-1 --despite-suspect`, which records `suspect_overridden`.

`sr task advance T-1` always does the one next step, or says what the task waits for;
`sr task show T-1` prints the stage, the next action, the plan, the failed-round count, the
pinned base and the latest findings and step results. `sr` never starts a worker on its own,
except for a `start` watch the user approved (see [Watches](#watches)).

A verdict is rejected when the worktree's `HEAD` moved under the reviewer or validator; that
attempt then ends without a verdict and cannot submit again, and the next `sr task advance`
starts a fresh one. When `HEAD` is unchanged but a tracked file differs, including a step's
own side effect such as a rewritten `Cargo.lock`, the submit is refused instead: nothing is
recorded, the attempt stays open, and `sr` lists the files with the commands that restore
exactly them, so the worker restores and submits again. The recorded verdict then notes that
it came after refused submits. The validator spec also has the validator check `git status`
after each step, fail a step that changed tracked files, and restore just those files. Untracked files that appeared since the reviewer or validator
started are listed in the verdict event but do not reject it: unignored ones, and ignored ones outside build output (a `conftest.py` in an
ignored `notes/`, say). Three reviewers or validators in a row that end without a verdict make
the task `needs_attention` (`stuck_no_verdict`); after the user decides, `sr task advance T-1
--allow-another-round` records that and continues.

**Failed-round limits (D-36).** Two limits apply:

- **The configured limit** (`pipeline.max_failed_rounds`, default 2, for reviews and gates
  against one approved plan; `plan_review.max_rounds` for plan reviews in one cycle). On a build
  or debug task, `sr task advance` then starts a fresh `round-decider` (stages
  `awaiting_round_decision`, `deciding_round`, `round_decision_incomplete`), which records
  `retry`, `replan` or `ask_user` with its reason through `sr round decide`. A retry sends the
  findings on, and needs a failure of the round before that the latest round no longer has. A
  replan sends every failure to the plan's author or a fresh planner (`awaiting_replan`), and the
  new plan goes through plan review. `ask_user`, or three deciders with no decision, stops the
  task at `stuck_round_limit` or `stuck_plan_review_limit` (`needs_attention`). While the decider
  runs, a newer plan you approve waits at `deciding_round`.
- **The hard cap** of 4 failed plan reviews, and separately 4 failed code reviews or validation
  runs, over the task's whole life. Nothing resets it; at 4, and at every failure after, only
  you can allow one more round. The exception is the plan of a build or debug task created after
  D-56: from the 4th failed review to the 7th it goes back to the planner on its own while the
  blocker and should_fix count falls from one review to the next within a review cycle (the first
  failure after an approval, a request for changes or a replan never does). Once one has stopped
  for you, each later one needs you, and the 8th stops regardless. `sr` records each continuation
  as a `plan_review_converging` event. Failures adjudicated as not real do not count. Doc and stack
  tasks stop for you at either limit.
  A gate still to be ruled on at the cap is ruled on even while a newer plan is undecided. No
  ruling can come once that plan is approved, HEAD has left the gate's commit, or three
  adjudicators ended without one; the gate then counts as failed and `sr` says why.

At a limit you choose with `sr task advance T-1 --allow-another-round` (one round) or, on a build
or debug task, `--replan`; both are refused from a worker. `sr task show` prints `rounds  plan
reviews 1 of 4, code reviews and validation 3 of 4` (while a plan converges past 4 it reads
`plan reviews 5 (converging: 3 then 1 failing findings, stops at 8)`) and every decision with who
made it and why.
Tasks already started when this shipped keep the earlier flow: no cap, and
`--allow-another-round` at the configured limit resets its count.

Plans, findings and step results are untrusted text: each goes into worker specs inside its
own delimited block below the fixed constraints, and the reviewer reads the diff itself
rather than from the spec. `sr` cannot authenticate who runs it, so these checks stop role
confusion and prompt injection, not a worker set on forging an approval.

### Stacks

Tasks that build on one another go in a stack: an ordered, named group in one workspace. A
stack has its own task (kind `stack`, title `Stack <name>`), which closes on its own once the
stack is pushed and the repo's done-when is met ([Merging a stack](#merging-a-stack)), or with
`sr task cancel`. A design stack's task closes only when its work is on the trunk and no PR is
open (D-43). `sr stack assemble` builds one squashed branch per member (below) and the repo gate
checks the result ([The gate](#the-gate)); `sr stack push` then puts it on GitHub as one stack
([Pushing a stack](#pushing-a-stack)). A design's stack is built and pushed by `sr task advance`
and opens draft PRs ([A design's stack](#a-designs-stack)). `add`,
`move`, `remove`, `list` and `show` keep the order and read local git only (no fetch, no
network).

```sh
sr stack add pr-groups T-127 T-128 T-129     # creates the stack if new, appends in this order
sr stack add pr-groups T-136 --at 3          # insert at a position
sr task add "Title" --kind build --stack pr-groups --design T-5 --covers 1 --brief-file brief.md   # onto the top
sr stack move pr-groups T-131 --to 2
sr stack remove pr-groups T-131
sr stack list [--all] [--json]
sr stack show pr-groups [--json]             # one row per member, bottom to top
sr stack send-back pr-groups T-128 --file note.md   # a member back to its builder
sr stack assemble pr-groups [--lead-message T-128=msg.md]...   # layer branches, nothing pushed
sr stack show pr-groups --push-plan          # the exact push plan and its sha256; writes nothing
sr stack push pr-groups --sha <hex>          # push it as one GitHub stack
sr stack cleanup pr-groups [--keep-remote]   # after it closed: layer refs, merged branches on origin
```

- A name is 1 to 40 characters of `a-z`, `0-9` and `-`, not starting with `-`, and is unique per
  workspace. `--trunk <branch>` sets a new stack's trunk (default: the repo's base).
- Members are build, debug or misc tasks of the stack's workspace that are open and in no
  other stack. Tasks that already started can join, which is how an existing chain is adopted.
- A task that is built on another (its branch contains commits of that task's own work) must
  stay above it. `add`, `move` and `remove` refuse an order that breaks this, naming both tasks;
  a member that started but lost its branch fails closed. Two tasks that only share the trunk
  are independent.
- `sr task start` on a member with no base flag starts the bottom member from the stack's trunk
  and any other from the branch of the member below (`--after`), refusing while that member has
  not started. A design stack's task starts from the top of its latest assembly, else the trunk. An explicit `--base`, `--base-local` or `--after` is used as given, and `sr
  stack show` flags it with `base is not the predecessor`.
- On a canceled or done stack, `add` and `move` are refused and `remove` is allowed. Once a
  stack's branches are pushed, layers are fixed (a design stack can still be fixed and updated, D-43). `add`, `move`, `remove`, `send-back`, `push`
  and `task add --stack` are refused from a worker.
- **A design's stack.** `sr task add` of a build or debug task linked to a design doc puts it in
  that design's open stack (`design-t<n>`, kind `design`), creating it for the first task; an
  open stack from before this (unpushed) is used instead. Its tasks join as they finish: `sr
  task advance <stack task>` assembles the ones that passed their checks and starts the gate
  ([The gate](#the-gate)), and a task that conflicts with the work already assembled is sent
  back to its builder mid-merge. `sr stack remove`, `move`, `--stack <other>` with `--design`,
  `sr task done` and `--base` or `--base-local` on `sr task start` are refused for its tasks;
  `sr task cancel` works until the push. `sr stack show` and `list` name the design and whether
  each task is `joined`, `ready_to_join` or `not_finished`. What happens from the push to
  "ready" is under [A design's stack](#a-designs-stack); never run `git spr` on a stack.

A member's lifecycle differs from a task outside a stack while its stack is open (its stack
task is neither done nor canceled):

- A build or debug member that passes review and the validation gate is at stage
  `awaiting_assembly`, status `ready`, instead of `ready`. Nobody is asked about push: it is
  pushed with the stack. It is not counted in NEED, and `sr task advance` says so. A commit
  after the gate sends it back to review, as for any `ready` task.
- A member is never closed automatically: automatic done skips it, and `sr task sweep` lists it
  as `stacked      closes with stack <name>` without looking up its PRs. This holds for misc
  members too, which have no pipeline stage.
- `sr task done` on a member is refused. Take it out first with `sr stack remove` (not allowed
  for a design stack's tasks), or cancel the stack task to abandon the stack; its members then
  behave as tasks outside a stack.
- `sr task cancel` on a member is refused while another member is built on it, and once the
  stack is pushed (in a design stack, once the member's own layer was pushed). Otherwise it cancels the task and takes it out of the stack, renumbering
  the positions.
- `sr stack send-back <name> T-n --file note.md` sends a build or debug member at
  `awaiting_assembly` back to its builder with the note (UTF-8, 1 byte to 64 KiB), through the
  same fix round as failed review findings: the builder's terminal is reused if it is live,
  the next review sees the note, and validation runs again. The note is untrusted data in the
  spec, and the builder's constraints (no push, no posting, plan scope) apply. It is recorded
  in `stack_send_back` and as `stack_send_back` events on the member and the stack task.

#### Assembling a stack

`sr stack assemble <name>` turns the members into one **layer branch** each, chained on the
trunk: `sr/stack/s<id>-<name>/<k>-t-<n>` (stack id, position, task). Layer k is one squashed
commit whose parent is layer k-1 (layer 1's parent is the trunk commit), so a PR per layer shows
only that task's change. Nothing is pushed and nothing is written to origin; the only network
call is a 60 s fetch of `origin/<trunk>` (a failed fetch fails the command, never a stale ref;
without an origin the local trunk is used).

- It runs only for an open, unpushed stack with at least one layer member, from the
  Director. On a design stack it takes the members that are ready and leaves the others for a
  later assembly. Otherwise every member must be ready and unchanged: a build or debug member at
  `awaiting_assembly` whose branch tip is its validated commit, a misc member whose latest
  attempt succeeded; each worktree clean and no worker running. A refusal names the member, its
  position and what to do (`sr task advance T-n`, or wait for its worker), and writes nothing
  (a moved HEAD is recorded as `head_moved`, as elsewhere).
- Each layer applies exactly the member's own changes: a three-way merge from the merge base of
  the member and the member below it, so a member that merged its predecessor, or whose
  predecessor got review fixes after it branched, still contributes only its own work. A
  conflict, an empty layer, a history with no or several merge bases, a lead message that
  cannot be chosen, or a member whose range carries commits of another canceled or open task
  not in the stack stops assembly before any ref is written. The report names the member and
  position (paths in a conflict are shown escaped), is recorded as a `stack_assembly_stopped`
  event on the stack task, and `sr stack send-back <name> T-n` hands the latest one that names
  T-n to that builder as data.
- A layer's message is the first commit of the member's own range, oldest first on the first
  parent, whose subject does not start with `fixup!`, `squash!`, `fixup:`, `review-response:`
  or `Merge `; its author and date are kept and the committer is you (from `git var
  GIT_COMMITTER_IDENT`). `--lead-message T-n=PATH` (a UTF-8 file, 1 byte to 64 KiB, once per
  task) replaces it, with you as author, and is how a member made only of fixups gets one.
  Every layer ends with an `sr-task: T-n` trailer written by sr; a forged `sr-task` line in a
  worker's message is replaced or, outside the trailer block, stops assembly. With
  `commit.gpgsign` on, layers are signed in the repo with your own signing setup.
- Merges and unsigned commits run in a scratch repo that ignores the repository's config,
  attributes, merge drivers, replace refs and grafts, and writes its objects into the real
  object store; layer refs are moved only by compare-and-swap with hooks off. A crash is
  recovered by the next `sr stack assemble` (or `sr stack show`): a pending assembly is adopted
  with the shas it recorded unless a layer ref was moved by someone else, in which case it is
  marked `abandoned`, no ref is changed, and the ref and the three shas are reported. Layer
  refs an earlier assembly made that the new one no longer names are deleted by
  compare-and-swap; one that moved is kept and reported as `stack_layer_kept`.
- Assembling again after nothing changed (same trunk commit, tips and merge bases, no
  `--lead-message`) recomputes nothing and says so. A changed member or a newer trunk makes a
  new assembly, with new commits.
- The stack task gets a worktree at `<repo>/.claude/worktrees/t-<n>`, **detached** at the top
  layer (so no layer branch is ever checked out), trusted and attached in Orca as `T-<n>: Stack
  <name>`. A later assembly moves it to the new top when it is detached, clean and at an
  earlier top; otherwise it is left alone with a warning. If Orca or trust fails, the assembly
  stays complete and the next `sr stack assemble` retries.
- `sr stack show` prints `assembled: yes (assembly n, top <sha>)` and its JSON carries
  `assembly` (`n`, `state`, `trunk_sha` and each layer's `position`, `task`, `branch`, `sha`,
  `source_tip`, `merge_base`; `null` before the first). Assembly needs git 2.40 or later.
- After a push, `sr stack assemble` is refused for a by-hand stack. A design stack is assembled again (D-43): merged tasks drop out, a send-back fix lands in its own commit in its layer, and the next `sr stack push` updates its PRs.
- It stops before writing anything when the stack has no gate, and while a gate validator or
  adjudicator of the stack task is running (it would move the worktree under it).

#### The gate

The gate is a list of commands (typically `mise run check`) that a validator runs on the **top
layer** of an assembled stack, from the stack task's worktree. It is the stack task's
validation, so it reuses the validator, its verdicts, `step_invalid` and the side-effect checks
of any task's gate.

- **The setting.** `sr repo set --gate <command>` (repeatable, one command each, run in order;
  `--clear-gate` unsets it). A command is one plain line of at most 1024 bytes: no control or
  bidirectional-format character, no backtick (use `$(...)`), at most 50 commands and 16 KiB.
  A refused value names the line and writes nothing. `sr repo show` prints it, and `--json`
  has `gate` (a list, or `null`).
- **`sr init` proposes, never sets.** When the repo has no gate and its root mise config defines
  a `check` task (`mise.toml` and the other config locations, or a `check` file in a mise tasks
  directory), `init` and `repo show` print `gate       unset; this repo's mise config defines
  a check task: sr repo set --gate "mise run check"`. It reads the config statically and never
  runs `mise`; a symlinked or malformed config is no proposal.
- **No gate, no assembly.** `sr stack assemble` stops with `stack <name> has no gate` unless the
  repo has one or `--gate-file PATH` (UTF-8, 1 byte to 16 KiB, same rules) gives this stack
  one. A file-given gate sticks to the stack; a later `--gate-file` replaces it, and a later
  `sr repo set --gate` does not.
- **The gate plan.** After an assembly, sr writes a plan for the stack task whose VALIDATION is
  one step per command (`sr plan show T-<stack task>`), by sr, not a worker, from the stack
  name and the commands alone, so the same text always has the same sha256. It needs your
  approval, because the commands run with your permissions: show it verbatim, then `sr plan
  approve T-<c> --rev <n> --sha <12>`. Re-assembling writes a new revision only when the text
  changed, or the last one was declined or sent back for revision; a changed text needs its own
  approval. No worker writes or amends it: `plan submit` and `plan amend-validation` are
  refused on a stack task, and so are `--agent`, `--model` and `--effort` on its approval.
- **Stages.** The stack task's stage is `assembling` (no complete assembly, a member not ready at
  its assembled commit, or no gate plan), `gate_approval`, `plan_changes`, `awaiting_gate`,
  `gating`, `gate_failed`, `gate_incomplete`, `awaiting_adjudication`, `adjudicating`,
  `adjudication_incomplete`, `step_invalid`, `stuck_round_limit`, `stuck_no_verdict` and
  `ready` ("ready to push"), then `pushing` and `pushed` ([Pushing a stack](#pushing-a-stack)), where it waits for the user's merge
  and closes under the repo's done-when ([Merging a stack](#merging-a-stack)). It
  never has a builder or review stage: a re-assembly that moves
  the top means a new gate (`awaiting_gate`), never review, and failed gates count toward
  `pipeline.max_failed_rounds` across assemblies, and stop for you at the fourth failed gate. On a
  design stack the count restarts after each passed gate.
- **`sr task advance <stack task>`.** At `awaiting_gate` and `gate_incomplete` it starts a
  validator on the top layer; at `awaiting_adjudication` it starts the adjudicator; at
  `assembling`, `gate_approval`, `plan_changes`, `gating`, `adjudicating` and `gate_failed` it
  refuses and says what is missing (the members it waits on, the approval, the running
  dispatch, the failed steps). At `ready` of a by-hand stack it prints `ready to push` and any
  waived steps, and names `sr stack show <name> --push-plan`; at `ready` of a design stack it
  pushes the draft PRs (below). Do not push layer branches or open PRs by hand.
  Before it starts the gate, every member must still be ready at its assembled commit (on a
  design stack, the ones that joined), the stack worktree must be clean and at the top, and no `sr validate suspect` flag may be open.
- **The pin.** The validator compares against the trunk commit the assembly was built on, not a
  fresh `origin/<trunk>`: nothing is fetched, so a trunk that moved since cannot change the
  gate. The attempt records it as `base_pin_sha`.
- **A failed gate.** With adjudication on (`adjudicate.enabled`), a failed gate is ruled on as
  for any task (D-26); a step ruled `real` makes the stack task `gate_failed` and counts as a
  failed round, and waivers with enough real signal make it `ready`. There is no builder to
  send a real failure to, so the gate is fixed in a member: `sr stack send-back <name> T-n
  --file note.md` sends that member back and attaches the **gate report** (the stack,
  assembly, top, gate dispatch and plan revision, and each step that went wrong with its
  evidence, escaped and capped at 64 KiB) as data, unless an assembly stop report names that
  member. When the member is ready again, `sr stack assemble` makes a new assembly and the
  gate runs on the new top.
- **A `fix` ruling never amends a stack gate.** The gate plan is generated from the gate text,
  and its steps are commands you approved, so an adjudicator's corrected step is only a
  proposal: the stack task goes to `step_invalid` (`fix proposed for step(s) N`). `sr validate
  accept` counts those steps as waived by you (or real with `--real`) and prints the proposed
  step; to adopt it, change the gate (`sr repo set --gate` or `--gate-file`) and rerun `sr
  stack assemble`, and approve the new text. `sr validate revise` reopens the gate the same
  way. Build and debug tasks keep D-26's automatic amendments.

#### Pushing a stack

Pushing is one step, and it is the only place sr writes a stack to GitHub: it creates the layer
branches on origin, opens one PR per layer and links them as one native GitHub stack. The user
merges it on GitHub, as a stack. A by-hand stack's push needs the user's approval, below; a
design's stack is pushed as drafts with none ([A design's stack](#a-designs-stack)).

```sh
sr stack show pr-groups --push-plan    # prints the plan and its sha256
sr stack push pr-groups --sha 3f2a9c0b71d4
```

- **The push plan** is built from the database, local git and origin's `host/owner/repo` (a
  fork's `upstream` is never used), for the latest complete assembly: per layer the branch, the
  commit, the PR base (the trunk, then the layer below), and the PR title (the layer commit's
  subject) and body (its body, trailers included, then `Layer k of N of stack <name>`). PRs of a
  by-hand stack open **ready**; a design stack's open as **drafts** (`sr stack ready` marks them). The last line is the sha256 of everything above it. Building it fails
  when a title or body holds a control character (a tab, and a newline in the body, are fine), a
  carriage return, or a zero-width or bidi mark, or is over 256 characters (title) or 64 KiB
  (body), so what the terminal shows is what GitHub gets; the error names the layer and suggests
  `sr stack assemble <name> --lead-message T-n=PATH`.
- **The approval is the sha.** `sr stack push` recomputes the plan and refuses unless `--sha` is
  at least 12 hex characters of its sha256, so the user has seen exactly this text; any
  re-assembly changes the plan and voids it. It is refused from a worker. Show the plan
  verbatim and ask; "push it" from the user is the approval, and the Director still passes
  the sha of the plan it showed.
- **Preconditions**, all checked before anything is written or sent: the stack task is `ready`
  (or `pushing`/`pushed`, for a rerun); the local layer refs are at the assembled shas; origin
  exists and gh is logged in to its host; `GET repos/<o>/<r>/stacks` answers (a 404 means
  stacked PRs are not available for that repo; sr never falls back to plain PRs); `gh extension
  list` has `github/gh-stack` (if not, sr stops and prints `gh extension install github/gh-stack`
  for you to run; a version that is not 0.x only warns); and origin's
  `sr/stack/s<id>-<name>/*` branches are in the state the push expects. On a first push none
  may exist (any branch under that prefix stops it, naming it and its sha).
- **What runs**, in order. The intent row (`stack_push`, with the plan sha) is written first.
  Then `git push --atomic` of every layer with an empty `--force-with-lease`, so the branches are
  created or nothing is, and no branch someone else made is ever moved; hooks are off, as for
  sr's other git writes. That records `branches_pushed_at` and closes each layer member whose
  validated commit its layer was assembled from (`done`, `stack: pushed in <branch> at
  <sha>`), then cleans them up: the worktree and `sr/t-<n>` go only when the pushed layer still
  holds the member's work (replaying assembly's merge from the recorded merge base) and origin
  has the layer at the pushed sha, so a member branch that moved after assembly keeps both,
  with the reason in the step. Then `gh pr create` per layer, bottom up, with the approved text
  (`--body-file`, never a shell, no reviewers, assignees or labels), `gh stack link` with the
  PR URLs in order and the trunk as `--base`, and a check through the API that every PR reports
  the same stack, its position, base and head. The PR numbers and the GitHub stack number are
  recorded, `task.pr_url` is set on each member, and `sr task advance <stack task>` prints them
  at `pushed`.
- **Rerun.** If anything stops it, run the same command with the same `--sha`: origin already
  holding the approved shas skips the git push (and records it if that was lost), an open PR
  that is exactly the approved one is reused, a wrong base, other text or a merged or closed PR
  stops it naming the PR (sr never edits one), `gh stack link` is additive and the API check
  always repeats. The stack task is `pushing` (`needs_attention`) until every result is
  recorded, then `pushed` (`waiting`, for the user's merge; the stack task closes under the
  repo's done-when, see [Merging a stack](#merging-a-stack)). Once pushed, the same command says
  `already pushed` and sends nothing.
- **After the push**, a newer assembly of a pushed stack is pushed as an update: the plan says
  `kind: update of assembly <m>`, shows `old -> new` per layer and the existing PRs (their text
  is never edited), and only the changed branches are pushed, each with
  `--force-with-lease` at the sha sr pushed before, so a cascading rebase is allowed but
  nothing anyone else pushed is replaced. No PR is created and nothing is linked again. Origin
  holding anything else (another sha, another branch under the prefix) stops it before anything
  is written. A design stack (D-43) also opens a PR for each new task on top, links every open PR
  again, and accepts GitHub's rebase of an open PR's branch.
- sr never opens a PR outside the stack, never requests reviewers, and never runs `gh stack
  rebase`, `push`, `sync`, `submit`, `modify`, `init` or `add`. `sr stack show` adds the pushed
  assembly, the GitHub stack number and each layer's PR number from the database.

`sr task list` shows `stack:<name>#<k>/<n>` (`stack:<name>:fix-of-T-<k>` for a fix, `stack:<name>`
on the stack task) and `sr task list --json` and `sr task show --json` carry a `stack` object,
`null` for a task outside every stack. The status page shows a `stack <name> · k/n` chip.

#### A design's stack

The flow of a design's stack, from its first task to "ready" (D-42 to D-45). The commands are
the same as above; what differs is who is asked and when.

```sh
sr task advance <stack task>              # joins finished tasks, runs the gate, pushes draft PRs
sr stack send-back <name> T-n --file note.md   # a fix after the push, then advance again
sr design check T-5                       # the whole-design check, once every task joined
sr stack ready <name>                     # prints the check and each PR; writes nothing
sr stack ready <name> --sha <hex>         # marks the PRs ready, on the user's yes
sr stack ready <name> --undo              # turns open ready PRs back to draft
```

- **Joining.** Each task joins at the next `sr task advance <stack task>` after it passed its
  checks, as one commit (signed when signing is on) with its own message and author, while others still run. A task
  that conflicts with the work already assembled goes back to its builder with that work
  merged in; its review, gate and check run again. A task's own changes are its branch
  against the same branch replayed with its own commits changing nothing, not git's merge
  base, which a rewritten lower commit would make wrong. A history with a root commit, a merge
  of three or more parents or a merge of unrelated histories leaves the task out of the
  assembly with a message. Failed gates count since the last passed one.
- **Drafts, with no question.** Once the gate passed, the same command pushes one draft PR per
  joined task, a design of one task included (a plain PR; GitHub links two or more). Every
  design push is a draft push: it needs no sha, and approving the design covers it. A fix
  after the push is sent back like any member; the next push squashes it into that task's
  commit, updates the same PRs and leaves their text alone. A push first turns every open PR
  back to draft if any is ready, and sends nothing if one stays ready. Merged PRs are final,
  and GitHub's rebase of the PRs above one is accepted when the change, message and author are
  the same.
- **Ready, on the user's yes.** `sr design check` runs once every task joined and the gate
  passed. `sr stack ready <name>` prints its result and each open PR's number, commit, title
  and body as GitHub holds them, with a sha256; `--sha` marks every open PR ready, links them
  and refuses unless the check passed on the assembly the PRs hold. `--despite-design-check
  "<their words>"` goes with `sr stack ready --sha`, not `sr stack push`: it records the words,
  covers one assembly and leaves the design open. A new task or revision makes the check due
  again and flags the stack (`needs_attention`) until `sr stack ready <name> --undo`.
- **Marked ready by hand.** `sr watch --once` reports an open PR of a pushed design stack that
  is ready though sr did not mark it, and changes nothing on GitHub (D-45). It exits 1, records a
  `stack_ready_by_hand` event once per new set of PRs, sends the Director one Orca status and
  flags the stack in `sr task list` and `sr stack show` with no GitHub call. The Director asks
  the user whether to turn the PRs back to draft (`sr stack ready <name> --undo`) or go ahead
  (`sr stack ready <name>`, with `--despite-design-check` only on their word when the check has
  not passed). `--undo`, `sr stack ready --sha` and the next push's turn-back clear the flag.
  Not reported: PRs of a `sr stack ready` run on the pushed assembly, finished or not, and PRs
  of a push from before drafts. An undo that did not finish is named as that, with
  `sr stack ready <name> --undo` to rerun it.
- **A repo that refuses drafts** gets the branches and no PRs until `sr stack ready` opens them,
  ready, with the text it printed. Once PRs are open they cannot go back to draft: a fix needs
  the sha of `sr stack show <name> --push-plan`, which names the PRs that stay ready and says the
  check has not passed on the new commits; the push updates those PRs, opens none and marks none.
  The stack stays flagged until the check passes on the new top and a later `sr stack ready`
  succeeds, and `--undo` changes nothing there and says why. Nothing is reported as marked by
  hand in such a repo.
- **Closing.** The stack and its tasks close only when all the work is on the trunk and no PR is
  open, at `sr watch --once` or `sr stack show <name>` (not `--json`, which neither reads GitHub
  nor closes). `sr task list` never reads GitHub; it says when the work is on the trunk and the
  PRs are not confirmed, and warns when `sr watch --once` has not run for ten minutes. A PR
  closed without merging needs the user.
- **Not `git spr`.** Never run `git spr` on a stack's branches or its tasks' worktrees: it
  would open a second set of PRs, force-push without a lease and skip the gate.

#### Merging a stack

sr does not merge. Merge the stack on GitHub **as a stack**: the merge button of the top PR
(which merges every PR below it), or `gh stack merge <stack number> --yes [--squash]`. Merging a
lower PR first also works inside the native stack: GitHub retargets the PRs above it. **Never
open a PR for a stack member outside the stack**, and never retarget one by hand: a PR that is
not in the native stack is not retargeted when the PR below it merges, and is left pointing at a
merged branch (sanic-review #66).

**A one-step merge.** After the stack's merge button or `gh stack merge`, GitHub reports each
PR above the lowest as merged into the layer branch right below it, though every PR's squash
commit is on the trunk. sr accepts that base only for the layer directly below, in the latest
push, and records the layer only once its work is on a freshly fetched `origin/<trunk>`. Any
other base, or work missing from the trunk, keeps the stack open and says so.

**Done.** The stack task is the done candidate, not its members (they closed at the push). Its
tip is the top pushed layer, so a stack worktree that gained a commit is not done. Under the
repo's `done_when` ([Close a task](#close-a-task)) it is done when:

| `done_when` | the stack task is done when |
|---|---|
| `pushed` | every layer is on origin at the sha sr pushed, or has landed on the trunk |
| `pr` | `pushed`, and one Stacks API call (`GET repos/<o>/<r>/stacks/<n>`) shows exactly the recorded PRs in order, each from its layer branch and open or merged. A GitHub stack that is gone, reordered, extended, or has a PR closed without merging is not done |
| `merged` | the top pushed layer has landed on the trunk (the content test of `merged`, against a fresh `origin/<trunk>`) |

The top having landed always meets `pushed` and `pr` too. A layer someone pushed to on origin
(or that GitHub's "Rebase stack" rewrote) is not at its pushed sha, so the rule is unmet; once
the user decides the stack is done anyway, `sr task done T-n` closes the stack task by hand,
allowed only once it is `pushed` (earlier it says so and names `sr task cancel`). A design
stack's task is never closed by hand: `sr task done` is refused and points to `sr stack show`.

**Automatic done** ([Automatic done](#automatic-done)) probes a stack task only at stage
`pushed`, under the same budget, cache and `done_check` events as any task: a stack that is
`ready`, `pushing`, or has a newer assembly than its push is never closed. A closed stack task
is cleaned up like any task, except that **automatic done never deletes a branch on origin**.

**Cleanup** of a stack task adds two steps after `terminals`, `worktree`, `build`, `branch` (it
has none) and `trust`:

- `layers`: deletes each local layer ref `sr/stack/s<id>-<name>/<k>-t-<n>` with a
  compare-and-swap at its assembled sha, once the rule is met for that layer (landed for
  `merged`; on origin at that sha, or landed, for `pushed` and `pr`). A ref at another sha, a
  layer that does not meet the rule yet, or an unset done-when keeps it, with the reason. A
  stack that was canceled before its push keeps its layer refs; its clean worktree still goes
  once its HEAD is the top layer's commit, which the refs keep reachable.
- `remote`: deletes layer branches **on origin**, and only on request: `sr stack cleanup
  <name>` or `sr task cleanup T-n` of the stack task, never automatic done, `sr task done`,
  `sr task cleanup --all` or `--keep-remote`. Both are refused from a worker and are the
  Director's, on the user's go-ahead. Per layer, bottom to top, just before, all of these
  must hold: its recorded PR is **merged** (not merely closed) in the GitHub stack, its pushed
  sha has landed on the trunk, no open PR in the repo has it as its base, origin has it at the
  sha sr pushed (a branch that is already gone counts as deleted), and it is under the stack's
  own `sr/stack/s<id>-<name>/`. The delete is `git push origin
  --force-with-lease=refs/heads/<layer>:<pushed sha> :refs/heads/<layer>`, one per layer, so a
  branch that moved between the check and the push is kept. A layer that fails a condition is
  kept and the step names it and why (`PR #102 is open`, `origin has it at <x>, not the pushed
  <y>`, `PR #105 is based on it`). Each deletion is a `stack_remote_deleted` event.

```sh
sr stack cleanup pr-groups                 # the stack task is closed: delete what is merged
sr stack cleanup pr-groups --keep-remote   # layer refs and worktree only; origin is left alone
```

`sr stack cleanup` refuses while the stack task is open. Enabling **Automatically delete head
branches** in the repo's settings does the same on GitHub's side and is compatible; sr suggests
it and never changes repo settings.

### Doc tasks

Spec, plan and design work that is reference material, not code, is a `doc` task (D-18): it is
written, approved and stored, never branched, reviewed like code, or merged.

```sh
sr task add "Phase 6 spec" --kind doc --brief-file brief.md   # --review adds one review
sr task start T-5          # a writer on the planner model, in a read-only task worktree
```

The writer researches the repo, writes markdown outside the worktree (it may not edit,
create or commit anything there), and stores it with `sr doc submit <file>` (`-` reads stdin;
256 KiB at most). Each submit is an append-only revision with a sha256, like a plan, and
refused when the worktree's HEAD is off the task's start commit or has changed or untracked
files (recorded as `doc_worktree_changed`; the writer reports it, sr never merges it).

```sh
sr doc list                  # this workspace's doc tasks; --all, --json; `list T-5` per revision
sr doc show T-5 --summary    # revision, sha256, decision and the path; --rev N, --json
sr doc diff T-5 --from 1     # unified diff of two revisions (--to, default the latest)
```

Each submit also mirrors the latest revision to `<data dir>/docs/<repo>/T-<n>-<slug>.md`,
beside the database (`$SR_DB` or `--db` moves both; `~/.local/share/overseer/docs/...` by
default). Repos that share a basename get `-<repo id>` on all but the first. `sr doc show`
prints that path, so a later task's brief can cite it. The file is a cache of the database:
`sr doc show` and `sr doc list T-n` rewrite it when it is missing or edited.

The Director relays a doc like a plan and records the user's decision for an exact
revision and sha:

```sh
sr doc approve T-5 --rev 2 --sha 3f2a9c0b71d4
sr doc request-changes T-5 --rev 2 --sha 3f2a9c0b71d4 "Cut section 4"
```

Same checks as `sr plan approve`: latest revision, at least 12 hex characters of the sha256,
once per revision, never from a worker context. **Approving closes the task** (`done`): there
is no branch to push and no done-when rule, and `sr task done` is refused on a doc task.
Cleanup removes the worktree and branch only when both are still at the task's start commit
and clean; the writer is still running when the approval lands, so run
`sr task cleanup T-5` after its `worker_done`. Commits or changes in a doc worktree are an
error cleanup reports and keeps (nothing is merged or deleted), so approve, cancel and cleanup
exit non-zero until you inspect it and rerun with `--keep-worktree` or remove it yourself.

There is no review by default: spec review rounds were the worst thrash. `--review` on
`sr task add` gives a task one full review of the first revision before the user sees it
(`sr task advance T-5` starts it); a failed review's blocker and should_fix findings go to
the writer, and later reviews are re-reviews of the delta between revisions (`sr doc diff`),
up to `pipeline.max_failed_rounds`, and never past 4 failed reviews without you. Once a revision passes, no more reviews run. Approving a
`--review` task whose review has not passed needs `--skip-review`, which the event records.

### Designs

Every new build and debug task is judged against a design (D-34): an approved design doc, or the
user's own request. On an `auto` task the plan and the result are judged against it.

```sh
sr task add "The design" --kind doc --design-doc --brief-file brief.md   # a design doc
sr task add "The design, v2" --kind doc --design-doc --revises T-5 ...   # replaces T-5
sr task add "Part one" --kind build --design T-5 --covers 1,3 --brief "..."
sr task add "One-off" --kind build --request "Fix the typo in the header" \
    --goal "The header has no typo" --done "The header reads correctly" --done "A test covers it"
sr design list               # this workspace's design docs; --all, --json
sr design show T-5           # revision, sha256, chain, linked tasks, uncovered items; --json
sr design check T-5          # check the whole design, once it is due
```

**Design doc.** `--design-doc` makes a doc task (see [Doc tasks](#doc-tasks)) whose every
revision `sr doc submit` parses and refuses, naming what is missing, unless it has a goal (a
`**Goal:**` line or a `Goal` heading), `Key decisions`, `What must not change` and `Done means`
(or `Done`) with items numbered 1 to n and no gap or repeat. Other sections are allowed and
headings inside code fences are ignored, and a fence
that never closes is refused. It holds at most 50 items of 2,000 characters. Approval
closes a doc task, so a changed design is a new doc task with `--revises T-n`; only the newest
design of a chain can be revised, by one open task at a time.

**Links.** `--design T-n --covers 1,3` pins the task to the approved revision, its sha256 and the
items it covers, and needs a non-empty brief: workers on `user` tasks never see the design, and
on `auto` tasks the pinned design goes beside the brief, not instead of it. It is refused when the design is unapproved, canceled, replaced (the error names the
replacement), not a design doc or in another repo, or when an item number is missing, repeated or
unknown. A refused add leaves no task behind. Nothing moves a task to a newer revision: `sr task
list` marks an open task on an older one `design:old`, and `sr task show` names the newer
revision. A task from before designs prints `design     none (added before designs)`.

**Requests.** `--request <text>` or `--request-file <path>` (`-` reads stdin), `--goal` and one or
more `--done` store the user's own words, the goal and the items as the task's design. It is
printed as `from the user's request, not approved by the user`, covers every item and starts
without waiting for anyone. sr writes the brief the worker reads: the request verbatim, then the
goal and the numbered items, then any `--brief` under `Coordinator's notes`. sr cannot prove the
text is the user's wording, so `sr task show` prints it in full. The request is at most 64 KiB.

`sr design show` lists each "done" item with the tasks that cover it and the items no task covers.
A canceled task covers nothing; a task on an older revision covers an item of the newest only when
its text is the same apart from whitespace. Design and request text is untrusted: it is printed
with control characters escaped. Creating a link or a request, `--design-doc` and `repo set
--plan-approval` are refused from a worker. `repo set --plan-approval auto|user` (default `auto`)
is copied onto a build or debug task when it is added and cannot change after that; every task
from before designs is `user`.

### Design checks

A fresh, read-only `design-checker` worker judges the result against the design (D-37). Tasks
already started when this shipped are not checked.

**After each task.** At `awaiting_validation`, one `sr task advance` starts the gate and the
checker on the same commit (D-57), and `ready`, `awaiting_assembly` and automatic done wait for
both. A task whose gate passed before this, with no check at that commit, stays at
`awaiting_design_check` and `sr task advance` starts the checker. A gate that fails counts as
before; an unmet check counts only once a gate that settles ready judges it, and a failed gate
beside an unmet check is `gate_and_check_failed`: one failed round, both sets of findings to the
builder. While the gate has not reported on a plan step, `sr check exec` on that step waits for it
(up to 480 seconds), and refuses the rerun if the validator refused the step. The checker
reports one `met` or `not_met` row per covered item with `sr check submit`. A `met` row needs a
rerun that exited 0 (`sr check exec --dispatch <id> --item N -- <command>`, at most 4 per item
and 30 per attempt) or a quoted line of a tracked file. An unmet item goes back to the builder
as a failed round. When several tasks share an item, a row may leave the rest to one of them; a checker already
running is refused once and shown the part. A check stops counting when the task's work moves
on.

**The whole design.** It is due once every task covering it has landed, or all are in one
assembled stack that passed its gate. A merged PR lands a task only if its base is the trunk. `sr design list` and `sr design show` print `waiting`,
`check due`, `checking`, `open` or `met`; only a passing check gives `met`. `sr design check T-5`
starts it, as a task of kind `check`. A newer assembly or a new linked task makes it due again.
As for doc tasks, remove its worktree with `sr task cleanup` once the checker has ended.
If a task is done but `sr` cannot find its work on the trunk, `sr design show T-5
--confirm-landed T-7` records your word.

**Ready.** A design stack's PRs open as drafts and need no check. `sr stack ready <name>` prints
the check and the exact PR text with a sha256, and `--sha` marks the PRs ready only once the check
has passed on the pushed assembly. `--despite-design-check "<your words>"` does it anyway for
that assembly, records the words and leaves the design open. A PR marked ready by hand before the
check passed is reported by `sr watch --once`, and the Director asks you whether to turn it
back to draft (`sr stack ready <name> --undo`) or go ahead without the check; sr never decides
that for you ([A design's stack](#a-designs-stack)).

```sh
sr check show T-7            # rows, evidence, deviations, files the plan does not name; --json
```

A report also lists deviations and choices, who made each and why, plus what `sr` recorded
itself: assumptions, automatic approvals, round decisions and skipped or overridden checks.

**Every check's entries are kept** (D-41). `sr task show`, `sr check show`, the report at `ready`
and the push plan list the deviations and choices of all checks, each once, with a reference such
as `T-2#1` and the checks that reported it. An entry stands until a later check names it in
`resolved` with a reason; leaving it out changes nothing, and reporting it again makes it stand
again. A task check resolves its own task's entries; a whole-design check also resolves its
tasks'.

**"Must not change" rules.** The whole-design checker reports one `kept` or `broken` row for each
rule of that section: each top-level list item and each separate paragraph, with the heading and
introducing line it stands under. A report that misses one is refused. A `broken` row leaves the
design `open`, as an unmet item does, including when you agreed to break it.
`sr design check` and `--confirm-landed` are refused from a worker.

### The user's decisions in review

Reviewers also check the work against what you said in the Director chat. Every command a
Director chat runs on a task (`task add|start|advance|bind`, `plan approve|request-changes`,
`answer`, ...) records that chat's session id on the task. At the start of every review and
re-review, `sr` reads your own messages from those chats' transcripts (never assistant text, tool
results, pasted content or system reminders; the one exception is your answers to
AskUserQuestion), has a tool-less `claude -p` call pick the decisions that bear on the task, and
keeps only quotes that are verbatim spans of what you wrote. The reviewer gets them in a nonced
block and reports each as `kept`, `contradicted` or `not_addressed` with the plan, code or commit
line it relied on; a contradiction is a `blocker`. A task with no recorded chat, a deleted
transcript or a failed mining still reviews and says no decision log was available.

```sh
sr decisions show T-1 [--all] [--json]          # the log in force; --all adds drops, edits, minings
sr decisions mine T-1                            # mine now, to check the log before a review
sr decisions drop T-1 u-3f2a9c0b71d4 --reason "that was about another task"
sr decisions restore T-1 u-3f2a9c0b71d4
sr decisions add T-1 --quote "no polling, load at startup" --at 2026-12-08T20:21:00Z --reason "missed"
sr decisions add T-1 --from u-3f2a9c0b71d4 --quote "squash and push fix-ups" --reason "the rest of u-3f2a9c0b71d4, dropped"
sr decisions keep T-1 u-3f2a9c0b71d4 --reason "the design did not change this"   # at awaiting_decision_confirm only
```

A reviewer may also rate a decision `superseded`: a later decision, or the task's approved
design, replaced it. `sr` checks the cited key, that the replacing decision is later, and both
quotes, and the review passes on that row (a partly replaced decision's remaining words are
still judged). The task then waits at `awaiting_decision_confirm`: the Director drops the entry
(`add --from` re-adds any surviving words) or keeps it. A keep counts as a failed review, and
the builder gets it as a `blocker`. See D-55 in [docs/decisions.md](docs/decisions.md).

The write commands are refused from a worker and record who made each change. `sr task show` and
`sr plan show --summary` list the decisions in force and, for the latest review, one row per
decision. Quotes are stored in `sr.db` and printed by those commands only; events and the status
page carry counts and keys. `sr task advance` can wait on the model call. Settings:

```toml
[decisions]
enabled = true                      # false: reviews run without a log
model = "claude-haiku-5-5"          # the model that picks decisions; no tools
effort = "low"
timeout_secs = 180                  # 10 to 1800
```

The binary is `$SR_CLAUDE`, else `claude` on `PATH`. A plan that contradicts a decision is
caught only at the first review, after the build. See D-24 in [docs/decisions.md](docs/decisions.md).

### Models per role

Every worker start passes `--model` and `--effort` to Orca for its role, and records them on
the attempt (`sr task show`, and `attempts` in `--json`). The settings live in
`~/.config/sr/config.toml` (`$XDG_CONFIG_HOME/sr/config.toml` when that is set to an absolute
path; `$SR_CONFIG` overrides both). A missing file means the defaults; each key falls back on
its own.

| Role | When | Default model | Effort |
|---|---|---|---|
| `planner` | writes the plan of a build or debug task, and every doc task's document | `claude-opus-5-5` | `medium` |
| `builder` | builds the approved plan; misc tasks | `claude-sonnet-5-5` | `high` |
| `reviewer` | the first review on an approved plan, and a full review after rewritten history; a doc task's first review | `claude-opus-5-5` | `high` |
| `re-review` | any review after the first on the same approved plan or doc | `claude-sonnet-5-5` | `high` |
| `validator` | the validation gate | `claude-haiku-5-5` | `high` |
| `plan-reviewer` | the plan review before the user's approval, first review and re-review | the `reviewer`'s | the `reviewer`'s |
| `round-decider` | the decision at a failed-round limit | `claude-opus-5-5` | `high` |
| `design-checker` | the check of a task's result, and of a whole design | `claude-opus-5-5` | `high` |

```toml
[builder]
model = "claude-sonnet-5-5"
effort = "high"

[coordinator]                       # not used by sr; read by the Director skill
subagent_model = "claude-sonnet-5-5"
code_review_model = "claude-opus-5-5"

[pipeline]
max_failed_rounds = 2               # failed rounds before a round decision; 1 to 20

[plan_review]
enabled = true                      # review each plan before you see it
max_rounds = 2                      # failed plan reviews in one cycle before a round decision; 1 to 20
```

```sh
sr config show                     # every key, its value, and whether it came from the file
sr config set re-review.effort max # edits the file, keeping comments and other keys
sr config set pipeline.max_failed_rounds 3
```

sr does not use the `[coordinator]` keys. The Director picks its own subagents' models
from `sr config show`: `coordinator.subagent_model` for ordinary subagents (research,
exploration, critique passes) and `coordinator.code_review_model` for code-review subagents.

Efforts are `low`, `medium`, `high`, `xhigh` and `max`; `max_failed_rounds` is a TOML integer.
A malformed file, an unknown section or key, or a bad value is an error naming the file and
the key; it is never ignored. Fix
rounds after review or validation run in the builder's terminal and keep its model, since Orca
takes no `--model` with `--terminal`; a build reuses an earlier builder terminal only when its
model and effort match. If Orca refuses a model and effort pair, the start fails with Orca's
message and the role and key to change; sr never drops the flag.

### Lean worker launch

A worker's first API call is about 58k tokens before it reads any code, and every later call
re-reads it. Before each `worker-start`, sr writes `.claude/settings.local.json` into the task
worktree (Claude Code reads project settings from there) to cut that baseline:

- `permissions.deny` for interactive-only and orchestration tools (`Artifact`,
  `AskUserQuestion`, plan-mode and worktree tools, cron, `Workflow`, and a few more) and for
  the claude.ai connectors (`mcp__claude_ai_*`). Other MCP servers, from your `~/.claude.json`,
  the repo's `.mcp.json` or a plugin, keep working.
- `skillOverrides` set to `off` for every skill sr can name except `commit`.
- `enableWorkflows`, `autoMemoryEnabled` and `includeGitInstructions` off.
- With `claude_md = "exclude"`, `claudeMdExcludes` for the `CLAUDE.md` of `~/.claude` and every
  account dir (`$CLAUDE_CONFIG_DIR` and each `~/.claude-*`), as written and symlink-resolved.
  Repo and worktree `CLAUDE.md` files are never excluded.

Workers keep Bash (`sr`, `orca`, `git`, builds), Read, Edit, Write, Skill, subagents,
`ToolSearch`, the web tools, Orca's agent hooks and plugin, and the `/commit` skill. On a
measured builder spec the first call went from 58.3k to 29.6k tokens (D-17).

The file is rewritten on every dispatch, so a config change reaches the next worker, and Claude
Code reloads it in a running session. sr never overwrites one it did not write: a file that is
tracked in the repo, or that exists and no longer matches the hash sr recorded, is left as it
is, the start goes ahead, and sr prints `lean      skipped: <why>`. If git does not already
ignore the file, sr appends `/.claude/settings.local.json` to the repo's `.git/info/exclude`,
so `git add -A` does not pick it up, and the reviewer's and validator's untracked-file check
skips it while it is unchanged. Each attempt records
`on`, `off` or `skipped` (`sr stats` has a LEAN table to compare them).

Cleanup treats the file as sr's own: a worktree whose only ignored file is the unchanged lean
file (or a `.claude/` that sr created and that holds nothing else) is removed with it, and the
detail says `sr lean settings deleted`. A file someone edited, or other files in `.claude/`,
hold the worktree like any ignored file that is not build output.

```toml
[lean]
enabled = true                  # false: no file, no change to the launch
claude_md = "keep"              # "exclude" hides your CLAUDE.md; needs worker_rules
worker_rules = ""               # file whose text goes into every worker spec
keep_skills = ["commit"]        # skills workers still see
hide_skills = []                # extra skill names to hide
deny_tools = ["Artifact", "AskUserQuestion", "..."]  # replaces the default list
deny_mcp = ["mcp__claude_ai_*"] # replaces the default; [] keeps every MCP server
```

Every `deny_mcp` entry must start with `mcp__`; core tools go in `deny_tools`. `sr config set`
takes `lean.enabled`, `lean.claude_md` and `lean.worker_rules`; the lists are edited by hand.
`worker_rules` (an absolute or `~/` path, at most 32 KiB) is added to every spec under a
`## House rules` heading, after the fixed constraints and before the brief. With
`claude_md = "exclude"` it must name a readable, non-empty file, or every start fails naming
both keys: excluding `CLAUDE.md` with nothing in its place would drop the rules workers need.
`sr config show` lists each key and where it came from. Turn the whole thing off with
`sr config set lean.enabled false` (`worker_rules` then also stops applying).

The skill and tool names are fixed lists tied to Claude Code 2.1.x; a name Claude Code does
not know is ignored, and a new default skill or tool stays visible until the list is updated.

### Worker hooks

The same file carries a Claude Code `Stop` hook, `sr worker-hook stop`, that holds a worker
until it has handed back to sr or Orca (D-30). A builder must send `worker_done`, a planner
must `sr plan submit`, a doc writer `sr doc submit`, a reviewer `sr review submit` and a
validator `sr validate submit`; an open question or escalation through Orca also lets a worker
stop. Otherwise the stop is blocked with a reason that names the missing command. The hook
never blocks twice in a row, and fails open on any error and for any session it cannot tie to
a dispatch, so the Director is never held. It does not depend on `lean.enabled`.

A second hook, a `SessionStart` hook with matcher `compact` (`sr worker-hook session-start`),
re-injects the task state after a worker's context is compacted (D-31): the task, the worker's
role and dispatch, the approved plan revision and sha, the pinned base, the open blocker and
`should_fix` findings or failed gate steps its fix round was sent, and the fixed constraints
that matter after compaction. Worker-written text sits in a delimited untrusted block; the
output is capped at 8,000 characters, and a cut one names the command that prints the rest,
`sr worker-hook context --dispatch <id>`. The hook injects nothing, and exits 0, for a session
it cannot tie to a running dispatch or on any error.

Each start prints `hooks     on`, `off` or `skipped: <why>` after the `lean` line. A skipped
file (tracked, edited or not sr's) skips the hooks the same way it skips lean. Claude Code
reads hooks when a session starts, so a worker placed in a reused terminal is gated only if
that session started with the file. Turn it off with `sr config set hooks.enabled false`:

```toml
[hooks]
enabled = true                  # false: no Stop or SessionStart hook in new worker worktrees; running ones stop acting
```

### Token usage

When an attempt has settled for a minute, sr reads its Claude transcripts and records the
input, cache-write, cache-read and output tokens per model. It looks under
`~/.claude/projects/<worktree path with every non-alphanumeric character replaced by ->/` (and
the `projects` dir of every Claude config `sr init` registered), takes the session that started
within two minutes of the attempt, with its `subagents/` transcripts, and counts each
assistant message once. A fix round that reused the builder's terminal gets its own slice of
that session. Usage that cannot be found is `unknown`, not zero.

```sh
sr task show T-1           # per-attempt usage and a task total
sr stats                   # this workspace by task, role, model and lean launch; --all, --since 2026-11-01, --json
sr stats --backfill        # first read attempts that settled before sr tracked usage, or were unknown
```

The weighted column is input + 1.25 × cache write + 0.1 × cache read + 5 × output, in
input-token equivalents: relative to the input price, not dollars, and not comparable across
models with different prices.

### Close a task

```sh
sr task done T-1 --reason "merged #42"
sr task cancel T-1 --reason "superseded by T-3"
sr task cleanup T-1          # retry cleanup on a done or canceled task
sr task cleanup --all        # every done or canceled task of the workspace that has something left
sr task cleanup T-9 [--keep-remote]   # a stack task: also deletes merged layer branches on origin
sr task sweep [--apply]      # open tasks whose PRs merged or closed, or whose work landed
```

Both close the task first, then clean up after it (D-12). Cleanup never stops the task from
closing. The steps run in order:

1. **Terminals:** release every worker attempt not already released. A worker that reported
   `worker_done` is released even while its terminal is live, and counts as ended once Orca
   answers `released`. If any other worker may still be running, Orca answers a reported
   worker's release with `release_pending` (it will auto-release) or `retained` (it never
   will: a user took the terminal over, or a later attempt reused it), or Orca's worker list
   cannot be read, nothing else runs. A worker whose terminal Orca shows ended or stale counts
   as ended when sr finds no process of it (D-27, below); otherwise close its terminal and
   rerun with `--worker-ended`.
2. **Worktree:** `git worktree remove` without `--force`.
3. **Build output:** when the worktree is still there, whatever kept it, delete its ignored
   build output (`target/`, `node_modules/`, `dist/` and the other directories listed under
   Worktree below) and report what went and how much space it freed (D-21). A removed worktree
   takes its build output with it, so this step is then `skipped`. It never runs while a
   worker may still be running, and never touches ignored files that are not build output, a
   directory with a nested git repo under it, anything behind a symlink, or a directory at the
   task's path that its repo does not list as a worktree.
4. **Branch:** delete `sr/t-<n>` once its worktree is gone. A branch that is the local base
   of an open task (started with `--after` it, or `--base-local` naming it) is kept, and the
   step says `local base of T-<m>`; the next `sr task cleanup` after those tasks close deletes
   it.
5. **Trust:** drop the worktree's trust entries from each recorded `.claude.json`.

Only work that meets the repo's done-when rule is removed. For `pushed` and `pr` the task's
remote branch is fetched first, and the tip must equal it or be one of its ancestors; the
remote branch itself is never deleted. "Landed" is a content test against `origin/<base>`
(fetched first) or the local `<base>`, so rebase and squash merges count; content that only a
merge commit carries, or that the base reverted, does not. The worktree and branch are kept
on purpose (the step is `skipped`, and the command exits 0) when:

- the tip does not meet the rule: not merged, not pushed, or no open or merged PR;
- the rule is not set for the repo;
- the tree has uncommitted or untracked paths, or a rebase, merge, cherry-pick, revert or
  bisect in progress;
- it holds ignored files other than build output (`target/`, `node_modules/`, `.DS_Store`
  and the like): an ignored `.env` or notes file keeps it, though its build output is still
  deleted. An ignored directory declared in `cleanup.durable` (default: `investigations/`
  copied to `~/investigations`) does not keep it once every file under it is proven to
  exist at the destination, identical or newer there (D-25); otherwise the reason is `ignored
  files with no verified durable copy`;
- a nested or bare git repo sits under an ignored path (a `build/_deps/<dep>` checkout, say);
- any worker that has not reported `worker_done` may still be running, including one Orca
  answers with a stale terminal handle when sr's process probe cannot prove it gone, until you
  pass `--worker-ended`;
- a process of a worker is still running (its environment has the terminal's handle, or its
  working directory is in the worktree); `--worker-ended` does not cover it;
- Orca answers a reported worker's release with `release_pending`, or with `retained` or
  `release_unknown` when the probe cannot prove the worker gone and you have not yet passed
  `--worker-ended`;
- automatic done detection closed a build or debug task, and the worktree's `HEAD` or the
  branch tip is no longer the commit the passing validation checked. (It only closes such a
  task at that commit; if the tip has moved, it records `head_moved` and leaves the task
  open. `sr task done` does not check this.)

The branch is also kept while another worktree has it checked out or is rebasing it, or when
it moved after the check.

They are also kept when cleanup cannot decide because of an error. The step is then `failed`,
and the command exits 1:

- Orca's worker list cannot be read (the terminals step fails and the rest are skipped);
- Orca errors showing a worker that has not reported (any answer but `dispatch_not_found`),
  or looking up the terminal of a worker it no longer reports;
- releasing a reported worker's terminal errors or times out, rather than Orca answering;
- whether the worktree still exists cannot be checked (the branch and trust steps are then
  skipped, so trust is never dropped for a worktree that may remain);
- git fails while checking that the task's branch still exists;
- an in-progress marker (`rebase-merge`, `MERGE_HEAD` and the like) cannot be checked, or a
  directory under an ignored path cannot be read while scanning for nested git repos, or a
  source or destination path cannot be read while checking a durable copy;
- build output of a kept worktree cannot be scanned or deleted (the build step fails, and
  what it deleted before the error is still reported);
- a rebase or bisect state file, or the `worktrees/` directory, exists but cannot be read
  (the branch step fails);
- fetching the trunk or the branch the rule needs fails or times out, `gh` cannot be asked
  about PRs, or the rule cannot be checked at all (no `origin` remote for `pushed` or `pr`);
- the repo's done-when rule is malformed.
`--keep-worktree` (on done, cancel and cleanup) skips the worktree, branch and trust steps,
and still releases terminals and deletes build output: the worktree, its branch and every
non-build file stay, and the next build starts from scratch.

Each step is recorded on the task as a `cleanup_<step>` event whose body starts `taken`,
`skipped` or `failed` and says why anything was kept; `sr task show` lists them. Once you
have dealt with the reason, rerun `sr task cleanup T-1`. It runs the same steps and refuses a
task that is still open.

`skipped` means sr chose to keep something: one of the keeps above, `--keep-worktree`, or
nothing left to do. It is not an error, and `done`, `cancel` and `cleanup` still exit 0.
`failed` means a step errored: one of the errors above, or Orca would not release a terminal,
git could not remove the worktree, a Claude config could not be rewritten. Every step still runs and is
recorded, then the command exits 1 naming the failed steps. The task stays closed: fix the
cause and run `sr task cleanup T-1`, not `done` or `cancel` again. An automatic close only
warns about a failed step.

A reader that goes away never stops a command: a closed pipe (`sr task cancel T-1 | head
-1`) is ignored. Any other stdout write error, such as a full disk under a redirect, makes
every command exit 1 once it has finished; stderr says which kind it was:

- A command that changes state (`init`, `repo set`, `task add`, `start`, `advance`, `done`,
  `cancel`, `cleanup`, `sweep --apply`, `plan submit`, `plan approve`, `plan request-changes`,
  `review submit`, `validate submit`, `answer`, `note`, `gc` without `--dry-run`) prints
  `` sr: `sr task cancel` completed; only its output was lost ``. It did run: check
  `sr task show T-1` instead of running it again.
- A read-only command (`task list`, `task show`, `task sweep`, `plan status`, `plan show`, `questions`,
  `repo show`, `gc --dry-run`, `ui`) prints `` sr: `sr task list` lost its output ``, and is safe to run
  again. An automatic done it made on the way is not repeated.

A command that failed reports its own error instead, never "completed". Stderr write errors
of any kind are ignored.

#### When a worker counts as ended (D-27)

Orca cannot prove that the processes of a worker's terminal are gone, so sr looks itself. On
Linux and macOS it scans once per command for processes of your user that carry
`ORCA_TERMINAL_HANDLE=<the worker's terminal>` in their environment, or whose working directory
is the task's worktree or below it. Linux is read from `/proc`, macOS through libproc and
sysctl. The processes of the sccache binary sr sets up for Rust
workers are ignored. The scan proves absence only when it can see Orca's terminal processes: it
must find a process (sr's own counts) whose `ORCA_RUNTIME_SOURCE_INCARNATION` is the runtime id
Orca's `terminal show` answered with. Run `sr` in an Orca terminal of the same runtime; from
another host, PID namespace or a `hidepid` mount the probe is inconclusive.

A worker counts as ended, without `--worker-ended`, when Orca shows its terminal ended
(disconnected, with an exit cause such as `operator_close`) or stale and the probe finds no
process, in these cases, for a `succeeded` and a `failed` worker alike:

- Orca answers the worker's release with `retained` (any reason: `ownership_transferred`,
  `user_takeover`, `user_kept`, `user_requested`, `external_terminal`, `identity_unproven`,
  `no_owned_resource`);
- Orca answers it with `release_unknown` (the recorded terminal no longer resolves);
- Orca no longer knows the dispatch (`dispatch_not_found`), whether it answers that to
  `worker-show` or to the release of a worker that reported: both follow these same rules;
- Orca reports the dispatch `abandoned`.

The proof is recorded as a `worker_ended_proven` event from `sr`. sr never closes a terminal
Orca keeps for you: the step names `orca terminal close --terminal <handle>` so you can tidy
the tab.

A **process the probe finds blocks cleanup, and `--worker-ended` does not clear it**: the hold
names each pid, and so does a process found in the worktree when no terminal handle is
recorded. A live or detached terminal and any other Orca error keep blocking as well.
When the probe is inconclusive, the old rules apply and the hold says why:

- `--worker-ended` clears a terminal Orca shows ended or stale, and an attempt with no recorded
  terminal; each use is recorded as a `worker_ended_confirmed` event. Pass it only once you
  know the worker is gone.
- A worker that reported `succeeded` whose `retained` terminal Orca shows ended still lets the
  build output go (D-23): `worktree`, `branch` and `trust` are `skipped` ("only build output is
  reclaimed"), and the task's target directory goes too.
- `release_pending` still waits for Orca.

A long-running daemon a worker started (a Gradle or Bazel server) keeps its worktree as its
working directory and so blocks cleanup until it exits; the hold names it. A process that
clears its environment and leaves the worktree is not seen. With System Integrity Protection on,
macOS can also hide the environment of a system binary such as `/bin/zsh`, so one left running
outside the worktree is missed.

#### Clean up a whole workspace

```sh
sr task cleanup --all [--confirm-workspace <workspace>]
```

Runs the cleanup above for every done or canceled task of the workspace that still has a
worktree, a branch or an unreleased worker, then prints a summary:

```
summary  12 tasks: 9 cleaned up, 3 kept; 40 done or canceled task(s) had nothing left
  T-49  removed worktree, branch, trust; build 13.2 GB
  T-70  kept: worker ctx_2e5aaabb9026 ... rerun `sr task cleanup T-70 --worker-ended`
  T-41  kept on request (--keep-worktree); run `sr task cleanup T-41` to remove it
```

It conflicts with a task id, `--worker-ended` (that confirmation is per task) and
`--keep-worktree`, and it is refused from a worker. A task whose worktree step was skipped for
`--keep-worktree` is left alone; run `sr task cleanup T-n` without the flag to lift that. The
exit status is 1 when any step failed. Nothing runs it on a schedule: removing worktrees stays
a command you choose to run, and `sr task list` tells you when (below).

`sr task list` marks closed tasks that still hold a worktree or branch and that cleanup would
now remove with `CLEAN`, and ends with `3 kept worktrees can now be cleaned up: run `sr task
cleanup --all``. The check uses no network, Orca call or worktree write: it reads refs as last
fetched, judges the `pr` rule only by a recorded PR, and runs the process probe with sr's own
runtime id. Results are cached for 300 s; a listing re-checks the oldest within 1 s
(`SR_HINT_BUDGET_MS`), and the rest show their cached result with its age, or `not checked
yet`. `--json` adds `cleanup_eligible` and `cleanup_hint`. `sr ui` shows the cache only, as a
chip on a card and a line above the done lane. The hint is advisory: cleanup asks Orca again.

A worktree you removed yourself is not a dead end: with it gone, cleanup finishes the branch
and trust steps, and drops git's stale registration of that one worktree
(`git worktree remove`). Other stale registrations stay as they are; sr never runs a repo-wide
`git worktree prune`.

#### Extra worktrees a worker made

A worker that runs `git worktree add` for itself (a detached checkout of a base commit to
compare behaviour, say) leaves a worktree sr did not make. The worker hooks in each task
worktree's `.claude/settings.local.json` record such a worktree against the task when the Bash
call's own command text runs `git worktree add` and the new registration is dated inside that
call; `sr task show` lists them under "extra worktrees". When the task closes by any route, or
`sr task cleanup` is rerun, the `extra_worktree` step removes each recorded worktree that holds
no unsaved work and is not in use, with the same checks as the task's own worktree (no
uncommitted, untracked or non-build ignored files, no nested repo, no git operation in
progress, no process in it, not locked), never `--force`. A commit that exists on no other
local branch or remote-tracking ref keeps it; a detached checkout of a commit that is on
another ref does not. A branch made for the worktree goes once it holds nothing unique. A
worktree that cannot be removed safely stays, and `sr task show` and the cleanup output give
its path and why. `--keep-worktree` keeps the extras too. Worktrees made by you, a chat, another
task, a feature chat or Orca (anything under `.claude/worktrees/` or `~/orca/workspaces/`, or
that `orca worktree list` returns) are never recorded or removed. sr does not record a
worktree made by a script, `bash -c`, `eval` or a background command, by a task whose hooks
are off (`hooks.enabled`), or by a worker that does not read `.claude/settings.local.json`
(Codex); workers are told to remove any worktree they make. Subagent worktree isolation is
denied. Tasks closed before this need no backfill (D-61).

#### Mark merged tasks done

```sh
sr task sweep                # list; changes nothing
sr task sweep --apply        # mark merged and landed tasks done, then clean them up
```

Director only. For each open task of the workspace with a branch it looks up the task's PRs
with `gh` (no budget): those from its remote branch, and for each commit with a `commit-id:`
trailer the `git spr` PR from `spr/<branch>/<commit-id>`. It prints one line per task:
`merged` (the branch's PR, or every spr PR, merged), `landed` (the work is on the trunk,
whatever gh says), `partly merged (n of m spr PRs)`, `closed (not merged)`, `open`, `no PR` or
`lookup failed: <why>`. `--apply` marks the merged and landed ones done (reason `sweep: ...`,
`pr_url` set) and runs their cleanup with the repo's done-when rule, so a task marked done may
still keep its worktree, and the summary says why. It skips a task that is in progress,
waiting or needs attention (run `sr task done` once settled) and a merged task whose branch has
commits after the PR's merged head. It never cancels: a closed PR may be superseded or
reopened, so the line names `sr task cancel T-n --reason "..."`. It also skips a task whose plan
is approved and whose branch has no commits of its own. Unlike automatic done
detection, it may mark a pipeline task done at any stage.

#### `git spr` and the `pr` rule

`git spr` pushes each commit as its own PR from `spr/<branch>/<commit-id>` (the branch is
`githubBranch` of the repo's `.spr.yml`, else the trunk) and deletes that branch when the PR
merges. The `pr` rule is also met when every commit of the task (at most 20) carries a
`commit-id:` trailer and has an open or merged same-repo PR from its head whose head commit is
exactly that commit. An amended commit, or one without a trailer, is not covered. An unmet
verdict names both the remote reason and the landed one.

Never run `git spr` on an sr stack, or in its tasks' worktrees: spr finds a PR only by a branch
named `spr/<trunk>/<commit-id>`, so with sr's branch names it would open a second set of PRs,
and it rebases onto the trunk, force-pushes without a lease, rewrites PR text and skips the gate.
sr assembles, squashes fix-ups and pushes a stack itself. A one-off request's PR is the other
way round: it opens ready after your yes, and if its work changes after that, turn the PR back to
draft (`gh pr ready <n> --undo`) before pushing again, and mark it ready again only after the
task's check and your yes.

### Reclaim disk space

Build output of tasks that are never closed, or whose worktree cleanup keeps, adds up (tens of
GB in a busy week). sr reclaims it in three ways: automatically when a task is parked or
closed (D-23), on a schedule, and by hand with `sr gc` (D-21).

#### Automatic reclaim

Every `sr` command run as the Director, once it has read Orca's state, deletes the build
output of each task that is **parked or closed** and has no live worker:

| Derived status | Reclaimed? |
|---|---|
| `ready`, `needs_attention`, `failed`, `done`, `canceled` | yes |
| `review` (a reviewer or validator is running, or the next round waits), `todo`, `waiting`, `in_progress` | no |

Reviewers and validators therefore keep the builder's build, so a round does not start from
scratch. A worker that exits and leaves the task parked (the last builder attempt failed, a
stuck stage, a wrong validation step) is covered by the same rule, since status is derived.
Only build output goes: the worktree, the branch, the trust entries and any worker terminal
stay. A task is examined once per parked state (a mark in the database holds the status, the
last attempt and the close event), so a command that finds nothing changed costs a query, not
a walk. A task whose worker may still be running is skipped and retried by the next command.

A real deletion prints one stderr line, `sr: reclaimed 14.2 GiB of build output from T-49
(ready)`, and records an `auto_build` event; a failure is a warning and never fails the
command. A worker's `sr` command, `sr ui`, `sr gc` (so `--dry-run` deletes nothing) and a
command that could not read Orca never reclaim. `sr config set build.auto_reclaim false`
turns it off. The deletion is synchronous, so the first command after a large task parks can
take a few seconds. The next builder retry or validator rerun on a reclaimed task rebuilds
from scratch; sccache (below) shortens that.

#### Scheduled fallback

Automatic reclaim only runs when you run `sr`. For a task parked while you are away, run
`sr gc --all --parked` (exactly the parked statuses above, in every workspace) on a timer. A
plain shell has no `orca` on `PATH`; without a worker list gc refuses to delete anything, so
point sr at the binary once, from inside an Orca terminal:

```sh
sr config show                                   # prints the hint with Orca's path
sr config set orca.bin "$ORCA_CLI_COMMAND"       # absolute path; ~/ is expanded
```

sr looks for Orca in `$SR_ORCA`, then `orca.bin`, then `PATH`. It never records or guesses the
path itself: it carries Orca's install hash, and a path followed silently would be hidden
state. If Orca moves, `sr gc` fails naming `orca.bin` and `SR_ORCA` and deletes nothing.

A user systemd timer (`~/.config/systemd/user/sr-gc.service` and `sr-gc.timer`; use the
absolute path of `sr`):

```ini
# sr-gc.service
[Unit]
Description=Reclaim build output of parked sr tasks

[Service]
Type=oneshot
ExecStart=/home/you/.cargo/bin/sr gc --all --parked
```

```ini
# sr-gc.timer
[Unit]
Description=Hourly sr gc

[Timer]
OnCalendar=hourly
Persistent=true

[Install]
WantedBy=timers.target
```

```sh
systemctl --user daemon-reload && systemctl --user enable --now sr-gc.timer
```

Or the cron line:

```
17 * * * * /home/you/.cargo/bin/sr gc --all --parked >> $HOME/.local/state/sr-gc.log 2>&1
```

`SR_DB` and `SR_CONFIG` are only needed for a database or config at a non-default path. `git`
must be on the job's `PATH`.

#### Rust caches on the cache disk

Two more settings keep Rust build output off `/home` (D-23). Both live under `[build]`:

```toml
[build]
auto_reclaim = true                 # automatic reclaim, above
target_root = ""                    # absolute path; one target dir per task under it
sccache = true                      # RUSTC_WRAPPER=sccache when it is found
sccache_bin = ""                    # absolute path; empty: look up `sccache` on PATH
sccache_dir = ""                    # SCCACHE_DIR; empty: sccache's own default
sccache_cache_size = "20G"          # SCCACHE_CACHE_SIZE: digits and an optional K, M, G or T
[orca]
bin = ""                            # absolute path of the orca binary for a plain shell
```

`sr config set` takes every key above; `sr config show` lists them with their source, then
`build target dir: on (<root>)` or `off (<why>)` and `build sccache: on (...)` or `off (<why>)`.

- **Target dirs.** With `target_root` set, the first worker start of a build or debug task
  creates `<root>/<repo>/t-<n>-<8 hex>` and records the path with its device and inode. Every
  later start, in any role, retry or reused terminal, uses that path, and re-creates exactly
  it when it was reclaimed. Workers get `CARGO_TARGET_DIR` through the `env` object of the
  worktree's `.claude/settings.local.json`, the file the lean launch already writes (an edited
  or tracked file is left alone, the build env is skipped and the start says so); the worker
  spec says to run binaries and VALIDATION steps from it. Each task has its own directory, so
  parallel workers never wait on cargo's build lock. sr never creates the root, and uses it
  only if it is a real directory you own that nobody else can write. The env reaches Claude
  Code workers only; another `--agent` keeps `./target`. Tasks started before this keep
  their in-worktree `target/`, which the rules above still reclaim.
- **Deleting one.** Cleanup's `build` step, `sr gc` and automatic reclaim delete a task's
  recorded directory under the same live-worker rules, and only after checking that the path
  is the one sr recorded: shaped `<root>/<repo>/t-<id>-<hex>`, no symlink on its path, a real
  directory of yours with the recorded device and inode, and clear of every repo, workspace
  and task worktree. Nothing else under the root, `/mnt/cache` or its other contents is
  touched. Closing a task removes its directory with its worktree; `sr gc` reports its size.
  The shared sccache cache is never cleared by sr; sccache's own cap evicts.
- **sccache.** When it is enabled and found, workers get `RUSTC_WRAPPER`, `SCCACHE_CACHE_SIZE`
  and, if set, `SCCACHE_DIR`, so a reclaimed `target/` rebuilds from the cache. sr never sets
  `CARGO_INCREMENTAL` or profile options. sccache does not cache incrementally compiled
  workspace crates (the dev profile), so the gain is in dependencies, and a server already
  running with another `SCCACHE_DIR` is used as it is. Missing or disabled, workers get no
  wrapper. Every start prints one line after `lean`: `build     sccache on (/path/sccache,
  20G); target dir /mnt/cache/sr-target/overseer/t-88-1a2b3c4d`, or the `off (<why>)` forms.

On the machine with the cache disk:

```sh
mkdir /mnt/cache/sr-target
sr config set build.target_root /mnt/cache/sr-target
sr config set build.sccache_dir /mnt/cache/sccache
# install sccache (for example `cargo install sccache --locked`), then check:
sr config show
```

#### `sr gc`

`sr gc` deletes build output without closing anything and is the manual and scheduled form:

```sh
sr gc --dry-run              # per-worktree sizes and the total; deletes nothing
sr gc                        # delete build output in this workspace's task worktrees
sr gc --all                  # every workspace, not only the current one
sr gc --all --parked         # only parked tasks, as automatic reclaim does
sr gc --status done --status canceled   # only closed tasks
```

- **What goes:** the same build output cleanup deletes: ignored, untracked entries under
  `target`, `node_modules`, `dist`, `build`, `.venv` and the other allowlisted directories,
  and `.DS_Store` files, plus a task's recorded target directory. Other ignored files
  (`.env`, notes, `*.local`), tracked files, nested git repos, symlinks and what they point
  at, and anything on another filesystem are never touched. A repo checked out under build
  output is kept, and the line says so.
- **Which tasks:** those with a worktree or a recorded target dir on disk in status `todo`,
  `review`, `ready`, `failed`, `done` or `canceled`. `in_progress`, `waiting` and
  `needs_attention` are left alone by default, since their output is likely to be used soon.
  `--status` (repeatable) replaces that set and refuses `in_progress`; `--parked` replaces it
  with the parked set (`ready`, `needs_attention`, `failed`, `done`, `canceled`) and conflicts
  with `--status`.
- **Live workers:** a task is skipped, and the line names the dispatch, when any of its
  workers may still be running, judged as cleanup judges it: a reported, settled worker is
  finished even if Orca retains its terminal. If Orca's worker list cannot be read (or `orca`
  cannot be found), gc stops before deleting anything.
- **Worktrees sr manages:** only a task's recorded worktree that its repo lists as a worktree.
  A different directory at that path, the repo checkout and a workspace path are skipped.
- **Scope:** the current workspace, resolved as `sr task list` does; `--all` or
  `--workspace` picks others. `--all` needs no confirmation: gc only deletes rebuildable
  output and never closes or starts a task.
- **Output:** one line per task, then a total; a target directory is named with its size.
  `--dry-run` says `would free`. A real run records a `gc_build` event on each task it deleted
  from, shown by `sr task show`. A worktree that failed makes gc exit 1 after the rest are done.
- **Cost:** the next worker, reviewer or validator on a reclaimed task rebuilds from scratch.
  That costs time, never correctness. Use `--dry-run` first, or `--status done --status
  canceled` to leave open tasks alone.

Not covered: a shared cargo target directory for all workers (they would block on cargo's
build lock), `CARGO_INCREMENTAL` or profile changes, and reclaiming at `review` or between
rounds; D-21 and D-23 say why.

### Automatic done

Every `sr` command run as the Director checks up to two of the workspace's open `review`
or `ready` tasks against the rule, once Orca's state has been read; `sr ui` never does. A
task whose branch meets it is marked done with an `auto:` reason and cleaned up as above; the
lines go to stderr. Each task is checked at most every 2 minutes (5 after a failed check),
and a check that fails is recorded as a `done_check` event and warned about, never failing
the command.

Only a branch with commits of its own is a candidate, under every rule: its tip differs
from the commit the task started at, or, for a task started before done-when existed (no
recorded start), its tip is on neither its base nor the trunk as last fetched. So an
untouched branch is never closed this way, and such an old task whose branch was merged
without a squash is left for `sr task done`.

One budget per command, 4 seconds by default (`SR_DETECT_BUDGET_MS`), covers every network
and Orca call that detection and its automatic cleanups make: fetches, `gh`, and Orca's
`worker-show`, `terminal show` and `worker-release`. Each call is killed when the budget
runs out (SIGTERM, then SIGKILL after half a second), and the cleanup reuses the probe's
fetches and PR lookup instead of repeating them. Local git work (the ancestry and landed
tests, removing the worktree) is not bounded, so a command can run past the budget by that
much. If the budget runs out mid-cleanup, the steps left are recorded as skipped and
`sr task cleanup T-n` finishes them. sr never removes a ref lock file: a fetch stopped at
the deadline gets SIGTERM first, and git removes its own locks. If it needed SIGKILL, sr
warns about each `<ref>.lock` that appeared during the fetch; remove one only once no git
process is using the repo.

"Run as the Director" means none of these hold: `SR_TASK` is set; the current directory
is inside a task worktree; Orca's terminal environment names a task, through
`ORCA_WORKTREE_ID` (a task worktree, compared after resolving symlinks) or
`ORCA_TERMINAL_HANDLE` (a worker's terminal, as Orca reported it). Orca exports both to
every terminal it opens, so a worker that `cd`s to the repo root is still recognized.
`SR_TASK` is only a line in the worker's spec; Orca's `worker-start` has no way to set a
worker's environment. A worker that clears its environment (`env -i`) and leaves its
worktree is not recognized.

The landed test trusts the repo's object store. Someone who can write the repo's `.git` (a
worker can) can forge "landed"; that is out of scope (D-12).

### Watches

A watch is an sr record that waits for a condition on a task and then runs one fixed action,
checked by a deterministic evaluator with no LLM (D-29). The Director creates it; a worker
cannot create, re-arm, cancel or run one (refused like `sr plan approve`).

| `--when` | Met when | Checked by | `--then` |
|---|---|---|---|
| `pr-ready T-n` | every PR of the task (the bottom K with `--count K`) is open, not a draft, approved, and every required check is `pass` or `skipping`; at least one required check must be reported | `sr watch --once` | `merge` (`git spr merge` in the task's worktree) or `notify` |
| `done T-n` | sr records T-n done; for a design's task, also when it joins its stack (it has a layer in a confirmed assembly) | the command that records it or assembles the stack; `--once` as a fallback | `start T-m` (`sr task start T-m`) or `notify` |
| `merged T-n` | every PR of the task is merged, or its work is on the trunk (what `sr task sweep` counts) | `sr watch --once` | `rebase T-m` or `notify` |

```sh
sr watch add --when pr-ready T-5 --then merge [--count K]            # preview, stores nothing
sr watch add --when pr-ready T-5 --then merge --confirm 3f2a9c0b71d4 # stores W-1
sr watch add --when done T-5 --then start T-7 [--agent A --model M --effort E] --confirm <digest>
sr watch add --when merged T-5 --then rebase T-6 --confirm <digest>
sr watch add --when merged T-5 --then notify                         # acts on nothing: no --confirm
sr watch list [--all] [--json]       # pending, firing and needs_attention; --all adds the rest
sr watch show W-1 [--json]           # the approved pin, state, reason and every event
sr watch cancel W-1 [--reason ...]
sr watch re-arm W-1 [--confirm <digest>]   # a needs_attention watch, after you re-approve it
sr watch --once [--workspace W]      # the evaluator, for a timer
```

**Creating an acting watch is your approval of exactly that action.** `add` without
`--confirm` prints the command, the directory, every PR with its number, URL and head sha, the
branch tips and the start options, then a 12-hex digest of that pin, and stores nothing.
`--confirm <digest>` re-resolves all of it and stores the watch only if the digest matches, so
anything that moved in between is refused with the new preview. Before acting, sr checks the pin
again: `merge` needs every PR head and the local tip to be the approved ones, `rebase` needs the
merged PRs at the approved parent tip and the child at the approved tip, `start` needs the task
still `todo` or `failed`. A mismatch puts the watch at `needs_attention` and nothing runs;
`sr watch re-arm` previews the new pin and its difference and needs `--confirm <digest>` again.
`start` is the one case where sr starts a worker on its own: you approved it on the watch.

`merge` needs a `.spr.yml`, commits with `commit-id` trailers and an open spr PR for each of
the first K; it refuses a task with no worktree (use `notify`). `rebase` runs
`git rebase --onto origin/<trunk> <approved parent tip>` in the child's worktree, so only the
child's own commits are replayed, then `git spr update --no-rebase`; a conflict is aborted and
checked, and the child's pipeline sees `head_moved` and goes back to review by the usual rule.
`merge` and `rebase` run only in a clean, idle worktree: sr's recorded one, on its branch, no
changes (untracked files count), no git operation in progress, no live worker (Orca's list read
in that run) and no process whose working directory is inside it. Anything else is
`needs_attention`.

Tasks in an sr stack are refused for `merge`, `rebase`, `pr-ready` and `merged`: sr pushes and
closes a stack itself (D-28). Use `--when done <task> --then notify` or `--then start T-m`; a
member is marked done when its stack's push closes it. A design stack's members close with the
stack (D-43), so a `done` watch on one fires earlier, at the join: when `sr task advance <stack
task>` assembles it (or the next `sr watch --once`), which is when a task that starts from the
assembly can start. It stays met if the task is later sent back for a fix.

Every evaluation outcome that changes, and every claim, action and transition, is a `watch_event`
(`sr watch show`); acting watches also add a `watch_fired` or `watch_needs_attention` task event.
A watch is claimed (`pending -> firing`) in one transaction before it acts, so a timer run and
`sr task done` never both start the same task, and it never goes back to `pending` by itself.
A failed action or evaluation (a conflict, a failed merge, an unreachable `gh`), a call or action
killed at its limit, a pin mismatch, a dirty or busy tree and an impossible condition (the
source was canceled) are all `needs_attention` with the reason; nothing is retried. A watch left
in `firing` for longer than the action limit plus a minute is `needs_attention` too.

On every transition to `fired` or `needs_attention`, and as the action of a `notify` watch, sr
sends an Orca `status` message (payload `{"sr_watch":"W-n"}`) to the run of the source task (its
`--local-bind` run, else the workspace's). A `done` watch fires in the command that records the
task done, as the Director only; a failed action there prints a warning and the command still
succeeds. `sr task list` marks tasks with `watch:W-1(merge,pending)`, prints a line per watch
needing you, and `--json` rows carry a `watches` array; `sr ui` has a Watches section and a chip
on each card.

#### The timer

`pr-ready` and `merged` watches, and base sync, are checked only by `sr watch --once`; ordinary
`sr` commands never evaluate them. It also closes a pushed design stack whose work has landed and
reports a PR of one that was marked ready by hand ([A design's stack](#a-designs-stack)). It
refuses a worker, ingests Orca first and changes nothing (exit 1) if Orca cannot be read,
evaluates every pending watch in every workspace (`--workspace` narrows), runs base sync, records
a heartbeat, and exits 1 if any watch or stack needs attention. `sr watch list` and `sr ui` show "watcher last ran 3m ago (ok)", and `sr task list`
warns when a watch, base sync or a pushed design stack needs the timer and it last ran over 10
minutes ago. sr never
installs it. A user systemd timer mirrors the `sr gc` one (see
[Scheduled fallback](#scheduled-fallback) for `orca.bin`):

```ini
# ~/.config/systemd/user/sr-watch.service
[Unit]
Description=Evaluate sr watches and sync repo bases

[Service]
Type=oneshot
ExecStart=/home/you/.cargo/bin/sr watch --once
```

```ini
# ~/.config/systemd/user/sr-watch.timer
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

Or the cron line:

```
*/2 * * * * /home/you/.cargo/bin/sr watch --once >> $HOME/.local/state/sr-watch.log 2>&1
```

Each network or Orca call is killed after `SR_WATCH_CALL_MS` (default 30000; SIGTERM, then
SIGKILL), each action after `SR_WATCH_ACTION_MS` (default 300000). `git spr` is `$SR_GIT_SPR`,
else `git spr`. An in-process `start` is not bounded by the action limit.

#### Base sync

```sh
sr repo set --sync-base on     # off by default; shown by `sr repo show`
```

With it on, each `sr watch --once` run fetches `origin <base>` and fast-forwards the local
`<base>` when it is strictly behind. It never rebases, resets or makes a merge commit: a local
base with commits of its own, a diverged one, one being rebased or bisected, or one checked
out in a worktree with changes is left alone and the reason is recorded (`sr repo show`). A base
no worktree has checked out moves with a compare-and-swap `git update-ref`; a clean checked-out
one with `git merge --ff-only`. Useful for small repos; leave it off for large ones.

## Projects, roles and handoffs

### Projects and roles

A project is a named group of repos with one Director: the chat that coordinates them all on one
Orca run (D-46). Create it from the Director's workspace and join the other repos from the
Director's chat:

```sh
sr init --new-project Mira --done-when pr          # in the Director's repo
sr init --project Mira --workspace path:/abs/other-repo --done-when pr
```

`--project` only joins: an unknown name is refused with the existing names, so a typo creates
nothing. The join must come from the project's Director chat (its run is the project's), makes
the repo's tasks run on the project's run, and is refused while sr shows a worker running on
the repo's old run or Orca's worker list cannot be read. Tasks bound to the project run fall back
to the repo's run (now the same); tasks bound to another chat's run keep their binding. Leaving
or renaming a project is not built. A repo in no project works as it always did.

Inside a project, the Director adds, starts, advances, answers and cleans up tasks of every repo
with no `--confirm-workspace`. `sr task list`, `sr questions`, `sr stack list`, `sr design list`,
`sr doc list` and `sr watch list` show every repo of the project (an explicit `--workspace`
shows exactly that one; `--all` shows everything); `sr task cleanup --all`, `sr task sweep` and
`sr gc` cover the project, and automatic done detection runs over it with one `SR_DETECT_MAX`
and one `SR_DETECT_BUDGET_MS` for the whole command.

```sh
sr role claim director            # this workspace's project, or its repo when it has none
sr role claim chief-of-staff
sr role claim director --take-over   # only when the user asked for it
```

`sr role claim` makes this chat the role: the chat holds the Orca run sr stores for it. The run is
the chat's own, else the stored run (`run-use`), else a new one. Run it when the chat starts and
after `/clear`. It prints the open tasks, questions and interrupts, the handoffs not yet taken and
the answers the user gave the Chief of Staff that are not acted on (the Chief of Staff's claim prints
its open items and returned handoffs), and renames the chat's
terminal (`<Project> Director`, `<repo> Director`, `Chief of Staff`, `<Project> Lead: <label>`; a failed rename only warns).

- A closed holder (no `coordinator_handle` on Orca's run, or its terminal disconnected or stale) needs no flag.
  A connected holder, or one Orca does not describe, refuses the claim unless `--take-over` is
  given. sr cannot check that the user asked: pass it only on their words.
- Refused from a worker, outside an Orca chat, from a chat that holds another role's run, and
  when the stored run still has running workers and the chat holds a different run.
- Orca is read first and written second: if it cannot be reached, nothing changes.
- A stored run Orca has forgotten is replaced, and the role's open tasks follow it (a
  `run_bound` event each). A worker sr still shows running on the forgotten run is settled only
  when its terminal is ended or stale and no process of it is found; the claim then prints
  `sr task start T-n` or `sr task advance T-n`. Otherwise it stays running: end the worker, then
  rerun the claim, which retries.

### Feature chats

A feature chat is a chat of its own that runs one approved design's tasks, so the Director stays
free for the rest of the project (D-48).

```sh
sr feature open T-1 --worktree --name "queue covers"   # the Director's chat, on the user's decision
sr role claim feature T-1                              # the new chat; run it in the feature worktree
sr feature take-back T-1                               # the Director, when no worker runs
```

- `sr feature open T-n [--worktree] [--name <label>]` is the Director's alone and needs an
  approved design with no open feature chat. `--worktree` makes a detached worktree at
  `<repo>/.claude/worktrees/lead-t<n>` from the fetched base, trusts it and names its sidebar entry
  `<Project> Lead: <label>`. Without it the feature chat works beside the Director in the repo.
- `sr role claim feature [T-n] [--take-over]` stores the chat's Orca run on the feature chat.
  The design's open tasks, and every task of the design added later (builds, debug, a revision
  doc, the design stack's task, the whole-design check), are bound to that run, so workers,
  questions and wakes reach the feature chat. A first claim is refused while a worker of an open
  task of the design runs on another run.
- From then on the Director is refused every command that changes those tasks, their stack,
  plan, validation, decisions, needs items or watches, and the message names the chat and
  `sr feature take-back T-n`. The feature chat is refused tasks outside its design. Reading,
  and a watch that fires, are not refused: a Director's start watch fires from the feature chat's
  sync and starts the task.
- `sr feature take-back T-n` is refused while a worker runs on any task of the design. It
  returns the tasks to the Director and hands kept answers back.
- The feature ends by itself when no task of the design is open and the whole-design check is
  met. `sr init` is refused in a feature worktree. Task worktrees are grouped under the feature
  worktree, or under the workspace when Orca refuses the parent. `sr task cleanup --all` removes
  an ended feature's worktree only when its chat is closed, the tree is clean and its HEAD is
  reachable from the base or a local branch.

### Handoffs, needs-you items and the overview

The Chief of Staff chat hands an idea to a Director once, in the user's words, and asks the user
what needs them once (D-47). Mail only wakes a chat and points at a record in `sr`:

```sh
sr handoff add --project Mira --words-file words.txt [--notes-file notes.txt]   # Chief of Staff
sr handoff add --workspace /abs/lone-repo --words-file words.txt                # a repo in no project
sr handoff show H-1                       # the words (escaped), the notes, the state, the tasks
sr handoff list [--all]
sr task add "Cover retries" --kind doc --design-doc --handoff H-1      # words go first in the brief
sr task add "Fix it" --kind build --handoff H-1 --goal "..." --done "..."   # the words are the request
sr handoff return H-1 --reason-file why.txt                            # Director, before any task
```

A handoff's state is derived (`open`, `returned`, `in_progress`, `finished`); nothing is mailed
when it changes. A closed Director (or one Orca forgot) is not mailed: the sender is told at once,
and the next `sr role claim director` prints the handoff.

```sh
sr needs file T-12 --kind plan --user-here no       # the owning chat; kinds: plan, doc, gate,
sr needs file T-12 --kind interrupt --interrupt I-3 --user-here no   # interrupt, question,
sr needs file T-12 --kind other --about-file q.txt --user-here no     # stack-ready, other
sr needs show N-4        # the question and choices; in the owning chat, what to run
sr needs answer N-4      # Chief of Staff: reads the user's dialog answer from its transcript
sr needs close N-4       # owner: an `other` item, once acted on
sr overview [--json]     # every project and ungrouped repo (with its path): what needs the user, then the work
```

Each stop that waits for the user is one item with one asker: the owning chat when `--user-here
yes` (the user's message started its turn), else the Chief of Staff when its chat is connected,
else the owning chat. The question starts with `N-n T-m <kind> <pin>:` and an answer counts only
when it is a dialog answer in the Chief of Staff's transcript to that question, given after the
chat showed the item. Approvals take the printed choices only (`Approve r3 <sha>`, `Request
changes`; `Mark ready <stack> <sha>`, `Not yet`, which holds the item). Then the owning chat is
woken and runs the usual command (`plan approve`, `doc approve`, `stack ready`, `interrupt
answer I-n --needs N-n`, `answer Q-n --needs N-n`) without asking again. A changed revision or sha
voids the item. The first answer, wherever given, closes it.

`sr overview` lists every project and every repo in no project: what needs you first, with the chat
that asks it and whether that chat is closed, then work in progress, then the closed chats. It also
lists stops that no chat has filed, so a missed filing still shows. A repo in no project is printed
as `repo <name> (<path>)`, and its JSON has a `path` field: that path is what `sr handoff add
--workspace` takes.

### Closed chats and forgotten runs

A chat is closed when Orca shows no terminal for its run. Nothing polls for it: it shows in
`sr overview`, or when something is sent to it.

| Closed chat | What happens |
|---|---|
| A Director or feature chat, with a handoff or answer for it | `sr` keeps it and says at once that the chat is closed; the Chief of Staff tells you which chat to reopen. The next `sr role claim` prints it. |
| Any chat that had asked you a question | the overview shows the question as waiting, names the chat and says it is closed; reopening the chat asks it again, or you answer in the owning chat |
| The Chief of Staff, when something new needs you | the owning chat asks, as before |

Orca also forgets runs: `orca orchestration run-show` answers `run_not_found` for a run `sr`
still stores. A claim then replaces the run, as [Projects and roles](#projects-and-roles)
describes. Moving an unanswered question to another chat, and starting a replacement chat, are not
built: the question stays with the chat that asked it.

### Tasks in other workspaces

Task and question ids are global: every workspace shares one `T-n` and `Q-n` sequence. So a
mistyped id cannot reach into another repo, `sr task start|done|cancel|cleanup`, `sr answer`
and `sr note` refuse a task (or a question's task) whose workspace is not the current one or
in its [project](#projects-and-roles) (D-11, D-46). The current workspace is `SR_WORKSPACE` if
set, else the workspace or task worktree enclosing the current directory.

- If the id was a typo, fix it.
- If you mean that task, rerun with `--confirm-workspace <path|orca-id>` naming the task's
  own workspace; a value naming any other workspace is refused. The action is recorded on the
  task as a `cross_workspace` event naming the workspace you acted from.
- Outside every registered workspace, a typed id always needs the flag. A worker's own task,
  from `SR_TASK` or its worktree, needs nothing.
- `sr questions` lists only the current workspace's (or project's) questions;
  `--all-workspaces` shows the rest, each labelled with its workspace.
- `sr task show` works for any task. For a task elsewhere it starts with `!!` lines naming its
  workspace and the flag to use; `--json` carries `workspace`, `current_workspace` and
  `other_workspace`.

## Status page

```sh
sr ui                        # --port <n>; default 7575, --port 0 picks a random one
```

It serves a read-only page on `127.0.0.1` and prints a URL with a one-time token. Ctrl-C
stops it.

A done or canceled task shows once, then hides after the page has displayed it in a
visible tab. **Show closed (N)** brings the hidden ones back. A task that closes again
counts as newly closed. The browser keeps this state in `localStorage`, which is per
origin, so it lasts across reloads and restarts as long as `sr ui` keeps the same port.
`sr ui` listens on 7575 by default. If 7575 is in use it falls back to a random port and
warns that this state will not carry over; pass `--port <n>` to pick another fixed port. An
explicit `--port` fails if that port is taken.

A Watches section lists pending, firing and needs_attention watches, and those fired in the last
24 hours, with the reason and when the watcher last ran; each task's card carries a chip per
watch (D-29). All watch text is escaped.

## Environment

| Variable | Effect |
|---|---|
| `SR_DB` | database path; `--db` overrides it. Default `~/.local/share/overseer/sr.db` |
| `SR_WORKSPACE` | workspace path or Orca id for `sr task add`, `sr task list` and `sr questions`; also the current workspace for the cross-workspace check (an unknown value is an error) |
| `SR_ORCA` | the `orca` binary to run; else `orca.bin` from the config, else `orca` on `PATH` |
| `SR_ORCA_WAIT_MS` | how long `sr init` and `sr task start` wait for Orca to see a worktree, in ms (default 15000) |
| `SR_GH` | the `gh` binary to run |
| `SR_CLAUDE` | the `claude` binary that mines the user's decisions (default `claude` on `PATH`) |
| `CLAUDE_CODE_SESSION_ID` | set by Claude Code in a chat; Director commands record it on the task so reviews can read that chat's decisions |
| `SR_CONFIG` | the config file with the model per role and the lean launch (default `$XDG_CONFIG_HOME/sr/config.toml`, else `~/.config/sr/config.toml`) |
| `SR_USAGE_GRACE_MS` | how long after an attempt settles sr waits before reading its transcripts, in ms (default 60000) |
| `SR_DETECT_MAX` | tasks automatic done detection checks per command (default 2; 0 turns it off) |
| `SR_DETECT_BUDGET_MS` | network and Orca time for those checks and their automatic cleanups, per command, in ms (default 4000) |
| `SR_DETECT_TTL_SECS` | how long a check result is reused, in seconds (default 120, 300 after a failure) |
| `SR_HINT_BUDGET_MS` | time `sr task list` spends re-checking which closed tasks cleanup would now remove, in ms (default 1000) |
| `SR_WATCH_CALL_MS` | how long each network or Orca call of `sr watch` may take, in ms (default 30000) |
| `SR_WATCH_ACTION_MS` | how long a watch's action (`git spr merge`, a rebase) may take, in ms (default 300000) |
| `SR_GIT_SPR` | the `git-spr` binary a watch runs; else `git spr` |
| `SR_PANIC_LOG` | debugging: file each panic message is appended to (never truncated) as well as stderr, for when stderr is closed; the tests use it |
