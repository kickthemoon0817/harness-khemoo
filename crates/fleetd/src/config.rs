//! fleetd.toml: loading, defaults, and validation of the operator's policy.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fleet_proto::{
    AdapterName, DeviceName, ErrorCode, LabelKey, LabelMatch, Labels, ModelName, Priority,
    ResourceKind, ResourceName, Role, RunnerName, WireError, check_grant_env,
};
use ipnet::IpNet;
use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[cfg_attr(
        unix,
        error("no config file: pass --config, or set FLEETD_CONFIG, XDG_CONFIG_HOME or HOME")
    )]
    #[cfg_attr(
        windows,
        error("no config file: pass --config, or set FLEETD_CONFIG or APPDATA")
    )]
    NoPath,
    #[error("{}: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0}")]
    Parse(#[from] toml::de::Error),
    #[error("{key}: {message}")]
    Invalid { key: String, message: String },
}

fn invalid(key: impl Into<String>, message: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        key: key.into(),
        message: message.into(),
    }
}

#[derive(Clone)]
pub struct Config {
    pub device: DeviceName,
    pub state_dir: PathBuf,
    pub session_retention: Duration,
    pub log_max_bytes: u64,
    pub kill_grace: Duration,
    pub max_connections: usize,
    /// `logs`, `wait` and `job_wait` streams open at once, daemon-wide.
    pub max_streams: usize,
    pub handshake_timeout: Duration,
    pub idle_timeout: Duration,
    pub unix: UnixConfig,
    pub stdio_max_role: Role,
    pub metrics: MetricsConfig,
    pub all_users: bool,
    pub tls: Option<TlsConfig>,
    /// In name order.
    pub adapters: Vec<Adapter>,
    pub leases: LeaseConfig,
    /// In name order; empty without `[resources]`, and then no lease is ever granted.
    pub resources: Vec<Resource>,
    /// In name order; empty without `[runners]`, and then no job is ever run.
    pub runners: Vec<Runner>,
    pub jobs: JobLimits,
    /// The program a job's runner is started through, which holds it until its process group
    /// is recorded: fleetd itself, in its `--exec-gated` mode.
    pub gate: PathBuf,
}

/// What bounds the jobs of one client and one holder, whose queue holds no connection.
#[derive(Debug, Clone)]
pub struct JobLimits {
    pub max_per_client: usize,
    pub max_per_holder: usize,
    /// The furthest ahead a job's deadline may be.
    pub max_deadline: Duration,
}

/// As `fleetd --check` prints it. The lease settings and `max_streams` show only with
/// `[resources]`, so a device that leases nothing prints what it always did.
// The gate is fleetd's own path, not the operator's policy, and `--check` never printed it.
#[allow(clippy::missing_fields_in_debug)]
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("Config");
        d.field("device", &self.device)
            .field("state_dir", &self.state_dir)
            .field("session_retention", &self.session_retention)
            .field("log_max_bytes", &self.log_max_bytes)
            .field("kill_grace", &self.kill_grace)
            .field("max_connections", &self.max_connections)
            .field("handshake_timeout", &self.handshake_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("unix", &self.unix)
            .field("stdio_max_role", &self.stdio_max_role)
            .field("metrics", &self.metrics)
            .field("all_users", &self.all_users)
            .field("tls", &self.tls)
            .field("adapters", &self.adapters);
        if !self.resources.is_empty() {
            d.field("max_streams", &self.max_streams)
                .field("leases", &self.leases)
                .field("resources", &self.resources);
        }
        if !self.runners.is_empty() {
            d.field("jobs", &self.jobs).field("runners", &self.runners);
        }
        d.finish()
    }
}

#[derive(Debug, Clone)]
pub struct LeaseConfig {
    /// How long a lease lasts without a renewal. Its holder fences itself after half of it
    /// without one, so the lease never outlives what it guards.
    pub ttl: Duration,
    /// How long a `work` waiter waits before it is served as `lane`.
    pub aging: Duration,
    /// How often a waiting acquire is sent `waiting`.
    pub keepalive: Duration,
    pub max_per_client: usize,
    pub max_per_holder: usize,
    pub max_waiters: usize,
    /// The highest class each client's acquires are served in, by client id, `*` for any
    /// other: a client that asks above it is served at it.
    pub max_class: BTreeMap<String, Priority>,
}

#[derive(Debug, Clone)]
pub struct Resource {
    pub name: ResourceName,
    pub kind: ResourceKind,
    pub slots: u32,
    /// The operator's; fleetd adds the platform's `family` and `arch` when it starts.
    pub labels: BTreeMap<LabelKey, String>,
    pub max_hold: Duration,
    pub grant_env: BTreeMap<String, EnvTemplate>,
    /// Empty admits every client.
    pub allow_clients: Vec<String>,
    /// For a `quiet` resource, the kinds and the resources its leases keep off the device, empty
    /// for any other.
    pub excludes: Vec<Exclude>,
    /// For a `quiet` resource, how long an acquire waits for the excluded leases already held
    /// to end.
    pub quiet_wait: Duration,
    /// For a `quiet` resource, how many of its leases one client holds or waits for at once.
    pub quiet_max_per_client: usize,
    /// For a `gpu` resource, the index of its card in the GPU probe's lines, which its records
    /// read the card's use from.
    pub gpu: Option<u32>,
}

/// What a quiet resource keeps off the device: every resource of a kind, or one resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exclude {
    Kind(ResourceKind),
    Resource(ResourceName),
}

impl Resource {
    /// Whether this quiet resource keeps `other` off the device.
    pub fn excludes(&self, other: &Resource) -> bool {
        self.excludes.iter().any(|e| match e {
            Exclude::Kind(k) => *k == other.kind,
            Exclude::Resource(n) => *n == other.name,
        })
    }
}

/// A job runner: the fixed work a job names, run in a checkout of the job's commit under a
/// lease on a resource of `kind` whose labels meet `matches`.
#[derive(Debug, Clone)]
pub struct Runner {
    pub name: RunnerName,
    pub kind: ResourceKind,
    pub matches: Vec<LabelMatch>,
    pub exe: PathBuf,
    pub args: Vec<JobArg>,
    /// The parameters a job fills in, every one required.
    pub params: Vec<String>,
    /// Where the commit is fetched from, as git names it.
    pub repo: String,
    /// The refs of `repo` a job's commit must be reachable from, as fetch refspec sources.
    pub allow_refs: Vec<String>,
    /// The one protocol a fetch may use, the repository's own.
    pub protocol: &'static str,
    /// Canonical. The runner's clone and every job's checkout live in `<workdir_root>/<name>`.
    pub workdir_root: PathBuf,
    pub git: PathBuf,
    pub submodules: bool,
    pub env_allow: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
    pub log_max_bytes: u64,
    pub max_artifacts: usize,
    pub artifact_max_bytes: u64,
    /// Jobs of the runner queued or running at once.
    pub max_queued: usize,
    pub rlimit_nofile: u64,
}

/// One argv element of a runner, parsed at load so that rendering cannot meet an unknown
/// placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobArg(Vec<JobPiece>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum JobPiece {
    Text(String),
    Param(String),
    Workdir,
    Commit,
}

