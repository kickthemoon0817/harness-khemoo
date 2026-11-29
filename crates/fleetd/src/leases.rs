//! Leases on the device's resources: who holds which slot, who waits for one, and the file
//! that keeps them across a restart.
//!
//! Every change is written (write, fsync, rename, fsync of the directory) before its answer
//! leaves, so a lease a holder was told it has survives a crash of fleetd. Deadlines are kept
//! on the monotonic clock; the file keeps them as Unix times, and a restart gives each saved
//! lease the lesser of what it had left and the TTL, so a wall clock set back can never stretch
//! one. Waiters live only in memory: a restart drops them, and their holders ask again.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use fleet_proto::{
    AcquireSpec, ErrorCode, Grant, Holder, HolderHash, HolderToken, IdempotencyKey, LabelKey,
    LeaseId, LeaseInfo, Priority, ResourceInfo, ResourceName, WireError,
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::config::{Config, PLATFORM_LABELS, Resource};
use crate::{os, unix_now};

const FILE: &str = "leases.json";
/// The leases file holds at most a few hundred leases; anything larger is not one fleetd wrote.
const MAX_FILE: u64 = 16 << 20;
/// How long a first queueing is remembered once its waiter has left: long enough for the hub to
/// place the request again, too short to bank age for later.
const REQUEUE_GRACE: Duration = Duration::from_secs(120);
/// How many first queueings are remembered per client, so no client can crowd out another's,
/// and for how many clients: a local peer can name itself anything, so the names are bounded.
const FIRST_SEEN_PER_CLIENT: usize = 64;
const FIRST_SEEN_CLIENTS: usize = 256;
/// How many ended lease ids are remembered, so a renewal that comes late is told `expired`
/// rather than `not_found`.
const GONE_KEPT: usize = 1024;

/// The device's leases.
pub struct Leases {
    cfg: Arc<Config>,
    path: PathBuf,
    /// Each resource's labels, the platform's added, in config order.
    labels: Vec<BTreeMap<LabelKey, String>>,
    /// This boot's id; a holder that names it runs here, and its liveness is checked.
    boot_id: Option<String>,
    hash_key: std::collections::hash_map::RandomState,
    state: Mutex<State>,
}

struct State {
    /// Per resource, in config order: grants so far, which only goes up.
    generations: Vec<u64>,
    /// The generations of resources the file names and the config no longer does, kept so
    /// that a resource configured again goes on from where it was.
    other_generations: BTreeMap<ResourceName, u64>,
    /// Per resource, per slot: the lease holding it.
    slots: Vec<Vec<Option<LeaseId>>>,
    leases: BTreeMap<LeaseId, Lease>,
    waiters: Vec<Waiter>,
    next_waiter: u64,
    gone: VecDeque<LeaseId>,
    /// Per client, when each request first queued: a holder that gives up a wait and queues
    /// the same request again, as the hub does to place it again, keeps its age.
    first_seen: HashMap<String, HashMap<Request, Seen>>,
    /// Clients whose ticks' quiet wait was turned away, until when their ticks may wait for a
    /// quiet lease again: one asking anew at once, as any holder it names, would otherwise keep
    /// builds off the device for as long as it liked, `quiet_wait_s` at a time.
    quiet_rest: HashMap<String, Instant>,
    /// The same for clients' quiet jobs, apart, so a tick's wait does not rest the jobs of its
    /// host, nor a job's the ticks.
    quiet_job_rest: HashMap<String, Instant>,
}

/// What makes a queued request the same one again: its key and everything it asks for, so
/// age gathered under one request never carries over to another holder, class or match.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Request {
    job: bool,
    key: IdempotencyKey,
    tick: String,
    priority: Priority,
    kind: fleet_proto::ResourceKind,
    matches: Vec<fleet_proto::LabelMatch>,
}

impl Request {
    /// A tick's request, by its acquire's key; a job's, by its submit's key, apart from every
    /// tick's, so a job queued again keeps its age without its lease sharing the ticks' keys.
    fn of(spec: &AcquireSpec, job_key: Option<&IdempotencyKey>) -> Self {
        Self {
            job: job_key.is_some(),
            key: job_key.unwrap_or(&spec.key).clone(),
            tick: spec.holder.tick(),
            priority: spec.priority,
            kind: spec.kind,
            matches: spec.matches.clone(),
        }
    }
}

struct Seen {
    first: Instant,
    /// When its waiter left without a grant; `None` while one waits.
    left: Option<Instant>,
}

struct Lease {
    resource: usize,
    slot: u32,
    generation: u64,
    token: HolderToken,
    holder: Holder,
    client: String,
    key: IdempotencyKey,
    hash: HolderHash,
    expires: Instant,
    /// Past it, renewal is refused.
    hold_until: Instant,
    /// Its holder ran on this device and is gone. The slot stays held until the lease runs
    /// out or is released, since its command may outlive the holder until it is fenced, but
    /// no renewal is granted.
    orphaned: bool,
    /// The TTL its expiry was last set with, which its holder fences on.
    ttl: Duration,
    /// The process group of its command, once the holder reported one that its command
    /// leads. On the holder's own device the slot stays held while the group lives, a while
    /// past the lease's end ([`Leases::keeps_slot`]).
    group: Option<Group>,
    /// Taken by fleetd for a job it runs, renewed by fleetd itself: the work runs on this
    /// device whatever host its holder is on, and the holder's liveness does not end it.
    job: bool,
}

/// A command's process group: its id, and the start time of its leader, so a reused id is
/// never taken for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    pgid: u32,
    leader_start: u64,
}

struct Waiter {
    id: u64,
    spec: AcquireSpec,
    client: String,
    since: Instant,
    tx: oneshot::Sender<Result<Grant, WireError>>,
    /// A job's, which holds no connection and is bounded by its runner's queue instead of the
    /// lease limits.
    job: bool,
    /// What makes it the same request again, for its age.
    request: Request,
    /// For a quiet acquire, since when a lease it excludes has held it up: the work it keeps
    /// off the device waits for it at most its resources' `quiet_wait_s` of that, whatever its
    /// own `wait_s`. `None` while it waits for nothing but another quiet lease.
    blocked_since: Option<Instant>,
}

/// What an acquire got.
pub enum Acquired {
    Granted(Grant),
    /// The lease the request's key already names, for a retry: its holder may be using it, so
    /// it is never given back on the retry's account.
    Again(Grant),
    /// No slot was free: the grant arrives through the [`Wait`].
    Waiting(Wait),
}

