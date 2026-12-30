# Closing a question nobody can answer

A question whose worker has ended can never be answered; close it instead of leaving it in the
list: `sr question close Q-4 --reason "why nobody can answer it"`. A closed question is recorded
as closed, by you, with your reason, never as answered, and nothing goes to the worker. `sr`
refuses while the worker may still be waiting (it counts it as running, or the question has an
open wait): answer it with `sr answer`. It also refuses an answered or closed question, a question
on a closed task, a question with no attempt, and a worker. If `sr answer` fails with Orca's
`dispatch_inactive` or `dispatch_not_found`, `sr` names `sr question close` only when its own
records show the worker ended; otherwise the question closes with the task. If the user had
already answered through the Chief of Staff, the close prints that answer: tell the user it was
never relayed. `sr task done|cancel` closes a task's open questions the same way. `sr doc approve`
relays the approval first and then closes the rest; if the relay failed, it says the writer was
not told and prints the `orca orchestration reply` to run.
