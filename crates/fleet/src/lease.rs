//! Taking a lease somewhere in the fleet, and holding it for exactly as long as a command runs.
//!
//! The holder fences itself: it renews every quarter of the TTL, and once renewals have failed
//! for half of it, measured on the monotonic clock from the send of the last one that
//! succeeded, it stops the command's process group, TERM and then KILL. fleetd ends the lease
//! only after the whole TTL, so the command is gone before the slot can be another's. The wall
//! clock is checked too, since the monotonic one stands still while the host is suspended and
//! the device's does not; a wall clock set forward only fences early.

use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hasher};
use std::process::ExitStatus;
use std::time::Duration;
#[cfg(unix)]
use std::time::SystemTime;

use fleet_proto::{
    AcquireSpec, DeviceName, ErrorCode, Grant, Holder, IdempotencyKey, LabelMatch, LeaseId,
    LeaseInfo, Priority, RequestBody, ResourceInfo, ResourceKind, ResponseBody, Role, WaitSecs,
    WireError, check_grant_env,
};
#[cfg(unix)]
use rustix::process::{Pid, Signal};
#[cfg(unix)]
use tokio::process::{Child, Command};
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
#[cfg(unix)]
use tokio::time::sleep_until;
use tokio::time::{Instant, timeout};

use crate::client::unexpected;
use crate::mux::Mux;
use crate::registry::{Device, Timeouts, Transport};

/// The longest one device is waited on before the request is placed again; a quarter of the
/// whole wait when that is shorter, so a request is placed again a few times.
const WAIT_SLICE: Duration = Duration::from_secs(60);
/// The pause between renewals that failed without an answer.
const RETRY: Duration = Duration::from_secs(2);
/// The most a fenced command is given between TERM and KILL.
#[cfg(unix)]
const MAX_GRACE: Duration = Duration::from_secs(10);

/// What to lease, and for whom.
#[derive(Debug, Clone)]
pub struct Want {
    pub kind: ResourceKind,
    pub matches: Vec<LabelMatch>,
    pub holder: Holder,
    pub priority: Priority,
    pub key: IdempotencyKey,
    /// How long to wait, in all, for a slot.
    pub wait: Duration,
    /// For a quiet lease, the most hosts that may hold or wait for one at once among the
    /// devices placed on, this host included; `None` for no cap.
    pub quiet_hosts_max: Option<usize>,
    pub local: Locality,
}

/// The margin [`Locality::margin`] has when none is configured: one slot's worth of load.
pub const LOCAL_MARGIN: f64 = 1.0;

/// How this host's devices weigh in placement. They come first, since nothing need be moved to
/// them, unless their load per slot, with `ticks` added, exceeds the best other device's by more
/// than `margin`: then they are ranked by load with the rest.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Locality {
    /// The agent ticks running on this host besides the one asking. fleetd counts only leases,
    /// so the load the agents themselves put on the host is told to the hub.
    pub ticks: u32,
    pub margin: f64,
}

impl Default for Locality {
    fn default() -> Self {
        Self {
            ticks: 0,
            margin: LOCAL_MARGIN,
        }
    }
}

/// Whether a device holds a quiet lease or has one waiting, which keeps builds off it.
pub fn quiet_busy(resources: &[ResourceInfo]) -> bool {
    resources
        .iter()
        .any(|r| r.kind == ResourceKind::Quiet && (r.held > 0 || r.waiting > 0))
}

/// Whether work of `kind` stays off a device that is quiet: the kinds a quiet resource
/// excludes by default. fleetd refuses whatever its own config excludes as well.
pub fn kept_off_by_quiet(kind: ResourceKind) -> bool {
    matches!(kind, ResourceKind::Build | ResourceKind::Docker)
}

/// A granted lease and the connection it is renewed over.
pub struct Held<'a> {
    pub device: &'a Device,
    pub grant: Grant,
    mux: Option<Mux>,
    /// When the last request that extended it, the acquire or a renewal, was sent: what its
    /// deadline counts from.
    renewed: Instant,
}

/// One device's lease answer, for placement.
pub struct Probe<'a> {
    pub device: &'a Device,
    pub local: bool,
    pub resources: Vec<ResourceInfo>,
}

