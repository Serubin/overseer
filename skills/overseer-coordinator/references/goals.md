# Goals and short names

A goal (`G-n`) is what several tasks add up to, such as "Users sign in with Bitwarden". Goals,
short names and links are for display only. They never change a task's stage, approval, checks,
stack order or cleanup. Only you and a feature chat change them; a worker is refused.

## When you add a task

```sh
sr goal list                       # the goals that cover this workspace
sr task add "..." --in G-3 --short "Login form" --about "Adds the form users sign in with."
sr task add "..." --new-goal "Single sign-on" --summary "Users sign in once." --short "Login form"
```

- **Set a goal on every task.** Use `--in` when a listed goal fits. Use `--new-goal` with
  `--summary` when none does, and make it large enough to hold several tasks.
- **Most tasks need no flag.** A task added with `--design`, `--revises` or `--stack` takes that
  goal, as do the stack task and the whole-design check that `sr` makes. `--in` wins over the
  design, and the design over the stack. Give a new design doc its goal when you add it.
- With no goal the task is still added, and `sr` reminds you.

## How to write names

| Flag | What it is | Limit |
|---|---|---|
| `--new-goal` | the outcome, in plain words | 60 characters |
| `--short` | what the task is, as you would say it | 48 characters |
| `--summary`, `--about` | one sentence on what it gives the user | 160 characters |

`sr` refuses longer text and never cuts it. Write plain English: no task numbers, codes or
words only a worker would know. As with titles, the words are your own, never copied from a
worker.

## Corrections and links

When the user says a task belongs elsewhere or a name is wrong, fix it at once:

```sh
sr goal set G-3 T-9 T-12           # all or nothing; `none` takes tasks out of their goal
sr goal rename G-3 --name "..." --summary "..."
sr goal show G-3                   # summary, tasks and the log of every change
sr task name T-9 --short "..." --about "..."      # empty text clears one
sr task link T-9 --after T-8       # T-9 starts after T-8; --remove takes it away
sr task cancel T-7 --replaced-by T-9
```

- `--after` records an order no stack or base branch shows. It never starts a task; a
  [watch](watches.md) does that.
- Use `--replaced-by` when you cancel a task because another takes its place.
- Text from the user or a file goes in as `"$(cat <file>)"`, never typed into the command.
- A goal belongs to a project, or to a repo in no project, and moves with a repo that joins one.
  Run `sr goal set` and `sr goal rename` from a workspace the goal covers.
- You may set goals, names and links on any task, including a feature chat's.

## If you are a feature chat

You may change goals, names and links only for your design's tasks. For a link, the task before
`--after` must be yours. You may rename a goal only when all its tasks are your design's.
