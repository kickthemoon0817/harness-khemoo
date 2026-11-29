//! Jobs somewhere in the fleet: placing one on a device with a runner for it, and following
//! it to its end.
//!
//! A job is placed by the leases' rules ([`crate::lease::rank`]): this host first unless its
//! agents load it past the margin, then the least load per slot of the resources of its kind, so
//! a free slot takes it. Once queued it stays on its device, where it waits in that device's
//! lease order. What a device sends back is checked before it reaches the caller: a log tail and
//! artifacts within bounds, artifacts named as files, never paths.

use std::time::Duration;

use fleet_proto::{
    Artifact, ArtifactName, CommitRef, ErrorCode, Holder, HolderToken, IdempotencyKey, JobEnd,
    JobId, JobInfo, JobSpec, LabelMatch, Labels, MAX_EVENT_DATA, Priority, RequestBody,
    ResourceKind, ResponseBody, Role, RunnerName, WireError,
};
use tokio::time::timeout;

use crate::client::unexpected;
use crate::lease::{self, Locality, Probe, Want, is_local};
use crate::mux::Mux;
use crate::registry::{Device, Timeouts};

/// The most of a job's output kept for its caller: the end of it.
pub const MAX_TAIL: usize = 64 * 1024;
/// The most artifacts taken from one job.
pub const MAX_ARTIFACTS: usize = 64;

/// What to run, for whom, and where it may go.
#[derive(Debug, Clone)]
pub struct JobWant {
    pub runner: RunnerName,
    pub params: Labels,
    pub commit: CommitRef,
    /// Unix seconds.
    pub deadline: u64,
    pub holder: Holder,
    pub priority: Priority,
    pub key: IdempotencyKey,
    /// The kind and labels of the resources the runner takes, for placement only: each device's
    /// runner decides what it runs on.
    pub kind: ResourceKind,
    pub matches: Vec<LabelMatch>,
    /// For a quiet runner's job, the fleet's `QUIET_HOSTS_MAX`, as for a quiet lease.
    pub quiet_hosts_max: Option<usize>,
    pub local: Locality,
}

impl JobWant {
    /// The lease this job's placement is ranked as.
    fn placing(&self) -> Want {
        Want {
            kind: self.kind,
            matches: self.matches.clone(),
            holder: self.holder.clone(),
            priority: self.priority,
            key: self.key.clone(),
            wait: Duration::ZERO,
            quiet_hosts_max: self.quiet_hosts_max,
            local: self.local,
        }
    }

    fn spec(&self) -> JobSpec {
        JobSpec {
            runner: self.runner.clone(),
            params: self.params.clone(),
            commit: self.commit.clone(),
            deadline: self.deadline,
            holder: self.holder.clone(),
            priority: self.priority,
            key: self.key.clone(),
        }
    }
}

/// The devices of `devices` that answer for their resources, but `except`.
async fn probe<'a>(
    devices: &[&'a Device],
    timeouts: Timeouts,
    except: Option<&Device>,
    why: &mut WireError,
) -> Vec<Probe<'a>> {
    let mut probes = Vec::new();
    for &device in devices
        .iter()
        .filter(|d| is_local(d) || d.auto)
        .filter(|d| except.is_none_or(|e| e.name != d.name))
    {
        match lease::list(device, timeouts, Role::Monitor).await {
            Ok((resources, _)) => probes.push(Probe {
                device,
                local: is_local(device),
                resources,
            }),
            Err(e) => *why = e,
        }
    }
    probes
}

/// A job a device queued.
pub struct Submitted<'a> {
    pub device: &'a Device,
    pub job: JobId,
    pub token: HolderToken,
}

/// How a job ended, with what it left: the end of its output and its artifacts.
#[derive(Debug)]
pub struct Outcome {
    pub tail: String,
    /// Whether output before the tail was dropped.
    pub cut: bool,
    pub artifacts: Vec<(ArtifactName, Vec<u8>)>,
    pub end: JobEnd,
}

