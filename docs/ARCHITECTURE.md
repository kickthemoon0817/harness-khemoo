# Architecture

## Design constraints

The harness works under four constraints, and every design choice follows from them:

1. **A tick can die at any moment** — network drop, rate limit, a crash. Nothing may be
   corrupted by a tick that never returns.
2. **Ticks run in parallel and cannot talk to each other.** Coordination has to happen through
   the filesystem and GitHub, not through shared memory.
3. **API budget is finite and shared with the human.** The harness must yield rather than
   starve its owner.
4. **All durable state must be human-inspectable.** If the only record of what happened is in
   a model's context, the run is unauditable.

## Components

### Launcher (`tick.sh`, no arguments)

Decides how many ticks should exist right now, then spawns that many runners. It is stateless:
every firing recomputes the answer from scratch, so a missed firing costs nothing and a
duplicate firing is harmless.

Ordered cheapest-first because it runs every couple of minutes:

1. Exit if the harness is paused (`state/paused`, or no live cron line) or the instance's
   `hooks/hold` says it is held.
2. Exit if the instance is incomplete (`docs/INSTANCE.md`), logging it at most hourly. With
   `QUEUED_LABEL` set, release the queued issues whose time has come (`harness release`).
   With `SUPERVISOR=1`, send TERM to a stopped tick whose grace ended, start a supervisor tick
   when one is due, and exit inside the directive's pause or before its `wake_at`.
3. Count held slot locks. If none are free, exit — no API calls at all.
4. Refresh each agent's usage reading only if it is older than `USAGE_REFRESH_AFTER`.
5. Map each agent's windows to its cap, and sum the caps into the pool's. A directive's `width` lowers it.
   With every cap at 0 and a reset ahead, nothing starts before it; the launcher says so once.
6. Ask GitHub how many labeled issues are unclaimed (`QUEUE_DEPTH_CMD`, e.g. `$HARNESS_BIN claimable`).
7. `spawn = clamp(allowed − busy, 0, unclaimed)`, plus a rate-limited heartbeat when the queue
   is empty.

### Host launcher (`tick.sh`, with `HARNESS_PROJECTS_DIR`)

One launcher serves every project of a host, each an instance of its own in the folder
`HARNESS_PROJECTS_DIR` names. It reads no instance itself. Under its lock, each firing:

1. Exits if `host.env` pauses the host.
2. Runs each project's launcher (`tick.sh plan`) from the host's own environment, which goes as far
   as the steps above go, then prints how many work ticks it could start, its width and the cap of
   each seat it could run on, instead of starting them. Each project's pause, hold, supervisor,
   issue release and landing tick stay its own.
3. Splits the ticks (`harness host split`): one at a time, to the project with the lowest
   `running / weight` that still offers one and lists a seat with room, a tie broken at random.
   A seat's room is the project's cap for it less the host's ticks on it, every project's, scanned
   from their slot files.
4. Starts each project's runners from the host's environment, so no project's settings reach another.

Fairness comes from the live ticks alone: there are no counters, so a missed firing costs nothing.
Weights are the operator's, in `host.env`. A runner's chain boundary asks the split again and may
hand the runner to another project. The supervisor stays one per project: its directive narrows
one instance's model list and width, and it acts on one repository's issues, so a host-wide one
would need a directive across projects, which the weights the operator sets stand in for. With
`HARNESS_PROJECTS_DIR` unset, none of this runs: the launcher is the instance's own, and its state
the instance's.

### Runner (`tick.sh runner <max> <delay>`)

Sleeps for its stagger, takes the first free slot's lock (`harness lock`), and runs an agent CLI (Claude Code,
Codex or agy, the Antigravity CLI) with the composed prompt on stdin, as one stream-json line for
agy: the lane line, `prompts/tick-core.md`, then the instance's `prompts/tick.md`. If no slot is
free it exits silently — losing the race is a normal outcome, not an error.