impl JobArg {
    fn parse(key: &str, s: &str, params: &[String]) -> Result<Self, ConfigError> {
        let mut pieces = Vec::new();
        let mut rest = s;
        while !rest.is_empty() {
            if let Some(inner) = rest.strip_prefix('{') {
                let Some(end) = inner.find('}') else {
                    return Err(invalid(key, "an unclosed {"));
                };
                let name = &inner[..end];
                pieces.push(match name {
                    "workdir" => JobPiece::Workdir,
                    "commit" => JobPiece::Commit,
                    _ if params.iter().any(|p| p == name) => JobPiece::Param(name.to_owned()),
                    _ => {
                        return Err(invalid(
                            key,
                            format!("{{{name}}} is neither {{workdir}}, {{commit}} nor a param"),
                        ));
                    }
                });
                rest = &inner[end + 1..];
            } else if rest.starts_with('}') {
                return Err(invalid(key, "a } without its {"));
            } else {
                let end = rest.find(['{', '}']).unwrap_or(rest.len());
                pieces.push(JobPiece::Text(rest[..end].to_owned()));
                rest = &rest[end..];
            }
        }
        Ok(Self(pieces))
    }
}

impl Runner {
    /// The child's argv after `exe`: each parameter's value is one whole substitution, never
    /// split or read by a shell.
    pub fn render(
        &self,
        params: &fleet_proto::Labels,
        workdir: &Path,
        commit: &str,
    ) -> Vec<OsString> {
        self.args
            .iter()
            .map(|arg| {
                let mut out = OsString::new();
                for piece in &arg.0 {
                    match piece {
                        JobPiece::Text(t) => out.push(t),
                        JobPiece::Param(p) => out.push(params.get(p).unwrap_or_default()),
                        JobPiece::Workdir => out.push(workdir),
                        JobPiece::Commit => out.push(commit),
                    }
                }
                out
            })
            .collect()
    }

    /// Whether a job's parameters are exactly the runner's, each value one a runner may take
    /// ([`param_value_ok`]).
    pub fn check_params(&self, params: &fleet_proto::Labels) -> Result<(), WireError> {
        let bad = |m: String| WireError::new(ErrorCode::BadRequest, m);
        if let Some((k, _)) = params
            .iter()
            .find(|(k, _)| !self.params.iter().any(|p| p == k.as_str()))
        {
            return Err(bad(format!("the runner has no param {k}")));
        }
        if let Some(p) = self.params.iter().find(|p| params.get(p).is_none()) {
            return Err(bad(format!("the runner needs param {p}")));
        }
        if let Some((k, _)) = params.iter().find(|(_, v)| !param_value_ok(v)) {
            return Err(bad(format!(
                "param {k} must be 1 to 256 of [A-Za-z0-9._,:+=@/-], start with a letter, digit \
                 or _, and hold no .. component"
            )));
        }
        Ok(())
    }
}

/// A value a job may give a parameter: it cannot read as an option, an absolute path or a step
/// out of the checkout, and holds nothing but the characters names and relative paths use.
pub fn param_value_ok(v: &str) -> bool {
    v.bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && v.len() <= Labels::MAX_VALUE_LEN
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._,:+=@/-".contains(&b))
        && !v.split('/').any(|part| part == "..")
}

/// A `grant_env` value, parsed at load so that rendering cannot meet an unknown placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvTemplate(Vec<EnvPiece>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum EnvPiece {
    Text(String),
    Slot,
}

impl EnvTemplate {
    fn parse(key: &str, s: &str) -> Result<Self, ConfigError> {
        let mut pieces = Vec::new();
        let mut rest = s;
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix("{slot}") {
                pieces.push(EnvPiece::Slot);
                rest = after;
            } else if rest.starts_with(['{', '}']) {
                return Err(invalid(key, "only {slot} may appear in braces"));
            } else {
                let end = rest.find(['{', '}']).unwrap_or(rest.len());
                pieces.push(EnvPiece::Text(rest[..end].to_owned()));
                rest = &rest[end..];
            }
        }
        Ok(Self(pieces))
    }

    pub fn render(&self, slot: u32) -> String {
        self.0
            .iter()
            .map(|p| match p {
                EnvPiece::Text(t) => t.clone(),
                EnvPiece::Slot => slot.to_string(),
            })
            .collect()
    }
}

/// The variables fleetd itself sets in a grant; `grant_env` may not name them.
pub const GRANT_VARS: [&str; 3] = [
    "FLEET_LEASE_GEN",
    "FLEET_LEASE_SLOT",
    "FLEET_LEASE_RESOURCE",
];

/// Labels fleetd sets from the device's platform; a resource may not set them itself.
pub const PLATFORM_LABELS: [&str; 2] = ["family", "arch"];

impl Resource {
    /// Whether `client` (as [`client_id`](crate::server) names peers) may lease it.
    pub fn admits(&self, client: &str) -> bool {
        self.allow_clients.is_empty() || self.allow_clients.iter().any(|c| c == client)
    }
}

#[derive(Debug, Clone)]
pub struct UnixConfig {
    pub socket: PathBuf,
    pub max_role: Role,
}

#[derive(Debug, Clone)]
pub struct MetricsConfig {
    pub sample_interval: Duration,
    pub disks: Vec<PathBuf>,
    pub gpu_probe: Option<Vec<String>>,
    pub gpu_probe_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub listen: SocketAddr,
    pub allow_cidrs: Vec<IpNet>,
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    /// The tls listener's own budget, apart from the unix one, so peers that have not
    /// authenticated can never lock out local and ssh clients.
    pub max_connections: usize,
    /// At most `max_connections`.
    pub max_connections_per_ip: usize,
    /// At most `max_connections`; bounds slow handshakes holding the budget.
    pub max_handshakes: usize,
    /// Normalized with [`normalize_serial`].
    pub revoked_serials: HashSet<String>,
}

#[derive(Debug, Clone)]
pub struct Adapter {
    pub name: AdapterName,
    /// The allowlist; the first is the default.
    pub models: Vec<ModelName>,
    pub match_exe: Vec<String>,
    /// `None` for a discovery-only adapter.
    pub launch: Option<Launch>,
}

#[derive(Debug, Clone)]
pub struct Launch {
    pub exe: PathBuf,
    pub args: Vec<Arg>,
    /// Canonical.
    pub workdir_roots: Vec<PathBuf>,
    pub env_allow: Vec<String>,
    /// Set after the `env_allow` copy, so the operator's values win.
    pub env: BTreeMap<String, String>,
    pub max_concurrent: u32,
    pub timeout: Duration,
    pub rlimit_nofile: u64,
}

/// One argv element, parsed at load so that rendering cannot meet an unknown placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arg(Vec<Piece>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Text(String),
    Model,
    Workdir,
}

impl Arg {
    fn parse(key: &str, s: &str) -> Result<Self, ConfigError> {
        let mut pieces = Vec::new();
        let mut rest = s;
        while !rest.is_empty() {
            let (piece, len) = if rest.starts_with("{model}") {
                (Piece::Model, "{model}".len())
            } else if rest.starts_with("{workdir}") {
                (Piece::Workdir, "{workdir}".len())
            } else if rest.starts_with(['{', '}']) {
                return Err(invalid(
                    key,
                    "only {model} and {workdir} may appear in braces",
                ));
            } else {
                let end = rest.find(['{', '}']).unwrap_or(rest.len());
                (Piece::Text(rest[..end].to_owned()), end)
            };
            pieces.push(piece);
            rest = &rest[len..];
        }
        Ok(Self(pieces))
    }

    fn uses_model(&self) -> bool {
        self.0.contains(&Piece::Model)
    }
}

impl Launch {
    /// The child's argv after `exe`.
    pub fn render(&self, model: Option<&ModelName>, workdir: &Path) -> Vec<OsString> {
        self.args
            .iter()
            .map(|arg| {
                let mut out = OsString::new();
                for piece in &arg.0 {
                    match piece {
                        Piece::Text(t) => out.push(t),
                        Piece::Model => out.push(model.map_or("", ModelName::as_str)),
                        Piece::Workdir => out.push(workdir),
                    }
                }
                out
            })
            .collect()
    }

