use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::valid::ClientName;

/// The first frame each way. The client names the role it asks for; the server answers with
/// the role it grants, which is never more than the client asked for nor more than the
/// transport authenticated.
///
/// Unlike every other inbound type, `Hello` ignores unknown fields: a peer speaking a later
/// version must still be understood well enough to report the version mismatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u32,
    pub role: Role,
    /// The sender's [`PROTOCOL_REVISION`](crate::PROTOCOL_REVISION). A peer that predates
    /// revisions sends none, which reads as 0, and is sent none at 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub revision: u32,
    /// Revision 2: the name an ssh relay's pinned command gives its key (`fleetd --stdio
    /// --client`), so the daemon counts that key's leases apart from other local peers. fleetd
    /// reads it only from a peer of its own uid, which already controls it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientName>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes the field by reference
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// The prefix of the SAN URI that carries a client certificate's role, `fleet:role:<role>`:
/// `fleet pki` writes it and fleetd's tls listener reads it.
pub const ROLE_URI_PREFIX: &str = "fleet:role:";

/// What a connection may do. `Monitor` reads; `Lease` also takes leases on the device's
/// resources and submits jobs to its runners; `Dispatch` also starts and cancels sessions.
/// The order is meaningful: a role permits everything a lesser role does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Monitor,
    /// Revision 2. A peer before it cannot decode it, so a server grants it only to a client
    /// at revision 2 or later, and `monitor` in its place to one before.
    Lease,
    Dispatch,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Monitor => "monitor",
            Self::Lease => "lease",
            Self::Dispatch => "dispatch",
        }
    }

    pub fn permits(self, op: Op) -> bool {
        self >= op.required_role()
    }

    /// The most of this role a peer at `revision` can be granted.
    #[must_use]
    pub fn for_revision(self, revision: u32) -> Self {
        if self == Self::Lease && revision < crate::LEASE_REVISION {
            Self::Monitor
        } else {
            self
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = UnknownRole;

    fn from_str(s: &str) -> Result<Self, UnknownRole> {
        match s {
            "monitor" => Ok(Self::Monitor),
            "lease" => Ok(Self::Lease),
            "dispatch" => Ok(Self::Dispatch),
            _ => Err(UnknownRole),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("role must be monitor, lease or dispatch")]
pub struct UnknownRole;

/// The kind of a request, without its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Status,
    Sessions,
    Logs,
    Wait,
    Dispatch,
    Cancel,
    Leases,
    LeaseAcquire,
    LeaseRenew,
    LeaseRelease,
    Jobs,
    JobSubmit,
    JobStatus,
    JobWait,
    JobCancel,
    Records,
}

impl Op {
    pub const ALL: [Op; 16] = [
        Op::Status,
        Op::Sessions,
        Op::Logs,
        Op::Wait,
        Op::Dispatch,
        Op::Cancel,
        Op::Leases,
        Op::LeaseAcquire,
        Op::LeaseRenew,
        Op::LeaseRelease,
        Op::Jobs,
        Op::JobSubmit,
        Op::JobStatus,
        Op::JobWait,
        Op::JobCancel,
        Op::Records,
    ];

    /// The least role that may make this request. A hub asks for exactly this role, so a
    /// read-only command never holds dispatch rights.
    pub fn required_role(self) -> Role {
        match self {
            Op::Status
            | Op::Sessions
            | Op::Logs
            | Op::Wait
            | Op::Leases
            | Op::Jobs
            | Op::JobStatus
            | Op::JobWait
            | Op::Records => Role::Monitor,
            Op::LeaseAcquire
            | Op::LeaseRenew
            | Op::LeaseRelease
            | Op::JobSubmit
            | Op::JobCancel => Role::Lease,
            Op::Dispatch | Op::Cancel => Role::Dispatch,
        }
    }

    /// The protocol revision that added this request. A hub sends it only to a device whose
    /// hello names that revision or later, and fleetd answers it only for such a client.
    pub fn revision(self) -> u32 {
        match self {
            Op::Status | Op::Sessions | Op::Logs | Op::Wait | Op::Dispatch | Op::Cancel => 0,
            _ => crate::LEASE_REVISION,
        }
    }
}
