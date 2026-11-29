# Fleet: devices and agent sessions

Fleet monitors devices and the coding-agent sessions on them (Claude Code, Codex, agy, any agent
CLI), and dispatches new agent sessions to them. It is part of the Cargo workspace at the repository root, under `crates/`:

| Crate | Kind | Role |
|---|---|---|
| `fleet-proto` | library | every wire type, the framing and the handshake; the single source of truth for the protocol; the platform record and its detection, which the harness shares |
| `fleetd` | binary and library | the device daemon, one per device |
| `fleet` | binary and library | the hub: the client that the harness, the dashboard and people use |
| `fleet-win` | library | what fleetd and the hub need of Windows: the named pipe, Job Objects, DACLs and a process's identity ([Windows devices](#windows-devices)); empty elsewhere |

The harness can run its ticks through fleet instead of a local agent CLI, and the dashboard can
show fleet's devices and sessions. Both are optional; without fleet the harness behaves as it does
on one host.

## Architecture

```text
 harness tick / dashboard / person
              │  fleet status | sessions | dispatch | logs | cancel
              ▼
          fleet (hub) ── fleet.toml: the device registry
     ┌────────┼──────────────────────┐
   local     ssh                    tls
 unix socket  ssh -T … fleetd --stdio  TCP + mutual TLS 1.3
     │        │ (relays to the socket) │
     ▼        ▼                        ▼
   fleetd on each device ── fleetd.toml: the operator's policy
     ├─ inventory: CPU, memory, load, disks, GPUs
     ├─ discovery: agent processes matching the adapters
     └─ dispatch: agent CLIs run under the adapter's fixed rules
```

