//! The snapshot's parts for the overview's attention list and the Projects, Leases and Jobs
//! panels: the harness's hold, the slots whose last tick failed, the issue release's last
//! decision, the host's projects, fleet's leases, and this host's jobs with fleet's.
//!
//! Each key is left out while its source is, so the snapshot of a host without them is what it
//! was. Everything here reads state files and the configured fleet commands' last output; nothing
//! asks GitHub, git or a device. Strings a device, an issue or a project wrote pass through the
//! redaction as every other snapshot string does.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{Value, json};

use super::collector::{Collector, Source, TAIL_BYTES, lock};
use super::files::{read_tail, read_text_limited};
use super::parsers;
use super::redact::redact;
use super::text::{age, iso};

/// The newest tick logs read for their end: more than a host's slots, few enough to read each
/// snapshot.
const TICK_LOGS_READ: usize = 64;
/// What of a tick log's end is read for its trailer.
const TRAILER_BYTES: u64 = 2048;
/// The most fleet errors listed, and the most job files read, the newest by name.
const ERRORS_SHOWN: usize = 50;
const JOB_FILES_READ: usize = 512;
/// The most held issues one release decision lists.
const HELD_SHOWN: usize = 100;

/// The hold `hooks/hold` gives, while it holds: the launcher keeps its reason in the state
/// directory and removes it once the hook stops holding.
pub fn hold_of(state: &Path) -> Option<String> {
    let text = read_text_limited(&state.join("held"), 4096).ok()?;
    let reason = text.lines().next().unwrap_or_default().trim();
    Some(redact(if reason.is_empty() {
        "hooks/hold"
    } else {
        reason
    }))
}

/// The issue release's last decision in a state directory: its cap, the issues implementing and
/// each issue it left queued with why (`crate::release`); none before its first firing.
pub fn release_view(state: &Path) -> Option<Value> {
    let path = state.join("release").join(crate::release::DECISION_FILE);
    let text = read_text_limited(&path, 1 << 20).ok()?;
    let decision: Value = serde_json::from_str(&text).ok()?;
    let held: Vec<Value> = decision["held"]
        .as_array()
        .into_iter()
        .flatten()
        .take(HELD_SHOWN)
        .filter_map(|hold| {
            Some(json!({
                "issue": hold["issue"].as_u64()?,
                "reason": redact(hold["reason"].as_str()?),
            }))
        })
        .collect();
    #[allow(clippy::cast_precision_loss)]
    let at = decision["at"].as_u64().map(|at| iso(at as f64));
    Some(json!({
        "at": at,
        "cap": decision["cap"].as_u64(),
        "implementing": decision["implementing"].as_u64(),
        "queued": decision["held"].as_array().map_or(0, Vec::len),
        "held": held,
    }))
}

/// `20261129T101502Z` as an ISO time.
fn stamp_iso(stamp: &str) -> Option<String> {
    let bytes = stamp.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    (bytes.len() == 16 && digits(0..8) && bytes[8] == b'T' && digits(9..15) && bytes[15] == b'Z')
        .then(|| {
            format!(
                "{}-{}-{}T{}:{}:{}Z",
                &stamp[0..4],
                &stamp[4..6],
                &stamp[6..8],
                &stamp[9..11],
                &stamp[11..13],
                &stamp[13..15]
            )
        })
}

/// A tick log's trailer, `[tick.sh] exit=<rc> duration=<n>s agent=<seat> model=<model>`, as its
/// fields; none while the tick runs. A retry appends its attempt to the same log after the failed
/// one's trailer, so only a trailer that ends the log ends the tick.
fn trailer(text: &str) -> Option<HashMap<&str, &str>> {
    let line = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .filter(|line| line.starts_with("[tick.sh] exit="))?;
    Some(
        line.trim_start_matches("[tick.sh] ")
            .split_whitespace()
            .filter_map(|field| field.split_once('='))
            .collect(),
    )
}

