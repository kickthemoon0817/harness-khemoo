//! Jobs: fixed work a runner does in a checkout of the job's commit, under a lease fleetd takes
//! on one of its own resources for it.
//!
//! A job waits in the lease queue with the ticks' acquires, in the same order, so a free slot
//! takes the next job across issues and projects. Once granted it fetches the runner's allowed
//! refs into a bare repository of its own, with hooks off and only the repository's own protocol
//! allowed, checks its commit out once an allowed tip reaches it, and runs the runner's argv
//! there, started through fleetd's gate, in the dispatch sandbox with the resource's
//! `grant_env`. Every change of a job is written to `<state_dir>/jobs/<id>/job.json` before it
//! is reported.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use fleet_proto::{
    AcquireSpec, Artifact, ArtifactName, CommitRef, ErrorCode, Grant, Holder, HolderHash,
    HolderToken, IdempotencyKey, JobEnd, JobId, JobInfo, JobPhase, JobRecord, JobSpec, Labels,
    LeaseId, MAX_FRAME_LEN, Priority, ResourceName, Response, ResponseBody, RunnerName,
    SessionState, WaitSecs, WireError,
};
use serde::{Deserialize, Serialize};
use tokio::process::{Child, Command};
use tokio::sync::{Notify, mpsc, watch};

use crate::config::{Config, Runner};
use crate::dispatch::{self, LogHandle, LogWriter};
use crate::leases::{Acquired, Leases, Wait, random_hex, write_durably};
use crate::logs::{self, Start};
use crate::os::{self, Tree};
use crate::{ensure_private_dir, unix_now};

const JOB_FILE: &str = "job.json";
const LOG_FILE: &str = "output.log";
const ARTIFACTS: &str = "artifacts";
/// A job record is a few KiB; anything larger is not one fleetd wrote.
const MAX_JOB_FILE: u64 = 1024 * 1024;
/// The most ended jobs kept, beyond which the oldest are deleted before their retention runs out.
const MAX_RETAINED: usize = 1024;
/// The most jobs one `jobs` reply lists.
const MAX_LISTED: usize = 256;
/// The most of a git command's output the job's log keeps.
const GIT_OUTPUT: usize = 8 * 1024;
const RESTARTED: &str = "fleetd restarted while the job ran";

/// fleetd's jobs, queued, running and ended.
pub struct Jobs {
    cfg: Arc<Config>,
    leases: Arc<Leases>,
    root: PathBuf,
    hash_key: std::collections::hash_map::RandomState,
    table: Mutex<HashMap<JobId, Entry>>,
    /// Held across a submit, which takes the leases' lock and syncs without the table's.
    submitting: Mutex<()>,
}

struct Entry {
    rec: Rec,
    dir: PathBuf,
    /// Bumped on every log write and state change; `job_wait` streams wait on it.
    progress: Arc<watch::Sender<u64>>,
    /// Told when the job is cancelled.
    stop: Arc<Notify>,
    cancelled: bool,
}

/// What `job.json` keeps of a job.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rec {
    job: JobId,
    runner: RunnerName,
    commit: CommitRef,
    params: Labels,
    holder: Holder,
    hash: HolderHash,
    priority: Priority,
    client: String,
    key: IdempotencyKey,
    token: HolderToken,
    deadline: u64,
    submitted_at: u64,
    started_at: Option<u64>,
    ended_at: Option<u64>,
    state: Option<SessionState>,
    record: Option<JobRecord>,
    /// The job's lease while it runs, so a restart can give it back.
    lease: Option<(LeaseId, HolderToken)>,
    /// The runner's process group and its leader's start time where `/proc` gives one, so a
    /// restart can stop it.
    group: Option<(u32, Option<u64>)>,
    /// The boot that start time counts from.
    boot: Option<String>,
}

impl Rec {
    fn phase(&self) -> JobPhase {
        match (&self.state, self.started_at) {
            (Some(_), _) => JobPhase::Ended,
            (None, Some(_)) => JobPhase::Running,
            (None, None) => JobPhase::Queued,
        }
    }
}

/// How a running job was stopped, when it did not end on its own.
#[derive(Clone, Copy)]
enum Stopped {
    Cancelled,
    TimedOut,
    LeaseLost,
}

fn err(code: ErrorCode, message: impl Into<String>) -> WireError {
    WireError::new(code, message)
}

