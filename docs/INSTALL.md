# Installing the harness

This page installs the harness on one host, with its settings kept outside the checkout. Part 1
is for people: each step says what it does, then gives one command that verifies it and the
output to expect. Part 2 is the same install as a checklist for an agent.
[`docs/INSTANCE.md`](INSTANCE.md) is the reference for every setting, and
[`docs/FLEET.md`](FLEET.md) for fleet.

Commands run from the root of the checkout, `~/harness` in the examples.

## The settings home

The code reads its settings from `<checkout>/instance` unless `HARNESS_INSTANCE_DIR` names another
folder. The recommended layout keeps every setting outside the checkout, under one home folder:

```text
<home>/harness/   HARNESS_INSTANCE_DIR: harness.env, prompts/, hooks/, fleet.toml, fleetd.toml, state/
<home>/agents/    AGENT_ACCOUNTS_DIR: <agent>/<agent>-<account>
```

The examples use `$HOME/.khemoo` as the home. Any absolute path without spaces or shell
metacharacters works; pass it to `bin/install.sh --home`. With the settings outside, the checkout
holds only code: `git pull` upgrades it, and nothing private can be committed from it by mistake.
Both folders are mode 700.

`bin/install.sh` changes three lines of the `harness.env` it creates, so the file fits this layout:

- `: "${HARNESS_HOME:=<checkout>}"`, since the template otherwise takes the folder above its own
  as the checkout;
- `HARNESS_STATE=<home>/harness/state`, since state otherwise lives in `<checkout>/state`;
- `# AGENT_ACCOUNTS_DIR=<home>/agents`, still commented out: accounts stay off until you turn them on.

### Every entry point needs `HARNESS_INSTANCE_DIR`

The config cannot name the folder it is read from, so `HARNESS_INSTANCE_DIR` comes only from the
environment. Without it, a process reads `<checkout>/instance`, which in this layout does not
exist. Cron, launchd and systemd do not read a shell profile, so each entry point gets the
variable on its own:

| Entry point | Where `HARNESS_INSTANCE_DIR` is set |
|---|---|
| your shell: `bin/tick.sh check`, `harness config`, `fleet` | the shell profile |
| the tick launcher | its crontab line |
| `bin/pr-sweep.sh`, `bin/worktree-gc.sh` | each one's crontab line |
| the dashboard | the shell that starts it, so start it from a shell that has the profile |
| fleetd | its service file, which `bin/install.sh --fleetd` writes |

Setting it only in the shell profile is the common mistake: `bin/tick.sh check` passes, and then
cron runs with no instance at all.

## Part 1: for people

### 1. Prerequisites

| Tool | Needed for | Check | Expect |
|---|---|---|---|
| git | worktrees, the target repository | `git --version` | `git version 2.…` |
| gh, signed in | issues, PRs, labels | `gh auth status` | `Logged in to github.com …`, exit 0 |
| jq | the scripts and the tests | `jq --version` | `jq-1.…` |
| Rust, or a release binary | building `harness`, `fleet`, `fleetd` | `cargo --version` | `cargo 1.…`; `rust-toolchain.toml` pins the version, and rustup fetches it on the first build |
| bash 4 or later, first on PATH | the tick launcher | `bash -c 'echo "${BASH_VERSINFO[0]}"'` | `4` or higher |
| each agent CLI `TICK_MODELS` names: `claude`, `codex` or `agy`, signed in | the ticks themselves | `command -v claude` | its path, such as `/Users/you/.local/bin/claude`; its directory must also be on `HARNESS_PATH` (step 5) |
| docker, if the instance's builds use it | the instance's own scripts | `docker info >/dev/null; echo $?` | `0` |

On macOS, `/bin/bash` is 3.2: `brew install bash git gh jq`, and keep Homebrew's `bin` before
`/bin` on PATH. On Linux, install the distribution's `git`, `gh`, `jq` and `bash`. Rust comes from
<https://rustup.rs>.

`bin/install.sh` checks these itself. git, gh, jq and a way to the binary (Rust or a built one)
are hard requirements and stop it; a missing sign-in or bash 4 is reported and the run goes on.

