//! Revision 2: jobs, fixed work a device's runners do under a lease, and the records a device
//! keeps of its resources. The wire format is fixed here, with the leases', so devices upgrade
//! once; a fleetd that does not run jobs yet answers these requests `not_supported`.

use serde::{Deserialize, Serialize};

use crate::lease::{Holder, Priority};
use crate::model::SessionState;
use crate::valid::{
    ArtifactName, CommitRef, HolderHash, IdempotencyKey, JobId, Labels, ProjectName, ResourceName,
    RunnerName,
};

/// What `job_submit` asks for. A job only fills in its runner's named parameters; the argv,
/// the environment and the limits are the device operator's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobSpec {
    pub runner: RunnerName,
    /// The runner's named parameters, with the limits of [`Labels`].
    #[serde(default)]
    pub params: Labels,
    /// The commit the runner fetches into its own checkout.
    pub commit: CommitRef,
    /// Unix seconds; a job not started by then is dropped.
    pub deadline: u64,
    pub holder: Holder,
    pub priority: Priority,
    pub key: IdempotencyKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Queued,
    Running,
    Ended,
}

/// How long a job waited and ran, and where: what the records keep of every job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobRecord {
    pub wait_s: u64,
    pub run_s: u64,
    pub resource: ResourceName,
    pub slot: u32,
}

/// One job, as `job_status` and `jobs` show it. `project` and `issue` are shown only to a
/// client of the lease role or more, as for leases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobInfo {
    pub job: JobId,
    pub runner: RunnerName,
    pub phase: JobPhase,
    pub holder: HolderHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    /// Unix seconds.
    pub submitted_at: u64,
    pub started_at: Option<u64>,
    pub ended_at: Option<u64>,
    /// Set once the job has ended.
    pub state: Option<SessionState>,
    /// Set once the job has started.
    pub record: Option<JobRecord>,
}

/// A file the job left within its runner's limits, base64 in one `artifact` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: ArtifactName,
    pub size_bytes: u64,
    /// Standard base64 with padding, at most [`MAX_EVENT_DATA`](crate::MAX_EVENT_DATA) bytes.
    pub data: String,
}

/// The last frame of a `job_wait` stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobEnd {
    pub state: SessionState,
    pub record: JobRecord,
}

/// One sample of a resource, at the device's metrics interval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceSample {
    /// Unix seconds.
    pub at: u64,
    pub resource: ResourceName,
    pub busy_slots: u32,
    pub util_percent: Option<f32>,
    pub memory_used_bytes: Option<u64>,
    /// The holders of its busy slots, opaque.
    pub holders: Vec<HolderHash>,
    /// The runners of the jobs on it.
    pub runners: Vec<RunnerName>,
}