impl Jobs {
    /// Loads the jobs recorded under `state_dir`. A job recorded as queued or running cannot be
    /// taken up again, and becomes `failed`; [`Jobs::recover`] then stops what it left. Without
    /// `[runners]` nothing is read or written.
    pub fn open(cfg: Arc<Config>, leases: Arc<Leases>) -> io::Result<Arc<Self>> {
        let root = cfg.state_dir.join("jobs");
        let jobs = Arc::new(Self {
            root,
            hash_key: std::collections::hash_map::RandomState::new(),
            table: Mutex::new(HashMap::new()),
            submitting: Mutex::new(()),
            leases,
            cfg,
        });
        if jobs.cfg.runners.is_empty() {
            return Ok(jobs);
        }
        ensure_private_dir(&jobs.root)?;
        let now = unix_now();
        let mut table = HashMap::new();
        for dirent in std::fs::read_dir(&jobs.root)? {
            let dir = dirent?.path();
            let Some(id) = dir
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.parse::<JobId>().ok())
            else {
                continue;
            };
            let mut rec = match read_rec(&dir) {
                Ok(r) if r.job == id => r,
                _ => {
                    tracing::warn!(dir = %dir.display(), "skipping an unreadable job record");
                    continue;
                }
            };
            // Its runner, if it left one, is looked at by `recover` once fleetd serves; until then
            // the job keeps its lease, its slot and its checkout.
            if rec.state.is_none() {
                rec.state = Some(SessionState::Failed {
                    message: RESTARTED.to_owned(),
                });
                rec.ended_at = Some(now);
                write_rec(&dir, &rec);
            }
            table.insert(
                id,
                Entry {
                    rec,
                    dir,
                    progress: Arc::new(watch::channel(0).0),
                    stop: Arc::new(Notify::new()),
                    cancelled: false,
                },
            );
        }
        *jobs.table() = table;
        Ok(jobs)
    }

    /// Stops, at once for every job, the runners a restart found recorded, where each is
    /// confirmed still a job's ([`stop_stale_group`]); gives back the lease and removes the
    /// checkout of each that is gone; and removes the checkouts and repositories of jobs that
    /// hold nothing. A runner that may still run keeps its lease and its checkout, and
    /// is looked at again by the next start. It blocks, so it runs off the async workers, once
    /// fleetd serves.
    pub fn recover(&self) {
        let left: Vec<(JobId, u32, Option<u64>, Option<String>)> = self
            .table()
            .values()
            .filter(|e| e.rec.state.is_some())
            .filter_map(|e| {
                let (pgid, start) = e.rec.group?;
                Some((e.rec.job.clone(), pgid, start, e.rec.boot.clone()))
            })
            .collect();
        let grace = self.cfg.kill_grace;
        let gone: Vec<bool> = std::thread::scope(|scope| {
            let stops: Vec<_> = left
                .iter()
                .map(|(job, pgid, start, boot)| {
                    scope
                        .spawn(move || stop_stale_group(job, *pgid, *start, boot.as_deref(), grace))
                })
                .collect();
            stops
                .into_iter()
                .map(|t| t.join().unwrap_or(false))
                .collect()
        });
        // Ended with nothing left running but a lease, or a checkout a restart cut short.
        let ended: Vec<JobId> = self
            .table()
            .values()
            .filter(|e| e.rec.state.is_some() && e.rec.group.is_none())
            .filter(|e| {
                e.rec.lease.is_some()
                    || self
                        .cfg
                        .runner(&e.rec.runner)
                        .is_some_and(|r| checkout_dir(r, &e.rec.job).exists())
            })
            .map(|e| e.rec.job.clone())
            .collect();
        for ((job, ..), gone) in left.iter().zip(gone) {
            if gone {
                self.settle(job);
            }
        }
        for job in ended {
            self.settle(&job);
        }
        for runner in &self.cfg.runners {
            self.tidy_runner(runner);
        }
        // Only now: a record past its retention whose runner may still run is kept, with it.
        self.prune(crate::unix_now());
    }

    /// Gives back an ended job's lease and removes its checkout, once nothing of it runs.
    fn settle(&self, job: &JobId) {
        let parts = {
            let mut table = self.table();
            table.get_mut(job).map(|e| {
                let lease = e.rec.lease.take();
                e.rec.group = None;
                (lease, e.rec.runner.clone(), e.dir.clone(), e.rec.clone())
            })
        };
        let Some((lease, runner, dir, rec)) = parts else {
            return;
        };
        if let Some((lease, token)) = lease {
            let _ = self.leases.release(&lease, &token, Instant::now());
        }
        if let Some(runner) = self.cfg.runner(&runner) {
            let _ = std::fs::remove_dir_all(dir.join(REPO));
            let _ = std::fs::remove_dir_all(checkout_dir(runner, job));
        }
        write_rec(&dir, &rec);
    }

    /// Removes the checkouts and repositories under a runner's directory of jobs that hold
    /// nothing, such as those a restart cut short.
    fn tidy_runner(&self, runner: &Runner) {
        let base = runner.workdir_root.join(runner.name.as_str());
        let Ok(entries) = std::fs::read_dir(&base) else {
            return;
        };
        for entry in entries.take(4096).flatten() {
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .map(|n| n.strip_suffix(".git").unwrap_or(n))
                .and_then(|n| n.parse::<JobId>().ok())
            else {
                continue;
            };
            let busy = self
                .table()
                .get(&id)
                .is_some_and(|e| e.rec.state.is_none() || e.rec.group.is_some());
            if !busy {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    /// Whether this fleetd runs jobs: it has runners.
    pub fn enabled(&self) -> bool {
        !self.cfg.runners.is_empty()
    }

    fn table(&self) -> MutexGuard<'_, HashMap<JobId, Entry>> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues a job, or names the one its key already queued for the same client, holder and
    /// runner. It takes the leases' lock, which can be held across a sync to disk, so it runs
    /// off the async workers.
    pub fn submit(
        self: &Arc<Self>,
        spec: JobSpec,
        client: &str,
    ) -> Result<(JobId, HolderToken), WireError> {
        let runner = self
            .cfg
            .runner(&spec.runner)
            .ok_or_else(|| err(ErrorCode::NotFound, "no such runner"))?;
        runner.check_params(&spec.params)?;
        let now = unix_now();
        if spec.deadline <= now {
            return Err(err(ErrorCode::BadRequest, "the deadline has passed"));
        }
        let max_deadline = self.cfg.jobs.max_deadline.as_secs();
        if spec.deadline > now.saturating_add(max_deadline) {
            return Err(err(
                ErrorCode::BadRequest,
                format!("the deadline is past jobs.max_deadline_s ({max_deadline}) from now"),
            ));
        }
        // One submit at a time, so the checks below hold until its job is in the table, which is
        // not locked across the lease's sync to disk.
        let _serial = self
            .submitting
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let table = self.table();
        if let Some(e) = table.values().find(|e| e.rec.key == spec.key) {
            // A key alone must not hand out another request's token.
            if e.rec.client != client
                || e.rec.holder.tick() != spec.holder.tick()
                || e.rec.runner != spec.runner
            {
                return Err(err(
                    ErrorCode::Forbidden,
                    "the key names a job of another request",
                ));
            }
            return Ok((e.rec.job.clone(), e.rec.token.clone()));
        }
        let open = table
            .values()
            .filter(|e| e.rec.runner == spec.runner && e.rec.state.is_none())
            .count();
        if open >= runner.max_queued {
            return Err(err(
                ErrorCode::Busy,
                format!(
                    "the runner has max_queued ({}) jobs queued or running",
                    runner.max_queued
                ),
            ));
        }
        let limits = &self.cfg.jobs;
        let tick = spec.holder.tick();
        let open = table.values().filter(|e| e.rec.state.is_none());
        let (of_client, of_holder) = open.fold((0, 0), |(c, h), e| {
            (
                c + usize::from(e.rec.client == client),
                h + usize::from(e.rec.holder.tick() == tick),
            )
        });
        if of_client >= limits.max_per_client {
            return Err(err(
                ErrorCode::Forbidden,
                format!(
                    "the client has jobs.max_per_client ({}) jobs queued or running",
                    limits.max_per_client
                ),
            ));
        }
        if of_holder >= limits.max_per_holder {
            return Err(err(
                ErrorCode::Forbidden,
                format!(
                    "the holder has jobs.max_per_holder ({}) jobs queued or running",
                    limits.max_per_holder
                ),
            ));
        }
        drop(table);
        let minted = |what: &str| err(ErrorCode::Internal, format!("could not mint a {what}"));
        let id: JobId = random_hex(8)
            .and_then(|r| format!("j-{now}-{r}").parse().ok())
            .ok_or_else(|| minted("job id"))?;
        let token: HolderToken = random_hex(16)
            .and_then(|t| t.parse().ok())
            .ok_or_else(|| minted("token"))?;
        let mut h = self.hash_key.build_hasher();
        h.write(spec.holder.tick().as_bytes());
        let hash: HolderHash = format!("{:016x}", h.finish())
            .parse()
            .map_err(|_| minted("holder hash"))?;
        let acquire = AcquireSpec {
            kind: runner.kind,
            matches: runner.matches.clone(),
            holder: spec.holder.clone(),
            priority: spec.priority,
            key: id.as_str().parse().map_err(|_| minted("lease key"))?,
            wait_s: WaitSecs::default(),
        };
        let dir = self.root.join(id.as_str());
        let made = os::private_dir(&mut std::fs::DirBuilder::new())
            .create(&dir)
            .and_then(|()| {
                os::private_dir(&mut std::fs::DirBuilder::new()).create(dir.join(ARTIFACTS))
            })
            .and_then(|()| create_log(&dir).map(drop));
        if let Err(e) = made {
            tracing::error!(error = %e, "could not create a job directory");
            let _ = std::fs::remove_dir_all(&dir);
            return Err(err(
                ErrorCode::Internal,
                "could not create the job directory",
            ));
        }
        let rec = Rec {
            job: id.clone(),
            runner: spec.runner,
            commit: spec.commit,
            params: spec.params,
            holder: spec.holder,
            hash,
            priority: spec.priority,
            client: client.to_owned(),
            key: spec.key,
            token: token.clone(),
            deadline: spec.deadline,
            submitted_at: now,
            started_at: None,
            ended_at: None,
            state: None,
            record: None,
            lease: None,
            group: None,
            boot: None,
        };
        // In the queue before the answer, so its place counts from its submission.
        let acquired = match self
            .leases
            .acquire_job(acquire, &rec.key, client, Instant::now())
        {
            Ok(a) => a,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(e);
            }
        };
        write_rec(&dir, &rec);
        let stop = Arc::new(Notify::new());
        self.table().insert(
            id.clone(),
            Entry {
                rec,
                dir,
                progress: Arc::new(watch::channel(0).0),
                stop: Arc::clone(&stop),
                cancelled: false,
            },
        );
        tracing::info!(job = %id, runner = %runner.name, client, "job queued");
        let this = Arc::clone(self);
        let job = id.clone();
        tokio::runtime::Handle::current().spawn(async move {
            this.run(job, acquired, stop).await;
        });
        Ok((id, token))
    }

    /// A job as `job_status` shows it; `full` adds its project and issue.
    pub fn info(&self, id: &JobId, full: bool) -> Option<JobInfo> {
        self.table().get(id).map(|e| info_of(&e.rec, full))
    }

    /// Every job, newest first, as many as fit one frame and at most [`MAX_LISTED`].
    pub fn list(&self, full: bool) -> Vec<JobInfo> {
        let mut all: Vec<JobInfo> = self
            .table()
            .values()
            .map(|e| info_of(&e.rec, full))
            .collect();
        all.sort_by(|a, b| b.submitted_at.cmp(&a.submitted_at).then(b.job.cmp(&a.job)));
        let mut used = json_len(&Response {
            id: u64::MAX,
            body: ResponseBody::Jobs { jobs: Vec::new() },
        });
        let mut keep = 0;
        for job in all.iter().take(MAX_LISTED) {
            let len = json_len(job).saturating_add(1);
            if used.saturating_add(len) > MAX_FRAME_LEN {
                break;
            }
            used += len;
            keep += 1;
        }
        all.truncate(keep);
        all
    }

    /// Cancels a job with its token: a queued one leaves the queue, a running one's group gets
    /// SIGTERM, and an ended one is left as it is.
    pub fn cancel(&self, id: &JobId, token: &HolderToken) -> Result<(), WireError> {
        let mut table = self.table();
        let Some(e) = table
            .get_mut(id)
            .filter(|e| same(e.rec.token.as_str(), token.as_str()))
        else {
            return Err(err(ErrorCode::NotFound, "no such job"));
        };
        if e.rec.state.is_none() && !e.cancelled {
            e.cancelled = true;
            e.stop.notify_one();
        }
        Ok(())
    }

    /// The runners of the jobs whose lease keys are `keys`, for the records.
    pub fn runners_of(&self, keys: &[IdempotencyKey]) -> Vec<RunnerName> {
        let table = self.table();
        let mut out: Vec<RunnerName> = keys
            .iter()
            .filter_map(|k| k.as_str().parse::<JobId>().ok())
            .filter_map(|id| table.get(&id).map(|e| e.rec.runner.clone()))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Streams a job's output from its start as `event` frames, following it while it is
    /// queued or runs, then its artifacts, then `job_end`.
    pub async fn wait(self: &Arc<Self>, id: JobId, tx: mpsc::Sender<ResponseBody>) {
        let result = self.stream(&id, &tx).await;
        if let Err(e) = result {
            let _ = tx.send(ResponseBody::Error(e)).await;
        }
    }

    async fn stream(
        self: &Arc<Self>,
        id: &JobId,
        tx: &mpsc::Sender<ResponseBody>,
    ) -> Result<(), WireError> {
        let gone = || err(ErrorCode::NotFound, "no such job");
        let handle = {
            let table = self.table();
            let e = table.get(id).ok_or_else(gone)?;
            LogHandle {
                path: e.dir.join(LOG_FILE),
                progress: e.progress.subscribe(),
            }
        };
        // A queued job streams as running: its log is followed until it has ended.
        let state_of = || {
            self.table()
                .get(id)
                .map(|e| e.rec.state.clone().unwrap_or(SessionState::Running {}))
        };
        logs::stream(handle, state_of, Start::Beginning, true, tx).await?;
        let (rec, dir) = {
            let table = self.table();
            let e = table.get(id).ok_or_else(gone)?;
            (e.rec.clone(), e.dir.clone())
        };
        let runner = self.cfg.runner(&rec.runner);
        let (max_n, max_bytes) = runner.map_or((0, 0), |r| (r.max_artifacts, r.artifact_max_bytes));
        let found = tokio::task::spawn_blocking(move || {
            read_artifacts(&dir.join(ARTIFACTS), max_n, max_bytes)
        })
        .await
        .unwrap_or_default();
        for (name, data) in found {
            let artifact = Artifact {
                name,
                size_bytes: data.len() as u64,
                data: base64(&data),
            };
            send(tx, ResponseBody::Artifact(artifact)).await?;
        }
        let state = rec.state.clone().unwrap_or(SessionState::Failed {
            message: "the job was deleted".to_owned(),
        });
        let record = rec.record.clone().unwrap_or_else(|| JobRecord {
            wait_s: rec
                .ended_at
                .unwrap_or_else(unix_now)
                .saturating_sub(rec.submitted_at),
            run_s: 0,
            resource: self.first_resource(runner),
            slot: 0,
        });
        send(tx, ResponseBody::JobEnd(JobEnd { state, record })).await
    }

    /// The resource a job that never started reports: the first its runner could have had.
    fn first_resource(&self, runner: Option<&Runner>) -> ResourceName {
        runner
            .and_then(|r| {
                self.cfg.resources.iter().find(|res| {
                    res.kind == r.kind
                        && r.matches
                            .iter()
                            .all(|m| m.accepts(res.labels.get(m.key.as_str()).map(String::as_str)))
                })
            })
            .or_else(|| self.cfg.resources.first())
            .map_or_else(
                || "none".parse().unwrap_or_else(|_| unreachable!()),
                |r| r.name.clone(),
            )
    }

    /// Deletes ended jobs past `session_retention_s`, and the oldest beyond [`MAX_RETAINED`].
    pub fn prune(&self, now: u64) {
        let retention = self.cfg.session_retention.as_secs();
        let doomed: Vec<(PathBuf, Option<PathBuf>)> = {
            let mut table = self.table();
            let mut ended: Vec<(u64, JobId)> = table
                .iter()
                .filter(|(_, e)| e.rec.group.is_none())
                .filter_map(|(id, e)| e.rec.ended_at.map(|t| (t, id.clone())))
                .collect();
            ended.sort_unstable_by(|a, b| b.cmp(a));
            ended
                .into_iter()
                .enumerate()
                .filter(|(i, (at, _))| *i >= MAX_RETAINED || at.saturating_add(retention) <= now)
                .filter_map(|(_, (_, id))| table.remove(&id))
                .map(|e| {
                    // A checkout kept for a runner that might have run on goes with its job.
                    let checkout = self
                        .cfg
                        .runner(&e.rec.runner)
                        .map(|r| checkout_dir(r, &e.rec.job));
                    (e.dir, checkout)
                })
                .collect()
        };
        for (dir, checkout) in doomed {
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                tracing::warn!(dir = %dir.display(), error = %e, "could not delete a job");
            }
            if let Some(c) = checkout {
                let _ = std::fs::remove_dir_all(c);
            }
        }
    }

    /// Changes a job's record, writes it, and wakes its streams; `false` if it was not written.
    /// The write syncs, so it runs off the async workers.
    async fn update(
        self: &Arc<Self>,
        id: &JobId,
        f: impl FnOnce(&mut Rec) + Send + 'static,
    ) -> bool {
        let this = Arc::clone(self);
        let id = id.clone();
        tokio::task::spawn_blocking(move || {
            // Written off the table's lock, which `info`, `list` and `cancel` take on the async
            // workers; a job's own task is the only one that changes it, one change at a time.
            let (rec, dir, progress) = {
                let mut table = this.table();
                let Some(e) = table.get_mut(&id) else {
                    return false;
                };
                f(&mut e.rec);
                (e.rec.clone(), e.dir.clone(), Arc::clone(&e.progress))
            };
            let written = write_rec(&dir, &rec);
            progress.send_modify(|g| *g = g.wrapping_add(1));
            written
        })
        .await
        .unwrap_or(false)
    }

    fn entry_parts(&self, id: &JobId) -> Option<(Rec, PathBuf, Arc<watch::Sender<u64>>)> {
        self.table()
            .get(id)
            .map(|e| (e.rec.clone(), e.dir.clone(), Arc::clone(&e.progress)))
    }

    async fn end(self: &Arc<Self>, id: &JobId, state: SessionState) {
        tracing::info!(job = %id, state = ?state, "job ended");
        let now = unix_now();
        self.update(id, move |r| {
            if let (Some(rec), Some(started)) = (r.record.as_mut(), r.started_at) {
                rec.run_s = now.saturating_sub(started);
            }
            r.state = Some(state);
            r.ended_at = Some(now);
            r.lease = None;
            r.group = None;
        })
        .await;
        let this = Arc::clone(self);
        let _ = tokio::task::spawn_blocking(move || this.prune(now)).await;
    }

    /// The job's life: its wait for a slot, its checkout, its run, and its end.
    async fn run(self: Arc<Self>, id: JobId, acquired: Acquired, stop: Arc<Notify>) {
        let Some((rec, dir, progress)) = self.entry_parts(&id) else {
            return;
        };
        let Some(runner) = self.cfg.runner(&rec.runner).cloned() else {
            return;
        };
        let grant = match acquired {
            Acquired::Granted(g) | Acquired::Again(g) => g,
            Acquired::Waiting(wait) => match self.await_grant(wait, &rec, &stop).await {
                Ok(g) => g,
                Err(state) => return self.end(&id, state).await,
            },
        };
        let started = unix_now();
        let resource = grant.resource.clone();
        let slot = grant.slot;
        let (lease_id, lease_token, on) =
            (grant.lease.clone(), grant.token.clone(), resource.clone());
        self.update(&id, move |r| {
            r.started_at = Some(started);
            r.lease = Some((lease_id, lease_token));
            r.record = Some(JobRecord {
                wait_s: started.saturating_sub(r.submitted_at),
                run_s: 0,
                resource: on,
                slot,
            });
        })
        .await;
        tracing::info!(job = %id, resource = %resource, slot, "job started");
        let lost = Arc::new(Notify::new());
        let renewer = tokio::spawn(renew(
            Arc::clone(&self.leases),
            grant.clone(),
            Arc::clone(&lost),
        ));
        let state = self
            .work(&id, &rec, &runner, &grant, &dir, progress, &stop, &lost)
            .await;
        renewer.abort();
        let leases = Arc::clone(&self.leases);
        let (lease, token) = (grant.lease.clone(), grant.token.clone());
        let _ = tokio::task::spawn_blocking(move || leases.release(&lease, &token, Instant::now()))
            .await;
        self.end(&id, state).await;
    }

    /// Waits in the queue until a slot is granted, the deadline passes, or the job is
    /// cancelled. The leases turn a quiet runner's wait away at its `quiet_wait_s`.
    async fn await_grant(
        &self,
        mut wait: Wait,
        rec: &Rec,
        stop: &Notify,
    ) -> Result<Grant, SessionState> {
        let left = Duration::from_secs(rec.deadline.saturating_sub(unix_now()));
        let why = tokio::select! {
            got = wait.granted() => {
                return got.map_err(|e| SessionState::Failed { message: e.message });
            }
            () = tokio::time::sleep(left) => "not started by its deadline",
            () = stop.notified() => "",
        };
        // A grant made in the same instant is the job's.
        let late = tokio::task::spawn_blocking(move || wait.give_up())
            .await
            .ok()
            .flatten();
        match late {
            Some(Ok(g)) if !why.is_empty() => Ok(g),
            Some(Ok(g)) => {
                let leases = Arc::clone(&self.leases);
                let _ = tokio::task::spawn_blocking(move || {
                    leases.release(&g.lease, &g.token, Instant::now())
                })
                .await;
                Err(SessionState::Cancelled {})
            }
            _ if why.is_empty() => Err(SessionState::Cancelled {}),
            _ => Err(SessionState::Failed {
                message: why.to_owned(),
            }),
        }
    }

    /// Checks the commit out and runs the runner there, within its timeout, until it ends, is
    /// cancelled or loses its lease; then collects nothing but leaves the artifacts in place and
    /// removes the checkout.
    #[allow(clippy::too_many_arguments)]
    async fn work(
        self: &Arc<Self>,
        id: &JobId,
        rec: &Rec,
        runner: &Runner,
        grant: &Grant,
        dir: &Path,
        progress: Arc<watch::Sender<u64>>,
        stop: &Notify,
        lost: &Notify,
    ) -> SessionState {
        let deadline = tokio::time::Instant::now() + runner.timeout;
        let log = match open_log(dir) {
            Ok(f) => f,
            Err(e) => {
                return SessionState::Failed {
                    message: format!("could not open the job log: {e}"),
                };
            }
        };
        let mut log = LogWriter::new(log, runner.log_max_bytes, progress);
        let checkout = checkout_dir(runner, id);
        let prepared = tokio::select! {
            r = self.prepare(runner, &rec.commit, dir, &checkout, &mut log) => r,
            () = tokio::time::sleep_until(deadline) => Err(Stopped::TimedOut.into()),
            () = stop.notified() => Err(Stopped::Cancelled.into()),
            () = lost.notified() => Err(Stopped::LeaseLost.into()),
        };
        let state = match prepared {
            Ok(()) => {
                self.execute(
                    id, rec, runner, grant, dir, &checkout, log, deadline, stop, lost,
                )
                .await
            }
            Err(e) => e.state(),
        };
        self.remove_checkout(id, dir, &checkout).await;
        state
    }

    /// Checks the commit out, detached, at `checkout`, from a bare repository made for this job
    /// alone in its directory under fleetd's state, outside every `workdir_root`, once a tip of
    /// one of the runner's `allow_refs`, fetched into that same repository, reaches it. Nothing a
    /// job before it could write is consulted: no clone it shared, nor any ref, graft, graph,
    /// alternate or config in one, nor a repository git would discover from a directory a job
    /// can write, since every command names its repository.
    async fn prepare(
        &self,
        runner: &Runner,
        commit: &CommitRef,
        dir: &Path,
        checkout: &Path,
        log: &mut LogWriter,
    ) -> Result<(), Prep> {
        let base = runner.workdir_root.join(runner.name.as_str());
        ensure_private_dir(&base)
            .map_err(|e| Prep::Failed(format!("the runner's directory: {e}")))?;
        let repo = dir.join(REPO);
        if repo.exists() {
            let _ = std::fs::remove_dir_all(&repo);
        }
        let git_dir = format!("--git-dir={}", repo.display());
        let git = Git {
            runner,
            hooks: no_hooks(dir),
            gate: &self.cfg.gate,
        };
        git.run(dir, &["init", "-q", "--bare", "--", REPO], log)
            .await?;
        let mut fetch = vec![
            git_dir.clone(),
            "fetch".to_owned(),
            "-q".to_owned(),
            "--no-tags".to_owned(),
            "--no-recurse-submodules".to_owned(),
            "--".to_owned(),
            runner.repo.clone(),
        ];
        fetch.extend(
            runner
                .allow_refs
                .iter()
                .map(|r| format!("+{r}:refs/allowed/{}", r.trim_start_matches("refs/"))),
        );
        let fetch: Vec<&str> = fetch.iter().map(String::as_str).collect();
        git.run(dir, &fetch, log).await?;
        // The tips and the objects come from the one fetch: a pull request's head or an object the
        // server merely holds is no branch a trusted tick pushed.
        let contains = format!("--contains={commit}");
        let reached = git
            .output(
                dir,
                &[
                    &git_dir,
                    "for-each-ref",
                    "--count=1",
                    &contains,
                    "--format=%(refname)",
                    "refs/allowed/",
                ],
            )
            .await
            .is_some_and(|found| !found.trim().is_empty());
        if !reached {
            return Err(Prep::Failed(
                "the commit is reachable from no tip of the runner's allow_refs".into(),
            ));
        }
        let path = checkout.to_string_lossy().into_owned();
        git.run(
            dir,
            &[
                &git_dir,
                "worktree",
                "add",
                "-q",
                "--detach",
                "--",
                &path,
                commit.as_str(),
            ],
            log,
        )
        .await?;
        if runner.submodules {
            let work = format!("--work-tree={path}");
            let linked = format!("--git-dir={}", checkout.join(".git").display());
            git.run(
                checkout,
                &[
                    &linked,
                    &work,
                    "submodule",
                    "update",
                    "-q",
                    "--init",
                    "--recursive",
                ],
                log,
            )
            .await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        self: &Arc<Self>,
        id: &JobId,
        rec: &Rec,
        runner: &Runner,
        grant: &Grant,
        dir: &Path,
        checkout: &Path,
        log: LogWriter,
        deadline: tokio::time::Instant,
        stop: &Notify,
        lost: &Notify,
    ) -> SessionState {
        let argv = runner.render(&rec.params, checkout, rec.commit.as_str());
        #[cfg(windows)]
        if crate::config::is_batch(&runner.exe)
            && !argv.iter().all(|a| crate::config::batch_safe(a))
        {
            return SessionState::Failed {
                message: "the runner runs a batch file through cmd.exe, and its arguments hold a \
                          character cmd.exe would read as its own"
                    .to_owned(),
            };
        }
        // Started through the gate, which runs it only once its group is recorded.
        let mut cmd = Command::new(&self.cfg.gate);
        cmd.arg(GATE_FLAG).arg("--").arg(&runner.exe).args(&argv);
        Tree::prepare(&mut cmd)
            .current_dir(checkout)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        sandbox_env(&mut cmd, runner);
        cmd.envs(&grant.env)
            .env("FLEET_JOB", id.as_str())
            .env("FLEET_JOB_ARTIFACTS", dir.join(ARTIFACTS))
            .env("FLEET_RUNNER", runner.name.as_str());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return SessionState::Failed {
                    message: format!("could not start the runner: {e}"),
                };
            }
        };
        let tree = match Tree::of(&child) {
            Ok(Some(tree)) => tree,
            Ok(None) => return dispatch::exit_state(child.wait().await),
            Err(e) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return SessionState::Failed {
                    message: format!("could not hold the runner's processes: {e}"),
                };
            }
        };
        let leader = tree.leader();
        if !dispatch::started_in_roots(leader, std::slice::from_ref(&runner.workdir_root)) {
            tree.kill();
            let _ = child.wait().await;
            return SessionState::Failed {
                message: "the runner started outside its workdir_root".to_owned(),
            };
        }
        dispatch::apply_rlimits(leader, runner.rlimit_nofile);
        let start = os::start_ticks(leader);
        // Without a record of its group a restart could not stop the runner, and would free its
        // slot under it.
        let boot = os::boot_id(&self.cfg.state_dir);
        if !self
            .update(id, move |r| {
                r.group = Some((leader, start));
                r.boot = boot;
            })
            .await
        {
            tree.kill();
            let _ = child.wait().await;
            return SessionState::Failed {
                message: "could not record the runner's process group".to_owned(),
            };
        }
        // Without /proc there is no start time, and the slot is kept while any group of that id
        // runs: holding it too long is bounded, and signals nothing.
        let leases = Arc::clone(&self.leases);
        let (lease, token) = (grant.lease.clone(), grant.token.clone());
        let _ = tokio::task::spawn_blocking(move || {
            leases.set_job_group(&lease, &token, leader, start.unwrap_or(0), Instant::now())
        })
        .await;
        if let Some(mut gate) = child.stdin.take() {
            use tokio::io::AsyncWriteExt as _;
            let _ = gate.write_all(GATE_GO).await;
        }
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let mut drain = tokio::spawn(dispatch::drain(stdout, stderr, log));
        let kill_grace = self.cfg.kill_grace;
        let stopped = tokio::select! {
            status = child.wait() => {
                if tree.alive() {
                    let _ = tree.term();
                    dispatch::clear_group(&tree, tokio::time::Instant::now() + kill_grace).await;
                }
                Err(status)
            }
            () = tokio::time::sleep_until(deadline) => Ok(Stopped::TimedOut),
            () = stop.notified() => Ok(Stopped::Cancelled),
            () = lost.notified() => Ok(Stopped::LeaseLost),
        };
        let state = match stopped {
            Err(status) => dispatch::exit_state(status),
            Ok(why) => {
                let _ = tree.term();
                let reaped = tokio::time::Instant::now() + kill_grace;
                if tokio::time::timeout_at(reaped, child.wait()).await.is_ok() {
                    dispatch::clear_group(&tree, reaped).await;
                } else {
                    tree.kill();
                    let _ = child.wait().await;
                }
                Prep::Stopped(why).state()
            }
        };
        if tokio::time::timeout(kill_grace, &mut drain).await.is_err() {
            drain.abort();
        }
        state
    }

    /// Removes a job's checkout and the repository it came from, best effort.
    async fn remove_checkout(&self, id: &JobId, dir: &Path, checkout: &Path) {
        for dir in [checkout.to_path_buf(), dir.join(REPO)] {
            let gone = tokio::task::spawn_blocking(move || {
                if dir.exists() {
                    std::fs::remove_dir_all(&dir)
                } else {
                    Ok(())
                }
            })
            .await;
            if let Ok(Err(e)) = gone {
                tracing::warn!(job = %id, error = %e, "could not remove the job's checkout");
            }
        }
    }
}

