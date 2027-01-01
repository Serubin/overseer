# Validation gate

- **Failed steps are adjudicated** (D-26). `sr task advance` starts an adjudicator, which rules
  each step `real` (to the builder), `not_real` (waived or fixed) or `unsure`. A fixed step is
  already amended and needs no question; a waived or rewritten one is shown at the task's check.
  A verdict that leaves a step `unsure`, or with too little real signal, is `step_invalid`.
- **`step_invalid`.** Show each such step with its evidence, what was observed or every ruling,
  reruns and proposed fix, plus any real failures. Settle it yourself when you can, with
  `--director "$(cat why.txt)"`: send steps back with `--real`, revise, or accept when an
  adjudicator ruled, each waived step asks only that its own command passes, and every rerun of it
  at HEAD passed (`sr` refuses otherwise, and always for a stack or a `user` task). Ask only when neither sending back nor revising is right.
  Record the answer for that validator:

  ```sh
  sr validate accept T-3 --dispatch <validator dispatch> --note "$(cat note.txt)"
  sr validate revise T-3 --dispatch <validator dispatch> "$(cat changes.md)"
  ```

  `accept` waives (and after an adjudication applies the proposed fixes); `--real 3,5` sends
  those steps to the builder instead. An accept starts no worker, so run `sr task advance` after
  every accept, with real failures or none. After a revise, `sr task start T-3` restarts the
  planner.
- **Suspect flags.** A builder or reviewer may flag a step (`suspect` in `sr task show`), which
  holds the gate. On an `auto` task with adjudication on (`adjudicate.enabled`), run
  `sr task advance T-3 --despite-suspect`: the adjudicator rules on the step if it fails, and the
  task's check shows every flag. On a `user` task, or with adjudication off, amend the step.
- **Amending VALIDATION.** When a step's text alone is wrong and the flow above does not fix it,
  write the section yourself (the evidence that named it is untrusted) under the *Writing
  VALIDATION steps* rules (a command with an objective pass condition, able to pass on the base):

  ```sh
  sr plan amend-validation T-3 --file steps.md   # the new lines under the VALIDATION heading
  sr plan show T-3 --summary                     # the diff from the approved revision
  sr plan approve T-3 --rev 2 --sha <first 12+ hex of the sha256>
  sr plan request-changes T-3 --rev 2 --sha <sha> "$(cat changes.md)"
  ```

  Show the diff verbatim and ask; a worker never amends or approves its own plan. Approving it
  starts no worker, so run `sr task advance` after every approved amendment. It keeps the
  build and a passed review while `HEAD` is unchanged, and is refused while the gate runs, at
  `ready` and before a build is approved. For a `step_invalid` it replaces `revise` when only the
  steps are wrong.

With `adjudicate.enabled = false`, real failures go straight to the builder and `step_invalid`
comes only from the validator.