impl Collector {
    /// The slots whose newest tick ended with a non-zero exit within the history window: a slot
    /// that ran a good tick since, or runs one now, needs nothing.
    pub fn failed_ticks(&self, now: f64, live_slots: &[i64]) -> Vec<Value> {
        let logs = self.config.state_dir().join("logs");
        let Ok(entries) = std::fs::read_dir(&logs) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| {
                name.starts_with("tick-")
                    && Path::new(name).extension().is_some_and(|ext| ext == "log")
            })
            .collect();
        names.sort_unstable_by(|a, b| b.cmp(a));
        let window_s = self.config.history_hours * 3600.0;
        let mut seen: Vec<String> = Vec::new();
        let mut failed = Vec::new();
        for name in names.into_iter().take(TICK_LOGS_READ) {
            let Some((stamp, slot)) = name
                .strip_prefix("tick-")
                .and_then(|rest| rest.strip_suffix(".log"))
                .and_then(|rest| rest.split_once("-slot"))
            else {
                continue;
            };
            if seen.iter().any(|known| known == slot)
                || slot
                    .parse()
                    .is_ok_and(|slot: i64| live_slots.contains(&slot))
            {
                continue;
            }
            seen.push(slot.to_owned());
            let Some(at) = stamp_iso(stamp) else {
                continue;
            };
            let recent = super::text::parse_iso(&at).is_some_and(|at| now - at <= window_s);
            let tail = read_tail(&logs.join(&name), TRAILER_BYTES);
            let Some(fields) = trailer(&tail) else {
                continue;
            };
            let exit: Option<i64> = fields.get("exit").and_then(|rc| rc.parse().ok());
            if !recent || exit == Some(0) {
                continue;
            }
            failed.push(json!({
                "slot": slot,
                "at": at,
                "exit": exit,
                "duration_s": fields.get("duration").and_then(|d| d.trim_end_matches('s').parse::<u64>().ok()),
                "agent": fields.get("agent").map(|agent| redact(agent)),
                "model": fields.get("model").map(|model| redact(model)),
                "log": name,
            }));
        }
        failed
    }

    /// The host's projects, when `HARNESS_PROJECTS_DIR` names a folder: each one's weight, live
    /// work ticks, pause, hold, claimable count as its allocator last logged it, and its issue
    /// release's last decision, as `harness host` and the release read them.
    pub fn projects_view(&self) -> Option<Value> {
        let lookup = |key: &str| self.usage_setting(key);
        let dir = match crate::host::projects_dir(&lookup) {
            Ok(Some(dir)) => dir,
            Ok(None) => return None,
            Err(error) => return Some(json!({"error": redact(&error), "projects": []})),
        };
        let folder = crate::host::projects(&dir, &self.config.harness_home, &lookup);
        let (weights, errors) = crate::host::weights(&dir, &folder.projects);
        let (running, _) = crate::host::live(&folder);
        let own = self.config.state_dir();
        let own = own.canonicalize().unwrap_or(own);
        let projects: Vec<Value> = folder
            .projects
            .iter()
            .map(|project| {
                let lines = parsers::parse_allocator(
                    &read_tail(
                        &project.state.join("logs").join("allocator.log"),
                        TAIL_BYTES,
                    ),
                    400,
                );
                let claimable = lines
                    .iter()
                    .rev()
                    .find_map(|line| line.fields.get("claimable"))
                    .and_then(|count| count.parse::<u64>().ok());
                let state = project
                    .state
                    .canonicalize()
                    .unwrap_or_else(|_| project.state.clone());
                json!({
                    "name": redact(&project.name),
                    "own": state == own,
                    "weight": weights.get(&project.name).map(ToString::to_string),
                    "running": running.get(&project.name).copied().unwrap_or(0),
                    "paused": project.state.join("paused").exists(),
                    "held": hold_of(&project.state),
                    "claimable": claimable,
                    "release": release_view(&project.state),
                })
            })
            .collect();
        Some(json!({
            "error": null,
            "paused": crate::host::paused(&dir),
            "projects": projects,
            "refused": folder.refused.iter().map(|project| redact(&project.name)).collect::<Vec<_>>(),
            "errors": errors.iter().map(|error| redact(error)).collect::<Vec<_>>(),
        }))
    }

    /// Every device's resources and the leases on them, as fleet's last `leases` read gave them,
    /// each holder at the visibility the command's role allows: its hash always, its project and
    /// issue only to the lease role.
    pub fn fleet_leases_view(&self, now: f64) -> Value {
        let (document, meta) = {
            let results = lock(&self.results);
            (
                results
                    .fleet_leases
                    .as_ref()
                    .and_then(|slot| slot.data.clone()),
                results.meta(Source::FleetLeases),
            )
        };
        let devices: Vec<Value> = document
            .iter()
            .flat_map(|document| &document.devices)
            .map(|device| {
                let resources: Vec<Value> = device
                    .resources
                    .iter()
                    .map(|resource| {
                        json!({
                            "name": redact(resource.name.as_str()),
                            "kind": resource.kind,
                            "slots": resource.slots,
                            "held": resource.held,
                            "waiting": resource.waiting,
                            "max_hold_s": resource.max_hold_s,
                        })
                    })
                    .collect();
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let leases: Vec<Value> = device
                    .leases
                    .iter()
                    .map(|lease| {
                        json!({
                            "resource": redact(lease.resource.as_str()),
                            "slot": lease.slot,
                            "expires_at": iso(lease.expires_at as f64),
                            "expires_in_s": (lease.expires_at as f64 - now) as i64,
                            "holder": redact(lease.holder.as_str()),
                            "project": lease.project.as_ref().map(|project| redact(project.as_str())),
                            "issue": lease.issue,
                            "kept": lease.kept,
                        })
                    })
                    .collect();
                json!({
                    "name": redact(device.name.as_str()),
                    "error": device.error.as_ref().map(|error| redact(&format!("{}: {}", error.code, error.message))),
                    "resources": resources,
                    "leases": leases,
                })
            })
            .collect();
        json!({
            "available": document.is_some(),
            "error": meta.as_ref().map_or_else(|| Some("not read yet".to_owned()), |meta| meta.error.clone()),
            "fetched_at": meta.as_ref().and_then(|meta| meta.fetched_at).map(iso),
            "age_s": age(meta.as_ref().and_then(|meta| meta.fetched_at), now),
            "devices": devices,
        })
    }

    /// This host's jobs, from its job files (`crate::job`), joined to what fleet's last `jobs`
    /// read says of each, and fleet's other jobs after them: queued, running and recent, each
    /// with its wait and run. A job file's cancel token is never read into the snapshot. None
    /// while this host has no job file and no jobs command.
    pub fn jobs_view(&self, now: f64) -> Option<Value> {
        let configured = !self.config.fleet_jobs_command.is_empty();
        let dir = self.config.state_dir().join("jobs");
        // A job's id starts `h-<unix>-`, so the names sort by when each was submitted.
        let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        paths.sort_unstable_by(|a, b| b.cmp(a));
        paths.truncate(JOB_FILES_READ);
        let mut files: Vec<Value> = paths
            .iter()
            .filter_map(|path| read_text_limited(path, 1 << 16).ok())
            .filter_map(|text| serde_json::from_str(&text).ok())
            .collect();
        if files.is_empty() && !configured {
            return None;
        }
        let (document, meta) = {
            let results = lock(&self.results);
            (
                results
                    .fleet_jobs
                    .as_ref()
                    .and_then(|slot| slot.data.clone()),
                results.meta(Source::FleetJobs),
            )
        };
        let mut fleet: Vec<(String, Value)> = document
            .iter()
            .flat_map(|document| &document.devices)
            .flat_map(|device| {
                device.jobs.iter().map(move |job| {
                    (
                        device.name.as_str().to_owned(),
                        serde_json::to_value(job).unwrap_or(Value::Null),
                    )
                })
            })
            .collect();
        files.sort_by(|a, b| b["submitted_at"].as_u64().cmp(&a["submitted_at"].as_u64()));
        let mut rows = Vec::new();
        for file in &files {
            let (Some(id), Some(device)) = (file["id"].as_str(), file["device"].as_str()) else {
                continue;
            };
            let device_job = file["job"].as_str().unwrap_or_default();
            let found = fleet
                .iter()
                .position(|(name, info)| name == device && info["job"] == device_job)
                .map(|index| fleet.remove(index).1);
            let collected = dir.join(format!("{id}.recorded")).exists();
            rows.push(job_row(
                id,
                device,
                file,
                found.as_ref(),
                collected,
                true,
                now,
            ));
        }
        for (device, info) in &fleet {
            let id = info["job"].as_str().unwrap_or_default();
            rows.push(job_row(id, device, info, Some(info), false, false, now));
        }
        let mut errors: Vec<String> = document
            .iter()
            .flat_map(|document| &document.devices)
            .filter_map(|device| {
                let error = device.error.as_ref()?;
                Some(redact(&format!(
                    "{}: {}: {}",
                    device.name, error.code, error.message
                )))
            })
            .collect();
        errors.truncate(ERRORS_SHOWN);
        Some(json!({
            "configured": configured,
            "error": if configured { meta.as_ref().map_or_else(|| Some("not read yet".to_owned()), |meta| meta.error.clone()) } else { None },
            "fetched_at": meta.as_ref().and_then(|meta| meta.fetched_at).map(iso),
            "errors": errors,
            "jobs": rows,
        }))
    }
}