/// A queued acquire. Dropping it, as a closed connection does, takes it out of the queue and
/// gives back a grant that reached it too late, so no slot is held for a waiter that is gone.
pub struct Wait {
    rx: Option<oneshot::Receiver<Result<Grant, WireError>>>,
    leases: Arc<Leases>,
    id: u64,
}

impl Wait {
    /// The grant, once a slot frees for this waiter.
    pub async fn granted(&mut self) -> Result<Grant, WireError> {
        let Some(rx) = self.rx.as_mut() else {
            return Err(err(ErrorCode::Internal, "the wait has ended"));
        };
        let got = rx.await;
        self.rx = None;
        got.unwrap_or_else(|_| Err(err(ErrorCode::Internal, "the waiter was dropped")))
    }

    /// Leaves the queue, returning a grant made before it did. It takes the leases' lock.
    pub fn give_up(mut self) -> Option<Result<Grant, WireError>> {
        self.leases.leave(self.id);
        self.rx.take().and_then(|mut rx| rx.try_recv().ok())
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        let leases = Arc::clone(&self.leases);
        let id = self.id;
        let rx = self.rx.take();
        let leave = move || {
            leases.leave(id);
            if let Some(Ok(Ok(grant))) = rx.map(|mut rx| rx.try_recv()) {
                let _ = leases.release(&grant.lease, &grant.token, Instant::now());
            }
        };
        // Off the async workers: the lock can be held across a sync to disk.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => drop(handle.spawn_blocking(leave)),
            Err(_) => leave(),
        }
    }
}

