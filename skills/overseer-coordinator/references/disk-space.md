# Reclaiming disk space

**Automatic.** Every `sr` command you run here, after it reads Orca's state, deletes the build
output of each task that is parked or closed with no live worker: derived status `ready`,
`needs_attention`, `failed`, `done` or `canceled` (D-23). It prints `sr: reclaimed 14.2 GiB of
build output from T-49 (ready)` to stderr and records an `auto_build` event. It never runs at
`review` or between pipeline rounds, so reviewers and validators keep the builder's build, nor
at `todo`, `waiting` or `in_progress`, nor from a worker's own `sr` command, `sr ui`, `sr gc`
or a command that could not read Orca. Only build output goes; the worktree, branch, trust and
terminals stay. A builder retry after `failed`, or a validator rerun after `needs_attention`,
rebuilds from scratch. `sr config set build.auto_reclaim false` turns it off.

**By hand.** `sr gc --dry-run` lists the build output in task worktrees with no live worker
and the space it would free; `sr gc` deletes it without closing any task. Run the dry run
first and report its total to the user before the real run. It covers this workspace's `todo`,
`review`, `ready`, `failed`, `done` and `canceled` tasks; the next worker on a reclaimed task
rebuilds from scratch. `sr gc --status done --status canceled` limits it to closed tasks, and
`sr gc --parked` to the automatic set. Use `--all` (every workspace) only when the user asks. A
task whose worker may still be running is skipped, and a non-zero exit means a worktree
failed: read its line.

**On a schedule.** Tasks that park while nobody runs `sr` are caught by `sr gc --all --parked`
on a user systemd timer (hourly, `Persistent=true`) or a cron line; docs/operations.md has both. A
plain shell has no `orca` on `PATH`, and gc refuses to delete without a worker list, so run
`sr config set orca.bin "$ORCA_CLI_COMMAND"` once from an Orca terminal (`sr config show`
prints the hint). sr finds Orca through `SR_ORCA`, then `orca.bin`, then `PATH`. Tell the user
to install the timer; do not install it yourself.

**Cache disk.** With `build.target_root` set, a build or debug task's first worker start
creates its own `<root>/<repo>/t-<n>-<hex>` and workers get `CARGO_TARGET_DIR` for it through
the worktree's `.claude/settings.local.json`; reclaim, gc and cleanup delete only that recorded
directory, and closing the task removes it. With sccache enabled and found, workers also get
`RUSTC_WRAPPER`, `SCCACHE_CACHE_SIZE` and `SCCACHE_DIR`. `sr config show` says whether each is
on, and every `sr task start` prints a `build` line. Tell reviewers' and validators' tasks
nothing special: their specs already name the target directory.
