//! The fleet wire protocol: every type that crosses a connection between the hub and fleetd,
//! the length-delimited JSON framing, and the hub's machine-readable output; and the platform
//! record a device reports, with its detection, which the harness uses for its own host.
//!
//! Decoding is validation. Every inbound string with a format is a newtype whose
//! deserializer enforces it, so a [`Request`] that decodes is one a daemon may act on, apart
//! from the device's own policy (adapter allowlists, workdir roots, capacity).
//!
//! `docs/FLEET.md` in the repository is the prose specification of this crate.

#![forbid(unsafe_code)]

mod error;
mod frame;
mod hello;
mod job;
mod lease;
mod model;
pub mod output;
mod platform;
mod request;
mod response;
mod valid;

pub use error::{ErrorCode, WireError};
pub use frame::{Connection, ProtoError};
pub use hello::{Hello, Op, ROLE_URI_PREFIX, Role, UnknownRole};
pub use job::{Artifact, JobEnd, JobInfo, JobPhase, JobRecord, JobSpec, ResourceSample};
pub use lease::{
    AcquireSpec, Grant, Holder, LeaseInfo, MAX_GRANT_ENV, MAX_MATCHES, Priority, ResourceInfo,
    ResourceKind, check_grant_env,
};
pub use model::{
    AdapterInfo, DeviceInfo, Disk, Gpu, Memory, Metrics, Origin, Session, SessionState,
    StatusReport,
};
pub use platform::{Capabilities, Capability, Family, Platform, TimeoutCommand, UnknownCapability};
pub use request::{DispatchSpec, Request, RequestBody, RequestId};
pub use response::{Response, ResponseBody};
pub use valid::{
    AdapterName, Arch, ArtifactName, BootId, ClientName, CommitRef, DeviceName, HolderHash,
    HolderToken, IdempotencyKey, Invalid, JobId, LabelKey, LabelMatch, Labels, LeaseId, LogLines,
    MatchOp, ModelName, ProjectName, Prompt, ResourceName, RunnerName, SessionId, TimeoutSecs,
    WaitSecs, Workdir,
};

/// The protocol version both peers send in their [`Hello`]. Peers with different versions
/// do not talk: the connection closes after the hellos are exchanged.
pub const PROTOCOL_VERSION: u32 = 1;

/// The additions to [`PROTOCOL_VERSION`] this side reads, sent in its [`Hello`]. A peer sends a
/// field added in revision n only to a peer whose hello names n or later, so a hub and its
/// devices can be upgraded one at a time. Revision 1 adds [`DeviceInfo::platform`]; revision 2
/// ([`LEASE_REVISION`]) adds leases, jobs and records, the `lease` role and `Hello::client`.
pub const PROTOCOL_REVISION: u32 = 2;

/// The revision that added leases and jobs: a hub sends their requests, or asks for the
/// `lease` role, only to a device whose hello names it, and fleetd answers them only for a
/// client that does.
pub const LEASE_REVISION: u32 = 2;

/// The largest frame payload either side sends or accepts, in bytes.
pub const MAX_FRAME_LEN: usize = 1024 * 1024;

/// The largest `data` a daemon puts in one [`ResponseBody::Event`], in bytes, so an event
/// frame stays well under [`MAX_FRAME_LEN`] even when every byte needs JSON escaping.
pub const MAX_EVENT_DATA: usize = 64 * 1024;

/// The most sessions one [`ResponseBody::Sessions`] carries. fleetd lists running sessions
/// first, then ended ones newest first, and sets `truncated` when it left any out, by this
/// count or because the next session would take the reply past [`MAX_FRAME_LEN`]
/// ([`ResponseBody::sessions`]).
pub const MAX_SESSIONS: usize = 256;

/// The longest a reported path (`Session::cwd`, `Session::exe`, `Disk::mount`) or other
/// free-text string in a report may be, in bytes; fleetd cuts longer ones at a character
/// boundary, so one session stays far below [`MAX_FRAME_LEN`]. A `sessions` reply is bounded
/// by its serialized size, not by these limits.
pub const MAX_REPORTED_STR: usize = 1024;
