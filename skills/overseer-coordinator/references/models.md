# Models and usage

`sr config show` prints the model and effort each worker role runs on and whether each came
from the defaults or `~/.config/sr/config.toml` (`$SR_CONFIG`). Roles: `planner`
(`claude-opus-5-5`, medium), `builder` (`claude-sonnet-5-5`, high), `reviewer`
(`claude-opus-5-5`, high), `re-review` for any review after the first on the same approved
plan (`claude-sonnet-5-5`, high; it judges only the fix), `validator`
(`claude-haiku-5-5`, high) and `plan-reviewer` (the reviewer's setting unless set); it lists the
adjudicator, round decider and design checker too. `sr` passes them to
Orca itself. Change one only when the user asks, with `sr config set <role>.<model|effort>
<value>`; for a single start, `sr task start` and `sr task advance` take `--model` and
`--effort`.

**Stop gate.** The same file registers a Stop hook (`sr worker-hook stop`) that blocks a worker
from ending its turn until it has sent `worker_done`, asked through Orca, or submitted its plan,
doc, review or validation. The start prints `hooks     on|off|skipped: <why>` under the `lean`
line; `sr config set hooks.enabled false` turns it off. A worker in a reused terminal is gated
only if that session started with the file.

**Compaction context.** The same file registers a `SessionStart` hook with matcher `compact`
(`sr worker-hook session-start`) that re-injects the task, role, approved plan revision, pinned
base, open findings and fixed constraints into a worker whose context was compacted; the
`hooks.enabled` switch covers it. `sr worker-hook context --dispatch <id>` prints the same
state in full when the injected one was cut at 8,000 characters.

`sr task show T-3` lists each attempt with its role, model, effort and token usage, and a task
total. `sr stats` totals usage for this workspace by task, role, model and lean launch (`--all`,
`--since YYYY-MM-DD`, `--json`); its weighted column is relative to the input price, not
dollars. `sr stats --backfill` reads usage for attempts from before sr tracked it.