/// The file's form of the leases. Time left is kept as a duration, with the clocks it was
/// taken on: on the same boot the boot clock, which counts suspend and is never set, measures
/// what has passed since; after a reboot the wall clock does.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    generations: BTreeMap<ResourceName, u64>,
    leases: Vec<SavedLease>,
    boot_id: Option<String>,
    boottime_ms: Option<u64>,
    /// Unix seconds.
    written_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedLease {
    lease: LeaseId,
    resource: ResourceName,
    slot: u32,
    generation: u64,
    token: HolderToken,
    holder: Holder,
    client: String,
    key: IdempotencyKey,
    holder_hash: HolderHash,
    left_ms: u64,
    hold_left_ms: u64,
    ttl_s: u64,
    group: Option<Group>,
    #[serde(default, skip_serializing_if = "is_false")]
    job: bool,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes the field by reference
fn is_false(b: &bool) -> bool {
    !*b
}

fn err(code: ErrorCode, message: impl Into<String>) -> WireError {
    WireError::new(code, message)
}

fn internal(e: &io::Error) -> WireError {
    tracing::error!(error = %e, "could not write the leases file");
    err(ErrorCode::Internal, "could not record the lease")
}

impl Leases {
    /// Loads the leases saved under `state_dir`. `platform` gives every resource its `family`
    /// and `arch` labels. A file that does not read is an error: starting empty would hand a
    /// slot to a second holder while the first still holds it.
    pub fn open(
        cfg: Arc<Config>,
        platform: Option<&fleet_proto::Platform>,
    ) -> io::Result<Arc<Self>> {
        let path = cfg.state_dir.join(FILE);
        let labels = cfg
            .resources
            .iter()
            .map(|r| {
                let mut labels = r.labels.clone();
                if let Some(p) = platform {
                    for (k, v) in PLATFORM_LABELS
                        .iter()
                        .zip([p.family.to_string(), p.arch.to_string()])
                    {
                        if let Ok(k) = k.parse() {
                            labels.insert(k, v);
                        }
                    }
                }
                labels
            })
            .collect();
        let now = Instant::now();
        let boot = os::boot_id(&cfg.state_dir);
        // Without resources there is nothing to lease: the file is neither read nor written,
        // so a device that leases nothing behaves as one that predates leases.
        if cfg.resources.is_empty() {
            return Ok(Arc::new(Self {
                cfg,
                path,
                labels,
                boot_id: boot,
                hash_key: std::collections::hash_map::RandomState::new(),
                state: Mutex::new(State {
                    generations: Vec::new(),
                    other_generations: BTreeMap::new(),
                    slots: Vec::new(),
                    leases: BTreeMap::new(),
                    waiters: Vec::new(),
                    next_waiter: 0,
                    gone: VecDeque::new(),
                    first_seen: HashMap::new(),
                    quiet_rest: HashMap::new(),
                    quiet_job_rest: HashMap::new(),
                }),
            }));
        }
        let saved = read_saved(&path)?;
        let passed = match (&saved.boot_id, saved.boottime_ms, boottime_ms()) {
            (Some(was), Some(then), Some(at)) if Some(was) == boot.as_ref() => {
                Duration::from_millis(at.saturating_sub(then))
            }
            _ => Duration::from_secs(unix_now().saturating_sub(saved.written_at)),
        };
        let mut state = State {
            generations: vec![0; cfg.resources.len()],
            other_generations: BTreeMap::new(),
            slots: cfg
                .resources
                .iter()
                .map(|r| vec![None; r.slots as usize])
                .collect(),
            leases: BTreeMap::new(),
            waiters: Vec::new(),
            next_waiter: 0,
            gone: VecDeque::new(),
            first_seen: HashMap::new(),
            quiet_rest: HashMap::new(),
            quiet_job_rest: HashMap::new(),
        };
        let index = |name: &ResourceName| cfg.resources.iter().position(|r| &r.name == name);
        for (name, generation) in &saved.generations {
            if let Some(i) = index(name) {
                state.generations[i] = state.generations[i].max(*generation);
            } else {
                state.other_generations.insert(name.clone(), *generation);
            }
        }
        let mut ids = std::collections::HashSet::new();
        let mut keys = std::collections::HashSet::new();
        for l in &saved.leases {
            if !ids.insert(l.lease.clone()) || !keys.insert((l.client.clone(), l.key.clone())) {
                return Err(io::Error::other(format!(
                    "{}: lease {} is in it twice{RECOVER}",
                    path.display(),
                    l.lease
                )));
            }
        }
        for l in saved.leases {
            let Some(i) = index(&l.resource) else {
                let g = state
                    .other_generations
                    .entry(l.resource.clone())
                    .or_default();
                *g = (*g).max(l.generation);
                tracing::warn!(lease = %l.lease, resource = %l.resource, "dropping a lease of a resource no longer configured");
                continue;
            };
            state.generations[i] = state.generations[i].max(l.generation);
            let Some(cell) = state.slots[i].get_mut(l.slot as usize) else {
                tracing::warn!(lease = %l.lease, "dropping a lease of a slot no longer configured");
                continue;
            };
            if cell.is_some() {
                continue;
            }
            let ttl = Duration::from_secs(l.ttl_s);
            let left = Duration::from_millis(l.left_ms)
                .saturating_sub(passed)
                .min(ttl);
            let hold_left = Duration::from_millis(l.hold_left_ms)
                .saturating_sub(passed)
                .min(cfg.resources[i].max_hold);
            *cell = Some(l.lease.clone());
            state.leases.insert(
                l.lease,
                Lease {
                    resource: i,
                    slot: l.slot,
                    generation: l.generation,
                    token: l.token,
                    holder: l.holder,
                    client: l.client,
                    key: l.key,
                    hash: l.holder_hash,
                    expires: now + left,
                    hold_until: now + hold_left,
                    orphaned: false,
                    ttl,
                    group: l.group,
                    job: l.job,
                },
            );
        }
        let leases = Arc::new(Self {
            cfg,
            path,
            labels,
            boot_id: boot,
            hash_key: std::collections::hash_map::RandomState::new(),
            state: Mutex::new(state),
        });
        {
            let mut st = leases.state();
            leases.save(&st, now)?;
            leases.sweep_locked(&mut st, now);
        }
        Ok(leases)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Grants a slot of a matching resource, returns the lease `spec.key` already names, or
    /// queues the request when it may wait. `client` is the peer as the transport
    /// authenticated it.
    pub fn acquire(
        self: &Arc<Self>,
        spec: AcquireSpec,
        client: &str,
        now: Instant,
    ) -> Result<Acquired, WireError> {
        self.acquire_as(spec, client, now, None)
    }

    /// Queues a job's acquire, or grants it at once: a lease fleetd holds and renews for work it
    /// runs itself. It is limited by the runner's queue rather than the lease limits, may be of
    /// a local-only kind whatever host its holder is on, and waits for as long as its `Wait`
    /// is kept. Its lease's key is its job's id, which no tick's acquire can name; its age goes
    /// by `submit_key`, the key its submit came with, so a job queued again under it keeps it.
    pub fn acquire_job(
        self: &Arc<Self>,
        spec: AcquireSpec,
        submit_key: &IdempotencyKey,
        client: &str,
        now: Instant,
    ) -> Result<Acquired, WireError> {
        self.acquire_as(spec, client, now, Some(submit_key))
    }

    fn acquire_as(
        self: &Arc<Self>,
        mut spec: AcquireSpec,
        client: &str,
        now: Instant,
        submit_key: Option<&IdempotencyKey>,
    ) -> Result<Acquired, WireError> {
        let job = submit_key.is_some();
        let mut st = self.state();
        if let Some((id, lease)) = st.leases.iter().find(|(_, l)| l.key == spec.key) {
            // A key alone must not hand out another request's token, nor a job's to a tick.
            if lease.job != job
                || lease.client != client
                || lease.holder.tick() != spec.holder.tick()
                || self.resource(lease.resource).kind != spec.kind
            {
                return Err(err(
                    ErrorCode::Forbidden,
                    "the key names a lease of another request",
                ));
            }
            return Ok(Acquired::Again(self.grant_of(id, lease, now)));
        }
        if let Some(cap) = self
            .cfg
            .leases
            .max_class
            .get(client)
            .or_else(|| self.cfg.leases.max_class.get("*"))
        {
            spec.priority = spec.priority.max(*cap);
        }
        let matching: Vec<usize> = (0..self.cfg.resources.len())
            .filter(|&i| self.matches(i, &spec))
            .collect();
        if matching.is_empty() {
            return Err(err(
                ErrorCode::NotFound,
                format!("no {} resource matches", spec.kind),
            ));
        }
        let admitted: Vec<usize> = matching
            .into_iter()
            .filter(|&i| self.cfg.resources[i].admits(client))
            .collect();
        if admitted.is_empty() {
            return Err(err(
                ErrorCode::Forbidden,
                "allow_clients of every matching resource leaves this client out",
            ));
        }
        let local = self.is_local(&spec.holder);
        if !job && local && !alive(&spec.holder) {
            return Err(err(
                ErrorCode::Forbidden,
                "the holder is no live process on this device",
            ));
        }
        if !job && spec.kind.local_only() && !local {
            return Err(err(
                ErrorCode::Forbidden,
                format!(
                    "a {} lease is only for a holder on this device, which it checks by {LOCAL_CHECK}",
                    spec.kind
                ),
            ));
        }
        let limits = &self.cfg.leases;
        let tick = spec.holder.tick();
        let of_client = st
            .leases
            .values()
            .filter(|l| !l.job && l.client == client)
            .count()
            + st.waiters
                .iter()
                .filter(|w| !w.job && w.client == client)
                .count();
        if !job && of_client >= limits.max_per_client {
            return Err(err(
                ErrorCode::Forbidden,
                format!(
                    "the client holds or waits for max_per_client ({}) leases",
                    limits.max_per_client
                ),
            ));
        }
        let of_holder = st
            .leases
            .values()
            .filter(|l| !l.job && l.holder.tick() == tick)
            .count()
            + st.waiters
                .iter()
                .filter(|w| !w.job && w.spec.holder.tick() == tick)
                .count();
        if !job && of_holder >= limits.max_per_holder {
            return Err(err(
                ErrorCode::Forbidden,
                format!(
                    "the holder holds or waits for max_per_holder ({}) leases",
                    limits.max_per_holder
                ),
            ));
        }
        let quiet = spec.kind == fleet_proto::ResourceKind::Quiet;
        if quiet {
            let budget = admitted
                .iter()
                .map(|&i| self.resource(i).quiet_max_per_client)
                .max()
                .unwrap_or(1);
            let is_quiet = |i: usize| self.resource(i).kind == fleet_proto::ResourceKind::Quiet;
            // Jobs keep to the jobs' own limits: every tick of a host is one client, and its
            // issues' quiet jobs queue side by side.
            let held = st
                .leases
                .values()
                .filter(|l| !l.job && l.client == client && is_quiet(l.resource))
                .count()
                + st.waiters
                    .iter()
                    .filter(|w| !w.job && w.client == client && w.spec.kind == spec.kind)
                    .count();
            if !job && held >= budget {
                return Err(err(
                    ErrorCode::Forbidden,
                    format!(
                        "the client holds or waits for quiet_max_per_client ({budget}) quiet leases"
                    ),
                ));
            }
        }
        // A tick's work kept off the device goes to another host at once; a job waits here.
        let open: Vec<usize> = if job {
            admitted.clone()
        } else {
            admitted
                .iter()
                .copied()
                .filter(|&i| !self.quiet_blocks(&st, i))
                .collect()
        };
        if open.is_empty() {
            return Err(err(
                ErrorCode::Busy,
                format!(
                    "a quiet lease on this device keeps {} work off it",
                    spec.kind
                ),
            ));
        }
        if let Some(i) = open.iter().copied().find(|&i| self.can_grant(&st, i)) {
            let grant = self.grant(&mut st, i, &spec, client, now, job)?;
            if quiet {
                self.turn_away(&mut st, i);
            }
            return Ok(Acquired::Granted(grant));
        }
        if !job && spec.wait_s.get() == 0 {
            return Err(err(ErrorCode::Busy, "every matching slot is held"));
        }
        if !job && st.waiters.iter().filter(|w| !w.job).count() >= limits.max_waiters {
            return Err(err(ErrorCode::Busy, "the device is at max_waiters"));
        }
        if quiet {
            let rests = if job {
                &mut st.quiet_job_rest
            } else {
                &mut st.quiet_rest
            };
            rests.retain(|_, until| *until > now);
            if rests.contains_key(client) {
                return Err(err(
                    ErrorCode::Busy,
                    "this client's quiet wait was turned away within quiet_wait_s",
                ));
            }
        }
        let request = Request::of(&spec, submit_key);
        let since = remember(&mut st, client, request.clone(), now);
        let (tx, rx) = oneshot::channel();
        st.next_waiter += 1;
        let id = st.next_waiter;
        let mut waiter = Waiter {
            id,
            spec,
            client: client.to_owned(),
            since,
            tx,
            job,
            request,
            blocked_since: None,
        };
        if self.held_up(&st, &waiter) {
            // From the request's first queueing, so one given up and queued again keeps its
            // bound rather than starting a fresh one.
            let quiet_wait = self.quiet_wait_of(&waiter.spec);
            if since + quiet_wait <= now {
                // Forgotten after the grace a request queued again has, as one that left is.
                if let Some(seen) = st
                    .first_seen
                    .get_mut(client)
                    .and_then(|of| of.get_mut(&waiter.request.clone()))
                {
                    seen.left = Some(now);
                }
                rest(&mut st, client.to_owned(), now + quiet_wait, job);
                return Err(err(
                    ErrorCode::Busy,
                    "the work a quiet lease excludes did not end within quiet_wait_s",
                ));
            }
            waiter.blocked_since = Some(since);
        }
        st.waiters.push(waiter);
        if quiet {
            for &i in &admitted {
                self.turn_away(&mut st, i);
            }
        }
        Ok(Acquired::Waiting(Wait {
            rx: Some(rx),
            leases: Arc::clone(self),
            id,
        }))
    }

    /// Takes waiter `id` out of the queue, if it is still in it.
    fn leave(&self, id: u64) {
        let mut st = self.state();
        let Some(n) = st.waiters.iter().position(|w| w.id == id) else {
            return;
        };
        let waiter = st.waiters.remove(n);
        let now = Instant::now();
        if let Some(seen) = st
            .first_seen
            .get_mut(&waiter.client)
            .and_then(|of| of.get_mut(&waiter.request.clone()))
        {
            seen.left = Some(now);
        }
        // A quiet waiter gone may let the work it kept off the device start; one that gave up
        // while that work held it up rests, as one turned away does, so giving up and queueing
        // again cannot keep the work off for longer.
        if waiter.spec.kind == fleet_proto::ResourceKind::Quiet {
            if waiter.blocked_since.is_some() {
                let quiet_wait = self.quiet_wait_of(&waiter.spec);
                rest(&mut st, waiter.client.clone(), now + quiet_wait, waiter.job);
            }
            self.serve_all(&mut st, now);
        }
    }

    /// The longest `quiet_wait_s` of the resources `spec` matches.
    fn quiet_wait_of(&self, spec: &AcquireSpec) -> Duration {
        (0..self.cfg.resources.len())
            .filter(|&i| self.matches(i, spec))
            .map(|i| self.resource(i).quiet_wait)
            .max()
            .unwrap_or_default()
    }

    /// What each resource holds now, in config order, for its records: its busy slots, the
    /// opaque holder of each, and the keys of the job leases among them, which are their jobs'
    /// ids.
    pub fn occupancy(&self) -> Vec<(ResourceName, u32, Vec<HolderHash>, Vec<IdempotencyKey>)> {
        let st = self.state();
        self.cfg
            .resources
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let on: Vec<&Lease> = st.leases.values().filter(|l| l.resource == i).collect();
                (
                    r.name.clone(),
                    count(st.slots[i].iter().filter(|s| s.is_some())),
                    on.iter().map(|l| l.hash.clone()).collect(),
                    on.iter().filter(|l| l.job).map(|l| l.key.clone()).collect(),
                )
            })
            .collect()
    }

    /// Whether a quiet resource keeps resource `i` off the device: one that excludes it, by
    /// kind or by name, is held or has an acquire waiting for it.
    fn quiet_blocks(&self, st: &State, i: usize) -> bool {
        (0..self.cfg.resources.len()).any(|q| {
            self.resource(q).excludes(self.resource(i))
                && (st.slots[q].iter().any(Option::is_some)
                    || st.waiters.iter().any(|w| self.matches(q, &w.spec)))
        })
    }

    /// Whether a lease that quiet resource `q` excludes is held, which it waits for to end.
    fn excluded_held(&self, st: &State, q: usize) -> bool {
        (0..self.cfg.resources.len()).any(|j| {
            self.resource(q).excludes(self.resource(j)) && st.slots[j].iter().any(Option::is_some)
        })
    }

    /// Whether a quiet waiter is held up by work it excludes: a resource it matches has a free
    /// slot it may not take while that work runs. One waiting only behind another quiet lease
    /// is not.
    fn held_up(&self, st: &State, w: &Waiter) -> bool {
        w.spec.kind == fleet_proto::ResourceKind::Quiet
            && (0..self.cfg.resources.len()).any(|q| {
                self.matches(q, &w.spec) && free_slot(st, q).is_some() && self.excluded_held(st, q)
            })
    }

    /// Whether resource `i` can take a lease now: it has a free slot, no quiet lease keeps it
    /// off the device, and, for a quiet resource, no lease it excludes is still held.
    fn can_grant(&self, st: &State, i: usize) -> bool {
        free_slot(st, i).is_some() && !self.quiet_blocks(st, i) && !self.excluded_held(st, i)
    }

    /// Answers `busy` to the ticks waiting only for resources quiet resource `q` now keeps off
    /// the device, so they are placed on another; jobs wait on.
    fn turn_away(&self, st: &mut State, q: usize) {
        let mut kept = Vec::with_capacity(st.waiters.len());
        let now = Instant::now();
        for w in std::mem::take(&mut st.waiters) {
            let kept_off = !w.job
                && (0..self.cfg.resources.len())
                    .filter(|&j| self.matches(j, &w.spec))
                    .all(|j| self.resource(q).excludes(self.resource(j)));
            if kept_off {
                if let Some(seen) = st
                    .first_seen
                    .get_mut(&w.client)
                    .and_then(|of| of.get_mut(&w.request.clone()))
                {
                    seen.left = Some(now);
                }
                let _ = w.tx.send(Err(err(
                    ErrorCode::Busy,
                    format!(
                        "a quiet lease on this device keeps {} work off it",
                        w.spec.kind
                    ),
                )));
            } else {
                kept.push(w);
            }
        }
        st.waiters = kept;
    }

    /// Extends a lease by the TTL, and records its command's process `group` when the holder
    /// names one, returning its expiry and the TTL that set it. A lease past its expiry is
    /// gone, `expired`, even if the sweep has not yet taken it; one past `max_hold_s` keeps its
    /// expiry and is refused. A renewal that comes while the lease still has more than seven
    /// eighths of its TTL left changes nothing and writes nothing: its holder still fences
    /// in time, and a flood of renewals cannot hold the lock across syncs.
    pub fn renew(
        &self,
        id: &LeaseId,
        token: &HolderToken,
        group: Option<u32>,
        now: Instant,
    ) -> Result<(u64, u32), WireError> {
        let mut st = self.state();
        let lease = held(&st, id, token)?;
        let (expires, hold_until, orphaned) = (lease.expires, lease.hold_until, lease.orphaned);
        let lease_ttl = lease.ttl;
        if expires <= now {
            if !self.keeps_slot(lease, now) {
                self.end(&mut st, id, now);
            }
            return Err(err(
                ErrorCode::Expired,
                "the lease ran out before the renewal",
            ));
        }
        if orphaned {
            return Err(err(
                ErrorCode::Expired,
                "the lease's holder on this device is gone",
            ));
        }
        if hold_until <= now {
            return Err(err(
                ErrorCode::Forbidden,
                "the lease has been held for max_hold_s; it will not be renewed",
            ));
        }
        // Only a holder on this device can name a group fleetd can watch, and only once: a
        // group that changed would force a write on every renewal.
        let group = match (group.filter(|_| self.is_local(&lease.holder)), lease.group) {
            (None, current) => current,
            (Some(g), Some(current)) if current.pgid == g => Some(current),
            (Some(_), Some(_)) => {
                return Err(err(
                    ErrorCode::Forbidden,
                    "the lease's command group is already recorded",
                ));
            }
            (Some(g), None) => Some(verify_group(&lease.holder, g).ok_or_else(|| {
                err(
                    ErrorCode::Forbidden,
                    format!("group {g} is not one the holder's command leads"),
                )
            })?),
        };
        if group == st.leases[id].group
            && expires.saturating_duration_since(now) >= lease_ttl / 8 * 7
        {
            return Ok((unix_at(expires, now), secs_u32(lease_ttl)));
        }
        let ttl = self.cfg.leases.ttl;
        let before = (expires, lease_ttl, st.leases[id].group);
        if let Some(l) = st.leases.get_mut(id) {
            l.expires = now + ttl;
            l.ttl = ttl;
            l.group = group;
        }
        if let Err(e) = self.save(&st, now) {
            if let Some(l) = st.leases.get_mut(id) {
                (l.expires, l.ttl, l.group) = before;
            }
            return Err(internal(&e));
        }
        Ok((unix_now() + ttl.as_secs(), secs_u32(ttl)))
    }

    /// Whether a lease that has ended must keep its slot: its holder is on this device and the
    /// process group its command leads still runs, so the slot is not given to anyone else
    /// while that command could still use it. Bounded all the same: never past `max_hold_s`,
    /// nor longer than one TTL past the lease's expiry.
    fn keeps_slot(&self, lease: &Lease, now: Instant) -> bool {
        (lease.job || self.is_local(&lease.holder))
            && now < lease.hold_until
            && now < lease.expires + lease.ttl
            && lease.group.is_some_and(group_runs)
    }

    /// Records the process group a job's runner leads, so the job's slot stays held while it
    /// runs, as a tick's command's does, even past a renewal that came too late.
    pub fn set_job_group(
        &self,
        id: &LeaseId,
        token: &HolderToken,
        pgid: u32,
        leader_start: u64,
        now: Instant,
    ) -> Result<(), WireError> {
        let mut st = self.state();
        held(&st, id, token)?;
        if let Some(l) = st.leases.get_mut(id).filter(|l| l.job) {
            l.group = Some(Group { pgid, leader_start });
        }
        self.save(&st, now).map_err(|e| internal(&e))
    }

    pub fn release(
        &self,
        id: &LeaseId,
        token: &HolderToken,
        now: Instant,
    ) -> Result<(), WireError> {
        let mut st = self.state();
        held(&st, id, token)?;
        if self.end(&mut st, id, now) {
            Ok(())
        } else {
            Err(err(ErrorCode::Internal, "could not record the release"))
        }
    }

    /// Ends leases that ran out, and stops renewing those whose holder on this device is
    /// gone: their slot frees when they run out or are released, once their command, which
    /// can outlive the holder, has been fenced.
    pub fn sweep(&self, now: Instant) {
        let mut st = self.state();
        self.sweep_locked(&mut st, now);
    }

    fn sweep_locked(&self, st: &mut State, now: Instant) {
        for (id, l) in &mut st.leases {
            if !l.orphaned && !l.job && self.is_local(&l.holder) && !alive(&l.holder) {
                tracing::info!(lease = %id, "the lease's holder is gone; it will not be renewed");
                l.orphaned = true;
            }
        }
        let doomed: Vec<LeaseId> = st
            .leases
            .iter()
            .filter(|(_, l)| l.expires <= now && !self.keeps_slot(l, now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in doomed {
            tracing::info!(lease = %id, "lease ended: it ran out");
            self.end(st, &id, now);
        }
        // A quiet waiter's bound runs only while work it excludes holds it up.
        let mut waiters = std::mem::take(&mut st.waiters);
        for w in &mut waiters {
            w.blocked_since = if self.held_up(st, w) {
                Some(w.blocked_since.unwrap_or(now))
            } else {
                None
            };
        }
        let quiet_wait = |w: &Waiter| self.quiet_wait_of(&w.spec);
        let (late, kept): (Vec<Waiter>, Vec<Waiter>) = waiters
            .into_iter()
            .partition(|w| w.blocked_since.is_some_and(|t| now >= t + quiet_wait(w)));
        st.waiters = kept;
        if !late.is_empty() {
            for w in late {
                rest(st, w.client.clone(), now + quiet_wait(&w), w.job);
                if let Some(seen) = st
                    .first_seen
                    .get_mut(&w.client)
                    .and_then(|of| of.get_mut(&w.request.clone()))
                {
                    seen.left = Some(now);
                }
                let _ = w.tx.send(Err(err(
                    ErrorCode::Busy,
                    "the work a quiet lease excludes did not end within quiet_wait_s",
                )));
            }
            self.serve_all(st, now);
        }
    }

    /// The resources and the leases on them. A monitor (`full` false) sees each lease's
    /// resource, slot, expiry and opaque holder only.
    pub fn list(&self, full: bool, now: Instant) -> (Vec<ResourceInfo>, Vec<LeaseInfo>) {
        let st = self.state();
        let resources = self
            .cfg
            .resources
            .iter()
            .enumerate()
            .map(|(i, r)| ResourceInfo {
                name: r.name.clone(),
                kind: r.kind,
                slots: r.slots,
                held: count(st.slots[i].iter().filter(|s| s.is_some())),
                waiting: count(st.waiters.iter().filter(|w| self.matches(i, &w.spec))),
                labels: self.labels[i].clone(),
                max_hold_s: r.max_hold.as_secs(),
            })
            .collect();
        let leases = st
            .leases
            .values()
            .map(|l| LeaseInfo {
                resource: self.cfg.resources[l.resource].name.clone(),
                slot: l.slot,
                expires_at: unix_at(l.expires, now),
                holder: l.hash.clone(),
                project: full.then(|| l.holder.project.clone()),
                issue: if full { l.holder.issue } else { None },
                kept: l.expires <= now,
            })
            .collect();
        (resources, leases)
    }

    fn resource(&self, i: usize) -> &Resource {
        &self.cfg.resources[i]
    }

    fn matches(&self, i: usize, spec: &AcquireSpec) -> bool {
        self.resource(i).kind == spec.kind
            && spec
                .matches
                .iter()
                .all(|m| m.accepts(self.labels[i].get(m.key.as_str()).map(String::as_str)))
    }

    fn is_local(&self, holder: &Holder) -> bool {
        self.boot_id.as_deref() == Some(holder.boot_id.as_str())
    }

    /// Takes a slot of resource `i` for `spec`, recorded before it is returned.
    fn grant(
        &self,
        st: &mut State,
        i: usize,
        spec: &AcquireSpec,
        client: &str,
        now: Instant,
        job: bool,
    ) -> Result<Grant, WireError> {
        let slot = free_slot(st, i).ok_or_else(|| err(ErrorCode::Busy, "every slot is held"))?;
        let minted = |what: &str| err(ErrorCode::Internal, format!("could not mint a {what}"));
        let id: LeaseId = random_hex(8)
            .and_then(|r| format!("l-{}-{r}", unix_now()).parse().ok())
            .ok_or_else(|| minted("lease id"))?;
        let token: HolderToken = random_hex(16)
            .and_then(|t| t.parse().ok())
            .ok_or_else(|| minted("token"))?;
        let generation = st.generations[i].checked_add(1).ok_or_else(|| {
            err(
                ErrorCode::Internal,
                "the resource's generation is exhausted",
            )
        })?;
        let mut h = self.hash_key.build_hasher();
        h.write(spec.holder.tick().as_bytes());
        let hash: HolderHash = format!("{:016x}", h.finish())
            .parse()
            .map_err(|_| err(ErrorCode::Internal, "could not hash the holder"))?;
        let ttl = self.cfg.leases.ttl;
        let lease = Lease {
            resource: i,
            slot,
            generation,
            token,
            holder: spec.holder.clone(),
            client: client.to_owned(),
            key: spec.key.clone(),
            hash,
            expires: now + ttl,
            hold_until: now + self.resource(i).max_hold,
            orphaned: false,
            ttl,
            group: None,
            job,
        };
        let before = st.generations[i];
        st.generations[i] = generation;
        st.slots[i][slot as usize] = Some(id.clone());
        st.leases.insert(id.clone(), lease);
        if let Err(e) = self.save(st, now) {
            st.generations[i] = before;
            st.slots[i][slot as usize] = None;
            st.leases.remove(&id);
            return Err(internal(&e));
        }
        let lease = &st.leases[&id];
        tracing::info!(
            lease = %id, resource = %self.resource(i).name, slot, generation = lease.generation,
            client, holder = %lease.hash, "granted"
        );
        Ok(self.grant_of(&id, lease, now))
    }

    fn grant_of(&self, id: &LeaseId, lease: &Lease, now: Instant) -> Grant {
        let r = self.resource(lease.resource);
        let mut env: BTreeMap<String, String> = r
            .grant_env
            .iter()
            .map(|(k, v)| (k.clone(), v.render(lease.slot)))
            .collect();
        env.insert("FLEET_LEASE_GEN".into(), lease.generation.to_string());
        env.insert("FLEET_LEASE_SLOT".into(), lease.slot.to_string());
        env.insert("FLEET_LEASE_RESOURCE".into(), r.name.to_string());
        Grant {
            lease: id.clone(),
            token: lease.token.clone(),
            resource: r.name.clone(),
            resource_kind: r.kind,
            slot: lease.slot,
            generation: lease.generation,
            expires_at: unix_at(lease.expires, now),
            ttl_s: secs_u32(lease.ttl),
            env,
        }
    }

    /// Ends lease `id` and hands its slot to the best waiter. `false` if the end could not
    /// be recorded; the lease is gone from memory either way, since its holder is told so.
    fn end(&self, st: &mut State, id: &LeaseId, now: Instant) -> bool {
        let Some(lease) = st.leases.remove(id) else {
            return true;
        };
        st.slots[lease.resource][lease.slot as usize] = None;
        st.gone.push_back(id.clone());
        if st.gone.len() > GONE_KEPT {
            st.gone.pop_front();
        }
        let saved = self.save(st, now).map_err(|e| internal(&e)).is_ok();
        self.serve_all(st, now);
        saved
    }

    /// Hands every resource's free slots to its waiters: a lease ended frees its own slot, and,
    /// ending a quiet lease or the last of a kind one excludes, other resources' too.
    fn serve_all(&self, st: &mut State, now: Instant) {
        for i in 0..self.cfg.resources.len() {
            self.serve_waiters(st, i, now);
        }
    }

    /// Hands resource `i`'s free slots to its waiters, best first ([`Self::rank`]).
    fn serve_waiters(&self, st: &mut State, i: usize, now: Instant) {
        while self.can_grant(st, i) {
            let best = st
                .waiters
                .iter()
                .enumerate()
                .filter(|(_, w)| self.matches(i, &w.spec) && self.resource(i).admits(&w.client))
                .min_by_key(|(_, w)| self.rank(st, i, w, now))
                .map(|(n, _)| n);
            let Some(n) = best else { return };
            let waiter = st.waiters.remove(n);
            if let Some(of) = st.first_seen.get_mut(&waiter.client) {
                of.remove(&waiter.request.clone());
                if of.is_empty() {
                    st.first_seen.remove(&waiter.client);
                }
            }
            let granted = self.grant(st, i, &waiter.spec, &waiter.client, now, waiter.job);
            if granted.is_ok() && waiter.spec.kind == fleet_proto::ResourceKind::Quiet {
                self.turn_away(st, i);
            }
            let lease = granted.as_ref().ok().map(|g| g.lease.clone());
            if waiter.tx.send(granted).is_err()
                && let Some(id) = lease
            {
                // The waiter left between its pick and its grant.
                self.end(st, &id, now);
            }
        }
    }

    /// The order waiters are served in at resource `i`: by class, a `work` waiter that has
    /// waited `aging_s` counting as `lane`; then by how many leases its project holds there;
    /// then oldest first.
    fn rank(&self, st: &State, i: usize, w: &Waiter, now: Instant) -> (Priority, usize, Instant) {
        let class = match w.spec.priority {
            Priority::Work if now.saturating_duration_since(w.since) >= self.cfg.leases.aging => {
                Priority::Lane
            }
            p => p,
        };
        let held = st
            .leases
            .values()
            .filter(|l| l.resource == i && l.holder.project == w.spec.holder.project)
            .count();
        (class, held, w.since)
    }

    /// Writes every lease, atomically and durably: a crash leaves the old file or the new one.
    fn save(&self, st: &State, now: Instant) -> io::Result<()> {
        if self.cfg.resources.is_empty() {
            return Ok(());
        }
        let millis = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let saved = Saved {
            boot_id: self.boot_id.clone(),
            boottime_ms: boottime_ms(),
            written_at: unix_now(),
            generations: st
                .other_generations
                .iter()
                .map(|(r, g)| (r.clone(), *g))
                .chain(
                    self.cfg
                        .resources
                        .iter()
                        .zip(&st.generations)
                        .map(|(r, g)| (r.name.clone(), *g)),
                )
                .collect(),
            leases: st
                .leases
                .iter()
                .map(|(id, l)| SavedLease {
                    lease: id.clone(),
                    resource: self.cfg.resources[l.resource].name.clone(),
                    slot: l.slot,
                    generation: l.generation,
                    token: l.token.clone(),
                    holder: l.holder.clone(),
                    client: l.client.clone(),
                    key: l.key.clone(),
                    holder_hash: l.hash.clone(),
                    left_ms: millis(l.expires.saturating_duration_since(now)),
                    hold_left_ms: millis(l.hold_until.saturating_duration_since(now)),
                    ttl_s: l.ttl.as_secs(),
                    group: l.group,
                    job: l.job,
                })
                .collect(),
        };
        let bytes = serde_json::to_vec(&saved).map_err(io::Error::other)?;
        write_durably(&self.path, &bytes)
    }
}

/// The lease `id` if `token` is its own. A wrong token reads as no such lease, so a token
/// cannot be guessed lease by lease.
fn held<'a>(st: &'a State, id: &LeaseId, token: &HolderToken) -> Result<&'a Lease, WireError> {
    if let Some(l) = st.leases.get(id)
        && same(l.token.as_str(), token.as_str())
    {
        return Ok(l);
    }
    if !st.leases.contains_key(id) && st.gone.contains(id) {
        return Err(err(ErrorCode::Expired, "the lease has ended"));
    }
    Err(err(ErrorCode::NotFound, "no such lease"))
}

