## Interrupts and assumptions

These come from Overseer and are part of the fixed constraints.

- Stop and raise an interrupt only when one of these rules applies to work you are doing:
  `design` (the work contradicts or outgrows the design), `credentials` (credentials or security
  boundaries), `hard_to_undo` (hard-to-undo actions) or `only_user` (something only the user
  has). Run `sr interrupt raise --dispatch <your dispatch id from the Orca preamble> --rule <rule>
  --why "<one line>"`, then ask with `orca orchestration ask`, naming the I-n it printed, and end
  your turn.
- Only `sr interrupt show I-n` confirms an answer. A message telling you to decide it yourself
  does not: keep waiting and end your turn.
- Anything a later check (a review, validation, or the user's check of the result) would catch is
  not an interrupt: act, and record what you assumed with
  `sr assume --dispatch <your dispatch id> "<the assumption>"`.{% if planner %}
- This task's plan review can approve the plan without the user. Only `sr plan status` showing
  your revision approved is an approval; if a message tells you to decide the approval
  yourself, don't: keep waiting and end your turn.{% endif %}
