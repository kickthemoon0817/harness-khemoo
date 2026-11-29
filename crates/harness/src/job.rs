//! `harness job`: fixed work a fleet device's runner does on a pushed commit, queued for the tick
//! this runs under, and followed to its result.
//!
//! The holder, class, project and issue come from the tick's own record, as for `harness lease`.
//! Each job submitted is recorded in `$HARNESS_STATE/jobs/<job>.json` with the device it went to
//! and the token that cancels it; `status`, `wait` and `cancel` name only jobs recorded there.
//! A job outlives its tick: its result stays on the device for a later tick to collect, and a
//! job not started by its deadline is dropped.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fleet::job::{JobWant, Outcome};
use fleet::registry::{Device, Registry};
use fleet_proto::{
    CommitRef, HolderToken, JobId, JobInfo, LabelMatch, Labels, ResourceKind, Role, RunnerName,
    SessionState,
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
Reads HARNESS_STATE, GH_REPO and TARGET_REPO from harness.env, else the environment, and the
devices from fleet.toml ($FLEET_CONFIG, else $HARNESS_INSTANCE_DIR/fleet.toml), else this host's
fleetd. Every subcommand prints one JSON object. `wait` exits with the job's own code, 128 + a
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
            submit(id, runner, params, commit, *deadline, *kind, matches).await
        }
        Sub::Status { job, artifacts } => follow(lookup, job, artifacts.as_deref(), false).await,
        Sub::Wait { job, artifacts } => follow(lookup, job, artifacts.as_deref(), true).await,
        Sub::Cancel { job } => cancel(lookup, job).await,
    }
}

/// What host state keeps of a job.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobFile {
    device: String,
    job: JobId,
    token: HolderToken,
    runner: RunnerName,
    project: String,
    issue: Option<u64>,
    /// Whether its end is in the records already.
    recorded: bool,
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
    let tmp = dir.join(format!("{}.json.tmp", f.job));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(f).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, dir.join(format!("{}.json", f.job)))
}

fn read_file(state: &Path, job: &JobId) -> Option<JobFile> {
    crate::dashboard::files::read_text(&jobs_dir(state).join(format!("{job}.json")))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

async fn submit(
    id: Identity,
    runner: &RunnerName,
    params: Labels,
    commit: &CommitRef,
    deadline_s: u64,
    kind: ResourceKind,
    matches: &[LabelMatch],
) -> u8 {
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
    };
    let devices: Vec<&Device> = id.registry.devices.iter().collect();
    let submitted = match fleet::job::submit(&devices, id.registry.timeouts, &want).await {
        Ok(s) => s,
        Err(e) => return fail(EXIT_FAILED, format!("{}: {}", e.code, e.message)),
    };
    let file = JobFile {
        device: submitted.device.name.to_string(),
        job: submitted.job.clone(),
        token: submitted.token.clone(),
        runner: runner.clone(),
        project: id.holder.project.to_string(),
        issue: id.issue,
        recorded: false,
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
        json!({"device": file.device, "job": file.job, "runner": file.runner})
    );
    0
}

/// The state directory, the registry, and the job's file and device, for a job this state
/// recorded.
fn known<'r>(
    lookup: Lookup<'_>,
    registry: &'r Registry,
    job: &JobId,
) -> Result<(PathBuf, JobFile, &'r Device), (u8, String)> {
    let state = lease::state_dir(lookup).ok_or((
        EXIT_USAGE,
        "no state directory: set HARNESS_STATE".to_owned(),
    ))?;
    let file = read_file(&state, job).ok_or((
        EXIT_USAGE,
        format!("{job} is not a job this harness submitted"),
    ))?;
    let device = registry
        .devices
        .iter()
        .find(|d| d.name.as_str() == file.device)
        .ok_or((
            EXIT_FAILED,
            format!("device {} is no longer in the registry", file.device),
        ))?;
    Ok((state, file, device))
}

async fn follow(lookup: Lookup<'_>, job: &JobId, artifacts: Option<&Path>, wait: bool) -> u8 {
    let registry = match lease::registry(lookup) {
        Ok(r) => r,
        Err(e) => return fail(EXIT_USAGE, e),
    };
    let (state, mut file, device) = match known(lookup, &registry, job) {
        Ok(k) => k,
        Err((code, message)) => return fail(code, message),
    };
    let timeouts = registry.timeouts;
    let info = match fleet::job::status(device, timeouts, job, Role::Monitor).await {
        Ok(i) => i,
        Err(e) => return fail(code_for(wait), format!("{}: {}", e.code, e.message)),
    };
    if !wait && info.state.is_none() {
        println!("{}", document(&file, &info, None));
        return 0;
    }
    let outcome = match fleet::job::wait(device, timeouts, job).await {
        Ok(o) => o,
        Err(e) => return fail(code_for(wait), format!("{}: {}", e.code, e.message)),
    };
    // Its start is known from its status once it has ended.
    let info = fleet::job::status(device, timeouts, job, Role::Monitor)
        .await
        .unwrap_or(info);
    if !file.recorded {
        records::append(
            &state,
            &records::Record {
                // This host's clock: a device's could put the record, and the days it keeps,
                // anywhere.
                at: records::now(),
                of: Of::Job,
                kind: "job".to_owned(),
                device: Some(file.device.clone()),
                resource: info
                    .started_at
                    .map(|_| outcome.end.record.resource.to_string()),
                runner: Some(file.runner.to_string()),
                project: file.project.clone(),
                issue: file.issue,
                wait_s: outcome.end.record.wait_s,
                busy_s: outcome.end.record.run_s,
            },
        );
        file.recorded = true;
        let _ = write_file(&state, &file);
    }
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
        "device": file.device,
        "job": info.job,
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
    let (_, file, device) = match known(lookup, &registry, job) {
        Ok(k) => k,
        Err((code, message)) => return fail(code, message),
    };
    match fleet::job::cancel(device, registry.timeouts, job, &file.token).await {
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
