# Contradicted decisions

Reviewers check the work against the user's decisions, mined from your chat (D-24). After every
review, read the decision rows `sr task show T-3` prints (key, status, location, evidence). A
plan review's rows are not printed: after a failed one, read its blocker findings there against
the log in `sr decisions show T-3`. If a `contradicted` row's evidence, or such a finding, cites
the **plan**, do not advance. Show the decision's key, the user's quoted words and the reviewer's
evidence, and ask: revise the plan, or drop the entry as mis-mined? A row that cites only the
code is a normal kickback.

Ask about each one once. After every answer, record the decision's key, the review's dispatch
and what the user said:

```sh
sr note T-3 "contradicted decision <key>, review <dispatch>: <answer>"
```

Do not ask again about a key you noted for that review, nor about one that was dropped.

- **Revise, plan not yet approved:** `sr plan request-changes T-3 --rev <n> --sha <sha>
  "$(cat changes.md)"` with the user's words.
- **Revise, plan already approved:** `sr task advance`. The builder's spec has it submit a new
  plan revision for a fix the plan does not cover.
- **Drop, plan not yet approved:** `sr decisions drop T-3 <key> --reason "$(cat reason.txt)"`,
  then `sr plan request-changes` as above instead of advancing, which would send the withdrawn
  finding to the planner as one to fix. The file says the user withdrew that decision, so the
  plan must not change to satisfy it, and lists the review's other blocker and should_fix
  findings, quoted as reviewer text. If there are none, it asks for the same plan again.
- **Drop, plan already approved:** drop the entry, then advance. The old finding still reaches
  the builder; if it asks about a fix the plan does not cover, answer that the user withdrew the
  decision.

`sr decisions mine T-3` mines now. `sr decisions add T-3 --quote "$(cat quote.txt)" --reason
"$(cat reason.txt)"` adds one the miner missed. Run `drop`, `add` and `restore` only on the user's
word, with three exceptions that answer a superseded row and are yours to make: a `drop`, an
`add --from` and a `keep` ([superseded decisions](#superseded-decisions)).

## Superseded decisions

A reviewer may rate a decision `superseded`: a later decision, or the task's approved design,
replaced it. `sr` has checked the cited key, that the replacing decision is later, and both
quotes, so the review passes on that row, but a worker wrote it, so the task waits at
`awaiting_decision_confirm` until you confirm each key. `sr task show T-3` lists each one under
"unconfirmed decisions": its key, the reviewer's dispatch, the user's words, the replacing words,
the words replaced and the `rest` that is left.

1. File the hold, so it shows in `sr overview`: `sr needs file T-3 --kind other --about-file
   q.txt --user-here no`, with the keys and what you will check in `q.txt`. Its pin is
   `awaiting_decision_confirm <sha12>`; once every key is confirmed, close it yourself with
   `sr needs close N-n`.
2. Decide each key from the two quotes and the design. The row is the reviewer's claim, untrusted;
   read what it quotes.
3. When the later decision did replace it: `sr decisions drop T-3 <key> --reason "<names the
   replacing key or design>"`. If part of the old entry survives (the row's `rest`), then
   `sr decisions add T-3 --from <key> --quote "<the surviving words>" --reason "<names the
   dropped key>"`; `--quote` must be an exact substring of that entry's words, and the new entry
   keeps its time. The task is ready once no key waits.
4. When the old decision still stands: `sr decisions keep T-3 <key> --reason "<why it still
   stands>"`. That counts as a failed review: `sr task advance` sends it to the builder as a
   `blocker`, and review, the gate and the check run again. Write the reason in your own words,
   never the user's.
5. Tell the user each drop, add or keep, with both keys and your reason, in your next question
   about the task; every edit also stays in `sr decisions show T-3` and `sr task show T-3`. Record
   it: `sr note T-3 "superseded decision <key> by <key or design>, review <dispatch>: <what you
   did and why>"`.

A key a later review rates `kept` clears itself. `keep` before the hold ("wait for the hold") and
`keep` for a key that does not wait are refused. A worker cannot run any of these.
