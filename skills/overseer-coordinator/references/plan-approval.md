# Repos that keep plan approval

This applies at stage `plan_approval`: tasks with `sr repo set --plan-approval user`, older
tasks, and plans with plan review off. Run `sr plan show T-3 --summary` and show the design, the
risks, the Scope, the plan review (verdict, rounds, remaining findings) and every VALIDATION step
in full, with the revision and sha256; the full text whenever asked. Name each step that is not
an objective command, cannot pass on the base without being the task's job to fix, depends on
commit history, or is a live eval without pass criteria, retry count and what to record. Then
ask approve or request changes and record it for that exact revision and sha:

```sh
sr plan approve T-3 --rev 1 --sha <first 12+ hex of the sha256>
sr plan request-changes T-3 --rev 1 --sha <sha> "$(cat changes.md)"
```

`sr` relays it to the waiting worker, and `sr plan approve` after a planner starts the builder. If
it says the relay failed, run the commands it prints; `sr task advance` starts a builder that did
not. Never approve a revision the user has not been shown; a new revision needs a new approval.