`fleetd` runs on each device, on Linux, macOS or Windows, as the user whose agents it watches and
runs; on Windows the local transport is a named pipe ([Windows devices](#windows-devices)). It:

1. reports inventory and metrics: identity, CPU, memory, swap, load and disks through the
   `sysinfo` crate, and GPUs through an optional probe command run without a shell;
2. discovers agent sessions: processes matching an adapter's `match_exe`, plus the sessions it
   started itself. A discovered session exposes its pid, adapter, start time, working directory,
   executable and a redacted summary, never its argv or environment;
3. dispatches: it starts an adapter's agent CLI under the rules in
   [Dispatch sandbox](#dispatch-sandbox), then reports its state, streams its log, and cancels it.

`fleet` reads the device registry, talks to each device over its transport, and prints human
tables or, with `--json`, the documents in [JSON output](#json-output).

## Protocol

`fleet-proto` implements everything in this section; the daemon and the hub use its types and
never build frames by hand.

### Framing

A connection is a sequence of frames each way. A frame is a 4-byte big-endian unsigned length
followed by that many bytes holding exactly one JSON document (UTF-8). The length is at most
1 MiB (`MAX_FRAME_LEN`, 1048576). A peer that receives a longer length cannot resynchronise; it
closes the connection, after sending an error frame if it is the server.

Every inbound type rejects unknown fields, except `Hello` and a platform's `capabilities`
([Revisions](#revisions)). Every string with a format is validated while it is decoded, so a frame
that decodes holds only valid values. Any change to a wire type raises `PROTOCOL_VERSION`, except
an optional field or a request added as a [revision](#revisions).

### Handshake

The first frame each way is a `Hello`:

```json
{"protocol_version": 1, "role": "monitor", "revision": 2}
```

1. The client sends its `Hello`, naming the role it asks for, and then waits. It sends nothing
   else until it has read the server's `Hello`.
2. The server reads it and answers with its own `Hello`, whose `role` is the role it grants: the
   lesser of the role asked for and the role the transport authenticated (see [Roles](#roles)).
3. Both sides compare `protocol_version` with their own (`PROTOCOL_VERSION`, now 1) before
   decoding anything else in the `Hello`. On a mismatch the server still answers with its
   `Hello` (granting `monitor`), then sends a `version_mismatch` error with id 0 and closes; the
   client closes on reading a `Hello` of another version.

`Hello` ignores unknown fields and is read version first, so a peer of a later version, even one
asking for a role this version does not know, still gets the mismatch reported. The server
applies `handshake_timeout_s` to the handshake (with the TLS handshake, on the tls transport).

#### Revisions

`revision` is the sender's `PROTOCOL_REVISION`, now 2: the additions to this protocol version it
reads. A peer that predates revisions sends none, which reads as 0, and a `Hello` at revision 0 is
written without it. A peer sends a field added in revision n only to a peer whose `Hello` named n
or later; a relay names its client's revision to the daemon behind it. So a hub and its devices
can be upgraded one at a time, in either order: an older hub, which rejects any field it does not
know, is never sent one, and a newer hub reads an older fleetd's report without it.

| Revision | Adds |
|---|---|
| 1 | `DeviceInfo.platform` |
| 2 | the `lease` role, `Hello.client`, multiplexed connections, and the requests of [Leases](#leases) and [Jobs and records](#jobs-and-records), with their errors `not_supported` and `expired` (`LEASE_REVISION`) |

A request a revision adds goes the same way as a field: a hub sends it only to a device whose
`Hello` names that revision or later, and fleetd answers it only for a client whose `Hello` does,
refusing it from an earlier client with `bad_request`. Its role is the same: fleetd grants
`lease` only to a client at revision 2 or later, and `monitor` in its place to an earlier one,
whose decoder knows no `lease`. A hub that asks a device before revision 2 for `lease` gets that
device's `Hello`, granting `monitor` at its own revision, then `bad_request` with id 0, since the
device cannot decode the role; the hub reads the revision from that `Hello` and reports the device
`not_supported`, as it does for every lease or job request it would make of such a device.

A later capability needs no revision: `capabilities` is the one report type that ignores a field
it does not know, so an older hub reads a newer device's record without it, and could not require
a capability it does not know anyway. A new family reads as `other` for the same reason. Any other
field added to the record, or to another report type, is a new revision.

Raising `PROTOCOL_VERSION` instead would make every hub and device of a fleet upgrade together, the
peers of different versions refusing each other at the handshake. That is still the rule for a
change an older peer cannot simply go without, such as a field removed, renamed or made required.

Once a frame has been read from a connection, the server always completes the `Hello` exchange
before it sends any error, so a client can always decode what it is told. A server refusing a
connection after reading the client's `Hello` (a unix connection over `max_connections`, a TLS
certificate without a valid role or revoked, a relay with no daemon) answers with a `Hello`
granting `monitor`, then the error with id 0, then closes. A connection refused before any frame
is read (a wrong peer uid, a peer outside `allow_cidrs`, a tls connection over a limit) is closed
without a frame.

`Connection::client_hello` and `Connection::server_hello` implement both sides. A relay reads the
client's `Hello` with `Connection::recv_hello` (version first, as above), since it can answer only
once the daemon behind it has granted a role. It takes each stream back with
`Connection::into_parts`, which also returns any bytes already read past the `Hello`; it forwards
those first.

### Requests and responses

After the handshake a client before revision 2 sends requests one at a time: it sends the next
request only after the previous one's last response frame. From revision 2 a connection is
multiplexed: the client may send a request while others are in progress, fleetd answers each as it
can, and their frames interleave, each carrying its own request's id, so one connection carries a
holder's wait, its renewals and its release at once. A request is

```json
{"id": 7, "body": {"op": "logs", "session": "d-1700000000-1a2b3c4d", "lines": 50, "follow": true}}
```

`id` is a positive integer the client chooses (`RequestId`, non-zero `u64`); every response frame
to that request carries it. A response is

```json
{"id": 7, "body": {"kind": "event", "data": "running tests…\n"}}
```

Response `id` 0 marks a connection-level error, one that belongs to no request (a frame that did
not decode, an oversize frame, a refused peer). The server closes the connection after sending it.
Before revision 2 the server also treats a frame that arrives while a stream is in progress as such
an error. From revision 2 a connection has at most 64 requests in progress, of which at most 4 are
streams (`logs`, `wait`, `job_wait`); one more of either is answered `busy` under its own id. The
whole daemon has at most `max_streams` streams open, and never more than a quarter of its
open-file limit, which it raises to the hard limit at its start, so streams, each holding a file
open, cannot take the descriptors a renewal or a lease write needs. tls clients together take at
most half of `max_streams`, so peers on the network cannot leave local and ssh clients without
one. A client keeps the ids of the requests it has in progress distinct.
Closing a connection ends every request in progress on it, and with them its acquires' waits.

| `op` | Fields | Role | Answer |
|---|---|---|---|
| `status` | none | monitor | one `status` frame |
| `sessions` | none | monitor | one `sessions` frame |
| `logs` | `session`; `lines` (1 to 10000, default 200); `follow` (default false) | monitor | `event` frames with the last `lines` lines of the log; with `follow`, then the output as it arrives until the session ends; then `end` |
| `wait` | `session` | monitor | `event` frames with the whole log from its start, then the output as it arrives, then `end` when the session has ended |
| `dispatch` | `adapter`, `workdir`, `prompt`; `model`, `timeout_s`, `labels` optional | dispatch | one `dispatched` frame once the process has started |
| `cancel` | `session` | dispatch | one `cancelled` frame once SIGTERM has been sent (on Windows, once its job is ended); for a session that has already ended, `cancelled` at once and no signal |
| `leases` | none | monitor | one `leases` frame; revision 2 |
| `lease_acquire` | `kind`, `holder`, `priority`, `key`; `matches` (default none), `wait_s` (0 to 3600, default 0) | lease | one `granted` frame; while it waits, `waiting` frames first; revision 2 |
| `lease_renew` | `lease`, `token`; `group` | lease | one `renewed` frame; revision 2 |
| `lease_release` | `lease`, `token` | lease | one `released` frame; revision 2 |
| `jobs` | none | monitor | one `jobs` frame; revision 2 |
| `job_submit` | `runner`, `commit`, `deadline`, `holder`, `priority`, `key`; `params` | lease | one `submitted` frame; revision 2 |
| `job_status` | `job` | monitor | one `job` frame; revision 2 |
| `job_wait` | `job` | lease | `event` frames with the job's output, `artifact` frames, then `job_end`; revision 2 |
| `job_cancel` | `job`, `token` | lease | one `job_cancelled` frame; revision 2 |
| `records` | `since` (Unix s) | monitor | one `records` frame; revision 2 |

`status` and `sessions` take no fields: `{"op": "status"}`.

| `kind` | Fields |
|---|---|
| `status` | `device` (`DeviceInfo`), `metrics` (`Metrics`), `adapters` (`AdapterInfo` list) |
| `sessions` | `sessions` (`Session` list): running sessions, then dispatched sessions that ended within `session_retention_s`, newest first, at most 256 (`MAX_SESSIONS`) and as many as fit in one frame; `truncated` (boolean): whether any were left out |
| `dispatched` | `session`: the new session id |
| `cancelled` | `session` |
| `event` | `data`: a chunk of the session's combined stdout and stderr |
| `end` | `state`: the session's `SessionState` when the stream closed |
| `error` | `code`, `message` (see [Errors](#errors)) |
| `leases` | `resources` (`ResourceInfo` list, in name order), `leases` (`LeaseInfo` list) |
| `waiting` | none: an acquire still waits for a slot |
| `granted` | a `Grant` |
| `renewed` | `lease`, `expires_at` (Unix s), `ttl_s` |
| `released` | `lease` |
| `submitted` | `job`, `token` |
| `job` | a `JobInfo` |
| `jobs` | `jobs` (`JobInfo` list) |
| `artifact` | an `Artifact` |
| `job_end` | `state` (`SessionState`), `record` (`JobRecord`) |
| `job_cancelled` | `job` |
| `records` | `samples` (`ResourceSample` list) |

Any request may be answered by one `error` frame instead. A stream (`logs`, `wait`, `job_wait`,
and a `lease_acquire` that waits) ends with its last frame (`end`, `job_end`, `granted`) or
`error`.

#### Streams

- An `event`'s `data` is at most 64 KiB (`MAX_EVENT_DATA`). fleetd splits the log at UTF-8
  character boundaries and replaces bytes that are not UTF-8 with U+FFFD.
- While a stream is open and the session is silent, fleetd sends an `event` with empty `data`
  every 30 seconds. The hub treats a stream with no frame for `stream_idle_timeout_s` as dead.
  Readers skip empty events.
- `logs` without `follow`, and any stream for a session that has already ended, sends what the
  log holds and then `end` at once. `end` on a stream that did not follow can carry `running`.
- A client that disconnects mid-stream ends the stream only. The session keeps running.

#### Leases

A lease is one slot of one of the device's [resources](#resourcesname), held by one tick for as
long as one command runs (`harness lease run`, docs/INSTANCE.md). It is fenced: it ends after
`ttl_s` (120 by default) without a renewal, and its holder stops its command before that.

```json
{"id": 3, "body": {
  "op": "lease_acquire",
  "kind": "gpu",
  "matches": ["vram_gb>=24"],
  "holder": {"boot_id": "6c1e…", "pid": 4242, "start_ticks": 123456, "project": "repo", "issue": 42},
  "priority": "work",
  "key": "6c1e…:4242:123456:5f3a09c2d4e6b8a1",
  "wait_s": 300
}}
```

- **Matching.** A resource serves the acquire when its `kind` is the one asked for and each of
  `matches` holds for its labels: `key=value` compares strings exactly, `key>=N` and `key<=N`
  compare numbers, and a label the resource lacks meets nothing. With no matching resource the
  answer is `not_found`; with only resources whose `allow_clients` leave the client out,
  `forbidden`.
- **Idempotency.** `key` is the tick's identity and a random value. An acquire whose `key` names a
  lease the same client still holds, for the same holder and kind, gets that lease back, token,
  generation and expiry included, so a retry after a lost answer never takes a second slot; any
  other with that key is `forbidden`, so a key cannot stand in for the token. A retry's own
  answer is never a reason to give the lease back.
- **Local-only kinds.** fleetd grants a `gpu` or `cpu` lease only to a holder on its own device:
  its `boot_id` is the device's and a process with its `pid` and `start_ticks` runs there. It
  checks that by `/proc`, and on Windows by the process's creation time ([Windows
  devices](#windows-devices)), so a device with neither, macOS, grants none.
- **Class caps.** `[leases.max_class]` caps the class a client's acquires are served in: one that
  asks above its cap is served at it.
- **The grant.** `granted` carries the lease id, the holder `token` (32 hex digits from the OS's
  random source), the resource and its kind, the slot, a `generation`, `expires_at` and `ttl_s`,
  and `env`. The generation counts the resource's grants and only goes up, across restarts too: a
  fencing token for whatever the holder drives, which `env` carries as `FLEET_LEASE_GEN`. `env`
  is the resource's `grant_env` with `{slot}` filled in, plus `FLEET_LEASE_GEN`,
  `FLEET_LEASE_SLOT` and `FLEET_LEASE_RESOURCE`. The token is told to the acquirer only, never
  listed and never logged.
- **Waiting.** With no free slot, an acquire with `wait_s` 0 is answered `busy` at once. One with
  `wait_s` waits: fleetd sends `waiting` every `keepalive_s` (15 by default) until a slot frees,
  then `granted`, or `busy` once `wait_s` has passed. The waiter leaves the queue when its
  connection closes, so a slot is never granted to a waiter that is gone.
- **Order.** A freed slot goes to the best waiter that matches it: every `landing` waiter before
  any `lane` one, every `lane` one before any `work` one, a `work` waiter counting as `lane` once
  it has waited `aging_s` (600 by default) and never above `landing`. Within a class, the waiter
  whose project holds fewer leases at that resource goes first, then the one that has waited
  longest. A waiter that gives its wait up and, within two minutes, queues the same request again,
  as the hub does to place it again, keeps the time it first queued: the same client, `key`,
  holder, `priority`, `kind` and `matches`, so age gathered under one request never carries over
  to another. fleetd remembers at most 64 such requests per client, and forgets one once it is
  granted or two minutes after its waiter left.
- **Placement.** The hub asks a lease's devices in order of their load per slot of the resources
  that match, held and waiting. Those on its own host come first, as nothing need be moved to
  them, while their load, with the agent ticks the harness counts running there added, is within
  a margin of the best other device's (`PLACE_LOCAL_MARGIN`, docs/INSTANCE.md); past it they are
  ordered by load with the rest. Equal loads are ordered at random, so equal devices share the
  work; a device that answers `busy` passes the request to the next. Jobs are placed the same way.
- **Renewal.** `lease_renew` with the lease's token extends it to the device's `ttl_s` from
  fleetd's receipt, and `renewed` says which `ttl_s` that was: the holder fences on it from then
  on, so a TTL lowered across a restart reaches the holder before it matters. A renewal that
  comes while the lease has more than seven eighths of its TTL left changes nothing, writes
  nothing and answers the expiry it has; its holder still fences in time. `group` names the
  process group of the holder's command once it runs ([Fencing and
  durability](#fencing-and-durability)). One that arrives after the expiry is `expired`, as is one
  for a lease that has already ended; one with another token is `not_found`. Past the resource's
  `max_hold_s` renewal is `forbidden`, with a message naming `max_hold_s`, and the holder stops
  its command at once.
- **Release.** `lease_release` with the token ends it; its slot goes to the next waiter.
- **The holder on its own device.** When the holder's `boot_id` is the device's own, fleetd
  checks every second that a process with its `pid` and `start_ticks` still runs. Once none does,
  it renews the lease no more: a renewal is `expired`, so the command, which can outlive its tick,
  fences itself, and the slot frees when the lease is released or runs out, never before. An
  acquire for a holder on the device that is not running is `forbidden`.
- **The command's group.** A holder on the device names its command's process group in a renewal
  (`group`) before the command starts. fleetd takes it only when its leader leads it and descends
  from the holder's process with the holder's start time, and when it is neither init's group nor
  fleetd's own; any other is `forbidden`, as is a second group once one is recorded. It records the
  leader's start time with it. Past the lease's expiry, or its holder's end, the slot stays held
  while the group runs: while its leader runs with that start time, or, once the leader is gone,
  while a process fleetd may signal is still in the group. A kept slot is held at most one TTL
  past the expiry and never past `max_hold_s`, and `leases` lists it with `kept`. fleetd checks
  all this by `/proc`, so a device without one, macOS among them, keeps no slot for a group. A
  Windows device has no process group to watch and refuses one, `forbidden`.
- **Quiet.** A `quiet` resource marks the device as one where timing reads run. While one of its
  leases is held, or an acquire waits for it, what its `excludes` names is kept off the device:
  every resource of a kind it names (`build` and `docker` by default), and each resource it names,
  such as the card a timing read runs on. An acquire that only such resources match is `busy` at
  once, whatever it would wait, and one already waiting is answered `busy`, so the hub places it on
  another device; a job waits in the queue instead. A quiet resource's `grant_env` may carry
  `CUDA_VISIBLE_DEVICES`, so one quiet lease gives a timing job both the quiet role and its card,
  which its `excludes` then keeps other work off.
  - A quiet acquire is granted only once no lease it excludes is held on the device, so the
    builds already running finish, and are never frozen. It waits for them at most its
    resource's `quiet_wait_s`, counted while such a lease holds it up and from when the same
    request first queued, whatever its `wait_s`, and is then answered `busy`, letting what it
    held back go on. One that waits only behind another quiet lease waits as long as it asked.
  - A client whose ticks' quiet wait was turned away, or that gave one up while held up, is
    refused any quiet wait for its ticks on the device for another `quiet_wait_s`, whatever holder
    it names. Its quiet jobs keep the same bound, counted per submit key, and rest apart: one
    turned away, or cancelled while held up, keeps the client's quiet jobs from queueing on the
    device for `quiet_wait_s`, without resting its ticks, nor its ticks' rest its jobs; a grant that
    needs no wait is still made. A client's ticks hold or wait for at most
    `quiet_max_per_client` quiet leases of the device (1 by default); quiet jobs keep to the jobs'
    own limits instead, so the issues of one host queue theirs side by side, and a quiet lease is held at most
    `quiet_max_hold_s` (one hour by default). These bound one client; a quiet resource should
    also name its clients in `allow_clients`, since any client it admits can keep the device's
    builds back.
- **Limits.** fleetd refuses an acquire, `forbidden`, when the client already holds or waits for
  `max_per_client` leases, or the holder (its boot, pid and start time) `max_per_holder`, and
  answers `busy` when `max_waiters` acquires already wait. It counts by the authenticated client
  ([Authentication and roles](#authentication-and-roles)) and by the holder, never by the project
  the request names.
- **Durability.** Every grant, every renewal that moves an expiry, and every release is written
  to `<state_dir>/leases.json` (a new file created exclusively, mode 0600, never through a
  symlink, synced, renamed over the old file, the directory synced) before its answer is sent.
  The file keeps what each lease had left and the TTL it was renewed for, with the boot id and the
  boot clock at the write. After a restart on the same boot, the boot clock, which counts suspend
  and is never set, measures the time since; after a reboot the wall clock does. Each lease has
  the lesser of what is left and its own TTL, on the monotonic clock from the start; one that had
  run out is gone. The waiting queue is not saved: its waiters' connections closed with fleetd,
  and they ask again. A leases file that does not read, that is not a regular file of fleetd's
  user with mode 0600, or that names a lease or a client's key twice, stops fleetd from starting:
  starting without it could hand a slot to a second holder, and moving it aside would restart
  every resource's generation. Restore it from a backup, or, with every command that holds a lease
  of the device stopped, write one with no leases and each resource's generation above any its
  holders saw. The file keeps the generation of every resource it has named, so one left out of
  the config for a while goes on from where it was. A device without `[resources]` neither reads
  nor writes it, and starts whatever it holds.

The holder fences itself ([Fencing and durability](#fencing-and-durability)): it renews every
quarter of `ttl_s`, and once renewals have failed for half of it it sends TERM to its command's
process group, and KILL after a grace of at most a quarter of `ttl_s`. A lost or refused lease
(`expired`, `not_found`, `forbidden`) stops the command at once. So the command is gone before
fleetd could give its slot to anyone else.

`leases` lists each resource (`ResourceInfo`) and each lease (`LeaseInfo`). A client of the
`monitor` role sees a lease's resource, slot, expiry and an opaque holder hash only; the `lease`
role and above also see its project and issue. Seats and accounts are never sent.

#### Jobs and records

Jobs are fixed work a device's [runners](#runnersname) do under a lease; records are each
resource's samples. Their requests and types are fixed in revision 2 with the leases', so devices
upgrade once. A fleetd without `[runners]` answers every job request `not_supported`, and one
without `[resources]` answers `records` so, as a fleetd before them does.

```json
{"id": 4, "body": {
  "op": "job_submit",
  "runner": "arm",
  "params": {"arm": "identity-3"},
  "commit": "3f9c2a71d04b8e65aa1b2c3d4e5f60718293a4b5",
  "deadline": 1700003600,
  "holder": {"boot_id": "6c1e…", "pid": 4242, "start_ticks": 123456, "project": "repo", "issue": 42},
  "priority": "work",
  "key": "6c1e…:4242:123456:5f3a09c2d4e6b8a1"
}}
```

- **What a job names.** A runner and its parameters, never an argv, an environment or a path. Its
  `params` must be exactly the runner's `params`, each value 1 to 256 of `[A-Za-z0-9._,:+=@/-]`,
  starting with a letter, a digit or `_` and holding no `..` component, so it cannot read as an
  option, an absolute path or a step out of the checkout; anything else is `bad_request`, as is a
  `deadline` already past. `commit` is the 40- or 64-digit commit the runner fetches; nothing else
  can name code. An unknown runner is `not_found`.
- **Queueing.** `submitted` carries the job id and its token, which cancels it; it is told to the
  submitter only. A submit whose `key` names a job of the same client, holder and runner gets that
  job back; one of another is `forbidden`. A runner at `max_queued` jobs queued or running is
  `busy`. The job joins the device's lease queue at once, as an acquire for a slot of a resource of
  the runner's `kind` whose labels meet its `match`, in the same order as the ticks' acquires
  ([Leases](#leases)): class, then the project's leases there, then age; `allow_clients` and
  `[leases.max_class]` apply to it as to them. Jobs are not counted against the lease limits,
  which bound connections a job does not hold, but against their own: `[jobs] max_per_client` and
  `max_per_holder` jobs queued or running, refused `forbidden`. A `deadline` further than `[jobs]
  max_deadline_s` ahead is `bad_request`. A job not granted by its `deadline` ends `failed`, `not
  started by its deadline`.
- **Running.** Once granted, fleetd holds the job's lease and renews it itself, fetches the commit
  and runs the runner in a checkout of it ([Job sandbox](#job-sandbox)), within the runner's
  `timeout_s` from the grant, and releases the lease when the job ends. A lease lost (`max_hold_s`
  among the reasons) stops the job, `failed`. The holder's liveness does not end a job: it runs on
  the device whatever host its tick is on.
- **Following.** `job_status` answers the job (`JobInfo`); `jobs` lists them, newest first, at
  most 256 and as many as fit a frame. `job_wait`, which needs the `lease` role since a job's log
  and artifacts are its submitter's, streams the job's whole log from its start as
  `event` frames, follows it while it is queued or runs, with an empty `event` every 30 seconds,
  then sends one `artifact` frame per artifact and `job_end` with its state and record. A job that
  never started reports the first resource its runner could have had, slot 0 and `run_s` 0. A
  `JobInfo`'s `project` and `issue` are shown to the `lease` role and above, as for leases.
- **Cancelling.** `job_cancel` with the job's token takes a queued job out of the queue and stops a
  running one's process group, TERM and then KILL; both end `cancelled`. An ended job is left as
  it is. Another token is `not_found`.
- **Records.** `JobRecord` keeps how long the job waited for its slot, how long it ran and the
  resource and slot that ran it. Ended jobs are kept for `session_retention_s`, and at most the
  newest 1024.
- **Restarts.** A job fleetd finds queued or running when it starts becomes `failed`, `fleetd
  restarted while the job ran`. Its runner started through fleetd's gate, which ran it only once
  its process group was recorded and synced, with its leader's start time and the boot it counts
  from; a gate whose fleetd died first never runs it. Once fleetd serves, it stops every such
  group at once, each where `/proc` confirms it is still the runner's: the same boot, and its
  leader running at that start time with `FLEET_JOB` naming the job in its environment, or gone.
  A leader at that start time whose environment no longer names the job, as after an `env -i`,
  may still be the runner, and is kept, unsignalled; only another start time marks a reused id. Once the group is gone, or confirmed another's, the job's lease is given back and its
  checkout removed. A live group that cannot be confirmed, as on a device without `/proc`, is not
  signalled, and keeps the job's lease and its checkout. That lease is restored for at most one
  TTL, and its recorded group keeps the slot one TTL past that, so the slot is held about two
  lease lifetimes, not for as long as the group runs. Each later start looks at the group again,
  and a pruned job's checkout goes with it.

`records` with `since` (Unix seconds) answers the samples taken at `since` or later, in time
order, as many as fit one frame, ending only between two sampling times, so a reader asks again
from the last sample's time plus one until a reply is empty. At each `[metrics]`
`sample_interval_s` fleetd samples every resource (`ResourceSample`): its busy slots, its card's
use and memory from the GPU probe when the resource names its card (`gpu`), the opaque holder of
each busy slot, and the runners of the jobs on it. It keeps the samples of the current and the
previous UTC day, so at least the last 24 hours, in `<state_dir>/records/`, one file a day capped
at 256 MiB.

#### Dispatch request

```json
{"id": 1, "body": {
  "op": "dispatch",
  "adapter": "claude",
  "workdir": "/srv/work/repo-42",
  "model": "sonnet",
  "prompt": "Fix the failing test in…",
  "timeout_s": 3600,
  "labels": {"issue": "42"}
}}
```

| Field | Rule |
|---|---|
| `adapter` | `[a-z0-9][a-z0-9_-]{0,31}` |
| `workdir` | absolute, at most 4096 bytes, no NUL. Absolute is `/…`, or a Windows drive's `X:\…` or `X:/…`, and never two separators first (`//host/share`, `/\host`), which name a share or a device on Windows; a device refuses one that is not absolute on its own OS with `bad_request` |
| `model` | optional; `[A-Za-z0-9][A-Za-z0-9._:/@+-]{0,127}` |
| `prompt` | 1 byte to 256 KiB of UTF-8, with no control characters (C0, DEL or C1) other than tab, LF and CR. It is a JSON string, not base64. Excluding control characters bounds JSON escaping to twice the size, so a dispatch always fits in one frame. |
| `timeout_s` | optional; 1 to 604800 |
| `labels` | optional; at most 16; keys `[a-z0-9][a-z0-9_.-]{0,63}`, values at most 256 bytes with no control characters. `issue` holds an issue number by convention. A key repeated in the JSON object keeps its last value. |

A request never names an executable, arguments or environment: the decoder rejects such fields
as unknown.

### Types

```text
DeviceInfo  { name, hostname, os, kernel, arch, cpus: u32, fleetd_version, platform: Platform? }
Platform    { family: "linux" | "macos" | "freebsd" | "windows" | "other", arch,
              capabilities: { procfs, flock, lslocks, setsid, gnu_stat, gnu_date: bool,
                              timeout: "timeout" | "gtimeout" | null, pgrep: bool } }
Metrics     { sampled_at: unix s, uptime_s, load: [f64; 3], cpu_percent: f32 (0-100),
              memory: Memory, swap: Memory, disks: [Disk], gpus: [Gpu] }
Memory      { total_bytes, used_bytes }
Disk        { mount, total_bytes, available_bytes }
Gpu         { index: u32, name, util_percent: f32?, memory_total_bytes?, memory_used_bytes?,
              temperature_c: f32? }
AdapterInfo { name, models: [model], max_concurrent: u32, running: u32 }
Session     { id, adapter, origin: "dispatched" | "discovered", state: SessionState,
              pid: u32?, started_at: unix s, ended_at: unix s?, cwd?, exe?, model?, summary,
              labels: {key: value} }
SessionState: {"kind": "running"}
            | {"kind": "exited", "code": i32}
            | {"kind": "signalled", "signal": i32}
            | {"kind": "cancelled"}
            | {"kind": "timed_out"}
            | {"kind": "failed", "message": string}

Holder       { boot_id, pid: u32, start_ticks: u64, project, issue: u64? }
ResourceInfo { name, kind: "gpu" | "cpu" | "docker" | "build" | "quiet", slots: u32, held: u32,
               waiting: u32, labels: {key: value}, max_hold_s }
Grant        { lease, token, resource, resource_kind, slot: u32, generation: u64, expires_at,
               ttl_s: u32, env: {name: value} }
LeaseInfo    { resource, slot: u32, expires_at, holder: hash, project?, issue?, kept: bool }
JobInfo      { job, runner, phase: "queued" | "running" | "ended", holder: hash, project?, issue?,
               submitted_at, started_at?, ended_at?, state: SessionState?, record: JobRecord? }
JobRecord    { wait_s, run_s, resource, slot: u32 }
Artifact     { name, size_bytes, data: base64 }
ResourceSample { at, resource, busy_slots: u32, util_percent: f32?, memory_used_bytes?,
                 holders: [hash], runners: [runner] }
```

A `LeaseInfo`'s or `JobInfo`'s `project` and `issue` are absent for a `monitor` client. Lease ids
are `l-<unix grant>-<16 hex>`, job ids `j-<unix submit>-<16 hex>`, both `[A-Za-z0-9][A-Za-z0-9_-]{0,63}`;
a holder hash is 16 hex digits, a token 32. Resource and runner names follow the adapter rule, a
project `[A-Za-z0-9][A-Za-z0-9._-]{0,99}`, a boot id `[A-Za-z0-9][A-Za-z0-9-]{0,63}`, a key
`[A-Za-z0-9][A-Za-z0-9._:-]{0,127}`; `matches` holds at most 16 conditions.

`?` marks a field that is `null` when unknown, except `platform`, which is absent: from a fleetd
before revision 1, and to a client before it. All byte counts are `u64` bytes; all times are
Unix seconds.

Every string in a report other than `event` data comes from the device. fleetd replaces control
characters in them with U+FFFD and cuts each at 1024 bytes (`MAX_REPORTED_STR`) on a character
boundary. Labels and JSON escaping can still make 256 sessions larger than a frame, so fleetd
also stops adding sessions to a `sessions` reply when the next would take it past 1 MiB
(`MAX_FRAME_LEN`), and sets `truncated`. The hub still treats them as untrusted: its human
tables replace control characters again, and the dashboard passes them through its redaction.
`fleet logs` and `fleet dispatch --wait` write `event` data raw to a pipe, since it is the
agent's own output, and with its control characters replaced to a terminal (see
[fleet](#fleet)).

- An `AdapterInfo` with `max_concurrent` 0 is discovery-only: it cannot be dispatched to.
  `models[0]` is the model a dispatch without `model` gets.
- `platform` is the device's platform record, as `harness platform --json` prints a host's
  (docs/INSTANCE.md, Platform): the family and the `arch` fleetd was built for, and each
  capability the harness relies on, found once at fleetd's start on the `PATH` it runs with,
  which its agents inherit unless an adapter's `env` sets another. `arch` is Rust's name for it,
  `[a-z0-9][a-z0-9_]{0,31}` (`Arch`). A `family` this version does not name reads as `other`,
  and `capabilities` ignores a capability it does not know (see [Revisions](#revisions)); every
  other field is strict. A Windows device's record has every capability false and `timeout`
  null. Nothing branches on the family; `--require` checks the capabilities.
- `DeviceInfo.name`, fleetd's `device` key and the hub's registry keys are device names:
  `[a-z0-9][a-z0-9.-]{0,62}` (`DeviceName`).
- A session id matches `[A-Za-z0-9][A-Za-z0-9_-]{0,63}`. fleetd mints `d-<unix start>-<8 hex>`
  for a dispatched session and `p-<pid>-<unix start>` for a discovered one.
- `pid` is `null` once a dispatched session's process has gone.
- `signalled` means a signal fleet did not send. A cancel gives `cancelled`, a timeout gives
  `timed_out`, whatever signal ended the process.
- `failed` means fleetd could not start the process, or lost track of it across a restart.

### Errors

An error is `{"code": "...", "message": "..."}`. Codes are stable strings; scripts match on them.
A message is for people and never holds a prompt, environment value or secret.

| Code | Sent by | Meaning |
|---|---|---|
| `unauthorized` | fleetd | the role does not permit the request, or the peer's certificate carries no valid role or is revoked |
| `forbidden` | fleetd | the device's policy refuses it: workdir outside the roots, model not allowed, a discovery-only adapter, or `logs`, `wait` or `cancel` on a discovered session |
| `bad_request` | fleetd | the frame did not decode or a value failed validation |
| `not_found` | fleetd | no such adapter or session, or the workdir does not exist |
| `busy` | fleetd | the adapter is at `max_concurrent`, or the unix socket is at `max_connections` |
| `too_large` | fleetd | a frame exceeded 1 MiB |
| `version_mismatch` | fleetd, hub | the peers' protocol versions differ |
| `unavailable` | fleetd | `fleetd --stdio` found no running daemon to relay to |
| `internal` | fleetd | a fault inside fleetd, such as a failed spawn |
| `unreachable` | hub | the hub could not connect, or the transport failed during the handshake |
| `timeout` | hub | the device did not answer within the hub's timeouts |
| `protocol` | hub | the device broke the protocol: an undecodable frame, a wrong id, a missing `end`, or a grant whose environment fails the hub's check |
| `not_supported` | fleetd, hub | revision 2: the peer does not offer the request: a device before revision 2 asked for a lease, job or records, a fleetd without `[runners]` asked for a job, or one without `[resources]` for records |
| `expired` | fleetd | revision 2: the lease ran out, or ended, before the renewal arrived |

From revision 2, `forbidden` also covers a lease the resources' `allow_clients` or a limit
refuses, a renewal past `max_hold_s`, an acquire whose key names another client's lease, and a
holder on this device that is not running; `busy`, a held slot when the acquire does not wait or
its wait ran out, and a device at `max_waiters`; `not_found`, no matching resource and an unknown
lease or wrong token.

## Transports

All three carry the same frames, and the server side is the same code.

### local

The hub connects to fleetd's unix socket on the same host. The socket is mode 0600 inside a
directory of mode 0700 owned by fleetd's user. fleetd reads the peer's uid with
`UnixStream::peer_cred` and closes any connection whose uid is not its own, before reading a
frame. The role granted is at most `[unix] max_role`.

On Windows the socket is a named pipe, `\\.\pipe\fleetd-<SID>` by default, and both ends check
the other, since any user may create a pipe of a name not taken yet ([The named
pipe](#the-named-pipe)).

### ssh

The hub runs, as an argv with no shell:

```text
ssh -T -a -x -o BatchMode=yes -o ClearAllForwardings=yes -o ForwardAgent=no \
    -o PermitLocalCommand=no -o ControlPath=none -o ControlMaster=no \
    [-o OPTION]... -- TARGET fleetd --stdio
```

and speaks the protocol over the child's stdin and stdout. ssh does the authentication.

A device is less trusted than the hub, and a compromised one must not be able to use the hub's
ssh agent, X display or local ports to reach other machines. The fixed options therefore turn off
agent and X11 forwarding, every port forward, `LocalCommand`, and connection sharing, so a control
master another session opened with its own forwards is never reused. ssh keeps the first value
it obtains for an option, and command-line options come before `~/.ssh/config`, so neither the
user's ssh config nor a device's `ssh_options` can turn them back on. On top of that, fleet.toml
refuses `ssh_options` whose key, in any case, is one of:

- `ForwardAgent`, `ForwardX11`, `ForwardX11Trusted`, `LocalForward`, `RemoteForward`,
  `DynamicForward`, `Tunnel`: they forward the hub's agent, display or ports to the device;
- `ProxyCommand`, `ProxyJump`, `LocalCommand`, `PermitLocalCommand`, `RemoteCommand`,
  `KnownHostsCommand`, `PKCS11Provider`, `SecurityKeyProvider`: they run a command or load a
  library on the hub, route the connection elsewhere, or replace the pinned remote command;
- `Include`, `Match`: they read further config that could do any of this;
- `ControlPath`, `ControlMaster`, `ControlPersist`: they share or keep a connection;
- `SendEnv`, `SetEnv`: they send the hub's environment, or set one, on the device;
- `StrictHostKeyChecking`, `UserKnownHostsFile`, `GlobalKnownHostsFile`, `HostKeyAlias`,
  `VerifyHostKeyDNS`, `CheckHostIP`: they weaken or redirect host key checking.

An option must be one `Key=value` string with an ASCII alphanumeric key, so ssh's other
spellings (`Key value`, `Key = value`, `-oKey=value`) are refused rather than parsed around the
list. Those settings belong in the user's own `~/.ssh/config` if they are wanted at all.

`fleetd --stdio` is a relay: it reads the client's `Hello`, connects to the running daemon's unix
socket, completes the handshake there asking for the lesser of the client's role, `--role` and
`[stdio] max_role` at the client's revision, returns the daemon's `Hello` to the client, and then
copies bytes both ways until either side closes. With `--client NAME`, from revision 2 it also
names the key to the daemon (`Hello.client`), which counts that key's leases and checks
`allow_clients` as `ssh:NAME`; without it, an ssh peer is the local client `unix`. fleetd reads
`client` only from a unix peer, which is its own user. Sessions therefore belong to the daemon and outlive the ssh connection.
If no daemon is running, the relay sends a `Hello` granting `monitor`, then an `unavailable`
error with id 0, and exits 1. If its config does not load, it answers the same way with an
`internal` error, and exits 2.

Pin the key's command in the device's `~/.ssh/authorized_keys`, so the key can do nothing else:

```text
command="/usr/local/bin/fleetd --stdio --role monitor",restrict ssh-ed25519 AAAA… hub-monitor
command="/usr/local/bin/fleetd --stdio --role dispatch",restrict ssh-ed25519 AAAA… hub-dispatch
command="/usr/local/bin/fleetd --stdio --role lease --client hub-b",restrict ssh-ed25519 AAAA… hub-b
```

This works the same over a LAN and over Tailscale (MagicDNS names as `TARGET`).

### tls

fleetd listens on TCP with rustls, TLS 1.3 only, and requires a client certificate.

- `fleet pki` makes a private CA (rcgen, ECDSA P-256). No webpki roots and no OpenSSL are used
  anywhere.
- fleetd accepts a client whose certificate chains to `[tls] ca`. The hub accepts a server whose
  certificate chains to its CA and carries a DNS SAN equal to the device's `server_name`.
- A client certificate carries its role as a SAN URI, `fleet:role:monitor`, `fleet:role:lease` or
  `fleet:role:dispatch`. A certificate without exactly one such URI, or whose serial is in
  `revoked_serials`, is refused after the `Hello` exchange with an `unauthorized` error (id 0),
  and the connection closes.
  The role granted is the lesser of the certificate's role and the `Hello`'s. Lease limits and
  `allow_clients` name the client `tls:<common name>` (the subject's CN; `tls:serial:<hex>` without
  one).
- [Network policy](#network-policy) is applied before the TLS handshake.

## Security model

### What is trusted

| Trusted | Why |
|---|---|
| the device operator and `fleetd.toml` | the operator decides what may run on the device |
| fleetd's OS user | fleetd runs as it; anything with that uid already controls fleetd's agents |
| the hub operator, `fleet.toml` and the client keys | they hold the credentials |
| the CA key | it mints every identity; it stays on the machine that ran `fleet pki init` |

| Untrusted | How it is handled |
|---|---|
| the network and any peer before authentication | CIDR filter, mutual TLS, ssh, uid check, frame cap, timeouts, connection limits |
| request contents, even from an authenticated dispatcher | decoded strictly, validated, and limited to choices the adapter allows |
| device responses, at the hub | decoded strictly; displayed only through the dashboard's redaction |
| agent output | treated as data; never interpreted |

### Authentication and roles

| Transport | Authenticated by | Role granted at most |
|---|---|---|
| local | peer uid equals fleetd's uid; on Windows the pipe client's process runs as fleetd's user | `[unix] max_role` (default `dispatch`) |
| ssh | ssh keys; `authorized_keys` pins the command | `--role` on the pinned command, and `[stdio] max_role` |
| tls | client certificate chaining to `[tls] ca` | the certificate's `fleet:role:` URI |

#### Roles

`monitor ⊂ lease ⊂ dispatch`: each role permits everything the one before it does.

| Request | monitor | lease | dispatch |
|---|---|---|---|
| `status`, `sessions`, `logs`, `wait`, `leases`, `jobs`, `job_status`, `records` | yes | yes | yes |
| `lease_acquire`, `lease_renew`, `lease_release`, `job_submit`, `job_wait`, `job_cancel` | no | yes | yes |
| `dispatch`, `cancel` | no | no | yes |

`Role::permits(op)` and `Op::required_role()` in fleet-proto are this table. fleetd checks every
request against the granted role, and refuses one it does not permit with `unauthorized`. The hub
asks for the least role a command needs: `dispatch` and `cancel` ask for `dispatch`, taking a
lease asks for `lease`, everything else for `monitor` (`fleet leases --detail` asks for `lease`).
A host that only takes leases gets a lease-only identity: a certificate with `fleet:role:lease`, or
an ssh key pinned to `--role lease`. The `lease` role is granted only from revision 2
([Revisions](#revisions)).

What a role sees of a lease: a `monitor` client sees its resource, slot, expiry and an opaque
holder hash, never its project or issue; the `lease` role and above see those too. No role is ever
sent a lease's token but its acquirer, nor any seat or account.

### Network policy

These apply to the tls transport:

- `listen` is an explicit `IP:port`. A host name is a config error. fleetd refuses to bind
  `0.0.0.0` or `::` unless `allow_cidrs` is non-empty.
- When `allow_cidrs` is non-empty, a peer whose address is in none of them is closed right after
  `accept`, before the TLS handshake. IPv4-mapped IPv6 addresses are matched as IPv4.
- The tls listener has its own connection budget, `[tls] max_connections`, apart from the unix
  socket's (top-level `max_connections`, which ssh relays also count against). A tls connection
  holds a place from `accept` to close, so peers that have not authenticated, or never will, can
  fill only the tls budget and never lock out local or ssh clients. Within it, at most
  `[tls] max_connections_per_ip` come from one peer, and at most `[tls] max_handshakes` are
  still in their TLS handshake or `Hello`, so slow handshakes cannot fill it either; a finished
  handshake gives its slot back. A peer is one IPv4 address, IPv4-mapped IPv6 included, or one
  IPv6 /64, since a single host commonly holds a whole /64.
- A tls connection over any of these limits is closed right after `accept`, before the handshake;
  a unix one over `max_connections` gets a `Hello` granting `monitor`, then a `busy` error with
  id 0.
- `handshake_timeout_s` bounds the TLS handshake plus the `Hello`. `idle_timeout_s` closes a
  connection that sends no frame while it has no request in progress.

### Dispatch sandbox

A dispatch only selects among what the operator configured. For an adapter:

- `exe` is an absolute path, fixed in the config. There is no shell anywhere, and no PATH lookup.
- `args` is a fixed list. The only substitutions are `{model}`, the requested model if it is in
  the adapter's `models` allowlist (else `models[0]`), and `{workdir}`, the canonical workdir.
  Model names cannot begin with `-`, so they cannot read as options.
- The prompt goes to the child's stdin, never into argv. fleetd writes it, closes stdin, and does
  not store it.
- The workdir is canonicalized (symlinks resolved) and must be one of the adapter's
  `workdir_roots` or below one, compared by path components. The child runs there, and
  `{workdir}` is the canonical path. This stops a request from naming a path outside the roots;
  it does not stop a process that can write inside the roots from swapping a directory on that
  path for a symlink between the check and the spawn. On Linux, fleetd reads the child's
  `/proc/<pid>/cwd` right after the spawn and kills the process group when it is outside the
  roots, but the child has already started by then. A working directory is not a sandbox: the
  agent can read and write anything fleetd's user can.
- The environment is cleared. The child gets `HOME` and `PATH` from fleetd's environment (on
  Windows `USERPROFILE` and `SystemRoot` too), plus
  each name in `env_allow` that fleetd's environment sets, then the adapter's static `env` table,
  then `FLEET_SESSION` (the session id), `FLEET_SESSION_TICK` and `FLEET_ADAPTER` (the adapter
  name), which no table can override. `FLEET_SESSION_TICK` names `<state_dir>/sessions/<id>/tick`,
  which fleetd writes right after the spawn (mode 0600, by rename) as the agent's
  `pid starttime bootid`, from field 22 of `/proc/<pid>/stat` and `/proc/sys/kernel/random/boot_id`,
  and removes when the session ends: the harness's
  `harness tick-pid` takes the process it records as the tick. Without `/proc` no file is
  written, so a harness tick there could claim nothing; the harness dispatches its ticks with
  `FLEET_REQUIRE=procfs`. Secrets therefore come from the device, never from the
  request.
- At most `max_concurrent` dispatched sessions of the adapter run at once.
- The effective timeout is the lesser of the request's `timeout_s` and the adapter's.
- The child runs in its own process group, on Windows in a Job Object it cannot leave, which it
  enters through fleetd's gate ([Job Objects](#job-objects)). Its stdout and stderr are pipes that
  fleetd drains
  into `<state_dir>/sessions/<id>/output.log` (mode 0600), up to `log_max_bytes`; beyond that
  fleetd appends one line `[fleetd: log truncated]` and discards the rest while still draining, so
  the agent never blocks on output.
- On Linux, fleetd sets `RLIMIT_CORE` to 0 and `RLIMIT_NOFILE` to `rlimit_nofile` on the child
  with `prlimit` right after spawning it. They are best-effort: the child runs without them until
  then, so anything it forks in that moment keeps fleetd's limits, and a failed `prlimit` is
  logged, not fatal. Other systems get no rlimits.
- Cancel and timeout send SIGTERM to the process group, then SIGKILL after `kill_grace_s`, through
  rustix's safe wrappers. When the agent exits on its own, anything left in its group gets the
  same SIGTERM then SIGKILL, so no helper outlives its session. On Windows each ends the whole
  job at once.
- On Windows a batch file (`.cmd`, `.bat`), such as an npm shim, runs through cmd.exe, which
  reads its arguments again: an argument holding `%`, `!`, `^`, `&`, `|`, `<`, `>`, `(`, `)`, `"`
  or a control character is refused, a fixed one at load and a `{workdir}` at dispatch,
  `forbidden`.
- fleetd logs every dispatch and cancel at info level with the peer's identity: the certificate's
  subject and serial, or `unix uid N`. A `--stdio` relay reaches the daemon over the socket, so
  ssh peers log as `unix uid N`; the relay logs its own connection and granted role.

Discovery is read-only, and one scan of the process table answers every `sessions` request and
session lookup for 2 seconds, so a discovered session can appear or vanish up to that late. It
reports only processes of fleetd's own uid unless
`[discovery] all_users` is true. A process in the process group of a session fleetd dispatched is
reported once, as that dispatched session. A session's `summary`, dispatched or discovered, is the
executable's base name followed by the flag names in its argv (elements that start with `-`, cut
at any `=`), at most 8 flags and 120 bytes. Values and positional arguments, which can hold
prompts or secrets, are never included. A discovered session's `model` is the value after a
`--model` flag, when that value is a valid model name.

### Job sandbox

A job selects among what the operator configured for its runner, as a dispatch does for its
adapter, and everything a job brings with it is data:

- **The code is a commit an allowed ref reaches.** For every job fleetd makes a fresh bare
  repository, `<state_dir>/jobs/<id>/repo.git`, in fleetd's own state and outside every
  `workdir_root`, that no job has run beside yet. It fetches the runner's `allow_refs`
  (`refs/heads/*` by default) from the runner's `repo`, which the job cannot name, into it, and
  runs the job only if `git merge-base --is-ancestor` finds its commit under one of the tips that
  fetch brought, so the tips and the objects come from one fetch in one repository. A pull
  request's head, or an object the server merely holds, never runs, and nothing an earlier job
  could plant (refs, replace refs, grafts, a commit-graph, alternates, a config or a repository
  for git to discover) is consulted: every git command names its repository with `--git-dir`,
  under a `GIT_CEILING_DIRECTORIES` of its own directory. The commit is checked out, detached,
  from that repository at `<workdir_root>/<runner>/<job id>`, and both go when the job ends. The cost is a fetch of the
  allowed refs' whole history for every job; narrow `allow_refs`, such as the namespace ticks push
  their issue branches to, keep it small.
- **git runs bare of anything but fleetd's settings.** Every git command runs with the runner's
  absolute `git`, no shell and no PATH lookup, the commit and the paths as whole arguments, a
  cleared environment (`HOME`, `PATH`, the runner's `env_allow` and `env`,
  `GIT_TERMINAL_PROMPT=0`), neither the system's nor the user's git config
  (`GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`; a fetch over ssh still finds the key
  through `SSH_AUTH_SOCK` in `env_allow`), no replace objects or grafts, and
  `core.hooksPath=/dev/null`, `core.fsmonitor=false`, `protocol.allow=never` with only the
  repository's own protocol (`file`, `https` or `ssh`) allowed, no commit-graph or
  multi-pack-index, `fetch.fsckObjects`, no submodule recursion unless the runner sets
  `submodules`, no automatic gc or maintenance, and Git LFS's filter off. Each git command runs in
  its own process group, which a cancel or a timeout kills whole, and only the last 8 KiB of its
  output is kept. On Windows the empty file is `NUL`, and the hooks directory one fleetd never
  makes in the job's own directory: Git for Windows reads `/dev/null` as `C:\dev\null`, which any
  user may create.
- **The argv is the runner's.** `exe` is an absolute path and `args` a fixed list whose only
  substitutions are the runner's `{param}`s, each one whole value, `{workdir}` (the checkout) and
  `{commit}`.
- **The child** starts through fleetd's gate (`fleetd --exec-gated`), which leads its process
  group and becomes the runner only once fleetd has recorded that group, synced, and told the
  device's lease; it runs in the checkout, with stdin from `/dev/null` and a
  cleared environment: `HOME` and `PATH`, the runner's `env_allow` from fleetd's environment, its
  static `env` (which may not name `FLEET_*`), then the grant's `env` ([Leases](#leases)), then
  `FLEET_JOB` (the job id), `FLEET_JOB_ARTIFACTS` (the directory its artifacts go in) and
  `FLEET_RUNNER`, which no table overrides. fleetd checks the child's working directory against
  `workdir_root` right after the spawn on Linux, sets `RLIMIT_CORE` 0 and `RLIMIT_NOFILE` to the
  runner's `rlimit_nofile`, and stops the group, TERM and then KILL, on its timeout, a cancel or a
  lost lease, and whatever is left of it when the runner exits. The job's lease records the
  runner's group, so, as for a tick's command, its slot stays held while the group runs, past a
  renewal that came too late, for at most one TTL; without `/proc`, while any group of that id
  runs, for no longer.
- **Output is bounded.** git's output and the child's go to `<state_dir>/jobs/<id>/output.log`
  (mode 0600) up to the runner's `log_max_bytes`, as a session's log does. Artifacts are the regular
  files directly in `FLEET_JOB_ARTIFACTS` (`<state_dir>/jobs/<id>/artifacts`) whose names are
  artifact names, in name order, at most `max_artifacts` of them and each at most
  `artifact_max_bytes`; each is opened without following a symlink, so a job cannot make fleetd
  read a file outside that directory, and anything else there is left out.

The hub checks what comes back: it keeps the last 64 KiB of a job's output, at most 64 artifacts,
each base64 of the size it claims within one event, and an artifact's name, which can never be a
path.

### Fencing and durability

A lease must never have two holders, nor outlive its holder.

- **The holder fences itself.** A lease that is not renewed ends `ttl_s` after the last renewal
  fleetd received. The holder renews every quarter of `ttl_s` and checks before each renewal that
  its command is still the process it started; once renewals have failed for half of `ttl_s`,
  counted from the send of the last one that succeeded on the monotonic clock and on the wall
  clock, whichever reaches it first (the monotonic one stands still while a host is suspended), it
  sends TERM to
  the command's process group, and KILL after at most a quarter of `ttl_s`. A renewal answered
  `expired`, `not_found` or `forbidden` (`max_hold_s`) stops the command at once. Each attempt
  has a sixteenth of `ttl_s`, at most 2 seconds; one that takes longer drops its connection, and
  the next, as soon after, opens a new one, so a stalled connection is replaced long before the
  fence. The command is therefore gone at three quarters of `ttl_s` after the last renewal fleetd
  could have received, before it can hand the slot on.
- **The command dies with its renewer.** `harness lease run` starts the command under a keeper
  that leads the command's process group and kills the whole group once the renewer is gone,
  whatever killed it: a session's cancel or timeout, a tool's timeout, the OOM killer. On Linux
  the keeper asks for a parent-death signal and checks its parent once it has, so a parent that
  died before is noticed too; on macOS and elsewhere, which have none, it checks its parent five
  times a second. The keeper catches TERM, INT and HUP, so a signal to the group does not end its
  watch.
- **The slot is held while the command's group runs.** The renewer names the command's process
  group in a renewal right after it starts the keeper, and the keeper starts the command only once
  the device has it. On the holder's own device fleetd then keeps the slot held, past the lease's
  expiry or its holder's end, while that group runs, for at most one TTL past the expiry and never
  past `max_hold_s` (see [Leases](#leases) for which groups it takes). So a command whose keeper
  and renewer were both killed gets no second holder beside it for that long. A device without
  `/proc`, such as macOS, has no boot id and keeps no slot this way; there the keeper alone stops
  the command.
- **fleetd checks the holder on its own device.** A holder whose boot id is the device's is
  checked every second by its pid and start time; once no such process runs, its leases are
  renewed no more, and their slots free when they are released or run out.
- **A grant never waits on a client that is gone.** A new grant whose request ends before the
  grant is queued on its connection, or that reaches a waiter whose connection has closed, is
  given back at once. One queued but lost in the connection's last write is not: its holder gets
  it back by retrying with the same key, or it runs out at its TTL. A retry's grant is never given
  back, since its holder may hold it already.
- **The generation** goes into the holder's environment as `FLEET_LEASE_GEN`, so whatever the
  holder drives and can compare generations can refuse a holder that was fenced.
- **Durable before the answer.** A grant, renewal or release is synced to disk before it is
  answered; a restart keeps each lease for the lesser of what it had left and its own TTL, by the
  boot clock on the same boot. Generations only go up; one that would overflow refuses the grant.
- **`grant_env` is checked twice.** fleetd checks it when it loads its config; the hub checks
  every grant again before any of it reaches the holder, since a device is less trusted than the
  hub: at most 16 names, each `FLEET_LEASE_*` or on its kind's list (`CUDA_VISIBLE_DEVICES` for
  `gpu` and `quiet`, `DOCKER_HOST` for `docker`, none for the other kinds) and none containing `TOKEN`,
  `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL` or `KEY`, and each value at most 1024 bytes,
  without control characters or a password in a URL. A grant that fails is released and refused
  as `protocol`. `{slot}` is the only placeholder.
- **Limits are on authenticated identity**: per client (`unix`, `ssh:<name>`, `tls:<common
  name>`) and per holder, never per asserted project; a resource's `allow_clients` admits only the
  clients it names, and `[leases.max_class]` caps each client's class. fleetd remembers waiting
  ages for at most 256 client names, the oldest forgotten first.

### Files

| Path | Mode | Owner |
|---|---|---|
| `state_dir` | 0700 | fleetd's user; fleetd creates it and refuses to start if it exists with another owner or group/other permission bits. Only the directory itself is checked: its parents must be owned by the operator and not writable by others |
| the unix socket | 0600 | fleetd's user, inside a 0700 directory, checked like `state_dir` |
| `<state_dir>/sessions/<id>/session.json`, `output.log` | 0600 | fleetd's user |
| `<state_dir>/leases.json` | 0600 | fleetd's user; every lease with its token, and each resource's generation |
| `<state_dir>/jobs/<id>/job.json`, `output.log`, `artifacts/` | 0600, 0700 for directories | fleetd's user; a job with its token, its log and its artifacts |
| `<state_dir>/records/samples-<day>.jsonl` | 0600 | fleetd's user; the resources' samples |
| `<state_dir>/jobs/<id>/repo.git` | 0700 | fleetd's user; the job's own repository, while it runs |
| `<workdir_root>/<runner>/` | 0700 | fleetd's user; each job's checkout, `<job id>`. The root itself is the operator's, checked as `workdir_roots` are |
| a TLS private key (`[tls] key`, the hub's `key`, `ca.key`) | 0600 or 0400 | its reader; fleetd and fleet refuse a key file with group or other permission bits |

On Windows each mode is a DACL instead, and the unix socket a named pipe ([Windows
devices](#windows-devices)).

### What fleet does not protect against

- A compromised account of fleetd's user, or of the hub operator, and any other process running
  as fleetd's user, agents included: it can, for one, swap a workdir for a symlink as a dispatch
  starts. Run fleetd as a dedicated user that runs nothing else, with `workdir_roots` only that
  user and trusted users can write.
- A dispatcher doing harm through an allowed agent in an allowed workdir. A `dispatch` role is
  the power to run that agent; grant it as such, keep certificates short-lived, and keep
  `workdir_roots` to directories only trusted users can write.
- A device that lies in its reports, or a lease-role client that lies about the project or issue
  of its holder: those only order waiters, and limits never count them.
- Ticks that raise their own lease priority. Ticks run as the harness's own user, so on one host
  a tick can write a slot record of its own, or talk to the socket directly, and so pick its
  class, project and issue. `harness lease run` reads the state directory and the repository from
  harness.env, but finds harness.env through `HARNESS_HOME`, which comes from the environment, so
  a tick can point it at a harness.env of its own too. The class caps contain it: a client capped
  at `work` reorders only its own work and cannot starve other hosts, and `max_per_client`,
  `max_per_holder` and `max_hold_s` bound the rest. Running ticks under a uid of their own is the
  stronger answer.
- `allow_clients` and the limits against local processes. A peer of fleetd's own uid may name
  itself any `ssh:<name>` client in its `Hello`, since it already controls fleetd: the names tell
  ssh keys apart, they do not bind local processes.
- A command that leaves its process group: a `setsid` child, or a container `docker run -d`
  starts, is not stopped by the group kill, nor kept in the slot's count. fleetd puts no command
  in a cgroup. On Windows no process leaves its Job Object, but a command can have another process
  start one for it outside the job: the Task Scheduler, WMI, a service or a COM server.
- A holder whose command, on a device that is not the holder's own, keeps running after both its
  keeper and its renewer were killed; the runner's `harness lease release` at the tick's end stops
  it (docs/INSTANCE.md, Leases).
- A job's own code. Jobs run as fleetd's user, so a job's code can tamper with anything that
  user owns: another job's repository or checkout while it runs, wherever it lies, fleetd's state, even
  fleetd.toml. `allow_refs` governs what a tick may submit: no commit that no allowed ref carries,
  such as a stranger's pull request, ever runs. It does not contain a job whose code already runs.
  The sandbox keeps a job's parameters out of the argv's shape and its commit from running
  anything during the fetch and checkout, not its code from doing what fleetd's user may. Grant
  `job_submit`, the `lease` role, as such, and give runners only repositories whose allowed refs
  trusted ticks push. Running jobs under a uid of their own, or in a container, is the way to real
  isolation, and is not built yet.
- A job's runner after fleetd restarted on a device without `/proc`, such as macOS, or after a
  record from another boot: with nothing to confirm its group is still the runner's, it is not
  signalled, and its slot is held about two lease lifetimes, so a runner that goes on longer can
  run beside the slot's next holder.
- Two hubs placing quiet leases at once: `QUIET_HOSTS_MAX` is checked by each hub before it asks,
  so two asking together can pass it briefly.
- Certificate revocation beyond `revoked_serials`, which fleetd checks against the client's leaf
  certificate only; to revoke an intermediate or at scale, reissue the CA.
- On a Windows device ([Windows devices](#windows-devices)):
  - an administrator, or any process with the backup or debug privilege, which reaches the pipe
    and every private file whatever their DACL, as root does on Unix;
  - a process that takes a gone holder's pid within the second the holder ended, which passes for
    it, since creation times are kept to the second;
  - a process of fleetd's user that duplicates fleetd's handle to a Job Object, which it may, since
    it can open fleetd's process: the job, and what runs in it, then outlives fleetd and its end.
    That process could do as much to fleetd itself;
  - a workdir swapped for a junction as a dispatch starts, which is not caught, as on macOS;
  - a job that swaps its artifact directory for a junction between fleetd's check and its reads,
    which can have fleetd read files through it: Windows opens no file relative to an open
    directory.

## Windows devices

fleetd and the hub build and run on Windows, so a Windows machine can be a device that runs agent
CLIs. The launcher, the harness's ticks and `harness lease` stay on Linux and macOS, or WSL
(docs/ARCHITECTURE.md, Platforms). The protocol, the TLS and ssh transports and the sandbox's
rules are the same everywhere; this section is what Windows gives differently. A Windows device's
platform record says `family` `windows`, so the hub places by what it offers, as for any device.

`crates/fleet-win` holds the Windows calls, each over a maintained crate's safe API, so no crate
of the workspace holds unsafe code: `interprocess` for the named pipe and its client's process id,
`win32job` for Job Objects, `windows-permissions` for owners and DACLs, and `sysinfo` for a
process's user and creation time. `windows-permissions` has had no release since 2021; its calls
are few and thin, and a DACL it cannot decode reads as not private.

### The named pipe

The local transport is a named pipe. `[unix] socket` names it, `\\.\pipe\fleetd-<SID>` by default,
the SID being fleetd's user's, which is where the hub's `local` device looks without a `socket`.
Pipe names are one namespace for every user of the machine, with no directory to keep others out,
so both ends check the other:

- fleetd creates the pipe with a protected DACL that grants its user and SYSTEM full access and no
  one else any, and refuses remote clients. Creating it fails when any instance of that name
  exists, whoever made it, and fleetd then exits 1: it never shares a pipe another user made.
- fleetd reads each client's process id as Windows recorded it when the client connected, and
  closes a client whose process does not run as fleetd's user, or whose user cannot be read,
  before reading a frame, as it does a unix peer of another uid. The DACL keeps other users out
  already; this holds should a DACL ever not. Logs name such a peer `pipe pid N`.
- The hub and `fleetd --stdio` read the pipe's owner from the handle they opened and refuse a
  pipe owned by anyone but their own user, SYSTEM or the Administrators (who own what an elevated
  fleetd creates), `unreachable`, so a pipe another user made first cannot take their requests.
  They open it at the identification level, so no server, even one that holds the privilege to
  impersonate, can act as them.
- A client that connects and leaves before fleetd waits on its instance does not stop the next:
  the instance it left is handed out as connected, found closed and dropped, and the next instance
  already listens.

TLS is unchanged on Windows. With `listen = "127.0.0.1:<port>"` it is the local option for a
client that cannot reach the pipe, such as a harness under WSL, whose Linux is another machine to
Windows. ssh works where Windows' OpenSSH server runs the pinned `fleetd.exe --stdio`, which relays
to the pipe.

### Job Objects

- Every dispatched session, job runner and git command runs in a Job Object that ends every
  process in it once its last handle closes, and fleetd holds the handle. Every process the
  command starts joins it, and fleetd allows no breakaway, so no process leaves it on its own
  ([What fleet does not protect against](#what-fleet-does-not-protect-against)).
- A process joins a job only once it has started, so a command must start nothing before then.
  An agent and each git command of a job therefore start through fleetd's gate, as a runner does
  on every system, and one whose job cannot be made does not run: the gate
  (`fleetd --exec-gated-stdin`) runs the agent as its child only once fleetd has put the gate in
  the job and written its word on the gate's stdin. The gate reads the word through a handle of
  its own, unbuffered, so the prompt after it reaches the agent whole, and exits with the agent's
  code. A session's `pid` is the gate's.
- Windows has no TERM that every process can catch, so a cancel, a timeout, a lost lease and a
  stop end the whole job at once; `kill_grace_s` bounds only the wait for the output. As on Unix,
  fleetd records why before it ends the job, so the session ends `cancelled` or `timed_out`,
  though Windows gives every process a job ends exit code 0.
- Windows closes fleetd's handles when fleetd exits, however it exits, so sessions and runners end
  with fleetd, on a clean shutdown too. A restart finds no runner of an earlier run left: it waits
  for a recorded runner's gate, by its pid and creation time, to be gone, then gives back the
  job's lease and removes its checkout.
- Every child gets a console of its own without a window (`CREATE_NO_WINDOW`), so it neither
  flashes one on the desktop nor receives the Ctrl+C typed at fleetd's console.
- The hub's lease holder, which runs a command for `harness lease run` under the harness's
  keeper, is Unix's only, as the harness's ticks are. A Windows device refuses a process group
  named in a renewal, since there is none it could watch.

### Files

- `state_dir` and every directory fleetd creates get a protected DACL: full control for fleetd's
  user and SYSTEM, which what is created inside inherits. It is set on a handle to the new
  directory opened without following a link, so a junction swapped in is refused, not restricted. Each mode check of [Files](#files) is a
  check of the owner and the DACL instead, made on the open handle: `state_dir`, the leases file,
  a job's record and `[tls] key`, and the hub's keys. The file must be owned by fleetd's user, or
  by SYSTEM or the Administrators, who own what an elevated process creates, and no entry of its
  DACL may grant anyone else any access, CREATOR OWNER and OWNER RIGHTS aside; no DACL at all
  grants everyone everything. A check that cannot be made fails closed.
- Windows gives a new file its directory's inheritable entries as it creates it, so a file made
  in a private directory is private from its first moment, before anyone else could open it. So
  fleetd makes its files only in directories it has checked, and `fleet pki` writes a key only
  into a directory private to its user: one it creates with the protected DACL, or one that
  passes the check, refusing any other. It checks each key it writes on the open handle.
- A file opened without following a link opens a symlink or junction as itself, and is refused.
- Windows cannot sync a directory; a rename's durability rests on NTFS's journal.
- An `exe`, a `git` or a runner's `exe` is any regular file: Windows runs a file by its extension.

### A process's identity

A process's start time is its creation time in seconds since the Unix epoch. A creation time never
repeats for a pid, across boots too, so the two name one process, and the boot only has to tell
this machine's processes from another's: it is `epoch-` and a random secret of 32 hex digits, kept
in `<state_dir>/boot` with the boot time it was made at, and made again once the boot time has moved
by more than a minute, as a reboot moves it. It is never reported, so no client elsewhere can name
it; a holder on the device, which can read fleetd's state as its user, names it with the pid and
creation time of a process that runs, and gets `gpu` and `cpu` leases. A restart confirms a runner
by its gate's pid and creation time. Without a boot clock the leases file is restored by the wall clock, as on macOS. The
working-directory check after the spawn and the rlimits are Linux's only.

### Paths and agents

- fleetd reads `%APPDATA%\fleetd\fleetd.toml` and keeps its state in `%LOCALAPPDATA%\fleetd`;
  `disks` is `['C:\']` and `git` `C:\Program Files\Git\cmd\git.exe` by default.
- A requested workdir is checked by its text before anything opens it: it must be a drive path,
  `X:\…`, whose every component Windows reads as written, and within a root, compared in any
  case, or it is `bad_request` or `forbidden`. Opening a share's path (`\\host\share`, or
  `//host/share`, which the wire refuses on every OS) would offer the device user's credentials to
  the host it names, and a device path (`\\.\pipe\x`) would open a device. Only then is it
  canonicalized and checked again. Each of its components is looked at without following it, and
  one that is a symlink or junction is refused, `forbidden`: Windows follows a link to a share as
  readily as one to a local directory. Unlike Unix, Windows takes no workdir through a link.
- A canonical path is a drive path: the `\\?\` prefix Windows gives it is dropped where the rest
  names the same file, and any other, such as a path past 259 characters, is refused, at load for
  a root and `not_found` for a workdir.
- The sandbox copies `USERPROFILE`, Windows' `HOME`, and `SystemRoot`, without which Windows' own
  libraries fail to load, besides `HOME` and `PATH`, and sets `NoDefaultCurrentDirectoryInExePath`
  for every child, so cmd.exe finds no program in the working directory before `PATH`: an npm
  `.cmd` shim runs `node`, which a workdir could otherwise hold. A runner names a script of its
  checkout by its path, `.\run.cmd`, not `run.cmd`.
- An agent CLI's `exe` may be its `.exe` or a `.cmd` shim, as npm installs one. A batch file runs
  through cmd.exe, which reads its arguments again, so fleetd refuses one an argument holding `%`,
  `!`, `^`, `&`, `|`, `<`, `>`, `(`, `)`, `"` or a control character: a fixed one at load, a
  `{workdir}` at dispatch (`forbidden`), a job's argv as it starts (`failed`). A model name or a
  job's parameter never holds one.
- Discovery compares `match_exe` with a process's name without `.exe`, in any case, and finds
  fleetd's user's processes by their SID. A CLI npm installed runs as `node.exe`, which no name
  tells from other Node programs; discovery finds native builds, such as `claude.exe`.
- GPUs come through the probe, as elsewhere: `gpu_probe = ['C:\Windows\System32\nvidia-smi.exe',
  ...]` with the arguments of [`[metrics]`](#metrics).

## Recipes

### LAN only (a company network)

The device is reachable only inside the office network and never from the internet.

`fleetd.toml` on the device:

```toml
device = "dev-a"

[tls]
listen = "192.0.2.10:7443"          # the device's LAN address, not 0.0.0.0
allow_cidrs = ["192.0.2.0/24"]      # the office subnet
ca = "/etc/fleetd/ca.pem"
cert = "/etc/fleetd/dev-a.pem"
key = "/etc/fleetd/dev-a.key"
```

`fleet.toml` on the hub:

```toml
[tls]
ca = "pki/ca.pem"
cert = "pki/hub.pem"
key = "pki/hub.key"

[devices.dev-a]
transport = "tls"
address = "192.0.2.10:7443"
```

Do not forward the port at the network edge. A host firewall that admits 7443 from the subnet
only is a second layer.

### Tailscale

Bind the device's tailnet address and admit only the tailnet range; tailnet ACLs decide which
nodes may reach the port.

```toml
device = "dev-a"

[tls]
listen = "100.64.0.10:7443"         # `tailscale ip -4` on the device
allow_cidrs = ["100.64.0.0/10"]
ca = "/etc/fleetd/ca.pem"
cert = "/etc/fleetd/dev-a.pem"
key = "/etc/fleetd/dev-a.key"
```

```toml
[devices.dev-a]
transport = "tls"
address = "dev-a:7443"              # MagicDNS
```

Start fleetd after tailscaled has the address (for systemd, `After=tailscaled.service` and
`Restart=on-failure`), since binding an address the host does not yet have fails. In the tailnet
policy, admit port 7443 on the devices only from the hub's tag.

### ssh only

Leave `[tls]` out of `fleetd.toml`, pin the hub's key with `command="…fleetd --stdio --role …",
restrict` (see [ssh](#ssh)), and register the device with `transport = "ssh"`. Nothing listens on
the network beyond sshd.

### Certificates

```bash
fleet pki init                                   # pki/ca.pem, pki/ca.key
fleet pki issue-server dev-a --ip 192.0.2.10     # pki/dev-a.pem, pki/dev-a.key
fleet pki issue-client hub --role dispatch       # pki/hub.pem, pki/hub.key
```

Copy `ca.pem`, `dev-a.pem` and `dev-a.key` to the device; `ca.key` never leaves the hub.

## fleetd.toml

fleetd reads, in order, `--config PATH`, `$FLEETD_CONFIG`, `$XDG_CONFIG_HOME/fleetd/fleetd.toml`,
`$HOME/.config/fleetd/fleetd.toml`; on Windows `--config PATH`, `%FLEETD_CONFIG%`,
`%APPDATA%\fleetd\fleetd.toml`. A missing file, a TOML error, an unknown key, a wrong type or
a value outside its range is a startup error that names the key, and fleetd exits 2. Paths must
be absolute unless the table says otherwise.

### Top level

| Key | Type | Default | Meaning |
|---|---|---|---|
| `device` | string | required | the device's name, a `DeviceName`: 1 to 63 of `[a-z0-9.-]`, starting with a letter or digit. It is `DeviceInfo.name` and, with `[tls]`, must be a DNS SAN of `[tls] cert`. |
| `state_dir` | path | `$XDG_STATE_HOME/fleetd`, else `$HOME/.local/state/fleetd`; on Windows `%LOCALAPPDATA%\fleetd` | sessions, logs and the default socket; see [Files](#files) |
| `session_retention_s` | integer ≥ 0 | 604800 | how long an ended dispatched session (metadata and log) is kept |
| `log_max_bytes` | integer ≥ 4096 | 67108864 | per-session log cap |
| `kill_grace_s` | integer 1 to 300 | 10 | the wait between SIGTERM and SIGKILL; on Windows, which ends a job at once, only the wait for its output |
| `max_connections` | integer 1 to 4096 | 32 | open unix socket connections, the ssh relays' included; tls has its own budget |
| `max_streams` | integer 1 to 4096 | 128 | `logs`, `wait` and `job_wait` streams open at once, daemon-wide, and at most a quarter of the open-file limit; tls clients take at most half. `--check` prints it only with `[resources]` |
| `handshake_timeout_s` | integer 1 to 300 | 10 | TLS handshake plus `Hello` |
| `idle_timeout_s` | integer ≥ 1 | 300 | a connection with no request in progress that sends nothing this long is closed |

### `[unix]`

The unix listener always runs; the ssh relay depends on it.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `socket` | path | `<state_dir>/fleetd.sock`; on Windows `\\.\pipe\fleetd-<SID>` | fleetd creates the parent directory 0700 if missing and refuses one with another owner or group/other bits. At startup a socket file nothing answers on is removed; one something answers on means another fleetd is running, and fleetd exits 1. On Windows it names a pipe, `\\.\pipe\` and a name without a backslash, and a pipe of that name that exists already makes fleetd exit 1 |
| `max_role` | `"monitor"`, `"lease"` or `"dispatch"` | `"dispatch"` | the most a same-uid local peer gets |

### `[stdio]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `max_role` | `"monitor"`, `"lease"` or `"dispatch"` | `"dispatch"` | the most `fleetd --stdio` asks for; `--role` can only lower it |

### `[metrics]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `sample_interval_s` | integer 1 to 3600 | 5 | how often CPU and the GPU probe are sampled; `status` returns the latest sample |
| `disks` | array of paths | `["/"]`; on Windows `['C:\']` | mount points to report; one not mounted is left out |
| `gpu_probe` | array of strings | absent (no GPUs) | the probe's argv; `gpu_probe[0]` absolute. It runs with a cleared environment plus `PATH`. |
| `gpu_probe_timeout_s` | integer 1 to 60 | 5 | a probe still running is killed, and that sample has no GPUs |

The probe prints one line per GPU: `index, name, utilization %, memory total MiB, memory used
MiB, temperature °C`, comma-separated. That is the output of

```toml
gpu_probe = ["/usr/bin/nvidia-smi",
  "--query-gpu=index,name,utilization.gpu,memory.total,memory.used,temperature.gpu",
  "--format=csv,noheader,nounits"]
```

A field that is empty or `[N/A]` becomes `null`. A line that does not parse is skipped, and
logged at warn level at most once per minute. Other vendors' tools need a small wrapper that
prints the same lines.

### `[discovery]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `all_users` | boolean | false | also report other users' agent processes; their `cwd` and `exe` are `null` where unreadable |

Discovery scans the process table on each `sessions` request, and when a `logs`, `wait` or
`cancel` names a session fleetd did not dispatch.

### `[tls]`

Absent means fleetd listens on no TCP port.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `listen` | string | required | `IP:port`, such as `192.0.2.10:7443` or `[2001:db8::10]:7443`; no host names |
| `allow_cidrs` | array of CIDR strings | `[]` | peers admitted before the handshake; empty admits any peer that reaches `listen`, and is refused with a wildcard `listen` |
| `ca` | path | required | PEM file with one or more CA certificates that client certificates must chain to |
| `cert` | path | required | PEM chain, leaf first; the leaf must have a DNS SAN equal to `device`, checked at startup |
| `key` | path | required | PEM private key (PKCS#8, SEC1 or PKCS#1), mode 0600 or 0400, owned by fleetd's user |
| `max_connections` | integer 1 to 4096 | 64 | open tls connections, from `accept` to close |
| `max_connections_per_ip` | integer 1 to `max_connections` | 8, or `max_connections` if lower | open tls connections from one peer: an IPv4 address or an IPv6 /64 |
| `max_handshakes` | integer 1 to `max_connections` | 32, or `max_connections` if lower | tls connections still in the TLS handshake or `Hello` |
| `revoked_serials` | array of strings | `[]` | client certificate serials to refuse, as hex (case, `:` separators and leading zeros ignored) |

### `[adapters.<name>]`

One table per adapter; `<name>` follows the adapter rule `[a-z0-9][a-z0-9_-]{0,31}`. An adapter
without `exe` is discovery-only.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `preset` | `"claude"`, `"codex"` or `"agy"` | none | fills every key below that the table leaves out, except `exe` and `workdir_roots` |
| `exe` | path | none | the agent CLI. Must be an executable regular file at startup; on Windows any regular file, such as an `.exe` or a `.cmd` shim. Absent: discovery-only. |
| `args` | array of strings | preset, else `[]` | the fixed argv after `exe`. `{model}` and `{workdir}` are replaced wherever they appear; any other `{` or `}` is a config error. |
| `models` | array of model names | preset, else `[]` | the allowlist; `models[0]` is the default. Required non-empty when `args` uses `{model}`. A request naming a model not listed is `forbidden`. |
| `workdir_roots` | array of paths | required with `exe` | each must exist; canonicalized at startup, on Windows to a drive path |
| `env_allow` | array of names | `[]` | variables copied from fleetd's environment; each `[A-Za-z_][A-Za-z0-9_]*`. `HOME` and `PATH` are always copied. |
| `env` | table of strings | `{}` | variables the operator sets for the child, applied after the `env_allow` copy, so they win over it; names `[A-Z_][A-Z0-9_]*` (`HOME` and `PATH` included), values without NUL. `--check` prints them, so secrets belong in `env_allow` instead |
| `max_concurrent` | integer 1 to 64 | preset, else 1 | dispatched sessions running at once |
| `timeout_s` | integer 1 to 604800 | preset, else 3600 | the longest a session may run |
| `match_exe` | array of strings | preset, else the base name of `exe` | process names (or executable base names) that discovery attributes to this adapter; on Windows compared without `.exe`, in any case |
| `rlimit_nofile` | integer ≥ 64 | 4096 | the child's open-file limit, on Linux |

A discovery-only adapter needs `match_exe`; `max_concurrent`, `timeout_s`, `workdir_roots`,
`env_allow` and `env` do not apply to it, and it reports `max_concurrent` 0.

Presets:

| Preset | `args` | `models` | `match_exe` | `max_concurrent` | `timeout_s` |
|---|---|---|---|---|---|
| `claude` | `["-p", "--model", "{model}"]` | `["opus", "sonnet", "haiku"]` | `["claude"]` | 1 | 3600 |
| `codex` | `["exec", "--model", "{model}", "-"]` | none: set `models` | `["codex"]` | 1 | 3600 |
| `agy` | `["--model", "{model}", "--input-format", "stream-json", "--output-format", "stream-json"]` | none: set `models` | `["agy"]` | 1 | 3600 |

A preset grants the agent no permissions of its own. An unattended agent usually needs a
permission flag, and the operator adds it to `args` knowingly (agy's is
`--dangerously-skip-permissions`). Every preset reads the prompt from stdin, which fleetd writes as
the dispatch sent it. agy reads it only as stream-json, one NDJSON message a line, so a dispatch to
the `agy` preset must send that line, `{"event":"user","message":{"content":"<prompt>"}}`. fleetd
stays out of what an agent's stdin means: a transform there would be one more parser of untrusted
text, and a wrapper script one more file the device must trust.

**Name an agy adapter `agy`.** The harness knows an adapter only by its name, which fleet status
reports, not by its preset, which only the device's config holds. It sends the stream-json line and
reads agy's result for the adapter named `agy` and no other: an adapter of another name that runs
agy gets a plain prompt, and every tick on it ends in agy's error.

An adapter named after any agent but claude, codex or agy gets claude's and codex's limit messages
by default. One that runs Gemini CLI, which the harness has no profile for, needs its own
`AGENT_LIMIT_RE_<adapter>` in harness.env, or its usage limits fail its ticks without cooling them.

Example:

```toml
device = "dev-a"

[metrics]
disks = ["/", "/srv"]

[adapters.claude]
preset = "claude"
exe = "/usr/local/bin/claude"
args = ["-p", "--model", "{model}", "--permission-mode", "acceptEdits"]
workdir_roots = ["/srv/work"]
env_allow = ["ANTHROPIC_API_KEY"]
max_concurrent = 2

[adapters.aider]
match_exe = ["aider"]               # discovery only
```

### `[leases]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `ttl_s` | integer 10 to 3600 | 120 | how long a lease lasts without a renewal; its holder fences itself after half of it, done by three quarters, so at 10 s a quarter, 2.5 s, is left before the device's expiry |
| `aging_s` | integer ≥ 0 | 600 | how long a `work` waiter waits before it is served as `lane` |
| `keepalive_s` | integer 1 to 60 | 15 | how often a waiting acquire is sent `waiting` |
| `max_per_client` | integer 1 to 4096 | 16 | leases one authenticated client holds or waits for |
| `max_per_holder` | integer 1 to 4096 | 4 | leases one tick holds or waits for |
| `max_waiters` | integer 1 to 4096 | 64 | acquires waiting at once |
| `max_class` | table of client to `"landing"`, `"lane"` or `"work"` | `{}` | the highest class each client is served in; `"*"` names every client not listed, such as `max_class = { "*" = "work", "tls:hub" = "landing" }` |

### `[resources.<name>]`

One table per resource; `<name>` follows the adapter rule. Without any, fleetd grants no lease and
everything else behaves as before.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `kind` | `"gpu"`, `"cpu"`, `"docker"`, `"build"` or `"quiet"` | required | what it is, which decides what `grant_env` may set; a `gpu` or `cpu` lease is only for a holder on this device, since a card index or CPU set means nothing elsewhere, and fleetd checks that by `/proc` |
| `slots` | integer 1 to 64 | 1 | leases held at once, one slot each |
| `labels` | table of strings or numbers | `{}` | `key=value` pairs that acquires match on; keys follow the label rule; `family` and `arch` are set from the device's platform and may not be set here |
| `max_hold_s` | integer 1 to 2592000 | 86400 | past it, a lease is not renewed |
| `grant_env` | table of strings | `{}` | the holder's environment: names `FLEET_LEASE_*` or the kind's own (`CUDA_VISIBLE_DEVICES` for `gpu` and `quiet`, `DOCKER_HOST` for `docker`), none naming a credential, nor `FLEET_LEASE_GEN`, `FLEET_LEASE_SLOT` or `FLEET_LEASE_RESOURCE`, which fleetd sets itself; values at most 1024 bytes without control characters or a password in a URL; `{slot}` is replaced by the slot number, and any other `{` or `}` is a config error |
| `allow_clients` | array of strings | `[]` (any client) | the clients that may lease it: `unix` (a local peer, or an ssh relay without `--client`), `ssh:<name>` (a relay pinned with `--client <name>`), `tls:<common name>` |
| `excludes` | array of kinds and resource names | `["build", "docker"]` | for a `quiet` resource only: the kinds, and the other resources by name, its leases keep off the device ([Leases](#leases)); never `quiet` |
| `quiet_wait_s` | integer 1 to 86400 | 600 | for a `quiet` resource only: how long an acquire waits while excluded leases already held hold it up |
| `quiet_max_hold_s` | integer 1 to `max_hold_s` | 3600 | for a `quiet` resource only: past it, a quiet lease is not renewed |
| `quiet_max_per_client` | integer 1 to 64 | 1 | for a `quiet` resource only: quiet leases one client holds or waits for at once |
| `gpu` | integer 0 to 1023 | none | for a `gpu` resource only: its card's index in the GPU probe's lines, which its records read the card's use from |

Example, a machine with two cards and a docker daemon:

```toml
[resources.gpu0]
kind = "gpu"
labels = { vram_gb = 24, model = "a6000" }
grant_env = { CUDA_VISIBLE_DEVICES = "0" }

[resources.gpu1]
kind = "gpu"
labels = { vram_gb = 80, model = "h100" }
grant_env = { CUDA_VISIBLE_DEVICES = "1" }
allow_clients = ["unix", "tls:hub"]

[resources.docker]
kind = "docker"
slots = 4
grant_env = { DOCKER_HOST = "unix:///run/docker.sock" }
```

A timing host, its builds and its card: a timing job of a `quiet` runner gets the card from the
quiet lease, which keeps builds and other jobs off the card meanwhile.

```toml
[resources.build]
kind = "build"
slots = 4

[resources.gpu0]
kind = "gpu"
gpu = 0
grant_env = { CUDA_VISIBLE_DEVICES = "0" }

[resources.timing]
kind = "quiet"
excludes = ["build", "docker", "gpu0"]
grant_env = { CUDA_VISIBLE_DEVICES = "0" }
quiet_wait_s = 900
allow_clients = ["tls:hub"]
```

### `[jobs]`

What bounds jobs, whose queue holds no connection; printed by `--check` only with `[runners]`.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `max_per_client` | integer 1 to 4096 | 16 | jobs one authenticated client has queued or running, well under a runner's `max_queued` (64 by default), so one client cannot fill a runner |
| `max_per_holder` | integer 1 to 4096 | 16 | jobs one tick has queued or running |
| `max_deadline_s` | integer 60 to 2592000 | 604800 | how far ahead a job's `deadline` may be |

### `[runners.<name>]`

One table per runner; `<name>` follows the adapter rule. Without any, fleetd runs no job and
answers every job request `not_supported`. See [Jobs and records](#jobs-and-records) and
[Job sandbox](#job-sandbox).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `kind` | resource kind | required | the kind of resource each job takes a lease on; at least one configured resource of it must meet `match` |
| `match` | array of conditions | `[]` | `key=value`, `key>=N` or `key<=N` on the resource's labels, at most 16 |
| `exe` | path | required | an executable regular file at startup |
| `args` | array of strings | `[]` | the fixed argv after `exe`; `{workdir}`, `{commit}` and each `{param}` are replaced wherever they appear, any other `{` or `}` is a config error |
| `params` | array of names | `[]` | the parameters every job must fill in: `[a-z][a-z0-9_]{0,31}`, at most 16, neither `workdir` nor `commit` |
| `repo` | string | required | where commits are fetched from: an absolute path (on Windows a drive path too), or a `file://`, `https://`, `ssh://` or `user@host:path` URL; its protocol is the only one a fetch may use |
| `workdir_root` | path | required | an existing directory; the runner's clone and its jobs' checkouts live in `<workdir_root>/<name>` |
| `git` | path | `/usr/bin/git`; on Windows `C:\Program Files\Git\cmd\git.exe` | an executable regular file at startup |
| `submodules` | boolean | false | check submodules out too, under the same protocol rule |
| `env_allow` | array of names | `[]` | variables copied from fleetd's environment, such as `SSH_AUTH_SOCK` for a fetch over ssh |
| `env` | table of strings | `{}` | variables the operator sets, names `[A-Z_][A-Z0-9_]*` outside `FLEET_*`, values without NUL; `--check` prints them |
| `timeout_s` | integer 1 to 604800 | 3600 | the longest a job may take from its grant, fetch and checkout included; at most the `max_hold_s` of every resource it matches |
| `allow_refs` | array of ref patterns | `["refs/heads/*"]` | the refs of `repo` whose tips a job's commit must be reachable from: `refs/...` of `[A-Za-z0-9._/-]`, a `*` only as the whole last component |
| `log_max_bytes` | integer 4096 to 1073741824 | 16777216 | the job's log cap |
| `max_artifacts` | integer 0 to 64 | 16 | artifacts a job may leave |
| `artifact_max_bytes` | integer 1 to 49152 | 49152 | one artifact's size, so its base64 fits one event |
| `max_queued` | integer 1 to 4096 | 64 | the runner's jobs queued or running at once |
| `rlimit_nofile` | integer ≥ 64 | 4096 | the child's open-file limit, on Linux |

Example, identity arms on any card with at least 24 GB:

```toml
[resources.gpu0]
kind = "gpu"
gpu = 0
labels = { vram_gb = 24 }
grant_env = { CUDA_VISIBLE_DEVICES = "0" }

[runners.arm]
kind = "gpu"
match = ["vram_gb>=24"]
exe = "/bin/sh"
args = ["scripts/run-arm.sh", "{arm}"]
params = ["arm"]
repo = "git@git.example.com:team/repo.git"
workdir_root = "/srv/jobs"
env_allow = ["SSH_AUTH_SOCK"]
timeout_s = 7200
```

### Running harness ticks on a device

A device that runs the harness's dispatched ticks needs a platform with `procfs` (Linux), and its
own harness checkout, with its `harness` binary built, and its own instance. Point the adapter at them with `env`, and give the claude preset a `timeout_s` that
covers the tick budget:

```toml
[adapters.claude]
preset = "claude"
exe = "/usr/local/bin/claude"
workdir_roots = ["/srv/work"]
env_allow = ["ANTHROPIC_API_KEY"]
timeout_s = 7200                    # at least the tick budget

[adapters.claude.env]               # a PATH set here must keep the harness binary on it
HARNESS_HOME = "/srv/harness"
HARNESS_BIN = "/srv/harness/target/release/harness"   # a tick claims through it
HARNESS_INSTANCE_DIR = "/srv/harness-instance"
TARGET_REPO = "/srv/work/repo"
```

### Lifecycle

- fleetd persists each dispatched session's `session.json` under `state_dir`. After a restart,
  a session recorded as running becomes `failed` with the message `fleetd restarted while the
  session ran`. Its processes are not signalled; any still alive show up through discovery.
- fleetd keeps its leases in `leases.json` under `state_dir` and restores them as
  [Leases](#leases) says; a resource no longer configured, or a slot past its `slots`, drops the
  leases on it.
- On SIGTERM or SIGINT, fleetd stops accepting, closes its connections, removes its socket and
  exits 0. Dispatched sessions are not signalled, but their output pipes close with fleetd, so
  an agent that writes again gets SIGPIPE or EPIPE. On Windows Ctrl+C, Ctrl+Break, a closed
  console and a system shutdown do the same, and every session and runner ends with fleetd, its
  Job Object closing.
- Ended sessions older than `session_retention_s` are deleted, metadata and log together, as are
  the oldest ended sessions beyond the newest 1024.

## fleet.toml

fleet reads `--config PATH`, else `$FLEET_CONFIG`, else `$HARNESS_INSTANCE_DIR/fleet.toml`. An
empty `$FLEET_CONFIG` or `$HARNESS_INSTANCE_DIR` counts as unset, so resolution falls through to
the next source. No path, a missing file, a TOML error, an unknown key, a wrong type or a value
outside its range is an error that names the key, and fleet exits 2. Relative paths resolve
against the directory of fleet.toml; a leading `~/` expands to `$HOME`.

### Top level

| Key | Type | Default | Meaning |
|---|---|---|---|
| `connect_timeout_s` | integer 1 to 300 | 10 | connect, transport handshake and `Hello` |
| `request_timeout_s` | integer 1 to 3600 | 30 | a single-frame answer |
| `stream_idle_timeout_s` | integer ≥ 60 | 120 | a stream with no frame this long is dead |
| `ssh` | string | `"ssh"` | the ssh program; a bare name is looked up in PATH |

### `[tls]`

The client identity for tls devices. Required if any device uses `transport = "tls"` without its
own keys.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `ca` | path | required | the CA that server certificates must chain to |
| `cert` | path | required | the client certificate (PEM chain, leaf first) |
| `key` | path | required | its private key, mode 0600 or 0400 |

### `[devices.<name>]`

`<name>` is a `DeviceName` (1 to 63 of `[a-z0-9.-]` starting with a letter or digit), and not `auto`. Devices keep
their file order, which is the registry order everywhere. A key that applies to another transport
is an error.

| Key | Type | Default | Applies to | Meaning |
|---|---|---|---|---|
| `transport` | `"local"`, `"ssh"` or `"tls"` | required | all | |
| `auto` | boolean | true | all | whether `--device auto` may pick it |
| `socket` | path | `$XDG_STATE_HOME/fleetd/fleetd.sock`, else `~/.local/state/fleetd/fleetd.sock`; on Windows `\\.\pipe\fleetd-<SID>` | local | fleetd's socket; on Windows its pipe, named as fleetd names it |
| `target` | string | required | ssh | the ssh destination, `host` or `user@host`; must not begin with `-` |
| `ssh_options` | array of strings | `[]` | ssh | each passed as `-o OPTION`; each must be `Key=value`, with a key not on the [refused list](#ssh) |
| `remote_command` | array of strings | `["fleetd", "--stdio"]` | ssh | appended after the target; ignored by a pinned `command=` |
| `address` | string | required | tls | `host:port`; the host may be an IP or a DNS name |
| `server_name` | string | the device's `<name>` | tls | the DNS SAN the server certificate must carry |
| `ca`, `cert`, `key` | paths | `[tls]` | tls | this device's own client identity |

Example:

```toml
[tls]
ca = "pki/ca.pem"
cert = "pki/hub.pem"
key = "pki/hub.key"

[devices.here]
transport = "local"

[devices.dev-a]
transport = "tls"
address = "192.0.2.10:7443"

[devices.dev-b]
transport = "ssh"
target = "dev@dev-b.example.com"
ssh_options = ["Port=2222"]
auto = false
```

## CLI

### fleetd

```text
fleetd [--config PATH] [--log-level LEVEL]
fleetd --stdio [--role monitor|lease|dispatch] [--client NAME] [--config PATH]
fleetd --check [--config PATH]
fleetd --version | --help
```

| Mode | Behaviour |
|---|---|
| none | runs the daemon in the foreground, logging to stderr; for a service manager |
| `--stdio` | the ssh relay (see [ssh](#ssh)); `--role` defaults to `dispatch` and can only lower `[stdio] max_role`; `--client` names the key for lease limits and `allow_clients` |
| `--check` | loads and validates the config, including file modes, `exe` and `workdir_roots`, prints the resolved settings, exits 0 or 2 |

`--log-level` is `error`, `warn`, `info` (default) or `debug`. Exit codes: 0 after a clean
shutdown, 1 on a runtime failure, 2 on a usage or config error.

### fleet

```text
fleet [--config PATH] <command>

fleet status   [--json] [--device NAME]...
fleet sessions [--json] [--device NAME]... [--running]
fleet dispatch --device NAME|auto --adapter NAME --workdir PATH [--model M] [--timeout S]
               [--label KEY=VALUE]... [--require CAPABILITY]... [--wait] [--json | --raw]
               (prompt on stdin)
fleet logs     <device> <session> [--lines N] [--follow] [--json | --raw]
fleet cancel   <device> <session> [--json]
fleet leases   [--json] [--device NAME]... [--detail]
fleet records  [--json] [--device NAME]... [--hours H]
fleet pki init         [--dir DIR] [--days N]
fleet pki issue-server <device> [--dir DIR] [--ip IP]... [--dns NAME]... [--days N]
fleet pki issue-client <name> --role monitor|lease|dispatch [--dir DIR] [--days N]
fleet --version | --help
```

- `status` asks every device (or each `--device`) concurrently, at most 16 at a time. It prints
  a table, or with `--json` the [status document](#fleet-status---json). It exits 0 when every
  device answered and 1 when any failed; the output is complete either way.
- `sessions` is the same for sessions. `--running` keeps only sessions in state `running`.
- `dispatch` reads the prompt from stdin, up to the prompt cap; an empty or oversize prompt is an
  error before any connection; like any usage or config error it exits 2, even with `--wait`.
  Without `--wait` it prints the device and session id (`{"device": "dev-a", "session": "d-…"}`
  with `--json`) and exits 0. With `--wait` it writes `fleet: <device>: session <id>` to stderr,
  then sends `wait`, writes the session's output to stdout as it arrives, and exits with the
  agent's status:

  | Session end | Exit code |
  |---|---|
  | `exited` | its code |
  | `signalled` | 128 + the signal |
  | `timed_out` | 124 |
  | `cancelled` | 130 |
  | `failed`, or fleet itself failed (refused, unreachable, lost stream) | 125, with the reason on stderr |

  If fleet receives SIGINT or SIGTERM while waiting, it cancels the session over a new connection,
  best effort, and exits 128 + the signal; on Windows Ctrl+C stands for SIGINT and Ctrl+Break for
  SIGTERM.

  The exit code alone is ambiguous: an agent that exits 124, 125 or 130 itself, or 128 + N, looks
  like a timeout, a fleet failure, a cancel or a signal. A caller that must tell them apart uses
  `--json`: the last line is then `{"state": {…}}` with the session's end, such as
  `{"kind": "exited", "code": 124}` against `{"kind": "timed_out"}`, and when fleet itself
  failed there is no `state` line at all. Without `--json`, a fleet failure writes
  `fleet: <device>: …` to stderr after the `fleet: <device>: session <id>` line, while an
  agent's own exit code writes nothing more there; the session id also lets `fleet sessions
  --json` report the recorded state afterwards.
- `--device auto` asks every device with `auto = true` for its status, concurrently, and keeps
  those that answered, have the adapter with `max_concurrent` above 0 and `running` below it,
  and allow `--model` if one is given, and whose platform offers each `--require` capability. It
  orders them by `load[0] / cpus`, lowest first, ties in registry order, and dispatches to each in
  turn until one accepts. With none left it fails with `not_found` when no device offers the
  adapter, model and capabilities, `busy` when all that do are full, and `unreachable` when none
  answered.
- `--require CAPABILITY` (repeatable; or `FLEET_REQUIRE`, comma-separated, each item trimmed and an
  empty one skipped, so an empty `FLEET_REQUIRE` requires nothing) names a capability of
  [`platform`](#types) the device must offer: `procfs`, `flock`, `lslocks`, `setsid`, `gnu_stat`,
  `gnu_date`, `timeout` or `pgrep`. A named `--device` is asked for its status first, and one that
  lacks any fails with `not_found: the device's platform lacks <capabilities>` before anything is
  dispatched. A device whose fleetd reports no platform is taken to offer them all.
  The record describes fleetd's own `PATH`: an adapter whose `env` sets `PATH` must keep the
  required tools on it.
- `logs` prints the last `--lines` lines (default 200) and, with `--follow`, follows until the
  session ends.
- With `--json`, `logs` and `dispatch --wait` print one JSON object per line instead of raw
  output: `{"data": "…"}` per non-empty event, then `{"state": {…}}` last.
- Without `--json`, when stdout is a terminal, `logs` and `dispatch --wait` replace every control
  character in the output other than tab, LF and CR (ESC and the rest of C0, DEL, and C1
  U+0080–U+009F), every bidi control (U+202A–U+202E, U+2066–U+2069, U+200E, U+200F, U+061C),
  every invisible character (U+00AD, U+180E, U+200B, U+200C, U+2060–U+2064, U+3164, U+FEFF) and
  every tag character (U+E0000–U+E007F) with U+FFFD, so a remote agent cannot drive the terminal
  with escape sequences or make text read differently from what it is. The zero-width joiner
  U+200D and the variation selectors U+FE00–U+FE0F are kept, so emoji survive; on their own they
  cannot reorder or hide text. Strings a device reports, such as names, labels, workdirs and
  error messages, get the same treatment without those exceptions: tab, LF, CR, U+200D and
  U+FE00–U+FE0F are replaced too.
  `--raw` writes the output unchanged. When stdout is not a terminal (a pipe or a file), the
  output is always written unchanged, so logs keep the agent's exact bytes.
- `leases` asks every device (or each `--device`) for its resources and leases, concurrently, and
  prints a table, or with `--json` the [leases document](#fleet-leases---json). It asks for the
  `monitor` role, which shows each lease's holder as an opaque hash; `--detail` asks for `lease`,
  which also shows its project and issue. A device before revision 2 is reported
  `not_supported`. It exits 0 when every device answered and 1 when any failed.
- `records` asks every device (or each `--device`) for its samples over the last `--hours` (1 to
  24, default 6), a page at a time, and prints each resource's busy time, or with `--json` the
  [records document](#fleet-records---json). A device without records is reported
  `not_supported`. It exits 0 when every device answered and 1 when any failed.
- `cancel` prints the cancelled session (`{"device": …, "session": …}` with `--json`) and exits
  0. Cancelling an ended session succeeds.
- `pki` writes into `--dir`, by default `pki/` beside the resolved fleet.toml. The directory is
  created 0700, key files are written 0600, and no file is overwritten: an existing file is an
  error. Keys are ECDSA P-256 and serials random. `init` makes `ca.pem` and `ca.key` (default
  3650 days). `issue-server` makes `<device>.pem` and `<device>.key` with DNS SAN `<device>`,
  each `--dns` and each `--ip`, and serverAuth usage. `issue-client` makes `<name>.pem` and
  `<name>.key`, `<name>` following the device-name rule, with the SAN URI `fleet:role:<role>`
  and clientAuth usage. Leaves default to 397 days. Each prints the files it wrote and the
  serial in hex.

Exit codes, except `dispatch --wait`: 0 success, 1 a device or operation failed, 2 a usage or
config error. Errors go to stderr as `fleet: <device>: <code>: <message>`. Human tables are not
a stable interface; scripts use `--json`.

## JSON output

Each document carries `version` (`OUTPUT_VERSION`, now 1), raised only when a field is removed or
changes meaning. Scripts reading them ignore fields they do not know. The types are in
`fleet_proto::output`; the wire types nested in them decode strictly in Rust and change only with
`PROTOCOL_VERSION` or a revision.

### `fleet status --json`

```json
{
  "version": 1,
  "generated_at": 1700000000,
  "devices": [
    {
      "name": "dev-a",
      "transport": "tls",
      "ok": true,
      "error": null,
      "status": {
        "device": {"name": "dev-a", "hostname": "dev-a.example.com", "os": "Ubuntu 24.04",
                   "kernel": "6.8.0", "arch": "x86_64", "cpus": 16, "fleetd_version": "0.1.0",
                   "platform": {"family": "linux", "arch": "x86_64",
                                "capabilities": {"procfs": true, "flock": true, "lslocks": true,
                                                 "setsid": true, "gnu_stat": true, "gnu_date": true,
                                                 "timeout": "timeout", "pgrep": true}}},
        "metrics": {"sampled_at": 1700000000, "uptime_s": 86400, "load": [0.5, 0.25, 0.12],
                    "cpu_percent": 12.5,
                    "memory": {"total_bytes": 68719476736, "used_bytes": 8589934592},
                    "swap": {"total_bytes": 0, "used_bytes": 0},
                    "disks": [{"mount": "/", "total_bytes": 1099511627776,
                               "available_bytes": 549755813888}],
                    "gpus": [{"index": 0, "name": "Example GPU", "util_percent": 50.0,
                              "memory_total_bytes": 25769803776, "memory_used_bytes": null,
                              "temperature_c": 61.0}]},
        "adapters": [{"name": "claude", "models": ["sonnet", "opus"], "max_concurrent": 2,
                      "running": 1}]
      },
      "sessions": [
        {"id": "d-1700000000-1a2b3c4d", "adapter": "claude", "origin": "dispatched",
         "state": {"kind": "running"}, "pid": 4242, "started_at": 1700000000, "ended_at": null,
         "cwd": "/srv/work/repo-42", "exe": "/usr/local/bin/claude", "model": "sonnet",
         "summary": "claude -p --model", "labels": {"issue": "42"}}
      ],
      "sessions_truncated": false
    },
    {
      "name": "dev-b",
      "transport": "ssh",
      "ok": false,
      "error": {"code": "unreachable", "message": "ssh exited 255"},
      "status": null,
      "sessions": [],
      "sessions_truncated": false
    }
  ]
}
```

| Field | Meaning |
|---|---|
| `devices` | one entry per device asked, in registry order |
| `name`, `transport` | the registry name and transport |
| `ok` | true when the device answered; then `status` is set and `error` is null, otherwise the reverse |
| `status` | the device's `status` answer: `device`, `metrics`, `adapters` as in [Types](#types) |
| `sessions` | the device's `sessions` answer; empty when `ok` is false |
| `sessions_truncated` | the answer's `truncated` |

### `fleet sessions --json`

```json
{
  "version": 1,
  "generated_at": 1700000000,
  "sessions": [
    {"device": "dev-a", "session": {"id": "p-5151-1699990000", "adapter": "codex",
     "origin": "discovered", "state": {"kind": "running"}, "pid": 5151,
     "started_at": 1699990000, "ended_at": null, "cwd": "/srv/work/repo-7",
     "exe": "/usr/local/bin/codex", "model": null, "summary": "codex", "labels": {}}}
  ],
  "errors": [
    {"device": "dev-b", "error": {"code": "timeout", "message": "no answer in 30s"}}
  ],
  "truncated": []
}
```

`sessions` is ordered by device in registry order, then by `started_at`. `errors` lists the
devices that could not be asked, and `truncated` those whose answer was truncated. The dashboard
shows `device`, `adapter`, `pid` or `id`, the age from `started_at`, `cwd`, and the `issue` label
when present.

### `fleet leases --json`

```json
{
  "version": 1,
  "generated_at": 1700000000,
  "devices": [
    {"name": "dev-a", "ok": true, "error": null,
     "resources": [{"name": "gpu0", "kind": "gpu", "slots": 1, "held": 1, "waiting": 0,
                    "labels": {"arch": "x86_64", "family": "linux", "vram_gb": "24"},
                    "max_hold_s": 86400}],
     "leases": [{"resource": "gpu0", "slot": 0, "expires_at": 1700000090,
                 "holder": "3f9c2a71d04b8e65"}]},
    {"name": "dev-b", "ok": false,
     "error": {"code": "not_supported", "message": "the device reads protocol revision 1; leases need 2"},
     "resources": [], "leases": []}
  ]
}
```

With `--detail`, each lease also carries `project` and `issue`.

### `fleet records --json`

```json
{
  "version": 1,
  "generated_at": 1700021600,
  "window_s": 21600,
  "devices": [
    {"name": "dev-a", "ok": true, "error": null,
     "resources": [{"resource": "gpu0", "samples": 4320, "sampled_s": 21600, "held_s": 12960,
                    "used_s": 9720, "runners": {"arm": 7200}}]},
    {"name": "dev-b", "ok": false,
     "error": {"code": "not_supported", "message": "this fleetd keeps no records"},
     "resources": []}
  ]
}
```

| Field | Meaning |
|---|---|
| `window_s` | the window asked for, back from `generated_at` |
| `resources` | each resource that has samples in the window, in name order |
| `samples` | how many |
| `sampled_s` | the time they cover: each sample counts until the next, or for at most twice the usual gap between them, so time the device was down counts as neither busy nor idle |
| `held_s` | the time a slot was held |
| `used_s` | the time its card was in use at 50 % or more; `null` for a resource whose samples carry no card use |
| `runners` | the time each runner's jobs held it |

## Building and testing

```bash
cargo build --release          # target/release/fleetd, target/release/fleet
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo deny check advisories bans licenses sources
```

Every crate forbids `unsafe` code. TLS is rustls with the ring provider; there is no OpenSSL. CI
(`.github/workflows/ci.yml`) runs the commands above but `cargo deny` on Linux, macOS and Windows,
where the Windows tests run Windows' own programs as agents over the named pipe, and the core's
`tests/run.sh` on Linux and macOS,
for every change outside `docs/` and the README. `.github/workflows/deny.yml` runs `cargo deny` when a
manifest or `deny.toml` changes, and weekly for new advisories.
