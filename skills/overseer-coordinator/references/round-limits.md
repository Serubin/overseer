# Round limits

At the configured failed-round limit, look for a [contradicted decision](decisions.md#contradicted-decisions)
first. With none, `sr task advance` starts a fresh decider that picks retry, replan or ask the
user (D-36); run it and say nothing. `stuck_round_limit` and
`stuck_plan_review_limit` mean the decider asks the user or the task failed 4 rounds (a new
build or debug task's plan reviews continue on their own from the 4th to the 7th while the
failing count falls, so `stuck_plan_review_limit` there means the count stopped falling or 8 failed;
the `advance` error says which);
`stuck_no_verdict` means three workers in a row ended without a verdict. Show the findings
history from `sr task show` and ask: one more round
(`sr task advance T-3 --allow-another-round`), a new plan (`--replan`, build and debug only, not
at `stuck_no_verdict`), cancel, or change the brief. At the plan review limit the user may also
approve as it is (`sr plan approve T-3 --rev <n> --sha <sha> --skip-review`) or request changes.
Use `--skip-review` only when the user says so; it is recorded.
