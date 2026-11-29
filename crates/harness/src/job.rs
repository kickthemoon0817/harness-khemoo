//! `harness job`: fixed work a fleet device's runner does on a pushed commit, queued for the tick
//! this runs under, and followed to its result.
//!
//! The holder, class, project and issue come from the tick's own record, as for `harness lease`.
//! Each job submitted gets an id of this host's, `h-<unix>-<16 hex>`, and is recorded in
//! `$HARNESS_STATE/jobs/<id>.json` with what it asked for, the device it went to, the device's id
//! for it and the token that cancels it; `status`, `wait` and `cancel` name only jobs recorded
//! there. While `status` or `wait` finds a job still queued, it moves it to another device that
//! has a matching slot free. A job outlives its tick: its result stays on the device for a later
//! tick to collect, and a job not started by its deadline is dropped.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fleet::job::{JobWant, Outcome};
use fleet::lease::Locality;
use fleet::registry::{Device, Registry};
use fleet_proto::{
    CommitRef, Holder, HolderToken, IdempotencyKey, JobId, JobInfo, JobPhase, LabelMatch, Labels,
    Priority, ResourceKind, Role, RunnerName, SessionState,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::lease::{self, Identity, Lookup};
use crate::records::{self, Of};

const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
/// A job's own exit codes come through `wait` as they are; these mark fleet's outcomes.
const EXIT_TIMED_OUT: u8 = 124;
const EXIT_FLEET_FAILED: u8 = 125;
const EXIT_CANCELLED: u8 = 130;

#[derive(clap::Args)]
#[command(after_help = "\
Reads HARNESS_STATE, GH_REPO and TARGET_REPO from harness.env, else the environment;
PLACE_LOCAL_MARGIN from the environment, else harness.env; and the devices from fleet.toml
($FLEET_CONFIG, else $HARNESS_INSTANCE_DIR/fleet.toml), else this host's fleetd. Every subcommand prints one JSON object. `wait` exits with the job's own code, 128 + a
signal, 124 when it timed out, 130 when it was cancelled and 125 when it failed or fleet did;
`submit`, `status` and `cancel` exit 0, or 1 on a failure and 2 when run under no tick.")]
pub struct Args {
    #[command(subcommand)]
    command: Sub,
}

#[derive(clap::Subcommand)]
enum Sub {
    /// Queue a job: the runner's fixed work on a pushed commit, placed where a matching slot is
    /// free.
    Submit {
        #[arg(long)]
        runner: RunnerName,
        /// One of the runner's parameters; repeatable.
        #[arg(long = "param", value_name = "KEY=VALUE", value_parser = parse_param)]
        params: Vec<(String, String)>,
        /// The commit, in full: 40 or 64 hex digits of a commit the tick has pushed.
        #[arg(long = "ref", value_name = "COMMIT")]
        commit: CommitRef,
        /// Seconds from now: a job not started by then is dropped.
        #[arg(long, value_name = "S", value_parser = clap::value_parser!(u64).range(1..=604_800))]
        deadline: u64,
        /// The kind of resource the runner takes, for placement only: gpu, cpu, docker, build or
        /// quiet.
        #[arg(long, default_value = "gpu")]
        kind: ResourceKind,
        /// A condition on its labels, for placement only; repeatable.
        #[arg(long = "match", value_name = "COND")]
        matches: Vec<LabelMatch>,
    },
    /// Print a job's state and, once it has ended, its record, exit code, log tail and artifacts.
    Status {
        job: JobId,
        /// Write the artifacts into DIR, which must exist; a file already there is an error.
        #[arg(long, value_name = "DIR")]
        artifacts: Option<PathBuf>,
    },
    /// Wait for a job to end, print what `status` prints, and exit with its code.
    Wait {
        job: JobId,
        #[arg(long, value_name = "DIR")]
        artifacts: Option<PathBuf>,
    },
    /// Cancel a job: a queued one leaves its queue, a running one is stopped.
    Cancel { job: JobId },
}

fn parse_param(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .ok_or_else(|| "expected KEY=VALUE".to_owned())
}

pub fn run(args: &Args) -> ExitCode {
    let lookup = lease::config_lookup();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("harness job: {e}");
            return ExitCode::from(EXIT_FAILED);
        }
    };
    ExitCode::from(runtime.block_on(dispatch(&lookup, &args.command)))
}