/// Why a checkout did not happen, or a run was stopped.
enum Prep {
    Failed(String),
    Stopped(Stopped),
}

impl From<Stopped> for Prep {
    fn from(s: Stopped) -> Self {
        Self::Stopped(s)
    }
}

impl Prep {
    fn state(self) -> SessionState {
        match self {
            Self::Failed(message) => SessionState::Failed { message },
            Self::Stopped(Stopped::Cancelled) => SessionState::Cancelled {},
            Self::Stopped(Stopped::TimedOut) => SessionState::TimedOut {},
            Self::Stopped(Stopped::LeaseLost) => SessionState::Failed {
                message: "the job's lease was lost".to_owned(),
            },
        }
    }
}

/// Renews the job's lease every quarter of its TTL; tells `lost` once a renewal is refused.
async fn renew(leases: Arc<Leases>, grant: Grant, lost: Arc<Notify>) {
    let every = Duration::from_secs(u64::from(grant.ttl_s.max(4)) / 4);
    loop {
        tokio::time::sleep(every).await;
        let leases = Arc::clone(&leases);
        let (lease, token) = (grant.lease.clone(), grant.token.clone());
        let renewed =
            tokio::task::spawn_blocking(move || leases.renew(&lease, &token, None, Instant::now()))
                .await;
        if !matches!(renewed, Ok(Ok(_))) {
            tracing::warn!(lease = %grant.lease, "a job's lease was not renewed; stopping it");
            lost.notify_one();
            return;
        }
    }
}

