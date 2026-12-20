# Autonomous GitHub issue harness for coding-agent CLIs

The harness works a GitHub issue queue on its own, with Claude Code, Codex or agy (the Antigravity
CLI). A tick claims one labelled issue, fixes it in its own worktree, verifies the fix, and opens a
pull request that carries the evidence. It either lands the PR or leaves it for review. Cron fires a
bash launcher every couple of minutes. The launcher sizes the pool from each agent's usage windows
and the queue depth, and each tick is one non-interactive agent run, on the best model of one
priority list across agents. Nothing runs as a daemon and there is no database: all durable state
lives in the issues and PRs. The core knows nothing about your project. Your build, tests, rules and
infrastructure live in an instance directory that you own.

## How a tick works

- Cron runs `bin/tick.sh`. It exits at once when every slot is held or the instance holds it,
  so most firings cost nothing.
- The launcher spawns runners up to the width the agents' usage windows allow (for Claude, its
  5-hour and weekly windows), but never more than there are claimable issues. A runner takes a
  free slot (a locked file) or exits quietly.
- The runner composes the prompt (a lane line, `prompts/tick-core.md`, then the instance's
  `prompts/tick.md`) and pipes it to the agent CLI of the best `TICK_MODELS` entry
  (`agent:model`) that is not cooling down and whose agent has room under its windows. An entry
  may name one of several accounts of an agent, `agent@account:model`, each a folder signed in to by
  hand and counted on its own (`AGENT_ACCOUNTS_DIR`, docs/INSTANCE.md; check the providers' terms
  first).
- The tick claims an issue (`"$HARNESS_BIN" claim`, a `WIP_LABEL` label and a claim comment), works
  in a worktree under `WORKTREE_ROOT`, lints every body with `"$HARNESS_BIN" lint` before posting
  it, and ends with a summary. It stays inside its budget and the usage ceiling
  (`"$HARNESS_BIN" usage check`).
- A ready PR lands under `"$HARNESS_BIN" merge-lock`, one at a time.
- When a tick ends with work still queued, the runner starts the next tick at once on a fresh
  context. It stops after a short tick, after `MAX_CHAIN` ticks, or when the harness is paused,
  held or out of usage.