/// When `spec` first queued, for its age: the time the same request from the same client first
/// queued, while it waits or within [`REQUEUE_GRACE`] of its last wait, else now. Entries whose
/// waiter left longer ago are forgotten, and a client that already has
/// [`FIRST_SEEN_PER_CLIENT`] remembered gets no more, which costs only itself.
fn remember(st: &mut State, client: &str, request: Request, now: Instant) -> Instant {
    if !st.first_seen.contains_key(client) && st.first_seen.len() >= FIRST_SEEN_CLIENTS {
        let oldest = st
            .first_seen
            .iter()
            .min_by_key(|(_, of)| of.values().map(|s| s.first).min())
            .map(|(c, _)| c.clone());
        if let Some(c) = oldest {
            st.first_seen.remove(&c);
        }
    }
    let of = st.first_seen.entry(client.to_owned()).or_default();
    of.retain(|_, seen| {
        seen.left
            .is_none_or(|left| now.saturating_duration_since(left) < REQUEUE_GRACE)
    });
    let full = of.len() >= FIRST_SEEN_PER_CLIENT;
    let since = if let Some(seen) = of.get_mut(&request) {
        seen.left = None;
        seen.first
    } else {
        if !full {
            of.insert(
                request,
                Seen {
                    first: now,
                    left: None,
                },
            );
        }
        now
    };
    if of.is_empty() {
        st.first_seen.remove(client);
    }
    since
}