/// The environment a runner's child and its git commands start from: `HOME` and `PATH`, the
/// runner's `env_allow` from fleetd's own, then its static `env`.
fn sandbox_env(cmd: &mut Command, runner: &Runner) {
    for name in os::BASE_ENV
        .iter()
        .copied()
        .chain(runner.env_allow.iter().map(String::as_str))
    {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd.envs(&runner.env);
    #[cfg(windows)]
    os::no_search_in_cwd(cmd);
}

/// The empty file git reads in place of the global config and the grafts.
#[cfg(unix)]
const NULL_FILE: &str = "/dev/null";
#[cfg(windows)]
const NULL_FILE: &str = "NUL";

/// Where git looks for hooks: nowhere. On Unix `/dev/null`, which holds nothing; on Windows git
/// reads `/dev/null` as a path on the current drive, which any user may create, so there it is a
/// directory fleetd never makes, in the job's own private one.
fn no_hooks(dir: &Path) -> String {
    #[cfg(unix)]
    {
        let _ = dir;
        "/dev/null".to_owned()
    }
    #[cfg(windows)]
    {
        dir.join("no-hooks").display().to_string()
    }
}

/// The settings every git command of a job runs with, so neither the repository's content nor
/// the commit it names can run anything: no hooks, no fsmonitor, no submodule recursion unless
/// the runner asks for it, and the repository's own protocol only.
fn git_config(runner: &Runner, hooks: &str) -> Vec<String> {
    let mut c = vec![
        format!("core.hooksPath={hooks}"),
        "core.fsmonitor=false".to_owned(),
        "protocol.allow=never".to_owned(),
        format!("protocol.{}.allow=always", runner.protocol),
        "fetch.recurseSubmodules=false".to_owned(),
        "submodule.recurse=false".to_owned(),
        "advice.detachedHead=false".to_owned(),
        "advice.graftFileDeprecated=false".to_owned(),
        // No derived index stands in for the objects themselves when reachability is checked.
        "core.commitGraph=false".to_owned(),
        "core.multiPackIndex=false".to_owned(),
        "fetch.writeCommitGraph=false".to_owned(),
        "fetch.fsckObjects=true".to_owned(),
        // Nothing runs on past the command: no automatic gc or maintenance detaches.
        "gc.auto=0".to_owned(),
        "maintenance.auto=false".to_owned(),
        // A commit's attributes could otherwise send LFS to fetch from where it names.
        "filter.lfs.smudge=".to_owned(),
        "filter.lfs.process=".to_owned(),
        "filter.lfs.required=false".to_owned(),
    ];
    if runner.submodules {
        c.retain(|s| !s.starts_with("submodule.recurse") && !s.starts_with("fetch.recurse"));
    }
    c.into_iter().flat_map(|s| ["-c".to_owned(), s]).collect()
}

/// How one job's git commands run: the runner's git with fleetd's settings, its hooks nowhere,
/// each in a tree of its own.
struct Git<'a> {
    runner: &'a Runner,
    hooks: String,
    gate: &'a Path,
}