    /// The canonical form of a requested workdir, if it is an existing directory at or under
    /// one of the roots. Canonicalizing first means neither `..` nor a symlink can leave a
    /// root, and comparing components means `/srv/work` does not admit `/srv/workshop`.
    pub fn resolve_workdir(&self, requested: &Path) -> Result<PathBuf, WireError> {
        // The wire takes either OS's absolute paths; one that is not this device's own would be
        // resolved against fleetd's working directory.
        if !requested.is_absolute() {
            return Err(WireError::new(
                ErrorCode::BadRequest,
                "the workdir is not an absolute path on this device",
            ));
        }
        // Nothing is opened before the path is a drive path within the roots by its text alone:
        // opening a share's path would offer this user's credentials to the host it names.
        #[cfg(windows)]
        {
            let Some(asked) = drive_components(requested) else {
                return Err(WireError::new(
                    ErrorCode::BadRequest,
                    "the workdir must be a drive path, such as C:\\work: fleetd opens no share, \
                     device or \\\\?\\ path, nor a component Windows reads otherwise",
                ));
            };
            let inside = self
                .workdir_roots
                .iter()
                .filter_map(|r| drive_components(r))
                .any(|root| asked.starts_with(&root));
            if !inside {
                return Err(WireError::new(
                    ErrorCode::Forbidden,
                    "the workdir is outside the adapter's workdir_roots",
                ));
            }
            // Windows follows a link to a share as readily as one to a local directory, so no
            // component may be a link: each is looked at itself, never followed.
            let mut at = PathBuf::from(format!("{}\\", asked[0]));
            for part in &asked[1..] {
                at.push(part);
                match std::fs::symlink_metadata(&at) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(WireError::new(
                            ErrorCode::Forbidden,
                            "the workdir passes through a symlink or junction, which Windows \
                             could follow to a share",
                        ));
                    }
                    Ok(_) => {}
                    Err(_) => {
                        return Err(WireError::new(
                            ErrorCode::NotFound,
                            "the workdir does not exist",
                        ));
                    }
                }
            }
        }
        let canonical = canonical(requested)
            .map_err(|_| WireError::new(ErrorCode::NotFound, "the workdir does not exist"))?;
        if !canonical.is_dir() {
            return Err(WireError::new(
                ErrorCode::NotFound,
                "the workdir is not a directory",
            ));
        }
        if !self.workdir_roots.iter().any(|r| canonical.starts_with(r)) {
            return Err(WireError::new(
                ErrorCode::Forbidden,
                "the workdir is outside the adapter's workdir_roots",
            ));
        }
        Ok(canonical)
    }
}

/// A revoked serial as fleetd compares it: lowercase hex without `:` separators or leading
/// zeros, so `00:AB:cd` and `abcd` are the same serial. `None` if it is not hex.
pub fn normalize_serial(s: &str) -> Option<String> {
    let hex: String = s
        .chars()
        .filter(|&c| c != ':')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let trimmed = hex.trim_start_matches('0');
    Some(if trimmed.is_empty() { "0" } else { trimmed }.to_owned())
}

/// The config file to read: `--config`, else `$FLEETD_CONFIG`, else the XDG location, on
/// Windows `%APPDATA%\fleetd\fleetd.toml`.
pub fn resolve_path(cli: Option<PathBuf>) -> Result<PathBuf, ConfigError> {
    let found = cli.or_else(|| env_path("FLEETD_CONFIG"));
    #[cfg(unix)]
    let found = found
        .or_else(|| env_path("XDG_CONFIG_HOME").map(|d| d.join("fleetd/fleetd.toml")))
        .or_else(|| env_path("HOME").map(|h| h.join(".config/fleetd/fleetd.toml")));
    #[cfg(windows)]
    let found = found.or_else(|| env_path("APPDATA").map(|d| d.join(r"fleetd\fleetd.toml")));
    found.ok_or(ConfigError::NoPath)
}

/// `path` with every symlink resolved, as `std::fs::canonicalize` gives it. On Windows that is
/// a `\\?\` path, which cmd.exe and other programs cannot run in, so the prefix is dropped where
/// Windows reads the rest as written, and any other path, such as one on a network share, is
/// refused.
pub(crate) fn canonical(path: &Path) -> io::Result<PathBuf> {
    let found = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    let found = win32_path(&found).ok_or_else(|| {
        io::Error::other(format!(
            "{} is no drive path Windows programs can run in",
            found.display()
        ))
    })?;
    Ok(found)
}

/// `\\?\C:\…` as `C:\…`, when that names the same file: shorter than Windows' path limit, and
/// with no component Windows would read otherwise, such as a device name or a trailing dot.
#[cfg(windows)]
fn win32_path(verbatim: &Path) -> Option<PathBuf> {
    let rest = verbatim.to_str()?.strip_prefix(r"\\?\")?;
    let b = rest.as_bytes();
    if rest.len() >= 260
        || b.len() < 3
        || !b[0].is_ascii_alphabetic()
        || b[1] != b':'
        || b[2] != b'\\'
    {
        return None;
    }
    rest[3..]
        .split('\\')
        .filter(|c| !c.is_empty())
        .all(win32_plain)
        .then(|| PathBuf::from(rest))
}

/// Whether Windows reads path component `c` as written: no device name such as `NUL`, no
/// trailing dot or space it would drop, and none of the characters it gives a meaning, `:`
/// among them, which would name a file's stream.
#[cfg(windows)]
fn win32_plain(c: &str) -> bool {
    let stem = c
        .split('.')
        .next()
        .unwrap_or(c)
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.as_bytes()[3].is_ascii_digit());
    !c.ends_with(['.', ' '])
        && !c
            .chars()
            .any(|ch| ch.is_control() || "<>:\"/|?*".contains(ch))
        && !device
}