/// Keeps `client`'s ticks, or its jobs, from waiting for a quiet lease again until `until`; the
/// oldest is forgotten first past 256 clients.
fn rest(st: &mut State, client: String, until: Instant, job: bool) {
    let rests = if job {
        &mut st.quiet_job_rest
    } else {
        &mut st.quiet_rest
    };
    if rests.len() >= FIRST_SEEN_CLIENTS
        && let Some(oldest) = rests
            .iter()
            .min_by_key(|(_, t)| **t)
            .map(|(k, _)| k.clone())
    {
        rests.remove(&oldest);
    }
    rests.insert(client, until);
}

fn count<T>(it: impl Iterator<Item = T>) -> u32 {
    u32::try_from(it.count()).unwrap_or(u32::MAX)
}

fn free_slot(st: &State, i: usize) -> Option<u32> {
    st.slots[i]
        .iter()
        .position(Option::is_none)
        .and_then(|s| u32::try_from(s).ok())
}

/// The Unix time of monotonic instant `at`, as seen at `now`.
fn unix_at(at: Instant, now: Instant) -> u64 {
    unix_now() + at.saturating_duration_since(now).as_secs()
}

/// Compares in time independent of where the strings differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn secs_u32(d: Duration) -> u32 {
    u32::try_from(d.as_secs()).unwrap_or(u32::MAX)
}

