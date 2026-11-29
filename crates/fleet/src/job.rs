//! Jobs somewhere in the fleet: placing one on a device with a runner for it, and following
//! it to its end.
//!
//! A job is placed by the leases' rules ([`crate::lease::rank`]): this host first, then the
//! least load per slot of the resources of its kind, so a free slot takes it. Once queued it
//! stays on its device, where it waits in that device's lease order. What a device sends back
//! is checked before it reaches the caller: a log tail and artifacts within bounds, artifacts
//! named as files, never paths.

use std::time::Duration;

use fleet_proto::{
    Artifact, ArtifactName, CommitRef, ErrorCode, Holder, HolderToken, IdempotencyKey, JobEnd,
    JobId, JobInfo, JobSpec, LabelMatch, Labels, MAX_EVENT_DATA, Priority, RequestBody,
    ResourceKind, ResponseBody, Role, RunnerName, WireError,
};
use tokio::time::timeout;

use crate::client::unexpected;
use crate::lease::{self, Probe, Want, is_local, quiet_busy};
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
    let mut probes = Vec::new();
    for &device in devices.iter().filter(|d| is_local(d) || d.auto) {
        match lease::list(device, timeouts, Role::Monitor).await {
            Ok((resources, _)) => probes.push(Probe {
                device,
                local: is_local(device),
                resources,
            }),
            Err(e) => why = e,
        }
    }
    let placing = Want {
        kind: want.kind,
        matches: want.matches.clone(),
        holder: want.holder.clone(),
        priority: want.priority,
        key: want.key.clone(),
        wait: Duration::ZERO,
        quiet_hosts_max: None,
    };
    let mut order = lease::rank(&probes, &placing);
    let kept_off = matches!(want.kind, ResourceKind::Build | ResourceKind::Docker);
    order.extend(
        (0..probes.len())
            .filter(|i| !order.contains(i))
            .filter(|&i| !(kept_off && quiet_busy(&probes[i].resources)))
            .collect::<Vec<_>>(),
    );
    let spec = JobSpec {
        runner: want.runner.clone(),
        params: want.params.clone(),
        commit: want.commit.clone(),
        deadline: want.deadline,
        holder: want.holder.clone(),
        priority: want.priority,
        key: want.key.clone(),
    };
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
    let mux = Mux::connect(device, timeouts, Role::Monitor).await?;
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