fn fail(code: u8, message: impl std::fmt::Display) -> u8 {
    eprintln!("harness job: {message}");
    code
}

async fn dispatch(lookup: Lookup<'_>, sub: &Sub) -> u8 {
    match sub {
        Sub::Submit {
            runner,
            params,
            commit,
            deadline,
            kind,
            matches,
        } => {
            let params = match Labels::try_from(
                params
                    .iter()
                    .cloned()
                    .collect::<std::collections::BTreeMap<_, _>>(),
            ) {
                Ok(p) => p,
                Err(e) => return fail(EXIT_USAGE, format!("--param: {e}")),
            };
            let id = match lease::identity(lookup).await {
                Ok(id) => id,
                Err((code, message)) => return fail(code, message),
            };
            submit(
                lookup, id, runner, params, commit, *deadline, *kind, matches,
            )
            .await
        }
        Sub::Status { job, artifacts } => follow(lookup, job, artifacts.as_deref(), false).await,
        Sub::Wait { job, artifacts } => follow(lookup, job, artifacts.as_deref(), true).await,
        Sub::Cancel { job } => cancel(lookup, job).await,
    }
}

/// How often `wait` looks for a free slot elsewhere while its job is queued.
const REPLACE_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// What host state keeps of a job: what it asked for, so it can be placed again, and where it is.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobFile {
    id: JobId,
    device: String,
    job: JobId,
    token: HolderToken,
    runner: RunnerName,
    params: Labels,
    commit: CommitRef,
    deadline: u64,
    holder: Holder,
    priority: Priority,
    key: IdempotencyKey,
    kind: ResourceKind,
    matches: Vec<LabelMatch>,
    /// This host's clock when it was submitted, which bounds the times its device reports.
    submitted_at: u64,
    /// Where a move left the job queued because the cancel there failed: cancelled again each
    /// time the job is looked at, until it goes, so only the copy runs.
    #[serde(default)]
    leftovers: Vec<Leftover>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Leftover {
    device: String,
    job: JobId,
    token: HolderToken,
}

impl JobFile {
    fn want(&self, quiet_hosts_max: Option<usize>) -> JobWant {
        JobWant {
            runner: self.runner.clone(),
            params: self.params.clone(),
            commit: self.commit.clone(),
            deadline: self.deadline,
            holder: self.holder.clone(),
            priority: self.priority,
            key: self.key.clone(),
            kind: self.kind,
            matches: self.matches.clone(),
            quiet_hosts_max,
            // A move goes only where a slot is free, whichever host it is on.
            local: Locality::default(),
        }
    }
}

fn jobs_dir(state: &Path) -> PathBuf {
    state.join("jobs")
}

fn write_file(state: &Path, f: &JobFile) -> std::io::Result<()> {
    let dir = jobs_dir(state);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let tmp = dir.join(format!("{}.json.tmp", f.id));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(f).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, dir.join(format!("{}.json", f.id)))
}

/// Deletes the job files, and their records' markers, untouched for as long as the records are
/// kept: their devices have long forgotten those jobs.
fn prune_files(state: &Path, now: std::time::SystemTime) {
    let keep = std::time::Duration::from_secs(records::KEEP_DAYS * 86_400);
    let Ok(entries) = std::fs::read_dir(jobs_dir(state)) else {
        return;
    };
    for entry in entries.take(65_536).flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > keep));
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn read_file(state: &Path, id: &JobId) -> Option<JobFile> {
    crate::dashboard::files::read_text(&jobs_dir(state).join(format!("{id}.json")))
        .ok()
        .and_then(|t| serde_json::from_str::<JobFile>(&t).ok())
        .filter(|f| &f.id == id)
}

fn quiet_cap(lookup: Lookup<'_>) -> Option<usize> {
    lookup("QUIET_HOSTS_MAX").and_then(|v| v.trim().parse().ok())
}

