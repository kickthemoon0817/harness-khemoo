//! Asking many devices at once, and dispatching to one of them.

use std::fmt::Write as _;

use std::collections::BTreeMap;

use fleet_proto::output::{
    DeviceError, DeviceLeases, DeviceRecords, DeviceReport, DeviceSession, LeasesOutput,
    OUTPUT_VERSION, RecordsOutput, ResourceBusy, SessionsOutput, StatusOutput, USED_PERCENT,
};
use fleet_proto::{
    Capability, DispatchSpec, ErrorCode, RequestBody, ResourceName, ResourceSample, ResponseBody,
    Role, Session, SessionId, StatusReport, WireError,
};
use futures_util::stream::{self, StreamExt};

use crate::client::Client;
use crate::placement;
use crate::registry::{Device, Timeouts};

/// How many devices are asked at once. Each query holds a socket or an ssh child, so a
/// large registry is walked in waves rather than all at once.
pub const MAX_IN_FLIGHT: usize = 16;

/// Runs `f` for every device with at most [`MAX_IN_FLIGHT`] in flight, results in the
/// order of `devices`.
async fn each<'a, T, F, Fut>(devices: &[&'a Device], f: F) -> Vec<T>
where
    F: Fn(&'a Device) -> Fut,
    Fut: Future<Output = T>,
{
    stream::iter(devices.iter().copied())
        .map(f)
        .buffered(MAX_IN_FLIGHT)
        .collect()
        .await
}

/// `fleet status`: every device's status and sessions. A device that fails is reported
/// with its error; the others are unaffected.
pub async fn status(devices: &[&Device], timeouts: Timeouts, now: u64) -> StatusOutput {
    let reports = each(devices, |device| async move {
        let answer = async {
            let mut client = Client::connect(device, timeouts, Role::Monitor).await?;
            let status = client.status().await?;
            let (sessions, truncated) = client.sessions().await?;
            Ok::<_, WireError>((status, sessions, truncated))
        }
        .await;
        let (ok, error, status, sessions, sessions_truncated) = match answer {
            Ok((status, sessions, truncated)) => (true, None, Some(status), sessions, truncated),
            Err(e) => (false, Some(e), None, Vec::new(), false),
        };
        DeviceReport {
            name: device.name.clone(),
            transport: device.transport.kind(),
            ok,
            error,
            status,
            sessions,
            sessions_truncated,
        }
    })
    .await;
    StatusOutput {
        version: OUTPUT_VERSION,
        generated_at: now,
        devices: reports,
    }
}

/// `fleet sessions`: every device's sessions, by device then start time.
pub async fn sessions(
    devices: &[&Device],
    timeouts: Timeouts,
    now: u64,
    running_only: bool,
) -> SessionsOutput {
    let answers = each(devices, |device| async move {
        let answer = async {
            let mut client = Client::connect(device, timeouts, Role::Monitor).await?;
            client.sessions().await
        }
        .await;
        (device, answer)
    })
    .await;
    let mut out = SessionsOutput {
        version: OUTPUT_VERSION,
        generated_at: now,
        sessions: Vec::new(),
        errors: Vec::new(),
        truncated: Vec::new(),
    };
    for (device, answer) in answers {
        match answer {
            Ok((mut list, truncated)) => {
                list.retain(|s| !running_only || s.state.is_running());
                list.sort_by_key(|s: &Session| s.started_at);
                out.sessions
                    .extend(list.into_iter().map(|session| DeviceSession {
                        device: device.name.clone(),
                        session,
                    }));
                if truncated {
                    out.truncated.push(device.name.clone());
                }
            }
            Err(error) => out.errors.push(DeviceError {
                device: device.name.clone(),
                error,
            }),
        }
    }
    out
}

/// `fleet leases`: every device's resources and leases, asked at `role`.
pub async fn leases(devices: &[&Device], timeouts: Timeouts, now: u64, role: Role) -> LeasesOutput {
    let reports = each(devices, |device| async move {
        let (ok, error, resources, leases) = match crate::lease::list(device, timeouts, role).await
        {
            Ok((resources, leases)) => (true, None, resources, leases),
            Err(e) => (false, Some(e), Vec::new(), Vec::new()),
        };
        DeviceLeases {
            name: device.name.clone(),
            ok,
            error,
            resources,
            leases,
        }
    })
    .await;
    LeasesOutput {
        version: OUTPUT_VERSION,
        generated_at: now,
        devices: reports,
    }
}

/// The most pages of samples read from one device for one window: far more than a day at a
/// second's interval for a few resources, so a device that keeps answering cannot hold the hub.
const MAX_RECORD_PAGES: usize = 128;
/// The most samples, and distinct resources and runners, kept of one device's read: far more than
/// an honest device's day, so a device cannot make the hub hold what it likes.
const MAX_SAMPLES: usize = 500_000;
const MAX_NAMES: usize = 256;
/// How far past the hub's clock a sample may be dated, for devices whose clocks drift.
const CLOCK_SLACK_S: u64 = 300;

/// `fleet records`: how busy each resource of every device was over the last `window_s`.
pub async fn records(
    devices: &[&Device],
    timeouts: Timeouts,
    now: u64,
    window_s: u64,
) -> RecordsOutput {
    let since = now.saturating_sub(window_s);
    let reports = each(devices, |device| async move {
        match samples(device, timeouts, since, now).await {
            Ok(samples) => DeviceRecords {
                name: device.name.clone(),
                ok: true,
                error: None,
                resources: busy(&samples, now),
            },
            Err(e) => DeviceRecords {
                name: device.name.clone(),
                ok: false,
                error: Some(e),
                resources: Vec::new(),
            },
        }
    })
    .await;
    RecordsOutput {
        version: OUTPUT_VERSION,
        generated_at: now,
        window_s,
        devices: reports,
    }
}

/// Every sample since `since`, a page at a time: each page ends between two sampling times, so
/// the next starts a second after the last.
async fn samples(
    device: &Device,
    timeouts: Timeouts,
    since: u64,
    now: u64,
) -> Result<Vec<ResourceSample>, WireError> {
    let mux = crate::mux::Mux::connect(device, timeouts, Role::Monitor).await?;
    let mut all: Vec<ResourceSample> = Vec::new();
    let mut from = since;
    for _ in 0..MAX_RECORD_PAGES {
        let page = match mux
            .call(RequestBody::Records { since: from }, timeouts.request)
            .await?
        {
            ResponseBody::Records { samples } => samples,
            other => return Err(crate::client::unexpected(&other)),
        };
        let Some(last) = page.last().map(|s| s.at) else {
            break;
        };
        if page.iter().any(|s| s.at < from) {
            return Err(WireError::new(
                ErrorCode::Protocol,
                "the device sent samples from before the time asked",
            ));
        }
        // A sample dated past the hub's clock is left out, so a device whose clock runs fast
        // keeps the rest; the holders are not reported, and would hold the most memory.
        all.extend(
            page.into_iter()
                .filter(|s| s.at <= now.saturating_add(CLOCK_SLACK_S))
                .map(|s| ResourceSample {
                    holders: Vec::new(),
                    ..s
                }),
        );
        from = last.saturating_add(1);
        few_names(&all)?;
        if all.len() >= MAX_SAMPLES {
            all.truncate(MAX_SAMPLES);
            break;
        }
    }
    Ok(all)
}

/// Refuses samples that name more than [`MAX_NAMES`] resources or runners.
fn few_names(samples: &[ResourceSample]) -> Result<(), WireError> {
    let resources: std::collections::BTreeSet<&ResourceName> =
        samples.iter().map(|s| &s.resource).collect();
    let runners: std::collections::BTreeSet<&fleet_proto::RunnerName> =
        samples.iter().flat_map(|s| &s.runners).collect();
    if resources.len() > MAX_NAMES || runners.len() > MAX_NAMES {
        return Err(WireError::new(
            ErrorCode::Protocol,
            format!("the device sent more than {MAX_NAMES} resources or runners"),
        ));
    }
    Ok(())
}

/// Each resource's busy time from its samples, in name order. A sample counts until the next,
/// or for at most twice the median gap between the resource's samples, the last one up to
/// `now`.
pub fn busy(samples: &[ResourceSample], now: u64) -> Vec<ResourceBusy> {
    let mut by: BTreeMap<&ResourceName, Vec<&ResourceSample>> = BTreeMap::new();
    for s in samples {
        by.entry(&s.resource).or_default().push(s);
    }
    by.into_iter()
        .map(|(resource, mut list)| {
            list.sort_by_key(|s| s.at);
            let mut gaps: Vec<u64> = list.windows(2).map(|w| w[1].at - w[0].at).collect();
            gaps.sort_unstable();
            let cap = gaps
                .get(gaps.len() / 2)
                .copied()
                .unwrap_or(1)
                .max(1)
                .saturating_mul(2);
            let mut out = ResourceBusy {
                resource: resource.clone(),
                samples: list.len() as u64,
                sampled_s: 0,
                held_s: 0,
                used_s: list.iter().any(|s| s.util_percent.is_some()).then_some(0),
                runners: BTreeMap::new(),
            };
            for (i, s) in list.iter().enumerate() {
                let next = list.get(i + 1).map_or(now, |n| n.at);
                let span = next.saturating_sub(s.at).min(cap);
                out.sampled_s = out.sampled_s.saturating_add(span);
                if s.busy_slots > 0 {
                    out.held_s = out.held_s.saturating_add(span);
                }
                if let (Some(used), Some(u)) = (out.used_s.as_mut(), s.util_percent)
                    && u >= USED_PERCENT
                {
                    *used = used.saturating_add(span);
                }
                for r in &s.runners {
                    let t = out.runners.entry(r.clone()).or_default();
                    *t = t.saturating_add(span);
                }
            }
            out
        })
        .collect()
}

/// A dispatch that a device accepted, with the dispatch-role connection it went over,
/// on which the caller may go on to `wait`.
pub struct Dispatched<'a> {
    pub device: &'a Device,
    pub session: SessionId,
    pub client: Client,
}