The runner starts every tick as its own child and records it in its slot's
`state/locks/slot<n>.tick`: pid, start time, agent (with its account, when it runs on one), model
and kind (work, lane or landing). A tick is
live while its pid has that start time, so a reused pid is never mistaken for one, and a slot holds
one tick at most, so a tool child that outlives its tick is never a second. Only one that left the
tick's process group (`setsid`) can: the runner stops the rest of the group when the tick ends. `harness ticks` counts
live ticks from these files, and `harness tick-pid` gives a claim to the first ancestor a slot
file records; on a device, to the process fleetd started. Both read only a process's start time
(`/proc/<pid>/stat` on Linux), which stays readable for an agent CLI that marks itself
non-dumpable, as the release Codex CLI does. Two
installations on one host, and an operator's own agent sessions, stay out of each other's counts;
the projects of one projects folder count each other's ticks toward the seats they share.

With `FLEET_DISPATCH=1` the runner hands the same prompt to `fleet dispatch --wait` on stdin
instead ([`docs/FLEET.md`](FLEET.md)). The slot, the model order, the cooldown and chaining stay
here: fleet only places the agent on a device and returns its output and exit status, so a tick
reads the same whichever device ran it.

A runner keeps its slot and chains: when a tick ends, it re-reads usage and the queue and starts
the next tick at once on a fresh context, so work finished early is followed immediately rather
than at the next cron firing. It stops when the queue is empty, usage no longer allows its slot, a
tick ended in under `CHAIN_MIN_TICK_S` (nothing claimable, or an error), after `MAX_CHAIN` ticks,
or when the harness is paused (cron line commented out, or `state/paused`) or held by `hooks/hold`.
Under a projects folder the boundary asks the host's split instead of its own queue and usage, and
the runner goes on in its project, becomes another project's runner, or stops.

