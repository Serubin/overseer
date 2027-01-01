# Overseer

Overseer runs Claude workers on top of Orca. You give an idea to one chat. It turns into designs,
tasks, reviewed code and pull requests. You are asked only when a call is yours to make.

`sr` is the command line. It keeps the shared facts in SQLite. Orca owns the workers and the mail
that wakes a chat. `sr ui` shows a read-only status page on your machine.

The rules each chat follows live in two skills: the
[Director](skills/overseer-coordinator/SKILL.md) and the
[Chief of Staff](skills/overseer-chief-of-staff/SKILL.md). The reasons behind the design are in
[docs/decisions.md](docs/decisions.md). Each entry there has an id such as D-38.

## The chats

- **Chief of Staff.** One chat for everything. It sends your ideas to the right project and asks
  you what needs you. It creates no tasks and starts no workers.
- **Director.** One chat per project. A project is a named group of repos. The Director plans the
  work, adds tasks, starts workers and answers them.
- **Feature chat.** Optional. It does a Director's job for one large design.

Who decides:

- **The Chief of Staff alone:** which project an idea belongs to.
- **The Director alone:** everything it may do without you, such as opening draft PRs and
  choices that can be undone.
- **Always you:** approving designs, marking PRs ready and merging, and every interrupt.

```mermaid
flowchart LR
  you(["You"])
  cos["Chief of Staff"]
  dir["Director, one per project"]
  feat["Feature chat, one design"]
  sr[("sr records")]
  orca["Orca"]
  work["Workers"]
  you -->|"ideas, answers"| cos
  cos -->|"asks you"| you
  cos -->|"handoff, your answers"| sr
  dir -->|"tasks, items for you"| sr
  feat -->|"the same, for one design"| sr
  sr -->|"start workers, wakes"| orca
  orca -->|"wake"| cos
  orca -->|"wake"| dir
  orca -->|"wake"| feat
  orca --> work
  work -->|"questions, done"| orca
  work -->|"plans, verdicts"| sr
```

Orca mail only wakes a chat. The facts stay in `sr`. A Director or feature chat asks you itself
only when you are talking to it. Otherwise the Chief of Staff asks.

## From an idea to a merge

1. **Idea.** You tell the Chief of Staff. It makes a handoff with your exact words and wakes the
   project's Director.
2. **Design.** A writer worker drafts the design doc. A design lists the results that must hold,
   called "done" items. **You approve the design.** A small request skips this. Your own words
   become the design, and the work starts at once.
3. **Tasks.** The Director adds build and debug tasks, each linked to the design. Each task runs
   the life below. Its workers plan, build, review and check. They never push.
   Reviewers also check the work against what you decided in chat. If a later decision replaces an
   earlier one, the task waits until the Director confirms it.
4. **Stack.** Finished tasks of one design join a stack. `sr` assembles them, runs the combined
   tests and opens draft PRs.
5. **Ready.** A whole-design check judges the result. **You say when the PRs are marked ready
   and merged**, and the Director does both. `sr` closes the tasks. Deleting the merged branches on origin asks you first.