#[allow(clippy::too_many_arguments)]
async fn submit(
    lookup: Lookup<'_>,
    id: Identity,
    runner: &RunnerName,
    params: Labels,
    commit: &CommitRef,
    deadline_s: u64,
    kind: ResourceKind,
    matches: &[LabelMatch],
) -> u8 {
    // This host's own name for the job: the device's could name any file here.
    let Some(hub_id) =
        lease::random_hex().and_then(|r| format!("h-{}-{r}", records::now()).parse::<JobId>().ok())
    else {
        return fail(EXIT_FAILED, "the OS random source failed");
    };
    let want = JobWant {
        runner: runner.clone(),
        params,
        commit: commit.clone(),
        deadline: records::now() + deadline_s,
        holder: id.holder.clone(),
        priority: id.priority,
        key: id.key,
        kind,
        matches: matches.to_vec(),
        quiet_hosts_max: quiet_cap(lookup),
        local: lease::locality(lookup, &id.state, id.tick.pid),
    };
    prune_files(&id.state, std::time::SystemTime::now());
    let devices: Vec<&Device> = id.registry.devices.iter().collect();
    let submitted = match fleet::job::submit(&devices, id.registry.timeouts, &want).await {
        Ok(s) => s,
        Err(e) => return fail(EXIT_FAILED, format!("{}: {}", e.code, e.message)),
    };
    let file = JobFile {
        id: hub_id,
        device: submitted.device.name.to_string(),
        job: submitted.job.clone(),
        token: submitted.token.clone(),
        runner: want.runner,
        params: want.params,
        commit: want.commit,
        deadline: want.deadline,
        holder: want.holder,
        priority: want.priority,
        key: want.key,
        kind: want.kind,
        matches: want.matches,
        submitted_at: records::now(),
        leftovers: Vec::new(),
    };
    if let Err(e) = write_file(&id.state, &file) {
        let _ = fleet::job::cancel(
            submitted.device,
            id.registry.timeouts,
            &submitted.job,
            &submitted.token,
        )
        .await;
        return fail(EXIT_FAILED, format!("recording the job: {e}"));
    }
    println!(
        "{}",
        json!({"job": file.id, "device": file.device, "runner": file.runner})
    );
    0
}

/// The state directory and the job's file, for a job this state recorded.
fn known(lookup: Lookup<'_>, id: &JobId) -> Result<(PathBuf, JobFile), (u8, String)> {
    let state = lease::state_dir(lookup).ok_or((
        EXIT_USAGE,
        "no state directory: set HARNESS_STATE".to_owned(),
    ))?;
    let file = read_file(&state, id).ok_or((
        EXIT_USAGE,
        format!("{id} is not a job this harness submitted"),
    ))?;
    Ok((state, file))
}

fn device_of<'r>(registry: &'r Registry, file: &JobFile) -> Result<&'r Device, (u8, String)> {
    registry
        .devices
        .iter()
        .find(|d| d.name.as_str() == file.device)
        .ok_or((
            EXIT_FAILED,
            format!("device {} is no longer in the registry", file.device),
        ))
}

/// Moves a job still queued to a device with a matching slot free, and records where it went.
async fn place_again(
    lookup: Lookup<'_>,
    registry: &Registry,
    state: &Path,
    file: &mut JobFile,
) -> Result<(), String> {
    let device = device_of(registry, file).map_err(|(_, m)| m)?;
    let devices: Vec<&Device> = registry.devices.iter().collect();
    let want = file.want(quiet_cap(lookup));
    let moved = fleet::job::replace(
        &devices,
        registry.timeouts,
        device,
        &file.job,
        &file.token,
        &want,
    )
    .await
    .map_err(|e| format!("{}: {}", e.code, e.message))?;
    if let Some(m) = moved {
        eprintln!(
            "harness job: {} moved from {} to {}, where a slot was free",
            file.id, file.device, m.copy.device.name
        );
        let left = Leftover {
            device: std::mem::replace(&mut file.device, m.copy.device.name.to_string()),
            job: std::mem::replace(&mut file.job, m.copy.job),
            token: std::mem::replace(&mut file.token, m.copy.token),
        };
        if !m.original_cancelled {
            file.leftovers.push(left);
        }
        write_file(state, file).map_err(|e| format!("recording the move: {e}"))?;
    }
    Ok(())
}

