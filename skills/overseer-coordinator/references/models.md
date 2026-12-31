# Models and usage

`sr config show` prints the model and effort each worker role runs on and whether each came
from the defaults or `~/.config/sr/config.toml` (`$SR_CONFIG`). The defaults:

- `planner` (`opus`, medium)
- `builder` (`sonnet`, high)
- `reviewer` (`opus`, high)
- `re-review` (`sonnet`, high): any review after the first on the same approved plan; it judges
  only the fix
- `validator` (`haiku`, high)
- `adjudicator` (`opus`, high)
- `plan-reviewer` (`opus`, high): the reviewer's setting unless set
- `round-decider` (`opus`, high)
- `design-checker` (`opus`, high)
- `coordinator.subagent_model` (`sonnet`)
- `coordinator.code_review_model` (`opus`)
- `decisions.model` (`haiku`)

`sr` passes the role settings to Orca itself. Change one only when the user asks, with
`sr config set <role>.<model|effort> <value>`; for a single start, `sr task start` and
`sr task advance` take `--model` and `--effort`.

**Model names.** `opus`, `sonnet` and `haiku` follow the installed Claude Code, so a new model
arrives when Claude Code updates; a running session keeps the model it started with. An exact ID
in the config file or in `--model` pins one. `ran` in `sr task show` and the MODEL table in
`sr stats` give the exact model that ran. One session plans and builds only when the planner and
builder settings are equal as text, so pin both the same way.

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