### 2. Clone and build

Builds `target/release/harness`, `fleet` and `fleetd`.

```bash
git clone <this repository's URL> ~/harness && cd ~/harness
cargo build --release --locked
```

Verify:

```bash
target/release/harness platform | head -1
```

Expect `family macos` or `family linux`.

### 3. Create the settings home

`bin/install.sh` checks the prerequisites, creates `<home>/harness` (mode 700), `state/` in it, and
`<home>/agents` (mode 700), and copies `templates/instance/` into `<home>/harness`: each `.example`
config under its real name (`harness.env`, `fleet.toml`, `fleetd.toml`), the prompts and the lint
rules as they are. The hooks keep their `.example` names, since a hook is live the moment it
exists. Once `cargo build --release` has built `target/release/khemoo`, it links
`~/.local/bin/khemoo` to it, the owner's command for [agent accounts](#6-agent-accounts-optional);
that folder must be on `PATH`. A file that exists is never overwritten, so a second run changes
nothing. It prints each thing it did, then the next steps.

```bash
bin/install.sh                    # the home is $HOME/.khemoo
bin/install.sh --home /some/dir   # or another
```

Verify:

```bash
ls -ld "$HOME/.khemoo/harness" "$HOME/.khemoo/agents"
```

Expect two lines, each starting `drwx------`.

### 4. Export `HARNESS_INSTANCE_DIR`

Add the line `install.sh` printed to the shell profile (`~/.zshrc` for zsh; for bash,
`~/.bash_profile` on macOS and `~/.bashrc` on Linux), then open a new shell:

```bash
echo 'export HARNESS_INSTANCE_DIR="$HOME/.khemoo/harness"' >> ~/.zshrc
```

Verify:

```bash
bin/install.sh --check; echo $?
```

`--check` changes nothing and prints one line per item, `ok`, `missing` or `wrong`, with the fix
after a colon. Expect only `ok` lines, then `0`.

### 5. Fill in harness.env

`$HARNESS_INSTANCE_DIR/harness.env` lists every key with a comment. Set at least:

- `TARGET_REPO`: the checkout ticks start in; they never edit it;
- `WORKTREE_ROOT`: where ticks create their worktrees, outside that checkout;
- `GH_REPO`, when the origin of `TARGET_REPO` does not name the repository;
- `TICK_MODELS`: the agents and models, best first;
- `HARNESS_PATH`, the PATH ticks run on, which cron does not give them: it must hold the directory
  of each agent CLI (`dirname "$(command -v claude)"` prints it), or `AGENT_BIN_<agent>` names
  the CLI's absolute path;
- on macOS, `HARNESS_PATH` with Homebrew's `bin` before `/usr/bin`, such as
  `HARNESS_PATH=$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin`. Runners re-run
  `bin/tick.sh` on this PATH, and a runner that finds bash 3.2 runs nothing.

Then write the mission, what a tick does in this project, in `$HARNESS_INSTANCE_DIR/prompts/tick.md`.

`GH_TOKEN` in harness.env is for a cron that cannot reach gh's own login, which gh may keep in the
system keyring. The file is outside the checkout and mode 600; keep it out of any repository.

Verify:

```bash
target/release/harness config | grep -E '^(TARGET_REPO|WORKTREE_ROOT|HARNESS_STATE) '
```

Expect each of the three with the source `harness.env` and your value; `HARNESS_STATE` is
`$HOME/.khemoo/harness/state`, expanded.

The labels ticks read must exist on the repository. Creating them changes the repository, so it is
the operator's step:

```bash
gh label create ai     --description "Queued for the autonomous harness"
gh label create ai:wip --description "Claimed by a running tick"
```

### 6. Agent accounts (optional)