/// Queues a job on one of `devices`: each device that answers in [`lease::rank`] order, then
/// any other that answered, until one takes it. A device without the runner, or whose runner
/// is full, passes it on.
pub async fn submit<'a>(
    devices: &[&'a Device],
    timeouts: Timeouts,
    want: &JobWant,
) -> Result<Submitted<'a>, WireError> {
    let mut why = WireError::new(
        ErrorCode::NotFound,
        format!("no device has runner {}", want.runner),
    );
    let probes = probe(devices, timeouts, None, &mut why).await;
    let placing = want.placing();
    let capped = lease::quiet_capped(&probes, &placing);
    if capped
        && probes
            .iter()
            .all(|p| !lease::may_place(p, &placing, capped))
    {
        return Err(WireError::new(
            ErrorCode::Busy,
            "QUIET_HOSTS_MAX hosts are quiet already",
        ));
    }
    let mut order = lease::rank(&probes, &placing);
    order.extend(
        (0..probes.len())
            .filter(|i| !order.contains(i))
            .filter(|&i| lease::may_place(&probes[i], &placing, capped))
            .collect::<Vec<_>>(),
    );
    let spec = want.spec();
    'devices: for i in order {
        let device = probes[i].device;
        // Once a submit has been sent the device may have queued it, so a lost answer is asked
        // again of the same device with the same key, which names the same job, never of the
        // next one, where it would run twice.
        for attempt in 0..SUBMIT_TRIES {
            let mux = match Mux::connect(device, timeouts, Role::Lease).await {
                Ok(m) => m,
                Err(e) if attempt == 0 => {
                    why = e;
                    continue 'devices;
                }
                Err(e) => return Err(lost_answer(device, &e)),
            };
            match mux
                .call(RequestBody::JobSubmit(spec.clone()), timeouts.request)
                .await
            {
                Ok(ResponseBody::Submitted { job, token }) => {
                    return Ok(Submitted { device, job, token });
                }
                Ok(other) => return Err(unexpected(&other)),
                Err(e) if refused(&e) => {
                    why = e;
                    continue 'devices;
                }
                Err(e) if matches!(e.code, ErrorCode::Unreachable | ErrorCode::Timeout) => {
                    why = e;
                }
                Err(e) => return Err(e),
            }
        }
        return Err(lost_answer(device, &why));
    }
    Err(why)
}

/// Moves a job still queued on `current` to another device that has a matching slot free now,
/// so a card that frees elsewhere takes it rather than it waiting behind work here. It is
/// submitted there first, with the same key, so a submit retried after a lost answer names the
/// same job; a device without the runner, or one that refuses it, leaves the job where it is,
/// untouched. Only then is it cancelled on `current`; if it started there meanwhile, the copy is
/// cancelled instead and the job stays. A job that starts in the instant between that last look
/// and the cancel is stopped where it was and runs on in its copy, so it is never stopped in both
/// places. `None` when it stays.
pub async fn replace<'a>(
    devices: &[&'a Device],
    timeouts: Timeouts,
    current: &Device,
    job: &JobId,
    token: &HolderToken,
    want: &JobWant,
) -> Result<Option<Moved<'a>>, WireError> {
    let info = status(current, timeouts, job, Role::Lease).await?;
    if info.phase != fleet_proto::JobPhase::Queued {
        return Ok(None);
    }
    let mut why = WireError::new(ErrorCode::NotFound, "no device answered");
    let probes = probe(devices, timeouts, Some(current), &mut why).await;
    let placing = want.placing();
    let capped = lease::quiet_capped(&probes, &placing);
    let free = |p: &&Probe<'_>| {
        lease::may_place(p, &placing, capped)
            && p.resources.iter().any(|r| {
                r.kind == want.kind
                    && r.accepts(&want.matches)
                    && r.held < r.slots
                    && r.waiting == 0
            })
    };
    for target in probes.iter().filter(free) {
        let copy = match submit_to(target.device, timeouts, &want.spec()).await {
            Ok(copy) => copy,
            // No runner there, or it refused: the next free device, else the job stays.
            Err(e) if refused(&e) => continue,
            Err(e) => return Err(e),
        };
        // Looked at again just before the cancel, which would stop it as well were it running:
        // once it has started where it was, the copy goes. A status that fails says nothing, and
        // the cancel is tried.
        let started = status(current, timeouts, job, Role::Lease)
            .await
            .is_ok_and(|i| i.phase != fleet_proto::JobPhase::Queued);
        if started {
            let _ = cancel(copy.device, timeouts, &copy.job, &copy.token).await;
            return Ok(None);
        }
        // From here the copy is kept whatever the cancel does: one that started in the instant
        // before it is stopped there and runs on here, so the job is never stopped in both places.
        let original_cancelled = cancel(current, timeouts, job, token).await.is_ok();
        return Ok(Some(Moved {
            copy,
            original_cancelled,
        }));
    }
    Ok(None)
}