impl Git<'_> {
    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        // On Windows git starts through the gate, so its helpers (a remote helper, ssh,
        // index-pack) start inside its Job Object.
        #[cfg(unix)]
        let mut cmd = {
            let _ = self.gate;
            let mut cmd = Command::new(&self.runner.git);
            cmd.stdin(Stdio::null());
            cmd
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut cmd = Command::new(self.gate);
            cmd.arg(GATE_FLAG)
                .arg("--")
                .arg(&self.runner.git)
                .stdin(Stdio::piped());
            cmd
        };
        cmd.args(git_config(self.runner, &self.hooks)).args(args);
        Tree::prepare(&mut cmd)
            .current_dir(cwd)
            .env_clear()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        sandbox_env(&mut cmd, self.runner);
        // Every command names its repository; none is found by looking up from a directory a job
        // could write.
        cmd.env("GIT_CEILING_DIRECTORIES", cwd);
        // Neither the system's nor the user's git config applies: a filter or a hook defined there
        // could be set off by what a commit holds.
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PROTOCOL_FROM_USER", "0")
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .env("GIT_CONFIG_GLOBAL", NULL_FILE)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            // Replace refs and grafts could make a stranger's commit look reachable from an allowed
            // ref, or check out other content than the commit named.
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_GRAFT_FILE", NULL_FILE);
        cmd
    }

    /// Starts a git command in its tree; one whose tree cannot be held does not run.
    #[cfg_attr(unix, allow(clippy::unused_async))]
    async fn spawn(&self, cwd: &Path, args: &[&str]) -> io::Result<(Child, GroupGuard)> {
        let mut child = self.command(cwd, args).spawn()?;
        let tree = match Tree::of(&child) {
            Ok(Some(tree)) => tree,
            Ok(None) => return Err(io::Error::other("git exited before it could be held")),
            Err(e) => {
                let _ = child.start_kill();
                return Err(e);
            }
        };
        #[cfg(windows)]
        {
            use tokio::io::AsyncWriteExt as _;
            let mut gate = child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("git's gate has no stdin"))?;
            gate.write_all(GATE_GO).await?;
        }
        Ok((child, GroupGuard(Some(tree))))
    }

    /// What a git command printed on stdout, at most [`GIT_OUTPUT`] of it, or `None` if it failed.
    async fn output(&self, cwd: &Path, args: &[&str]) -> Option<String> {
        let (mut child, _guard) = self.spawn(cwd, args).await.ok()?;
        let (out, _, status) = tokio::join!(
            tail_of(child.stdout.take()),
            tail_of(child.stderr.take()),
            child.wait()
        );
        status
            .is_ok_and(|s| s.success())
            .then(|| String::from_utf8_lossy(&out).into_owned())
    }

    /// Runs one git command of a job, the end of its output going to the job's log. Never through
    /// a shell: the commit and the paths are whole arguments.
    async fn run(&self, cwd: &Path, args: &[&str], log: &mut LogWriter) -> Result<(), Prep> {
        let (mut child, _guard) = self
            .spawn(cwd, args)
            .await
            .map_err(|e| Prep::Failed(format!("could not run git: {e}")))?;
        let (out, err, status) = tokio::join!(
            tail_of(child.stdout.take()),
            tail_of(child.stderr.take()),
            child.wait()
        );
        let mut said = out;
        said.extend_from_slice(&err);
        log.write(&said).await;
        if status.is_ok_and(|s| s.success()) {
            Ok(())
        } else {
            let line = format!("[fleetd: git {} failed]\n", args[0]);
            log.write(line.as_bytes()).await;
            Err(Prep::Failed(format!("git {} failed", args[0])))
        }
    }
}