Read [Accounts](INSTANCE.md#accounts) first, including its note on the providers' terms. An
account is a folder under `<home>/agents`, signed in to once with the agent's own CLI.
`khemoo accounts add` makes it and runs that sign-in in the terminal:

```bash
khemoo accounts add claude work
```

By hand it is:

```bash
mkdir -p "$HOME/.khemoo/agents/claude/claude-work" && chmod 700 "$HOME/.khemoo/agents/claude" "$HOME/.khemoo/agents/claude/claude-work"
CLAUDE_CONFIG_DIR="$HOME/.khemoo/agents/claude/claude-work" claude auth login
```

In harness.env, uncomment `AGENT_ACCOUNTS_DIR` (install.sh set it to `<home>/agents`), name the
account in `TICK_MODELS` (`claude@work:<model>`), and give a claude account its own
`USAGE_FETCH_claude_<account>` ([OPERATIONS.md](OPERATIONS.md#accounts)).

Verify (`khemoo accounts` reads harness.env itself; `harness accounts` reads the environment only,
so the subshell exports harness.env's keys first):

```bash
khemoo accounts
(set -a; . "$HARNESS_INSTANCE_DIR/harness.env"; target/release/harness accounts)
```

Expect one line per account folder, signed in.

### 7. fleetd as a user service

fleetd reports this machine to fleet and runs the agents fleet dispatches here. It runs as you,
never system-wide. Skip this step and the next two when the host uses no fleet.

Edit `$HARNESS_INSTANCE_DIR/fleetd.toml`. A device that only reports needs one line,
`device = "<name>"`; one that takes dispatched ticks needs an adapter per agent, with real `exe`
and `workdir_roots` paths ([fleetd.toml](FLEET.md#fleetdtoml),
[Running harness ticks on a device](FLEET.md#running-harness-ticks-on-a-device)). Check it:

```bash
target/release/fleetd --check --config "$HARNESS_INSTANCE_DIR/fleetd.toml" >/dev/null; echo $?
```

Expect `0`; on any other exit, fleetd's message names the key to fix. Then install the service:

```bash
bin/install.sh --fleetd
```

It checks the config again, then writes and loads the service, with `--config` pointing at the
instance's `fleetd.toml` and `HARNESS_INSTANCE_DIR` and a PATH in its environment (fleetd hands its
PATH to the agents it starts):

| | macOS | Linux |
|---|---|---|
| file | `~/Library/LaunchAgents/harness.fleetd.plist` | `~/.config/systemd/user/harness-fleetd.service` |
| loaded with | `launchctl bootstrap gui/<uid>` | `systemctl --user enable`, then `restart` |
| log | `$HARNESS_INSTANCE_DIR/state/logs/fleetd.log` | `journalctl --user -u harness-fleetd` |
| stop and unload | `launchctl bootout gui/$(id -u)/harness.fleetd` | `systemctl --user disable --now harness-fleetd` |

An existing service file is never overwritten: `install.sh` names it `wrong` when it differs from
what it would write. Remove the file and run `--fleetd` again to have it rewritten and reloaded.

Verify, on macOS:

```bash
launchctl print "gui/$(id -u)/harness.fleetd" | grep -m1 'state ='
```

Expect `state = running`. On Linux:

```bash
systemctl --user is-active harness-fleetd
```

Expect `active`. A systemd user service stops when your last session ends unless lingering is on:
`loginctl enable-linger "$USER"`, verified by `loginctl show-user "$USER" -p Linger` printing
`Linger=yes`. A macOS LaunchAgent runs in your login session: it starts when you log in at the
Mac, not at boot, and `launchctl bootstrap gui/<uid>` fails over ssh with no one logged in. A Mac
that must run fleetd unattended logs in automatically.

#### A Windows device

A Windows machine can be a fleet device that runs dispatched agents and jobs; harness ticks and
`bin/install.sh` do not run there. The steps are in [A Windows device](INSTANCE.md#a-windows-device):

1. Build with Rust's MSVC toolchain, `cargo build --release -p fleetd`, and put
   `target\release\fleetd.exe` where only an administrator can write, such as
   `C:\Program Files\fleetd\`.
2. Write `%APPDATA%\fleetd\fleetd.toml`, where fleetd looks without `--config`, with a `[tls]`
   listener and the adapters. Keep its key under your profile.
3. Verify with `fleetd.exe --check`, which exits 0 on a good config. Start fleetd at logon, as
   yourself, with the Task Scheduler.
4. Admit port 7443 in Windows' firewall from the hub's subnet only, and register the device in the
   hub's `fleet.toml` with `transport = "tls"`.

From the hub, verify with `target/release/fleet status --device <name>`; expect the device's row
with the state `ok`.

### 8. Point fleet.toml at the devices

`fleet` reads `$HARNESS_INSTANCE_DIR/fleet.toml`. Keep `[devices.here]` with `transport = "local"`
for this machine's fleetd. Delete the template's `dev-a`, `dev-b` and `[tls]` entries, or replace
them with your devices: a `tls` device needs the keys `fleet pki` makes
([Recipes](FLEET.md#recipes)), and an `ssh` device a key pinned to `fleetd --stdio`
([ssh](FLEET.md#ssh)).

A `local` device finds fleetd's socket under `$XDG_STATE_HOME/fleetd`, else
`~/.local/state/fleetd`, as fleetd's service places it. When your shell sets `XDG_STATE_HOME`, or
fleetd.toml sets `state_dir` or `[unix] socket`, give the device the same `socket`.

Verify:

```bash
target/release/fleet status --json | jq -r '.devices[] | "\(.name) \(.ok)"'
```

Expect one line per device, each ending in `true`.

### 9. Start the dashboard with its fleet sources

The Devices and Agent sessions panels read `FLEET_STATUS_CMD`; the Leases and Records panels read
`FLEET_LEASES_CMD` and `FLEET_RECORDS_CMD` ([Dashboard sources](INSTANCE.md#dashboard-sources)).
Set them in harness.env:

```bash
FLEET_STATUS_CMD="$HARNESS_HOME/target/release/fleet status --json"
FLEET_LEASES_CMD="$HARNESS_HOME/target/release/fleet leases --json"
FLEET_RECORDS_CMD="$HARNESS_HOME/target/release/fleet records --json --hours 6"
```

`FLEET_JOBS_CMD` names a command of your own that prints the [jobs document](INSTANCE.md#fleet_jobs_cmd-output);
without it, the Jobs panel shows this host's job files alone.

Start the dashboard from a shell that has `HARNESS_INSTANCE_DIR`, or restart it after changing
harness.env:

```bash
bin/dashboard.sh stop; bin/dashboard.sh
```

Under a projects folder, a project's dashboard keeps its data in the project's state
(`<project>/state/dashboard`, unless `HARNESS_STATE` names another). `stop` also finds one still
running from the home's `state/dashboard`; its history stays behind there, and the restarted
dashboard starts a new one.

The start prints the dashboard's URL, which carries an access token. Verify that it runs:

```bash
bin/dashboard.sh status >/dev/null; echo $?
```

Expect `0`. Verify that the fleet panels have data:

```bash
target/release/harness dashboard --once --data-dir "$(mktemp -d)" | jq -r '.fleet.devices[].name'
```

Expect the device names of step 8.

### 10. Check the instance

```bash
bin/tick.sh check; echo $?
```

It prints what it resolved: the instance, `state:` under the settings home, the repository, each
agent's command line, the models, the hooks, and each agent's usage windows. Expect the last two
lines `instance complete` and `0`. Each `missing: <item>` line names what to fix, and the exit is 1.
Until ticks are scheduled it also prints `paused:        yes, no active crontab line runs bin/tick.sh`.

### 11. Schedule ticks

This is the step that starts the harness working on the queue, and it is yours to take. Take it
only when `bin/tick.sh check` prints `instance complete` and the labels exist.

Schedule with cron, on Linux and on macOS alike. The launcher reads the crontab to know whether it
is paused: with no active crontab line that runs `bin/tick.sh`, it starts nothing. A launchd job
alone therefore never starts a tick.

`crontab -e`, then one line, with `~/harness` replaced by the checkout's path. On Linux:

```text
*/2 * * * * HARNESS_INSTANCE_DIR=$HOME/.khemoo/harness $HOME/harness/bin/tick.sh
```

On macOS, cron's PATH finds `/bin/bash` 3.2 first, so the line also puts Homebrew's `bin` first:

```text
*/2 * * * * HARNESS_INSTANCE_DIR=$HOME/.khemoo/harness PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin $HOME/harness/bin/tick.sh
```

On macOS, cron cannot read Desktop, Documents or Downloads unless `/usr/sbin/cron` has Full Disk
Access; keep the checkout, `TARGET_REPO` and `WORKTREE_ROOT` elsewhere.

The optional maintenance lines take the variable the same way:

```text
*/30 * * * * HARNESS_INSTANCE_DIR=$HOME/.khemoo/harness $HOME/harness/bin/pr-sweep.sh
0 * * * *    HARNESS_INSTANCE_DIR=$HOME/.khemoo/harness $HOME/harness/bin/worktree-gc.sh --apply
```

Verify:

```bash
bin/tick.sh check | grep '^paused:'
```

Expect `paused:        no`. To stop, comment the line out or `touch "$HARNESS_INSTANCE_DIR/state/paused"`;
running ticks finish their claims ([OPERATIONS.md](OPERATIONS.md#starting-and-stopping)).

## Part 2: for agents

An agent installing the harness follows these items in order, from the checkout's root. Each item
is a command to run, a command that checks it, and the result to expect. When a check gives
anything else, stop and report the item's number and the output to the operator. Run every item
in one shell session, so the export of item 6 reaches the items after it; where each command gets
a fresh shell, start each command from item 6 on with
`export HARNESS_INSTANCE_DIR="$HOME/.khemoo/harness";`.

**Never, without the operator:**

- start ticks: no crontab line, launchd job or systemd unit that runs `bin/tick.sh`, and no
  `bin/tick.sh` run without `check`;
- create GitHub labels on a repository: no `gh label create`, no `gh label edit`;
- write a token into a file it commits: no `GH_TOKEN` or other credential in any tracked file, and
  no `git add` of anything under the settings home;
- sign in to an agent account.

The operator provides: the settings home (else `$HOME/.khemoo`), `TARGET_REPO`, `WORKTREE_ROOT`,
`TICK_MODELS`, the text of `prompts/tick.md`, and whether this host runs fleetd. The items below
write `$HOME/.khemoo`; with another home, use it wherever that path appears.

### 1. Tools

Check:

```bash
for t in git gh jq cargo; do command -v "$t" >/dev/null || echo "$t"; done
```

Expect: no output

### 2. gh sign-in

Check:

```bash
gh auth status >/dev/null 2>&1; echo $?
```

Expect: `0`

### 3. bash 4

Check:

```bash
bash -c 'echo "${BASH_VERSINFO[0]}"'
```

Expect: a number of 4 or more

### 4. Build

Run:

```bash
cargo build --release --locked
```

Check:

```bash
ls target/release/harness target/release/fleet target/release/fleetd >/dev/null; echo $?
```

Expect: `0`

### 5. Settings home

Run:

```bash
bin/install.sh --home "$HOME/.khemoo" >/dev/null
```

Check:

```bash
bin/install.sh --home "$HOME/.khemoo" --check | grep -v ' HARNESS_INSTANCE_DIR' | grep -vc '^ok '
```

Expect: `0`

### 6. The variable

Run:

```bash
line='export HARNESS_INSTANCE_DIR="$HOME/.khemoo/harness"'
p=~/.bashrc; [ "$(uname -s)" = Darwin ] && p=~/.bash_profile; [ "$(basename "$SHELL")" = zsh ] && p=~/.zshrc
grep -qxF "$line" "$p" || echo "$line" >> "$p"
export HARNESS_INSTANCE_DIR="$HOME/.khemoo/harness"
```

Check:

```bash
bin/install.sh --home "$HOME/.khemoo" --check | grep -vc '^ok '
```

Expect: `0`

### 7. harness.env

Run: In `$HARNESS_INSTANCE_DIR/harness.env`, set `TARGET_REPO=`, `WORKTREE_ROOT=` and `TICK_MODELS=` to the operator's values.

Check:

```bash
target/release/harness config | awk '$1 ~ /^(TARGET_REPO|WORKTREE_ROOT|TICK_MODELS)$/ {print $1, $2}'
```

Expect: three lines, in any order: `TARGET_REPO harness.env`, `WORKTREE_ROOT harness.env`, `TICK_MODELS harness.env`

### 8. HARNESS_PATH, macOS only

Run: In harness.env, set `HARNESS_PATH=$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin`.

Check:

```bash
PATH=$(target/release/harness config | awk '$1 == "HARNESS_PATH" {print $3}') bash -c 'echo "${BASH_VERSINFO[0]}"'
```

Expect: a number of 4 or more

### 9. Agent CLIs on HARNESS_PATH

Run: In harness.env, make `HARNESS_PATH` hold the directory of each agent CLI that `TICK_MODELS` names (`dirname "$(command -v claude)"` prints it for claude), or set `AGENT_BIN_<agent>` to the CLI's absolute path.

Check:

```bash
bin/tick.sh check | grep -c '^missing: an executable AGENT_BIN_'
```

Expect: `0`

### 10. The mission

Run: Write the operator's text to `$HARNESS_INSTANCE_DIR/prompts/tick.md`.

Check:

```bash
cmp -s templates/instance/prompts/tick.md "$HARNESS_INSTANCE_DIR/prompts/tick.md"; echo $?
```

Expect: `1`

### 11. fleetd.toml, fleetd hosts only

Run: In `$HARNESS_INSTANCE_DIR/fleetd.toml`, set `device = "<name>"`, and delete the template's `[adapters.*]` tables unless the operator gave their paths.

Check:

```bash
target/release/fleetd --check --config "$HARNESS_INSTANCE_DIR/fleetd.toml" >/dev/null 2>&1; echo $?
```

Expect: `0`

### 12. fleetd service, fleetd hosts only

Run:

```bash
bin/install.sh --home "$HOME/.khemoo" --fleetd >/dev/null
```

Check:

```bash
bin/install.sh --home "$HOME/.khemoo" --check --fleetd | grep -vc '^ok '
```

Expect: `0`

### 13. fleet.toml, fleetd hosts only

Run: In `$HARNESS_INSTANCE_DIR/fleet.toml`, keep `[devices.here]` and delete `[tls]`, `[devices.dev-a]` and `[devices.dev-b]`.

Check:

```bash
target/release/fleet status --json | jq -r '.devices[] | "\(.name) \(.ok)"'
```

Expect: `here true`

### 14. Dashboard sources, fleetd hosts only

Run: In harness.env, set `FLEET_STATUS_CMD`, `FLEET_LEASES_CMD` and `FLEET_RECORDS_CMD` to the values in Part 1, step 9.

Check:

```bash
target/release/harness config | awk '$1 ~ /^FLEET_(STATUS|LEASES|RECORDS)_CMD$/ {print $1, $2, $3}'
```

Expect: three lines, in any order: `FLEET_STATUS_CMD harness.env set`, `FLEET_LEASES_CMD harness.env set`, `FLEET_RECORDS_CMD harness.env set`

### 15. Dashboard

Run:

```bash
bin/dashboard.sh stop >/dev/null; bin/dashboard.sh >/dev/null
```

Check:

```bash
bin/dashboard.sh status >/dev/null; echo $?
```

Expect: `0`

### 16. Fleet panels, fleetd hosts only

Check:

```bash
target/release/harness dashboard --once --data-dir "$(mktemp -d)" | jq -r '.fleet.devices[].name'
```

Expect: `here`

### 17. Instance

Check:

```bash
bin/tick.sh check | tail -1
```

Expect: `instance complete`

### 18. Stop here

Run: Report to the operator that the install is done, and that the labels (Part 1, step 5) and the schedule (Part 1, step 11) are theirs to take.

Check:

```bash
crontab -l 2>/dev/null | grep -c 'bin/tick\.sh'
```

Expect: `0`