/// One job's row: `file` is the job file or fleet's entry, `info` fleet's entry when it has one.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn job_row(
    id: &str,
    device: &str,
    file: &Value,
    info: Option<&Value>,
    collected: bool,
    here: bool,
    now: f64,
) -> Value {
    let empty = Value::Null;
    let info = info.unwrap_or(&empty);
    let time = |key: &str| {
        info[key]
            .as_u64()
            .or_else(|| file[key].as_u64())
            .map(|at| at as f64)
    };
    let (submitted, started, ended) = (time("submitted_at"), time("started_at"), time("ended_at"));
    let phase = info["phase"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| collected.then(|| "ended".to_owned()));
    let record = &info["record"];
    let wait_s = record["wait_s"]
        .as_u64()
        .map(|wait| wait as f64)
        .or_else(|| {
            let until = started.or_else(|| (phase.as_deref() == Some("queued")).then_some(now))?;
            Some(until - submitted?)
        });
    let run_s = record["run_s"]
        .as_u64()
        .map(|run| run as f64)
        .or_else(|| Some(ended.unwrap_or(now) - started?));
    let state = &info["state"];
    let (state_text, exit_code) = match state["kind"].as_str() {
        Some("exited") => (format!("exited {}", state["code"]), state["code"].as_i64()),
        Some("signalled") => (format!("signal {}", state["signal"]), None),
        Some("timed_out") => ("timed out".to_owned(), None),
        Some("failed") => (
            format!("failed: {}", state["message"].as_str().unwrap_or_default()),
            None,
        ),
        Some(kind) => (kind.to_owned(), None),
        None => (String::new(), None),
    };
    let text = |value: &Value| value.as_str().map(redact);
    json!({
        "id": redact(id),
        "device": redact(device),
        "runner": text(&file["runner"]),
        "project": text(&file["holder"]["project"]).or_else(|| text(&info["project"])),
        "issue": file["holder"]["issue"].as_u64().or_else(|| info["issue"].as_u64()),
        "phase": phase,
        "state": redact(&state_text),
        "exit_code": exit_code,
        "submitted_at": submitted.map(iso),
        "ended_at": ended.map(iso),
        "wait_s": wait_s.map(|wait| wait.max(0.0) as i64),
        "run_s": run_s.map(|run| run.max(0.0) as i64),
        "resource": text(&record["resource"]),
        "collected": collected,
        "here": here,
    })
}