/// The bare repository a job's checkout comes from, in the job's directory under fleetd's state.
const REPO: &str = "repo.git";

/// The flag that runs fleetd as a runner's gate ([`run_gate`]).
pub const GATE_FLAG: &str = "--exec-gated";
/// The gate of a dispatched agent on Windows, which leaves the agent fleetd's stdin, the prompt.
#[cfg(windows)]
pub const GATE_STDIN_FLAG: &str = "--exec-gated-stdin";
/// What fleetd writes to a gate once its runner's group is recorded.
pub(crate) const GATE_GO: &[u8] = b"go\n";

/// `fleetd --exec-gated -- EXE ARG...`: waits for fleetd to write `go` on stdin, once the
/// runner's process group, which this process leads, is recorded; then becomes EXE with stdin
/// from `/dev/null`. Anything else, fleetd dying first among them, exits without running it, so
/// no runner ever runs unrecorded. Windows cannot become another program, so there the gate
/// runs EXE as its child, which its Job Object then holds too, and exits with its code;
/// `keep_stdin` (`--exec-gated-stdin`) leaves EXE the rest of stdin, a dispatch's prompt.
pub fn run_gate(args: &[std::ffi::OsString], keep_stdin: bool) -> std::process::ExitCode {
    use std::io::Read as _;
    let Some((exe, rest)) = args.split_first() else {
        return std::process::ExitCode::from(2);
    };
    // On Windows the word is read through a handle of its own, unbuffered: std's buffered stdin
    // would take the start of the prompt behind it, which is the agent's.
    #[cfg(unix)]
    let input = std::io::stdin();
    #[cfg(windows)]
    let Ok(input) = std::os::windows::io::AsHandle::as_handle(&std::io::stdin())
        .try_clone_to_owned()
        .map(std::fs::File::from)
    else {
        return std::process::ExitCode::from(125);
    };
    let mut got = Vec::new();
    let _ = input.take(GATE_GO.len() as u64).read_to_end(&mut got);
    if got != GATE_GO {
        return std::process::ExitCode::from(125);
    }
    let stdin = if keep_stdin {
        Stdio::inherit()
    } else {
        Stdio::null()
    };
    #[cfg(unix)]
    let e = {
        use std::os::unix::process::CommandExt as _;
        std::process::Command::new(exe)
            .args(rest)
            .stdin(stdin)
            .exec()
    };
    #[cfg(windows)]
    let e = match std::process::Command::new(exe)
        .args(rest)
        .stdin(stdin)
        .status()
    {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => e,
    };
    eprintln!("fleetd: could not start the runner: {e}");
    std::process::ExitCode::from(126)
}