/// `fleet leases`: each device's resources and leases, asked at `role`, which decides how
/// much of each lease is shown.
pub async fn list(
    device: &Device,
    timeouts: Timeouts,
    role: Role,
) -> Result<(Vec<ResourceInfo>, Vec<LeaseInfo>), WireError> {
    let mux = Mux::connect(device, timeouts, role).await?;
    match mux.call(RequestBody::Leases {}, timeouts.request).await? {
        ResponseBody::Leases { resources, leases } => Ok((resources, leases)),
        other => Err(unexpected(&other)),
    }
}

/// Whether a quiet request is at its `quiet_hosts_max`: as many of the devices placed on hold or
/// wait for a quiet lease, this host's own counted with the rest.
pub fn quiet_capped(probes: &[Probe<'_>], want: &Want) -> bool {
    want.kind == ResourceKind::Quiet
        && want
            .quiet_hosts_max
            .is_some_and(|max| probes.iter().filter(|p| quiet_busy(&p.resources)).count() >= max)
}

/// Whether `want` may go to the device `probe` answered for: not build or docker work to a quiet
/// device, nor a quiet request at its cap to a device not quiet already.
pub fn may_place(probe: &Probe<'_>, want: &Want, capped: bool) -> bool {
    let quiet = quiet_busy(&probe.resources);
    if quiet {
        !kept_off_by_quiet(want.kind)
    } else {
        !capped
    }
}

/// The order devices are asked in: each device scored by its load per slot of the resources
/// that match, held and waiting, a device on this host with [`Locality::ticks`] added. Those on
/// this host come first while within [`Locality::margin`] of the best other device, then the
/// rest by score, ties broken at random so equal devices share the load. A device with no
/// matching resource is left out, as is, for build and docker work, one that is quiet
/// ([`quiet_busy`]). For a quiet lease at its `quiet_hosts_max`, only the devices already quiet
/// are kept.
pub fn rank(probes: &[Probe<'_>], want: &Want) -> Vec<usize> {
    let random = std::collections::hash_map::RandomState::new();
    let capped = quiet_capped(probes, want);
    let mut scored: Vec<(bool, f64, u64, usize)> = probes
        .iter()
        .enumerate()
        .filter(|(_, p)| may_place(p, want, capped))
        .filter_map(|(i, p)| {
            let matching: Vec<&ResourceInfo> = p
                .resources
                .iter()
                .filter(|r| r.kind == want.kind && r.accepts(&want.matches))
                .collect();
            // In floats: a device's counts can be anything, and must not overflow the hub.
            let slots: f64 = matching.iter().map(|r| f64::from(r.slots)).sum();
            if slots == 0.0 {
                return None;
            }
            let mut load: f64 = matching
                .iter()
                .map(|r| f64::from(r.held) + f64::from(r.waiting))
                .sum();
            if p.local {
                load += f64::from(want.local.ticks);
            }
            let mut h = random.build_hasher();
            h.write_usize(i);
            Some((p.local, load / slots, h.finish(), i))
        })
        .collect();
    let best_other = scored
        .iter()
        .filter(|s| !s.0)
        .map(|s| s.1)
        .min_by(f64::total_cmp);
    let first = |&(local, score, ..): &(bool, f64, u64, usize)| {
        local && best_other.is_none_or(|best| score <= best + want.local.margin)
    };
    scored.sort_by(|a, b| {
        first(b)
            .cmp(&first(a))
            .then(a.1.total_cmp(&b.1))
            .then(a.2.cmp(&b.2))
    });
    scored.into_iter().map(|(.., i)| i).collect()
}

/// Whether a device is this host: one reached over its own unix socket.
pub fn is_local(device: &Device) -> bool {
    matches!(device.transport, Transport::Local { .. })
}

/// Takes a lease of `want` on one of `devices`: each device in [`rank`] order is asked
/// without waiting, a `busy` one passing the request on to the next; when all are busy, the
/// best is waited on for a while, and then the request is placed again, until `want.wait`
/// is spent. A kind that is local only ([`ResourceKind::local_only`]) is asked of this
/// host's devices alone.
pub async fn acquire<'a>(
    devices: &[&'a Device],
    timeouts: Timeouts,
    want: &Want,
) -> Result<Held<'a>, WireError> {
    let deadline = Instant::now() + want.wait;
    let candidates: Vec<&Device> = devices
        .iter()
        .copied()
        .filter(|d| is_local(d) || (d.auto && !want.kind.local_only()))
        .collect();
    let mut why = WireError::new(
        ErrorCode::NotFound,
        format!("no device offers a {} resource that matches", want.kind),
    );
    // The device waited on, kept across placements while it answers, so the waiter keeps the
    // age fleetd remembers there.
    let mut waited_on: Option<&DeviceName> = None;
    loop {
        let mut probes = Vec::new();
        for &device in &candidates {
            match list(device, timeouts, Role::Monitor).await {
                Ok((resources, _)) => probes.push(Probe {
                    device,
                    local: is_local(device),
                    resources,
                }),
                Err(e) => why = e,
            }
        }
        let order = rank(&probes, want);
        if order.is_empty()
            && want.kind == ResourceKind::Quiet
            && let Some(max) = want.quiet_hosts_max
            && probes.iter().filter(|p| quiet_busy(&p.resources)).count() >= max
        {
            why = WireError::new(
                ErrorCode::Busy,
                format!("{max} hosts are quiet already, QUIET_HOSTS_MAX"),
            );
        }
        for &i in &order {
            match ask(probes[i].device, timeouts, want, Duration::ZERO).await {
                Ok(held) => return Ok(held),
                Err(e) => why = e,
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(why);
        }
        let target = waited_on
            .and_then(|name| {
                order
                    .iter()
                    .copied()
                    .find(|&i| &probes[i].device.name == name)
            })
            .or_else(|| order.first().copied());
        let Some(target) = target else {
            return Err(why);
        };
        let device = probes[target].device;
        waited_on = Some(&device.name);
        let started = Instant::now();
        let slice = (want.wait / 4).clamp(Duration::from_secs(1), WAIT_SLICE);
        match ask(device, timeouts, want, left.min(slice)).await {
            Ok(held) => return Ok(held),
            Err(e) if e.code == ErrorCode::Busy => {
                // A device that is busy at once, such as one resting a quiet requester, is not
                // asked again in a tight loop.
                why = e;
                if started.elapsed() < RETRY {
                    let left = deadline.saturating_duration_since(Instant::now());
                    tokio::time::sleep(RETRY.min(left)).await;
                }
            }
            Err(e) => {
                // Another device may serve it; a device that fails at once is not retried in
                // a tight loop.
                why = e;
                waited_on = None;
                let pause = RETRY.saturating_sub(started.elapsed());
                tokio::time::sleep(pause.min(deadline.saturating_duration_since(Instant::now())))
                    .await;
            }
        }
    }
}

/// One acquire on `device`, waiting up to `wait`, its grant checked.
async fn ask<'a>(
    device: &'a Device,
    timeouts: Timeouts,
    want: &Want,
    wait: Duration,
) -> Result<Held<'a>, WireError> {
    let mux = Mux::connect(device, timeouts, Role::Lease).await?;
    let wait_s = WaitSecs::try_from(wait.as_secs().min(WaitSecs::MAX.into())).unwrap_or_default();
    let spec = AcquireSpec {
        kind: want.kind,
        matches: want.matches.clone(),
        holder: want.holder.clone(),
        priority: want.priority,
        key: want.key.clone(),
        wait_s,
    };
    let sent = Instant::now();
    let mut frames = mux.start(RequestBody::LeaseAcquire(spec)).await?;
    let grant = loop {
        match timeout(timeouts.stream_idle, frames.recv()).await {
            Err(_) => return Err(crate::transport::no_answer(timeouts.stream_idle)),
            Ok(None) => {
                return Err(WireError::new(
                    ErrorCode::Unreachable,
                    "the device closed the connection",
                ));
            }
            Ok(Some(Ok(ResponseBody::Waiting {}))) => {}
            Ok(Some(Ok(ResponseBody::Granted(grant)))) => break grant,
            Ok(Some(Ok(other))) => return Err(unexpected(&other)),
            Ok(Some(Err(e))) => return Err(e),
        }
    };
    let mut held = Held {
        device,
        grant,
        mux: Some(mux),
        renewed: sent,
    };
    if let Err(e) = check(&held.grant, want.kind) {
        held.release().await;
        return Err(e);
    }
    Ok(held)
}