/// `n` bytes from the OS's random source, as lowercase hex; `None` when it fails, which fails
/// the grant rather than mint a guessable token.
pub(crate) fn random_hex(n: usize) -> Option<String> {
    let mut bytes = vec![0u8; n];
    getrandom::getrandom(&mut bytes).ok()?;
    Some(
        bytes
            .iter()
            .fold(String::with_capacity(2 * n), |mut out, b| {
                let _ = write!(out, "{b:02x}");
                out
            }),
    )
}

/// How to recover from a leases file that will not load. Moving it aside would restart every
/// resource's generation, so whatever checks `FLEET_LEASE_GEN` could take an old holder for a
/// new one.
const RECOVER: &str = "; fleetd will not start without it. Restore it from a backup, or, \
     after stopping every command that holds a lease of this device, replace it with \
     {\"generations\": {...}, \"leases\": [], \"written_at\": 0} listing each resource with a \
     generation above any its holders saw";

/// How fleetd tells a holder runs on this device.
#[cfg(unix)]
const LOCAL_CHECK: &str = "/proc";
#[cfg(windows)]
const LOCAL_CHECK: &str = "its process's id and creation time";

/// What the leases file must be.
#[cfg(unix)]
const PRIVATE: &str = "a regular file of fleetd's user with mode 0600";
#[cfg(windows)]
const PRIVATE: &str = "a regular file of fleetd's user that no one else may open";

