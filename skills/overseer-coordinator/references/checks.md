# Task and whole-design checks

## The task check

At `ready` and at `awaiting_assembly`, read `sr check show T-3` and `sr task show T-3`, and show:

- each "done" item with its result and evidence;
- deviations and why, and the choices made without the user (automatic approvals, assumptions,
  round decisions): every standing entry of every check, then the resolved ones with why;
- every skipped, waived or overridden check, with the reason; say which steps the gate did not
  run (`not run by the gate`);
- every suspect flag with its evidence, and every step the adjudicator rewrote, with its diff
  and two assertions (say so if the new one looks weaker);
- changed files the plan does not name, the commit and branch.

A task from before design checks has none: show its verdicts and the same lists. At `ready`, push
the branch and open a draft PR with no question; waived steps go in its body. Then show the lists
above with the PR's link, title and body, and ask once: mark it ready and merge it, or not yet.
When `sr` says the user allowed merging (`sr task auto-merge`), do both once the PR's checks pass,
and report it. A stack member asks nothing: the question is asked once, for the stack, and members
never reach `ready`.

## The whole-design check

`sr` says when a design's check is due, and `sr design list` shows `check due`; look before a
by-hand stack's push question too. Run `sr design check T-5`. It runs as its own `check` task: advance it
like any other, and run `sr task cleanup` on it once its worker has ended. Then show every item
of `sr check show T-5` and every "must not change" rule with its evidence, and its standing
deviations and choices and its tasks'. An unmet item or a broken rule keeps the design open: ask
whether to send a member back, add a task or revise the design (`--revises`). Once it passes on
the assembly the PRs hold, the ready question follows ([Stacks](../SKILL.md#stacks)). Only with the user's
own words: `sr stack ready <name> --sha <sha> --despite-design-check "$(cat words.txt)"` marks
the PRs ready anyway (one assembly; the design stays open), and
`sr design show T-5 --confirm-landed T-7` records that a task's work is on the trunk when `sr`
cannot see it.
