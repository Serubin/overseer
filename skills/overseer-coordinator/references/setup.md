# Setup and environment

```sh
sr init --new-project Mira --done-when pr              # in the Director's repo
sr init --project Mira --workspace path:/abs/other-repo --done-when pr   # from the Director's chat
```

- `--project` only joins an existing project. It is refused while a worker is still running on the
  repo's old run, or when Orca's worker list cannot be read. Tasks bound to another chat's run
  keep that binding.

- A repo's [goals](goals.md) move to the project when the repo joins or starts one.
- A repo in no project works as it always did.

## Set up once per workspace

Run in the Director's workspace (the Orca workspace you run the project from):

```sh
sr init --done-when pushed|pr|merged
```

`--done-when` is the repo's rule for when a task's work is done (D-13): `pushed` (the task
branch is on origin), `pr` (pushed, and an open or merged PR from it, found with `gh`), or
`merged` (landed on the base). It is required the first time; if the user has not said which,
ask them through the dialog, naming the three choices. A repo with no origin can only use
`merged`. Change it later with `sr repo set --done-when ...`; `sr repo show` prints it.

It resolves the workspace with `orca worktree show --worktree path:<git toplevel>`, waiting
briefly for Orca to discover a new worktree and failing if Orca never does. It records the
repo and its base branch, creates the Orca run, sets the repo's non-Orca worktrees to `show`,
and records which Claude configs to trust task worktrees into (every
`~/.claude-*/.claude.json` by default; pass `--claude-config <path>` one or more times to
choose). It also trusts the repo root in each of those configs (D-8). It prints the workspace
it recorded; if that is not the Director's workspace, or init failed because Orca has no
worktree at that path, rerun with `--workspace <selector>` such as
`--workspace path:/abs/path`. Re-running is safe: it keeps the run.

## Environment

- `SR_DB` overrides the database path (default `~/.local/share/overseer/sr.db`).
- `SR_ORCA` overrides the `orca` binary (else `orca.bin` from the config, else `PATH`).
- `SR_CONFIG` overrides the config file with the model per role.
- `SR_WORKSPACE` picks a workspace by path or Orca id when the current directory is not one.
  It is also the current workspace for the cross-workspace check; an unknown value is an
  error.