/// Cancels again what a move left queued, and forgets each once its cancel is answered.
async fn cancel_leftovers(registry: &Registry, state: &Path, file: &mut JobFile) {
    if file.leftovers.is_empty() {
        return;
    }
    let mut kept = Vec::new();
    for left in std::mem::take(&mut file.leftovers) {
        let device = registry
            .devices
            .iter()
            .find(|d| d.name.as_str() == left.device);
        let gone = match device {
            Some(d) => fleet::job::cancel(d, registry.timeouts, &left.job, &left.token)
                .await
                .is_ok(),
            None => true,
        };
        if !gone {
            kept.push(left);
        }
    }
    file.leftovers = kept;
    let _ = write_file(state, file);
}

async fn follow(lookup: Lookup<'_>, id: &JobId, artifacts: Option<&Path>, wait: bool) -> u8 {
    let registry = match lease::registry(lookup) {
        Ok(r) => r,
        Err(e) => return fail(EXIT_USAGE, e),
    };
    let (state, mut file) = match known(lookup, id) {
        Ok(k) => k,
        Err((code, message)) => return fail(code, message),
    };
    prune_files(&state, std::time::SystemTime::now());
    cancel_leftovers(&registry, &state, &mut file).await;
    let timeouts = registry.timeouts;
    let info = loop {
        let device = match device_of(&registry, &file) {
            Ok(d) => d,
            Err((code, message)) => return fail(code, message),
        };
        let info = match fleet::job::status(device, timeouts, &file.job, Role::Lease).await {
            Ok(i) => i,
            Err(e) => return fail(code_for(wait), format!("{}: {}", e.code, e.message)),
        };
        if info.phase != JobPhase::Queued {
            break info;
        }
        if let Err(e) = place_again(lookup, &registry, &state, &mut file).await {
            eprintln!("harness job: placing {id} again: {e}");
        }
        cancel_leftovers(&registry, &state, &mut file).await;
        if !wait {
            let device = match device_of(&registry, &file) {
                Ok(d) => d,
                Err((code, message)) => return fail(code, message),
            };
            let info = fleet::job::status(device, timeouts, &file.job, Role::Lease)
                .await
                .unwrap_or(info);
            println!("{}", document(&file, &info, None));
            return 0;
        }
        tokio::time::sleep(REPLACE_EVERY).await;
    };
    let device = match device_of(&registry, &file) {
        Ok(d) => d,
        Err((code, message)) => return fail(code, message),
    };
    if !wait && info.state.is_none() {
        println!("{}", document(&file, &info, None));
        return 0;
    }
    let outcome = match fleet::job::wait(device, timeouts, &file.job).await {
        Ok(o) => o,
        Err(e) => return fail(code_for(wait), format!("{}: {}", e.code, e.message)),
    };
    let info = fleet::job::status(device, timeouts, &file.job, Role::Lease)
        .await
        .unwrap_or(info);
    record_once(&state, &file, &info, &outcome);
    if let Some(dir) = artifacts
        && let Err(e) = save_artifacts(dir, &outcome)
    {
        return fail(EXIT_FAILED, format!("writing the artifacts: {e}"));
    }
    println!("{}", document(&file, &info, Some(&outcome)));
    if wait {
        exit_code(&outcome.end.state)
    } else {
        0
    }
}

/// Appends a job's end to the records once: the first `status` or `wait` to create its marker
/// writes it, however many look at once. The times its device reports are bounded by this host's
/// own clock since the job was submitted.
fn record_once(state: &Path, file: &JobFile, info: &JobInfo, outcome: &Outcome) {
    let marker = jobs_dir(state).join(format!("{}.recorded", file.id));
    let first = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&marker)
        .is_ok();
    if !first {
        return;
    }
    let now = records::now();
    let elapsed = now.saturating_sub(file.submitted_at);
    let wait_s = outcome.end.record.wait_s.min(elapsed);
    let busy_s = outcome.end.record.run_s.min(elapsed - wait_s);
    records::append(
        state,
        &records::Record {
            // This host's clock: a device's could put the record, and the days kept, anywhere.
            at: now,
            of: Of::Job,
            kind: "job".to_owned(),
            device: Some(file.device.clone()),
            resource: info
                .started_at
                .map(|_| outcome.end.record.resource.to_string()),
            runner: Some(file.runner.to_string()),
            project: file.holder.project.to_string(),
            issue: file.holder.issue,
            wait_s,
            busy_s,
        },
    );
}

fn code_for(wait: bool) -> u8 {
    if wait { EXIT_FLEET_FAILED } else { EXIT_FAILED }
}