Each tick runs on the best entry of the priority list (`state/tick-model`, else `TICK_MODELS`),
whose entries are `agent:model` across vendors, that is not cooling down and whose agent runs
fewer ticks than its usage windows allow. A tick that dies on its usage limit marks that entry in
`state/model-cooldown/` for `MODEL_COOLDOWN_S` and re-runs at once on the next entry, which may
be another agent's. An entry may also name one of the agent's accounts, `agent@account:model`: a
folder under `AGENT_ACCOUNTS_DIR` the owner signed in to by hand, which the tick runs with as the
agent's own config folder. Each account then counts as an agent of its own, with its own windows,
cap, running ticks and cooldowns, and one found signed out allows nothing; off, with no
`AGENT_ACCOUNTS_DIR`, none of it exists ([`docs/INSTANCE.md`](INSTANCE.md#accounts), which also
says why to read each provider's terms first).

The stagger exists because two ticks starting in the same second will read the same unclaimed
issue list and claim the same issue. Staggering is cheaper and more robust than a distributed
lock for this.

### Supervisor (`tick.sh supervisor`, with `SUPERVISOR=1`)

An agent decides the harness's direction and rhythm; the script keeps every hard rule. The
supervisor proposes and the harness disposes. The supervisor is a tick, not a daemon: the
launcher starts one when it is due, it reads one snapshot, answers, and ends. Nothing must stay up,
so the "no daemon" rule below stands, and a supervisor that is absent, late, wrong or dead leaves
the harness on its own formulas.

It is due when an event happened since its last run, or when `SUPERVISOR_INTERVAL_S` passed. The
events are:
- a tick ended non-zero, or a model hit its limit;
- a usage window reset;
- the queue changed: the open issues carrying `ISSUE_LABEL`, claimed ones included, from the same
  listing as the claimable count, so a claim and its label change nothing;
- a tick ran past the longest budget, or the instance logged a stall;
- an issue loops: claimed by three ticks in six hours with no label change, no PR naming it and no
  commit referencing it between the first and the third claim;
- an operator's `Operator` comment landed (a login in `OPERATOR_LOGINS`, else the repository's
  owner, a member or a collaborator: anyone can comment on a public repository);
- the human lifted a pause, or the directive expires within ten minutes.

It never starts sooner than `SUPERVISOR_MIN_INTERVAL_S` after its last start, waits that interval
doubled for each failed run in a row, and starts only while its entry is not cooling down and every
window of its agent is under the point where a running tick stands down. It needs no room under the
agent's cap: it is one short run outside the slots, and it is counted toward its agent as soon as it
starts. That exception covers the cap only: the stand-down point, a fresh reading and the cooldown
still hold, and the agent runs at most one tick past its cap, for one budget. At most one runs, under `state/locks/supervisor.lock`, recorded in
`state/locks/supervisor.tick`, within `SUPERVISOR_BUDGET_MIN`.

**Confinement.** The supervisor's agent runs with no tools:
- no shell, no file access, no web and no MCP server (the flags `docs/INSTANCE.md` lists per agent);
- an empty temporary working directory, and an environment that holds only what its CLI needs to
  sign in, nothing of `harness.env`;
- an agent whose CLI cannot be confined this way, agy today, is refused as `SUPERVISOR_MODEL`.

Its prompt is `prompts/supervisor-core.md` and the instance's `prompts/supervisor.md`, then the
output of `harness health --json`, all on stdin. The snapshot is bounded and holds usage, live
ticks, recent tick outcomes, the signals above, the queue, failing PRs of this repository's own
branches, this host, the directive and the supervisor's own runs, every string clipped and masked.
It answers with one JSON document, `{"directive": … | null, "github": […]}`, and `harness supervisor
answer` applies it:
- the directive through `harness directive apply`'s validation;
- at most five GitHub actions (a comment, a label change, a parked question), performed by the
  harness with `gh`, only on open issues carrying `ISSUE_LABEL`;
- a `label` action adds or removes only `FIRST_LABEL` and `LOW_LABEL`; `OPERATOR_LABEL` goes on only
  through `park`, with a question, and never comes off by the supervisor's hand: it is the human's hold;
  the lane, long-budget, sign-off, ready, claim and queue labels are never the supervisor's;
- every body masked, linted as a tick's comment is, and headed as the supervisor's, and none with a
  mention, a link, an image, HTML, an address or a closing keyword;
- at most `SUPERVISOR_MAX_PARKS_PER_DAY` parks a day;
- nothing at all when the answer's directive is refused.

A directive narrows or reorders what the configuration allows, never widens it:

| Field | Effect | Rail |
|---|---|---|
| `pause` | no tick starts and no runner chains until `until` | ends at the directive's expiry; only an operator's comment or the human lifting a pause ends it sooner |
| `wake_at` | the launcher starts nothing until then | a window reset, an operator's comment or the human lifting a pause ends it sooner, once and for good for that directive |
| `width` | at most this many ticks; 0 starts nothing new, a landing tick included | clamped to the configured width, then to what the usage windows allow |
| `models` | the entries to try, in this order | a subset or reordering of the configured list; any other entry is refused |
| `focus`, `avoid` | a sentence on each tick's lane line | changes what a tick prefers, never what it may claim |
| `notes` | one line to the tick working an issue, through `harness usage check`, as `SUPERVISOR (advisory) on #N: …` | shown once per tick; refused if it names an operator or starts as the harness's own notice |
| `stop` | TERM to the tick's own process group `SUPERVISOR_STOP_GRACE_S` after a directive first named it, which naming it again does not put off; its runner writes the trailer (`exit=143`) and chains as usual; its issue is avoided while the directive lasts | only a live tick of this installation whose start time still matches and that leads its own group; any other is refused and logged |

The usage ceiling and caps, claims, the merge lock, the token's handling, the lint and the human's
pause stay in the script, and the human's pause (`state/paused`, the cron line, `hooks/hold`)
always beats a directive. Every rail key (`SUPERVISOR_*`, the model list and widths, the labels,
`OPERATOR_LOGINS`) is read from `harness.env` alone, never from the environment. With no
directive, an expired one, or one that no longer validates against the configuration, the launcher
runs exactly its own formulas; an expired or invalid directive is logged once. A stored directive
no longer validates when:
- a model was removed from the list;
- its `applied_at` lies more than five minutes ahead;
- its expiry is past the longest directive;
- a stop's grace is shorter than `SUPERVISOR_STOP_GRACE_S`.

The directive is a plain file, `state/directive.json`, and every change to it, every GitHub action
and every refusal is a line in `state/logs/directive.log`, written before the directive is.

What remains: a tick runs as the same user as the harness, so a tick that ignored its prompt could
write `state/` itself, the directive included. The core prompt forbids it, and the directive's own
checks bound what such a file could do; only a separate user for ticks would close it.

### Slots

`state/locks/slotN.lock` locked without waiting (`harness lock take`, an `flock` on the open file
the runner's shell holds) for the lifetime of the tick process, which inherits the descriptor. Slots give three properties for free: a hard concurrency bound, an accurate live-tick
count (count the held locks), and automatic release on death — the kernel drops the lock when
the process exits, so a crashed tick never leaks a slot.

### Allocator

Keeps every usage window of every agent under `USAGE_CEILING_PCT` (90 %), leaving the last
tenth of each for the human. `harness usage` reads each agent's windows from its own source:
Claude Code's usage cache, the rate limits Codex records in its session rollouts, a normalized
file any fetch script can write, or none, where only the usage-limit cooldown gates the agent.
Each window maps to its own cap and the agent's smallest one wins, so a healthy 5-hour window
cannot mask an exhausted weekly one. A window steps down to half width, then one slot, then none,
and stops well under the ceiling, because the ticks already running keep spending until they end:
a window under a day fills several times faster, so it stops at 80 % and a longer one at 88 %.
With no fresh reading an agent starts nothing. The pool's cap is the agents' caps summed, at most
`TICK_WIDTH`, so when one vendor's windows fill the next vendor's entries take the pool. The
ceiling itself is held inside the ticks: each runs `harness usage check` for its own agent before
starting work and pauses two points under it, so its wind-down stays under it too.

Reading percentages rather than counting tokens keeps the harness honest about usage it did
not cause — the human's own sessions consume the same budget.

### Ownership by liveness

A lock held for a long session is fragile: if the holder dies, others cannot tell whether the
thing it guards is still in use. So the harness pairs a short lock, which serializes the
handoff, with a record of `issue PID timestamp` held for the session. `harness claim` (one tick per
issue) and `harness merge-lock` (one landing at a time) both work this way. Ownership is then testable
by anyone with `kill -0`, and a dead owner's record is taken over at once.

This is the single most important pattern in the harness: **ownership is proven by process
liveness, never by elapsed time.** The same rule governs the claim comments on issues, and it is
the rule to follow for any exclusive resource an instance manages (a device, a test host).

### Core and instance

The core knows nothing about the project. Its build, tests, devices and rules live in the
instance directory: `harness.env`, the installation's prompt, and optional hooks that the core calls
at fixed points (`hooks/env.sh` before ticks, `hooks/hold` before spawning or chaining,
`hooks/worktree-busy` and `hooks/worktree-remove` in worktree cleanup). Device policy, such as which
tick may use which machine and how a shared device is leased, belongs to the instance's prompt and
scripts. The dashboard shows it only through the status commands the instance configures.
`docs/INSTANCE.md` gives each contract.

### Issue queue as the work protocol

Issues are the queue, labels are the state machine (`ai` = queued, `ai:wip` = claimed), and PRs
are the output. Nothing about a run lives only in a tick's context: a claim is a label plus a
comment with a PID, progress is comments and evidence, results are PRs. A human can read the
entire history in the GitHub UI, and any tick can resume any other tick's work from it.

## Platforms

The harness diagnoses each host once, as a platform record: its OS family, its architecture and
the capabilities the harness relies on (`harness platform`, docs/INSTANCE.md). Behaviour branches on
a capability, never on the family. fleetd reports its device's record, so whatever acts on a device
reads that device's record, not the hub's.

- **The launcher host** (cron and `tick.sh`) runs on Linux and macOS, and on Windows through
  WSL, which is Linux. It needs bash 4 and the `harness` binary: the locks, a tick's identity and
  session and the time limits are the binary's, so nothing else of util-linux's, coreutils' or
  `/proc` is needed. A tick's identity is its pid and start time: on Linux the start time and boot
  id `/proc` gives, the fields a shell reading `/proc` records too; elsewhere the creation time the
  OS keeps. The dashboard and the fleet hub run on macOS too.
- **Devices** (fleetd and the agent CLIs) run on Linux, macOS and Windows. On Windows the local
  transport is a named pipe, a command's process group is a Job Object, and file modes are DACLs
  (docs/FLEET.md, Windows devices); a Windows device's record names its family, and the hub
  places by what each record offers, so a fleet mixes the three. A harness tick is dispatched only
  to a device whose record offers `procfs`, which fleetd records the tick it starts from: Linux.
- **The tick-side tools** (`harness claim`, `merge-lock`, `tick-pid`, `usage check`) are
  subcommands of the binary, the same on Linux, macOS and Windows, so any agent's shell runs
  them, PowerShell included. `libexec/claim.sh`, `merge-lock.sh`, `tick-pid.sh` and `usage-ok.sh`
  exec them for callers that name the scripts. `worktree-gc.sh` still reads `/proc` itself to find
  busy worktrees, so it runs on Linux.

## Failure model

| Failure | Handling |
|---|---|
| Tick crashes | Kernel releases the slot; PID-liveness frees the claim and the merge lock |
| Network outage | Ticks exit with `exit=1`; cron retries; nothing corrupted |
| Rate limit exhausted | Allocator reaches 0 and stops spawning; in-flight ticks finish; chains stop at the next boundary |
| One model's limit reached | The tick re-runs on the next entry, which may be another agent's; that entry cools down; the launcher spawns nothing while every entry cools |
| Two ticks race one issue | Stagger plus label claim; the loser picks the next issue |
| Claim orphaned | The next tick sees a dead claimant PID and resumes from the recorded state |
| Something every tick needs is down | `hooks/hold` holds the harness; nothing spawns or chains until it recovers |
| Launcher missed | Stateless recompute; the next firing catches up |
| Supervisor crashes, hangs or errs | Its budget's timeout ends it; the run counts as failed and backs off; the directive in force runs to its expiry, then the defaults hold |
| Directive malformed or out of date | Ignored and logged once; the defaults hold |

What the design leaves open, knowingly:

- Two runners may both pick the last room of one agent in the moment between a pick and the
  slot file it leads to. The second tick runs past that agent's cap; if its windows are full, its
  limit message cools the entry as usual.
- An agent runs for a few milliseconds before its slot file exists, so a scan in that moment does
  not count it.
- A tool shell runs as the harness's user and could write a slot file of its own. No design that
  trusts files of one user can tell that from the runner's.
- The dashboard counts the lane's agent whenever `LANE_LABEL` is set, not only when the launcher
  wants a lane tick, so the pool it shows is an upper bound, and it says so.

## What is deliberately absent

**No daemon** — cron plus file locks is more robust than a process that must stay up and can itself die;
the supervisor is one more tick that cron's launcher starts and that ends.
**No queue database** — GitHub already is one, and it is auditable.
**No inter-tick messaging** — ticks coordinate through issue labels; anything richer would
create states a human cannot inspect.
**No retry logic in the harness** — a failed tick just ends; the next firing re-derives what to
do. Retries hide problems that logs should surface. The one exception is a model's usage limit,
which says nothing about the work: that tick re-runs once per remaining entry, and the trailer
in its log names the agent and model each attempt used.