/// Kills a git command's whole process group when dropped, as a cancel or a timeout drops it:
/// git's helpers (a remote helper, ssh, index-pack) run in its group, not as its children only.
struct GroupGuard(Option<Tree>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(tree) = &self.0 {
            tree.kill();
        }
    }
}

/// The last [`GIT_OUTPUT`] bytes `r` gives, the rest read and dropped.
async fn tail_of(r: Option<impl tokio::io::AsyncRead + Unpin>) -> Vec<u8> {
    use tokio::io::AsyncReadExt as _;
    let Some(mut r) = r else { return Vec::new() };
    let mut keep = Vec::new();
    let mut buf = vec![0u8; 8192];
    while let Ok(n) = r.read(&mut buf).await {
        if n == 0 {
            break;
        }
        keep.extend_from_slice(&buf[..n]);
        if keep.len() > GIT_OUTPUT {
            keep.drain(..keep.len() - GIT_OUTPUT);
        }
    }
    keep
}

/// Where a job's checkout lives: beside the runner's clone, named by the job's id.
fn checkout_dir(runner: &Runner, id: &JobId) -> PathBuf {
    runner
        .workdir_root
        .join(runner.name.as_str())
        .join(id.as_str())
}

fn info_of(r: &Rec, full: bool) -> JobInfo {
    JobInfo {
        job: r.job.clone(),
        runner: r.runner.clone(),
        phase: r.phase(),
        holder: r.hash.clone(),
        project: full.then(|| r.holder.project.clone()),
        issue: if full { r.holder.issue } else { None },
        submitted_at: r.submitted_at,
        started_at: r.started_at,
        ended_at: r.ended_at,
        state: r.state.clone(),
        record: r.record.clone(),
    }
}

/// A job's artifacts: the regular files directly in `dir` whose names are artifact names, in
/// name order, at most `max_n` of them and each at most `max_bytes`. Each is opened without
/// following a symlink, so a job cannot make fleetd read a file outside its directory.
#[cfg(unix)]
fn read_artifacts(dir: &Path, max_n: usize, max_bytes: u64) -> Vec<(ArtifactName, Vec<u8>)> {
    use rustix::fs::{Mode, OFlags};
    // The directory itself is opened without following a symlink, and every file through it.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let Ok(dirfd) = rustix::fs::open(dir, flags | OFlags::DIRECTORY, Mode::empty()) else {
        return Vec::new();
    };
    let Ok(listing) = rustix::fs::Dir::read_from(&dirfd) else {
        return Vec::new();
    };
    let mut names: Vec<ArtifactName> = listing
        .take(4096)
        .flatten()
        .filter_map(|e| e.file_name().to_str().ok()?.parse().ok())
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if out.len() >= max_n {
            break;
        }
        let opened = rustix::fs::openat(
            &dirfd,
            name.as_str(),
            flags | OFlags::NONBLOCK,
            Mode::empty(),
        );
        let Ok(file) = opened.map(std::fs::File::from) else {
            continue;
        };
        let Ok(meta) = file.metadata() else { continue };
        if !meta.is_file() || meta.len() > max_bytes {
            continue;
        }
        let mut data = Vec::new();
        if file.take(max_bytes + 1).read_to_end(&mut data).is_ok() && data.len() as u64 <= max_bytes
        {
            out.push((name, data));
        }
    }
    out
}

/// As on Unix, except that Windows opens no file relative to an open directory: the directory is
/// refused when it is a link, and then each file opened by its path without following a link.
#[cfg(windows)]
fn read_artifacts(dir: &Path, max_n: usize, max_bytes: u64) -> Vec<(ArtifactName, Vec<u8>)> {
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let Ok(listing) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<ArtifactName> = listing
        .take(4096)
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if out.len() >= max_n {
            break;
        }
        let opened = os::open_nofollow(
            std::fs::OpenOptions::new().read(true),
            &dir.join(name.as_str()),
        );
        let Ok(file) = opened else { continue };
        let Ok(meta) = file.metadata() else { continue };
        if !meta.is_file() || meta.len() > max_bytes {
            continue;
        }
        let mut data = Vec::new();
        if file.take(max_bytes + 1).read_to_end(&mut data).is_ok() && data.len() as u64 <= max_bytes
        {
            out.push((name, data));
        }
    }
    out
}

/// Standard base64 with padding.
fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Whether a group a restart found recorded is still the job's runner's: recorded with a start
/// time on this boot, and either its leader runs with that start time or the leader is gone, in
/// which case the id cannot have been reused while a member lives. Without `/proc` nothing
/// confirms it, and nothing is signalled.
#[cfg(unix)]
fn still_the_runners(
    start: Option<u64>,
    recorded_boot: Option<&str>,
    boot: Option<&str>,
    leader_start: Option<u64>,
) -> bool {
    let (Some(start), Some(recorded), Some(boot)) = (start, recorded_boot, boot) else {
        return false;
    };
    recorded == boot && leader_start.is_none_or(|found| found == start)
}

/// Whether process `pid` was started for job `job`: `FLEET_JOB=<job>` in its environment, which
/// its gate set; `None` where `/proc` does not say.
#[cfg(unix)]
fn started_for(pid: u32, job: &JobId) -> Option<bool> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let want = format!("FLEET_JOB={job}");
    Some(environ.split(|&b| b == 0).any(|v| v == want.as_bytes()))
}