/// What `wait` exits with, as `fleet dispatch --wait` does for a session.
fn exit_code(state: &SessionState) -> u8 {
    match state {
        SessionState::Exited { code } => u8::try_from(*code).unwrap_or(EXIT_FAILED),
        SessionState::Signalled { signal } => u8::try_from(128 + signal).unwrap_or(EXIT_FAILED),
        SessionState::TimedOut {} => EXIT_TIMED_OUT,
        SessionState::Cancelled {} => EXIT_CANCELLED,
        SessionState::Running {} | SessionState::Failed { .. } => EXIT_FLEET_FAILED,
    }
}

fn document(file: &JobFile, info: &JobInfo, outcome: Option<&Outcome>) -> serde_json::Value {
    let state = info.state.as_ref().or(outcome.map(|o| &o.end.state));
    json!({
        "job": file.id,
        "device": file.device,
        "device_job": info.job,
        "runner": info.runner,
        "phase": info.phase,
        "state": state,
        "exit_code": match state {
            Some(SessionState::Exited { code }) => Some(*code),
            _ => None,
        },
        "record": info.record,
        "log_tail": outcome.map(|o| o.tail.as_str()),
        "log_cut": outcome.is_some_and(|o| o.cut),
        "artifacts": outcome.map_or_else(Vec::new, |o| o
            .artifacts
            .iter()
            .map(|(name, data)| json!({"name": name, "size_bytes": data.len()}))
            .collect()),
    })
}

/// Writes each artifact into `dir` under its own name, which can never be a path; a file
/// already there, or a symlink in its place, is an error rather than overwritten.
fn save_artifacts(dir: &Path, outcome: &Outcome) -> std::io::Result<()> {
    for (name, data) in &outcome.artifacts {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .open(dir.join(name.as_str()))?;
        file.write_all(data)?;
    }
    Ok(())
}