- With `SUPERVISOR=1`, a supervisor tick starts on events (a failed tick, a usage limit, a reset,
  a loop, an operator's comment) or every half hour. Run with no tools, it reads `harness health`
  and answers with a directive (`harness directive`) that pauses the harness, narrows its width,
  reorders its models, focuses ticks or stops a looping one, and a few comments and labels. The
  harness applies them itself, inside the configuration and the usage caps. With no
  directive, an expired or an invalid one, the harness runs on its own formulas.
- A claim is held only while its PID lives. A tick that dies leaves an issue that the next tick
  resumes.

## Quickstart

The launcher (`bin/tick.sh`) runs on Linux and on macOS, and on Windows through WSL, with bash 4
or later (on macOS, `brew install bash`). [`docs/INSTALL.md`](docs/INSTALL.md) is the full install,
step by step, with a checklist an agent can follow. In short:

```bash
git clone <this repo> ~/harness && cd ~/harness
cargo build --release      # target/release/harness, and fleet and fleetd
bin/install.sh             # settings in $HOME/.khemoo/harness, outside the checkout
export HARNESS_INSTANCE_DIR="$HOME/.khemoo/harness"   # in the shell profile and on every cron line
$EDITOR "$HARNESS_INSTANCE_DIR/harness.env"           # TARGET_REPO and WORKTREE_ROOT at least
$EDITOR "$HARNESS_INSTANCE_DIR/prompts/tick.md"       # the mission: what a tick does in your project
bin/tick.sh check          # prints what it resolved; exit 1 names what is missing
```

Then create the `ai` and `ai:wip` labels and add the cron line, as the guide's last steps say.
Label an issue `ai` and the next firing picks it up. An agent starts nothing until it has a fresh
usage reading: Claude's usage cache, Codex's session rollouts, or the source
`USAGE_SOURCE_<agent>` names (see `harness.env`).

## khemoo

`khemoo` is the owner's own command line, beside the `harness` the ticks run. `bin/install.sh`
links it into `~/.local/bin` once `cargo build --release` has built it. `khemoo accounts` enrolls
and manages the coding-agent accounts ticks can run on ([Accounts](docs/INSTANCE.md#accounts)):

```bash
khemoo accounts                      # each account, agent@name: signed in or out, how, until when, its usage
khemoo accounts add claude work      # make the folder, owner-only, and run claude auth login in it
khemoo accounts login codex@work     # sign an account in again; agy@default starts agy to sign in
khemoo accounts remove claude@work   # sign it out, then move its folder to the Trash; nothing is deleted
khemoo accounts use claude@work      # make it the sign-in your own claude uses, running sessions too
khemoo accounts open codex@work      # that account's interactive CLI, in this terminal
khemoo accounts run codex@work -- "review the diff"   # one task; its answer on stdout
khemoo install-skill claude          # teach Claude Code when and how to use run and open
```

An account is a folder the agent's CLI is pointed at, under `AGENT_ACCOUNTS_DIR`, else
`$HOME/.khemoo/agents`. agy keeps its sign-in in the OS keychain, `agy@default` until named. A
sign-in runs the agent's own CLI in the terminal with every credential variable unset, and no
credential is printed. Read the providers' terms first: several accounts for separate purposes,
not to get around one workload's rate limits. `khemoo accounts --help` gives the rest.

`use` moves a sign-in, never copies it: the account's goes into the default store your own
`claude`, `codex` or `agy` reads, and the one that was there goes back into its own account's
folder, so no refresh token is ever held twice. Claude Code's MCP and plugin sign-ins stay where
they are, and the account `~/.claude.json` names follows the sign-in. Run it yourself, at a
terminal: it asks for the account to be typed, and refuses under an agent. The first time,
`--adopt <name>` names the sign-in already there. Claude sessions already running take the new one
up when they next read the store (about 30 s on macOS, by claude-swap's account; not yet measured
here); `use` refuses while a tick runs on either account, while a `codex` runs on a sign-in it
moves, and while `agy` or Antigravity runs. An interrupted `use` is completed or undone by the next
([khemoo accounts use](docs/INSTANCE.md#khemoo-accounts-use)).

`khemoo status` shows what the harness runs now (each live tick and supervisor run: project, slot,
`agent@account`, model, how long, the issue it claimed), each account's state, sign-in days left,
plan, usage windows and tick cap, and each project's queue; `--json` gives it as a document.
`khemoo mcp` serves the same to a Claude Code or Codex session as a read-only MCP server on stdin
and stdout, with no network listener:

```bash
claude mcp add harness -- khemoo mcp    # Claude Code, which passes the session's environment
```

For Codex, in `~/.codex/config.toml`: Codex starts a server with only a few variables, and those
`env_vars` names, so without them khemoo reads no projects folder.

```toml
[mcp_servers.harness]
command = "khemoo"
args = ["mcp"]
env_vars = ["HARNESS_INSTANCE_DIR", "HARNESS_PROJECTS_DIR"]
```

Both read only the state the harness keeps: they run no agent CLI, fetch nothing and change nothing,
and show names, numbers and times alone, never an email, a token, a path, log text or an issue's
title ([Status for agent sessions](docs/INSTANCE.md#status-for-agent-sessions)).

`run` hands one task to an agent on an account and prints the answer, so Claude Code can delegate to
Codex, agy or another Claude account through the `khemoo-accounts` skill in `skills/`, which
`install-skill` writes into `~/.claude/skills` from the copy compiled into khemoo. It asks the usage gate ticks use first and refuses a
limited, unread, signed-out or cooling account; it passes no permission-bypass flag; it keeps claude
to the account's own settings, so the project folder's hooks, `env`, MCP servers and skills do not
apply, and runs only inside the current project unless the owner, at a terminal, passes `--allow-any-cwd`;
it stops the agent with all it started at its timeout or when
interrupted; and it refuses an honest tick (`HARNESS_TICK` set), since ticks run only on the
accounts the harness counts, though a tick running as the same user could still run an agent CLI
itself. `add`, `login`, `remove` and `open` are the owner's: they are refused without a
terminal and inside a Claude Code session, a guard against mistakes rather than a boundary. Allow a session only `Bash(khemoo accounts run *)` and
`Bash(khemoo status *)`: a session's `run` gets neither `--allow-any-cwd` nor `--pass-env`, and runs
in no home or private folder ([Accounts](docs/INSTANCE.md#accounts)).

## Core and instance

| Lives in | What |
|---|---|
| `bin/` (core) | what cron and operators run: `tick.sh`, `pr-sweep.sh`, `worktree-gc.sh`, `dashboard.sh` |
| `libexec/` (core) | wrappers of the `harness` subcommands ticks call, for callers that name the scripts: claims, the merge lock, the tick's pid, the usage check |
| `lib/` (core) | shell sourced by the scripts: loading the instance |
| `prompts/` (core) | the rules every tick follows and the supervisor's |
| `crates/` (core) | the Rust workspace: `harness` (the tick-side tools, the lint, the queue count, live ticks, usage windows, the config loader, the supervisor's health and directive, the dashboard), and `fleet`, `fleetd` and their protocol ([`docs/FLEET.md`](docs/FLEET.md)) |
| `instance/harness.env` | required: paths, labels, pool sizing, models, the dashboard's optional sources |
| `instance/prompts/tick.md` | required: the installation's mission, appended to the core prompt |
| `instance/prompts/` | optional: `runbook.md`, `glossary.md`, `public-record.md`, which the tick reads, and `supervisor.md` for the supervisor |
| `instance/lint_rules.json` | optional: the project's own lint rules |
| `instance/bin/`, `instance/tests/` | optional: the project's scripts (first on PATH) and its suites |
| `hooks/env.sh` | sourced before ticks run; what it exports reaches every tick |
| `hooks/hold` | exit 0 holds the harness while something every tick needs is down |
| `hooks/worktree-busy` | prints worktree directories in use, so `worktree-gc.sh` keeps them |
| `hooks/worktree-remove` | removes what `git worktree remove` left behind |

`HARNESS_INSTANCE_DIR` points the core at another instance directory. One host serves several
projects from one checkout when `HARNESS_PROJECTS_DIR` names a folder of instances, with one cron
line for all of them. [`docs/INSTANCE.md`](docs/INSTANCE.md) gives each contract.

## Dashboard

`bin/dashboard.sh` starts a read-only status page on 127.0.0.1 and prints its URL, which carries
an access token. It opens on an overview of the headline figures and what needs the operator now,
with views for running ticks, the queue, projects, seats, devices, leases, jobs, records, accounts,
the supervisor, the flow board and the logs; the instance's devices, run queues and build locks
show when `harness.env` configures them.
`bin/dashboard.sh open` does the same and opens the page in the default browser (`open` on macOS,
`xdg-open` on Linux, `wslview` on WSL), `bin/dashboard.sh status` prints the URL again,
`bin/dashboard.sh stop` stops it, and `harness dashboard --help` lists the options.
`bin/dashboard.sh mock` opens a second dashboard on port 8788 (`DASHBOARD_MOCK_PORT`) that serves the sample snapshot in
`tests/fixtures/dashboard/mock.json`, every panel filled, for work on the page's look: an edit to the
file shows within seconds, and `bin/dashboard.sh mock stop` stops it.

## Fleet

[Fleet](docs/FLEET.md) watches devices and the agent sessions on them, and runs agents there. It is
optional. With `FLEET_DISPATCH=1` in `harness.env`, each tick runs through `fleet dispatch` on the
device `FLEET_DEVICE` names (`auto` picks one), with each entry's agent as the adapter, instead of
a local agent CLI. With `FLEET_STATUS_CMD="fleet status --json"`, the dashboard shows a
Devices and an Agent sessions panel. Unset, the harness runs on one host as above.
`templates/instance/fleet.toml.example` and `fleetd.toml.example` are starting points;
[`docs/INSTANCE.md`](docs/INSTANCE.md#fleet) gives the keys.

## Tests

```bash
tests/run.sh
```

It builds the `harness` and `khemoo` binaries (unless `HARNESS_BIN` names one) and runs every `tests/test_*.sh`,
plus any suites under `instance/tests/`. The shell suites run on Linux and macOS, with bash 4+,
`pgrep`, `jq`, `git` and `cargo`; on Linux also a C compiler (`cc`), `bc`, `zstd` and `curl`, and
util-linux's `flock`, where they check that its lock and the harness's are one. The cases that need
`/proc` (the fleet suite, `worktree-gc.sh`, a non-dumpable agent) run on Linux only. In a
container, start it with `--init`, so killed processes are reaped. The Rust tests (`cargo test`)
cover the tick-side tools, the lint, the queue count, live ticks, usage windows, the dashboard and
fleet; they run on Linux, macOS and Windows (there `-p fleet-proto -p harness`, the crates that
build for it), and leave out the cases that need `/proc`, `lslocks` or a shell where those are
missing.

## Issues

People file issues from the web page's forms, Bug and Feature request. Agents file them with
`gh issue create --template "AI task"` or `--template "AI bug"` and fill every section: `gh` reads
these markdown templates, never the forms. A model that misbehaves (ignored an instruction, claimed
an unverified result, broke a rail) is reported with `--template "AI defect"`, labelled `ai-defect`
and `model:<model id>`, so defects can be read per model. Either way, a dependency is one strict line
([Issue release](docs/INSTANCE.md#issue-release)).

## Safety posture

Ticks run unattended with permission prompts off, so the rails are in the prompts:

- only labelled issues are worked;
- work happens in worktrees, never in your checkout;
- a tick merges only PRs the harness opened and can verify, never into a protected branch;
- no force-push, no reviewer requests, no branches a tick did not create;
- evidence is reported honestly and gates are never weakened to get a pass;
- the public record is written for a reader who has only the repository, and is linted before
  every post.

An instance prompt may narrow these rails, never loosen them.

## Documentation

- [`docs/INSTALL.md`](docs/INSTALL.md): installing it, for people and for agents
- [`docs/INSTANCE.md`](docs/INSTANCE.md): the instance interface, hooks, prompt composition, lint rules, dashboard sources
- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md): why the design has this shape
- [`docs/OPERATIONS.md`](docs/OPERATIONS.md): running it, reading the logs, recovery
- [`docs/LESSONS.md`](docs/LESSONS.md): failure modes seen in long runs, and their fixes
- [`docs/FLEET.md`](docs/FLEET.md): fleet, the optional Rust layer that monitors devices and agent sessions and dispatches to them
- [`prompts/public-record.md`](prompts/public-record.md): how every issue, PR and comment is written