/// Dispatches to `device`, after checking its platform offers each of `require`
/// ([`placement::lacking`]); one that does not is refused with `not_found`.
pub async fn dispatch_to<'a>(
    device: &'a Device,
    timeouts: Timeouts,
    spec: DispatchSpec,
    require: &[Capability],
) -> Result<Dispatched<'a>, WireError> {
    let mut client = Client::connect(device, timeouts, Role::Dispatch).await?;
    if !require.is_empty() {
        let lacking = placement::lacking(&client.status().await?.device, require);
        if !lacking.is_empty() {
            let names: Vec<&str> = lacking.iter().map(|c| c.as_str()).collect();
            return Err(WireError::new(
                ErrorCode::NotFound,
                format!("the device's platform lacks {}", names.join(", ")),
            ));
        }
    }
    let session = client.dispatch(spec).await?;
    Ok(Dispatched {
        device,
        session,
        client,
    })
}

/// `--device auto`: asks every `auto` device for its status, ranks them with
/// [`placement::rank`], and dispatches to each in turn until one accepts. On failure the
/// error carries the device it is about, when there is one.
pub async fn dispatch_auto<'a>(
    devices: &[&'a Device],
    timeouts: Timeouts,
    spec: &DispatchSpec,
    require: &[Capability],
) -> Result<Dispatched<'a>, (Option<&'a Device>, WireError)> {
    let candidates: Vec<&Device> = devices.iter().copied().filter(|d| d.auto).collect();
    let probes: Vec<Option<StatusReport>> = each(&candidates, |device| async move {
        let mut client = Client::connect(device, timeouts, Role::Monitor)
            .await
            .ok()?;
        client.status().await.ok()
    })
    .await;
    let refs: Vec<Option<&StatusReport>> = probes.iter().map(Option::as_ref).collect();
    let order =
        placement::rank(&refs, &spec.adapter, spec.model.as_ref(), require).map_err(|code| {
            let mut what = match &spec.model {
                Some(m) => format!("adapter {} with model {m}", spec.adapter),
                None => format!("adapter {}", spec.adapter),
            };
            if !require.is_empty() {
                let names: Vec<&str> = require.iter().map(|c| c.as_str()).collect();
                let _ = write!(what, " on a platform with {}", names.join(", "));
            }
            let message = match code {
                ErrorCode::Unreachable => "no auto device answered".to_owned(),
                ErrorCode::Busy => format!("every auto device with {what} is at capacity"),
                _ => format!("no auto device offers {what}"),
            };
            (None, WireError::new(code, message))
        })?;
    let (last, rest) = order
        .split_last()
        .expect("rank returns at least one device");
    for &i in rest {
        let device = candidates[i];
        let refused = async {
            let Ok(mut client) = Client::connect(device, timeouts, Role::Dispatch).await else {
                return None;
            };
            match client.dispatch(spec.clone()).await {
                Ok(session) => Some(Ok(Dispatched {
                    device,
                    session,
                    client,
                })),
                Err(e) if is_refusal(&e) => None,
                Err(e) => Some(Err((Some(device), e))),
            }
        };
        if let Some(outcome) = refused.await {
            return outcome;
        }
    }
    let device = candidates[*last];
    dispatch_to(device, timeouts, spec.clone(), &[])
        .await
        .map_err(|e| (Some(device), e))
}