async fn cancel(lookup: Lookup<'_>, job: &JobId) -> u8 {
    let registry = match lease::registry(lookup) {
        Ok(r) => r,
        Err(e) => return fail(EXIT_USAGE, e),
    };
    let (_, file) = match known(lookup, job) {
        Ok(k) => k,
        Err((code, message)) => return fail(code, message),
    };
    let device = match device_of(&registry, &file) {
        Ok(d) => d,
        Err((code, message)) => return fail(code, message),
    };
    match fleet::job::cancel(device, registry.timeouts, &file.job, &file.token).await {
        Ok(()) => {
            println!(
                "{}",
                json!({"device": file.device, "job": job, "cancelled": true})
            );
            0
        }
        Err(e) => fail(EXIT_FAILED, format!("{}: {}", e.code, e.message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_jobs_end_is_recorded_once_and_its_device_cannot_inflate_it() {
        let state = std::env::temp_dir().join(format!("harness-job-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        std::fs::create_dir_all(jobs_dir(&state)).unwrap();
        let now = records::now();
        let file = JobFile {
            id: "h-1-00".parse().unwrap(),
            device: "dev-a".into(),
            job: "j-1-00".parse().unwrap(),
            token: "0".repeat(32).parse().unwrap(),
            runner: "arm".parse().unwrap(),
            params: Labels::default(),
            commit: "a".repeat(40).parse().unwrap(),
            deadline: now + 60,
            holder: Holder {
                boot_id: "b".parse().unwrap(),
                pid: 1,
                start_ticks: 1,
                project: "repo".parse().unwrap(),
                issue: Some(42),
            },
            priority: Priority::Work,
            key: "k".parse().unwrap(),
            kind: ResourceKind::Gpu,
            matches: Vec::new(),
            submitted_at: now - 100,
            leftovers: Vec::new(),
        };
        let outcome = Outcome {
            tail: String::new(),
            cut: false,
            artifacts: Vec::new(),
            end: fleet_proto::JobEnd {
                state: SessionState::Exited { code: 0 },
                record: fleet_proto::JobRecord {
                    wait_s: 60,
                    run_s: u64::MAX,
                    resource: "gpu0".parse().unwrap(),
                    slot: 0,
                },
            },
        };
        let info = JobInfo {
            job: file.job.clone(),
            runner: file.runner.clone(),
            phase: JobPhase::Ended,
            holder: "0123456789abcdef".parse().unwrap(),
            project: None,
            issue: None,
            submitted_at: 0,
            started_at: Some(1),
            ended_at: Some(u64::MAX),
            state: Some(SessionState::Exited { code: 0 }),
            record: None,
        };
        record_once(&state, &file, &info, &outcome);
        record_once(&state, &file, &info, &outcome);
        let days = records::read(&state, records::now(), 1);
        let jobs: Vec<&records::Record> = days[0].1.iter().filter(|r| r.of == Of::Job).collect();
        assert_eq!(jobs.len(), 1, "recorded once");
        assert_eq!(jobs[0].wait_s, 60);
        assert!(
            jobs[0].busy_s <= 40,
            "no longer than this host saw: {}",
            jobs[0].busy_s
        );
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[tokio::test]
    async fn an_original_a_move_could_not_cancel_is_cancelled_again_until_it_goes() {
        let state = std::env::temp_dir().join(format!("harness-left-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let timeouts = fleet::registry::Timeouts {
            connect: std::time::Duration::from_secs(1),
            request: std::time::Duration::from_secs(1),
            stream_idle: std::time::Duration::from_secs(60),
        };
        let registry = Registry {
            path: state.join("fleet.toml"),
            timeouts,
            devices: vec![Device {
                name: "dev-down".parse().unwrap(),
                auto: true,
                transport: fleet::registry::Transport::Local {
                    socket: state.join("nothing.sock"),
                },
            }],
        };
        let left = |device: &str| Leftover {
            device: device.into(),
            job: "j-1-00".parse().unwrap(),
            token: "0".repeat(32).parse().unwrap(),
        };
        let mut file = JobFile {
            id: "h-1-00".parse().unwrap(),
            device: "dev-a".into(),
            job: "j-2-00".parse().unwrap(),
            token: "0".repeat(32).parse().unwrap(),
            runner: "arm".parse().unwrap(),
            params: Labels::default(),
            commit: "a".repeat(40).parse().unwrap(),
            deadline: 0,
            holder: Holder {
                boot_id: "b".parse().unwrap(),
                pid: 1,
                start_ticks: 1,
                project: "repo".parse().unwrap(),
                issue: None,
            },
            priority: Priority::Work,
            key: "k".parse().unwrap(),
            kind: ResourceKind::Gpu,
            matches: Vec::new(),
            submitted_at: 0,
            leftovers: vec![left("dev-gone"), left("dev-down")],
        };
        cancel_leftovers(&registry, &state, &mut file).await;
        // A device no longer in the registry has nothing left to cancel; one that did not answer
        // is asked again next time.
        let kept: Vec<&str> = file.leftovers.iter().map(|l| l.device.as_str()).collect();
        assert_eq!(kept, ["dev-down"]);
        assert_eq!(read_file(&state, &file.id).unwrap().leftovers.len(), 1);
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn job_files_past_the_records_days_are_pruned() {
        let state = std::env::temp_dir().join(format!("harness-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        std::fs::create_dir_all(jobs_dir(&state)).unwrap();
        for name in ["h-1-00.json", "h-1-00.recorded", "h-2-00.json"] {
            std::fs::write(jobs_dir(&state).join(name), "{}").unwrap();
        }
        let old = std::time::SystemTime::now()
            - std::time::Duration::from_secs((records::KEEP_DAYS + 1) * 86_400);
        for name in ["h-1-00.json", "h-1-00.recorded"] {
            std::fs::File::options()
                .write(true)
                .open(jobs_dir(&state).join(name))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        prune_files(&state, std::time::SystemTime::now());
        let left: Vec<String> = std::fs::read_dir(jobs_dir(&state))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["h-2-00.json"]);
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn wait_exit_codes_tell_fleets_outcomes_from_the_jobs() {
        assert_eq!(exit_code(&SessionState::Exited { code: 3 }), 3);
        assert_eq!(exit_code(&SessionState::Signalled { signal: 9 }), 137);
        assert_eq!(exit_code(&SessionState::TimedOut {}), 124);
        assert_eq!(exit_code(&SessionState::Cancelled {}), 130);
        assert_eq!(
            exit_code(&SessionState::Failed {
                message: "x".into()
            }),
            125
        );
    }
}
