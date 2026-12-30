# Prompt tests

`sr test` tries one planner change on half of new tasks, at random. It changes how real tasks
run, so it starts only on the user's yes. Run `sr test propose` (change, measure, size and what
each result leads to), show the user its summary and digest, and ask. Only on their yes run
`sr test approve PT-n --digest <digest>`, then `sr test start PT-n`. `sr test stop PT-n --reason
...` ends it. Never tell a worker about a test or a group, and never pass `--model` or
`--effort` for the planner of a task in one: `sr` refuses it. A start watch for such a task
keeps no `--model` or `--effort`; the preview of `sr watch add` says so, and the task starts on the
configured setting.

Check `sr test status` now and then. It shows progress and no results while the test runs. When
it prints a harm warning (or `sr overview` shows the line for it), tell the user what it says
and ask whether to stop: stop only on their yes. When both groups reach the size, `sr test
status` closes the test and prints the report. Show the user the report as it is, then do what
its "This leads to" line says only with their yes. A test you stop by hand gets no verdict.