/// Whether a failed dispatch certainly started nothing: the device answered with a refusal.
/// A timeout, a lost connection or a garbled answer after the request went out may hide a
/// session that did start, so trying another device could run the agent twice.
fn is_refusal(e: &WireError) -> bool {
    !matches!(
        e.code,
        ErrorCode::Timeout | ErrorCode::Unreachable | ErrorCode::Protocol | ErrorCode::Internal
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(at: u64, busy: u32, util: Option<f32>, runner: Option<&str>) -> ResourceSample {
        ResourceSample {
            at,
            resource: "gpu0".parse().unwrap(),
            busy_slots: busy,
            util_percent: util,
            memory_used_bytes: None,
            holders: Vec::new(),
            runners: runner.map(|r| r.parse().unwrap()).into_iter().collect(),
        }
    }

    #[test]
    fn busy_time_counts_each_sample_until_the_next_and_not_across_a_gap() {
        let samples = [
            sample(100, 1, Some(80.0), Some("arm")),
            sample(105, 1, Some(20.0), Some("arm")),
            sample(110, 0, Some(90.0), None),
            // fleetd was down for ten minutes.
            sample(715, 0, None, None),
            sample(720, 1, None, None),
        ];
        let got = busy(&samples, 722);
        assert_eq!(got.len(), 1);
        let r = &got[0];
        assert_eq!(r.samples, 5);
        assert_eq!(r.sampled_s, 5 + 5 + 10 + 5 + 2);
        assert_eq!(r.held_s, 5 + 5 + 2);
        assert_eq!(r.used_s, Some(5 + 10));
        assert_eq!(r.runners.get("arm"), Some(&10));
    }

    #[test]
    fn a_device_naming_too_many_resources_or_runners_is_refused() {
        let named = |n: usize, runner: bool| -> Vec<ResourceSample> {
            (0..n)
                .map(|i| ResourceSample {
                    resource: if runner {
                        "r0".to_owned()
                    } else {
                        format!("r{i}")
                    }
                    .parse()
                    .unwrap(),
                    runners: if runner {
                        vec![format!("x{i}").parse().unwrap()]
                    } else {
                        Vec::new()
                    },
                    ..sample(0, 0, None, None)
                })
                .collect()
        };
        assert!(few_names(&named(MAX_NAMES, false)).is_ok());
        assert!(few_names(&named(MAX_NAMES + 1, false)).is_err());
        assert!(few_names(&named(MAX_NAMES + 1, true)).is_err());
    }

    #[test]
    fn a_resource_without_card_use_reports_none() {
        let got = busy(&[sample(0, 1, None, None), sample(5, 0, None, None)], 10);
        assert_eq!((got[0].used_s, got[0].held_s), (None, 5));
    }
}
