# Feature chats, closed chats and local binding

- Open it on the user's decision, either beside you or in its own worktree (for a big feature,
  with its own entry in Orca's sidebar and its task worktrees grouped under it):

```sh
sr feature open T-1 --worktree --name "queue covers"    # titled "Mira Lead: queue covers"
sr role claim feature T-1                               # in the new chat
sr feature take-back T-1                                # you, when no worker runs on the design
```

- The feature chat has its own run and owns its design's tasks, stack, worker questions and
  items. You are refused every command that changes them; the message names the chat. New tasks
  of the design go to it. [Goals, names and links](goals.md) are the exception: you may change
  them on its tasks, since they only change what is shown.
- If you are the feature chat: you may add, list, start and close only your design's tasks, with
  no `--confirm-workspace`, and nothing outside it. The repo's base and done-when do not change.
  A turn that starts "You have N orchestration message(s)" is mail: `--user-here no`.
- A feature ends when its design closes. `sr feature take-back` is refused while a worker runs on
  the design.

## Closed chats

A chat is closed when Orca shows no terminal for its run. Nothing polls for it; it shows in
`sr overview` or when something is sent to it.

- A handoff or answer for a closed Director is kept, and the sender is told at once which chat is
  closed. The next `sr role claim director` prints both.
- A question asked in a closed chat stays there and shows as waiting in the overview. Reopening
  the chat and running `sr role claim director` asks it again, or the user answers in the owning
  chat.
- When the Chief of Staff's chat is closed, a new item goes to its owning chat, which asks it.
- When you find a task bound to a closed chat, `sr task show T-n` says `chat closed`. See
  [Local binding](#local-binding).

## Local binding

Use `--local-bind` when you are a short-lived chat coordinating a few tasks and do not want
every other task's messages. It binds a task to your own Orca run, so its workers wake only
you.

```sh
sr task start T-3 --local-bind   # or: sr task add "Title" --local-bind; sr task bind T-3
sr task list --mine              # tasks on your run
sr questions --mine              # questions you can answer
```

- `sr` prints the run and whether it was reused (you already coordinated other Orca work, so
  those messages mix with this task's) or created. Tell the user when it was reused.
- The binding is sticky, and the bound chat must run every later command for that task
  (`advance`, `plan approve`, `doc approve`, `answer`, restarts). From another chat or a plain
  shell `sr` refuses and names the run.
- Do not use it from a worker; `sr` refuses.
- When a chat closes, `sr task show T-n` reports `chat closed`. From a live chat run
  `sr task bind T-n --take` (or `sr task unbind T-n` for the workspace run). A worker already
  running keeps its old run and its questions are answered only from that run's chat. A task of a
  design with a claimed feature chat refuses both; the Director runs `sr feature take-back T-n`.
- Without the flag nothing changes: the task uses the workspace run.
