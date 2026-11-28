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
use std::os::unix::fs::OpenOptionsExt;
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
use crate::unix_now;

const FILE: &str = "leases.json";
/// The leases file holds at most a few hundred leases; anything larger is not one fleetd wrote.
const MAX_FILE: u64 = 16 << 20;
/// How long a first queueing is remembered once its waiter has left: long enough for the hub to
/// place the request again, too short to bank age for later.
const REQUEUE_GRACE: Duration = Duration::from_secs(120);
/// How many first queueings are remembered per client, so no client can crowd out another's.
const FIRST_SEEN_PER_CLIENT: usize = 64;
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
    /// Per resource, per slot: the lease holding it.
    slots: Vec<Vec<Option<LeaseId>>>,
    leases: BTreeMap<LeaseId, Lease>,
    waiters: Vec<Waiter>,
    next_waiter: u64,
    gone: VecDeque<LeaseId>,
    /// Per client, when each request first queued: a holder that gives up a wait and queues
    /// the same request again, as the hub does to place it again, keeps its age.
    first_seen: HashMap<String, HashMap<Request, Seen>>,
}

/// What makes a queued request the same one again: its key and everything it asks for, so
/// age gathered under one request never carries over to another holder, class or match.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Request {
    key: IdempotencyKey,
    tick: String,
    priority: Priority,
    kind: fleet_proto::ResourceKind,
    matches: Vec<fleet_proto::LabelMatch>,
}