fn read_saved(path: &Path) -> io::Result<Saved> {
    let opened = os::open_nofollow(std::fs::OpenOptions::new().read(true), path);
    let file = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Saved::default()),
        Err(e) => {
            return Err(io::Error::other(format!(
                "{}: {e}{RECOVER}",
                path.display()
            )));
        }
    };
    if !file.metadata()?.is_file() || !os::private_to_me(&file)? {
        return Err(io::Error::other(format!(
            "{}: must be {PRIVATE}{RECOVER}",
            path.display()
        )));
    }
    let mut buf = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_FILE {
        return Err(io::Error::other(format!("{}: too large", path.display())));
    }
    serde_json::from_slice(&buf)
        .map_err(|e| io::Error::other(format!("{}: {e}{RECOVER}", path.display())))
}

pub(crate) fn write_durably(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    // A leftover of a crash, never followed: the new file is created afresh.
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut file = os::open_nofollow(
        os::private(std::fs::OpenOptions::new().write(true).create_new(true)),
        &tmp,
    )?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        os::sync_dir(dir)?;
    }
    Ok(())
}

/// Whether the holder's process still runs: the same pid with the same start time.
#[cfg(target_os = "linux")]
fn alive(holder: &Holder) -> bool {
    std::fs::read_to_string(format!("/proc/{}/stat", holder.pid))
        .ok()
        .and_then(|stat| {
            let (_, rest) = stat.rsplit_once(')')?;
            rest.split_whitespace().nth(19)?.parse::<u64>().ok()
        })
        == Some(holder.start_ticks)
}

