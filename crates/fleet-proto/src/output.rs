//! The documents `fleet status --json`, `fleet sessions --json`, `fleet leases --json` and
//! `fleet records --json` print, and the jobs document. They are the hub's
//! contract with scripts and the dashboard, versioned by [`OUTPUT_VERSION`] apart from the
//! wire protocol.

use serde::{Deserialize, Serialize};

use crate::error::WireError;
use crate::job::JobInfo;
use crate::lease::{LeaseInfo, ResourceInfo};
use crate::model::{Session, StatusReport};
use crate::valid::{DeviceName, ResourceName, RunnerName};

/// Bumped when a field is removed or changes meaning. Added fields do not bump it, so
/// scripts reading these documents ignore fields they do not know. The nested wire types
/// decode strictly in Rust; they change only with [`PROTOCOL_VERSION`](crate::PROTOCOL_VERSION).
pub const OUTPUT_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Local,
    Ssh,
    Tls,
}

/// `fleet status --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusOutput {
    pub version: u32,
    /// Unix seconds.
    pub generated_at: u64,
    /// In registry order.
    pub devices: Vec<DeviceReport>,
}

/// One device in `fleet status`. Exactly one of `error` and `status` is set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceReport {
    /// The registry name, the key under `[devices]` in fleet.toml.
    pub name: DeviceName,
    pub transport: TransportKind,
    pub ok: bool,
    pub error: Option<WireError>,
    pub status: Option<StatusReport>,
    /// Empty when `ok` is false.
    pub sessions: Vec<Session>,
    /// Whether fleetd truncated `sessions` (see [`MAX_SESSIONS`](crate::MAX_SESSIONS)).
    pub sessions_truncated: bool,
}

/// `fleet sessions --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionsOutput {
    pub version: u32,
    /// Unix seconds.
    pub generated_at: u64,
    /// Ordered by device in registry order, then by `started_at`.
    pub sessions: Vec<DeviceSession>,
    /// The devices that could not be asked.
    pub errors: Vec<DeviceError>,
    /// The devices whose list fleetd truncated (see [`MAX_SESSIONS`](crate::MAX_SESSIONS)).
    pub truncated: Vec<DeviceName>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceSession {
    pub device: DeviceName,
    pub session: Session,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceError {
    pub device: DeviceName,
    pub error: WireError,
}

/// `fleet leases --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeasesOutput {
    pub version: u32,
    /// Unix seconds.
    pub generated_at: u64,
    /// In registry order.
    pub devices: Vec<DeviceLeases>,
}

/// One device in `fleet leases`. `error` is set when the device could not be asked, a device
/// before revision 2 among them (`not_supported`); `resources` and `leases` are then empty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceLeases {
    pub name: DeviceName,
    pub ok: bool,
    pub error: Option<WireError>,
    pub resources: Vec<ResourceInfo>,
    pub leases: Vec<LeaseInfo>,
}

/// The jobs document the dashboard's `FLEET_JOBS_CMD` prints: every device's jobs, queued,
/// running and kept since they ended, as each device's `jobs` request answers them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobsOutput {
    pub version: u32,
    /// Unix seconds.
    pub generated_at: u64,
    /// In registry order.
    pub devices: Vec<DeviceJobs>,
}

/// One device in the jobs document. `error` is set when the device could not be asked; `jobs` is then
/// empty. A job's project and issue show only to the lease role, as for leases.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceJobs {
    pub name: DeviceName,
    pub ok: bool,
    pub error: Option<WireError>,
    pub jobs: Vec<JobInfo>,
}

/// `fleet records --json`: how busy each resource was over the last `window_s`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordsOutput {
    pub version: u32,
    /// Unix seconds.
    pub generated_at: u64,
    pub window_s: u64,
    /// In registry order.
    pub devices: Vec<DeviceRecords>,
}

/// One device in `fleet records`. `error` is set when the device could not be asked, one that
/// keeps no records among them (`not_supported`); `resources` is then empty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceRecords {
    pub name: DeviceName,
    pub ok: bool,
    pub error: Option<WireError>,
    /// In name order.
    pub resources: Vec<ResourceBusy>,
}

/// One resource's busy time over the window, from its samples: each counts until the next, or
/// for at most twice the usual gap between them, so time the device was down counts as
/// neither busy nor idle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceBusy {
    pub resource: ResourceName,
    pub samples: u64,
    /// The time the samples cover.
    pub sampled_s: u64,
    /// The time a slot was held.
    pub held_s: u64,
    /// The time its card was in use, at [`USED_PERCENT`] or more; `None` for a resource whose
    /// samples carry no card use.
    pub used_s: Option<u64>,
    /// The time each runner's jobs held it.
    pub runners: std::collections::BTreeMap<RunnerName, u64>,
}

/// The card use at which a sample counts as in use.
pub const USED_PERCENT: f32 = 50.0;