/// What a grant may ask of the holder; a device is less trusted than the hub.
fn check(grant: &Grant, kind: ResourceKind) -> Result<(), WireError> {
    let refuse =
        |what: String| WireError::new(ErrorCode::Protocol, format!("the device's grant {what}"));
    if grant.resource_kind != kind {
        return Err(refuse(format!(
            "is of kind {}, not {kind}",
            grant.resource_kind
        )));
    }
    if grant.ttl_s < 2 {
        return Err(refuse("has a TTL under 2 s".to_owned()));
    }
    check_grant_env(kind, &grant.env).map_err(|e| refuse(format!("environment: {e}")))
}

/// How a held command ended.
#[derive(Debug)]
pub enum Ended {
    /// The command exited, or was stopped by a signal this process passed on.
    Exited(ExitStatus),
    /// The lease was lost, or could not be renewed for half its TTL, and the command was
    /// stopped before the slot could be another's.
    Fenced(WireError),
}

impl Held<'_> {
    /// The environment the command gets from the grant, after [`check`].
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.grant.env
    }

    /// Runs `cmd`, already spawned in its own process group, under the lease: renews, fences,
    /// passes TERM, INT and HUP on to its group, and releases the lease once the group is gone.
    /// It first names the group to the device in a renewal, and calls `ready` once the device
    /// has it: a child that waits for that before it starts its work is never unwatched.
    #[cfg(unix)]
    pub async fn run(
        mut self,
        mut child: Child,
        timeouts: Timeouts,
        ready: impl FnOnce(),
    ) -> Ended {
        let Some(pgid) = child
            .id()
            .and_then(|p| i32::try_from(p).ok())
            .and_then(Pid::from_raw)
        else {
            let status = child.wait().await;
            self.release().await;
            return status.map_or_else(
                |e| Ended::Fenced(WireError::new(ErrorCode::Internal, e.to_string())),
                Ended::Exited,
            );
        };
        let group = u32::try_from(pgid.as_raw_nonzero().get()).ok();
        let mut ttl = Duration::from_secs(self.grant.ttl_s.into());
        let (_, mut fence_after, mut grace) = timings(ttl);
        let mut every;
        let mut last_ok = self.renewed;
        // Both are set by the renewal that names the group, before anything reads them.
        let mut last_ok_wall;
        let mut next;
        let mut wall = tokio::time::interval(Duration::from_secs(1));
        let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
            signal(SignalKind::hangup()),
        ) else {
            stop_group(&mut child, pgid, grace).await;
            self.release().await;
            return Ended::Fenced(WireError::new(
                ErrorCode::Internal,
                "could not watch for signals",
            ));
        };
        let lost = 'run: {
            // Until the device has the group, nothing on it keeps the slot for the command.
            loop {
                let attempt = Instant::now();
                let attempt_wall = SystemTime::now();
                let left = (last_ok + fence_after).saturating_duration_since(attempt);
                if left.is_zero() {
                    break 'run overdue(fence_after);
                }
                let per_try = retry_after(ttl).min(timeouts.request).min(left);
                match timeout(per_try, self.renew(timeouts, group, per_try)).await {
                    Ok(Ok(adopted)) => {
                        ttl = adopted;
                        (every, fence_after, grace) = timings(ttl);
                        last_ok = attempt;
                        last_ok_wall = attempt_wall;
                        next = attempt + every;
                        break;
                    }
                    Ok(Err(e))
                        if matches!(
                            e.code,
                            ErrorCode::Expired | ErrorCode::NotFound | ErrorCode::Forbidden
                        ) =>
                    {
                        break 'run e;
                    }
                    Ok(Err(_)) => {}
                    Err(_) => self.mux = None,
                }
                tokio::time::sleep(per_try).await;
            }
            ready();
            loop {
                tokio::select! {
                    status = child.wait() => {
                        // The lease lives exactly as long as the command: whatever it left in its
                        // group goes with it.
                        stop_group(&mut child, pgid, grace).await;
                        self.release().await;
                        return status.map_or_else(
                            |e| Ended::Fenced(WireError::new(ErrorCode::Internal, e.to_string())),
                            Ended::Exited,
                        );
                    }
                    () = sleep_until(last_ok + fence_after) => break overdue(fence_after),
                    _ = wall.tick() => {
                        if SystemTime::now()
                            .duration_since(last_ok_wall)
                            .is_ok_and(|d| d >= fence_after)
                        {
                            break overdue(fence_after);
                        }
                    }
                    () = sleep_until(next) => {
                        // A command that has exited cannot be renewed for; its exit is taken above.
                        if matches!(child.try_wait(), Ok(Some(_))) {
                            next = Instant::now() + RETRY;
                            continue;
                        }
                        let attempt = Instant::now();
                        let attempt_wall = SystemTime::now();
                        // A sixteenth of the TTL, so a stalled connection is dropped and several
                        // attempts on new ones fit before the fence.
                        let try_for = retry_after(ttl);
                        let per_try = try_for
                            .min(timeouts.request)
                            .min((last_ok + fence_after).saturating_duration_since(attempt));
                        match timeout(per_try, self.renew(timeouts, group, per_try)).await {
                            Ok(Ok(adopted)) => {
                                // The device's TTL from now on, which may differ from the grant's.
                                ttl = adopted;
                                (every, fence_after, grace) = timings(ttl);
                                last_ok = attempt;
                                last_ok_wall = attempt_wall;
                                next = attempt + every;
                            }
                            Ok(Err(e)) if matches!(e.code, ErrorCode::Expired | ErrorCode::NotFound | ErrorCode::Forbidden) => break e,
                            Ok(Err(_)) => next = Instant::now() + try_for,
                            Err(_) => {
                                self.mux = None;
                                next = Instant::now() + try_for;
                            }
                        }
                    }
                    _ = term.recv() => pass_on(pgid),
                    _ = int.recv() => pass_on(pgid),
                    _ = hup.recv() => pass_on(pgid),
                }
            }
        };
        stop_group(&mut child, pgid, grace).await;
        self.release().await;
        Ended::Fenced(lost)
    }

    /// Renews once now: for a holder that has spent time on its own checks since the grant,
    /// so its command starts with the whole TTL ahead.
    pub async fn refresh(&mut self, timeouts: Timeouts) -> Result<(), WireError> {
        let attempt = Instant::now();
        let ttl = self.renew(timeouts, None, timeouts.request).await?;
        self.grant.ttl_s = u32::try_from(ttl.as_secs()).unwrap_or(u32::MAX);
        self.renewed = attempt;
        Ok(())
    }

    /// One renewal within `wait`, naming the command's process `group` once it runs, returning
    /// the TTL the device renewed for.
    async fn renew(
        &mut self,
        timeouts: Timeouts,
        group: Option<u32>,
        wait: Duration,
    ) -> Result<Duration, WireError> {
        if self.mux.is_none() {
            let connect = Timeouts {
                connect: timeouts.connect.min(wait),
                ..timeouts
            };
            self.mux = Some(Mux::connect(self.device, connect, Role::Lease).await?);
        }
        let mux = self
            .mux
            .as_ref()
            .ok_or_else(|| WireError::new(ErrorCode::Internal, "no connection"))?;
        let body = RequestBody::LeaseRenew {
            lease: self.grant.lease.clone(),
            token: self.grant.token.clone(),
            group,
        };
        match mux.call(body, wait).await {
            Ok(ResponseBody::Renewed { lease, ttl_s, .. }) if lease == self.grant.lease => {
                Ok(Duration::from_secs(ttl_s.max(2).into()))
            }
            Ok(other) => Err(unexpected(&other)),
            Err(e) => {
                if matches!(
                    e.code,
                    ErrorCode::Unreachable | ErrorCode::Timeout | ErrorCode::Protocol
                ) {
                    self.mux = None;
                }
                Err(e)
            }
        }
    }

    /// Gives the lease back, best effort: one that is not released runs out at its TTL.
    pub async fn release(&mut self) {
        let timeouts = match &self.mux {
            Some(m) => m.timeouts(),
            None => return release_once(self.device, &self.grant.lease, &self.grant.token).await,
        };
        let body = RequestBody::LeaseRelease {
            lease: self.grant.lease.clone(),
            token: self.grant.token.clone(),
        };
        if let Some(mux) = &self.mux
            && mux.call(body, timeouts.request).await.is_ok()
        {
            return;
        }
        release_once(self.device, &self.grant.lease, &self.grant.token).await;
    }
}

