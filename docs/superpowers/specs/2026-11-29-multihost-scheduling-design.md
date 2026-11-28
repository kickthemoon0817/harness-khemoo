# Many hosts, many projects, shared compute

## Intent

The harness grows from one host working one project into a shared setup:

- several machines (Linux, macOS, Windows);
- several agent seats (`agent@account`) on each machine;
- several projects per seat;
- one pool of compute that every host draws on: GPU cards, build hosts and test hosts. A machine that runs agents may lend its own compute too.

Work goes where it fits best, keeps running with no operator session, and no account, project or resource is overrun or starved.

Open issues this design covers:

| Issue | What it asks | Where it lands |
|---|---|---|
| #58 | an issue scheduler inside the harness | issue release |
| #59 | a card job queue across issues | jobs |
| #60 | a quiet host as a host role | resource conflicts |
| #61 | resume through outages | outages |
| #62 | no stash for paused edits | pausing |
| #63 | one way to load config | config |
| #64 | card-use and compile records | records |

## Goals

- **One launcher per host, serving every project there.** Fairness comes from live ticks.
- **Seat accounting across projects and hosts,** so no account runs past its limit.
- **Compute as leases and jobs.**
  - A lease is a short, fenced claim on a resource on the tick's own host.
  - A job is fixed work that fleetd runs on any matching device under a lease, so a free card takes the next job across issues (#59).
- **Host roles:** a quiet host for timing reads, kept free of builds (#60).
- **Issue release with dependencies, overlap checks and an adaptive cap,** run by the harness and never by an operator session (#58).
- **Ticks that ride out network and API outages** (#61).
- **Paused edits kept per issue, never in the shared stash** (#62).
- **One config loader for every tool** (#63).
- **Records of card use and job and compile times** (#64).

## Non-goals

- A central scheduler service or database. Each resource's own fleetd arbitrates it.
- A native Windows launcher. Windows hosts the launcher through WSL; Windows devices run fleetd and agents natively.
- Freezing compiles. A quiet host waits for builds, bounded, rather than freezing them (#60's freeze stays an instance option).
- Supervisor-tuned project weights, waiting-queue positions, multi-slot leases. Later, once the basics hold.

## Anti-goals

These would be failures even if everything else worked:

- Two holders on one slot, or a lease outliving its holder.
- A project starving others, or a landing tick stalling behind waiting work.
- An account run past its limit by hosts or projects that each thought they had all of it.
- Issue text steering scheduling.
- A secret in a lease, job record, log or the dashboard.

## Constraints

- **Where state lives.** Durable work state stays in GitHub. Leases and jobs live with their resource's fleetd.
- **Ownership is proven, not timed.** ARCHITECTURE.md says ownership is proven by process liveness. Where a lease must expire by time, the holder fences itself before the lease's owner can hand it on.
- **No change until opted in.** With `HARNESS_PROJECTS_DIR` unset, no fleet and no leases, behaviour is byte-identical to today, state paths included.
- **Mixed fleet versions keep working** (see Protocol).
- **Platforms** come from the platform record (PR `harness/platform`), and matching uses it.

## Approaches

1. **Per-resource authority in fleetd (chosen).**
   - **Gains:** no new process, no single point of failure, and it reuses fleet's auth and transports. A device that is down takes only its own resources away.
   - **Costs:** fairness is per resource, not global.
2. **A central scheduler daemon.**
   - **Gains:** global fairness.
   - **Costs:** a new always-on service and a single point of failure, and the "no daemon or database" principle broken.
   - Rejected.
3. **GitHub as the lease ledger.**
   - **Costs:** rate limits, slow changes, and no expiry by heartbeat.
   - Rejected.

## Design

### Protocol

- **Hello negotiates the version.**
  - The hub sends `protocol_version: 1` plus `max_version`. A v1 fleetd ignores the unknown field, and a v2 fleetd answers with the version it picked.
  - The hub records each device's version, and never sends lease, job or role operations to a v1 device.
- **New data travels only in new operations.** Existing replies (`status`, `sessions`) never gain fields, since a v1 hub rejects unknown ones. The platform record is the exception, handled additively by its own PR.
- **One wire format for the whole project.** The first fleet PR fixes the entire lease and job format, so devices upgrade once: priority, holder, idempotency key, holder token, generation, job spec and records. Later steps change only fleetd's internal ordering.

### Roles and identity

- **Roles:** `monitor ⊂ lease ⊂ dispatch`. Hosts that only lease get lease-only certificates (`fleet:role:lease`) or a pinned `--role lease`.
- **Identity comes from the harness, never from the tick.** `harness lease` and `harness job` take the project, issue, priority class and tick identity from the tick's slot record, or from `FLEET_SESSION_TICK` for a tick dispatched to a device. They refuse overrides. Prompts call only these two commands.
- **Limits are enforced on authenticated identity.** fleetd counts limits per authenticated client (certificate subject or ssh key) and per holder, never per asserted project. A resource may list `allow_clients`.
- **Visibility depends on role.**
  - A monitor-role peer sees a lease's resource, slot, expiry and an opaque holder hash.
  - The lease role adds project and issue.
  - Seats and accounts are never recorded.

### Leases (resources on the tick's own host)

- **Resources in `fleetd.toml`.** Each `[resources.<name>]` entry declares:
  - `kind` (gpu, cpu, docker, build or quiet);
  - `slots`, one slot per lease;
  - `labels`: `key=value` pairs, with platform keys added automatically. Matching is exact on strings, and numbers allow `>=` and `<=`.
  - `max_hold_s`: past it, renewal is refused.
  - `grant_env`: environment for the holder.
- **Locality.** `gpu` and `cpu` leases are local only, because `CUDA_VISIBLE_DEVICES` means nothing on another host. Remote compute goes through jobs.
- **The only form is `harness lease run [--kind K --match …] -- cmd`.** The lease lives exactly as long as `cmd`. Every lease is recorded under its holder in host state, and the tick runner releases all of a tick's leases when the tick ends.
- **Acquire.**
  - The request carries an idempotency key (tick identity plus a random value), so a retried request gets back the same lease.
  - The reply carries a holder token, a generation number that only goes up, and an expiry. Renew and release require the token.
  - Waiting is a stream with keepalives, like `wait`. A dropped connection removes the waiter, so a dead waiter is never granted.
  - Each host multiplexes its waits and renewals over one connection.
- **Fencing.**
  - **Holder side:** the renewer checks `cmd`'s pid and start time before each renewal. Its deadline is a monotonic clock started at send time. When renewals have failed for TTL/2 (TTL is 120 s), it sends TERM to `cmd`'s process group, then KILL.
  - **fleetd side:** fleetd on the holder's own host also checks the holder's pid and start time. A renewal that arrives after the expiry fails with `expired`.
  - **The fencing token:** the generation goes into `grant_env` as `FLEET_LEASE_GEN`, for resources that can check it.
- **Durability.**
  - fleetd writes a lease (write, rename, fsync) before replying.
  - On restart, each saved lease gets `min(saved remaining, TTL)` on a monotonic clock. Waiting queues are dropped, and waiters re-request.
- **`grant_env` is checked by the hub.**
  - It must use names on a per-kind allowlist (`CUDA_VISIBLE_DEVICES`, `DOCKER_HOST`, `FLEET_LEASE_*`), and its values are checked like other device strings.
  - The only placeholder is `{slot}`, and secrets are forbidden (as for adapter `env`).
  - A device is less trusted than the hub, so nothing else gets through.

### Jobs (any device; #59)

- **Runners in `fleetd.toml`.** `[runners.<name>]` defines the fixed work a device runs, like an adapter does:
  - an argv template;
  - the resource kind and labels it needs;
  - workdir roots;
  - env allowlist;
  - timeout;
  - output limits.

  A job can only fill in named parameters, never an argv.
- **Submitting.** `harness job submit --runner R --param k=v … --ref <commit> --deadline T` queues a job.
  - The job's code is a commit the device can fetch: the tick pushes its issue branch, and the runner fetches the commit into its own checkout under its workdir roots.
  - fleet places the job on matching devices as their slots free, across issues and projects.
- **Collecting.** The tick polls with `harness job status`, or blocks with `harness job wait`, and does its own host work meanwhile. Results (exit code, a bounded log tail, artifacts within limits) come back over the same stream mechanism as `logs`.
- **Inside fleetd.** fleetd runs the job under a lease on its own resource, with that resource's `grant_env`, inside the dispatch sandbox.
- **Records.** Every job keeps its wait time, run time and the slot that ran it, which feeds the records (#64).

### Host roles and conflicts (#60)

- **The quiet role.** A `quiet` resource marks a host where timing reads run. Its `excludes = ["build", "docker"]` makes a quiet lease on that host:
  - block new builds there;
  - wait, bounded by `quiet_wait_s`, for running builds to finish.

  Builds are never frozen.
- **Builds stay away.** Placement for build and docker work skips a host that holds a quiet lease or has one waiting, and a waiting build moves elsewhere.
- **The cap.** A fleet-wide `QUIET_HOSTS_MAX` (the issues' cost-read host cap) is checked by the hub before it asks.
- **Locality.** A quiet lease on the tick's own host counts toward `QUIET_HOSTS_MAX` like a remote one.

### Scheduling

- **Priority classes:** landing, then lane, then work.
  - Aging lifts a work request into lane after `LEASE_AGING_S` of waiting (default 600 s), never above landing.
  - Landing ticks lease before they take the merge lock.
- **Within a class,** waiters are ordered by how many leases their project holds at that resource, then by age.
- **Placement.**
  - **Order:** the tick's own host first, scored with its own agent load; then the least load per slot, with a random tiebreak.
  - **Busy devices:** a `busy` answer moves the request on to the next device.
  - **Moving:** a waiter re-places itself when its wait times out.
- **Waiting is bounded.** `--wait` defaults to 5 minutes.
  - On a timeout, the tick parks its issue with a note in the claim comment ("waiting on <kind>") and ends, releasing its seat and budget.
  - After a grant, the tick reruns the usage check and checks its remaining budget against the job's expected length.

### Seats across projects and hosts

- **Host counts come from every slot file.** They are computed by scanning all projects' slot files, the only source of truth, with no stored index.
  - Each project keeps its own slots and `TICK_MODELS`: a project gets room only on seats it lists.
  - A host cap per seat bounds the sum.
- **Across hosts:**
  - `SEAT_SHARE_<agent>_<account>` is the fraction of the computed cap this host may use: `floor(cap × share)`.
  - Seats shared across hosts use a shorter `USAGE_MAX_AGE`.
  - A codex seat shared across hosts needs a `json:` fetch, because session rollouts cover only one host.
  - A usage-limit cooldown is local: each host spends at most one start per seat finding it.

### The host launcher

- **Host config.** `HARNESS_PROJECTS_DIR` lists the projects. Host settings (`PROJECT_WEIGHT_<project>`, host pause and host cap per seat) live in a host config file, not in any project's `harness.env`.
- **The split.** The next tick goes to the project with the lowest `running / weight` that has claimable work, with a random tiebreak. There are no counters, so a missed firing costs nothing.
- **Chaining.** At each chain boundary, the runner asks the split again, and may switch projects or stop.
- **Pausing.** `state/paused` pauses its own project, and the host config's pause stops them all.
- **Supervisor.** There is one supervisor per host, with weights fixed by the operator in v1.
- **Unchanged when unset.** With `HARNESS_PROJECTS_DIR` unset, host state is the instance's own state directory, and nothing moves.

### Issue release (#58)

- **The release step.** Each firing, the launcher runs a release step for each project. Candidates are issues labelled `QUEUED_LABEL`, in the order of an operator file or by issue number.
- **When a candidate is released.** It gets `ISSUE_LABEL` when all three hold:
  - **Dependencies:** every `Depends on: #N` line in its body names a closed issue.
  - **Cap:** fewer than `RELEASE_CAP` issues are implementing. Sign-off, review and landing don't count.
  - **Overlap:** its code merges cleanly with every implementing issue's code.
- **The overlap check.**
  - Replay each issue's own diff onto the current head: `merge-tree --merge-base=<own base>`, then `commit-tree -p head`, then `merge-tree --merge-base=head`.
  - Version and CHANGELOG lines merge by union, and are ignored.
  - An issue's code is its issue branch, including its WIP pause commit (#62), else its worktree, else HEAD.
  - The check runs from the main repository, never from a worktree.
- **The adaptive cap.** `RELEASE_CAP` rises by one when every matching resource's slot has been idle for `IDLE_S` (from lease and job records) while an issue waits only on the cap. It returns to the base once fewer issues are in work.
- **Events.** Sign-off, operator parks, a gate closing and cap changes are appended once each to `state/logs/scheduler.events`.
- **No separate scheduler.** The release step runs inside the launcher's firing, under its lock. Nothing exits to wait for the operator.

### Outages (#61)

- **The runner retries the same tick on a connection error.**
  - A connection error is the agent's `AGENT_NETERR_RE_<agent>` pattern: DNS `EAI_AGAIN`, a connection reset, HTTP 5xx.
  - It retries with backoff, for up to `NET_RETRY_S` (default 1800 s), keeping the claim, worktree and leases. It posts nothing until it gives up.
- **Leases during an outage.** Leases on the tick's own host keep renewing over the local socket. Remote leases fence themselves (see Fencing), and the tick resubmits its jobs after the outage.
- **Telling local outages from remote ones.** Before fleet or a probe marks a device down, `harness net` checks this host's default route and DNS. When those fail, devices show "unreachable (local network)" and are never demoted.
- **After a hold.** When a hold ends, released claims resume first, with a note in the allocator log.

### Pausing (#62)

- **Paused edits are never stashed.** Pausing commits an issue's edits as a WIP commit on its own branch, and resuming continues from it. tick-core says so, and the tick tools enforce it.
- **Cleanup keeps live trees.** Worktree cleanup keeps any tree that a live lease or job names: the holder record carries the worktree path.

### Config (#63)

- **One loader.** Every harness tool, shell or Rust, loads `harness.env` through one loader, for the keys it needs. The caller's environment still wins.
- **No caller variables needed.** `harness.env` never needs a variable from its caller: `HARNESS_HOME` is derived inside it when unset.
- **`harness config [--json]`** prints each known key's effective value and where it came from: env, harness.env or default. `fleet leases` shows resource limits the same way.

### Records (#64)

- **A time series per resource.** fleetd records one per resource at its metrics interval: card use and compute processes, plus holder and job kind from leases. This host's card included. Daily summaries keep busy time per resource and per issue, job wait and run times per runner, and quiet waits.
- **Reporting.** `harness dashboard --once` reports each card's busy time over the last 6 h, and a Records panel shows the summaries.

## Delivery order

Each step is its own PR, with separate correctness and security reviews.

1. **`harness/platform`** (in progress): the platform record.
2. **The tick tools in Rust,** with one config loader (#63) and a CI matrix on ubuntu, macos and windows for the Rust crates. They run on every OS.
3. **Runner resilience:** outage retry (#61) and WIP-commit pausing (#62).
4. **Fleet v2:** version negotiation, the full wire format, roles, and leases with fencing and durability; `harness lease run`.
5. **Jobs, host roles and records** (#59, #60, #64).
   - Open from step 4: landing ticks lease before they take the merge lock (Scheduling). Fleet v2
     serves landing first, but no tick-side rule yet makes a landing tick take its lease before
     `merge-lock.sh acquire`.
6. **The host launcher:** multi-project, seats across projects and hosts, and issue release (#58).
7. **Placement refinements and dashboard panels** (leases, jobs, seats, projects).
8. **fleetd on Windows,** with the shell suites on macOS in CI.

## Left to the builder

- The data layout of host state, the holder records and the job queue inside fleetd.
- The exact keepalive and multiplexing frames, within the one-format rule.
- How a runner fetches a commit: its own clone and `git fetch` of the pushed branch, or a bounded bundle over the stream. Default: fetch.
