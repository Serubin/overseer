# Round limits

At the configured failed-round limit, look for a [contradicted decision](decisions.md#contradicted-decisions)
first. With none, `sr task advance` starts a fresh decider that picks retry, replan, approving the
plan with its open findings fixed in the build, or, only when an interrupt rule applies, asking the
user (D-36, D-74). Run it and say nothing.

| Stage | Meaning | What you do |
|---|---|---|
| `stuck_no_verdict`, or a decider that never decided | workers in a row ended without a verdict | decide it: `sr task advance T-3 --allow-another-round --director "$(cat why.txt)"` |
| `stuck_round_limit`, `stuck_plan_review_limit` with "the round decider asks the user" | an interrupt rule applies | ask |
| `stuck_round_limit` of a doc or stack task below its cap of 4 | it has no decider | decide it, as in the first row |
| the same stages at the cap | 8 failed rounds (4 for docs, stacks and older tasks) | ask |

The `advance` error says which it is. When you ask, show the findings history from `sr task show`
and offer: `Another round` (`sr task advance T-3 --allow-another-round`), `New plan` (`--replan`,
build and debug only, not at `stuck_no_verdict`), cancel, or change the brief. At the plan review
limit the user may also approve as it is (`sr plan approve T-3 --rev <n> --sha <sha>
--skip-review`) or request changes. Use `--skip-review` only when the user says so; it is recorded.