#[cfg(windows)]
fn alive(holder: &Holder) -> bool {
    fleet_win::identity::alive(holder.pid, holder.start_ticks)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn alive(_holder: &Holder) -> bool {
    true
}

/// What `/proc/<pid>/stat` says of a process: its parent, its process group and its start
/// time.
#[cfg(unix)]
#[derive(Clone, Copy)]
struct Stat {
    ppid: u32,
    pgrp: u32,
    start: u64,
}

#[cfg(target_os = "linux")]
fn stat_of(pid: u32) -> Option<Stat> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = text.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some(Stat {
        ppid: fields.get(1)?.parse().ok()?,
        pgrp: fields.get(2)?.parse().ok()?,
        start: fields.get(19)?.parse().ok()?,
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn stat_of(_pid: u32) -> Option<Stat> {
    None
}

/// The group `pgid`, when it is one the holder's command leads: its leader runs, leads it,
/// and descends from the holder's process, and it is neither init's nor fleetd's own.
#[cfg(unix)]
fn verify_group(holder: &Holder, pgid: u32) -> Option<Group> {
    let own = rustix::process::getpgrp()
        .as_raw_nonzero()
        .get()
        .unsigned_abs();
    if pgid <= 1 || pgid == own {
        return None;
    }
    let leader = stat_of(pgid)?;
    if leader.pgrp != pgid {
        return None;
    }
    let mut pid = leader.ppid;
    for _ in 0..64 {
        if pid <= 1 {
            return None;
        }
        let up = stat_of(pid)?;
        if pid == holder.pid {
            return (up.start == holder.start_ticks).then_some(Group {
                pgid,
                leader_start: leader.start,
            });
        }
        pid = up.ppid;
    }
    None
}

/// Windows has no process group a holder could name: what keeps a holder's command from
/// outliving it there is the Job Object its renewer holds, which ends the command with it.
#[cfg(windows)]
fn verify_group(_holder: &Holder, _pgid: u32) -> Option<Group> {
    None
}

/// Whether the recorded group still runs. Its leader, while it lives, must be the one
/// recorded; once it is gone the group's id cannot be reused while any member lives, so a
/// group that answers is the command's. One fleetd may not signal is not its holder's.
#[cfg(unix)]
fn group_runs(group: Group) -> bool {
    match stat_of(group.pgid) {
        Some(leader) => leader.start == group.leader_start && leader.pgrp == group.pgid,
        None => i32::try_from(group.pgid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .is_some_and(|p| rustix::process::test_kill_process_group(p).is_ok()),
    }
}

/// On Windows only a job's runner has a recorded group, its gate, whose Job Object fleetd ends
/// once the gate exits: the group runs while the gate does.
#[cfg(windows)]
fn group_runs(group: Group) -> bool {
    fleet_win::identity::alive(group.pgid, group.leader_start)
}

/// The boot clock, which counts time suspended and is never set, in milliseconds.
#[cfg(target_os = "linux")]
fn boottime_ms() -> Option<u64> {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    let ms = u64::try_from(t.tv_sec).ok()?.checked_mul(1000)?;
    ms.checked_add(u64::try_from(t.tv_nsec).ok()? / 1_000_000)
}

#[cfg(not(target_os = "linux"))]
fn boottime_ms() -> Option<u64> {
    None
}
