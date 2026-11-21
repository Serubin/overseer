# Overseer

Overseer coordinates Claude workers on top of Orca. One
coordinator runs per Orca workspace and manages many tasks. The `sr` CLI owns task state in
SQLite; Orca owns the workers and their messages. A read-only local web page shows who is on
what and what needs you.

The design is in [docs/PLAN.md](docs/PLAN.md) and the reasoning behind it in
[docs/decisions.md](docs/decisions.md) (cited below as D-n). The coordinator's operating
rules are in [skills/overseer-coordinator/SKILL.md](skills/overseer-coordinator/SKILL.md).

## Install

Build and install the binary. `cargo install` puts it in `~/.cargo/bin`; link it into
`~/.local/bin` if that is the directory on your `PATH`:

```sh
cargo install --path .
ln -s ~/.cargo/bin/sr ~/.local/bin/sr
sr --version
```

Install the coordinator skill by symlinking it into the Claude skills directory, so the
coordinator session picks up edits to the repo copy:

```sh
ln -s "$PWD/skills/overseer-coordinator" ~/.claude/skills/overseer-coordinator
```

`sr` also needs `orca` and `git` on `PATH`.

## Orca setup

`sr init` does the Orca and Claude setup for a repo. It is safe to rerun.

### Worktree visibility

`sr` creates each task worktree itself with `git worktree add` at
`<repo>/.claude/worktrees/t-<n>`, rather than letting Orca create it. Orca hides worktrees it
did not create, so `sr init` runs

```sh
orca repo set --repo path:<repo root> --external-worktree-visibility show
```

which makes task worktrees appear in Orca, nested under the coordinator workspace. The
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

Run these in the coordinator workspace: the Orca workspace whose only chat is the
coordinator.

### Register the workspace

```sh
sr init
```

It prints the workspace, repo, base branch, Orca run and one `trust` line per Claude config.
The workspace comes from `orca worktree current`; if that is not the coordinator workspace,
rerun with `--workspace path:/abs/path`. Other options:

| Flag | Default |
|---|---|
| `--workspace <selector>` | the current Orca worktree |
| `--claude-config <path>` (repeatable) | every `~/.claude-*/.claude.json` |
| `--base <branch>` | origin's `HEAD`, else `main` or `master` |
| `--objective <text>` | `Overseer coordinator for <workspace path>` |

### Add a task

```sh
sr task add "Short imperative title" --kind build --brief-file brief.md
sr task add "Short imperative title" --brief "One-paragraph brief"
```

It prints the new task id, `T-n`. `--kind` is `build`, `debug` or `misc` (default `misc`).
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
coordinator workspace in Orca, and starts the worker. Options:

- `--agent <agent>`: the Orca agent to start (default `claude`).
- `--base <branch>`: base for a new worktree (default: the repo's base from `sr init`).
- `--fresh`: after a failed attempt, start a new Orca task instead of retrying the last one
  with `--retry-of`.

After starting workers, end the coordinator's turn. Orca wakes it when a worker asks or
finishes; do not poll.

### Answer questions

```sh
sr questions                 # open questions and escalations; --all includes answered, --json
sr answer Q-4 "Use the existing parser; do not add a dependency."
```

`sr answer` records the answer and replies to the worker through Orca. Answering an
escalation clears `needs_attention`.

### Check status

```sh
sr task list                 # this workspace; --all for every workspace, --json for parsing
sr task show T-1             # brief, worker state, questions, recent events; --json
```

Status is derived, never set by hand: `todo`, `in_progress`, `review`, `waiting`,
`needs_attention`, `failed`, `done`, `canceled`. The skill has the
[table of meanings](skills/overseer-coordinator/SKILL.md#status).

Notes: `sr note T-1 "text"` adds a coordinator note. Workers run `sr note "text"` inside their
worktree, where the task comes from `SR_TASK` or the path.

### Close a task

```sh
sr task done T-1 --reason "merged #42"
sr task cancel T-1 --reason "superseded by T-3"
```

### Status page

```sh
sr ui                        # --port <n>; default 0 picks a free port
```

It serves a read-only page on `127.0.0.1` and prints a URL with a one-time token. Ctrl-C
stops it.

## Environment

| Variable | Effect |
|---|---|
| `SR_DB` | database path; `--db` overrides it. Default `~/.local/share/overseer/sr.db` |
| `SR_WORKSPACE` | workspace path or Orca id for `sr task add` and `sr task list` |
| `SR_ORCA` | the `orca` binary to run |
| `SR_ORCA_WAIT_MS` | how long `sr task start` waits for Orca to see a new worktree, in ms (default 15000) |
