# Operations

## Starting and stopping

```bash
target/release/harness platform   # this host's OS, arch and the tools the harness relies on
target/release/harness net        # this host's network (NET_CHECK): `up`, or `down: <why>` (exit 1)
./bin/tick.sh check           # what the instance resolves to; exit 1 names what is missing
./bin/tick.sh                 # one firing, right now
crontab -e                    # */2 * * * * /path/to/harness/bin/tick.sh
crontab -r                    # stop spawning; in-flight ticks finish on their own
```

To stop **after current work completes** — the usual way to shut down — remove the cron first,
then wait for the running ticks to exit. Never kill a tick mid-session: it may hold a claim, the merge lock
or a resource the instance gave it, which its own teardown is responsible for releasing.

```bash
crontab -r
until [ -z "$(target/release/harness ticks)" ]; do sleep 20; done
```

A tick running a long verification can take up to its budget (set in the tick prompt) to
finish. That is normal, not a hang. Runners chain ticks while work is queued; a commented-out
cron line or a `state/paused` file stops each chain at its next tick boundary.

**A host with a projects folder** ([`docs/INSTANCE.md`](INSTANCE.md#projects-folder)) has one cron
line for all its projects. To pause one project, touch its own `state/paused`; the others go on,
and the host's split gives them its share. To pause them all, set `HOST_PAUSED=1` in the folder's
`host.env`; delete the line, or set it empty, to go on. Either way running ticks finish, and no
runner chains past its next boundary.

```bash
export HARNESS_PROJECTS_DIR=~/projects
bin/tick.sh check                                  # the host, then each project's own check
target/release/harness host                        # weights, live ticks and seat settings
touch ~/projects/web/state/paused                  # pause one project
echo HOST_PAUSED=1 >> ~/projects/host.env          # pause the host
tail -5 ~/projects/state/logs/host.log             # what each firing split, and why it did not
```

`host.log` reads `<UTC> plans: web 2 4 claude=4;api 1 4 claude=4 -> spawning 2: api:claude
web:claude`: each project's plan (how many ticks it could start, its width, the cap of each seat
it lists), then the ticks given and the seat each is expected to run on. As in `allocator.log`, a
state that persists (`host paused`, an error) is logged once. `the plan of web failed (exit 124,
past 600s)` means that project's launcher hung, on GitHub say: it started nothing that firing, and
the other projects went on.

## Reading the state

```bash
target/release/harness ticks               # live ticks: pid, age, slot, agent, model, kind
bin/tick.sh check | grep '^usage:'         # each agent's usage windows and the ticks they allow
bin/tick.sh check | grep '^account:'       # each account's sign-in, its end and its cap
tail -5 state/logs/allocator.log           # sizing decisions
ls -lt state/logs | head                   # recent ticks (0 bytes = still running)
cat state/locks/claim.* 2>/dev/null        # local claims: issue, PID, since
libexec/merge-lock.sh status               # who holds the merge slot
target/release/harness config              # each setting's value and where it comes from
gh issue list --label ai:wip               # what is claimed right now
```

Runners keep the newest `LOG_RETENTION` (default 200) tick logs, `tick-*`, and remove older ones;
they never remove `allocator.log`, `directive.log` or `pr-sweep.log`, whatever their age. Supervisor
runs keep their newest 20 logs, `supervisor-*`.

`allocator.log` is the fastest health check. A line reads:

```
20260819T081558Z claude=4[five_hour:62%,weekly:53%] codex=8[primary:20%] allowed=8 busy=1 claimable=6 -> spawning 6
```

Each agent's cap and the usage of its windows (`unknown` without a fresh reading), each account
counted as its own (`claude@work=4[...]`), the pool's cap they sum to, how many slots are held, how many issues are unclaimed, and what it did. No line means the firing was a no-op — that is the normal case.
Other lines name a state the launcher noticed, logged once rather than at every firing: `held: <reason>`
(the instance's `hooks/hold`), `no tick runs here: <what this host lacks>`, `instance incomplete:
<item>`, `hooks/env.sh failed`, a model that
hit its usage limit, an account signed out or signed in again, or no fresh usage reading. A line with `ERROR queue count failed` means the
queue count could not be read (a GitHub outage, or a broken `QUEUE_DEPTH_CMD`); the launcher then
counts one claimable issue so a tick still runs.

**An outage in the logs.** A tick that ends on a connection error (DNS, a reset or refused
connection, the API out of reach, HTTP 5xx) is retried as the same tick, its claims kept
([`docs/INSTANCE.md`](INSTANCE.md#connection-errors)). Each attempt leaves its own `[tick.sh] exit=`
trailer in the one tick log, and `allocator.log` reads:

```
20261128T091902Z slot2 claude:claude-opus-5-5 ended on a connection error; retry 1 in 30s, until 20261128T094902Z, holding #41
20261128T091932Z slot2 waits for the local network: down: api.github.com does not resolve (failed to lookup address information)
20261128T092533Z slot2 claude:claude-opus-5-5 ended on a connection error; retry 2 in 60s, until 20261128T094902Z, holding #41
```

then nothing more when the next attempt runs through, or
`slot2 claude:claude-opus-5-5 gives up on connection error <n>: NET_RETRY_S (1800s) passed` (or the
budget, or the usage check) when it ends as a failed tick. A retry also waits while the harness is
held; a claim it gives up then resumes first after the hold, logged as `hold ended; the claims it
released resume first: #41`. While the local network is down (`harness net` exits 1), the
dashboard shows each fleet device it cannot ask as `unreachable (local network)`, not as a failed
device: the outage is this host's. A script of the instance that scores remote hosts should skip
its probe while `harness net` exits 1, so no host is marked down for it; ordering hosts is the
instance's, not the core's. On a host that reaches GitHub only through a proxy, `harness net`
checks the proxy that `HTTPS_PROXY` or `HTTP_PROXY` names; where that does not fit either, set
`NET_CHECK` ([`docs/INSTANCE.md`](INSTANCE.md#connection-errors)), or every outage reads as this
host's.

## The issue release

With `QUEUED_LABEL` set ([`docs/INSTANCE.md`](INSTANCE.md#issue-release)), each firing releases
queued issues on its own: nothing waits for an operator. What it did is in
`state/logs/scheduler.events`, one line an event, each written once:

```
20261129T101502Z release #41
20261129T101502Z gate #37 closed, which #44 waited on
20261129T103002Z signoff #41 waits for the owner's sign-off
20261129T103002Z park #39 waits for an operator
20261129T110002Z cap 2 -> 3: every gpu resource idle for 1800s while #45 waits on the cap
20261129T121502Z cap 3 -> 2: 2 issues in work, fewer than it allowed
```

A sign-off or park is written again only after it ended and began again; a gate, once. To see why
an issue is still queued, ask for the decision without changing anything:

```bash
target/release/harness release --dry-run   # each release it would make, each issue held and why
```

An issue is held while it `waits on #N` (an open dependency), `waits on the cap`, `overlaps #N in
<file>` (its code conflicts with that issue's), names a dependency that `cannot be read`, has a
line that reads as a dependency but is not `Depends on: #N` (fix the line, and the next firing
reads it), waits for the next firing's lookups (`the lookup budget is spent`), `cannot be
labelled` (GitHub refused the edit), or is compared with code that `cannot be read` (an issue with
two branches: delete the stale one). To change the order, edit the operator's file
(`RELEASE_ORDER`, default `instance/release-order`), one issue number a line. A failed release is
logged in `allocator.log` as `ERROR harness release failed (...)`, and the firing goes on.

## The supervisor

With `SUPERVISOR=1` a supervisor tick, run with no tools, answers with a directive and a few GitHub
actions, which the harness applies. Read what it did:

```bash
target/release/harness directive show      # the directive in force, or why none is
target/release/harness health              # what the supervisor last read, in short (--json in full)
tail -20 state/logs/directive.log          # every change to the directive, newest last
cat state/supervisor/runs.log              # each run: time, exit, duration, what made it due
ls -t state/logs/supervisor-* | head -1    # the newest run's own output
```

A `directive.log` entry starts with a line naming what happened, then one indented line per field
that changed:

```
2026-11-28T10:02:11Z apply: codex windows fill; claude first (until 2026-11-28T16:02:11Z)
2026-11-28T10:02:11Z   models: none -> ["claude:claude-opus-5-5","codex:gpt-5.5"]
2026-11-28T10:02:11Z   clamped width to 4 (the configured width)
2026-11-28T10:30:02Z stop: the supervisor stopped pid 4242, TERM to its own process group 4242 after its grace: loops on #7
2026-11-28T16:02:13Z expired at 2026-11-28T16:02:11Z, defaults in force
```

Other first lines are `refused: <why>` (the directive in force stays), `clear: <reason>`,
`ignored, defaults in force: <why>` (a directive that no longer validates, logged once) and
`stop: pid <n> skipped: <why>` (no longer a live tick, its pid reused, or not leading a process
group of its own). A stopped tick's log ends with an `exit=143` trailer. The supervisor's answer
adds `answer: no directive` (it left the directive as it was), `answer: none found` (a failed run),
`answer refused: <why>` (an unknown key or a wrong type; nothing applied), `answer refused: its
directive was refused; no GitHub action taken`,
`github: commented on #N`, `github: labelled #N +<label> -<label>`, `github: parked #N for the
operator` and `github: refused <action> on #N: <why>`.

The allocator log says `directive: quiet (pause|wake) until ...` once while a directive keeps the
launcher quiet, and `its quiet ended early on <event>` when a wake event ended it.

To clear a directive, so the configuration's own formulas hold at once:
`target/release/harness directive clear --reason "<why>"`. To turn the supervisor off, set
`SUPERVISOR=` in `harness.env`: the next firing reads no directive and starts no supervisor tick, and
one already running finishes its budget. Clear the directive too, or it applies again the day the
supervisor is turned back on, until its expiry. `touch state/paused` still pauses everything,
supervisor included. To make it run at the next firing, inside its backoff too, remove `state/supervisor/last_start`
and `state/supervisor/failures`.

## Is it stuck?

Usually not. Check in this order:

1. **`harness ticks` lists none and the queue is non-empty.** Look at the newest log:
   an `exit=1` trailer with a short duration means API or network failure — cron retries by
   itself. No trailer at all means the tick died without finishing; see LESSONS.
2. **A tick has run for ages.** Check what it holds and whether its process is alive. Long verification runs are expected; compare against your budget.
3. **Nothing spawns although slots are free.** Check `allocator.log`: the host may lack a tool
   ticks need (`no tick runs here`; `harness platform` shows what it has, on the PATH it runs
   with, so run it under `HARNESS_PATH` to see what cron sees), the instance may be held or
   incomplete, usage may have hit a band that caps at 0, or `claimable` may be 0 because every
   issue carries the WIP label. With fleet, `bin/tick.sh check` names each device's platform and
   what a tick lacks there.
4. **Everything looks idle mid-turn.** You are probably between firings. Wait two minutes.

## Accounts

With `AGENT_ACCOUNTS_DIR` set, each `agent@account` entry runs on its own folder
([`docs/INSTANCE.md`](INSTANCE.md#accounts); read its note on the providers' terms first). To add
one, make its folder and sign in to it once, then name it in `TICK_MODELS`:

```bash
khemoo accounts add claude work      # the folder, owner-only, and claude auth login in it
khemoo accounts                      # each account's state, worst first: signed in or out, until when, its plan and cap
khemoo accounts remove claude@work   # sign it out and move its folder to the Trash, once no tick runs on it
```

A claude account's usage is read by the harness's built-in fetch from that account's own sign-in,
with no setting, and kept in `state/usage/claude@<name>.json` (the projects folder's `state/` on a
host serving one, shared by its projects); `USAGE_FETCH_claude_<account>`
replaces it with a script of your own ([`docs/INSTANCE.md`](INSTANCE.md#accounts)). `khemoo accounts`
shows `no reading (the usage fetch failed: ...)` with the reason while it has none, and the account
starts no tick until it has one. A failed fetch is tried again after `USAGE_REFRESH_AFTER`;
`harness usage fetch claude@<name>` tries at once.

`signed out` in `allocator.log`, the `account:` lines of `tick.sh check` or the dashboard's Accounts
panel means that account's ticks start no more: sign in to its folder again
(`khemoo accounts login claude@work`), and the next launcher firing notices; after a sign-in by
hand, the first firing after its last check is five minutes old does. The other accounts and agents run on meanwhile. A sign-in ending
within 7 days reads `ending` in `khemoo accounts` and on the dashboard, whose Attention list names
the `khemoo accounts login` to run; sign in again before it ends.

## Upgrading

The tick-side tools are `harness` subcommands; `libexec/claim.sh`, `merge-lock.sh`, `tick-pid.sh`
and `usage-ok.sh` exec them. Before a launcher host or a fleet device runs ticks on this version:

- **Build the binary** (`cargo build --release --bin harness`): `tick.sh check` names a
  `HARNESS_BIN` without `harness identity` as missing, and the launcher starts nothing with one.
- **Name it on each fleet device.** fleetd gives a dispatched agent only its adapter's `env`, so
  add `HARNESS_BIN` there, beside `HARNESS_HOME` (templates/instance/fleetd.toml.example). Each
  of the prompt's commands falls back to `$HARNESS_HOME/target/release/harness` without it, but a
  device should not rely on that. `fleet status` does not show an adapter's `env`, so `check` cannot see
  a missing one.

The tools keep the scripts' output, exit codes and record formats, with these deliberate changes:

- A claim or merge lock whose holder field is `0` or negative reads `ORPHAN` and is taken over;
  the scripts' `kill -0` read `0` and `-1` as a live process group.
- A dead holder's claim is held while its slot's runner lives only when `slot<n>.runner`, and the
  slot file naming the holder, are this user's regular files of this boot with a numeric slot,
  and the runner's pid is above 1.
- A shell that no slot file records takes no claim even where `libexec/tick-pid.sh` is missing:
  there is no fallback to the caller's parent.
- Claim records are written owner-only, beside the record and renamed over it; a symlink or FIFO
  at a record's path is replaced or read as no record, never written through or waited on.
- `harness claim`, `merge-lock` and `tick-pid` read `HARNESS_STATE` from the environment, else
  `<home>/state`, never from harness.env alone.
- `harness usage check` reads harness.env itself, as the sourcing script did: a key the file
  assigns wins over the environment's. Its values are read, not sourced, so only `$HARNESS_HOME`,
  `$HARNESS_INSTANCE_DIR`, `$HARNESS_BIN`, `$HOME` and a leading `~/` expand in them.
  `OPERATOR_LOGINS` comes from harness.env only, and `TICK_AGENT` as the script read it (the
  file's when it assigns it, else the environment's). The `gh` that gets harness.env's
  `GH_TOKEN` is the first on the `bin/` beside the real path of that harness.env, then
  harness.env's own `HARNESS_PATH` (`$HOME` and `~` read from the password database, never the
  environment; an entry naming any other variable is passed over), else
  `/usr/local/bin:/opt/homebrew/bin:/home/linuxbrew/.linuxbrew/bin:/snap/bin:/usr/bin:/bin`. It
  must be a regular file of this user or root that no one else may write to, and harness.env, read
  once, must exist and be no symlink and have no other hard link. Without one, the check prints
  `operator notes off: …` and reads no notes.
- Error messages on stderr are worded for the subcommands (`ERROR: no tick … call harness claim
  from the tick's own shell`).

## Recovery

**Orphaned claim or merge lock.** `libexec/claim.sh status <issue>` and `libexec/merge-lock.sh status`
print `ORPHAN` when the holder PID is dead. The next acquire takes it over, so there is nothing to
delete. Clean up whatever the dead tick left running first.

**Stuck claims.** `ai:wip` on an issue whose claiming PID is gone is resumable by design —
a later tick continues from the recorded state. Remove the label by hand only if you want the
work abandoned rather than resumed.

**Releasing a claim by hand.** A claim whose PID was reused by another process of the harness's
user reads as live for good. Release it with a comment on the issue whose trace block holds the
withdraw line on a line of its own:

```
Releasing this claim by hand: its tick is gone.

<details><summary>Harness trace</summary>

harness tick pid <PID> releasing
</details>
```

The queue count and the ticks honour it only from the tick account (the login ticks post as) or a
login `OPERATOR_LOGINS` names in harness.env. With `OPERATOR_LOGINS` unset, only the tick
account's withdraw counts: post it as that account, or name your own login there first.

**Container or service died.** The harness does not restart infrastructure. Bring it back,
and give the instance a `hooks/hold` that holds the harness while it is down, so no tick spends
its claim finding that out.

**After an outage.** Nothing to repair: a tick that met it retried and kept its claim, or gave up
and left its claim to be resumed, and claims are liveness-based. Restore infrastructure, confirm
`harness net` and `gh auth status`, fire once manually.

**Paused edits.** A tick pauses an issue's edits as a WIP commit on its own branch
(`harness pause-edits <worktree>`), never in `git stash`, whose list every worktree shares. If you
find a stash entry left by hand, apply only the one whose line reads `On <the issue's branch>:`
(`git stash list`, then `git stash apply stash@{n}`), never `git stash pop`.

## Tuning

| Symptom | Change |
|---|---|
| Slots idle while issues wait | Lower the cron interval; check `STAGGER_SECONDS` |
| Burning budget too fast | Lower `MAX_SLOTS`, or raise the band thresholds |
| Ticks racing on the same issue | Raise `STAGGER_SECONDS` |
| Queue growing faster than it drains | Enforce fix-first in the runbook (see LESSONS) |
| Too many audit ticks | Raise `HEARTBEAT_INTERVAL` |

## Operating discipline

- **Read the tick logs.** They are written for a human and contain the honest scope of each
  claim ("compile-verified only", "gate skipped because…"). Skimming PR titles is not the same.
- **Audit the public record.** `"$HARNESS_BIN" lint --audit prs --last 20 --base <branch>`
  (and `--audit issues --label <label>`) tables the last bodies with their blocking findings. A
  body with a blocking finding was posted around the lint, or by a hand that skipped it; the fix
  is a rewrite of that body, and a runbook line if the cause is a rule that asks for host detail.
  `--pr N` and `--issue N` lint one body; the issue bodies you write yourself are held to the
  same contract, because ticks copy their shape.
- **Keep the runbook current.** When you rule on something — a convention's meaning, a merge
  policy, an excluded approach — write it into the runbook. A correction that lives only in
  chat will be re-litigated by the next tick.
- **Re-scope deliberately.** Discovery, fixing, and porting want different priorities. Say
  which phase you are in at the top of the runbook.
- **Watch the long windows, not just the short ones.** A 5-hour window recovers on its own; a
  weekly one is what actually ends a long run. The harness stops each window short of 90 %
  (`USAGE_CEILING_PCT`); `bin/tick.sh check` prints every agent's reading.
- **Pausing.** `touch state/paused` (or comment out the `tick.sh` cron line): the launcher
  starts nothing and runners chain nothing. A tick already running finishes its claim, so
  stop one that must not go on by its PID.