/// Where [`replace`] moved a job: its copy, which is the job from now on, and whether the
/// original was cancelled; one that was not may still be queued, and is to be cancelled again.
pub struct Moved<'a> {
    pub copy: Submitted<'a>,
    pub original_cancelled: bool,
}

/// Submits `spec` to `device`, asking again on a lost answer with the same key.
async fn submit_to<'a>(
    device: &'a Device,
    timeouts: Timeouts,
    spec: &JobSpec,
) -> Result<Submitted<'a>, WireError> {
    let mut why = WireError::new(ErrorCode::Unreachable, "not asked");
    for _ in 0..SUBMIT_TRIES {
        let mux = Mux::connect(device, timeouts, Role::Lease).await?;
        match mux
            .call(RequestBody::JobSubmit(spec.clone()), timeouts.request)
            .await
        {
            Ok(ResponseBody::Submitted { job, token }) => {
                return Ok(Submitted { device, job, token });
            }
            Ok(other) => return Err(unexpected(&other)),
            Err(e) if matches!(e.code, ErrorCode::Unreachable | ErrorCode::Timeout) => why = e,
            Err(e) => return Err(e),
        }
    }
    Err(lost_answer(device, &why))
}

/// How many times a submit whose answer was lost is sent to its device.
const SUBMIT_TRIES: usize = 3;

fn lost_answer(device: &Device, e: &WireError) -> WireError {
    WireError::new(
        e.code,
        format!(
            "{}: no answer to the submit, which it may have queued: {}",
            device.name, e.message
        ),
    )
}

/// Whether a device's refusal sends the job to the next one: it queued nothing.
fn refused(e: &WireError) -> bool {
    matches!(
        e.code,
        ErrorCode::NotFound | ErrorCode::Busy | ErrorCode::Forbidden | ErrorCode::NotSupported
    )
}

/// The job as its device reports it, asked at `role`.
pub async fn status(
    device: &Device,
    timeouts: Timeouts,
    job: &JobId,
    role: Role,
) -> Result<JobInfo, WireError> {
    let mux = Mux::connect(device, timeouts, role).await?;
    match mux
        .call(
            RequestBody::JobStatus { job: job.clone() },
            timeouts.request,
        )
        .await?
    {
        ResponseBody::Job(info) if &info.job == job => Ok(info),
        other => Err(unexpected(&other)),
    }
}

