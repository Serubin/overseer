# `other` items

Use `--kind other` for a stop that has no kind of its own.

- Write the question on the first line of the `--about-file` file. Write the reason on the lines
  after it. `sr` stores the text whole, up to 4,000 characters, and refuses a longer one.
- Pass the choices you would offer the user, one `--choice` each. Give 2 to 4, each one line of at
  most 200 characters. Without them the user answers in their own words.
- A choice is only a suggestion. The user's answer is recorded as they give it, and a choice that
  says "Approve" approves nothing.

```sh
sr needs file T-12 --kind other --about-file q.txt --choice "Push" --choice "Wait" --user-here no
```

`--choice` also works for `question` and `interrupt` items.

Filing the same stop again returns the open item. `sr` replaces it with a new one when the text
or the choices you pass differ. Ask the new item: an answer to the old one counts for nothing.
A decided item is returned unchanged.