impl Request {
    fn of(spec: &AcquireSpec) -> Self {
        Self {
            key: spec.key.clone(),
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
}

struct Waiter {
    id: u64,
    spec: AcquireSpec,
    client: String,
    since: Instant,
    tx: oneshot::Sender<Result<Grant, WireError>>,
}

/// What an acquire got.
pub enum Acquired {
    Granted(Grant),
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

/// The file's form of the leases.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    generations: BTreeMap<ResourceName, u64>,
    leases: Vec<SavedLease>,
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
    /// Unix seconds.
    expires_at: u64,
    hold_until: u64,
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
        let saved = read_saved(&path)?;
        let now = Instant::now();
        let now_unix = unix_now();
        let mut state = State {
            generations: vec![0; cfg.resources.len()],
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
        };
        let index = |name: &ResourceName| cfg.resources.iter().position(|r| &r.name == name);
        for (name, generation) in &saved.generations {
            if let Some(i) = index(name) {
                state.generations[i] = state.generations[i].max(*generation);
            }
        }
        let ttl = cfg.leases.ttl;
        for l in saved.leases {
            let Some(i) = index(&l.resource) else {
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
            let left = Duration::from_secs(l.expires_at.saturating_sub(now_unix)).min(ttl);
            let hold_left = Duration::from_secs(l.hold_until.saturating_sub(now_unix))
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
                },
            );
        }
        let leases = Arc::new(Self {
            cfg,
            path,
            labels,
            boot_id: boot_id(),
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
        let mut st = self.state();
        if let Some((id, lease)) = st.leases.iter().find(|(_, l)| l.key == spec.key) {
            if lease.client != client {
                return Err(err(
                    ErrorCode::Forbidden,
                    "the key names another client's lease",
                ));
            }
            return Ok(Acquired::Granted(self.grant_of(id, lease, now)));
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
        if self.is_local(&spec.holder) && !alive(&spec.holder) {
            return Err(err(
                ErrorCode::Forbidden,
                "the holder is no live process on this device",
            ));
        }
        let limits = &self.cfg.leases;
        let tick = spec.holder.tick();
        let of_client = st.leases.values().filter(|l| l.client == client).count()
            + st.waiters.iter().filter(|w| w.client == client).count();
        if of_client >= limits.max_per_client {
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
            .filter(|l| l.holder.tick() == tick)
            .count()
            + st.waiters
                .iter()
                .filter(|w| w.spec.holder.tick() == tick)
                .count();
        if of_holder >= limits.max_per_holder {
            return Err(err(
                ErrorCode::Forbidden,
                format!(
                    "the holder holds or waits for max_per_holder ({}) leases",
                    limits.max_per_holder
                ),
            ));
        }
        if let Some(i) = admitted
            .iter()
            .copied()
            .find(|&i| free_slot(&st, i).is_some())
        {
            let grant = self.grant(&mut st, i, &spec, client, now)?;
            return Ok(Acquired::Granted(grant));
        }
        if spec.wait_s.get() == 0 {
            return Err(err(ErrorCode::Busy, "every matching slot is held"));
        }
        if st.waiters.len() >= limits.max_waiters {
            return Err(err(ErrorCode::Busy, "the device is at max_waiters"));
        }
        let (tx, rx) = oneshot::channel();
        st.next_waiter += 1;
        let id = st.next_waiter;
        let since = remember(&mut st, client, &spec, now);
        st.waiters.push(Waiter {
            id,
            spec,
            client: client.to_owned(),
            since,
            tx,
        });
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
            .and_then(|of| of.get_mut(&Request::of(&waiter.spec)))
        {
            seen.left = Some(now);
        }
    }

    /// Extends a lease by the TTL. A lease past its expiry is gone, `expired`, even if the
    /// sweep has not yet taken it; one past `max_hold_s` keeps its expiry and is refused.
    pub fn renew(&self, id: &LeaseId, token: &HolderToken, now: Instant) -> Result<u64, WireError> {
        let mut st = self.state();
        let lease = held(&st, id, token)?;
        let (expires, hold_until, orphaned) = (lease.expires, lease.hold_until, lease.orphaned);
        if expires <= now {
            self.end(&mut st, id, now);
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
        let ttl = self.cfg.leases.ttl;
        let before = expires;
        if let Some(l) = st.leases.get_mut(id) {
            l.expires = now + ttl;
        }
        if let Err(e) = self.save(&st, now) {
            if let Some(l) = st.leases.get_mut(id) {
                l.expires = before;
            }
            return Err(internal(&e));
        }
        Ok(unix_now() + ttl.as_secs())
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
            if !l.orphaned && self.is_local(&l.holder) && !alive(&l.holder) {
                tracing::info!(lease = %id, "the lease's holder is gone; it will not be renewed");
                l.orphaned = true;
            }
        }
        let doomed: Vec<LeaseId> = st
            .leases
            .iter()
            .filter(|(_, l)| l.expires <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in doomed {
            tracing::info!(lease = %id, "lease ended: it ran out");
            self.end(st, &id, now);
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
    ) -> Result<Grant, WireError> {
        let slot = free_slot(st, i).ok_or_else(|| err(ErrorCode::Busy, "every slot is held"))?;
        let id: LeaseId = format!("l-{}-{}", unix_now(), random_hex(8))
            .parse()
            .map_err(|_| err(ErrorCode::Internal, "could not mint a lease id"))?;
        let token: HolderToken = random_hex(16)
            .parse()
            .map_err(|_| err(ErrorCode::Internal, "could not mint a token"))?;
        let mut h = self.hash_key.build_hasher();
        h.write(spec.holder.tick().as_bytes());
        let hash: HolderHash = format!("{:016x}", h.finish())
            .parse()
            .map_err(|_| err(ErrorCode::Internal, "could not hash the holder"))?;
        st.generations[i] += 1;
        let lease = Lease {
            resource: i,
            slot,
            generation: st.generations[i],
            token,
            holder: spec.holder.clone(),
            client: client.to_owned(),
            key: spec.key.clone(),
            hash,
            expires: now + self.cfg.leases.ttl,
            hold_until: now + self.resource(i).max_hold,
            orphaned: false,
        };
        st.slots[i][slot as usize] = Some(id.clone());
        st.leases.insert(id.clone(), lease);
        if let Err(e) = self.save(st, now) {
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
            ttl_s: u32::try_from(self.cfg.leases.ttl.as_secs()).unwrap_or(u32::MAX),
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
        self.serve_waiters(st, lease.resource, now);
        saved
    }

    /// Hands resource `i`'s free slots to its waiters, best first ([`Self::rank`]).
    fn serve_waiters(&self, st: &mut State, i: usize, now: Instant) {
        while free_slot(st, i).is_some() {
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
                of.remove(&Request::of(&waiter.spec));
                if of.is_empty() {
                    st.first_seen.remove(&waiter.client);
                }
            }
            let granted = self.grant(st, i, &waiter.spec, &waiter.client, now);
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
        let now_unix = unix_now();
        let saved = Saved {
            generations: self
                .cfg
                .resources
                .iter()
                .zip(&st.generations)
                .map(|(r, g)| (r.name.clone(), *g))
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
                    expires_at: now_unix + l.expires.saturating_duration_since(now).as_secs(),
                    hold_until: now_unix + l.hold_until.saturating_duration_since(now).as_secs(),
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
fn remember(st: &mut State, client: &str, spec: &AcquireSpec, now: Instant) -> Instant {
    let of = st.first_seen.entry(client.to_owned()).or_default();
    of.retain(|_, seen| {
        seen.left
            .is_none_or(|left| now.saturating_duration_since(left) < REQUEUE_GRACE)
    });
    let request = Request::of(spec);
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

/// `n` bytes from the OS's random source, as lowercase hex.
fn random_hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    // A machine whose random source fails cannot run TLS either; there is no weaker fallback.
    getrandom::getrandom(&mut bytes).expect("the OS random source failed");
    bytes
        .iter()
        .fold(String::with_capacity(2 * n), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

fn read_saved(path: &Path) -> io::Result<Saved> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Saved::default()),
        Err(e) => return Err(e),
    };
    let mut buf = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_FILE {
        return Err(io::Error::other(format!("{}: too large", path.display())));
    }
    serde_json::from_slice(&buf).map_err(|e| {
        io::Error::other(format!(
            "{}: {e}; move it aside to start without its leases",
            path.display()
        ))
    })
}

fn write_durably(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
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

#[cfg(not(target_os = "linux"))]
fn alive(_holder: &Holder) -> bool {
    true
}

fn boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}