/// Follows a job to its end, keeping the last [`MAX_TAIL`] bytes of its output and at most
/// [`MAX_ARTIFACTS`] artifacts. A device silent for `stream_idle` is taken for dead.
pub async fn wait(device: &Device, timeouts: Timeouts, job: &JobId) -> Result<Outcome, WireError> {
    let mux = Mux::connect(device, timeouts, Role::Lease).await?;
    let mut frames = mux.start(RequestBody::JobWait { job: job.clone() }).await?;
    let (mut tail, mut cut, mut artifacts) = (String::new(), false, Vec::new());
    loop {
        match timeout(timeouts.stream_idle, frames.recv()).await {
            Err(_) => return Err(crate::transport::no_answer(timeouts.stream_idle)),
            Ok(None) => {
                return Err(WireError::new(
                    ErrorCode::Unreachable,
                    "the device closed the connection",
                ));
            }
            Ok(Some(Ok(ResponseBody::Event { data }))) => {
                tail.push_str(&data);
                if tail.len() > MAX_TAIL {
                    let mut from = tail.len() - MAX_TAIL;
                    while !tail.is_char_boundary(from) {
                        from += 1;
                    }
                    tail.drain(..from);
                    cut = true;
                }
            }
            Ok(Some(Ok(ResponseBody::Artifact(a)))) => {
                if artifacts.len() >= MAX_ARTIFACTS {
                    return Err(protocol("sent more artifacts than a job may leave"));
                }
                artifacts.push(check_artifact(a)?);
            }
            Ok(Some(Ok(ResponseBody::JobEnd(end)))) => {
                return Ok(Outcome {
                    tail,
                    cut,
                    artifacts,
                    end,
                });
            }
            Ok(Some(Ok(other))) => return Err(unexpected(&other)),
            Ok(Some(Err(e))) => return Err(e),
        }
    }
}

/// Cancels a job with its token.
pub async fn cancel(
    device: &Device,
    timeouts: Timeouts,
    job: &JobId,
    token: &HolderToken,
) -> Result<(), WireError> {
    let mux = Mux::connect(device, timeouts, Role::Lease).await?;
    let body = RequestBody::JobCancel {
        job: job.clone(),
        token: token.clone(),
    };
    match mux.call(body, timeouts.request).await? {
        ResponseBody::JobCancelled { job: j } if &j == job => Ok(()),
        other => Err(unexpected(&other)),
    }
}

fn protocol(what: &str) -> WireError {
    WireError::new(ErrorCode::Protocol, format!("the device {what}"))
}

/// An artifact's bytes, once its data is base64 of the size it claims and within one event's
/// worth; a device is less trusted than the hub.
fn check_artifact(a: Artifact) -> Result<(ArtifactName, Vec<u8>), WireError> {
    if a.data.len() > MAX_EVENT_DATA {
        return Err(protocol("sent an artifact larger than one event"));
    }
    let data = decode_base64(&a.data).ok_or_else(|| protocol("sent an artifact not in base64"))?;
    if data.len() as u64 != a.size_bytes {
        return Err(protocol("sent an artifact whose size is not its own"));
    }
    Ok((a.name, data))
}

/// Standard base64 with padding; `None` for anything else.
fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let value = |c: u8| -> Option<u32> {
        Some(u32::from(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let quads = bytes.chunks(4).count();
    for (i, quad) in bytes.chunks(4).enumerate() {
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && i + 1 != quads) {
            return None;
        }
        let mut n = 0u32;
        for &c in &quad[..4 - pad] {
            n = (n << 6) | value(c)?;
        }
        n <<= 6 * pad;
        let got = n.to_be_bytes();
        out.extend_from_slice(&got[1..4 - pad]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decodes_the_standard_form_only() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("Zg==").unwrap(), b"f");
        assert_eq!(decode_base64("Zm8=").unwrap(), b"fo");
        assert_eq!(decode_base64("Zm9vYmFy").unwrap(), b"foobar");
        assert_eq!(decode_base64("//4=").unwrap(), [0xff, 0xfe]);
        for bad in ["Zg", "Zg=a", "Z===", "Zg==Zg==", "Z-8=", "Zm9v\n"] {
            assert!(decode_base64(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn an_artifact_must_be_the_size_it_claims() {
        let a = |size, data: &str| Artifact {
            name: "a.txt".parse().unwrap(),
            size_bytes: size,
            data: data.to_owned(),
        };
        assert_eq!(check_artifact(a(2, "Zm8=")).unwrap().1, b"fo");
        assert_eq!(
            check_artifact(a(3, "Zm8=")).unwrap_err().code,
            ErrorCode::Protocol
        );
        assert_eq!(
            check_artifact(a(1, "!!!!")).unwrap_err().code,
            ErrorCode::Protocol
        );
    }
}