/// Stops what a restart found of a job's runner, once [`still_the_runners`] confirms the group
/// is its: TERM, then KILL after `grace`. `true` once no group of that id is left, or the one
/// left is confirmed another's; `false` while one that may be the runner's still runs.
#[cfg(unix)]
fn stop_stale_group(
    job: &JobId,
    pgid: u32,
    start: Option<u64>,
    recorded_boot: Option<&str>,
    grace: Duration,
) -> bool {
    use rustix::process::{Pid, Signal};
    let Some(pid) = i32::try_from(pgid).ok().and_then(Pid::from_raw) else {
        return true;
    };
    let group_alive = |pid| {
        !matches!(
            rustix::process::test_kill_process_group(pid),
            Err(rustix::io::Errno::SRCH)
        )
    };
    if !group_alive(pid) {
        return true;
    }
    let boot = os::proc_boot_id();
    let leader = os::start_ticks(pgid);
    let same_boot = boot.is_some() && recorded_boot == boot.as_deref();
    // The leader's environment, where `/proc` shows it, must name the job too: a pid reused on
    // this boot by another process of fleetd's user can have the start time of none of them.
    let named = started_for(pgid, job);
    let confirmed =
        named != Some(false) && still_the_runners(start, recorded_boot, boot.as_deref(), leader);
    if !confirmed {
        // On this boot, a leader at another start time is a reused id, and the runner's group is
        // gone. One at the recorded start time whose environment no longer names the job, as
        // after an `env -i`, may still be the runner: it keeps its slot, unsignalled.
        let reused = same_boot && leader.is_some() && start != leader;
        if !reused {
            tracing::warn!(
                pgid,
                "a job's runner group cannot be confirmed after the restart; it is not signalled and keeps its slot"
            );
        }
        return reused;
    }
    for signal in [Signal::TERM, Signal::KILL] {
        if !group_alive(pid) {
            return true;
        }
        let _ = rustix::process::kill_process_group(pid, signal);
        let until = Instant::now() + grace;
        while Instant::now() < until && group_alive(pid) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    !group_alive(pid)
}

/// What a restart found of a job's runner on Windows needs no signal: its Job Object closed with
/// the fleetd that started it, which ended every process in it, and the runner never ran outside
/// one, since its gate waits for that. `true` once its leader, by its id and creation time, has
/// gone, which it is given `grace` to do; one without a recorded start time cannot be looked for.
#[cfg(windows)]
fn stop_stale_group(
    job: &JobId,
    pgid: u32,
    start: Option<u64>,
    recorded_boot: Option<&str>,
    grace: Duration,
) -> bool {
    let _ = (job, recorded_boot);
    let runs = || start.is_some_and(|s| fleet_win::identity::alive(pgid, s));
    let until = Instant::now() + grace;
    while runs() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    !runs()
}

fn create_log(dir: &Path) -> io::Result<std::fs::File> {
    os::private(std::fs::OpenOptions::new().append(true).create_new(true)).open(dir.join(LOG_FILE))
}

fn open_log(dir: &Path) -> io::Result<tokio::fs::File> {
    let file = os::open_nofollow(
        std::fs::OpenOptions::new().append(true),
        &dir.join(LOG_FILE),
    )?;
    Ok(tokio::fs::File::from_std(file))
}

fn read_rec(dir: &Path) -> io::Result<Rec> {
    let file = os::open_nofollow(std::fs::OpenOptions::new().read(true), &dir.join(JOB_FILE))?;
    if !file.metadata()?.is_file() || !os::owned_by_me(&file)? {
        return Err(io::Error::other("not fleetd's job record"));
    }
    let mut buf = Vec::new();
    file.take(MAX_JOB_FILE + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_JOB_FILE {
        return Err(io::Error::other("job record too large"));
    }
    serde_json::from_slice(&buf).map_err(io::Error::other)
}

fn write_rec(dir: &Path, rec: &Rec) -> bool {
    let written = serde_json::to_vec(rec)
        .map_err(io::Error::other)
        .and_then(|bytes| write_durably(&dir.join(JOB_FILE), &bytes));
    if let Err(e) = &written {
        tracing::warn!(job = %rec.job, error = %e, "could not write the job record");
    }
    written.is_ok()
}

async fn send(tx: &mpsc::Sender<ResponseBody>, body: ResponseBody) -> Result<(), WireError> {
    tx.send(body)
        .await
        .map_err(|_| err(ErrorCode::Internal, "the client left"))
}

/// The serialized size; a value that cannot be serialized never fits.
fn json_len<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |v| v.len())
}

/// Compares in time independent of where the strings differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process leading a group of its own, with `env` its environment.
    #[cfg(target_os = "linux")]
    fn leader(env: &[(&str, &str)]) -> (std::process::Child, u32, u64) {
        use std::os::unix::process::CommandExt as _;
        let child = std::process::Command::new("sleep")
            .arg("30")
            .env_clear()
            .envs(env.iter().copied())
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        std::thread::sleep(Duration::from_millis(100));
        let start = os::start_ticks(pid).unwrap();
        (child, pid, start)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_restart_signals_only_a_group_whose_environment_still_names_its_job() {
        let job: JobId = "j-1-0000000000000000".parse().unwrap();
        let boot = os::proc_boot_id();
        let grace = Duration::from_secs(1);
        let alive = |pid: u32| {
            let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
            !matches!(
                rustix::process::test_kill_process_group(pid),
                Err(rustix::io::Errno::SRCH)
            )
        };
        // Its environment lost the job, as after `env -i`: kept, unsignalled, not taken for gone.
        let (mut lost, pid, start) = leader(&[]);
        assert!(!stop_stale_group(
            &job,
            pid,
            Some(start),
            boot.as_deref(),
            grace
        ));
        assert!(alive(pid));
        // Another start time on this boot: a reused id, gone as far as the job is concerned.
        assert!(stop_stale_group(
            &job,
            pid,
            Some(start + 1),
            boot.as_deref(),
            grace
        ));
        assert!(alive(pid));
        let _ = lost.kill();
        let _ = lost.wait();
        // The runner itself is stopped. Reaped as it dies, as a restarted fleetd's init reaps it,
        // or it would linger as this test's zombie.
        let (mut runner, pid, start) = leader(&[("FLEET_JOB", job.as_str())]);
        let reaper = std::thread::spawn(move || runner.wait());
        assert!(stop_stale_group(
            &job,
            pid,
            Some(start),
            boot.as_deref(),
            grace
        ));
        let _ = reaper.join();
        assert!(!alive(pid));
    }

    #[cfg(unix)]
    #[test]
    fn only_a_group_confirmed_as_the_runners_is_signalled() {
        let b = Some("boot-a");
        assert!(still_the_runners(Some(7), b, b, Some(7)));
        // The leader is gone; its id is not reused while a member lives.
        assert!(still_the_runners(Some(7), b, b, None));
        assert!(!still_the_runners(Some(7), b, b, Some(8)), "a reused pid");
        assert!(
            !still_the_runners(Some(7), Some("boot-b"), b, Some(7)),
            "another boot"
        );
        assert!(!still_the_runners(None, b, b, Some(7)), "no start time");
        assert!(
            !still_the_runners(Some(7), None, b, Some(7)),
            "no recorded boot"
        );
        assert!(
            !still_the_runners(Some(7), b, None, Some(7)),
            "no /proc now"
        );
    }

    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xff, 0xfe]), "//4=");
    }

    #[cfg(unix)]
    #[test]
    fn artifacts_are_regular_files_named_as_artifacts_and_within_limits() {
        let dir = std::env::temp_dir().join(format!("fleetd-art-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("b.json"), b"{}").unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.join("big.bin"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.join(".hidden"), b"x").unwrap();
        std::os::unix::fs::symlink("/etc/hosts", dir.join("link.txt")).unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        let got: Vec<String> = read_artifacts(&dir, 16, 10)
            .into_iter()
            .map(|(n, _)| n.into_string())
            .collect();
        assert_eq!(got, ["a.txt", "b.json"]);
        assert_eq!(read_artifacts(&dir, 1, 10).len(), 1);
        // A job that swaps its artifact directory for a symlink gets nothing read through it.
        let link = dir.with_extension("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(read_artifacts(&link, 16, 10).is_empty());
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