/// Releases lease `id` over a new connection, best effort.
pub async fn release_once(device: &Device, id: &LeaseId, token: &fleet_proto::HolderToken) {
    let timeouts = Timeouts {
        connect: Duration::from_secs(10),
        request: Duration::from_secs(10),
        stream_idle: Duration::from_secs(60),
    };
    if let Ok(mux) = Mux::connect(device, timeouts, Role::Lease).await {
        let body = RequestBody::LeaseRelease {
            lease: id.clone(),
            token: token.clone(),
        };
        let _ = mux.call(body, timeouts.request).await;
    }
}

#[cfg(unix)]
/// How long one renewal may take, and the pause before the next after one failed.
fn retry_after(ttl: Duration) -> Duration {
    (ttl / 16).clamp(Duration::from_millis(100), RETRY)
}

#[cfg(unix)]
/// When to renew, when to fence and how long a fenced command has between TERM and KILL, for a
/// lease of `ttl`: done fencing three quarters of the way to the device's expiry.
fn timings(ttl: Duration) -> (Duration, Duration, Duration) {
    (ttl / 4, ttl / 2, (ttl / 4).min(MAX_GRACE))
}

#[cfg(unix)]
fn overdue(fence_after: Duration) -> WireError {
    WireError::new(
        ErrorCode::Timeout,
        format!(
            "no renewal succeeded for {}s, half the lease's TTL",
            fence_after.as_secs()
        ),
    )
}

