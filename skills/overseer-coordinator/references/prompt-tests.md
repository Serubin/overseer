# Prompt tests

`sr test` tries one planner change on half of new tasks, at random. It changes how real tasks
run, so it starts only on the user's yes. Run `sr test propose` (change, measure, size and what
each result leads to), show the user its summary and digest, and ask. Only on their yes run
`sr test approve PT-n --digest <digest>`, then `sr test start PT-n`. `sr test stop PT-n --reason
...` ends it. Never tell a worker about a test or a group, and never pass `--model` or
`--effort` for the planner of a task in one: `sr` refuses it.
