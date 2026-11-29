//! Revision 2: leases on a device's resources, and the checks a hub makes on what a grant
//! asks it to put in a holder's environment.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::valid::{
    BootId, HolderHash, HolderToken, IdempotencyKey, Invalid, LabelKey, LabelMatch, LeaseId,
    ProjectName, ResourceName, WaitSecs,
};

/// What a resource is, which decides what its `grant_env` may name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Gpu,
    Cpu,
    Docker,
    Build,
    Quiet,
}

impl ResourceKind {
    pub const ALL: [ResourceKind; 5] = [
        ResourceKind::Gpu,
        ResourceKind::Cpu,
        ResourceKind::Docker,
        ResourceKind::Build,
        ResourceKind::Quiet,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
            Self::Docker => "docker",
            Self::Build => "build",
            Self::Quiet => "quiet",
        }
    }

    /// Whether a lease of this kind is only for the holder's own host: a card index or a CPU
    /// set means nothing on another one, so remote compute of these kinds goes through jobs.
    pub fn local_only(self) -> bool {
        matches!(self, Self::Gpu | Self::Cpu)
    }

    /// The variables beyond `FLEET_LEASE_*` a grant of this kind may set.
    pub fn grant_env_names(self) -> &'static [&'static str] {
        match self {
            // A quiet lease can carry its card, for a timing read that runs on it.
            Self::Gpu | Self::Quiet => &["CUDA_VISIBLE_DEVICES"],
            Self::Docker => &["DOCKER_HOST"],
            Self::Cpu | Self::Build => &[],
        }
    }
}

impl fmt::Display for ResourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ResourceKind {
    type Err = Invalid;

    fn from_str(s: &str) -> Result<Self, Invalid> {
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or(Invalid::BadChar { field: "kind" })
    }
}

/// The class a waiter is served in: every landing waiter before any lane one, every lane one
/// before any work one. A work waiter is served as lane once it has waited `aging_s`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Landing,
    Lane,
    Work,
}

impl Priority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Landing => "landing",
            Self::Lane => "lane",
            Self::Work => "work",
        }
    }
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The tick a lease or job is for. The harness fills it from the tick's own record, never
/// from what the tick says; fleetd limits by the authenticated client and by this tick, and
/// never by the project, which the client asserts.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Holder {
    /// The boot the tick's start time counts from.
    pub boot_id: BootId,
    pub pid: u32,
    /// Field 22 of `/proc/<pid>/stat`, which a reused pid does not share. On the holder's own
    /// host fleetd ends the lease once no process has this pid and start time.
    pub start_ticks: u64,
    pub project: ProjectName,
    #[serde(default)]
    pub issue: Option<u64>,
}

impl Holder {
    /// The tick, as fleetd counts leases per holder.
    pub fn tick(&self) -> String {
        format!("{}:{}:{}", self.boot_id, self.pid, self.start_ticks)
    }
}

/// The most label matches one request carries.
pub const MAX_MATCHES: usize = 16;

/// What `lease_acquire` asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcquireSpec {
    pub kind: ResourceKind,
    /// Every one must hold for a resource to serve the lease; at most [`MAX_MATCHES`].
    #[serde(default, deserialize_with = "matches")]
    pub matches: Vec<LabelMatch>,
    pub holder: Holder,
    pub priority: Priority,
    /// A retried acquire with the key of a lease the same client still holds gets that lease
    /// back, token and generation included, instead of a second one.
    pub key: IdempotencyKey,
    /// How long to wait for a slot; 0 answers `busy` at once.
    #[serde(default)]
    pub wait_s: WaitSecs,
}

fn matches<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<LabelMatch>, D::Error> {
    let v = Vec::<LabelMatch>::deserialize(d)?;
    if v.len() > MAX_MATCHES {
        return Err(serde::de::Error::custom(Invalid::TooMany {
            field: "matches",
            max: MAX_MATCHES,
        }));
    }
    Ok(v)
}

