## Writing VALIDATION steps

A fresh validator runs each step from the worktree and reports `pass`, `fail` or
`step_invalid`. Write every step so that it can:

- Each step is a command with an objective pass condition: an exit status, or output it must
  or must not contain. No step judges prose, such as commit messages or doc wording; that is
  review.
- A step must be able to pass on the base too, unless the task is to fix it. For a suite that
  is red or flaky on the base, compare base and HEAD: "no test fails on HEAD that never fails
  on base, over N runs each", naming the command, N, and how to run the base (the repo's own
  script if it has one).
- No steps about pipeline shape: commit counts, commit order or branch history. Fix rounds
  add commits.
- A step may not reach the network except to fetch dependencies: the validator refuses it.
  `sr plan submit` refuses a step that passes a non-loopback URL to `curl`, `wget` and the like.
- A step may not name history relative to HEAD (`HEAD~N`, `HEAD^`): fix rounds add commits, so
  it points at a different commit each round.
- A reproducer that is timing-dependent on HEAD runs N times. The step says N and how many runs
  must pass.
- A live or GUI eval needs explicit pass criteria, a retry count and what to record. If it
  can't be made objective, put it in the plan as evidence for review, not in VALIDATION.