/// `path`'s components, lower-cased and with `.` and `..` resolved by the text alone, when it is a drive
/// path whose every component Windows reads as written; `None` for any other, such as a share
/// (`\\host\share`), a device (`\\.\pipe\x`) or a `\\?\` path, which opening could
/// reach over the network, offering the user's credentials to whatever host the path names, or
/// open a device.
#[cfg(windows)]
fn drive_components(path: &Path) -> Option<Vec<String>> {
    use std::path::{Component, Prefix};
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return None;
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return None;
    };
    if parts.next() != Some(Component::RootDir) {
        return None;
    }
    let mut out = vec![format!("{}:", char::from(drive).to_ascii_lowercase())];
    for part in parts {
        match part {
            Component::Normal(name) => {
                let name = name.to_str().filter(|n| win32_plain(n))?;
                out.push(name.to_lowercase());
            }
            Component::ParentDir => {
                if out.len() > 1 {
                    out.pop();
                }
            }
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    Some(out)
}

/// Whether `exe` is a batch file, which Windows runs through cmd.exe, whose parser reads the
/// arguments again.
#[cfg(windows)]
pub(crate) fn is_batch(exe: &Path) -> bool {
    exe.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// Whether `arg` reaches a batch file as written: it holds none of the characters cmd.exe gives
/// a meaning of its own (`%`, `!`, `^`, `&`, `|`, `<`, `>`, `(`, `)`, `"`) and no control
/// character, so how Rust quotes it for cmd.exe cannot matter.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn batch_safe(arg: &OsStr) -> bool {
    arg.to_str().is_some_and(|s| {
        !s.chars()
            .any(|c| c.is_control() || "%!^&|<>()\"".contains(c))
    })
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    device: String,
    state_dir: Option<PathBuf>,
    session_retention_s: Option<u64>,
    log_max_bytes: Option<u64>,
    kill_grace_s: Option<u64>,
    max_connections: Option<u64>,
    max_streams: Option<u64>,
    handshake_timeout_s: Option<u64>,
    idle_timeout_s: Option<u64>,
    #[serde(default)]
    unix: RawUnix,
    #[serde(default)]
    stdio: RawStdio,
    #[serde(default)]
    metrics: RawMetrics,
    #[serde(default)]
    discovery: RawDiscovery,
    tls: Option<RawTls>,
    #[serde(default)]
    adapters: BTreeMap<String, RawAdapter>,
    #[serde(default)]
    leases: RawLeases,
    #[serde(default)]
    resources: BTreeMap<String, RawResource>,
    #[serde(default)]
    runners: BTreeMap<String, RawRunner>,
    #[serde(default)]
    jobs: RawJobs,
}

// The operator's TOML keys.
#[allow(clippy::struct_field_names)]
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJobs {
    max_per_client: Option<u64>,
    max_per_holder: Option<u64>,
    max_deadline_s: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLeases {
    ttl_s: Option<u64>,
    aging_s: Option<u64>,
    keepalive_s: Option<u64>,
    max_per_client: Option<u64>,
    max_per_holder: Option<u64>,
    max_waiters: Option<u64>,
    #[serde(default)]
    max_class: BTreeMap<String, Priority>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawResource {
    kind: ResourceKind,
    slots: Option<u64>,
    #[serde(default)]
    labels: BTreeMap<String, toml::Value>,
    max_hold_s: Option<u64>,
    #[serde(default)]
    grant_env: BTreeMap<String, String>,
    #[serde(default)]
    allow_clients: Vec<String>,
    excludes: Option<Vec<String>>,
    quiet_wait_s: Option<u64>,
    quiet_max_hold_s: Option<u64>,
    quiet_max_per_client: Option<u64>,
    gpu: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRunner {
    kind: ResourceKind,
    #[serde(default, rename = "match")]
    matches: Vec<String>,
    exe: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    params: Vec<String>,
    repo: String,
    allow_refs: Option<Vec<String>>,
    workdir_root: PathBuf,
    git: Option<PathBuf>,
    #[serde(default)]
    submodules: bool,
    #[serde(default)]
    env_allow: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    timeout_s: Option<u64>,
    log_max_bytes: Option<u64>,
    max_artifacts: Option<u64>,
    artifact_max_bytes: Option<u64>,
    max_queued: Option<u64>,
    rlimit_nofile: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUnix {
    socket: Option<PathBuf>,
    max_role: Option<Role>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStdio {
    max_role: Option<Role>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMetrics {
    sample_interval_s: Option<u64>,
    disks: Option<Vec<PathBuf>>,
    gpu_probe: Option<Vec<String>>,
    gpu_probe_timeout_s: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDiscovery {
    #[serde(default)]
    all_users: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTls {
    listen: String,
    #[serde(default)]
    allow_cidrs: Vec<String>,
    ca: PathBuf,
    cert: PathBuf,
    key: PathBuf,
    max_connections: Option<u64>,
    max_connections_per_ip: Option<u64>,
    max_handshakes: Option<u64>,
    #[serde(default)]
    revoked_serials: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAdapter {
    preset: Option<Preset>,
    exe: Option<PathBuf>,
    args: Option<Vec<String>>,
    models: Option<Vec<String>>,
    workdir_roots: Option<Vec<PathBuf>>,
    #[serde(default)]
    env_allow: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    max_concurrent: Option<u64>,
    timeout_s: Option<u64>,
    match_exe: Option<Vec<String>>,
    rlimit_nofile: Option<u64>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Preset {
    Claude,
    Codex,
    Agy,
}

struct PresetTable {
    args: &'static [&'static str],
    models: &'static [&'static str],
    match_exe: &'static [&'static str],
    max_concurrent: u64,
    timeout_s: u64,
}

impl Preset {
    fn table(self) -> PresetTable {
        match self {
            Self::Claude => PresetTable {
                args: &["-p", "--model", "{model}"],
                models: &["opus", "sonnet", "haiku"],
                match_exe: &["claude"],
                max_concurrent: 1,
                timeout_s: 3600,
            },
            Self::Codex => PresetTable {
                args: &["exec", "--model", "{model}", "-"],
                models: &[],
                match_exe: &["codex"],
                max_concurrent: 1,
                timeout_s: 3600,
            },
            // agy reads a prompt from stdin only as stream-json, one NDJSON message a line. fleetd
            // passes the dispatched prompt to stdin as it came, so the dispatcher sends that line.
            Self::Agy => PresetTable {
                args: &[
                    "--model",
                    "{model}",
                    "--input-format",
                    "stream-json",
                    "--output-format",
                    "stream-json",
                ],
                models: &[],
                match_exe: &["agy"],
                max_concurrent: 1,
                timeout_s: 3600,
            },
        }
    }
}

fn strings(s: &[&str]) -> Vec<String> {
    s.iter().map(|&s| s.to_owned()).collect()
}

/// `v` or `default`, which must lie in `min..=max`.
fn ranged(key: &str, v: Option<u64>, default: u64, min: u64, max: u64) -> Result<u64, ConfigError> {
    let v = v.unwrap_or(default);
    if (min..=max).contains(&v) {
        Ok(v)
    } else if max == u64::MAX {
        Err(invalid(key, format!("must be at least {min}")))
    } else {
        Err(invalid(key, format!("must be between {min} and {max}")))
    }
}

fn secs(
    key: &str,
    v: Option<u64>,
    default: u64,
    min: u64,
    max: u64,
) -> Result<Duration, ConfigError> {
    ranged(key, v, default, min, max).map(Duration::from_secs)
}

fn absolute(key: &str, p: PathBuf) -> Result<PathBuf, ConfigError> {
    if p.is_absolute() {
        Ok(p)
    } else {
        Err(invalid(key, "must be an absolute path"))
    }
}

/// The most connections fleetd tracks; far above any real fleet, it keeps the limits within
/// what the semaphore and the per-address table can represent.
const MAX_CONNECTIONS_LIMIT: u64 = 4096;

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        Self::parse(&text)
    }

    /// Parses and validates a config, including the files it names: each `exe` and
    /// `workdir_roots` entry. The TLS material is checked by [`crate::tls::load`].
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let raw: Raw = toml::from_str(text)?;
        let device: DeviceName = raw
            .device
            .parse()
            .map_err(|e: fleet_proto::Invalid| invalid("device", e.to_string()))?;
        let state_dir = match raw.state_dir {
            Some(p) => absolute("state_dir", p)?,
            None => default_state_dir()?,
        };
        let unix = UnixConfig {
            socket: local_socket(raw.unix.socket, &state_dir)?,
            max_role: raw.unix.max_role.unwrap_or(Role::Dispatch),
        };
        let tls = raw.tls.map(parse_tls).transpose()?;
        let adapters = raw
            .adapters
            .into_iter()
            .map(|(name, a)| parse_adapter(&name, a))
            .collect::<Result<_, _>>()?;
        let leases = parse_leases(&raw.leases)?;
        let resources: Vec<Resource> = raw
            .resources
            .into_iter()
            .map(|(name, r)| parse_resource(&name, r))
            .collect::<Result<_, _>>()?;
        for r in &resources {
            for e in &r.excludes {
                if let Exclude::Resource(n) = e
                    && (n == &r.name || !resources.iter().any(|o| &o.name == n))
                {
                    return Err(invalid(
                        format!("resources.{}.excludes", r.name),
                        format!("{n} is neither a kind nor another resource"),
                    ));
                }
            }
        }
        let runners = raw
            .runners
            .into_iter()
            .map(|(name, r)| parse_runner(&name, r, &resources))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            device,
            state_dir,
            session_retention: secs(
                "session_retention_s",
                raw.session_retention_s,
                604_800,
                0,
                u64::MAX,
            )?,
            log_max_bytes: ranged("log_max_bytes", raw.log_max_bytes, 64 << 20, 4096, u64::MAX)?,
            kill_grace: secs("kill_grace_s", raw.kill_grace_s, 10, 1, 300)?,
            max_connections: usize_of(ranged(
                "max_connections",
                raw.max_connections,
                32,
                1,
                MAX_CONNECTIONS_LIMIT,
            )?),
            max_streams: usize_of(ranged("max_streams", raw.max_streams, 128, 1, 4096)?),
            handshake_timeout: secs("handshake_timeout_s", raw.handshake_timeout_s, 10, 1, 300)?,
            idle_timeout: secs("idle_timeout_s", raw.idle_timeout_s, 300, 1, u64::MAX)?,
            unix,
            stdio_max_role: raw.stdio.max_role.unwrap_or(Role::Dispatch),
            metrics: parse_metrics(raw.metrics)?,
            all_users: raw.discovery.all_users,
            tls,
            adapters,
            leases,
            resources,
            runners,
            jobs: JobLimits {
                max_per_client: usize_of(ranged(
                    "jobs.max_per_client",
                    raw.jobs.max_per_client,
                    16,
                    1,
                    4096,
                )?),
                max_per_holder: usize_of(ranged(
                    "jobs.max_per_holder",
                    raw.jobs.max_per_holder,
                    16,
                    1,
                    4096,
                )?),
                max_deadline: secs(
                    "jobs.max_deadline_s",
                    raw.jobs.max_deadline_s,
                    604_800,
                    60,
                    30 * 86_400,
                )?,
            },
            gate: std::env::current_exe()
                .unwrap_or_else(|_| PathBuf::from("/usr/local/bin/fleetd")),
        })
    }

    pub fn runner(&self, name: &RunnerName) -> Option<&Runner> {
        self.runners.iter().find(|r| &r.name == name)
    }

    pub fn adapter(&self, name: &AdapterName) -> Option<&Adapter> {
        self.adapters.iter().find(|a| &a.name == name)
    }
}

#[cfg(unix)]
fn default_state_dir() -> Result<PathBuf, ConfigError> {
    env_path("XDG_STATE_HOME")
        .map(|d| d.join("fleetd"))
        .or_else(|| env_path("HOME").map(|h| h.join(".local/state/fleetd")))
        .ok_or_else(|| {
            invalid(
                "state_dir",
                "not set, and neither XDG_STATE_HOME nor HOME is",
            )
        })
}

#[cfg(windows)]
fn default_state_dir() -> Result<PathBuf, ConfigError> {
    env_path("LOCALAPPDATA")
        .map(|d| d.join("fleetd"))
        .ok_or_else(|| invalid("state_dir", "not set, and LOCALAPPDATA is not either"))
}

/// The local listener: a socket path, by default in `state_dir`.
#[cfg(unix)]
fn local_socket(raw: Option<PathBuf>, state_dir: &Path) -> Result<PathBuf, ConfigError> {
    match raw {
        Some(p) => absolute("unix.socket", p),
        None => Ok(state_dir.join("fleetd.sock")),
    }
}

/// The local listener: a named pipe, by default one for this user apart from every other
/// user's (`\\.\pipe\fleetd-<SID>`), which is where the hub looks for it too.
#[cfg(windows)]
fn local_socket(raw: Option<PathBuf>, _state_dir: &Path) -> Result<PathBuf, ConfigError> {
    let name = match raw {
        Some(p) => p,
        None => fleet_win::pipe::default_name()
            .map(PathBuf::from)
            .map_err(|e| invalid("unix.socket", e.to_string()))?,
    };
    if name.to_str().is_some_and(fleet_win::pipe::is_pipe_name) {
        Ok(name)
    } else {
        Err(invalid(
            "unix.socket",
            "must name a pipe on this machine: \\\\.\\pipe\\ and a name without a backslash",
        ))
    }
}

/// Whether the file is one this OS can execute: one with an execute bit on Unix, and on Windows,
/// which runs a file by its extension, any regular file.
fn executable(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        meta.is_file()
    }
}

fn usize_of(v: u64) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

/// The disk `status` reports without `[metrics] disks`.
#[cfg(unix)]
const ROOT_DISK: &str = "/";
#[cfg(windows)]
const ROOT_DISK: &str = r"C:\";

fn parse_metrics(raw: RawMetrics) -> Result<MetricsConfig, ConfigError> {
    let disks = raw
        .disks
        .unwrap_or_else(|| vec![PathBuf::from(ROOT_DISK)])
        .into_iter()
        .map(|p| absolute("metrics.disks", p))
        .collect::<Result<_, _>>()?;
    if let Some(argv) = &raw.gpu_probe {
        match argv.first() {
            None => return Err(invalid("metrics.gpu_probe", "must not be empty")),
            Some(exe) if !Path::new(exe).is_absolute() => {
                return Err(invalid(
                    "metrics.gpu_probe",
                    "the first element must be an absolute path",
                ));
            }
            Some(_) => {}
        }
    }
    Ok(MetricsConfig {
        sample_interval: secs(
            "metrics.sample_interval_s",
            raw.sample_interval_s,
            5,
            1,
            3600,
        )?,
        disks,
        gpu_probe: raw.gpu_probe,
        gpu_probe_timeout: secs(
            "metrics.gpu_probe_timeout_s",
            raw.gpu_probe_timeout_s,
            5,
            1,
            60,
        )?,
    })
}

fn parse_tls(raw: RawTls) -> Result<TlsConfig, ConfigError> {
    let listen: SocketAddr = raw.listen.parse().map_err(|_| {
        invalid(
            "tls.listen",
            "must be IP:port, such as 192.0.2.10:7443; host names are not accepted",
        )
    })?;
    let allow_cidrs: Vec<IpNet> = raw
        .allow_cidrs
        .iter()
        .map(|c| {
            c.parse()
                .map_err(|_| invalid("tls.allow_cidrs", format!("{c:?} is not a CIDR")))
        })
        .collect::<Result<_, _>>()?;
    if listen.ip().to_canonical().is_unspecified() && allow_cidrs.is_empty() {
        return Err(invalid(
            "tls.listen",
            "a wildcard address listens on every interface; set allow_cidrs, or bind one address",
        ));
    }
    let revoked_serials = raw
        .revoked_serials
        .iter()
        .map(|s| {
            normalize_serial(s)
                .ok_or_else(|| invalid("tls.revoked_serials", format!("{s:?} is not hex")))
        })
        .collect::<Result<_, _>>()?;
    let max_connections = usize_of(ranged(
        "tls.max_connections",
        raw.max_connections,
        64,
        1,
        MAX_CONNECTIONS_LIMIT,
    )?);
    // Unset, each limit defaults to no more than the budget it divides.
    let within = |key: &str, v: Option<u64>, default: u64| {
        let default = default.min(max_connections as u64);
        let v = usize_of(ranged(key, v, default, 1, MAX_CONNECTIONS_LIMIT)?);
        if v > max_connections {
            return Err(invalid(key, "must not exceed tls.max_connections"));
        }
        Ok(v)
    };
    let max_connections_per_ip =
        within("tls.max_connections_per_ip", raw.max_connections_per_ip, 8)?;
    let max_handshakes = within("tls.max_handshakes", raw.max_handshakes, 32)?;
    Ok(TlsConfig {
        listen,
        allow_cidrs,
        ca: absolute("tls.ca", raw.ca)?,
        cert: absolute("tls.cert", raw.cert)?,
        key: absolute("tls.key", raw.key)?,
        max_connections,
        max_connections_per_ip,
        max_handshakes,
        revoked_serials,
    })
}

fn parse_adapter(name: &str, raw: RawAdapter) -> Result<Adapter, ConfigError> {
    let key = |field: &str| format!("adapters.{name}.{field}");
    let adapter_name: AdapterName = name
        .parse()
        .map_err(|e: fleet_proto::Invalid| invalid(format!("adapters.{name}"), e.to_string()))?;
    let preset = raw.preset.map(Preset::table);
    let args = raw
        .args
        .or_else(|| preset.as_ref().map(|p| strings(p.args)))
        .unwrap_or_default()
        .iter()
        .map(|a| Arg::parse(&key("args"), a))
        .collect::<Result<Vec<_>, _>>()?;
    let models = raw
        .models
        .or_else(|| preset.as_ref().map(|p| strings(p.models)))
        .unwrap_or_default()
        .into_iter()
        .map(|m| {
            m.parse::<ModelName>()
                .map_err(|e| invalid(key("models"), e.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let match_exe = raw
        .match_exe
        .or_else(|| preset.as_ref().map(|p| strings(p.match_exe)))
        .or_else(|| {
            raw.exe
                .as_ref()
                .and_then(|e| e.file_name())
                .map(|n| vec![n.to_string_lossy().into_owned()])
        })
        .unwrap_or_default();
    if match_exe.iter().any(String::is_empty) {
        return Err(invalid(key("match_exe"), "entries must not be empty"));
    }

    let Some(exe) = raw.exe else {
        if match_exe.is_empty() {
            return Err(invalid(
                key("match_exe"),
                "a discovery-only adapter (no exe) needs match_exe",
            ));
        }
        return Ok(Adapter {
            name: adapter_name,
            models,
            match_exe,
            launch: None,
        });
    };

    let exe = absolute(&key("exe"), exe)?;
    let meta = std::fs::metadata(&exe).map_err(|e| invalid(key("exe"), e.to_string()))?;
    if !executable(&meta) {
        return Err(invalid(key("exe"), "must be an executable regular file"));
    }
    #[cfg(windows)]
    check_batch_args(
        &key("args"),
        &exe,
        args.iter()
            .flat_map(|a| a.0.iter())
            .filter_map(|p| match p {
                Piece::Text(t) => Some(t.as_str()),
                _ => None,
            }),
    )?;
    if args.iter().any(Arg::uses_model) && models.is_empty() {
        return Err(invalid(
            key("models"),
            "must not be empty when args use {model}",
        ));
    }
    let roots = raw
        .workdir_roots
        .ok_or_else(|| invalid(key("workdir_roots"), "required with exe"))?;
    if roots.is_empty() {
        return Err(invalid(key("workdir_roots"), "must not be empty"));
    }
    let workdir_roots = roots
        .into_iter()
        .map(|r| {
            let r = absolute(&key("workdir_roots"), r)?;
            let canonical = canonical(&r)
                .map_err(|e| invalid(key("workdir_roots"), format!("{}: {e}", r.display())))?;
            if canonical.is_dir() {
                Ok(canonical)
            } else {
                Err(invalid(
                    key("workdir_roots"),
                    format!("{} is not a directory", r.display()),
                ))
            }
        })
        .collect::<Result<_, _>>()?;
    if let Some(bad) = raw.env_allow.iter().find(|n| !is_env_name(n)) {
        return Err(invalid(
            key("env_allow"),
            format!("{bad:?} is not a variable name"),
        ));
    }
    if let Some(bad) = raw.env.keys().find(|n| !is_static_env_name(n)) {
        return Err(invalid(
            key("env"),
            format!("{bad:?} is not an upper-case variable name"),
        ));
    }
    if let Some((name, _)) = raw.env.iter().find(|(_, v)| v.contains('\0')) {
        return Err(invalid(
            key("env"),
            format!("the value of {name} contains NUL"),
        ));
    }
    let max_concurrent = ranged(
        &key("max_concurrent"),
        raw.max_concurrent,
        preset.as_ref().map_or(1, |p| p.max_concurrent),
        1,
        64,
    )?;
    Ok(Adapter {
        name: adapter_name,
        models,
        match_exe,
        launch: Some(Launch {
            exe,
            args,
            workdir_roots,
            env_allow: raw.env_allow,
            env: raw.env,
            max_concurrent: u32::try_from(max_concurrent).unwrap_or(64),
            timeout: secs(
                &key("timeout_s"),
                raw.timeout_s,
                preset.as_ref().map_or(3600, |p| p.timeout_s),
                1,
                604_800,
            )?,
            rlimit_nofile: ranged(&key("rlimit_nofile"), raw.rlimit_nofile, 4096, 64, u64::MAX)?,
        }),
    })
}

fn parse_leases(raw: &RawLeases) -> Result<LeaseConfig, ConfigError> {
    // At 10 s the holder still has a quarter of the TTL, 2.5 s, between its KILL and the
    // device's expiry.
    let ttl = secs("leases.ttl_s", raw.ttl_s, 120, 10, 3600)?;
    Ok(LeaseConfig {
        ttl,
        aging: secs("leases.aging_s", raw.aging_s, 600, 0, u64::MAX)?,
        keepalive: secs("leases.keepalive_s", raw.keepalive_s, 15, 1, 60)?,
        max_per_client: usize_of(ranged(
            "leases.max_per_client",
            raw.max_per_client,
            16,
            1,
            4096,
        )?),
        max_per_holder: usize_of(ranged(
            "leases.max_per_holder",
            raw.max_per_holder,
            4,
            1,
            4096,
        )?),
        max_waiters: usize_of(ranged("leases.max_waiters", raw.max_waiters, 64, 1, 4096)?),
        max_class: {
            if let Some(bad) = raw.max_class.keys().find(|c| *c != "*" && !is_client_id(c)) {
                return Err(invalid(
                    "leases.max_class",
                    format!("{bad:?} is not *, unix, ssh:<name> or tls:<common name>"),
                ));
            }
            raw.max_class.clone()
        },
    })
}

/// A client named in `allow_clients`: `unix` (a local peer, or an ssh relay without
/// `--client`), `ssh:<name>` (a relay with `--client <name>`) or `tls:<common name>`.
fn is_client_id(s: &str) -> bool {
    if s == "unix" {
        return true;
    }
    match s.split_once(':') {
        Some(("ssh", name)) => name.parse::<fleet_proto::ClientName>().is_ok(),
        Some(("tls", cn)) => !cn.is_empty() && !cn.chars().any(char::is_control),
        _ => false,
    }
}

fn parse_resource(name: &str, raw: RawResource) -> Result<Resource, ConfigError> {
    let key = |field: &str| format!("resources.{name}.{field}");
    let resource_name: ResourceName = name
        .parse()
        .map_err(|e: fleet_proto::Invalid| invalid(format!("resources.{name}"), e.to_string()))?;
    let slots = u32::try_from(ranged(&key("slots"), raw.slots, 1, 1, 64)?).unwrap_or(64);
    let mut labels = BTreeMap::new();
    for (k, v) in raw.labels {
        let label: LabelKey = k
            .parse()
            .map_err(|e: fleet_proto::Invalid| invalid(key("labels"), e.to_string()))?;
        if PLATFORM_LABELS.contains(&label.as_str()) {
            return Err(invalid(
                key("labels"),
                format!("{label} is set from the device's platform"),
            ));
        }
        let value = match v {
            toml::Value::String(s) => s,
            toml::Value::Integer(n) => n.to_string(),
            toml::Value::Float(f) => f.to_string(),
            _ => return Err(invalid(key("labels"), "values must be strings or numbers")),
        };
        if value.len() > Labels::MAX_VALUE_LEN || value.chars().any(char::is_control) {
            return Err(invalid(
                key("labels"),
                format!(
                    "the value of {label} must be at most {} bytes without control characters",
                    Labels::MAX_VALUE_LEN
                ),
            ));
        }
        labels.insert(label, value);
    }
    let mut grant_env = BTreeMap::new();
    for (var, value) in raw.grant_env {
        if GRANT_VARS.contains(&var.as_str()) {
            return Err(invalid(key("grant_env"), format!("{var} is fleetd's own")));
        }
        grant_env.insert(var, EnvTemplate::parse(&key("grant_env"), &value)?);
    }
    // The hub refuses a grant whose environment fails this check, so a config that would fail
    // it is refused here, where the operator sees why.
    let rendered: BTreeMap<String, String> = grant_env
        .iter()
        .map(|(k, v)| (k.clone(), v.render(slots - 1)))
        .chain(GRANT_VARS.iter().map(|v| ((*v).to_owned(), "0".to_owned())))
        .collect();
    check_grant_env(raw.kind, &rendered).map_err(|_| {
        let allowed: Vec<&str> = raw.kind.grant_env_names().to_vec();
        invalid(
            key("grant_env"),
            format!(
                "a {} resource may set only FLEET_LEASE_* and {:?}, none naming a credential, \
                 with values of at most 1024 bytes without control characters or a password",
                raw.kind, allowed
            ),
        )
    })?;
    if let Some(bad) = raw.allow_clients.iter().find(|c| !is_client_id(c)) {
        return Err(invalid(
            key("allow_clients"),
            format!("{bad:?} is not unix, ssh:<name> or tls:<common name>"),
        ));
    }
    let quiet = raw.kind == ResourceKind::Quiet;
    if !quiet
        && (raw.excludes.is_some()
            || raw.quiet_wait_s.is_some()
            || raw.quiet_max_hold_s.is_some()
            || raw.quiet_max_per_client.is_some())
    {
        return Err(invalid(
            key("excludes"),
            "excludes and the quiet_* keys are for a quiet resource",
        ));
    }
    // Names that are no kind are resources, checked once every resource is known.
    let excludes: Vec<Exclude> = if quiet {
        raw.excludes
            .unwrap_or_else(|| vec!["build".to_owned(), "docker".to_owned()])
            .iter()
            .map(|e| {
                if let Ok(k) = e.parse::<ResourceKind>() {
                    if k == ResourceKind::Quiet {
                        return Err(invalid(
                            key("excludes"),
                            "a quiet resource cannot exclude quiet",
                        ));
                    }
                    Ok(Exclude::Kind(k))
                } else {
                    e.parse().map(Exclude::Resource).map_err(|_| {
                        invalid(
                            key("excludes"),
                            format!("{e:?} is neither a kind nor a resource name"),
                        )
                    })
                }
            })
            .collect::<Result<_, _>>()?
    } else {
        Vec::new()
    };
    let max_hold = secs(&key("max_hold_s"), raw.max_hold_s, 86_400, 1, 30 * 86_400)?;
    // A quiet lease keeps work off the whole device, so it is held far shorter than other leases.
    let max_hold = if quiet {
        let q = secs(
            &key("quiet_max_hold_s"),
            raw.quiet_max_hold_s,
            3600,
            1,
            30 * 86_400,
        )?;
        if q > max_hold {
            return Err(invalid(
                key("quiet_max_hold_s"),
                "must not exceed max_hold_s",
            ));
        }
        q
    } else {
        max_hold
    };
    if raw.gpu.is_some() && raw.kind != ResourceKind::Gpu {
        return Err(invalid(key("gpu"), "is for a gpu resource"));
    }
    let gpu = raw
        .gpu
        .map(|g| {
            u32::try_from(ranged(&key("gpu"), Some(g), 0, 0, 1023)?)
                .map_err(|_| invalid(key("gpu"), "out of range"))
        })
        .transpose()?;
    Ok(Resource {
        name: resource_name,
        kind: raw.kind,
        slots,
        labels,
        max_hold,
        grant_env,
        allow_clients: raw.allow_clients,
        excludes,
        quiet_wait: secs(&key("quiet_wait_s"), raw.quiet_wait_s, 600, 1, 86_400)?,
        quiet_max_per_client: usize_of(ranged(
            &key("quiet_max_per_client"),
            raw.quiet_max_per_client,
            1,
            1,
            64,
        )?),
        gpu,
    })
}

/// The protocol git names for `repo` in `protocol.<name>.allow`: a local path or `file://` URL
/// is `file`, `https://` is `https`, and `ssh://` or `user@host:path` is `ssh`. Any other, such
/// as `ext::`, is refused, since only the operator's own repository is ever fetched from.
fn repo_protocol(repo: &str) -> Option<&'static str> {
    if repo.starts_with('-') || repo.chars().any(char::is_control) || repo.is_empty() {
        return None;
    }
    // `C:\repo` is a path on Windows, not the host `C`.
    if repo.starts_with('/')
        || repo.starts_with("file:///")
        || (cfg!(windows) && Path::new(repo).is_absolute())
    {
        return Some("file");
    }
    if repo.starts_with("https://") {
        return Some("https");
    }
    if repo.starts_with("ssh://") {
        return Some("ssh");
    }
    // scp-like: `host:path` or `user@host:path`, the colon before any slash.
    let (host, _) = repo.split_once(':')?;
    let host_ok = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._-".contains(&b));
    (host_ok && !repo.contains("::")).then_some("ssh")
}

/// git, where a runner names none.
#[cfg(unix)]
const GIT: &str = "/usr/bin/git";
#[cfg(windows)]
const GIT: &str = r"C:\Program Files\Git\cmd\git.exe";

/// A batch file's fixed arguments must reach it as written ([`batch_safe`]).
#[cfg(windows)]
fn check_batch_args<'a>(
    key: &str,
    exe: &Path,
    mut fixed: impl Iterator<Item = &'a str>,
) -> Result<(), ConfigError> {
    if is_batch(exe) && !fixed.all(|t| batch_safe(OsStr::new(t))) {
        return Err(invalid(
            key,
            "exe is a batch file, which cmd.exe runs, and an argument holds a character cmd.exe \
             reads as its own: % ! ^ & | < > ( ) \"",
        ));
    }
    Ok(())
}

fn parse_runner(name: &str, raw: RawRunner, resources: &[Resource]) -> Result<Runner, ConfigError> {
    let key = |field: &str| format!("runners.{name}.{field}");
    let runner_name: RunnerName = name
        .parse()
        .map_err(|e: fleet_proto::Invalid| invalid(format!("runners.{name}"), e.to_string()))?;
    let matches = raw
        .matches
        .iter()
        .map(|m| {
            m.parse::<LabelMatch>()
                .map_err(|e| invalid(key("match"), e.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if matches.len() > fleet_proto::MAX_MATCHES {
        return Err(invalid(
            key("match"),
            format!("at most {} conditions", fleet_proto::MAX_MATCHES),
        ));
    }
    // A runner with nothing to run on would queue every job until its deadline.
    let serves = |r: &Resource| {
        r.kind == raw.kind
            && matches.iter().all(|m| {
                m.accepts(r.labels.get(m.key.as_str()).map(String::as_str))
                    || PLATFORM_LABELS.contains(&m.key.as_str())
            })
    };
    if !resources.iter().any(serves) {
        return Err(invalid(
            key("kind"),
            format!("no {} resource meets the runner's match", raw.kind),
        ));
    }
    let timeout = secs(&key("timeout_s"), raw.timeout_s, 3600, 1, 604_800)?;
    // A job whose lease would stop being renewed before its timeout would be stopped early.
    if let Some(r) = resources
        .iter()
        .filter(|r| serves(r))
        .find(|r| r.max_hold < timeout)
    {
        return Err(invalid(
            key("timeout_s"),
            format!("exceeds the max_hold_s of resource {}", r.name),
        ));
    }
    let allow_refs = raw
        .allow_refs
        .unwrap_or_else(|| vec!["refs/heads/*".to_owned()]);
    if allow_refs.is_empty() || allow_refs.iter().any(|r| !allow_ref_ok(r)) {
        return Err(invalid(
            key("allow_refs"),
            "must be refs/... of [A-Za-z0-9._/-], a * only as the last component",
        ));
    }
    let mut seen = HashSet::new();
    for p in &raw.params {
        let ok = p.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
            && p.len() <= 32
            && p.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !ok || p == "workdir" || p == "commit" || !seen.insert(p.as_str()) {
            return Err(invalid(
                key("params"),
                format!(
                    "{p:?} must be a distinct [a-z][a-z0-9_]{{0,31}} other than workdir and commit"
                ),
            ));
        }
    }
    if raw.params.len() > Labels::MAX_ENTRIES {
        return Err(invalid(
            key("params"),
            format!("at most {}", Labels::MAX_ENTRIES),
        ));
    }
    let args = raw
        .args
        .iter()
        .map(|a| JobArg::parse(&key("args"), a, &raw.params))
        .collect::<Result<Vec<_>, _>>()?;
    let executable_at = |field: &str, p: PathBuf| -> Result<PathBuf, ConfigError> {
        let p = absolute(&key(field), p)?;
        let meta = std::fs::metadata(&p).map_err(|e| invalid(key(field), e.to_string()))?;
        if !executable(&meta) {
            return Err(invalid(key(field), "must be an executable regular file"));
        }
        Ok(p)
    };
    let exe = executable_at("exe", raw.exe)?;
    #[cfg(windows)]
    check_batch_args(
        &key("args"),
        &exe,
        args.iter()
            .flat_map(|a| a.0.iter())
            .filter_map(|p| match p {
                JobPiece::Text(t) => Some(t.as_str()),
                _ => None,
            }),
    )?;
    let git = executable_at("git", raw.git.unwrap_or_else(|| PathBuf::from(GIT)))?;
    let protocol = repo_protocol(&raw.repo).ok_or_else(|| {
        invalid(
            key("repo"),
            "must be an absolute path, or a file://, https://, ssh:// or user@host:path URL",
        )
    })?;
    let root = absolute(&key("workdir_root"), raw.workdir_root)?;
    let workdir_root = canonical(&root)
        .map_err(|e| invalid(key("workdir_root"), format!("{}: {e}", root.display())))?;
    if !workdir_root.is_dir() {
        return Err(invalid(
            key("workdir_root"),
            format!("{} is not a directory", root.display()),
        ));
    }
    if let Some(bad) = raw.env_allow.iter().find(|n| !is_env_name(n)) {
        return Err(invalid(
            key("env_allow"),
            format!("{bad:?} is not a variable name"),
        ));
    }
    if let Some(bad) = raw
        .env
        .keys()
        .find(|n| !is_static_env_name(n) || n.starts_with("FLEET_"))
    {
        return Err(invalid(
            key("env"),
            format!("{bad:?} is not an upper-case variable name outside FLEET_*"),
        ));
    }
    if let Some((name, _)) = raw.env.iter().find(|(_, v)| v.contains('\0')) {
        return Err(invalid(
            key("env"),
            format!("the value of {name} contains NUL"),
        ));
    }
    // An artifact travels base64 in one event-sized frame.
    let artifact_cap = (fleet_proto::MAX_EVENT_DATA / 4 * 3) as u64;
    Ok(Runner {
        name: runner_name,
        kind: raw.kind,
        matches,
        exe,
        args,
        params: raw.params,
        repo: raw.repo,
        allow_refs,
        protocol,
        workdir_root,
        git,
        submodules: raw.submodules,
        env_allow: raw.env_allow,
        env: raw.env,
        timeout,
        log_max_bytes: ranged(
            &key("log_max_bytes"),
            raw.log_max_bytes,
            16 << 20,
            4096,
            1 << 30,
        )?,
        max_artifacts: usize_of(ranged(&key("max_artifacts"), raw.max_artifacts, 16, 0, 64)?),
        artifact_max_bytes: ranged(
            &key("artifact_max_bytes"),
            raw.artifact_max_bytes,
            artifact_cap,
            1,
            artifact_cap,
        )?,
        max_queued: usize_of(ranged(&key("max_queued"), raw.max_queued, 64, 1, 4096)?),
        rlimit_nofile: ranged(&key("rlimit_nofile"), raw.rlimit_nofile, 4096, 64, u64::MAX)?,
    })
}

/// A ref pattern a runner's jobs may come from: under `refs/`, with no `..` and no character a
/// refspec gives meaning to but a `*` that is the whole last component.
fn allow_ref_ok(r: &str) -> bool {
    let Some(rest) = r.strip_prefix("refs/") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    parts.iter().enumerate().all(|(i, p)| {
        !p.is_empty()
            && *p != ".."
            && (*p == "*" && i + 1 == parts.len()
                || p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
    })
}

fn is_env_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `[A-Z_][A-Z0-9_]*`: the operator's static variables.
fn is_static_env_name(s: &str) -> bool {
    is_env_name(s) && !s.bytes().any(|b| b.is_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_workdir_is_read_by_its_text_as_windows_would() {
        let parts = |p: &str| drive_components(Path::new(p));
        let root = parts(r"C:\Program Files\work").unwrap();
        assert_eq!(root, ["c:", "program files", "work"]);
        // `..` stops at the drive's root, as Windows takes it.
        assert_eq!(parts(r"C:\work\..\..\..\x").unwrap(), ["c:", "x"]);
        assert_eq!(parts(r"c:/WORK/./a").unwrap(), ["c:", "work", "a"]);
        for refused in [
            r"C:\work\NUL",
            r"C:\work\nul.txt",
            r"C:\work\COM1",
            r"C:\work\a.",
            r"C:\work\a ",
            r"C:\work\a:stream",
            r"C:work",
            r"\\host\share\x",
            r"\\?\C:\x",
            r"\\.\pipe\x",
            r"\work",
        ] {
            assert_eq!(parts(refused), None, "{refused}");
        }
        // Another drive, or a way out of the root, is outside it.
        assert!(
            !parts(r"Z:\Program Files\work\x")
                .unwrap()
                .starts_with(&root)
        );
        assert!(
            !parts(r"C:\Program Files\work\..\other")
                .unwrap()
                .starts_with(&root)
        );
        assert!(
            parts(r"C:\PROGRAM FILES\Work\x")
                .unwrap()
                .starts_with(&root)
        );
        // An 8.3 name is another text, and is outside a root named by its long name.
        assert_eq!(
            parts(r"C:\PROGRA~1\work").unwrap(),
            ["c:", "progra~1", "work"]
        );
        assert!(!parts(r"C:\PROGRA~1\work\x").unwrap().starts_with(&root));
    }

    #[test]
    fn args_parse_placeholders_and_reject_other_braces() {
        let arg = Arg::parse("k", "--cd={workdir}/x").unwrap();
        assert_eq!(
            arg.0,
            vec![
                Piece::Text("--cd=".into()),
                Piece::Workdir,
                Piece::Text("/x".into())
            ]
        );
        for bad in ["{home}", "{model", "x}", "{}", "{{model}}"] {
            assert!(Arg::parse("k", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn serials_normalize() {
        assert_eq!(normalize_serial("00:AB:cd").as_deref(), Some("abcd"));
        assert_eq!(normalize_serial("000").as_deref(), Some("0"));
        assert_eq!(normalize_serial("xyz"), None);
        assert_eq!(normalize_serial(""), None);
    }

    #[test]
    fn env_names() {
        assert!(is_env_name("ANTHROPIC_API_KEY"));
        assert!(is_env_name("_x1"));
        assert!(!is_env_name("1X"));
        assert!(!is_env_name("A-B"));
        assert!(!is_env_name(""));
        assert!(is_static_env_name("HARNESS_HOME"));
        assert!(!is_static_env_name("harness_home"));
    }
}