/// A granted lease, as only its acquirer is told it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub lease: LeaseId,
    pub token: HolderToken,
    pub resource: ResourceName,
    /// Not `kind`, which tags the response it travels in.
    pub resource_kind: ResourceKind,
    pub slot: u32,
    /// The resource's grant count, which only goes up: a fencing token for whatever the holder
    /// drives, which the holder's environment carries as `FLEET_LEASE_GEN`.
    pub generation: u64,
    /// Unix seconds. The holder keeps its own deadline on a monotonic clock, from `ttl_s`.
    pub expires_at: u64,
    pub ttl_s: u32,
    /// The resource's `grant_env` with `{slot}` filled in, plus `FLEET_LEASE_*`. The hub
    /// checks it with [`check_grant_env`] before any of it reaches the holder.
    pub env: BTreeMap<String, String>,
}

/// One lease as `leases` lists it. `project` and `issue` are shown only to a client of the
/// lease role or more; a monitor sees the opaque `holder` alone. A token is never listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseInfo {
    pub resource: ResourceName,
    pub slot: u32,
    /// Unix seconds.
    pub expires_at: u64,
    pub holder: HolderHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    /// Past its expiry, its slot kept while its command's process group runs on the holder's
    /// own device.
    #[serde(default, skip_serializing_if = "is_false")]
    pub kept: bool,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes the field by reference
fn is_false(b: &bool) -> bool {
    !*b
}

/// One resource as `leases` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceInfo {
    pub name: ResourceName,
    pub kind: ResourceKind,
    pub slots: u32,
    /// Slots held now.
    pub held: u32,
    /// Acquires waiting for a slot.
    pub waiting: u32,
    /// The operator's labels and the platform's (`family`, `arch`).
    pub labels: BTreeMap<LabelKey, String>,
    pub max_hold_s: u64,
}

impl ResourceInfo {
    /// Whether every match holds for this resource's labels.
    pub fn accepts(&self, matches: &[LabelMatch]) -> bool {
        matches
            .iter()
            .all(|m| m.accepts(self.labels.get(m.key.as_str()).map(String::as_str)))
    }
}

/// The most variables one grant sets.
pub const MAX_GRANT_ENV: usize = 16;

/// Words that mark a variable as a credential, which no grant may carry.
const SECRET_WORDS: [&str; 6] = ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "KEY"];

/// Checks what a grant of `kind` asks to put in the holder's environment: at most
/// [`MAX_GRANT_ENV`] names, each `FLEET_LEASE_*` or on the kind's own list
/// ([`ResourceKind::grant_env_names`]) and none naming a credential, and each value at most
/// [`MAX_REPORTED_STR`](crate::MAX_REPORTED_STR) bytes without control characters or a
/// password in a URL. A device is less trusted than the hub, so a grant cannot set anything
/// that would change what the holder runs or where it sends its secrets.
pub fn check_grant_env(kind: ResourceKind, env: &BTreeMap<String, String>) -> Result<(), Invalid> {
    const FIELD: &str = "grant_env";
    if env.len() > MAX_GRANT_ENV {
        return Err(Invalid::TooMany {
            field: FIELD,
            max: MAX_GRANT_ENV,
        });
    }
    for (name, value) in env {
        let lease_var = name.strip_prefix("FLEET_LEASE_").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        });
        if !lease_var && !kind.grant_env_names().contains(&name.as_str()) {
            return Err(Invalid::BadChar { field: FIELD });
        }
        if SECRET_WORDS.iter().any(|w| name.contains(w)) {
            return Err(Invalid::BadChar { field: FIELD });
        }
        if value.len() > crate::MAX_REPORTED_STR {
            return Err(Invalid::TooLong {
                field: FIELD,
                max: crate::MAX_REPORTED_STR,
            });
        }
        if value.chars().any(char::is_control) || url_password(value) {
            return Err(Invalid::BadChar { field: FIELD });
        }
    }
    Ok(())
}

/// Whether `value` is a URL whose user part carries a password, `scheme://user:pass@host`.
fn url_password(value: &str) -> bool {
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority
        .rsplit_once('@')
        .is_some_and(|(userinfo, _)| userinfo.contains(':'))
}
