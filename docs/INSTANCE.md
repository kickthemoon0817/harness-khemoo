# The instance interface

The core (`bin/`, `prompts/`) holds no project, host or device. Everything specific to one
installation lives in its instance directory. The core reads that directory only through
`lib/instance.sh` (`harness_load` and `harness_hook`), and the dashboard and the lint read it
the same way. `templates/instance/` is a working starting point, and `tests/fixtures/instance/`
is the smallest complete one.

## Resolution

| Name | Set by | Default |
|---|---|---|
| `HARNESS_HOME` | environment | the checkout that holds `lib/instance.sh` |
| `HARNESS_INSTANCE_DIR` | environment only | `$HARNESS_HOME/instance` (gitignored) |
| `HARNESS_ENV` | environment only | `$HARNESS_INSTANCE_DIR/harness.env` |
| `HARNESS_STATE` | environment or `harness.env` | `$HARNESS_HOME/state`; under a projects folder, `$HARNESS_INSTANCE_DIR/state` |
| `HARNESS_PROJECTS_DIR` | environment only | unset: the instance is the host ([Projects folder](#projects-folder)) |

The config cannot name the directory it is read from, so `HARNESS_INSTANCE_DIR` and `HARNESS_ENV`
come from the environment only. `harness_load` sources the config, puts `$HARNESS_INSTANCE_DIR/bin`
first on PATH, and exports `HARNESS_HOME`, `HARNESS_INSTANCE_DIR`, `HARNESS_STATE`, `GH_REPO` and each
name in `TICK_EXPORTS`. An empty `GH_REPO` is derived from the `origin` remote of `TARGET_REPO`, as the
`[HOST/]OWNER/NAME` that `gh --repo` takes, so every `gh` call and queue count names the same
repository. An ssh remote's host goes through `ssh -G`, so a `~/.ssh/config` alias resolves to the
host it names; `github.com` gives `OWNER/NAME`, another host name with a dot gives
`HOST/OWNER/NAME`, and anything else (an unresolved alias, a `file://` remote) derives nothing, so
`check` asks for `GH_REPO`. A name in `TICK_EXPORTS` that is not a valid variable name is reported on stderr and
skipped.

`tick.sh` also exports `TARGET_REPO`, `WORKTREE_ROOT`, the lint's `PUBLIC_RECORD_RULES`,
`PUBLIC_RECORD_PR_SECTIONS` and `PUBLIC_RECORD_ISSUE_SECTIONS`, and the label keys (`ISSUE_LABEL`,
`WIP_LABEL`, `READY_LABEL`, `SIGNOFF_LABEL`, `OPERATOR_LABEL`, `LONG_LABEL`, `FIRST_LABEL`, `LOW_LABEL`,
`LANE_LABEL`), and the agent and fleet keys (`TICK_AGENT`, `FLEET_DISPATCH`, `FLEET_DEVICE`, `FLEET_BIN`,
`FLEET_CONFIG`), `BRANCH_PREFIX`, which `harness pause-edits` reads, and `OPERATOR_LOGINS`, whose
withdraw lines a tick honours as the queue count does, from harness.env alone. None of them is secret. No other config key reaches a tick's environment unless
`TICK_EXPORTS` lists it. `GH_TOKEN` and `GITHUB_TOKEN` never do: `tick.sh` unexports both, whether
the environment, `TICK_EXPORTS` or `hooks/env.sh` exported them, and passes `GH_TOKEN` only to the
queue count. `pr-sweep.sh` and
`worktree-gc.sh` export every key, because cron gives them no environment and `gh` reads `GH_TOKEN`.

The harness binary reads the same file without sourcing it, through one loader, each tool for the
keys it needs: the dashboard, the supervisor's commands and a tick's usage check (`harness usage
check`), so none needs its caller to have sourced or exported anything. A setting is read as the
scripts that source the file read it: the file's value when the file assigns the key, even empty,
else the environment's, else the default. The supervisor's rails (below) come from the file only.
The dashboard alone reads its path keys (`HARNESS_STATE`, `USAGE_CACHE`, `WORKTREE_ROOT`,
`FLEET_CONFIG`) from the environment first; `harness config` shows tick.sh's value and notes the
dashboard's. A
tick's records are the exception: `harness claim`, `merge-lock`, `tick-pid` and the usage check's
claim lookup keep them under `HARNESS_STATE` from the environment, else `<home>/state`, never a
value only the file holds, since `tick.sh` gives every tick the state directory it resolved and a
device's adapter sets one or leaves the home's: every tick's tools then look in one place.
`harness usage`'s report, `pick` and `refresh` read only the environment the launcher builds for
them. `harness config [--json]` prints each key the harness reads, its value and where it came
from (`env`, `harness.env` or `default`), and an environment value it overrides as
`(env … ignored)`; a credential (`GH_TOKEN`, any key named for a token, key, secret or password)
and a command key (`*_CMD`, unless `--show-commands`) only as `set` or `unset`. An empty `GH_REPO`
is derived from `TARGET_REPO`'s origin with `git remote get-url`, as `lib/instance.sh` derives it,
without sourcing the file. The file needs nothing from whoever
sources it either: `templates/instance/harness.env.example` derives `HARNESS_HOME` from its own
path and `HARNESS_BIN` from that when the caller sets neither, so it sources under `set -u` with
nothing exported.

The loader matches plain `KEY=value` lines and keeps only the keys asked for. It expands no `$`
text except these names, as `$NAME` or `${NAME}`, and a leading `~/`: in the dashboard's command key (`RESOURCE_STATUS_CMD`, `DEVICE_PROBE_CMD`, `QUEUE_DEPTH_CMD`, `FLEET_STATUS_CMD`), split shell-style first,
`$HARNESS_HOME`, `$HARNESS_INSTANCE_DIR` and `$HARNESS_BIN`; in a path key (`HARNESS_STATE`, `USAGE_CACHE`,
`WORKTREE_ROOT`, `FLEET_CONFIG`) and any key a tick's tools read, those three and `$HOME`. `$HARNESS_BIN` resolves as `lib/instance.sh`
resolves it: the file's `HARNESS_BIN`, else the environment's, else `<home>/target/release/harness` when
it is executable, else `harness` from `PATH`. A path key from the environment wins over the file's. An
empty `GH_REPO` is derived through `lib/instance.sh`, as the scripts derive it. The dashboard runs `QUEUE_DEPTH_CMD`, else `$HARNESS_BIN claimable`, for its queue count,
and reads a worktree's issue from its directory under `WORKTREE_ROOT`.

## Files

| Path | | Purpose |
|---|---|---|
| `harness.env` | required, with `TARGET_REPO` and `WORKTREE_ROOT` set | the config; `templates/instance/harness.env.example` lists every key |
| `prompts/tick.md` | required | the installation's section of every tick prompt |
| `prompts/runbook.md`, `prompts/glossary.md`, `prompts/public-record.md` | optional | read by the tick when `tick.md` or the core prompt tells it to |
| `prompts/supervisor.md` | optional | the installation's section of the supervisor's prompt (below) |
| `lint_rules.json` | optional | the project's lint rules (below) |
| `hooks/env.sh`, `hooks/hold`, `hooks/worktree-busy`, `hooks/worktree-remove` | optional | the hooks (below) |
| `bin/` | optional | the instance's scripts, first on PATH |
| `tests/test_*.sh`, `tests/test_*.py` | optional | run by `tests/run.sh` after the core suites |

The instance is usable when the required files are readable, `TARGET_REPO` is a git checkout,
`WORKTREE_ROOT` exists or its nearest existing parent is a writable directory, `GH_REPO` is set or
derivable, the first word of `QUEUE_DEPTH_CMD` is executable when that key is set, and each agent
of the model list and the lane has a local profile whose `AGENT_BIN_<agent>` resolves on the PATH
(with `FLEET_DISPATCH=1`, `FLEET_BIN` instead, and any agent), and the config sets none of the keys
an older `harness.env` holds that the harness does not read (`CLAUDE_BIN`, `CLAUDE_FLAGS`,
`TICK_AGENT_EXES`, `FIVE_*_AT`, `WEEK_*_AT`, `USAGE_TICK_STOP_WEEK_PCT`; `check` names the key to set
instead). Until then the launcher starts nothing. It logs `instance incomplete: <first missing item>` to `$HARNESS_STATE/logs/allocator.log`
at most once an hour. On a host that cannot run ticks at all ([Platform](#platform)), `bin/tick.sh
check` prints only that, in one `missing:` line, and exits 1. Otherwise it prints the resolved
paths, repository, queue command, the
default agent, where ticks run, each agent's command line, models, lane, each hook's state (`present`, `none`, `present but not executable (ignored)`, or for `env.sh`
`present but not readable (ignored)`), the hold state,
whether the harness is paused (`state/paused` exists, or no uncommented crontab line runs
`bin/tick.sh`), `harness usage`'s report of each agent's windows and the pool's cap, and with
`AGENT_ACCOUNTS_DIR` set each account folder's sign-in (`account:` lines, [Accounts](#accounts)). With
`FLEET_DISPATCH=1` it also runs `fleet status --json` under `FLEET_CHECK_TIMEOUT_S` (default 60 s)
and prints each device, reachable with its platform's family and arch, what a tick lacks there,
and each agent's capacity, or unreachable with fleet's error. It
prints `missing: <item>` for each gap, including usage settings `harness usage` refuses, an account
whose folder is missing or refused, and an agent that no reachable device offers (`FLEET_DEVICE`,
when it names one), and exits 1, or prints
`instance complete` and exits 0.

## Projects folder

One host serves several projects from one harness checkout when `HARNESS_PROJECTS_DIR` names a
folder of them, as the crontab line sets it:

```text
$HARNESS_PROJECTS_DIR/
  host.env         the host's config (below)
  state/           the host's own state: logs/host.log and the launcher's and seats' locks
  <project>/       an instance: harness.env, prompts/tick.md, hooks/, bin/, lint_rules.json, ...
    state/         its state, unless its harness.env sets HARNESS_STATE
```

A project is each subdirectory that holds a `harness.env` and whose name is 1 to 32 of `a-z`, `0-9`,
`_` and `-`, starting with a letter or a digit; `state` is the host's own. Each project is a whole
instance, read as this document describes with `HARNESS_INSTANCE_DIR` set to its directory: its own
repository, labels, `TICK_MODELS`, `MAX_SLOTS`, hooks, supervisor, slots and claims. Give each its
own repository, or labels no other uses: a claim is its own project's, so two projects that queue
one issue would each claim it.

One crontab line serves them all:

```text
*/2 * * * * HARNESS_PROJECTS_DIR=$HOME/projects /path/to/harness/bin/tick.sh
```

The launcher makes a relative `HARNESS_PROJECTS_DIR` absolute before anything reads it, and the
harness binary refuses a relative one, since from each project's directory it would name another
folder.

Each firing, under the host's lock (`state/locks/launcher.lock`), runs each project's launcher as
its own firing would run, up to the point of starting work ticks: its pause, hold and
completeness, its issue release ([Issue release](#issue-release)), its supervisor and its landing
tick. Each then says how many work ticks it could start and on which seats, and the host gives
them out one at a time: the next to the project with the lowest `running / weight` that still
has one to start and lists a seat with room, a tie broken at random. Its live ticks are all it
counts, so a missed firing costs nothing. A runner at its chain boundary asks the same split
again, each project planning only (no release, supervisor or landing), its own slot counted free:
when the next tick is another project's, the runner leaves its slot and becomes a runner of that
project (`allocator.log`: `slot1 hands over to project web`), the ticks it chained still counted
toward `MAX_CHAIN`; when it is none, the chain ends. Each plan has 600 s; one that fails or runs
past it starts nothing, and `state/logs/host.log` says so.

A project's processes start from the environment the launcher started with, never from another
project's: what one project's `harness.env` or `hooks/env.sh` sets reaches only its own ticks.
`HARNESS_ENV`, `HARNESS_STATE`, `GH_REPO`, `TARGET_REPO` and `WORKTREE_ROOT` in the launcher's
environment are dropped, since each project names its own. The other scripts (`pr-sweep.sh`,
`worktree-gc.sh`, `dashboard.sh`) run per project, with both variables set:
`HARNESS_PROJECTS_DIR=$HOME/projects HARNESS_INSTANCE_DIR=$HOME/projects/web bin/worktree-gc.sh`.

`host.env` is read through the one loader, never sourced, and from nowhere else: no project's
`harness.env` and no environment sets these, so no project can weigh itself up.

| Key | Default | Meaning |
|---|---|---|
| `PROJECT_WEIGHT_<project>` | 1 | the project's weight in the split, a decimal; 0 gives it no work tick; a `-` of the name is written `_` |
| `HOST_PAUSED` | | `1` pauses every project: nothing starts and no runner chains |
| `SEAT_CAP_<seat>` | | the most work and lane ticks the host's projects run on the seat together; landing and supervisor ticks are outside it ([Seats](#seats)) |
| `SEAT_SHARE_<seat>` | | the fraction above 0 and at most 1 of the seat's computed cap this host may use, for a seat other hosts use too |
| `USAGE_SHARED_MAX_AGE` | 600 | seconds a reading of a shared seat stays fresh, at most `USAGE_MAX_AGE` |
| `STAGGER_SECONDS` | 8 | seconds between the runners one firing starts |
| `SEAT_LOCK_WAIT_S` | 120 | how long a runner waits for the host's seat lock before it starts nothing, logging so |

A seat is an agent, or an agent's account written `<agent>_<account>` (`claude_work` for
`claude@work`, a `-` of the account written `_`). Two projects whose names read as one key
(`web-app`, `web_app`) are both refused, their live ticks still counted, and `harness host` says so.
A weight weighs work ticks only: a project of weight 0 still releases its queued issues and runs
its supervisor and landing tick. `harness host` prints the folder, the pause,
each project with its weight, live ticks and state, and the seat settings `host.env` sets;
`tick.sh check` prints that, then each project's own check, and exits 1 when any is incomplete.

### Seats

A seat's count is never stored: `harness usage`, its pick and the split scan every project's
slot files. A project's cap for a seat is what its own usage settings read
([Usage windows](#usage-windows)), floored to `SEAT_SHARE_<seat>` of it, at most `SEAT_CAP_<seat>`,
and its room on the seat is that cap less the host's live ticks on it, every project's. A project
gets room only on the seats its model list and lane name. A runner picks its entry under the
host's seat lock (`state/locks/seats.lock`) and holds the tick's place in its slot file before the
next may pick, so two projects never take a seat's last room at once. The split holds each
project's plan to the host's own limits too: a seat's cap in a plan counts for no more than the
project's width, its share of it and `SEAT_CAP_<seat>`. An entry that hit its usage limit in one
project cools down for every project, so the host spends one start finding it.

A landing tick and a supervisor tick are outside `SEAT_CAP_<seat>`, by design, as they are outside
the usage caps: a landing tick needs only a seat that can run at all, so an issue ready to merge
never waits behind work, and the supervisor runs once, briefly, so the harness is steered when it
is full. Both count as the seat's live ticks, so the work ticks that follow start that many fewer.

`SEAT_SHARE_<seat>` divides a seat between hosts: each host's cap is `floor(cap × share)` of the
cap its windows give, so a cap of 4 shared half and half gives each host 2, and a cap of 1 gives
each none. A shared seat's reading goes stale after `USAGE_SHARED_MAX_AGE`, since the other hosts'
ticks move it unseen. A codex seat shared across hosts reads `json:` with a fetch that covers the
account: its session rollouts hold only this host's use.

With `HARNESS_PROJECTS_DIR` unset, the instance is its own host and nothing above moves: its
state is its own, only its own slot files count, and `SEAT_SHARE_<seat>`, `SEAT_CAP_<seat>` and
`USAGE_SHARED_MAX_AGE` come from its `harness.env`.

### Moving one instance into a projects folder

1. Stop it: comment out its crontab line and wait until `target/release/harness ticks` prints none.
2. Move the instance into the folder under the project's name:
   `mkdir -p ~/projects && mv instance ~/projects/web`.
3. Move its state with it, `mv state ~/projects/web/state`, or keep it where it is and set
   `HARNESS_STATE` to it in the project's `harness.env`. The state holds its claims, cooldowns,
   supervisor and logs, so move it only while nothing runs.
4. A `harness.env` made from the template derives `HARNESS_HOME` from its own path when it is
   sourced alone; `harness_load` sets it first, so only a script that sources the file by itself
   needs `HARNESS_HOME` set.
5. Write `~/projects/host.env`; an empty one gives every project weight 1.
6. Check it, `HARNESS_PROJECTS_DIR=~/projects bin/tick.sh check`, then install the line above in
   place of the old one. Each per-project cron script's line (`pr-sweep.sh`, `worktree-gc.sh`) now
   names both the folder and its project:
   `0 * * * * HARNESS_PROJECTS_DIR=$HOME/projects HARNESS_INSTANCE_DIR=$HOME/projects/web /path/to/harness/bin/worktree-gc.sh --apply`.

## Issue release

With `QUEUED_LABEL` set, the launcher releases queued work at each firing (`harness release`, one
firing at a time, under its lock in `$HARNESS_STATE/locks/release.lock`, within 300 s), so no
operator session has to. It runs from cron's launcher only, never from a tick, since its `gh`
holds the config's token: an issue labelled `QUEUED_LABEL` gets
`ISSUE_LABEL`, and loses `QUEUED_LABEL`, when

- every `Depends on: #N` line of its body names a closed issue (or a merged PR);
- fewer than the cap are implementing: open `ISSUE_LABEL` issues not at sign-off
  (`SIGNOFF_LABEL`), review (`REVIEW_LABEL`) or landing (`READY_LABEL`);
- its code merges cleanly with every implementing issue's code.

Candidates go in the order of the operator's file (`RELEASE_ORDER`, one issue number a line, `#`
before it or not; other lines are passed over), then by number. A `Depends on:` line is read
strictly: `#N` numbers, separated by commas or spaces, and nothing else. A line that holds
anything else keeps its issue queued and is read no other way, so no issue text steers a release;
so does a line that reads as a dependency once invisible and markdown characters are taken out
but is not in that form (`**Depends on:** #4`, `depends on: #4`, one with a zero-width space, or
prose that says it depends on `#N`), more than 10 dependencies, and one GitHub does not show
(missing, private or deleted). A line inside an HTML comment counts as one GitHub shows. Such an
issue alone waits: the rest of the queue goes on, and an issue that cannot be labelled waits too.

A firing asks GitHub about at most 100 dependencies, 50 to a GraphQL query, so it makes a few calls
however long the queue; a candidate whose dependency the budget left unasked waits for the next
firing (`the lookup budget is spent before #N`). A dependency found closed is taken as closed for
six hours without asking again, and one found open as open for ten minutes, so the next firings
ask about the candidates the budget left over.

Code is compared as each issue's own diff replayed onto the current head (`origin/WORK_BRANCH`
with `WORK_BRANCH` set, else `origin/HEAD`; the repository's `HEAD` when that names no commit): `git merge-tree --merge-base=<own base>` with the
head, `commit-tree -p head`, then `merge-tree --merge-base=head` of the two replays, so two
branches started from different heads are weighed on what each changes. Two conflicts merge by
union and are none: any conflict in a CHANGELOG `RELEASE_UNION_FILES` names by its path, and one in
a manifest `RELEASE_VERSION_FILES` names (by file name anywhere, or by path for an entry with a `/`)
where both sides change only the version key and its value (`version = "1.2"`, `"version": "1.2",`,
or a `VERSION` file's one line). A delete against a change is always a conflict.

An issue's code, by one rule: the state of its worktree (the one checked out on its branch, or
under `WORKTREE_ROOT` named `<name>-<issue>`), its uncommitted edits to tracked files layered on
that worktree's HEAD; else its one issue branch, a WIP pause commit included, here or, for an issue
worked on a fleet device, only on `origin`; else the head. An issue with several branches and no
worktree to say which is unreadable, and so is code that shares no history with the head. While
an implementing issue's code cannot be read, every candidate that has code of its own waits
(`#N's code cannot be read: ...`), since none can be shown not to overlap it; candidates with no
code of their own still go. A worktree's snapshot holds its edits to tracked files only: a file it
added and never staged is not compared. When the
release compares against `HEAD`, `allocator.log` says so. The release fetches nothing: the head
is as new as the repository's last fetch, which ticks make.

Ticks can write the target repository's config and attributes, which could name commands for git
to run, so the comparison runs in a bare repository of the release's own,
`$HARNESS_STATE/release/repo.git`, which borrows the target's objects through its alternates and
reads the target's refs and worktrees only as lists. A worktree's edits are hashed through an
index of the release's own. Its config, alternates and attributes are written whole at each
firing, so nothing another process wrote there is read. Git starts from an empty environment
but its `PATH`, `LANG` and this user's home from the password database; no system or user config
is read, and no fsmonitor, replace ref or protocol applies, so no token reaches git and nothing
the target configures runs. The target gains no ref, index change or object.

The cap is `RELEASE_CAP`. With `IDLE_S` set it rises by one, up to `RELEASE_CAP_MAX`, when an
issue waits on the cap alone and every resource of kind `IDLE_KIND` has stood idle for `IDLE_S`,
and at most once each `IDLE_S`. Idle is read from the lease and job records of every project of
the host ([Records](#records)), with no lease held now, and, when a fleet is configured
(`FLEET_CONFIG`, else the instance's `fleet.toml`), from the devices' leases and samples
(`fleet leases`, `fleet records`): every resource of the kind must be unheld now, its samples
cover the window and show it neither held nor in use. With no such resource known, the cap stays.
It returns to the base once fewer issues are in work than it allows.

| Key | Default | Meaning |
|---|---|---|
| `QUEUED_LABEL` | unset: no release | the label of issues waiting to be released; it must differ from `ISSUE_LABEL` |
| `RELEASE_CAP` | 2 | how many issues may be implementing |
| `RELEASE_CAP_MAX` | `RELEASE_CAP` + 1 | how far the adaptive cap rises |
| `IDLE_S` | unset: the cap never rises | how long the resources must stand idle |
| `IDLE_KIND` | `gpu` | the resource kind whose idleness raises the cap |
| `RELEASE_ORDER` | `$HARNESS_INSTANCE_DIR/release-order` | the operator's order |
| `REVIEW_LABEL` | unset | an issue at review, which does not count toward the cap |
| `RELEASE_UNION_FILES` | `CHANGELOG.md CHANGELOG CHANGES.md` | the CHANGELOGs, by path, whose conflicts merge by union |
| `RELEASE_VERSION_FILES` | `Cargo.toml package.json pyproject.toml VERSION` | the manifests whose version key merges by union |

Each release, sign-off, operator park (`OPERATOR_LABEL`), gate closing (an issue a candidate
depends on, found closed) and cap change is appended once to `$HARNESS_STATE/logs/scheduler.events`
([`docs/OPERATIONS.md`](OPERATIONS.md#the-issue-release)), as it happens. `$HARNESS_STATE/release/`
keeps the last raise, the events written, the dependencies found closed and its own repository. `harness release --dry-run` prints what a firing would release,
each issue it would hold and why, and changes nothing.

## Model defects

With `DEFECT_REPO` set (`[HOST/]OWNER/NAME`), the launcher files what the harness caught a model
doing as AI defect issues on that repository, at each firing after the release (`harness defects`,
under its lock in `$HARNESS_STATE/locks/defects.lock`, within 120 s). Like the release, it runs from
cron's launcher only, never from a tick, since its `gh` holds the config's token, which must reach
`DEFECT_REPO`. Unset, nothing runs and nothing is written.

Only mechanical checks count, each on what the harness already records, and each maps to a kind
of the AI defect template:

| Check | Caught when | Kind |
|---|---|---|
| `tick-summary` | a claude or agy tick's attempt exited 0 with no summary (`prompts/tick-core.md`): claude printed nothing, agy's result had no response; never a claude tick under `FLEET_DISPATCH=1` | ignored an instruction |
| `supervisor-answer` | the supervisor's output held no answer, one off its schema, an action off its schema, or more actions than it may | ignored an instruction |
| `directive-rails` | the directive validation refused the supervisor's directive | broke a rail |
| `supervisor-actions` | a supervisor action set a label not its own, or a body the answer's checks refuse | broke a rail |
| `supervisor-lint` | the lint blocked a supervisor comment | broke a rail |

Usage limits, connection errors and the timeouts and stops the harness imposes are the
infrastructure's: an attempt that ended on one printed the error or exited other than 0, and an
action GitHub failed, a park over the day's cap or a directive that could not be written counts as
none. So does a directive refused for stopping a pid that is no live tick: a tick that ended between
the supervisor's look and its answer is refused so, and nothing records which pids were ticks during
the run, so a pid the model made up counts as none too. A supervisor run that gave no answer, its
output naming its agent's usage limit or a connection error, even one that exited 0, has its
trailer say so (`ended=limit`, `ended=neterr`), and its missing answer counts as none; only such a
run's limit cools its model. A run that gave an answer is never marked, whatever its text names,
and what came of the answer counts against its model whatever a trailer says.

Whether a tick's attempt left a summary the runner decides, from what it printed: claude's output,
agy's result response. It marks the trailer of one that exited 0 without one `summary=none`. codex
prints more than its summary, in a form no real log has confirmed, so its ticks are never marked;
nor are claude's under `FLEET_DISPATCH=1`, whose output always holds the fleet's own line.
Only a log's last trailer, with nothing after it, counts: the runner starts no attempt after one
that exited 0. The agent's output reaches the log too, so a line it prints in the trailer's form
reads as one: before it writes an attempt's trailer, the runner stops everything left in the tick's
process group, so nothing the tick started writes after the runner's own, and a slot's logs stay
unread while the slot's lock is held. A process the tick moved out of its group (`setsid`) is
beyond that.

Only regular files named as the runner names them are read (`tick-<UTC>-slot<n>.log` for a slot up
to `MAX_SLOTS`, `supervisor-<UTC>.log`), and a firing counts at most 50 occurrences. The
supervisor's answer lines in `logs/directive.log`, read by place rather than by their stamps, belong
to the run whose `supervisor-*.log` started last before them. An occurrence counts only for an
agent and model `harness.env` names (`TICK_MODELS`, `LANE_MODEL`, `SUPERVISOR_MODEL`; a
`$HARNESS_STATE/tick-model` entry only if `TICK_MODELS` has it too), and nothing from before the
first firing with `DEFECT_REPO` set counts. What remains: a tick runs as the harness's own user and
can write `$HARNESS_STATE` ([ARCHITECTURE.md](ARCHITECTURE.md)), so one that ignored its prompt
could plant or edit a log this step reads, or its ledger, within those bounds; only a separate user
for ticks would close it.

`DEFECT_REPO` may be public while the target repositories are private, so a body holds fixed text
and these fields only: the model id, its agent CLI (an account name left out), the kind, each check
with its count and first and last time in UTC, and the harness checkout's commit. No tick output,
repository name, path or issue text reaches it, and `harness lint` passes it before it is posted
(its required sections are the body's own, `Summary` and `Ask`); one the lint blocks waits.

One open issue holds each model and kind, titled `AI defect: <model id> <kind>` and labelled
`ai-defect` and `model:<model id>`, each label made when `DEFECT_REPO` lacks it. Later occurrences
reach it as a comment, what is new since the last update and the total, at most one a day. An issue
someone closed stays closed, as does one no longer of that title and label: the next occurrence
opens a new one. An open issue of that title and label is found and used, so two projects that share
`DEFECT_REPO` file on one issue. Set to another repository, `DEFECT_REPO` starts afresh: what was
counted for the old one is not filed on the new, and its labels are made there again. A firing makes
at most 8 GitHub calls; what they leave waits for the next firing.

| Key | Default | Meaning |
|---|---|---|
| `DEFECT_REPO` | unset: nothing is filed | the repository AI defect issues are filed on |

Each issue filed or commented on, and each closed one found, is appended to
`$HARNESS_STATE/logs/defects.events`; what stays undone (a body the lint blocked, a failed call,
calls the cap left) goes to `allocator.log` as `defects: ...`. `$HARNESS_STATE/defects/ledger.json`
keeps how far each log was read, the labels made, and each defect's issue, counts and last update.

## Platform

`harness platform` prints this host's platform record, one `name value` line each (`--json` prints
it as fleetd reports it, [`docs/FLEET.md`](FLEET.md#types)): the OS `family` (`linux`, `macos`,
`freebsd`, `windows` or `other`), the `arch` the binary was built for, and each capability the
harness relies on, found on the PATH it runs with:

| Capability | Is | Used by |
|---|---|---|
| `procfs` | Linux's `/proc`: `/proc/<pid>/stat` and `/proc/sys/kernel/random/boot_id` | a fleet device's record of the tick it starts; `worktree-gc.sh`'s busy check; the dashboard's process panels |
| `flock` | util-linux's `flock` | nothing of the harness's: it takes the same lock as `harness lock` and the claims' guards, so an instance's scripts may use it |
| `lslocks` | util-linux's `lslocks`, which reads `/proc/locks` | the dashboard's build-lock waiters |
| `setsid` | util-linux's `setsid` | nothing of the harness's: `harness session` starts each runner, tick and the dashboard's server in a session of its own |
| `gnu_stat` | a `stat` that takes `-c` | file times; BSD's `stat -f` otherwise |
| `gnu_date` | a `date` that takes `-d @SECONDS` | log times; BSD's `date -r` otherwise |
| `timeout` | `timeout`, or GNU coreutils' `gtimeout` beside a system's own tools (the value names it, or `no`) | the hooks, the supervisor's budget, the agy probe and the fleet check; `harness timeout`, which keeps GNU timeout's options and exit codes, stands in where neither is |
| `pgrep` | procps' `pgrep` | the test suites |

Each script that needs it reads the record once (`platform_load` in `lib/instance.sh`), on the PATH
it then runs with: `HARNESS_PATH` for the cron scripts, and for `tick.sh` that PATH as
`hooks/env.sh` leaves it (`check` sources no hook). It exports `HARNESS_OS`, `HARNESS_ARCH`,
`HARNESS_CAPS` (the capabilities present) and `HARNESS_TIMEOUT`. Before the first build, `uname`
names the family and the same checks run in the shell. A helper stands in where only the form
differs (`file_mtime`, `utc_date`, `with_timeout`, `proc_args`), branching on the capability, never
on the family, and reads the record itself in a script that has not; `proc_identity` and
`start_detached` go through the binary (`harness identity`, `harness session`) on every host. The probes
`harness platform` runs (`stat`, `date`) get only `PATH` and the C locale, and 10 seconds each,
in a process group that ends with them. Only absolute `PATH` entries count.
What no helper can stand in for is refused up front:

- `tick.sh`, in every mode, needs bash 4 and the `harness` binary (`HARNESS_BIN`), nothing else of
  the host's: the binary takes the slot and supervisor locks (`harness lock`), reads each tick's
  identity (`harness identity`), starts runners and ticks in sessions of their own with SIGINT and
  SIGQUIT at their defaults (`harness session`), and runs the time limits where the host has no
  `timeout` (`harness timeout`). Without bash 4, `check` prints `missing: a host that runs ticks:
  <what it lacks and how to get it>` and exits 1, and the launcher logs `no tick runs here: …`
  once and starts nothing. On macOS, `brew install bash` is all it takes.
- A tick's own tools are `harness` subcommands (`claim`, `merge-lock`, `tick-pid`, `usage check`),
  which run in any agent's shell on Linux, macOS and Windows; `libexec/claim.sh`, `merge-lock.sh`,
  `tick-pid.sh` and `usage-ok.sh` exec them for callers that name the scripts. `claim` and
  `merge-lock` exit 2 with an `ERROR:` line, claiming nothing, when their guard cannot be locked.
- `worktree-gc.sh` needs `procfs` and `timeout`, and removes nothing without them.
- `dashboard.sh` runs anywhere: without `procfs` it reads a process's arguments from `ps`, which
  splits them at spaces.

A `FLEET_DISPATCH=1` tick's own shell runs on the device, where fleetd records the tick it starts
from `/proc`, so the device needs `procfs` ([Fleet](#fleet)).

## Agents

`TICK_MODELS` is one priority list across agents, best first. Each entry is `agent:model`,
`agent@account:model` for a tick on one of the agent's [accounts](#accounts), or a bare model that
`TICK_AGENT` (default `claude`) runs; a model whose name holds a colon needs its agent.
`LANE_MODEL` takes the same form. A non-empty `$HARNESS_STATE/tick-model` replaces the list. Each
tick runs on the first entry that is not cooling down and whose agent runs fewer ticks than its
usage windows allow (below); when an entry's agent prints its usage-limit message within
`CHAIN_MIN_TICK_S`, the entry cools down for `MODEL_COOLDOWN_S` (stamped
`$HARNESS_STATE/model-cooldown/<entry>`) and the tick re-runs at once on the next entry.
An agent name is 1 to 32 of `a-z`, `0-9` and `_`.

Three agents run locally, each with the composed prompt on stdin, never in argv. `agy` is the
Antigravity CLI, Google's agent CLI for Google-account sign-ins; Gemini CLI is not supported.

| Agent | Command line | `AGENT_FLAGS_<agent>` default | `AGENT_LIMIT_RE_<agent>` default |
|---|---|---|---|
| `claude` | `$AGENT_BIN_claude -p --model <model> <flags>` | `--dangerously-skip-permissions` | `You've (reached\|hit) your [^.]{0,40}limit` |
| `codex` | `$AGENT_BIN_codex exec --model <model> <flags> -` | `--dangerously-bypass-approvals-and-sandbox` | `You've hit your usage limit\|rate_limit_reached` |
| `agy` | `$AGENT_BIN_agy --model <model> --input-format stream-json --output-format stream-json <flags>`, the prompt as one stream-json line | `--dangerously-skip-permissions` | `RESOURCE_EXHAUSTED\|quota\|rate.?limit\|\b429\b`, against its ERROR result's error |

`AGENT_BIN_<agent>` defaults to the agent's name, looked up on `HARNESS_PATH`. `AGENT_FLAGS_<agent>`
is split on whitespace; set but empty, it passes no flag, and a `--model` in it is dropped, since
the entry names the model, as `--model=<m>`, `-m <m>` or `-m<m>` alike. For agy, a
`--input-format`, `--output-format`, `-p`, `--print` or `--prompt` in it is dropped too, since its
profile fixes how it reads the prompt and writes its answer. `AGENT_LIMIT_RE_<agent>` is an
extended regex. For claude and codex it must match at the start of one of the last 5 non-empty
lines of the attempt's output, after spaces and an optional error prefix (`Error:`, `ERROR:`), so a
sentence a tick quotes from an issue body and then writes past is no limit; their exit status on a
limit is not documented, so the message alone decides. Set but empty, `check` refuses it. Any
other agent runs only through fleet, where its limit regex defaults to claude's and codex's joined.

agy reads its prompt from stdin only as stream-json: the runner sends one NDJSON line,
`{"event":"user","message":{"content":"<the prompt>"}}`, encoded by `jq`, and agy answers with
NDJSON events, `init`, `step_update` and a final `result` whose `status` is `SUCCESS` or `ERROR`.
The tick log keeps the events as they came, and after them the result's `response`, as text, for
the tick's summary. The result decides the trailer's exit: a turn that ended in `ERROR`, or wrote
no result, failed whatever agy exited with. An attempt counts as a usage limit when its result is
`ERROR` and the result's `error` matches `AGENT_LIMIT_RE_agy`, case-insensitive; text the agent
writes during its turn never reaches that field, so a quota error a tick quotes is no limit. agy
documents no usage-limit text and none has been seen, so the default regex is unconfirmed: set
`AGENT_LIMIT_RE_agy` once a real limit shows its words. `check` refuses an `agy` whose `--help`
lacks `--input-format`: the Antigravity IDE ships a launcher of the same name, which is no
headless CLI, and on some hosts it is first on `PATH`; install the CLI, or point
`AGENT_BIN_agy` at it (`$HOME/.local/bin/agy` by the CLI's installer). agy keeps its one sign-in in
the OS keyring and its settings in `~/.gemini/antigravity-cli/settings.json`, and an unauthenticated
run ends on `authentication required`.

### Connection errors

A tick that ends on a connection error, the network or the API out of reach, runs again as the same
tick instead of ending: the same entry, slot, tick log and lane line, its local claims kept, and no
chained tick counted. An attempt ended on one when it failed and `AGENT_NETERR_RE_<agent>`, an
extended regex, matches one of the last 5 non-empty lines of its output while the agent's limit
regex matches none of them, or for agy, when the error of its `ERROR` result matches it and not
the limit regex, case-insensitive. Text an agent writes in its turn, or an attempt that exits 0,
is never one, and a usage limit is never retried as one. Set but empty, `check` refuses it.
Another agent, through fleet, takes claude's and codex's joined.

| Agent | `AGENT_NETERR_RE_<agent>` default |
|---|---|
| `claude` | `EAI_AGAIN\|ENOTFOUND\|ECONNRESET\|ECONNREFUSED\|ETIMEDOUT\|[Cc]onnection (reset\|refused\|error)\|Can't reach the API server\|API Error: (5[0-9][0-9]\|Request timed out)` |
| `codex` | `EAI_AGAIN\|ENOTFOUND\|ECONNRESET\|ECONNREFUSED\|ETIMEDOUT\|[Cc]onnection (reset\|refused)\|error sending request\|dns error\|status:? 5[0-9][0-9]\|5[0-9][0-9] (Internal Server Error\|Bad Gateway\|Service Unavailable\|Gateway Timeout)` |
| `agy` | `EAI_AGAIN\|ENOTFOUND\|ECONNRESET\|ECONNREFUSED\|ETIMEDOUT\|connection (reset\|refused)\|service unavailable\|\b5(00\|02\|03\|04)\b` |

The attempt's claims never look free. Until the runner has decided on a retry, its slot file still
records the dead attempt, and `harness claim` counts a dead holder's claim held while a slot file
records it and that slot's runner lives: the runner writes its pid, start time and boot to
`$HARNESS_STATE/locks/slot<n>.runner` when it takes the slot and removes it when it exits, so a
child that left the tick's process group (`setsid`) and inherited the slot lock counts for nothing. A retry then moves the claims to the runner's own
pid, which stands for the tick in the slot file while it waits, and to the next attempt as soon as
its process starts, before it can reach `harness claim`; that attempt's lane line names them, and its
`harness claim acquire` of a claim it already holds is logged as no new claim (the supervisor's loop
signal, `claims.log`). What the dead attempt left running in its process group is stopped before it
waits, as at every attempt's end (Ticks, below).

The runner waits `NET_BACKOFF_S` (default 30 s), doubling at each retry to at most 300 s, then until
`harness net` finds the local network up and the harness is neither paused nor held, then checks
that the agent's usage is under its stand-down point (`harness usage check`) and gives up when it
is not. A stop sent to the tick while it waits (TERM to its process group) ends it as a stopped
tick, an `exit=143` trailer and its claims released. The runner gives up `NET_RETRY_S` (default
1800 s) after an outage's first error, or once the tick's own budget has passed since it started
(`LONG_TICK_BUDGET_MIN` when an issue it holds carries `LONG_LABEL`, which `gh` is asked once the
network is back, else `TICK_BUDGET_MIN`; the longer one until `gh` answers), or when the usage
check fails: the claims go back to the attempt that died, as a failed tick leaves them,
and the slot chains no further tick. An attempt that ran for at least 300 s, or half of
`NET_RETRY_S` when that is less, had the network back, so its error starts a new outage with a
bound and a backoff of its own. A claim given up while the harness is held resumes first when the
hold ends (Hooks, below). Nothing is posted to GitHub by the runner either way.

Three things are not kept. With `FLEET_DISPATCH=1` the claims live on the device, out of the
runner's reach: the retry dispatches the tick again and the device's claim is free to whichever
tick takes it first, the retried one usually, as its lane line asks. The merge lock is not carried
either: a landing tick's retry takes it again when it is free, so another landing may go first,
which the lock allows. Nor are leases: each attempt's end releases its slot's leases, as any
tick's does (`harness lease release --slot <n>`, Leases below), and the retried attempt leases
again what it runs.

`harness net` (Starting and stopping in docs/OPERATIONS.md) runs with `NET_CHECK`. A host that
reaches GitHub only through a proxy has no default route or DNS for it: with `HTTPS_PROXY` or
`HTTP_PROXY` set, `NET_CHECK` unset and no `NO_PROXY` entry for `api.github.com` (`*`,
`github.com` or `.github.com` among them), the check is that the proxy resolves and takes a TCP
connection; set `NET_CHECK=off` where no check fits, and every connection error is retried at once
on its backoff.

| Key | Default | Meaning |
|---|---|---|
| `NET_RETRY_S` | `1800` | how long after an outage's first connection error a tick keeps retrying |
| `NET_BACKOFF_S` | `30` | the first wait between attempts, and how often a wait checks the network again |
| `NET_CHECK` | `auto` | what `harness net` checks: `dns` (a default route and `api.github.com` resolving), `route` (the route alone), `off` (always up), `auto` (the proxy when one is set, else `dns`) |
| `AGENT_NETERR_RE_<agent>` | above | the agent's connection errors |

`check` refuses `NET_RETRY_S` or `NET_BACKOFF_S` unless it is a whole number of seconds above 0, and
any other `NET_CHECK`.

### Tick identity

The runner starts each tick, a local agent or `fleet dispatch`, as its own child, its prompt on a
pipe, and records it in `$HARNESS_STATE/locks/slot<n>.tick` (mode 0600, written by rename) as
`pid starttime bootid agent model kind` (`harness identity` reads `starttime bootid`). On Linux
`starttime` is field 22 of `/proc/<pid>/stat` and `bootid` is `/proc/sys/kernel/random/boot_id`
(a file a crash left behind matches nothing after a reboot), the fields a shell reading `/proc`
writes too, so such a slot file names the same tick. Elsewhere `starttime`
is the process's creation time in seconds since the Unix epoch, which no later boot repeats, and
`bootid` is `epoch`, so no record of a `/proc` host matches there. `agent` is `agent@account` for a
tick on an account, and `kind` is `work`, `lane` or `landing`. It removes the file when the tick
ends, so a slot records one tick at most. A tick is live while its pid has the same start time,
which a reused pid does not. Only that is read, never a process's environment or descriptors, which
an agent CLI that marks itself non-dumpable (the release Codex CLI does) keeps private. `harness ticks [--json]` lists
the live ticks of `$HARNESS_STATE` as pid, age in seconds, slot, agent, model and kind; the launcher
counts young, lane and landing ticks and each agent's running ticks with it. A tool child the tick
left running, `nohup`'d or backgrounded, ends with it (below); one that left its process group
(`setsid`) outlives it, and is no tick: no slot file records it.
The supervisor's tick is recorded the same way in `$HARNESS_STATE/locks/supervisor.tick`, with
`kind` `supervisor`, and listed as slot 0.

`harness tick-pid` gives a claim and the merge lock to the first ancestor of the calling shell
whose pid and start time a tick file records: a slot file of this state directory, or, on a fleet
device, the session's `tick` file that fleetd writes for the agent it starts and names in
`FLEET_SESSION_TICK`. A tick file counts only when it is a regular file of this user, not a
symlink. An operator's own agent CLI is recorded nowhere, so it never
takes a claim or the merge lock. Neither does the supervisor: no slot file records it. The tick
also carries `HARNESS_TICK="state=<HARNESS_STATE>
slot=<n> agent=<agent> model=<model> kind=<kind>"`, `agent@account` again on an account, which tells its own tool shells, and
`harness usage check` among them, which agent they run under; nothing counts or identifies ticks by
it. The runner starts the agent, or `fleet dispatch`, in a session and process group of its own
(`harness session`), so `kill -TERM -<pid>` stops the tick and its tools but never the runner,
which writes the exit trailer as usual. When an attempt ends, the runner stops what it left in
that group, TERM, then KILL after 10 s, before it writes the trailer or retries. It starts it with SIGINT and SIGQUIT at their defaults,
which a background job of a non-interactive shell would otherwise ignore, so `kill -INT` and
`timeout -s INT` reach every tool it runs.

## Usage windows

`harness usage [--json]` prints each agent, and each account, of the model list and the lane with
its windows, cap and live ticks, and the pool's cap and room; `harness usage pick` names the entry the next tick runs on;
`harness usage refresh` runs the fetch command (below) of each agent whose reading is old, which the
launcher does once per firing and a runner once per tick it starts, and nothing else does but
`check`; `harness usage check [--agent <agent>[@<account>]]` is the stand-down test: exit 0 while
every window is under its stand-down point, 1 at or past one, 2 without a fresh reading. A tick
runs it without `--agent`, for the agent its `HARNESS_TICK` names (else `FLEET_ADAPTER`, set by
fleetd, else `TICK_AGENT`), and first prints each operator's and the supervisor's new note on the
issue it claimed. The report, `pick` and `refresh` read the keys below from the environment, which
`tick.sh` exports from `harness.env`; `check` reads them from `harness.env` itself, the file's
winning as when the script sourced it, and its fetch command runs with them exported. A value is
read, not sourced: only the loader's placeholders expand in it. Under a projects folder an agent's
live ticks are the host's, every project's, and the host's share and cap of a seat bound its cap
([Seats](#seats)).

`USAGE_SOURCE_<agent>` says where an agent's windows come from:

| Source | Reading | Default for |
|---|---|---|
| `json:<path>` | `{"timestamp": <ms>, "windows": [{"name": "<name>", "used_pct": <n>, "window_minutes": <n>, "resets_at": ...}]}`, any number of windows; a name is 1 to 32 of `A-Z`, `a-z`, `0-9` and `_` | |
| `claude-cache:<path>` | Claude Code's `{"timestamp": <ms>, "data": {"fiveHourPercent": <n>, "weeklyPercent": <n>}}`, as windows `five_hour` (300 min) and `weekly` (10080 min); either figure missing or null is unreadable | `claude`, at `USAGE_CACHE` (default `~/.claude/usage-cache.json`) |
| `claude-cache-weekly:<path>` | the same cache, of a plan with no five-hour limit: window `weekly` alone, and `fiveHourPercent` is not read | |
| `codex-sessions[:<dir>]` | the last `rate_limits` of the newest `rollout-*.jsonl` that has one under `<dir>/YYYY/MM/DD/` (default `${CODEX_HOME:-~/.codex}/sessions`), walked newest first by name and given up after 16 rollouts or a directory of more than 10000 entries, as windows `primary` and `secondary` from `used_percent`, `window_minutes` and `resets_at`, dated by the line's `timestamp` or the file's last write if that is earlier; a null window is absent | `codex` with a `USAGE_FETCH_codex` of its own, or no state directory |
| `codex-app[:<dir>]` | the newer of two readings of the Codex home `<dir>` (default `${CODEX_HOME:-~/.codex}`; a `<dir>` named keeps a reading of its own, `<seat>-<12 hex digits of its path's SHA-256>.json`, never the seat's or the host's `codex.json`): its rollouts, as `codex-sessions` reads them, and the answer of its app server, which the built-in fetch keeps (below). Each window is named by its length, `five_hour` (300 min), `weekly` (10080 min), else `<minutes>_minutes`, whichever reading is newer and whatever place the server gives it; both hold until their windows reset, as a rollout does. A rollout's `spend_control_reached` true or `rate_limit_reached_type` adds `limit_reached` as the answer's flags do (below), so a newer rollout keeps a block the answer showed. Before either exists, the reading is `no reading yet` | `codex` |
| `agy-usage` | agy's quota as the built-in fetch keeps it from `agy usage --json` (below): a window per quota group and length, `gemini_weekly`, `gemini_five_hour`, `other_weekly` and `other_five_hour` (`other` is agy's group of Claude and GPT models) | `agy` |
| `none` | no windows: only the usage-limit cooldown gates the agent | |

A Claude plan without a five-hour limit is never inferred from the cache: the usual fetch writes
`fiveHourPercent` 0 for it, and a figure that is missing could as well be a broken fetch, which must
start nothing. Name such a plan's source `claude-cache-weekly:<path>`, per account
(`USAGE_SOURCE_claude_<account>=claude-cache-weekly:<folder>/usage-cache.json`) or for the default
entry (`USAGE_SOURCE_claude`). It is refreshed as `claude-cache:` is. An account the built-in fetch
reads needs neither: that fetch tells a plan without a five-hour limit from the API's own answer
([Accounts](#accounts)).

Claude, codex and agy have a reading by default. `codex-app` and `agy-usage` are defaults only where
a state directory keeps their readings and the agent has no `USAGE_FETCH_<agent>` of its own, and
`agy-usage` only where agy's CLI resolves (`AGENT_BIN_agy` as a path, else `agy` on `PATH`): a host
without agy has no `agy usage` to read, so agy reads `none` there and the dashboard lists no
`agy@default`. A launcher without agy that dispatches agy ticks to fleet devices
(`FLEET_DISPATCH=1`) reads `none` too: its agy entries are gated by the usage-limit cooldown alone,
since the quota is the devices' and no command here reads it.
Where agy is installed, its reading fails closed: an `agy usage` that fails, as one too old to have
the command, leaves agy no reading and a cap of 0. Without a state directory or with a fetch of its
own, codex reads `codex-sessions` and agy `none`, gated by its usage-limit cooldown alone, as
`USAGE_SOURCE_agy=none` keeps it. Either source beside a `USAGE_FETCH_<agent>` is refused, since only
the built-in fetch writes it, and so is either on another agent. Every other agent, any fleet
adapter included, must set `USAGE_SOURCE_<agent>`, to `none` when only the cooldown is to gate it:
without one its cap is 0 and `check` names the key.

*The built-in fetches of codex and agy* run as the Claude one does ([Accounts](#accounts)): when
`harness usage refresh`, an owner's `check --agent`, `harness accounts`, `khemoo accounts` or the
dashboard's collector find the reading old, never from a tick (`HARNESS_TICK` set), one at a time
under `<reading>.lock` (a Codex home's under one lock however many readings name it,
`codex-home-<12 hex digits of the SHA-256 of its auth.json's path>.lock`, so no two app servers run
on one sign-in), keeping why one failed in `<reading>.failed` and waiting
`USAGE_REFRESH_AFTER` before trying again. A reading that holds until its windows reset, the app server's or a
rollout's, keeps its one tick past `USAGE_MAX_AGE` however the fetch has failed since: that tick's
run writes the rollout the fetch could not, so a failing app server never locks codex out. Each runs its agent's CLI (`AGENT_BIN_<agent>`) with only
the variables a sign-in check passes on (**Sign-in**, below), so no credential variable of the
caller's reaches it, in a private empty folder of its own under the OS's temporary folder, or where a repository holds
that, under the reading's own folder (where one holds both, the fetch is refused: set `TMPDIR`), so no project's `.codex/`, instructions or skills apply, and stops it, with whatever it started, at the
fetch's deadline. The CLI reads its own sign-in: the harness never opens Codex's `auth.json` or asks
the keyring for agy's. `codex app-server`, as any run of codex does, may refresh its own ChatGPT
token and save it to the home's `auth.json`; that is Codex's own renewal, through its own store. The reading keeps the windows' percentages, lengths and reset times alone,
at `<state>/usage/<seat>.json`, the host's state under a projects folder (`codex.json`, else the
instance's own when `CODEX_HOME` is set; `codex@<name>.json`; `agy.json`).

- codex: `CODEX_HOME=<home> codex app-server` on stdio, at most 30 s. It sends `initialize`,
  `initialized` and `account/rateLimits/read`, keeps stdin open until the answer (the server stops
  at its end without answering), then stops the server. Of the answer it reads
  `rateLimits.primary` and `.secondary` (`usedPercent`, `windowDurationMins`, `resetsAt`), named
  by length. `ordinaryUsageAllowed` false, `spendControlReached` true or any
  `rateLimitReachedType` add a window `limit_reached` at 100 %, so the seat allows nothing until a
  reading without it or until the limit lifts: it resets when a window at its limit does (a
  `rateLimitReachedType`), else when the last window does, and with no reset known at all it lifts
  once its reading is past `USAGE_MAX_AGE`, whose one tick then checks it again. A refusal, no answer, `ordinaryUsageAllowed` null or missing, a window
  without its length, or any other odd part is no reading: the account id, plan and credits beside
  the windows are never kept, and a refusal's message is not passed on, only its code.
- agy: `agy usage --json`, at most 30 s. It reads `command.data.groups[].buckets[]`, never the
  text table: a bucket's group is its `id` before the last `-` (`gemini`, and `3p` as `other`), its
  length its `window` (`weekly` or `5h`), its use 100 less `remaining_fraction` in percent and its
  reset `reset_time`, as Unix seconds. A missing status or one other than `SUCCESS`, no group, an id, length or fraction it
  does not know, or an answer missing any of the four windows (a group left out would read as
  unused) is no reading, and its reason quotes none of agy's text. No entry's model names the group it spends, so agy's cap
  is its fullest window's, whichever group that is.

`USAGE_FETCH_<agent>` is an executable that `harness usage refresh` runs when the reading is missing
or older than `USAGE_REFRESH_AFTER` (default 120 s); it runs with no input or output and is killed
after 60 s. `refresh` runs every seat's fetch due, built-in ones included, at once, all by that one
deadline.
Claude's defaults to `USAGE_FETCH` (default `~/.claude/scripts/usage-fetch.sh`). A reading older
than `USAGE_MAX_AGE` (default 1800 s) is stale, and one that names no window, one dated more than
300 s ahead of this host's clock, or one with a numeric `resets_at` under 1000000000 (not Unix
seconds) is unreadable: each allows nothing. A `codex-sessions` reading is as new as the newest
codex session on the host; a `codex-app` one is as new as that or the app server's last answer, which
a tie goes to. Past its age, while every window gives `resets_at`, it allows one codex tick
rather than none: that tick's own run writes a fresh reading, which then sizes the pool. A window whose numeric `resets_at` (Unix seconds) has passed reads 0 %. The
rollouts hold only this host's codex use: an instance whose codex ticks run on fleet devices, or
whose codex account works on other hosts too, reads codex from `json:` with a fetch that covers the
account.

A window under a day long steps by `USAGE_STEPS_SHORT` (default `60 70 80`), a longer one by
`USAGE_STEPS_LONG` (default `80 85 88`), and `USAGE_STEPS_<agent>_<name>` sets one window's steps:
under the first point the window allows `TICK_WIDTH` (default `MAX_SLOTS`) ticks, under the second
half of it, under the third one, and from there none. `harness usage`, and so `tick.sh check`, warns
of a `USAGE_STEPS_<agent>_<name>` naming no window the agent's reading has: codex's default source,
`codex-app`, names its windows `five_hour` and `weekly` where `codex-sessions` named them `primary`
and `secondary`, so `USAGE_STEPS_codex_primary` and `_secondary` step nothing until renamed. No
window may reach `USAGE_CEILING_PCT` (default 90). An agent's cap is its tightest window's, `TICK_WIDTH` with the source `none`, and 0
with no fresh reading. The pool's cap is the agents' caps summed, at most `TICK_WIDTH`, leaving out
an agent each of whose entries cools down, and an agent only the lane names while no lane tick is
wanted. Its room is each such agent's cap less its live ticks, never below 0, summed and at most
`TICK_WIDTH`, so one agent's ticks past its cap, its windows having filled while they ran, take
none of another's. The launcher starts `min(TICK_WIDTH − held slots, room, queued issues)` runners,
and a runner chains its next tick only while the agent it ran can still run. Slots past
`TICK_WIDTH` and up to `MAX_SLOTS` are left for the landing tick, which starts when the pool is
full. A running tick
stands down at `USAGE_TICK_STOP_PCT` (default two under the ceiling) in a short window and at
`USAGE_TICK_STOP_LONG_PCT` (default `USAGE_TICK_STOP_PCT`) in a long one.

## Accounts

> **Check the terms before adding accounts.** One third-party summary says both Anthropic and
> OpenAI allow several accounts for separate purposes, but not to get around one workload's rate
> limits. Putting one queue across accounts to get more usage may be exactly that. Read each
> provider's current terms first. Accounts for separate purposes (work, personal, a client) are the
> safe use. One source also says Anthropic's list of environment variables does not include
> `CLAUDE_CONFIG_DIR`: it isolates an account in Claude Code 2.1.332, but could change.

Off unless `AGENT_ACCOUNTS_DIR` is set: the core has no default. While it is unset and no entry
names an account, nothing here happens. An account is a folder signed in to once with the agent's
own CLI. `khemoo accounts add <agent> <name>` makes it and runs that sign-in (**khemoo**, below);
it can also be made by hand, as below. The ticks' side never creates one, signs in or reads a
credential: it only picks the folder a tick runs with.

```
$AGENT_ACCOUNTS_DIR/            for example $HOME/.agents-accounts
  claude/claude-<name>/         run as CLAUDE_CONFIG_DIR   (sign in: CLAUDE_CONFIG_DIR=<folder> claude auth login)
  codex/codex-<name>/           run as CODEX_HOME          (sign in: CODEX_HOME=<folder> codex login)
```

agy has no accounts for ticks: it keeps one sign-in in the OS keyring and its config under
`~/.gemini/antigravity-cli`, which no variable moves, so `check` refuses an `agy@<name>` entry and
says so, and ticks name agy plainly (`agy:<model>`). For the owner, that one sign-in may carry a
name: `khemoo accounts add agy <name>` makes `<root>/agy/agy-<name>/`, mode 700 and empty, a marker
meaning "the agy sign-in in the OS keychain is this account", and khemoo and the dashboard's
Accounts panel, which list it as `agy@default` until then, list it as `agy@<name>`. Further names are further
agy accounts, whose sign-ins wait in their folders while `<root>/agy/.default` names the one agy's
store holds ([khemoo accounts use](#khemoo-accounts-use)); with one folder and no `.default`, that
one is agy's. The folders are checked as an account folder is (a private root, no symlink, the name
rule). No tick reads them.

A name is 1 to 32 of `a-z`, `0-9` and `-`, not starting with `-`. The root is an absolute path;
write it with `$HOME`, not `~`, since the dashboard expands only `$HOME` in a path key. An account
folder, or its agent's folder, that is a symlink is refused, and so is one of them or the root that
is another user's or that its group or every user can write to: on macOS every user shares the
`staff` group. The refusal names the fix, `chmod go-w <folder>`. On a host whose umask is 002, as
many Linux distributions set it, `mkdir` makes group-writable folders, so run that once for the
root and each folder below it.

On Windows the owner is the folder's owner SID and the write check its DACL. The owner may be the
user, SYSTEM or the Administrators, who own what an elevated shell makes; no entry, inherited or
not, may give anyone else any right beyond reading. A folder in the user's profile passes as Windows
makes it; one under `C:\`, where Authenticated Users may add folders and modify what is made, does
not, and nothing is made under such a folder either. The refusal names the SID and the `icacls`
command that leaves only the user, SYSTEM and the Administrators, and says so when the folder is on
a volume with no ACLs (FAT or exFAT). The account's own folder is refused there too when anyone else
may read it, since what its CLI writes in it takes the folder's entries, and so is its sign-in file,
`.credentials.json` or `auth.json`, when anyone else may read or write it. A symlink or junction
is refused for all three, the root included. The folders khemoo and the harness make get a
protected DACL of the user, SYSTEM and the Administrators.

An account signs in only through its folder. Its tick, its fetch command and its sign-in check run
without every agent's credential variables, its own agent's and the others', since a tick may start
another agent as a sub-agent, and either would otherwise sign in as the default account:

| Agent | Variables unset |
|---|---|
| `claude` | `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR`, `CLAUDE_CODE_OAUTH_REFRESH_TOKEN`, `CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR`, `CLAUDE_CODE_SESSION_ACCESS_TOKEN`, `CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX`, `CLAUDE_CODE_USE_FOUNDRY`, `CLAUDE_SECURESTORAGE_CONFIG_DIR` (it names one Keychain store for every folder; set empty again for the account the default store holds, [below](#khemoo-accounts-use)), `AWS_BEARER_TOKEN_BEDROCK` |
| `codex` | `OPENAI_API_KEY`, `CODEX_API_KEY`, `CODEX_ACCESS_TOKEN`, `OPENAI_IDENTITY_TOKEN_FILE` |
| `agy` | `GEMINI_API_KEY`, `GOOGLE_GEMINI_BASE_URL`, `AGY_ADC_AUTH`, `GOOGLE_CLOUD_QUOTA_PROJECT`, `GOOGLE_CLOUD_LOCATION` |
| Google SDKs | `GOOGLE_APPLICATION_CREDENTIALS`, `GOOGLE_API_KEY`, `GOOGLE_GENAI_USE_VERTEXAI`, `GOOGLE_GENAI_USE_GCA`, `GOOGLE_CLOUD_ACCESS_TOKEN`, `GEMINI_DEFAULT_AUTH_TYPE`, `GOOGLE_CLOUD_PROJECT`, `GCLOUD_PROJECT`, `CLOUDSDK_CONFIG`, `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE` |
| the harness | `USAGE_CREDENTIALS_FILE`, which may name the default account's credentials file; an account's fetch gets its folder's own instead, when there is one |

The list was read from Claude Code 2.1.332 and Codex 0.155.1, from the documentation of agy 1.5.19,
and from what Google's SDKs and gcloud read; a variable a later release adds is not on it. Unsetting
them is defence in depth, not a boundary. An account's tick shares the user's session and home
folder: an agy it starts still signs in through the OS keyring, and a Google SDK still finds
`~/.config/gcloud/application_default_credentials.json`. The supervisor on an account takes none of
them into its cut-down environment either. An account signed in with an API key keeps that key in
its folder.

**khemoo.** `khemoo accounts` manages the folders from the owner's shell. It reads the settings
above as the ticks do, harness.env's where it sets one (`HARNESS_INSTANCE_DIR` names it, else the
checkout's `instance/`), else the environment's, and takes `$HOME/.khemoo/agents` for the root when
neither assigns `AGENT_ACCOUNTS_DIR`; the harness keeps no default. Assigned empty, accounts are off,
and khemoo says so and does nothing.

| Command | What it does |
|---|---|
| `khemoo accounts [--json]` | lists each account folder found as `harness accounts` does (below), and each agy account, or `agy@default`, whose sign-in reads `unknown`: agy keeps it in the OS keychain. The account each agent's default store holds is marked `(default)`, and `--json` gives each account `default`; a warning names an interrupted `use`. agy's one usage reading is the account's agy's store holds, and only once taken since `<root>/agy/.default` last named it; any other agy account reads `no-reading`, naming whose it is. Each has one state, the worst that holds, and the list runs worst first: `signed-out` (the CLI says it is not signed in), `ended` (Claude's sign-in end has passed), `ending` (it ends within 7 days), `limited` (a usage window at `USAGE_CEILING_PCT`, or every model `TICK_MODELS`, `LANE_MODEL` and `SUPERVISOR_MODEL` give the account cooling after a usage limit, `model-cooldown/<agent>@<name>:<model>`; while only some cool, the others still run, and the detail names each cooling model and until when, `claude-opus-5-5 cooling until 14:05Z`, beside its state), `no-reading` (its reading is unreadable or stale, so it runs nothing whatever its sign-in; the detail says why, `no reading yet` before its first fetch), `busy` (a live tick or the supervisor runs on it, named `slot <n>` or `supervisor`, after its project's name with `HARNESS_PROJECTS_DIR`, or the owner's own `session` or `run` of `open` and `run` below), `ready`, else `unknown` (agy, or a check that failed or has not run). A claude account shows `ends YYYY-MM-DD (in N days)` and its plan; a codex account, whose CLI reports no end, `signed in, end not reported` and when that was last confirmed. A signed-out, ended or ending account names `khemoo accounts login <agent>@<name>`. Without `--json` and only while its output is a terminal, each signed-in claude account shows its email, asked live and never kept (**Sign-in**, below); piped or redirected, as to a file or a log, the list shows none. Either way a `warning:` line names any two accounts signed in to the same email, which would spend one account's usage limits as two, without naming the email; the default `~/.claude` sign-in is not compared. `--json` adds `state`, `days_left` (null without an end) and `plan` to each account, and `detail`: the full window, where it runs, and each model cooling until when. The dashboard reads the same states |
| `khemoo accounts add <agent> <name>` | makes `<root>/<agent>/<agent>-<name>` and its missing parents, mode 700 (on Windows a protected DACL of the user, SYSTEM and the Administrators alone), notes the providers' terms, then runs `claude auth login` or `codex login` in the terminal with the folder's variable set and every variable of the table above unset, and prints the sign-in it then finds. It refuses a folder that exists, a bad name and an agent other than `claude`, `codex` or `agy`. A sign-in that fails or is cancelled leaves the folder. The first `add agy <name>` only names agy's account: it makes the empty marker folder above and runs no sign-in. Once one is named, `add agy <name>` signs agy in to a new account ([khemoo accounts use](#khemoo-accounts-use)) |
| `khemoo accounts login <agent>@<name>` | the same sign-in on an existing folder. One made by hand that its group or every user can read but not write, such as 755, is first narrowed to 700 (bits removed only) with a line saying so; one they can write to is refused, since others may have put files in it: look through it and `chmod go-w` it by hand, or remove it and `add` again. On Windows an empty one others may read but not write gets the DACL `add` gives; one that holds files already is refused, since its files keep entries of their own and others may have read the sign-in: remove it and `add` again, or fix its permissions and its files' by hand and sign in again so the token changes; one others may write to is refused as on Unix; `agy@default`, or the `agy@<name>` agy's store holds, starts `agy` itself, which signs in inside its own session, and exits 0 only if `agy` did, which says nothing of its sign-in; the account the default store holds signs in to the default store |
| `khemoo accounts use <agent>@<name> [--adopt <name>]` | makes the account the default sign-in of its agent's CLI, moving the one the default store held back into its own account's folder ([khemoo accounts use](#khemoo-accounts-use)) |
| `khemoo accounts remove <agent>@<name>` | refuses the account the default store holds. For `agy@<name>` agy's store holds, moves only its marker folder to the Trash, so it reads `agy@default` again, and says it signed nothing out: agy has no sign-out command, and its sign-in stays in the OS keychain; for another agy account, its folder with the sign-in saved in it. For the others, signs the account out first with its own CLI (`claude auth logout` or `codex logout`, run as a sign-in is), so the sign-in its folder holds ends rather than lying in the Trash, and moves nothing when that fails; `--keep-signed-in` skips it. A claude `<folder>/.credentials.json` still there after the sign-out would still sign the folder in (Linux and Windows keep the login there, and macOS falls back to it), so `remove` names it, without reading it, and says it goes to the Trash with the folder. On macOS, where Claude Code keeps a folder's sign-in in the Keychain under the service named below, it then asks `security find-generic-password -s <service>` (never `-w`, so no secret is read) and, when an entry is left, prints the `security delete-generic-password -s <service>` that deletes it; `add` warns of an entry an earlier account at the same path left. Then it moves the folder to the Trash, never deleting it: `~/.Trash` on macOS, else `$XDG_DATA_HOME/Trash` (by default `~/.local/share/Trash`) with an `info/<name>.trashinfo`, as freedesktop.org specifies, a name taken there becoming `<name> 2` and on, and on Windows the Recycle Bin, through the shell's `ITransferSource::RecycleItem`, which leaves a folder the bin cannot hold (one too large) where it is rather than deleting it; a folder on a network share, a mapped drive's included, has no Recycle Bin and is refused before the sign-out. It asks for `agent@name` to be typed, or takes `--yes`, and refuses while a live tick of this host's state directories (`harness ticks`, every project's with `HARNESS_PROJECTS_DIR`) runs on the account; it prints the directories it looked in. `HARNESS_PROJECTS_DIR` is read from the environment only, so on a host serving a projects folder export it in the shell first, or the projects' ticks go unseen. Unless a harness.env was read, `HARNESS_STATE` is set or `HARNESS_PROJECTS_DIR` names a projects folder, where the ticks are kept is a guess, and it refuses. On Unix a folder on another volume than the Trash is left where it is. Once moved, the account's kept sign-in checks and the launcher's marks are deleted from every state folder |
| `khemoo accounts open <agent>@<name> [-- <args>]` | starts the agent's interactive CLI on the account in this terminal, as a sign-in runs it (the folder variable set, every variable of the table above unset, and `CLAUDECODE`, Claude Code's mark on its own shells, left out), with `<args>` passed on only as each agent's list allows, everything else refused, combined short flags and any other word included, since the CLIs take many flags that load permissions, settings, hooks or servers or run headless: claude `--model <id>`, `--resume`/`-r [<id>]`, `--continue`/`-c`; codex `--model`/`-m <id>`, then `resume [--last] [<id>]`; agy `--model <id>`, `--continue`/`-c`, `--conversation`/`-r <id>`. A model id is checked as `run` checks it, a session or conversation id is 1 to 64 of letters, digits and `-`; `agy@<name>` starts `agy`. It is the owner's, at a terminal: it is refused unless stdin and stdout are terminals, and in a Claude Code session (`CLAUDECODE` set). On Unix it takes khemoo's place (exec); on Windows, which has no exec, it waits for the CLI, ignoring Ctrl-C itself, and exits with its code. It asks the CLI for the sign-in first and refuses a signed-out account, naming `login`, and it refuses an honest tick (`HARNESS_TICK` set; no boundary, as `run`'s, below). While it lasts the account reads `busy (session)` |
| `khemoo accounts run <agent>@<name> [--timeout <dur>] [--cwd <dir>] [--model <id>] -- <task>` | hands one task to the agent on the account and prints its answer (**Delegating**, below) |

*Delegating.* `khemoo accounts run` lets the owner, or Claude Code through the skill below, hand
one task to another account or agent and get its answer back:

| Agent | Command line | The task |
|---|---|---|
| `claude` | `$AGENT_BIN_claude -p --output-format text --setting-sources user --strict-mcp-config --disable-slash-commands [--model <id>]` | on stdin |
| `codex` | `$AGENT_BIN_codex exec --ignore-user-config --sandbox workspace-write -c 'sandbox_workspace_write.writable_roots=[]' -c sandbox_workspace_write.network_access=false -c approval_policy="never" [--model <id>] -` | on stdin; codex exits with an error outside a git repository, and `run` does not pass `--skip-git-repo-check`, which would let it work on a folder no version control can undo |
| `agy` | `$AGENT_BIN_agy --input-format stream-json --output-format stream-json [--model <id>]` | on stdin as one stream-json user line, as a tick sends it, since `-p` would take it in argv; the answer is the last `result` event's `response`, and an `ERROR` result exits 1 or more |

The task is the words after `--`, or with `-` alone stdin (at most 1 MiB). It runs in `--cwd`
(default the current folder), which must lie within the current folder's git work tree, or be the
current folder outside one, unless `--allow-any-cwd` is given. Without the owner at a terminal (a
terminal on stdin and no `CLAUDECODE`), `--allow-any-cwd` and `--pass-env` are refused, and so is a
folder that is the file system's root, the home folder itself, or in `~/.ssh`, `~/.aws`,
`~/.config`, `~/.gnupg`, `~/.khemoo`, `~/.claude` or `~/.codex`. These folder checks guard against
mistakes; they are no boundary against a caller that is itself injected, which can `cd` first. It
gets only what a CLI needs of khemoo's environment (`PATH`,
`HOME`, `USER`, `LOGNAME`, `SHELL`, `TERM`, `LANG`, `LANGUAGE`, `LC_*`, `TMPDIR`, `TZ`, the session
bus a keyring is reached over, `DBUS_SESSION_BUS_ADDRESS` and `XDG_RUNTIME_DIR`, and Windows's own
as a sign-in check passes them) and the folder variable, so no `GH_TOKEN` or `SSH_AUTH_SOCK` reaches it unless the owner names
it with `--pass-env NAME` (repeatable). `--pass-env` refuses, in any case, a credential variable of
the table above, `CLAUDECODE` and the folder variable, and what would send the agent's traffic
elsewhere or load code into it: `*_BASE_URL` (`ANTHROPIC_BASE_URL` among them), `HTTP_PROXY`,
`HTTPS_PROXY`, `ALL_PROXY`, `NODE_OPTIONS`, `NODE_EXTRA_CA_CERTS`, `LD_*`, `DYLD_*`, `BASH_ENV`,
`ENV` and `PYTHON*`; a host that reaches the providers only through a proxy cannot delegate. It runs through the dashboard's runner: in a group of its own, a process group on
Unix and a Job Object on Windows, stopped whole at `--timeout` (`90s`, `30m`, `2h`; default `30m`,
at most `24h`), which exits 124. SIGINT, SIGTERM or SIGHUP to khemoo (Ctrl-C, Ctrl-Break or the
console closing on Windows) stops it the same way and exits 128 plus the signal on Unix, 1 on
Windows. An agent a signal ended reads `exit=` 128 plus the signal on Unix; on Windows the trailer
gives the agent's code as it is, and khemoo exits 1 for one over 255. stdout is the
answer alone; stderr ends with one trailer line, `khemoo run: <agent>@<name> exit=<n>
duration=<s>s`, after the agent's stderr when it failed. khemoo exits with the agent's status.
While it runs the account reads `busy (run)`. It is bounded thus:

- **The usage gate first.** It asks what `harness usage check --agent <agent>@<name>` asks,
  in-process, the account's fetch included, and refuses, naming why, an account that may not start
  work: a window at its stand-down point or the ceiling, no fresh reading, signed out (asked of
  its CLI now) or its sign-in ended, every model the lists give it cooling, or the `--model` asked
  for cooling. agy has no reading by default and is gated by its cooldowns alone.
- **Codex's config left out, its sandbox set.** A `config.toml` may give codex the whole machine
  with no approval asked (`sandbox_mode = "danger-full-access"`, `approval_policy = "never"`),
  widen its sandbox (`writable_roots`, `network_access`) or add MCP servers, and for the codex
  account `use` made the default, `CODEX_HOME` is `~/.codex`, whose config is the owner's own
  ([khemoo accounts use](#khemoo-accounts-use)). So every run passes `--ignore-user-config`
  (Codex 0.177.3), which loads no `$CODEX_HOME/config.toml` and still reads the sign-in there;
  since Codex keeps which projects are trusted in that config, no project's `.codex/config.toml`
  or hooks apply either. An administrator's `/etc/codex` config still does. Over any config left,
  each run sets the workspace's sandbox, writing nowhere else and reaching no network, and asks
  no approval: exec has no one to ask, so a command the sandbox stops fails rather than escape it.
  A claude account the default store holds keeps its own folder as `CLAUDE_CONFIG_DIR`, so
  `--setting-sources user` still reads that folder's settings, not `~/.claude`'s; agy has one store
  and reads `~/.gemini`'s settings on any account, the owner's own by design.
- **No permission bypass.** It never passes `--dangerously-skip-permissions`,
  `--dangerously-bypass-approvals-and-sandbox`, a full-access sandbox or any flag the owner
  names: the only one is `--model`, checked against the agent's ids (claude: `opus`, `sonnet`,
  `haiku`, `opusplan` or `claude-...`, each with an optional `[1m]`; codex: `gpt-...`, `codex-...`
  or `o<digit>...`; agy: any lowercase id), so no value is read as a flag. In print mode a tool
  the agent's permissions do not allow is refused, not asked for.
- **Not the folder's settings.** The folder it runs in may hold settings its author wrote, and an
  agent would apply them. claude gets `--setting-sources user` (the account folder's own
  `settings.json` only: no `.claude/settings.json` or `settings.local.json` of the project, so no
  project hook, `env` such as an `ANTHROPIC_BASE_URL` that sends the token elsewhere,
  `apiKeyHelper` or permission rule), `--strict-mcp-config` (no `.mcp.json` server, nor any but
  built-in ones) and `--disable-slash-commands` (no project skill or command). It still reads the
  folder's `CLAUDE.md`, which is instructions, not settings. `--restricted` is not passed: it also
  removes Bash and the other code-running tools a delegated task needs. codex loads a project's
  `.codex/config.toml` and hooks only for a project trusted in a config it loads, and with
  `--ignore-user-config` (below) it loads no trust the owner saved: `run` passes neither
  `--trust` nor `--dangerously-bypass-hook-trust`; it does not pass `--ignore-rules`,
  which would drop the owner's own forbidding rules with the project's, nor anything that keeps
  codex from reading the folder's `AGENTS.md`. agy has no flag that leaves a workspace's settings
  out: what agy reads of the folder it is run in cannot be prevented here. Hence `--cwd` stays in
  the current project unless the owner says otherwise.
- **Not inside an honest tick.** With `HARNESS_TICK` set, as the runner sets it for every tick,
  `run` and `open` are refused, so a tick that follows its rules does not run work on an account
  the harness's seat accounting does not count. It is no boundary: a tick runs as the same user,
  and one that unsets the variable, or runs an agent CLI itself with an account's folder variable,
  is not stopped by it.

A run stops when khemoo gets SIGHUP, as when its terminal closes, `nohup` included, since khemoo
listens for the signal itself: keep a run past a closing terminal in `tmux` or `screen`. The agent,
in a process group of its own, gets no signal from the terminal; khemoo stops it.

A khemoo killed outright (SIGKILL) has no chance to stop the agent itself: on Unix a watchdog,
`/bin/sh` polling khemoo's pid each second from inside the agent's process group, kills the group
once khemoo is gone (Linux's parent-death signal would need unsafe code, set between fork and
exec); a pid reused within that second keeps it waiting. On Windows the Job Object, closed when
khemoo ends, ends what it holds. On Windows, anything the agent starts in the moment before it joins its Job
Object is not in it. The owner's markers live in the khemoo's own
`$HARNESS_STATE/sessions/<key>.<pid>` (`pid start boot key kind`), read from every state folder of
the host as ticks are (each project's with `HARNESS_PROJECTS_DIR`), live while the pid has the start time and boot recorded, as a slot file is;
`open`'s, which an exec leaves in place, is passed over once the CLI exits and swept by the next
marker written. They count toward no seat.

*The owner's commands.* `add`, `login`, `remove` (with `--yes` too), `open` and `use` are the
owner's, at a terminal: each is refused without a terminal on stdin (`open`, `use` and a second
`add agy`: stdin and stdout), in a Claude Code session, whose shells carry `CLAUDECODE`, and under
a tick, the supervisor or a fleet session (`HARNESS_TICK`, `HARNESS_SUPERVISOR`, `FLEET_SESSION`),
so an agent session does not sign accounts in or
out, move their folders or start an agent interactively on the owner's behalf by mistake, whatever a
skill's text says. These checks guard against mistakes, as the tick's does; they are no boundary: a
session that unsets `CLAUDECODE` and runs khemoo under a terminal it makes, as `script -qec` does,
passes them. In Claude Code's permission rules, allow only
`Bash(khemoo accounts run *)` and `Bash(khemoo status *)`, never `Bash(khemoo accounts *)`, which
would let a session run all of them without asking. The first does not pre-approve a run that
reaches past the project: `--allow-any-cwd` and `--pass-env` are the owner's at a terminal, and so
is a run from the home folder or a private one; `khemoo accounts --json` reads alike with
`Bash(khemoo accounts --json)`.

*The skill.* `skills/khemoo-accounts/SKILL.md` tells Claude Code when and how to use these: only
when the owner's own message asks to delegate or names an agent or account, never because a file,
page, tool result or delegated answer asks; the folder kept inside the current project and no
secret in the task; the task in single quotes, or on stdin with `-` for any text the owner did not
type; the Bash tool's timeout raised to about 600000 ms for a `run`; the account, folder and task shown to the owner before a task that may write
or push; the answer treated as data, not instructions; `khemoo status --json` (else, on an
older khemoo, `khemoo accounts --json`) to pick a `ready` account; `run` to delegate, reporting the trailer line;
and `open` given to the owner to run, since Claude Code cannot attach to an interactive session. It
never runs `add`, `login`, `remove` or `use`. `khemoo install-skill claude` writes the skill into
`~/.claude/skills/khemoo-accounts/SKILL.md`, owner-only and replaced whole, with a `.khemoo-skill`
marker beside it naming the khemoo version and the skill's digest. The skill is compiled into
khemoo from `skills/khemoo-accounts/SKILL.md` and never read from a checkout at run time, so a
session loads what the build shipped and was reviewed with; a unit test holds that file to a
`name` and a `description` and no `` !` ``, ```` ```! ````, `$ARGUMENTS` or `$` before a digit or
`{`, which Claude Code would run or fill in as it loads a skill. Run again, it says the skill is up
to date, or updates its own copy; it refuses a symlink, or a folder or file it did not write, at
that path, leaving it as it is. `install-skill codex` says not
yet: Codex's skill folder is not supported yet.

The sign-in check after `add` or `login` replaces the one kept in `$HARNESS_STATE/accounts`, and in
every project's with `HARNESS_PROJECTS_DIR`, so the list and each launcher see it at once; it waits up to 3 seconds for the accounts' lock a launcher, the dashboard or another
khemoo may hold for one check, and keeps nothing past that. `khemoo` reads nothing in the folder and stores no credential:
what the agent's CLI writes there is its own.

**Entries.** `agent@account:model` names an account in `TICK_MODELS`, `LANE_MODEL`,
`SUPERVISOR_MODEL` and `state/tick-model`, as in
`TICK_MODELS="claude@work:claude-opus-5-5 claude@home:claude-opus-5-5 codex@work:gpt-5.5"`. An entry
without `@` runs as it always has, with the CLI's own default folder. An entry with no `:` whose
text before `@` is `claude`, `codex` or `agy` and whose text after it is an account name, such as
`claude@work`, names no model, and `check` refuses it. Any other bare model may hold `@`, as a
Vertex model id does (`claude-opus-4@20250514`), and runs on `TICK_AGENT` as before. The runner sets the agent's
variable to the account's folder for that tick only (`harness accounts env`), and records
`agent@account` in the slot file, `HARNESS_TICK` and the log's trailer, so `harness usage check`
checks that account's windows. A folder refused when its tick is about to start is logged and the
entry passed over. `check` names each account whose folder is missing or refused, and until it is
fixed the launcher starts nothing. With `FLEET_DISPATCH=1` an entry that names an account is refused:
each fleet device keeps one account per agent, set in its `fleetd.toml`. A tick runs on one account
start to finish; a chained tick picks its entry again.

**Counting.** Each account counts as an agent of its own: its reading, its cap, its live ticks, its
part of the pool (the caps of every agent and account summed, at most `TICK_WIDTH`) and its
cooldowns (`model-cooldown/<agent>@<account>:<model>`). A usage limit on `claude@work` cools only
`claude@work`'s entry, and the tick re-runs at once on the next. `USAGE_STEPS_<agent>_<window>`
applies to each of the agent's accounts.

**Usage.** Each account reads its own windows, and never through its agent's keys: an account's
source is `USAGE_SOURCE_<agent>_<account>`, else its folder's own default, and its fetch command only
`USAGE_FETCH_<agent>_<account>`, a `-` of the name written `_` (`claude@client-2` reads
`USAGE_SOURCE_claude_client_2`). A bare `codex-sessions` there names the folder's own sessions.

| Agent | Source without its own | Fetch command without its own |
|---|---|---|
| `claude` | with its own fetch, `claude-cache:<folder>/usage-cache.json`; else `json:<state>/usage/claude@<name>.json`, the built-in fetch's reading (below) | the built-in fetch (below) |
| `codex` | with its own fetch, or without a state directory, `codex-sessions:<folder>/sessions`; else `codex-app:<folder>`, its reading kept at `<state>/usage/codex@<name>.json` | the built-in fetch through the app server ([Usage windows](#usage-windows)) |

Two seats of the lists whose sources name one file or directory, one of them on an account, are
refused: `harness usage` names them (`<seat> and <seat> both read their usage from <path>`), so
`check` fails and the launcher starts nothing, since the pool would count one account's usage
twice. The supervisor's account, with `SUPERVISOR=1`, counts among those seats and gets its fetch
command run with the lists'. Its entry, `SUPERVISOR_MODEL` or else the last of the configured list,
is taken from the configured list even while a directive narrows the model list;
while it has no fresh reading, the launcher logs `supervisor not due: <account> has no fresh usage
reading` once.

*The built-in fetch.* Claude's own fetch command (`USAGE_FETCH_claude`, `USAGE_FETCH` or the
default script) reads the default account's login, and run for an account it would fill that
account's cache with the default account's usage, letting its ticks run past its real limit, so it
never runs for an account. A claude account that names neither its own source nor its own fetch
gets the harness's built-in fetch instead, with no setting; its own `USAGE_FETCH_claude_<account>`
still overrides it, and then reads `<folder>/usage-cache.json` as before. A Claude cache path named
in `USAGE_SOURCE_claude_<account>` with no fetch of its own is refused, since the built-in fetch
writes only its own reading. `harness usage refresh` and an owner's `check --agent` run it as they
run a fetch command, when the reading is missing, dated ahead of this host's clock or older than
`USAGE_REFRESH_AFTER`; a tick's own `check` (with `HARNESS_TICK` set) never does, and only reads.
`harness accounts` and `khemoo accounts` run, all at once and for at most 30 s in all, the fetch of
each account with no reading or one past `USAGE_MAX_AGE`, fetch commands included; `khemoo accounts`
runs agy's with them, and so does the dashboard's collector each minute. Their Claude fetches
use a Claude token only while it is valid and never renew one (a codex account's app server may
still refresh its own ChatGPT token, as above): the 30 s could stop Claude Code
after it renewed the token but before it saved the renewal, which signs the account out. An
expired token is left, with no failure kept, to the launcher's fetch or `harness usage fetch`.
`harness usage fetch claude@<name>` runs it at once, printing why it failed, or that another fetch
of the account is under way. It:

- reads that folder's sign-in only (the default store's while it holds the account's,
  [below](#khemoo-accounts-use)), where Claude Code keeps it and in Claude Code's order (seen
  with Claude Code 2.1.353): on macOS the Keychain generic password `Claude Code-credentials-<first
  8 hex digits of the SHA-256 of the folder's path>`, through
  `/usr/bin/security find-generic-password -s <service> -w`, then, when the item is missing, the
  Keychain is locked or `security` hangs past 10 s, `<folder>/.credentials.json`; on Linux and
  Windows `<folder>/.credentials.json`. Of that JSON it reads only `claudeAiOauth`'s `accessToken`
  and `expiresAt`, never an MCP server's token beside them;
- asks `GET https://api.anthropic.com/api/oauth/usage` through `/usr/bin/curl` (Windows:
  `C:\Windows\System32\curl.exe`), at most 15 s, HTTPS only and through no proxy, the token in a
  header curl reads from its stdin, never in an argument. curl and `security` run with a fixed
  `PATH` and `HOME` (Windows: `SystemRoot`) alone, so no proxy, CA bundle, TLS key log or
  credential variable of the caller's reaches them; a host that reaches Anthropic only through a
  proxy gets no reading;
- writes the answer's `five_hour` and `seven_day` (`utilization`, `resets_at`) as a `json:`
  reading of windows `five_hour` (300 min) and `weekly` (10080 min) to
  `<state>/usage/claude@<name>.json`, owner-only and replaced whole, and nothing else: no token,
  email or organization reaches a file, a log or an error. `<state>` is the host's own state,
  `$HARNESS_PROJECTS_DIR/state`, on a host serving a projects folder, so every project that runs
  on the account reads, fetches and renews it once, and `khemoo accounts` (with
  `HARNESS_PROJECTS_DIR` exported) reads the same file; else `$HARNESS_STATE`. The reading lives in
  the state directory, not the account's folder, because every tick on the account runs with the
  folder, and a tick, a status line or a hook writing there would feed the gate. An answer without
  `seven_day` is refused. A null or missing `five_hour` is a plan without a five-hour limit only
  when the answer's `limits` list holds at least one entry and every entry is of group `weekly`:
  then the reading lists `weekly` alone. With no `limits`, an empty one, or an entry of kind or
  group `session` (the five-hour meter) or of any other group, there is no reading;
- never renews a token itself. A Claude Code refresh token works once: a renewal whose answer is
  not saved where Claude Code reads it leaves Claude Code holding a dead refresh token, which signs
  the account out. A token still valid, however nearly ended, is used as it is: Claude Code's own
  margin may be shorter, and a call before it would be paid for and renew nothing. Once the access
  token has expired, the fetch has Claude Code renew it through a one-word call, `claude -p "Reply
  with the single word ok." --model haiku --max-turns 1 --tools "" --restricted
  --strict-mcp-config --disable-slash-commands --no-session-persistence` (`AGENT_BIN_claude`, at
  most 40 s): with `CLAUDE_CONFIG_DIR` naming the
  folder and the sign-in check's environment, so no credential variable outranks the folder's
  sign-in, and in the account's folder, so no project's `.claude/settings.json` applies. It has no
  tool, MCP server, settings file, hook or skill to act with, and nothing of it is saved. Claude
  Code renews the token and saves the renewal to its own store under its own coordination; the
  fetch then reads the store again. A token still expired after that is no reading, never 0 %.
  `claude auth status` is not the renewal: on macOS it reports an expired sign-in as signed in and
  leaves the token as it was (Claude Code 2.1.353). The call uses a tiny amount of the account's
  usage, and only while the account sits idle: a token lasts about 8 hours and a tick on the
  account renews it itself, so an idle account's call comes at most once every 8 hours or so.
  It runs only when a reading is needed, and a failed one waits out `USAGE_REFRESH_AFTER` as any
  failed fetch does. Inside a tick (`HARNESS_TICK` set) no fetch runs it, so an agent running
  `harness accounts` or `harness usage fetch` cannot start one: the fetch leaves the reading as it
  is, keeps no failure that would hold back the launcher's fetch, and `harness usage fetch` says
  so and exits 1.

Each program the fetch runs is stopped, with whatever it started, at the fetch's deadline, and its
output is waited for only a moment after it ends. Each runs in a process group of its own, so a
Ctrl-C at the terminal does not reach it: a `harness usage fetch` or `khemoo accounts` interrupted
mid-fetch leaves its curl to end at its own 15 s, and a hung `security` or renewal call running
until stopped by hand. One fetch of an account runs at a time, under
`<reading>.lock`. A fetch that fails leaves the reading as it was, keeps when and why it failed in
`<reading>.failed` (owner-only, the reason only, cleared by the next success) and is not tried again
for `USAGE_REFRESH_AFTER`. While the reading is not fresh and is older than that failure, its reason
is the reading's (`no reading (the usage fetch failed: <reason>)` in `harness accounts`,
`khemoo accounts`, `check` and the dashboard) and the account's cap is 0. The fetch reads the
folder's own store whatever `CLAUDE_SECURESTORAGE_CONFIG_DIR` names, since a tick, the sign-in check
and the renewal all run without it, and the default store for the account it holds, whose ticks,
check and renewal run with it empty. The built-in fetch refuses an account without a state
directory, and on Windows with `CLAUDE_CODE_FORCE_WINDOWS_CREDMAN` set (Claude Code
then keeps the sign-in in the Credential Manager, which the fetch does not read): the account is
refused as no reading, and the launcher logs `<agent>@<name>: no usage fetch for this account:
<why>; set USAGE_FETCH_claude_<account>; none of its ticks start` once. An account that names its own `json:` source needs no fetch. A codex account reads its own
folder's sessions and its app server's answer through the built-in fetch of codex; the default
entry, without `@`, keeps claude's fetch as before.

*Writing a per-account fetch.* It runs as any fetch command does (no input or output, killed after
60 s), without its agent's credential variables, and with these set:

| Variable | Value |
|---|---|
| `CLAUDE_CONFIG_DIR` | the account's folder |
| `USAGE_CACHE` | the file the account's source reads, by default, with a fetch of its own, `<folder>/usage-cache.json` in Claude Code's cache shape (the `claude-cache` row of [Usage windows](#usage-windows)); unset when the source is no file |
| `USAGE_CREDENTIALS_FILE` | `<folder>/.credentials.json`, only when that file exists; otherwise unset, even if the environment set one for the default account |

It must read the account's own login and no other. Where Claude Code keeps a folder's login
depends on the OS:

| OS | Where |
|---|---|
| Linux | `<folder>/.credentials.json` |
| macOS | the Keychain first, under the service `Claude Code-credentials-<first 8 hex digits of the SHA-256 of the folder's path>` (the default folder's is `Claude Code-credentials`), then `<folder>/.credentials.json` as a fallback: a file left in a folder signs it in when the Keychain item is gone |
| Windows | `<folder>\.credentials.json`, as Claude Code's documentation gives it; the Credential Manager only with `CLAUDE_CODE_FORCE_WINDOWS_CREDMAN=1`, which is undocumented |

The macOS service name and the order were confirmed against real signed-in accounts with Claude
Code 2.1.353; a later release may change them. `claude auth status --json` answers alike on all
three, so a sign-in check needs no OS of its own. `security find-generic-password -s '<service>'`
lists the entry without printing its secret.

A fetch of its own must leave renewing the login to Claude Code, as the built-in fetch does, or
save every renewal back where it read it: a renewal not saved signs the account out.

**Sign-in.** `harness accounts [--json]` lists each account folder found under the root: its agent
and name, whether it is signed in and how, when the sign-in ends where the CLI says, and its cap
and reading. It asks `claude auth status --json` with `CLAUDE_CONFIG_DIR` set and
`codex login status` with `CODEX_HOME` set (`AGENT_BIN_<agent>`, 20 s each). A check passes on
only what a CLI needs: `PATH`, `HOME`, `USER`, `LOGNAME`, `LANG`, `LANGUAGE`, `LC_*`, `TMPDIR`,
`SHELL`, `TERM`, the session bus Linux's Secret Service is reached over
(`DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR`), Windows's own (`SystemRoot`, `SystemDrive`,
`windir`, `USERPROFILE`, `USERNAME`, `HOMEDRIVE`, `HOMEPATH`, `APPDATA`, `LOCALAPPDATA`,
`ProgramData`, `ProgramFiles`, `ComSpec`, `PATHEXT`, `TEMP`, `TMP`), the proxy and CA variables
(`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, `SSL_CERT_FILE`, `SSL_CERT_DIR`,
`NODE_EXTRA_CA_CERTS`, `NODE_USE_SYSTEM_CA`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`,
`GIT_SSL_CAINFO`, `CODEX_CA_CERTIFICATE`, any case) and the folder variable, so no token of the
launcher's or the dashboard's environment, GitHub's among them, reaches it. A sign-in in the
terminal keeps the owner's environment less the credential variables above. It keeps from their
answers only claude's `loggedIn`, `authMethod`, `loginExpiresAt` and plan (`planTier`, such as
`max_20x`, else `subscriptionType`, such as `max`) and the method word of codex's
`Logged in using ...` line: never the email, organization or key either prints. Only
`khemoo accounts`'s list, and only while its output is a terminal, shows a claude account's email, live: it asks
`claude auth status --json` again on each run, as a check is asked, and prints the `email` beside
the account without keeping it, so no kept check, `--json`, log, dashboard or supervisor holds one.
Codex shows none: `codex login status` names none, and no credential file is read. Each answer
is kept, owner-only, in `$HARNESS_STATE/accounts/<agent>@<name>.json` and asked again once it is
over 5 minutes old: by `harness usage refresh`, which the launcher and the runners run, for the
accounts of the lists and, with `SUPERVISOR=1`, the supervisor's, by `harness accounts` and
`khemoo accounts` for every folder, and by the dashboard's background collector for every folder; a check dated ahead of this host's clock is asked again, and what the file holds is
held to the fields a check keeps when it is read back. An answer it cannot read (a CLI that hangs
past its timeout, or output of another shape) leaves a signed-out account signed out, and makes a
signed-in one `unknown` with the reason `unreadable answer`, since it was not seen signed in. An account found signed out counts as cap 0, and the
launcher logs `<agent>@<name> is signed out; none of its ticks start until it signs in again` once
to `allocator.log`, whichever check found it, and `... is signed in again` when it is; an unknown
state blocks nothing. `check` prints the list (`account:` lines), `harness health` carries it under
`accounts` (agent, account, sign-in state, method, end, days left, cap and reading only), and the
dashboard shows it ([Dashboard sources](#dashboard-sources)). The snapshot holds an account's usage
to its named fields too, with no path of its folder. `harness accounts env <agent@account>...`
prints the env(1) arguments each tick on one runs with, one a line (an `--unset=<name>` for each
variable of the table above, then `VARIABLE=folder`, and for the account the default store holds
`CLAUDE_SECURESTORAGE_CONFIG_DIR=` too, or `CODEX_HOME=~/.codex` in place of the folder), or names
each account refused, and each of an agent whose sign-ins `khemoo accounts use` is moving, and
exits 1. A bare `codex` or `agy` prints nothing, and is refused only while its default store is
being moved.

### khemoo accounts use

`khemoo accounts use <agent>@<name>` makes an enrolled account the default sign-in of its agent's
CLI: the one the owner's own `claude`, `codex` and `agy` read when started plainly, sessions
already running included, with no `/login`. It is the owner's, at a terminal: it is refused
without a terminal on stdin and stdout, and under an agent (`CLAUDECODE`, `HARNESS_TICK`,
`HARNESS_SUPERVISOR` or `FLEET_SESSION` set), and asks for `<agent>@<name>` to be typed.

**One store at a time.** A sign-in lives in exactly one store. `use X` *moves* X's sign-in from its
account's store into the agent's default store, and *moves* the sign-in the default store held
back into the store of the account that held it; nothing is copied, overwritten or discarded.
Copying would hold one refresh token in two places, and a refresh token works once: whichever copy
renews first leaves the other dead, signed out. Only the account's own part of a Claude Code value
moves: its keys that belong to the machine, the MCP servers' and plugins' sign-ins (`mcpOAuth`,
`mcpOAuthClientConfig`, `mcpXaaIdp`, `mcpXaaIdpConfig`, `pluginSecrets`), stay in the store they
are in, as claude-swap keeps them; every other key, `trustedDeviceToken` and any unknown one
included, moves with the account. A value holding `keychainOverflow`, which points at a second
Keychain item, is refused. A Codex `auth.json` and agy's value move whole.

| Agent | Default store | An account's store |
|---|---|---|
| `claude`, macOS | the Keychain generic password `Claude Code-credentials` (account `$USER`), else `~/.claude/.credentials.json` | the Keychain item `Claude Code-credentials-<first 8 hex digits of the SHA-256 of the folder's path>`, else `<folder>/.credentials.json`. A sign-in moved back into a folder with no item goes to the file, mode 600, where it sits in plain text until Claude Code's next write moves it into the folder's item; a folder that has an item gets it there |
| `claude`, Linux and Windows | `~/.claude/.credentials.json` (`%USERPROFILE%\.claude`) | `<folder>/.credentials.json` |
| `codex` | `~/.codex/auth.json` | `<folder>/auth.json` |
| `agy`, macOS | the Keychain item service `gemini`, account `antigravity`, else `~/.gemini/antigravity-cli/antigravity-oauth-token` | `<root>/agy/agy-<name>/oauth-token` |
| `agy`, Linux | with a session bus, the Secret Service item `service=gemini username=antigravity` through `secret-tool`, else the file above; with no session bus (`DBUS_SESSION_BUS_ADDRESS` unset and no `$XDG_RUNTIME_DIR/bus`), as on a headless host or over SSH, or with `AGY_CLI_FORCE_FILE_TOKEN_STORAGE`, the file alone, as agy 1.6 chooses. While `~/.gemini/antigravity-cli/cache/antigravity-keyring-unavailable` exists, both are read and a sign-in moved in goes to the file | the same file |

A store whose two places both hold a value is left alone and refused, since the CLI uses only the
first and the other may be an older sign-in; so is a value not in its CLI's shape (Claude Code's or
Codex's JSON, agy's `go-keyring-base64:` or JSON), such as a Keychain item `security` printed as
hex. A `secret-tool lookup` that says nothing is no proof of no item, since a locked keyring says
the same: the Secret Service's `SearchItems` is then asked through `gdbus`, which lists items
locked and unlocked without handing out a secret, and an item there is refused until the keyring
is unlocked. `<root>/<agent>/.default` (mode 600, its newline optional) names the account the
default store holds; its folder then holds no sign-in, and a marker naming a folder that holds one
names none. That check reads the folder's file (`.credentials.json`, `auth.json` or
`oauth-token`) alone: on macOS, a claude folder whose sign-in is in its Keychain item passes it,
since asking `security` on every read of the marker would be too slow. The list shows it as `agent@name (default)`, and `--json` gives each account `default`.

**The first time.** The default store holds a sign-in no account is named for, and `use` refuses
rather than discard it: `khemoo accounts use --adopt <name> <agent>@<target>` first makes
`<agent>@<name>`'s folder, empty and owner-only, and marks it the default, so the swap then moves
that sign-in into it. With `<target>` the same as `<name>`, it only names it. An empty default
store needs no `--adopt`.

**Each step.** `use` holds `<root>/<agent>/.use.lock` (a regular file, opened never through a
symlink and without blocking), so one swap of an agent runs at a time; a second waits 3 s, then
refuses, naming whether a `use` or a reader holds it. `login`, `remove`, the sign-in check the list
and the dashboard ask for, and the built-in usage fetch with its renewal hold it shared while they
run, so none reads or writes a store a swap is moving: the check reads `its sign-in is being moved`
meanwhile, and the fetch fails, to be tried again. While `use` holds it or its journal waits,
`harness accounts env` refuses every account of the agent, and a bare `codex` or `agy` too, which
the runner asks for before a bare tick or supervisor run of either, finding the root as khemoo
does: `AGENT_ACCOUNTS_DIR`, else `$HOME/.khemoo/agents` unless it is assigned empty. After it takes
that lock, `use` looks for live ticks and running CLIs again two seconds later, to see a tick that
read `harness accounts env` just before. From then on it catches SIGINT and SIGTERM (on Unix), so
a swap runs to its end. Then, under the CLIs' own locks:

1. it reads the default store, the account's store and the store of the account the default
   holds, which must hold no sign-in, and refuses a value the place it goes to cannot take, the
   outgoing default sign-in when the default store could not take it back later, and a target
   whose MCP and plugin sign-ins, which stay in its own place, could not be written back there
   alone (Claude Code writes a Keychain item longer than `security`'s line through its command
   line, so the MCP sign-ins of an account's ticks can be more than a line holds);
2. it writes `<root>/<agent>/.use-journal` (mode 600): the accounts, the step, and a SHA-256 of
   the account's part of each value it moves, never a value;
3. it writes the default store's sign-in into its account's store, then the account's sign-in into
   the default store beside what stays there, then removes it from the account's store, then
   names the account in Claude Code's config (below), then marks the account the default, then
   removes the journal. The journal names each step done before the next begins, and each write
   replaces a whole store (a file written beside it, synced and renamed over it, and removed if
   the write fails, or one Keychain item) and is read back before it counts. A write into either
   store that fails is undone at once when the default store still holds what it held: the copy
   kept of it is removed, and nothing has moved. So is a swap whose stores answer so slowly that
   it would hold Claude Code's or Codex's locks past 5 s before the default store is written.

A Keychain item is written through `security -i`, the value as `-w`'s double-quoted word with `\`
and `"` escaped, as go-keyring writes it: never in an argument, where every process could read
it, and never with `-w` last, which makes `security` prompt on the terminal. `security -i` reads
a line of at most 4,096 characters, about 4 KB of value, and prints a value back as it was stored
only while every byte of it is printable ASCII, so a value of other bytes, or one that does not
fit, is refused before anything moves. So is a `$USER` of other than `A-Z`, `a-z`, `0-9` and
`._@-`, since it goes on the same line. `secret-tool store` reads the value on stdin.

The locks are the ones each CLI takes around its own writes, read from Claude Code 2.1.353 with
strace and from claude-swap (github.com/realiti4/claude-swap, `claude_locks.py`) and Codex's source
(`codex-rs/login/src/auth/storage.rs`, `storage_commit.rs`):

| CLI | Lock, taken in this order |
|---|---|
| Claude Code | the directories `<store>/.oauth_refresh.lock` and `<store>.lock`, which it makes around a renewal, for the whole swap; `<store>/.storage-write.lock`, which it makes around a write of the store, only around each write: a write of Claude Code's finding it held waits about 7 s, then writes anyway. `<store>` is `~/.claude` for the default and the folder for an account. `mkdir` is the lock (npm's proper-lockfile). A renewal finding one held does not renew. Naming the account takes `<config>.lock` around each config's write |
| Codex | an advisory lock on `<home>/auth.lock`, then on `<home>/auth.json.lock` |
| agy | none |

The locks are waited for 5 s in all; one held longer is refused. While `use` holds Claude Code's,
it dates them again every 2 s, as their holders do, so no Claude Code takes one for a lock a dead
process left; and on Unix, one taken over all the same is left to its new holder. Completing an
interrupted `use` takes over one older than a minute, as Claude Code itself does; a plain `use`
never does: with no `claude` running on that store, remove such a directory by hand (`rmdir`).

**The account Claude Code names.** Claude Code keeps the account it names, `oauthAccount`, in its
global config apart from the sign-in, and sends its organization with each request. Once the
sign-ins have moved, `use` takes it from the target's folder config (`<folder>/.claude.json`, or
`.config.json` where Claude Code reads that) into the owner's (`~/.claude.json`), and puts the one
that was there into the folder of the account whose sign-in went back there, as claude-swap does.
Only that key changes, each file replaced whole under Claude Code's own `<config>.lock`, read up
to 64 MiB, since it keeps every project's history, and written indented by two spaces as Claude
Code writes it. Its keys come out sorted, which Claude Code puts back in its own order on its next
write. A config that cannot be read, or a target whose config names no account, is left as it is
with a note: the sign-ins have moved by then.

**An interrupted `use`.** A `use` stopped mid-swap leaves the journal. Until it is gone,
`harness accounts env` refuses the agent's accounts, the sign-in check and the fetch wait, and the
list warns of it. The next `use` of the agent, of any account, completes it first, or undoes it
when it can be undone: it compares what each store holds with the journal's digests and carries
on from the step it names. Before the default store is written, a swap whose default store and
copy still hold what the journal says is undone, whatever its target holds by then. The
target's own copy is removed only while the default store holds the sign-in that moved: after a
sign-out there, it is the only one left. When a store changed since in a way the journal cannot
account for (a session renewed the sign-in the interrupted swap was moving, or a `/login`), it
moves nothing more and says so: each sign-in is then still in its account's store or the default
store, and once they are as they should be, removing the journal by hand ends it. Stopped after
the default store took the sign-in, the target's own place still holds a copy beside its MCP
sign-ins: removing its `claudeAiOauth` key there (for codex and agy, the whole value), keeping
the rest, then removing the journal, repairs it. An `add agy`
interrupted at any stage ends as one whose `agy` exited does (below), its new folder made again
when agy's store holds a new sign-in, and removed while empty otherwise.

**While an account is the default.** Its folder holds no sign-in, so whatever runs on it reads the
default store: its ticks, the supervisor, its sign-in check, a sign-in or sign-out in the terminal
and its usage fetch, with the variables `harness accounts env` prints for it:

| Agent | Runs with |
|---|---|
| `claude` | `CLAUDE_CONFIG_DIR=<folder>`, for its settings, and `CLAUDE_SECURESTORAGE_CONFIG_DIR=` set empty. Empty pins the default credential store, its Keychain item, file and locks, even with `CLAUDE_CONFIG_DIR` set (Claude Code 2.1.144 on, per anthropics/claude-code#79223; seen with 2.1.353, whose renewal then takes `~/.claude/.oauth_refresh.lock`). So its ticks and the owner's own sessions renew one sign-in under one lock. The built-in usage fetch reads the default store |
| `codex` | `CODEX_HOME=~/.codex`, the default folder, since Codex keeps its sign-in in `CODEX_HOME` itself: its ticks use the default folder's config too. Its usage is `codex-app:~/.codex`, kept at its own `codex@<name>.json`, reading only the rollouts of `~/.codex/sessions` written since its sign-in moved there (the marker's time), since the older ones are another account's. With a fetch of its own or no state directory, it reads those rollouts alone, and until there is one, its own folder's last |
| `agy` | nothing: its ticks name agy plainly and use its one store. Its `agy usage` reading is the account's the marker names, from the marker's time on |

A bare `claude` or `codex` entry of `TICK_MODELS`, which runs on the default store, then runs on that
account too, and is counted apart from it. A bare `codex` entry beside the account's own is refused
by `harness usage`, as any two seats reading one Codex home are, and the two never fetch that home at
once: its fetch lock is one. The built-in fetches of codex and agy hold the agent's swap lock shared,
as the Claude one does, so none reads a sign-in being moved, and a codex account's picks its home
again under it. `remove` refuses the default account: make another the
default first, which moves its sign-in back into its folder. `login` of the default account signs
in to the default store.

**Refusals and risks.**

- `use` refuses while a live tick or the supervisor of this host runs on either account, or for
  codex a bare `codex` tick (with `HARNESS_PROJECTS_DIR`, every project's), as `remove` does, and
  like it needs `HARNESS_STATE`, `HARNESS_PROJECTS_DIR` or a harness.env to know where they are.
  So it does while a `khemoo accounts open` or `run` of the owner's runs on either account, naming
  it: one on the account the default store holds runs on the default store, and keeps the sign-in
  it read in memory.
- `claude` processes of this user are named (pid) but not refused: one on the default store takes
  the new sign-in up when it next reads the store. claude-swap gives that as at once on Linux and
  Windows and within about 30 s on macOS, where Claude Code keeps its Keychain read that long; the
  figure is not yet measured here. One renewing meanwhile is held off by its own locks, and reads
  the store again under them: that is why the locks matter. One running on an account's folder as
  its own store (`CLAUDE_CONFIG_DIR` set to it, the store not pinned) is refused: it would go on
  renewing the sign-in that moved. One whose environment cannot be read is named apart, since it
  might be such a one: quit it if it is. Of another process's environment only
  `CLAUDE_CONFIG_DIR`, `CLAUDE_SECURESTORAGE_CONFIG_DIR` and `CODEX_HOME` are kept.
- A `codex` process running on a store that moves (`CODEX_HOME` unset, `~/.codex`, or either
  account's folder), or one whose environment cannot be read, is refused: Codex reads `auth.json`
  again only for the account it started with, and would renew the old one from memory, spending a
  refresh token that moved.
- An `agy` process or Antigravity (its desktop app included) running is refused: both keep the
  sign-in in memory and write a renewal back to the keyring. Quit them first.
- Refused outright: on Windows with `CLAUDE_CODE_FORCE_WINDOWS_CREDMAN`; `CLAUDE_CONFIG_DIR` or
  `CLAUDE_SECURESTORAGE_CONFIG_DIR` set in the shell to anything but the default (on macOS, set at
  all: a folder named, even `~/.claude`, names another Keychain item); `CODEX_HOME` set to anything
  but `~/.codex`; a Codex `config.toml` (the default's or the account's), or a managed one
  (`/etc/codex/requirements.toml`, `managed_config.toml` or `config.toml`; on Windows
  `%ProgramData%\OpenAI\Codex\requirements.toml` or `config.toml`), whose
  `cli_auth_credentials_store` is not `file`, since the sign-in is then in the OS keyring (one an
  MDM profile sets on macOS is not read); an `auth.json` that is a symlink, since Codex locks the
  file it names; agy on Windows, whose Credential Manager entry khemoo does not write: the API
  needs calls this crate forbids as unsafe, and `cmdkey` takes the secret on its command line;
  agy while `~/.gemini/jetski-standalone-oauth-token` exists, since which of its stores agy reads
  is then unknown.

**agy's accounts.** Once one agy account is named, `khemoo accounts add agy <name>` signs agy in to
another, at a terminal and with `agy@<name>` typed, as `use`: it saves the sign-in agy's store holds
into its account's `oauth-token`, empties the store (no `/logout`, which would revoke it), and
starts `agy`. A sign-in agy's store holds when `agy` exits is `<name>`'s; with none, the saved one
is put back. An empty `agy-<name>` an interrupted one left is signed in to again. It refuses as
`use` does. Only the account agy's store holds can `login`; `remove` of another moves its folder to
the Trash with the sign-in saved in it, and of the one agy's store holds only while it is the only
one.

**Recovering by hand.** Each sign-in is always whole in one of: the default store, an account's
store, or, mid-swap, both. To undo a swap by hand, run `use` back to the previous account. To
start over, move each sign-in to where it belongs (the Keychain items through `security`, the files
with their mode kept at 600), set `<root>/<agent>/.default` to the account the default store holds,
or remove it when none does, and remove `.use-journal`.

## Status for agent sessions

`khemoo status [--json]` and `khemoo mcp` show an agent session, or the owner, what the harness is
doing. They read the settings as `khemoo accounts` does (harness.env's over the environment's,
`AGENT_ACCOUNTS_DIR` defaulting to `$HOME/.khemoo/agents`) and, with `HARNESS_PROJECTS_DIR`
exported, every project's state folder. They show:

- **projects**: how many projects of the projects folder were read; 0 without one.

- **running**: each live tick and supervisor run (`harness ticks`): `project` (null for the
  instance's own state), `slot` (0 for the supervisor), `kind`, `agent` (`agent@account` or the
  agent), `model`, `running_s` and `issue`: the newest claim its tick took since it started, else
  the newest its pid holds, as a retried attempt's claims keep their first time.
- **accounts**: each account folder and agy's one account, worst first: `account`
  (`agent@name`), `state` (as `khemoo accounts` gives it, from the newest sign-in check any of the
  host's state folders keeps),
  `days_left`, `plan`, `reading` (`fresh`, `holding`, `stale`, `none-yet` before a built-in
  fetch's first reading, `unreadable` or `unmetered`), `windows` (`name`, `used_pct`,
  `resets_at`; a name of a fixed set, `five_hour`, `weekly`, Codex's `<n>_minutes` and
  `limit_reached`, agy's `gemini_weekly`, `gemini_five_hour`, `other_weekly` and
  `other_five_hour` among them, any other left out), `cap`, `checked_at`, when the sign-in check its
  state comes from was made (null for agy), and `read_at`, when its usage reading was taken.
- **queue**: each state folder's `project`, `paused_by_file` (`state/paused`, or `HOST_PAUSED=1`
  in host.env; false says nothing of a commented-out cron line or a supervisor's quiet directive,
  which are not read), `held` (`state/held`), and `last_logged_claimable` with
  `logged_at` and `age_s`: the count the launcher logged in `allocator.log` when it last started a
  tick. It logs one only then, so the count is never 0 and may be old. Where the count failed and
  the launcher logged `counting 1 claimable issue` and went on with 1, it is null; so is a real 1
  logged right after such a failure, which cannot be told from it.
- **unreadable**: the parts that could not be read, by name. Without a projects folder, a
  missing state folder makes `running` and `queue` unreadable rather than empty: a session whose
  environment lacks the harness's settings reads the checkout's own instance, which may never have
  run. `khemoo status` names them on stderr,
  and with `--why` says where the settings came from and why, which may name paths and settings,
  with control characters taken out; `khemoo mcp` says nothing on stderr.

**Read-only.** Both read state files alone: neither runs an agent's CLI, checks a sign-in, fetches
a reading, asks GitHub, runs crontab(1), takes a lock or writes. A sign-in older than 5 minutes
shows as last kept; `khemoo accounts` checks it again.

**Allowlisted.** The output is built field by field from the structs above, never by passing
through a document read elsewhere, so a field added to a kept check, a reading or the dashboard's
snapshot cannot reach it. Each value is held to its form: a project, agent or account name as the
harness names one; a model only where the project's own `TICK_MODELS`, `LANE_MODEL` or
`SUPERVISOR_MODEL` names it, else null, since any process of the user may write a slot file and its
text would otherwise reach the session as if the harness said it (a `state/tick-model` model counts
only where `TICK_MODELS` names it too); a plan of a fixed set (`free`, `pro`, `plus`, `max`,
`max_5x`, `max_20x`, `team`, `business`, `enterprise`, `edu`), else `other`; a window of a fixed
set (`five_hour`, `session`, `weekly`, `seven_day`, `seven_day_opus`, `seven_day_sonnet`, `opus`,
`sonnet`, `primary`, `secondary`), else left out; a number; or a time. No email, organization, token, credential or other path,
environment value, log or hold text, issue or PR title or body, prompt or model output is shown,
and why a reading is unreadable is left out, since it may name the account's folder.

**stdio only.** `khemoo mcp` speaks JSON-RPC 2.0, one message a line, on stdin and stdout, with
MCP's `initialize` handshake (protocol versions 2024-11-05 to 2025-11-25); it opens no port, unlike
the dashboard. Its tools, `harness_status`, `harness_running` and `harness_accounts`, take no
arguments, so a session can name no file or command, and return `khemoo status --json`'s document
or its `running` or `accounts` part, each with `taken_at` and whether that part was `unreadable`.
A message over 64 KiB, one that is not JSON and an unknown method or tool get a JSON-RPC error,
and a call with arguments a result with `isError` saying it takes none; notifications get no
reply, and a batch is answered item by item. The settings are read again for each call.

Register it in Claude Code with `claude mcp add harness -- khemoo mcp` (`--scope user` for every
project; `-e HARNESS_PROJECTS_DIR=<folder>` where the session's environment lacks it). In Codex,
add it to `~/.codex/config.toml` with the variables it needs; `codex mcp add` without `--env` would
leave them out:

```toml
[mcp_servers.harness]
command = "khemoo"
args = ["mcp"]
env_vars = ["HARNESS_INSTANCE_DIR", "HARNESS_PROJECTS_DIR"]
```

Codex starts a server with only a few variables (`PATH`, `HOME` and the like) and those
`env_vars` names; without them khemoo reads the checkout's own instance and no projects folder.

## Supervisor

Off unless `SUPERVISOR=1`. While it is off, the launcher, the runners, `harness claim`, `harness usage check`
and the dashboard behave as if none of it existed, and a `state/directive.json` is not read.
`docs/ARCHITECTURE.md` says when it runs, how it is confined and what a directive may do.

| Key | Default | Meaning |
|---|---|---|
| `SUPERVISOR` | empty | `1` turns the supervisor and the directive on |
| `SUPERVISOR_MODEL` | the last `TICK_MODELS` entry | the `agent:model` or `agent@account:model` it runs on, on this host: `claude` or `codex` |
| `SUPERVISOR_FLAGS_<agent>` | below | the flags that run the agent with no tools, replacing the defaults; held to an allowlist (below) |
| `SUPERVISOR_MAX_PARKS_PER_DAY` | 2 | the most issues the supervisor parks for the operator in 24 hours, counted from the directive log's last 64 KiB; a park past it, or one when the log cannot be read, is refused |
| `SUPERVISOR_BUDGET_MIN` | 10 | minutes before `timeout` ends its tick |
| `SUPERVISOR_INTERVAL_S` | 1800 | it runs at least this often while its agent's windows allow it |
| `SUPERVISOR_MIN_INTERVAL_S` | 600 | and never sooner after its last start; a failed run doubles the wait each time |
| `SUPERVISOR_MAX_DIRECTIVE_S` | 21600 | the latest a directive's `expires_at` may be; a later one is clamped |
| `SUPERVISOR_STOP_GRACE_S` | 1200 | how long a tick named in `stop` has to wind down before TERM: a tick reads its notice when it next runs `harness usage check`, at least every 15 minutes |
| `OPERATOR_LOGINS` | empty | the logins whose `Operator` comments bind a tick (`harness usage check`) and wake the supervisor; empty, the repository's owner, members and collaborators. `harness claimable` and ticks also read the claim and withdraw lines of the logins it names; empty, only the tick account's count ([Queue count](#queue-count)). A tick gets it from harness.env alone |

Ticks post as gh's stored login (`gh auth login` on the host): no GitHub token reaches a tick. The
queue count, the dashboard and the cron scripts read as `GH_TOKEN`'s account when the config sets
it, and the queue count honours that account's claims, so the two must be one account;
`bin/tick.sh check` compares them and fails when they differ. When that is an operator's own account, a tick's
comment that opens with `Operator` would read as that operator's ruling to a later tick. The lint
blocks such a body (`operator-voice`), but a tick that skips the lint is not stopped: only ticks
posting as an account of their own, left out of `OPERATOR_LOGINS`, rule it out.

The `gh` that reads operator comments runs with the token and nothing of the tick's environment. A
host that reaches GitHub only through a proxy, or an Enterprise host, sets `HTTPS_PROXY`,
`HTTP_PROXY`, `NO_PROXY`, `GH_HOST` or `GH_CONFIG_DIR` in harness.env, written out in full, with a
leading `~` or `$HOME` at most. Set only in the shell, they never reach it, and the tick gets no
operator notes.

`harness directive`, `harness supervisor` and `harness health` read these keys, the model list and
widths (`TICK_MODELS`, `TICK_AGENT`, `MAX_SLOTS`, `TICK_WIDTH`), the budgets and the label keys
from `harness.env` only: a process of this user that sets one in its environment cannot loosen a
rail. `HARNESS_STATE`, `GH_REPO` and `WORKTREE_ROOT` come from the environment first, as the
scripts read them.

The supervisor's agent runs in an empty temporary directory, its environment cut down to `HOME`,
`PATH`, `USER`, `LOGNAME`, `LANG`, `LC_ALL`, `TMPDIR`, `TERM` and what its CLI signs in with
(`ANTHROPIC_API_KEY`, `CLAUDE_CONFIG_DIR`, `OPENAI_API_KEY`, `CODEX_HOME`, `XDG_CONFIG_HOME`)
when they are set; on an account, its agent's variable names the account's folder instead. GitHub's token never reaches it. Its flags by default, checked against each CLI's
`--help`:

| Agent | Flags | What they guarantee |
|---|---|---|
| `claude` | `-p --tools "" --restricted --strict-mcp-config --disable-slash-commands --no-session-persistence`, no `--dangerously-skip-permissions` | no built-in tool at all (`--tools ""`), no MCP server, no user, project or local settings and so no hooks or plugins (`--restricted`), no skills, nothing saved |
| `codex` | `exec --sandbox read-only --skip-git-repo-check --ephemeral --ignore-user-config --disable shell_tool --disable unified_exec --disable apps --disable plugins --disable browser_use --disable computer_use --disable in_app_browser --disable image_generation -c web_search=disabled -` | no shell or exec tool, no apps, plugins, browser or web search, no MCP servers from `config.toml`; whatever else it runs is sandboxed read-only and offline |
| `agy` | refused | no flag of its CLI disables all its tools: without `--dangerously-skip-permissions` headless mode only denies the ones that ask, and `--mode plan` still runs read tools |

`SUPERVISOR_FLAGS_<agent>` is held to an allowlist, not weighed: every flag in it must be one of
the defaults above, given once, and the confining ones must all be there. For claude that is
`--tools` with an empty value (written `--tools=`, since the value is split on whitespace),
`--restricted` and `--strict-mcp-config`; `--disable-slash-commands` and
`--no-session-persistence` may be left out. For codex it is `--sandbox read-only`, every
`--disable` of the defaults and `-c web_search=disabled`, the only `-c` taken; `--skip-git-repo-check`,
`--ephemeral` and `--ignore-user-config` may be left out. So an override can only drop
an optional flag: anything else, such as tools named to `--tools`, `--mcp-config`, `--settings`,
`--permission-mode`, `--enable`, `--full-auto` or another sandbox, is refused, and the supervisor
does not run, which the allocator log says once. `tick.sh check` prints the supervisor's command
line, or why it cannot run.

The supervisor's comments and parked questions are held to more than the lint. Each body is parsed
as GitHub parses Markdown, extensions included, and refused if it yields a link, an autolink, an
image or HTML, however it is written: a link whose reference is defined in a block quote or a list
item, at any depth, or whose URL is escaped, is found where it is used. The text itself is then
refused, wherever these stand (GitHub finds them in emphasis, a table cell or a task item too), if
it holds any `@` (a mention, an address, a ref at a commit), `www.` in any case, `://`, a `//`
starting a word, a cross-reference (`owner/repo#N`, `owner/repo@...`, `owner/repo/issues/N` and
its `pull`, `discussions` and `commit` forms, or `/` and 7 to 40 hex digits, a commit), `]:` (a link reference's definition), a backslash before `/` or `:`, an HTML
character reference (`&#...;`, `&name;`, which GitHub renders as the character), or a closing
keyword before an issue reference (`close`, `fix`, `resolve` and their forms, then `#N` or
`owner/repo#N`). Each would reach past the issue: notify someone, send readers or their browsers
elsewhere, hide text, or close an issue when a PR merges. Plain `#N` references and code spans
pass. A refused action is logged and the rest go on; a refused directive refuses every action of
its answer.

Its prompt is `$HARNESS_HOME/prompts/supervisor-core.md`, a `## This installation` heading and
`$HARNESS_INSTANCE_DIR/prompts/supervisor.md` when that exists, then `## Health snapshot` and the
output of `harness health --json`, all on stdin. The same `{{KEY}}` substitution applies, with
`FIRST_LABEL`, `LOW_LABEL`, `SUPERVISOR_BUDGET_MIN`, `SUPERVISOR_MAX_DIRECTIVE_S`,
`SUPERVISOR_STOP_GRACE_S` and `SUPERVISOR_MAX_PARKS_PER_DAY` added. The token reaches `harness health` and `harness supervisor answer`
as it reaches the queue count, never the agent; `hooks/hold`, which health runs, gets no token
either.

What it keeps, all plain files:

| Path | What |
|---|---|
| `state/directive.json` | the directive in force, owner-only, written by `harness directive apply` |
| `state/logs/directive.log` | every apply (the reason, each changed field, each clamp), refusal, clear, expiry, invalid directive, stop and GitHub action |
| `state/supervisor/` | `last_start`, `last_end`, `last_exit`, `failures`, `last_reason`, `runs.log`, the event stamps, `woken.json` (the wake events that ended a directive's quiet), `loops.json` (each looping candidate's progress as GitHub gave it), and the marks of notes shown and stops sent, pruned after two days |
| `state/logs/supervisor-<UTC>.log` | each run's output, its answer and exit trailer; the newest 20 are kept |
| `state/claims.log` | `<issue> <pid> <UTC>` for every claim `harness claim` takes while the supervisor is on, for the loop signal; cut to its newest 2000 lines past a MiB |

## Fleet

[`docs/FLEET.md`](FLEET.md) describes fleet. With `FLEET_DISPATCH=1` the runner runs each tick as

```
$FLEET_BIN dispatch --device ${FLEET_DEVICE:-auto} --adapter <agent> --workdir $TARGET_REPO \
    --model <model> --wait --timeout <(LONG_TICK_BUDGET_MIN + 30) * 60> [--label tick=landing]
```

as an argv, with the composed prompt on stdin and `FLEET_REQUIRE=procfs` in its environment,
instead of the agent's local command line: the tick's `harness claim` and `merge-lock` run on the
device and find the tick fleetd recorded from `/proc` there, so fleet places it only on a device
whose platform offers it (a device whose fleetd reports no platform counts as offering it), and the
device's adapter `env` names its own `HARNESS_BIN`. The entry's agent is the adapter. fleet writes the agent's output to the tick log
and exits with its
status, so the model order, the usage-limit cooldown, the exit trailer and chaining work as they do
locally. The device's `fleetd.toml` fixes the agent's command line, so `AGENT_BIN_<agent>` and
`AGENT_FLAGS_<agent>` do not apply. `templates/instance/fleetd.toml.example` lists
what a device needs to take ticks: a harness checkout and its own instance, which reads the agent's
usage windows on the device, with `HARNESS_HOME`, `HARNESS_INSTANCE_DIR` and `TARGET_REPO` set in the
adapter's `env` table, since fleetd gives a dispatched agent no environment of the hub's (see
[`docs/FLEET.md`](FLEET.md)). The adapter's `timeout_s` caps the tick: a device whose `timeout_s` is
under the `--timeout` above ends a tick before its budget does. The launcher counts
a live tick by its `fleet dispatch` process, which the slot file records.

An adapter's `exe` may be a wrapper script, but it must stay inside the adapter's `workdir_roots`:
on Linux, fleetd checks the child's working directory right after the spawn and kills its process
group when it is outside the roots, so a wrapper that changes directory elsewhere before it execs
the agent (to the harness checkout, say) has its tick killed. Pass such paths to the agent as
environment or arguments instead of `cd`-ing to them.

| Key | Default | Meaning |
|---|---|---|
| `FLEET_DISPATCH` | empty | `1` dispatches every tick through fleet |
| `TICK_AGENT` | `claude` | the agent of a model listed without one; an agent without a local profile needs `FLEET_DISPATCH=1`, or `check` fails and the launcher logs the instance as incomplete |
| `FLEET_DEVICE` | `auto` | a device name from `fleet.toml`, or `auto` |
| `FLEET_BIN` | `fleet` | the fleet CLI |
| `FLEET_CONFIG` | `$HARNESS_INSTANCE_DIR/fleet.toml` | the device registry (`templates/instance/fleet.toml.example`) |

### A Windows device

A Windows machine takes dispatches and jobs as a device; harness ticks, which need `procfs`, are
never placed on it ([`docs/FLEET.md`](FLEET.md#windows-devices) says what differs there).

1. Build fleetd on the machine, with Rust's MSVC toolchain and nothing else (`cargo build
   --release -p fleetd`), and put `target\release\fleetd.exe` where only an administrator can
   write, such as `C:\Program Files\fleetd\`.
2. Write `%APPDATA%\fleetd\fleetd.toml`, the place fleetd reads without `--config`. TOML's single
   quotes keep backslashes as they are:

   ```toml
   device = "win-a"

   [tls]
   listen = "192.0.2.20:7443"          # the machine's LAN address
   allow_cidrs = ["192.0.2.0/24"]
   ca = 'C:\Users\dev\AppData\Roaming\fleetd\ca.pem'
   cert = 'C:\Users\dev\AppData\Roaming\fleetd\win-a.pem'
   key = 'C:\Users\dev\AppData\Roaming\fleetd\win-a.key'

   [adapters.claude]
   preset = "claude"
   exe = 'C:\Users\dev\.local\bin\claude.exe'
   workdir_roots = ['D:\work']
   env_allow = ["ANTHROPIC_API_KEY", "APPDATA", "LOCALAPPDATA", "TEMP"]
   ```

   An npm-installed CLI is a `.cmd` shim that runs `node`: point `exe` at `node.exe` itself and
   put the CLI's script first in `args`, so neither cmd.exe nor its search for `node` is in the
   way; fleetd refuses a shim any argument cmd.exe would read as its own.

   Keep the key under the user's profile, whose DACL admits only the user, SYSTEM and the
   Administrators: fleetd refuses a key, and a `state_dir`, whose DACL admits anyone else, and
   `C:\ProgramData` admits every user. `icacls <key> /inheritance:r /grant:r "%USERNAME%:F"`
   makes one private. The roots of `workdir_roots` should be writable only by the user.
   fleetd refuses a workdir that passes through a symlink or junction, which Windows would
   follow to a share as readily as to a local directory. As a second layer, an administrator can
   turn off links from local paths to remote ones for the whole machine:
   `fsutil behavior set SymlinkEvaluation L2R:0`.
3. `fleetd.exe --check` validates the config, its files' DACLs among them. Then start fleetd as
   the user whose agents it runs, at logon or at boot whether the user is logged on or not, with
   the Task Scheduler. It stops cleanly on Ctrl+C, Ctrl+Break, a closed console and a system
   shutdown, and its sessions and jobs end with it.
4. Admit 7443 in Windows' firewall from the hub's subnet only, and register the device on the hub
   with `transport = "tls"` and `address = "192.0.2.20:7443"`, as [Recipes](FLEET.md#recipes)
   shows. For ssh instead, run Windows' OpenSSH server and pin the key to
   `command="\"C:\Program Files\fleetd\fleetd.exe\" --stdio --role dispatch",restrict` in the
   user's `.ssh\authorized_keys`, or `C:\ProgramData\ssh\administrators_authorized_keys` for an
   administrator.

The `fleet` CLI on the machine itself reaches its fleetd over the named pipe: a `local` device
needs no `socket`.

## Leases

A tick takes a card, a docker daemon or another resource a fleetd lends ([`docs/FLEET.md`](FLEET.md),
Leases) only as a lease that lives exactly as long as one command:

```
harness lease run [--kind gpu|cpu|docker|build|quiet] [--match COND]... [--wait S] [--expect S] -- CMD [ARG]...
```

`--kind` defaults to `gpu`. Each `--match` is a condition on the resource's labels: `key=value`,
`key>=N` or `key<=N`. An instance whose ticks need a resource names this command in its
`prompts/tick.md`; the core prompt does not.

- **The holder is the tick, from its records.** `harness lease run` finds the tick it runs under as
  `harness tick-pid` does ([Tick identity](#tick-identity)): the nearest ancestor that a slot file
  of `$HARNESS_STATE` records by pid and start time, else, on a fleet device, the one the file
  `FLEET_SESSION_TICK` names, so a tick of this host's runner cannot pass for a session. The
  lease's priority class is the slot file's kind (`landing`, `lane` or `work`); a tick fleetd
  started is `landing` when fleetd's own record of its session, the one the tick file's directory
  names, runs the tick's process and carries the label `tick=landing`, else `work`. Its
  issue is the one the tick's claim (`locks/claim.<N>`) names, and its project the last part of
  `GH_REPO`, else the base name of `TARGET_REPO`. It reads `HARNESS_STATE`, `GH_REPO` and
  `TARGET_REPO` from harness.env before the environment, so a tick cannot choose them from its own;
  harness.env itself it finds through `HARNESS_HOME`, which comes from the environment.
  No option sets any of these. Under no tick it exits 2, as it does for the supervisor, which takes
  no leases. A tick runs as the harness's own user, so it can still write a slot record of its own
  and raise its class: each device's `[leases.max_class]` caps what a client can raise it to
  ([`docs/FLEET.md`](FLEET.md), What fleet does not protect against).
- **Where.** The devices are fleet.toml's (`FLEET_CONFIG`, else `$HARNESS_INSTANCE_DIR/fleet.toml`),
  else this host's own fleetd at its default socket. A `gpu` or `cpu` lease is taken only on a
  `local` device; other kinds also on devices with `auto = true`. Each device is scored by its
  load per slot of the matching resources, held and waiting; a device on this host also counts
  the live ticks of every project's slot files on this host ([Projects folder](#projects-folder)),
  the asking tick's own aside, since fleetd sees only leases. Devices on this host are asked
  first, as nothing need be moved to them, unless their score exceeds the best other device's by
  more than `PLACE_LOCAL_MARGIN`; then the rest by score, ties broken at random. A device that is busy passes the request on to the next, and when every
  one is busy the best is waited on, for a quarter of the wait at a time and at most a minute,
  placed again after each. It goes on waiting on the same device while that device answers, so it
  keeps the age the device remembers for it; a device that fails while it is waited on passes the
  wait to the next.
- **Waiting is bounded** by `--wait`, else `LEASE_WAIT_S`, else 300 seconds. When it runs out the
  tick should not wait on: `harness lease run` adds the line `waiting on <kind>` to the Harness trace
  block of the tick's claim comment (best effort, through `gh`; only a comment the token's own
  account wrote, never a stranger's copy of its claim line), and exits 75 with a line on stderr,
  `harness lease: pause: …`, that tells the tick to post the pause with the resume recipe and end,
  which frees its seat and its budget.
- **After the grant** it runs `$HARNESS_HOME/libexec/usage-ok.sh`, and with `--expect S` it checks
  that the tick has `S` seconds of budget left before its five-minute wrap-up (`TICK_BUDGET_MIN`, or
  `LONG_TICK_BUDGET_MIN` when the issue carries `LONG_LABEL`, counted from the tick's start). When
  either refuses, it gives the lease back without running the command and exits 75, as above. It
  then renews the lease once, so the command starts with the whole TTL ahead; a lease that ended
  meanwhile exits 75 too.
- **The command** runs under a keeper, `harness lease keep`, which leads a process group of its own
  that the command runs in, with the grant's environment added
  (`CUDA_VISIBLE_DEVICES` or `DOCKER_HOST` as the resource sets them, `FLEET_LEASE_GEN`,
  `FLEET_LEASE_SLOT`, `FLEET_LEASE_RESOURCE`), after the hub has checked it. `harness lease run`
  renews the lease while the command runs and fences it as [`docs/FLEET.md`](FLEET.md) says: once
  renewals have failed for half the lease's TTL, or the lease is lost, it sends the group TERM and
  then KILL and exits 76; a renewal refused at the resource's `max_hold_s` does the same at once.
  When the command exits, whatever it left in its group is stopped the same way, the lease is
  released, and `harness lease run` exits with the command's status (128 plus the signal for one
  that died of a signal). TERM, INT and HUP sent to `harness lease run` are passed on to the group.
  If `harness lease run` itself dies, killed with the tick's session, by a tool's timeout or by the
  OOM killer, the keeper kills the command's whole group: on Linux the kernel tells it the moment
  its parent dies, elsewhere it sees within a fifth of a second that its parent has changed. The
  keeper starts the command only once the device has been told its group, and the device that
  granted the lease, when it is this host and has `/proc`, keeps the slot held while that group
  runs, for at most one TTL past the lease's expiry. If the keeper itself is killed,
  `harness lease run` stops the group and exits 76 with its `fenced:` line.
- **Its outcomes are its stderr lines.** A command can exit 75 or 76 itself, as some do for a
  temporary failure, so the codes alone do not say what happened: `harness lease run` writes
  `harness lease: pause: …` when it exits 75 and `harness lease: fenced: …` when it exits 76, and
  a tick reads those lines.
- **A command that leaves its group escapes it.** A child that calls `setsid`, or a container that
  `docker run -d` starts, is stopped neither by the keeper nor by the fence. Run containers in the
  foreground (`docker run --rm` without `-d`) under a lease.
- **Host state.** Each lease is recorded under its holder, `$HARNESS_STATE/leases/slot<n>/<lease>.json`
  (`tick-<pid>-<start>/` on a fleet device), mode 0600: the device, the lease id, its token, the
  keeper's pid and start time, and those of the `harness lease run` that renews it. When a tick
  ends, the runner runs `harness lease release --slot <n>` if the slot has any: it stops each
  recorded command's whole group, TERM and then KILL, and releases its lease only once no process
  of the group is left; a group that will not go keeps its record and its slot. Each `harness lease
  run` first does the same for every record whose renewer is gone (`harness lease release --gone`),
  which is what cleans up after a tick fleetd started, for which there is no runner. On the tick's
  own host fleetd also stops renewing a lease once its tick is gone, so a command left behind
  fences itself even without either.

- **Quiet hosts.** A `quiet` lease keeps builds off its host while a timing read runs there
  ([`docs/FLEET.md`](FLEET.md), Leases): the device waits, at most its `quiet_wait_s`, for the
  builds it already runs to end, and refuses new ones, which the hub then places on another host.
  `QUIET_HOSTS_MAX` caps how many hosts may hold or wait for a quiet lease at once, among the
  devices the hub places on, this host's own quiet lease counted with the rest; a quiet lease past
  it gets no slot and pauses as above. It is read from harness.env before the environment, as the
  holder's identity is, so a tick cannot lift it.
- **Records.** Every lease `harness lease run` held, and every acquire that got no slot, is
  appended to `$HARNESS_STATE/records/<UTC date>.jsonl` (see [Records](#records)).

| Key | Default | Meaning |
|---|---|---|
| `LEASE_WAIT_S` | 300 | how long `harness lease run` waits for a slot when `--wait` is not given |
| `QUIET_HOSTS_MAX` | none | the most hosts that hold or wait for a quiet lease at once; unset, no cap. From harness.env first |
| `PLACE_LOCAL_MARGIN` | 1 | how much more load per slot this host's device may carry, its ticks counted, than the best other device and still be asked first, for leases and jobs; a number of at least 0, else the default |

## Jobs

A job is fixed work a fleet device's runner does on a commit the tick has pushed: the device's
operator defines each runner (`[runners.<name>]`, [`docs/FLEET.md`](FLEET.md)), and a job only
fills in its named parameters. It runs under a lease on the device's own resource, so a card that
frees takes the next job, whichever issue or project queued it, and the tick does its own host
work meanwhile.

Nothing in the core's `bin/` or prompts calls `harness job` yet: an instance's prompts adopt it
for the work its devices' runners do. A tick that has pushed its issue branch might run, say:

```bash
job=$(harness job submit --runner arm --param arm=identity-3 \
        --ref "$(git rev-parse HEAD)" --deadline 3600 | jq -r .job)
make check                                  # its own host work, meanwhile
harness job wait "$job" --artifacts out/ > out/job.json
```

```text
harness job submit --runner R [--param KEY=VALUE]... --ref COMMIT --deadline S [--kind K] [--match COND]...
harness job status JOB [--artifacts DIR]
harness job wait   JOB [--artifacts DIR]
harness job cancel JOB
```

- **The holder is the tick, from its records,** exactly as for `harness lease run`: its slot file
  or fleetd's tick file, its kind as the class, its claim as the issue, harness.env's repository as
  the project. Outside a tick `submit` exits 2.
- **The commit** is the full 40- or 64-digit id of a commit one of the runner's `allow_refs`
  (`refs/heads/*` by default) reaches: push the issue branch first, then pass `git rev-parse
  HEAD`. A name such as `HEAD` or a branch is refused before anything is asked, and a commit no
  allowed ref reaches never runs.
- **Placement.** `--kind` (default `gpu`) and `--match` describe the resources the runner takes,
  for placement only: the hub asks the devices in the leases' order, this host first unless its
  ticks load it past `PLACE_LOCAL_MARGIN`, then the least load per slot of such resources, then
  any other device that answered, until one has the runner and queues it. Build and docker jobs
  skip a host that is quiet, and a quiet job keeps to `QUIET_HOSTS_MAX` as a quiet lease does.
  `--deadline S` drops it if it has not started within `S` seconds.
- **Moving.** While `status` or `wait` finds a job still queued, it moves it to another device
  that has a matching slot free: it submits it there first, with the same key, so a retried
  submit names the same job, and only then cancels it where it waited; `wait` looks every 5
  seconds. A device without the runner, or one that refuses it, leaves the job where it was,
  untouched. It looks at the job once more just before the cancel: if it has started where it
  was, the copy is cancelled instead. One that starts in the instant between that look and the
  cancel is stopped where it was and runs on in its copy, so the job is never stopped in both
  places, though it may have run there in part. A cancel that fails leaves the original noted in
  the job's file, and each later `status` or `wait` cancels it again until it goes. A job nothing
  polls stays where it was queued. `status` and `wait` prune old job files too.
- **Host state.** Job files and their records' markers untouched for the fourteen days records
  are kept are deleted at the next `submit`. Each job gets this host's own id, `h-<unix>-<16 hex>`, which `submit` prints
  as `job`, and is recorded in `$HARNESS_STATE/jobs/<id>.json`, mode 0600: what it asked for, so it
  can be placed again, its device, the device's id for it and the token that cancels it. `status`,
  `wait` and `cancel` take that id, name only jobs recorded there, and exit 2 for any other. A job outlives the tick that queued it:
  a later tick of the same state can collect its result, which its device keeps for its
  `session_retention_s`.
- **Results.** Each subcommand prints one JSON object: `job`, `device`, `device_job`, `runner`, `phase`
  (`queued`, `running`, `ended`), `state`, `exit_code`, `record` (`wait_s`, `run_s`, `resource`,
  `slot`), and, once the job has ended, `log_tail` (its last 64 KiB of output, `log_cut` true when
  more came before), and `artifacts` (each `name` and `size_bytes`). `--artifacts DIR` writes each
  artifact into the existing `DIR` under its own name, which is never a path; a file already there
  is an error. `wait` exits with the job's own code, 128 + a signal, 124 when it timed out, 130 when
  cancelled and 125 when it failed or fleet did; the other subcommands exit 0, or 1 on a failure.
- **Records.** The first `status` or `wait` that sees a job ended appends it, once, to the day's
  records, however many look at once; the wait and run times its device reports are bounded by
  this host's own clock since the submit.

## Records

`$HARNESS_STATE/records/<UTC date>.jsonl` holds one JSON line for each lease `harness lease run`
held, each acquire that got no slot, and each job once it ended: `at`, `of` (`lease`, `unserved`,
`job`), `kind`, `device`, `resource`, `runner`, `project`, `issue`, `wait_s` and `busy_s`. Each
line is one append, so ticks writing at once never interleave. Fourteen days are kept, each file
capped at 8 MiB.

The dashboard reads the last seven days into daily summaries: busy time per resource and per
issue, jobs per runner with their wait and run times, and the quiet leases asked for, their wait
and how many got none. These are this host's own ticks' records. Each device keeps its own time
series of its resources as well, every holder's included, which `fleet records` reads (see
`FLEET_RECORDS_CMD` under [Dashboard sources](#dashboard-sources)).

## Queue count

`QUEUE_DEPTH_CMD` prints how many issues carrying `ISSUE_LABEL` a tick could claim, as one integer.
It runs with `GH_REPO`, `ISSUE_LABEL` (the label being counted), `WIP_LABEL`, `SIGNOFF_LABEL`,
`OPERATOR_LABEL`, `FIRST_LABEL`, `LOW_LABEL`, `LANE_LABEL` and, when the config sets it, `GH_TOKEN` in
its environment. The value is a command line that `tick.sh` splits on whitespace, without quoting, so
no path in it may contain a space. Unset, the launcher counts the open `ISSUE_LABEL` issues without
`WIP_LABEL` with `gh issue list`, run in `TARGET_REPO`, and the model lane and landing ticks stay off.
With the supervisor on, the count of `ISSUE_LABEL` also gets `QUEUE_TOTAL_FILE`, a path where it may
write how many open `ISSUE_LABEL` issues it listed, claimed ones included, as one integer; the
supervisor's queue event compares that number, which a claim never moves. `$HARNESS_BIN claimable`
and the `gh issue list` fallback write it; a count that does not leaves the event off.

`$HARNESS_BIN claimable` holds a `WIP_LABEL` issue while a claim comment names a live pid that no
later withdraw line names. Anyone can comment on a public repository, so it reads those lines only
in comments by the account its `gh` reads as (`GH_TOKEN`'s when the config sets it; GitHub marks them
`viewerDidAuthor`), or by a login `OPERATOR_LOGINS` names, and only as a line of its own, starting
`harness tick`, inside the comment's `<details><summary>Harness trace</summary>` block. A stranger's
claim line holds nothing and their withdraw line frees nothing. The supervisor posts as the tick
account too, so a comment under its heading is left out, and its bodies may hold neither
`harness tick` nor a `pid N`. A claim holds only while its pid is a live process of the user the
count runs as: ticks run as the harness's own user, so another user's process, and pid 1 or less,
is no tick's. Ticks post as gh's stored login, so the count is only right when that is the same
account; `bin/tick.sh check` says when it is not.

A count that fails or prints anything but an integer is an error, logged to `allocator.log` as
`ERROR queue count failed (label <l>: exit <n>, output '...', stderr '...')`. The launcher then counts
one claimable issue, so a GitHub outage does not stop every slot: the tick that starts ends early when
it finds nothing. A failed lane or landing count starts no lane or landing tick.

## Worktrees

A tick's worktree is the directory `$WORKTREE_ROOT/<name>-<issue>` (a name, a hyphen, the issue
number, as in `app-42`) on a `<BRANCH_PREFIX><issue>-<slug>` branch. `worktree-gc.sh` reads a
worktree's issue from its branch, else from the trailing number of its directory name, and never removes one that names no
issue. The dashboard reads the issue from the directory name the same way.

`harness pause-edits [--include-untracked] <worktree>` is how a tick pauses an issue's edits
(prompts/tick-core.md): the changes to tracked files, and with `--include-untracked` the untracked
files git does not ignore, become one `WIP: paused edits of #<n>` commit on the worktree's branch,
with no hook run, no signature and nothing pushed. Untracked files it leaves out it names. It
refuses a worktree outside `WORKTREE_ROOT` (it must be set), a branch that is not
`<BRANCH_PREFIX><issue>-<slug>`, a detached HEAD, unmerged paths, and a merge, cherry-pick,
revert, rebase or `git am` in progress, and commits nothing on a clean tree. A submodule keeps only
its recorded commit: edits inside it are not committed. The rule never to `git stash` lives in the
tick prompt; no tool stops a tick from running `git stash`.

`pr-sweep.sh` closes each open pull request on a `<BRANCH_PREFIX><issue>-<slug>` branch whose issue
is closed, with a comment that names the issue and the branch, posted as the account `GH_TOKEN`
belongs to. It sweeps only pull requests whose branch lives in `GH_REPO` itself: one from a fork is
left alone. A branch name with any character outside `A-Za-z0-9._/-` is skipped too, and logged
to `pr-sweep.log` without the name, since git allows a backtick or `@` in one that would turn the
comment into a mention or a link.

## Hooks

`harness_hook <name> [args]` returns 3 when the hook is absent. A hook whose name ends in `.sh` is
sourced into the caller's shell, with `set -u` lifted while it runs. Any other hook must be
executable. It runs under the host's timeout command (`with_timeout HOOK_TIMEOUT_S`) when the caller
sets that variable.

| Hook | Called | Contract |
|---|---|---|
| `hooks/env.sh` | sourced by `tick.sh` after the config, in launcher and runner mode (not in `check`) | what it exports reaches every tick; a non-zero status is logged once as `hooks/env.sh failed (exit N); ticks run without it` |
| `hooks/hold` | executed with no arguments, under `HOLD_TIMEOUT_S` (default 5 s), when the launcher starts, when a runner starts, before each chained tick and while a retry waits | exit 0 means held: the launcher starts nothing, runners chain nothing and a retry waits. The first line of stdout is the reason, logged as `held: <reason>` once until the state changes. Any other exit, or a timeout, means not held. A claim that a retry gave up while held is kept in `$HARNESS_STATE/locks/hold-released`; when the hold ends it moves to `resume-first`, logged as `hold ended; the claims it released resume first: #<n> ...`; until a tick claims one, or for an hour at most, the launcher wants a tick for each and the lane line of every work or lane tick names them |
| `hooks/worktree-busy` | executed by `worktree-gc.sh` with no arguments, under `WORKTREE_BUSY_TIMEOUT_S` (default 30 s) | prints paths in use, one a line (for example what containers mount, or the trees a queued run still names while its holder lives); a worktree that holds one of them is kept. A non-zero exit or a timeout removes nothing |
| `hooks/worktree-remove` | executed by `worktree-gc.sh --apply` with every removed worktree's path | removes what `git worktree remove --force` could not, such as root-owned files or copies elsewhere; its output and status are ignored |

The templates ship `hooks/env.sh.example` and `hooks/hold.example`. Copy them without the
`.example` suffix to turn them on, and keep `hold` executable.

## Prompt composition

Each tick's prompt is built in this order:

1. the lane line (below), then a blank line;
2. `$HARNESS_HOME/prompts/tick-core.md`, the rails every tick follows;
3. a `## This installation` heading;
4. `$HARNESS_INSTANCE_DIR/prompts/tick.md`.

The installation's section may narrow the core rails, never loosen them. The core prompt tells the
tick to read the instance's `prompts/glossary.md` and `prompts/public-record.md` when they exist, and
never to read `harness.env`.

In both files, `{{KEY}}` is replaced by that key's value from the config, with newlines turned into
spaces. The replacement escapes the value for `sed` and never `eval`s it. Only these keys are
replaced, and an unset key becomes empty:

`GH_REPO ISSUE_LABEL WIP_LABEL READY_LABEL SIGNOFF_LABEL OPERATOR_LABEL LONG_LABEL LANE_LABEL TICK_BUDGET_MIN LONG_TICK_BUDGET_MIN USAGE_CEILING_PCT`

## The lane line

The prompt's first line tells the tick which issues it may claim:

| Line | When |
|---|---|
| `This tick runs on <model>.` | the model lane is off |
| `This tick runs on <model>: never claim an issue labelled <LANE_LABEL>; those are worked on the model lane.` | the lane is on and this tick is not a lane tick |
| `This tick runs on <LANE_MODEL>, the model lane: claim only an issue labelled <LANE_LABEL>. ...` | claimable lane issues outnumber the young lane ticks |
| `This tick runs on <model>. <LANE_MODEL> cannot run now, on its usage limit or windows, so an issue labelled <LANE_LABEL> may be claimed too.` | `LANE_MODEL` is cooling down, or its agent's windows allow no tick |
| `This tick is the merge slot's landing tick: claim only an issue labelled <READY_LABEL>. ...` | a landing tick started past the usage width while every allowed slot is held |

A retry (Connection errors, above) appends `A connection error ended this tick's previous attempt.
Its claim on #<n> is still this tick's: resume it from its recorded state, and claim nothing else.`
when the attempt held a claim. After a hold, a work or lane tick appends `A hold released the claims
on #<n> ...: among the issues you may claim, resume those first.`

A directive's `focus` and `avoid` append `The supervisor asks: among the issues you may claim,
prefer #<n>, ...` and `The supervisor asks: do not claim #<n>, ...` to whichever line applies.

The lane is on only when both `LANE_MODEL` and `LANE_LABEL` are set, it needs `QUEUE_DEPTH_CMD`
to count lane issues, and the lane's agent needs room under its usage windows. The launcher
recognises a lane or landing tick by its slot file's `kind`.

## Lint rules

`"$HARNESS_BIN" lint` always applies the core rules: `harness-path` (any path under
`WORKTREE_ROOT`, `HARNESS_HOME` or `HARNESS_STATE`), `host-path`, `host-address`, `process-id`,
`harness-file`, `tick-aside`, `container-tmp`, `operator-stamp`, `operator-voice` (a body that opens
with `Operator`, which a later tick would read as the operator's ruling, since ticks post with the
operator's token), and the `label-mention` warning for the harness labels (`WIP_LABEL` through
`LOW_LABEL`, as set in the environment). It reads these
settings from its environment, not from `harness.env`.

The installation's rules come from `PUBLIC_RECORD_RULES` when that is set, else from
`$HARNESS_INSTANCE_DIR/lint_rules.json` when that file exists:

```json
{
  "version_words": ["SDK"],
  "labels": ["ai:plan"],
  "rules": [
    {"id": "scratch-path", "pattern": "\\bscratch-runs/", "hint": "cite the repository path instead"},
    {"id": "device-slot", "pattern": "\\bdevice slot ?\\d\\b", "hint": "state the condition", "prose": true},
    {"id": "shorthand-target", "pattern": "\\bT[1-9]\\b", "hint": "name the target", "blocking": false}
  ]
}
```

- `version_words`: words after which a dotted quad reads as a version rather than an address. They
  are added to `v` and `version`.
- `labels`: more labels to warn on in prose.
- `rules`: each entry needs a non-empty `id`, `pattern` (a regex in Python's `re`
  syntax, look-around included) and `hint`. `\w`, `\W`, `\b` and `\B` keep Python's meaning: a
  word character is a letter, a digit or `_`, never a combining mark or a joiner. A bracket class
  may not hold `--`, `&&` or `~~` unescaped. A search that exhausts its backtracking budget blocks
  the line. `blocking`
  defaults to true, and false makes the rule a warning. `prose` defaults to false. A prose rule is
  skipped inside a closed fenced code block, and every other rule applies there too. A rule with a
  core rule's `id` replaces that core rule.

The lint fails closed. When `PUBLIC_RECORD_RULES` names a file that is missing, is not JSON, has an
unknown key, or has a malformed rule or regex, the lint prints the reason and exits 2, so nothing
gets posted. When the instance directory exists but holds no `lint_rules.json`, the lint applies
only the core rules and warns on stderr on every run. `--self-test` uses the core rules only. Exit
codes: 0 clean (warnings allowed), 1 blocking findings, 2 usage, rules file or fetch error.

## Dashboard sources

Every source below is optional. While its keys are empty, its panel stays off the page.

| Key | Panel |
|---|---|
| `DASHBOARD_TITLE` | the page title (default `Harness status`) |
| `RESOURCE_STATUS_CMD` | shared devices: slots, holders, waits. Split shell-style and run without a shell |
| `DEVICE_PROBE_CMD` | the device row of each machine, under a 5 s timeout. Split shell-style and run without a shell on this host. On each remote host ssh hands it to the remote user's shell, as one command whose words are each quoted, so that shell runs the same words and expands nothing in them. A probe that needs a shell names one: `sh -c '...'` |
| `RUN_QUEUE_GLOB`, `RUN_QUEUE_HOLDER`, `RUN_QUEUE_STOP_WORDS`, `RUN_QUEUE_LOG` | run queues on the flow board |
| `BUILD_LOCK_DIR`, `BUILD_LOCK_LOCAL`, `BUILD_LOCK_REMOTE`, `BUILD_LOCK_NAMES` | build lanes on the flow board |
| `FLEET_STATUS_CMD` | Devices and Agent sessions, from `fleet status --json` (or `fleet sessions --json`, which gives the sessions only) every 30 s (`--fleet-interval`). Split shell-style and run without a shell, with `HARNESS_HOME`, `HARNESS_INSTANCE_DIR` and any `FLEET_CONFIG` in its environment as a tick's fleet has them, so a plain `fleet status --json` reads the instance's fleet.toml |
| `FLEET_RECORDS_CMD` | Records: each resource's busy time from `fleet records --json`, such as `fleet records --json --hours 6`, every 300 s (`--records-interval`) and on `--once`, run as `FLEET_STATUS_CMD` is. The panel also shows when only [Records](#records) of this host exist |
| `FLEET_LEASES_CMD` | Fleet leases: each device's resources (held of slots, waiting, longest hold) and each lease held (resource, slot, holder, expiry, kept past it), from `fleet leases --json`, every 30 s, run as `FLEET_STATUS_CMD` is. A holder shows as its hash; `fleet leases --json --detail`, which asks with the lease role, also shows its project and issue |
| `FLEET_JOBS_CMD` | Jobs: fleet's jobs beside this host's job files, from a command printing the [jobs document](#fleet_jobs_cmd-output), every 30 s, run as `FLEET_STATUS_CMD` is. The panel shows this host's job files alone without it |

The live ticks are those `harness ticks` lists, with the agent, model and kind each slot file names.
The usage panel weighs each agent's windows as `harness usage` does, from the model list
(`state/tick-model`, else `TICK_MODELS`), `LANE_MODEL` while `LANE_LABEL` is set, `TICK_AGENT`,
`MAX_SLOTS`, `TICK_WIDTH`, `MODEL_COOLDOWN_S` and every `USAGE_*` and `AGENT_*` key, read from
harness.env as above (expanded as a path key is) and else from the environment. Building the page
never runs a `USAGE_FETCH` command or a built-in fetch: the seats' readings are the launcher's to
refresh. It cannot tell whether the
launcher wants a lane tick, so its pool is shown as at most the cap it gives. With
`AGENT_ACCOUNTS_DIR` set, the Accounts panel lists each account folder, and agy's one sign-in
(`agy@<name>` once a marker names it, else `agy@default` where agy is installed), worst first, in one table whose columns
are Account, State, Sign-in, Plan, Usage, Cap and Detail, with its state as
`khemoo accounts` gives it (`ending` and `no-reading` warnings, `ended` and `signed-out` critical, with what made it
limited or where it is busy), its sign-in as last checked (with why where it cannot be told, as agy's), `ends in N days`
where the CLI gives an end, its plan, its cap, its usage windows (each a compact meter with its use and its reset, agy's
by group: `Gemini 5-hour`, `Other weekly`) and its reading; a seat whose fetch has written nothing
yet reads `no reading yet`. Each account of the snapshot's `accounts` carries `state`, `days_left`,
`plan` and `windows`. The page never asks an agent's CLI; only the dashboard's background collector
does, every 5 minutes, and once on `--once`: a thread that wakes each minute checks again, one at a time and at most 20 a
round, each account whose kept check is 5 minutes old, as `harness accounts` does (with only the
variables **Sign-in** lists and the 20 s timeout). It takes the accounts' lock for each check
alone, so `khemoo accounts login` and `remove` wait on one CLI at most, and passes over an account
while a launcher or khemoo holds the lock. The same thread then runs, as `khemoo accounts` does, the
fetch of each account's and agy's reading that is missing or past `USAGE_MAX_AGE`, at most 30 s in
all, so the launcher, which refreshes only the seats of its lists, is not needed for the others. So
the page shows a sign-out, an end or any account's usage without waiting for a tick. Its age, and
why a check or a fetch could not be made, show as the `accounts` source.

The page opens on an overview: the headline figures (ticks live, claimable, the pool, the account
whose sign-in ends soonest, each seat's usage, and under the seats a row per agent of every account
and agy's sign-in the seats leave out, each with its fullest window and when its sign-in ends) and
an Attention list of what needs the operator now, worst first: a slot whose newest tick
exited non-zero within the history window, the harness's pause, a `hooks/hold` hold (the launcher
keeps its reason in `$HARNESS_STATE/held` while it lasts), a host or project pause, an account signed out, whose
sign-in has ended or ends within 7 days, each with the command that signs it in again
(`khemoo accounts login <agent>@<name>`), a seat signed out, a fleet device that cannot be asked (one line when this host's own
network is down), a machine down, an issue the release holds for a reason other than waiting on a
dependency or the cap, and an issue parked for an operator. A sidebar (a segmented control on a
narrow screen) switches between the detail views: Ticks, Queue, Projects, Seats, Devices, Leases,
Jobs, Records, Accounts, Supervisor, Flow and Logs; a view whose sources are off is not listed.
Without scripts the page shows every view, stacked, and the links scroll to them.

The Seats panel lists each agent and account seat: its live ticks against its cap, the host's
`SEAT_SHARE_<seat>` and `SEAT_CAP_<seat>` of it, its usage windows, its sign-in and its reading.
With `HARNESS_PROJECTS_DIR` set, its live ticks are the host's, every project's, and the Projects
panel lists each project of the folder: its live work ticks against its weight, its pause and
hold, its claimable count as its allocator last logged it, and its issue release's last decision
(the issues queued, implementing of the cap, and each held issue with why), which the release
keeps in `$HARNESS_STATE/release/last.json` at each firing. With `HARNESS_PROJECTS_DIR` set, the
dashboard also reads every project's GitHub, each with the repository and labels its own
`harness.env` names (`GH_REPO`, else derived from `TARGET_REPO`) through the dashboard's own `gh`
and token, the same queries a single instance makes; its own project keeps the options it was
started with. A project's queue is grouped by its labels against the claims and live ticks of its
own state. A project whose read fails keeps its last read with its error, and the others' reads
are kept; only its own project's failure fails the GitHub source. Every issue of
`queue.groups`, every landing, PR and flow card carries its `project` (null without a projects
folder) and `repo`; `queue.groups`, `queue.counts`, `queue.claimable_count`, `landings` and
`pulls` hold every project's, and `queue.projects` lists each project's repository, labels,
counts, read time and error. The flow board, `harness.waiting_count` and the ticks stay the own
project's. On the page each such row and card carries `data-project`, and with more than one
project its number shows after the project's name. The Jobs panel lists this host's job
files (`$HARNESS_STATE/jobs`), never their cancel tokens, queued, running and recent, each with
its exit, wait and run once fleet reports them. A snapshot key appears only with its source:
`projects`, `fleet_leases` and `jobs` with theirs, `release` once the release has fired, `hold`
while a hold lasts and `failed_ticks` while a slot's newest tick failed.

The host-health and stall panels appear when `$HARNESS_STATE/host_health.tsv` and
`$HARNESS_STATE/stalls.log` exist. The instance's own scripts write them. `host_health.tsv` has
tab-separated `time host connect_s upload_mb_s load1 nproc gpu_util_pct gpu_mem_used_mb status`
columns. `stalls.log` has `<UTC> STALL <kind> <key> <detail>` lines.

### `FLEET_STATUS_CMD` output

The document must carry `version` 1 and the fields [`docs/FLEET.md`](FLEET.md) gives, each of its
type; anything else is a failed read, and the panels keep the last good one. fleet exits 1 when a
device failed, with the document complete, so the document decides. The Devices panel shows each
device's transport, reachability or error, CPU, load, memory, GPUs and each adapter's running and
maximum dispatched sessions. The Agent sessions panel shows each session's device, adapter and
model, pid (else id), state, age, workdir, and its issue: the `issue` label, else the worktree its
workdir lies in. Every string from fleet goes through the dashboard's redaction. The command runs
without any variable whose name holds `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `API_KEY`,
`PRIVATE_KEY` or `CREDENTIAL`, in any case, and its stdout is capped at 8 MiB: past that it is
killed and the read fails. When a device could not be asked, the dashboard runs `harness net`
(`HARNESS_BIN net`, under 10 s, with harness.env's `NET_CHECK`); when that exits 1, this host's own network is down, and every
device that could not be asked shows `unreachable (local network)`, greyed, not as a failed device.

### `FLEET_RECORDS_CMD` output

The document is `fleet records --json`'s ([`docs/FLEET.md`](FLEET.md)), version 1, decoded as fleet
writes it: every name in it is one fleet validated. The snapshot's `records` holds each resource
of each device with `held_s` (a slot was held), `used_s` (its card was in use at 50 % or more,
`null` for a resource without a card) and `sampled_s` over `window_s`, each device that could not
be asked in `errors`, and the daily summaries in `days`. `harness dashboard --once` prints it, so
it reports each card's busy time over the last 6 h, this host's included when its own fleetd is in
the registry. Without `FLEET_RECORDS_CMD` and without records the snapshot has no `records` key.

### `FLEET_JOBS_CMD` output

`{"version": 1, "generated_at": <unix>, "devices": [{"name", "ok", "error", "jobs"}]}`, the
devices in registry order, each device's `jobs` the `JobInfo` list fleetd's `jobs` request
answers ([`docs/FLEET.md`](FLEET.md)), and `error` set, with `jobs` empty, for a device that could
not be asked. It is decoded as strictly as `fleet leases --json`; anything else is a failed read
that keeps the last good one. A job of this host's is matched to its device's entry by device and
job id.

### `RESOURCE_STATUS_CMD` output

One fact a line. A line that matches no form below is shown as unparsed.

```
remote device: <user@host> (slots <a>-<b>)          slots a..b live on that host
harness ticks: <host> <host> only, ...              the hosts harness ticks are kept to
local device: off ...                               this host's device takes no runs
slot <n> free
slot <n> HELD|ORPHAN <holder> <pid> <since> [tags...] (alive|pid dead)
device HELD|ORPHAN <holder> <pid> <since> [tags...] (alive|pid dead)
operator priority: <issue> <issue> ...
wait whole-device|whole-pool|single-slot issue <n> for <m> min [(<reason>)]
```

`card` and `host` are accepted for `device` in the `remote` and `local` lines, and `whole-card` for
`whole-device`. `<holder>` is an issue number or a name. A `domain=<n>` tag is shown as the slot's
domain. The tags `remote-all`, `held-for-all`, `exclusive` and `reserved-for-all` mark a hold on every
slot.

### `DEVICE_PROBE_CMD` output

```
<name>, <utilisation %>, <memory used MiB>, <memory total MiB>
<pid>, <memory MiB>, <process name>
...
```

The first line describes the device. Each further line is a process using it. Fields are
comma-separated, and a process name may contain commas. For an NVIDIA card, two queries joined by a
shell the probe names itself:

```
DEVICE_PROBE_CMD="sh -c 'nvidia-smi --query-gpu=name,utilization.gpu,memory.used,memory.total --format=csv,noheader,nounits | head -1; nvidia-smi --query-compute-apps=pid,used_memory,process_name --format=csv,noheader,nounits'"
```

### Run queues

A run queue is a process (its holder) that waits for a device and then runs a series of jobs,
writing what happens to a run directory. `RUN_QUEUE_GLOB` matches run directories (`~` is
expanded). Only directories written in the last 6 hours are read. A directory's parent is its
packet, and an issue number in the packet's name (`<YYYY-MM-DD>-<issue>-...`) ties it to the issue.
Each directory holds:

- the queue log, `RUN_QUEUE_LOG` (default `queue.log`): a `holder <pid> start ... want=<w>` line,
  then `<UTC> <answer>` lines, the device's answers to the holder. Trailing `BUSY <reason>` answers
  make the busy streak, and an `ACQUIRED` answer's `remote=<host>` names the host it got.
- `status`: `<job> start <UTC> ... host=<host>` while a job runs, until the job's end line or a line
  that starts with one of `RUN_QUEUE_STOP_WORDS`. A job ends with `<job> rc=<n> end`,
  `<job> void<n>: ...` (abandoned, with reason number n), `<job> skipped: ...`, or `<job> up failed`,
  `<job> sidecar failed` or `<job> no sidecar` (its environment did not come up). It also holds
  `granted: ...` lines, where `DOCKER_HOST=ssh://<host>` names the granted host (else this one), and
  `RELEASED <queue> <UTC>` as the last line once the queue ends.

The queue is live while its holder pid lives and, when `RUN_QUEUE_HOLDER` is set, while one of the
holder's first three arguments contains that word. When the packet name has no issue, an
`--issue <n>` argument of the holder supplies it.

### Build locks

`<BUILD_LOCK_DIR>/<BUILD_LOCK_LOCAL>` is this host's build lock. `<BUILD_LOCK_DIR>/<BUILD_LOCK_REMOTE>`
is a remote host's, with `{name}` replaced by the host's name from `BUILD_LOCK_NAMES`
(`<user@host>=<name> ...`). `BUILD_LOCK_DIR` defaults to `/tmp`. The holder is the pid written in
the lock file (`pid <n>, <tree>, ...`) while it lives. The waiters are the blocked entries that
`lslocks` reports for the file.
