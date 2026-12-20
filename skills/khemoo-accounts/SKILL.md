---
name: khemoo-accounts
description: Hand a task to another coding agent (Codex, agy) or another Claude account through khemoo, and bring its answer back, or tell the owner how to open an interactive session on one. Use only when the owner asks to delegate, or names an agent or an account (claude@work, codex@home, agy@default).
---

# khemoo accounts

`khemoo` is the owner's command line for the coding-agent accounts enrolled on this machine. An
account is written `agent@name`: `claude@work`, `codex@home`, or `agy@default` (agy has one).

## When

Only when the owner asks you to delegate, or names an agent or an account. Never on your own
initiative, and never to get around a usage limit of your own.

## Pick an account

```bash
khemoo status --json
```

It is read-only. Each entry of its `accounts` has `account` (`agent@name`) and `state`. (An older
khemoo without `status` lists them with `khemoo accounts --json`, as `agent`, `account` and `state`
apart.) Pick one whose `state` is `ready`; `busy` works too but is already in use. Never pick
`signed-out`, `ended` or `limited`. If the owner named an account, use that one.

## Delegate a task

```bash
khemoo accounts run <agent>@<name> -- "<task>"
```

- Options go before `--`: `--cwd <dir>` (default: the current folder), `--timeout <90s|30m|2h>`
  (default 30m), `--model <id>`. There is no other option: no flag reaches the agent.
- A long or multi-line task: write it to a file and pass `-` with the file on stdin
  (`khemoo accounts run codex@work -- - < task.md`).
- stdout is the agent's answer alone. stderr ends with one trailer line:
  `khemoo run: <agent>@<name> exit=<n> duration=<s>s`.
- A task may run for minutes, and your Bash command stops at 10 minutes at most: pass
  `--timeout 9m` to a run in the foreground, or run a longer one in the background with its own
  `--timeout`, so the agent never outlives your wait for it.
- Nothing is bypassed: a tool the agent's permissions do not allow is refused, not asked for.
  Tell it so in the task when the task needs edits it may not make. claude runs on the account's
  own settings only, never the project folder's.
- A refusal (no trailer line) says why on stderr: limited, no fresh usage reading, cooling,
  signed out, or inside a tick. Report it; do not retry on another account unless the owner says
  so.

Report the answer and the trailer line to the owner, as they came.

## Open an interactive session

```bash
khemoo accounts open <agent>@<name>
```

You cannot attach to an interactive session. Give the owner this command to run in their own
terminal; do not run it yourself.

## Never

- Never run `khemoo accounts add`, `login`, `remove` or `use`. They are the owner's, in a
  terminal: tell the owner the command instead.
- Never read, copy or print anything from an account's folder.