The stage names are in the Director skill's
[Pipeline by stage](skills/overseer-coordinator/SKILL.md#pipeline-by-stage) table.

### One task's life

Rounded boxes are the places you are asked. A passing plan review approves the plan by itself
when the task has a design and the repo allows it. `sr repo set --plan-approval user` makes you
approve the plan of every task added after it is set. You can also ask for changes, which sends the
task back to Plan.

```mermaid
flowchart TD
  plan["Plan"] --> prev["Plan review"]
  prev -->|"findings"| plan
  prev --> pa(["Asks you: approve the plan, or automatic"])
  pa --> build["Build"]
  build --> rev["Code review"]
  rev -->|"fail"| build
  rev --> checks["Validation and design check, side by side"]
  checks -->|"fail"| build
  checks --> ready["Ready"]
  ready -->|"own task"| push(["Opens a draft PR, then asks you: ready and merge"])
  ready -->|"in a design"| join["Joins the design's stack"]
```

The design check runs only for a task that has one. An adjudicator reruns a failed validation
step first, so a step that fails for a reason outside the task does not cost a round. Only a
step ruled real sends the task back to Build.

You are also asked in these cases:

- The adjudicator is unsure, or a validator says a step is wrong. You may send the task back to
  Plan.
- Too many rounds fail. A decider retries or replans, or asks you.
- An interrupt stops any stage, because only you can decide or do it.

Every worker starts fresh. Reviewers and validators never edit code.

### A design's stack

The combined tests are the repo's gate commands. You approve them once per repo, and again only
if they change. sr reuses an approval only for a stack on the repo's saved gate whose commands match
the newest text you approved, and says which approval it rests on. A stack's own `--gate-file`
always asks, and approving one reaches no other stack.

```mermaid
flowchart TD
  design(["Asks you: approve the design"]) --> tasks["Member tasks, each runs its own life"]
  tasks -->|"ready tasks join"| asm["Assembly"]
  asm --> gplan(["Asks you: approve the combined tests, once per repo and again if they change"])
  gplan --> gate["Combined tests"]
  gate -->|"a step fails"| sadj["Adjudicator reruns it"]
  sadj -->|"real: send one task back"| tasks
  sadj -->|"not real"| drafts
  sadj -->|"unsure"| sask(["Asks you: is the step right?"])
  gate -->|"pass"| drafts["Draft PRs, opened by sr"]
  drafts -->|"new or changed work"| asm
  drafts --> whole["Whole-design check"]
  whole -->|"an item is unmet"| wask(["Asks you: send a task back, add one, or revise the design"])
  wask --> tasks
  whole -->|"pass"| mark(["Asks you: mark ready and merge"])
  mark --> merge["The Director merges the stack"]
  merge --> done["Done: tasks close"]
```

`sr` opens the draft PRs itself and asks nothing. Work added after the push goes back through
assembly, and the same PRs are updated. `sr` never merges: the Director does, on your yes. To
allow it in advance, tell it to open the PR and merge; it records your words with
`sr task auto-merge`.

## Install

With Homebrew, prebuilt for Apple silicon and Intel:

```sh
brew install serubin/tap/overseer
```

To build the current `main` instead:

```sh
brew install --HEAD serubin/tap/overseer
```

Or from a checkout, which needs Rust:

```sh
cargo install --path .
sr --version
```

Link both skills into Claude's skills directory, so the chats pick up edits:

```sh
ln -s "$PWD/skills/overseer-coordinator" ~/.claude/skills/overseer-coordinator
ln -s "$PWD/skills/overseer-chief-of-staff" ~/.claude/skills/overseer-chief-of-staff
```

You also need:

- `orca` on your `PATH`.
- `git` 2.40 or newer. Stack assembly needs it.
- `gh`, signed in, for the `pr` rule and for pushing a stack. Pushing a stack also needs the
  `gh-stack` extension: `gh extension install github/gh-stack`.

Releases are versioned `YYYY.M.RUN`. A local build reports `0.0.0-dev`. Release steps and
recovery are in [docs/operations.md](docs/operations.md#releases).

## Quickstart

Do these in order.

1. Install `sr` and link the skills, as above.
2. In the project's Orca workspace, run `sr init --done-when pr` once. The rule says when a task
   counts as done: `pushed`, `pr` or `merged`.
3. Open a chat in that workspace and say "coordinate". It becomes the project's Director.
4. Open another chat and say "chief of staff". Give it your idea in your own words.
5. Answer what it asks. Watch progress with `sr ui` or `sr overview`.

If a task start says no Claude config trusts the repo, rerun `sr init`.

### Projects and roles

A project groups repos under one Director. Make one from the Director's workspace, then join the
others from the Director's chat:

```sh
sr init --new-project Mira --done-when pr
sr init --project Mira --workspace path:/abs/other-repo --done-when pr
```

`sr role claim` makes a chat the Director or the Chief of Staff. The skills run it when a chat
starts and after `/clear`, so you rarely type it yourself.

### What the Director runs

You do not type these. They show what the Director does for you:

```sh
sr task add "Short title" --kind build --design T-5 --covers 1,3 --brief-file brief.md
sr task start T-1
sr task advance T-1
sr answer Q-4 "Use the existing parser."
sr task done T-1 --reason "merged"
```

Add a task, start its worker, move it one step, answer a worker's question, and close it.
`sr task list` and `sr task show T-1` show where each task stands.

## Watches

A watch waits for a condition on a task, then runs one fixed action. Some work runs only from
`sr watch --once`: `pr-ready` and `merged` watches, base sync, and closing a pushed design stack.
Run it from a timer. [docs/operations.md](docs/operations.md#timers) has the systemd and cron
setup, and the one for `sr gc --all --parked`, which frees build output. `sr task list` warns when
that work is waiting and the timer last ran over 10 minutes ago.

## Read more

- `sr --help` and `sr <command> --help` for every command and flag.
- The [Director skill](skills/overseer-coordinator/SKILL.md) for how a project is run. Its
  [status table](skills/overseer-coordinator/SKILL.md#status) says what each task status means.
- The [Chief of Staff skill](skills/overseer-chief-of-staff/SKILL.md) for routing and asking you.
- [docs/decisions.md](docs/decisions.md) for why things work as they do.
- [docs/operations.md](docs/operations.md) for releases, timers, build caches, repos you drive
  with jj (`sr repo set --jj checkout|workers`, experimental), [prompt tests](docs/operations.md#prompt-tests)
  and environment variables.
- `sr config show` for the model each worker role runs on.