#[cfg(unix)]
fn pass_on(pgid: Pid) {
    let _ = rustix::process::kill_process_group(pgid, Signal::TERM);
}

#[cfg(unix)]
/// TERM to the group, then, after `grace` or once the leader is reaped and the rest has had
/// the same grace, KILL to whatever remains.
async fn stop_group(child: &mut Child, pgid: Pid, grace: Duration) {
    let deadline = Instant::now() + grace;
    let _ = rustix::process::kill_process_group(pgid, Signal::TERM);
    if timeout(grace, child.wait()).await.is_err() {
        let _ = rustix::process::kill_process_group(pgid, Signal::KILL);
        let _ = child.wait().await;
        return;
    }
    while Instant::now() < deadline && group_alive(pgid) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if group_alive(pgid) {
        let _ = rustix::process::kill_process_group(pgid, Signal::KILL);
    }
}

#[cfg(unix)]
fn group_alive(pgid: Pid) -> bool {
    !matches!(
        rustix::process::test_kill_process_group(pgid),
        Err(rustix::io::Errno::SRCH)
    )
}

#[cfg(unix)]
/// Spawns `cmd` in a process group of its own with the grant's environment added.
pub fn spawn(mut cmd: Command, held: &Held<'_>) -> std::io::Result<Child> {
    cmd.envs(held.env()).process_group(0).kill_on_drop(false);
    cmd.spawn()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn device(name: &str, local: bool) -> Device {
        let transport = if local {
            Transport::Local {
                socket: PathBuf::from("/nonexistent"),
            }
        } else {
            Transport::Ssh {
                program: PathBuf::from("ssh"),
                target: name.to_owned(),
                options: Vec::new(),
                remote_command: Vec::new(),
            }
        };
        Device {
            name: name.parse().unwrap(),
            auto: true,
            transport,
        }
    }

    fn gpu(slots: u32, held: u32, waiting: u32, vram: &str) -> ResourceInfo {
        ResourceInfo {
            name: "gpu0".parse().unwrap(),
            kind: ResourceKind::Gpu,
            slots,
            held,
            waiting,
            labels: [("vram_gb".parse().unwrap(), vram.to_owned())].into(),
            max_hold_s: 3600,
        }
    }

    fn want(matches: &[&str]) -> Want {
        Want {
            kind: ResourceKind::Gpu,
            matches: matches.iter().map(|m| m.parse().unwrap()).collect(),
            holder: Holder {
                boot_id: "b".parse().unwrap(),
                pid: 2,
                start_ticks: 1,
                project: "p".parse().unwrap(),
                issue: None,
            },
            priority: Priority::Work,
            key: "k".parse().unwrap(),
            wait: Duration::ZERO,
            quiet_hosts_max: None,
            local: Locality::default(),
        }
    }

    fn of_kind(kind: ResourceKind, held: u32, waiting: u32) -> ResourceInfo {
        ResourceInfo {
            name: kind.as_str().parse().unwrap(),
            kind,
            ..gpu(1, held, waiting, "0")
        }
    }

    #[test]
    fn builds_skip_a_quiet_host_and_a_quiet_lease_keeps_to_its_cap() {
        let (here, a, b) = (device("here", true), device("a", false), device("b", false));
        let build = |kind| {
            let mut w = want(&[]);
            w.kind = kind;
            w
        };
        let probes = [
            probe(
                &here,
                vec![
                    of_kind(ResourceKind::Build, 0, 0),
                    of_kind(ResourceKind::Quiet, 1, 0),
                ],
            ),
            probe(
                &a,
                vec![
                    of_kind(ResourceKind::Build, 0, 0),
                    of_kind(ResourceKind::Quiet, 0, 1),
                ],
            ),
            probe(
                &b,
                vec![
                    of_kind(ResourceKind::Build, 1, 0),
                    of_kind(ResourceKind::Quiet, 0, 0),
                ],
            ),
        ];
        assert_eq!(rank(&probes, &build(ResourceKind::Build)), vec![2]);
        assert_eq!(
            rank(&probes, &build(ResourceKind::Docker)),
            Vec::<usize>::new()
        );
        let mut quiet = build(ResourceKind::Quiet);
        assert_eq!(rank(&probes, &quiet), vec![0, 2, 1]);
        quiet.quiet_hosts_max = Some(3);
        assert_eq!(rank(&probes, &quiet), vec![0, 2, 1]);
        // This host's own quiet lease counts: two hosts are quiet, so a third is refused.
        quiet.quiet_hosts_max = Some(2);
        assert_eq!(rank(&probes, &quiet), vec![0, 1]);
    }

    fn probe(d: &Device, resources: Vec<ResourceInfo>) -> Probe<'_> {
        Probe {
            device: d,
            local: is_local(d),
            resources,
        }
    }

    fn with_local(ticks: u32, margin: f64) -> Want {
        let mut w = want(&[]);
        w.local = Locality { ticks, margin };
        w
    }

    #[test]
    fn this_host_idle_comes_first() {
        let (far_idle, here, far_half) = (
            device("far-idle", false),
            device("here", true),
            device("far-half", false),
        );
        let probes = [
            probe(&far_idle, vec![gpu(4, 0, 0, "24")]),
            probe(&here, vec![gpu(1, 0, 0, "24")]),
            probe(&far_half, vec![gpu(4, 1, 1, "24")]),
        ];
        assert_eq!(rank(&probes, &want(&[])), vec![1, 0, 2]);
        // Within the margin of the idle device, its own agents counted.
        assert_eq!(rank(&probes, &with_local(1, LOCAL_MARGIN)), vec![1, 0, 2]);
    }

    #[test]
    fn this_host_loaded_past_the_margin_goes_by_its_load() {
        let (far_idle, here, far_half) = (
            device("far-idle", false),
            device("here", true),
            device("far-half", false),
        );
        // 4 a slot here against 0 and 0.5 elsewhere.
        let probes = [
            probe(&far_idle, vec![gpu(4, 0, 0, "24")]),
            probe(&here, vec![gpu(1, 1, 3, "24")]),
            probe(&far_half, vec![gpu(4, 1, 1, "24")]),
        ];
        assert_eq!(rank(&probes, &want(&[])), vec![0, 2, 1]);
        // Its leases alone are within the margin; its agents take it past.
        let probes = [
            probe(&far_idle, vec![gpu(4, 0, 0, "24")]),
            probe(&here, vec![gpu(2, 1, 0, "24")]),
            probe(&far_half, vec![gpu(4, 1, 1, "24")]),
        ];
        assert_eq!(rank(&probes, &want(&[])), vec![1, 0, 2]);
        assert_eq!(rank(&probes, &with_local(2, LOCAL_MARGIN)), vec![0, 2, 1]);
    }

    #[test]
    fn the_margin_is_kept_to() {
        let (far, here) = (device("far", false), device("here", true));
        // 0.5 a slot elsewhere, 0.5 here before its agents, each adding 0.5.
        let probes = [
            probe(&far, vec![gpu(2, 1, 0, "24")]),
            probe(&here, vec![gpu(2, 1, 0, "24")]),
        ];
        assert_eq!(rank(&probes, &with_local(2, 1.0)), vec![1, 0]);
        assert_eq!(rank(&probes, &with_local(3, 1.0)), vec![0, 1]);
        assert_eq!(rank(&probes, &with_local(3, 1.5)), vec![1, 0]);
        assert_eq!(rank(&probes, &with_local(0, 0.0)), vec![1, 0]);
        assert_eq!(rank(&probes, &with_local(1, 0.0)), vec![0, 1]);
    }

    #[test]
    fn this_host_past_the_margin_ties_at_random() {
        let (best, here, other) = (
            device("best", false),
            device("here", true),
            device("other", false),
        );
        // 1.5 a slot here with its agents, as on the other device; the best is idle.
        let probes = [
            probe(&best, vec![gpu(2, 0, 0, "24")]),
            probe(&here, vec![gpu(2, 1, 0, "24")]),
            probe(&other, vec![gpu(2, 3, 0, "24")]),
        ];
        let mut seconds = std::collections::HashSet::new();
        for _ in 0..200 {
            let order = rank(&probes, &with_local(2, LOCAL_MARGIN));
            assert_eq!(order[0], 0);
            seconds.insert(order[1]);
        }
        assert_eq!(seconds, [1, 2].into(), "both come second some of the time");
    }

    #[test]
    fn without_this_host_the_least_load_per_slot() {
        let (a, b) = (device("a", false), device("b", false));
        let probes = [
            probe(&a, vec![gpu(2, 2, 0, "24")]),
            probe(&b, vec![gpu(4, 1, 0, "24")]),
        ];
        // This host's agents load no other device.
        assert_eq!(rank(&probes, &with_local(8, 0.0)), vec![1, 0]);
    }

    #[test]
    fn this_host_alone_is_kept_however_loaded() {
        let here = device("here", true);
        let probes = [probe(&here, vec![gpu(1, 1, 3, "24")])];
        assert_eq!(rank(&probes, &with_local(8, 0.0)), vec![0]);
    }

    #[test]
    fn devices_without_a_matching_resource_are_left_out() {
        let (a, b) = (device("a", false), device("b", false));
        let mut docker = gpu(2, 0, 0, "80");
        docker.kind = ResourceKind::Docker;
        let probes = [
            probe(&a, vec![gpu(1, 0, 0, "24"), docker]),
            probe(&b, vec![gpu(1, 0, 0, "80")]),
        ];
        assert_eq!(rank(&probes, &want(&["vram_gb>=48"])), vec![1]);
        assert_eq!(rank(&probes, &want(&["vram_gb=12"])), Vec::<usize>::new());
    }

    #[test]
    fn equal_loads_are_broken_at_random() {
        let (a, b) = (device("a", false), device("b", false));
        let probes = [
            probe(&a, vec![gpu(2, 1, 0, "24")]),
            probe(&b, vec![gpu(4, 2, 0, "24")]),
        ];
        let mut firsts = std::collections::HashSet::new();
        for _ in 0..200 {
            firsts.insert(rank(&probes, &want(&[]))[0]);
        }
        assert_eq!(firsts.len(), 2, "both devices come first some of the time");
    }

    #[test]
    fn a_grant_is_checked_before_it_reaches_the_holder() {
        let grant = |kind, env: &[(&str, &str)]| Grant {
            lease: "l-1".parse().unwrap(),
            token: "0".repeat(32).parse().unwrap(),
            resource: "gpu0".parse().unwrap(),
            resource_kind: kind,
            slot: 0,
            generation: 1,
            expires_at: 0,
            ttl_s: 120,
            env: env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        };
        let ok = grant(
            ResourceKind::Gpu,
            &[("CUDA_VISIBLE_DEVICES", "0"), ("FLEET_LEASE_GEN", "3")],
        );
        assert!(check(&ok, ResourceKind::Gpu).is_ok());
        for (bad, kind) in [
            (grant(ResourceKind::Docker, &[]), ResourceKind::Gpu),
            (
                grant(ResourceKind::Gpu, &[("LD_PRELOAD", "/tmp/x.so")]),
                ResourceKind::Gpu,
            ),
            (
                grant(ResourceKind::Gpu, &[("DOCKER_HOST", "tcp://x")]),
                ResourceKind::Gpu,
            ),
            (
                grant(ResourceKind::Gpu, &[("FLEET_LEASE_TOKEN", "x")]),
                ResourceKind::Gpu,
            ),
            (
                grant(ResourceKind::Gpu, &[("CUDA_VISIBLE_DEVICES", "0\n1")]),
                ResourceKind::Gpu,
            ),
            (
                grant(
                    ResourceKind::Docker,
                    &[("DOCKER_HOST", "tcp://u:secret@host")],
                ),
                ResourceKind::Docker,
            ),
        ] {
            assert_eq!(check(&bad, kind).unwrap_err().code, ErrorCode::Protocol);
        }
    }
}
