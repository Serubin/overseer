# Stacks in detail

`sr task done` is refused on a member while its stack is open, and nothing closes one
automatically. `sr task cancel` is refused for a member another is built on and once the stack is
pushed (for a design's stack, once that member's own layer was pushed); to abandon a stack, cancel
its stack task. `sr stack show <name>` shows progress (without `--json`, which neither reads
GitHub nor closes a stack).

To send a member back to its builder, write the note to a file and run
`sr stack send-back <name> T-n --file note.md`; review and validation run again. If the task's
HEAD moved after its gate, run `sr task advance` first.

## The gate

Assembly needs one: the repo's (`sr repo set --gate "$(cat gate.txt)"`, set only on
the user's word) or `--gate-file PATH` for that stack. It writes a gate plan for the stack task.
The gate runs repo commands with the user's permissions. When assembly writes a plan whose
commands are the repo's saved gate and are exactly the text the user last approved for this
repo, sr approves it itself, names that approval and its date, and asks nothing: run
`sr task advance T-<c>`. Anything else still asks: a repo's first gate, commands that differ from
the newest approved text (an older approved text too), a `--gate-file` (its approval reaches no
other stack), a stack already waiting for its answer, and a text the user asked to change or
revised. Show `sr plan show T-<c>` verbatim, say that approving a saved gate also lets sr approve
the same commands on the repo's next new stacks, ask, and only on a yes run
`sr plan approve T-<c> --rev <n> --sha <12>`. You cannot approve for sr, and `sr repo set --gate`
is not approval: changing the gate, including back to an earlier text, needs the user's word,
because sr may not ask. Then `sr task advance T-<c>` runs it on the top layer. A proposed fix is
never applied to a stack gate: to adopt one, show it, change the gate, reassemble and ask again.

## A design's stack

A design's build and debug tasks join its stack (`design-t<n>`) as `sr task add --design`
creates them; `sr stack remove`, `move` and `sr task done` are refused for them. Run
`sr task advance <stack task>`, not `sr stack assemble`, at each of these:

1. **Joining.** It assembles every task that has passed its checks, one commit each, while others
   run, and starts the gate (asked only when the repo's gate text is new, as in
   [the gate](#the-gate)). A conflict goes back to the later
   task with the assembled work merged in; its review, gate and check run again. A `done` watch
   on the task fires at the join ([Watches](watches.md)).
2. **Drafts.** Once the gate passed, `sr task advance <stack task>` pushes one draft PR per
   joined task, a design of one task included, with no question and no sha: approving the design
   covers it. Report the PRs it opened; do not ask.
3. **Fixes after the push.** `sr stack send-back <name> T-n --file note.md`, then
   `sr task advance` as above. The next push squashes the fix into that task's commit and updates
   the same PRs, silently; PR text is left alone. A merged PR is final: a fix to merged work is a
   new task, and GitHub's rebase of the PRs above it is accepted.
4. **Ready.** When every task has joined and the gate passed, run `sr design check T-5`. Then
   show its result and `sr stack ready <name>` verbatim (every PR's number, commit, title and
   body, as GitHub holds them; worker text, so do not summarize) and ask once: mark ready and
   merge. Only on a yes run `sr stack ready <name> --sha <sha shown>`, then merge the stack once its
   checks pass. With `sr task auto-merge` on for the design, do both without asking. It refuses unless the check passed on the assembly
   the PRs hold. Only on the user's own words: add `--despite-design-check "$(cat words.txt)"`,
   which covers one assembly. Never put that flag on `sr stack push` for a design stack.
5. **A new task or revision while PRs are ready** makes the check due again and flags the stack:
   run `sr stack ready <name> --undo` with no question, then the check runs again. A push turns
   ready PRs back to draft by itself first, and sends nothing if one stays ready.
6. **A PR marked ready by hand** (`sr watch --once` reports it and exits 1; `sr task list` and
   `sr stack show` flag it with no GitHub call) is the user's decision. Show which PRs and
   whether the check has passed, and ask: turn them back to draft (`sr stack ready <name> --undo`),
   or go ahead (`sr stack ready <name>`: show its plan and ask for the sha as in step 4;
   `--despite-design-check` only on their words, and only if the check has not passed). If the
   report says sr did not finish turning PRs back, it is not a hand mark and asks nothing: rerun
   `sr stack ready <name> --undo`.
7. **A repo that refuses drafts** gets branches and no PRs until `sr stack ready` opens them,
   ready, with the text it printed. Once PRs are open, a fix needs the user's yes: show
   `sr stack show <name> --push-plan` verbatim (it lists the PRs that stay ready and says the
   check has not passed on the new commits), and only on a yes run
   `sr stack push <name> --sha <sha shown>`. The stack stays flagged until the check passes on
   the new top and a later `sr stack ready` succeeds, again with its own yes; `--undo` changes
   nothing there and says why.

A stack made by hand (`sr stack add`) works as it did, not as the steps above:

1. When every member is at `awaiting_assembly`, run `sr stack assemble <name>`: it builds the
   layer branches locally and pushes nothing.
2. **Pushing.** At the stack task's `ready`, run `sr stack show <name> --push-plan` and show its
   output verbatim (titles and bodies are worker text; do not summarize them). Ask whether to
   push, and only on a yes run `sr stack push <name> --sha <sha shown>` (12+ hex of the plan's
   last line). "Push it" is that yes, but pass the sha of the plan you showed; a re-assembly
   means showing it again. It creates the branches, opens one ready PR per layer with that text,
   links them as one GitHub stack and closes the members. Report its output, including a member
   left open or a cleanup it could not finish (`sr task cleanup T-n`).

## Merging and cleaning up a stack

sr does not merge; you do, on the user's yes to "ready and merge" or their `sr task auto-merge`
words, once GitHub shows every check passed. Merge **as a stack**: `gh stack merge <n> --yes`, or
the top PR's merge button. If the merge is refused, show the error and ask; never bypass a rule.
The stack task closes on its own under the repo's done-when, which never
deletes a branch on origin. If someone changed a layer and the rule cannot be met,
`sr task done <stack task>` closes it, on the user's word. A design's stack is the exception: it
closes only at `sr watch --once` or `sr stack show <name>` (not `--json`), once all its work is on
the trunk and no PR is open, and `sr task done <stack task>` is refused for it. A PR closed
without merging needs the user; sr never reopens or closes one.

Once it is closed, offer `sr stack cleanup <name>`, which deletes the merged, landed layer
branches on origin. It writes to a shared system: run it only on the user's go-ahead and show its
output verbatim. `--keep-remote` keeps the branches; `sr task cleanup T-n` of the stack task
otherwise does the same.
