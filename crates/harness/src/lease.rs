//! `harness lease`: a lease on a fleet resource for exactly as long as one command runs, taken
//! for the tick this runs under.
//!
//! The holder is the tick's own record, never anything the tick says: its pid, start time and
//! boot from its slot file (or, on a fleet device, from the session's tick file), its kind as
//! the priority class, its claim as the issue, and the configured repository as the project.
//! Each lease is recorded under its holder in `$HARNESS_STATE/leases/`, so the runner can
//! release what a tick still holds when the tick ends.
//!
//! The command runs under a keeper, `harness lease keep`, which leads the command's process
//! group and kills the whole group once the renewer that started it is gone, however it died:
//! on Linux the parent-death signal tells it at once, elsewhere it sees its parent change
//! within a fifth of a second. So a command never outlives the renewals that fence it.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;
use std::time::Duration;

use fleet::lease::{Ended, Held, LOCAL_MARGIN, Locality, Want};
use fleet::registry::{Registry, config_path};
use fleet_proto::{
    ErrorCode, Holder, HolderToken, LabelMatch, LeaseId, Priority, ProjectName, ResourceKind,
};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::gh;
use crate::home::harness_home;
use crate::ticks::{self, Enclosing, Kind};

/// The command could not get a lease now, or should not use one it got: the tick pauses.
pub const EXIT_NO_LEASE: u8 = 75;
/// The lease was lost and the command stopped before the slot could be another's.
pub const EXIT_FENCED: u8 = 76;
const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
/// What a tick keeps for its wrap-up when the budget is checked against `--expect`.
const WRAP_UP_S: u64 = 300;
/// How long the runner gives a command it stops at a tick's end before it kills it.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How often the keeper looks at its parent where no parent-death signal exists.
const KEEP_POLL: Duration = Duration::from_millis(200);
/// How long the keeper waits to be told the device has its group, past any renewal's time.
const KEEP_GO_WAIT: Duration = Duration::from_secs(120);

/// What the holder's identity and the fleet's caps come from: harness.env first, so a tick
/// cannot pick its state directory or repository, and with them its slot record and project,
/// nor lift `QUIET_HOSTS_MAX`, from its environment.
pub(crate) const IDENTITY_KEYS: [&str; 4] =
    ["HARNESS_STATE", "GH_REPO", "TARGET_REPO", "QUIET_HOSTS_MAX"];

/// The keys read, the identity keys from harness.env first, the rest from the environment
/// first.
const KEYS: [&str; 10] = [
    "HARNESS_STATE",
    "GH_REPO",
    "TARGET_REPO",
    "TICK_BUDGET_MIN",
    "LONG_TICK_BUDGET_MIN",
    "LONG_LABEL",
    "FLEET_CONFIG",
    "LEASE_WAIT_S",
    "QUIET_HOSTS_MAX",
    "PLACE_LOCAL_MARGIN",
];

#[derive(clap::Args)]
#[command(after_help = "\
Reads HARNESS_STATE, GH_REPO and TARGET_REPO from harness.env, else the environment;
TICK_BUDGET_MIN, LONG_TICK_BUDGET_MIN, LONG_LABEL, FLEET_CONFIG, LEASE_WAIT_S and
PLACE_LOCAL_MARGIN from the environment, else harness.env; and the devices from fleet.toml
($FLEET_CONFIG, else $HARNESS_INSTANCE_DIR/fleet.toml), else this host's fleetd. `run` exits with
the command's status. When no lease could be had, or the tick should not use the one it got, it
writes a line starting `harness lease: pause:` to stderr and exits 75; when the lease was lost and
the command stopped, `harness lease: fenced:` and 76. Those lines, not the codes, tell its own
outcomes from a command's. It exits 1 on another failure and 2 when it runs under no tick.")]
pub struct Args {
    #[command(subcommand)]
    command: Sub,
}

#[derive(clap::Subcommand)]
enum Sub {
    /// Run a command under a lease of one slot of a matching resource, renewing it while the
    /// command runs and releasing it when the command ends.
    Run {
        /// The resource kind: gpu, cpu, docker, build or quiet.
        #[arg(long, default_value = "gpu")]
        kind: ResourceKind,
        /// A condition on the resource's labels, `key=value`, `key>=N` or `key<=N`; repeatable.
        #[arg(long = "match", value_name = "COND")]
        matches: Vec<LabelMatch>,
        /// Seconds to wait for a slot; else `LEASE_WAIT_S`, else 300.
        #[arg(long, value_name = "S")]
        wait: Option<u64>,
        /// How long the command is expected to run, in seconds: refused when the tick's budget
        /// has less left, its wrap-up kept.
        #[arg(long, value_name = "S")]
        expect: Option<u64>,
        #[arg(last = true, required = true, value_name = "CMD")]
        cmd: Vec<OsString>,
    },
    /// Stop what runs under leases and release them: those slot N's tick still holds, which the
    /// runner does when the tick ends, or with `--gone` those whose renewer is gone, which
    /// `run` does first, on a fleet device included.
    Release {
        #[arg(long, required_unless_present = "gone", conflicts_with = "gone")]
        slot: Option<u32>,
        #[arg(long)]
        gone: bool,
    },
    /// Internal: lead the command's process group, start the command once file GO exists, and
    /// kill the group once process PARENT is gone.
    #[command(hide = true)]
    Keep {
        #[arg(long)]
        parent: u32,
        #[arg(long)]
        go: PathBuf,
        #[arg(last = true, required = true, value_name = "CMD")]
        cmd: Vec<OsString>,
    },
}

pub fn run(args: &Args) -> ExitCode {
    let lookup = config_lookup();
    // A current-thread runtime, so the keeper is spawned from the process's main thread: the
    // keeper's parent-death signal fires when the thread that spawned it ends, and only the
    // main thread lives exactly as long as the renewer. A multi-threaded runtime would kill the
    // command whenever a worker thread retired.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("harness lease: {e}");
            return ExitCode::from(EXIT_FAILED);
        }
    };
    let code = match &args.command {
        Sub::Run {
            kind,
            matches,
            wait,
            expect,
            cmd,
        } => {
            let wait = wait
                .or_else(|| lookup("LEASE_WAIT_S").and_then(|v| v.trim().parse().ok()))
                .unwrap_or(300);
            let ask = Ask {
                kind: *kind,
                matches: matches.clone(),
                wait: Duration::from_secs(wait),
                expect: *expect,
            };
            runtime.block_on(run_leased(&lookup, &ask, cmd))
        }
        Sub::Release { slot, gone } => runtime.block_on(release(&lookup, *slot, *gone)),
        Sub::Keep { parent, go, cmd } => runtime.block_on(keep(*parent, go, cmd)),
    };
    ExitCode::from(code)
}

pub(crate) type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// A key from harness.env for the identity keys, else the environment, and the other way
/// round for the rest; empty counts as unset.
pub(crate) fn config_lookup() -> impl Fn(&str) -> Option<String> {
    let config = crate::config::Config::load(|key| KEYS.contains(&key)).ok();
    move |key: &str| {
        let from_env = || crate::config::env_nonempty(key);
        let from_file = || config.as_ref().and_then(|config| config.file(key));
        if IDENTITY_KEYS.contains(&key) {
            from_file().or_else(from_env)
        } else {
            from_env().or_else(from_file)
        }
    }
}

pub(crate) fn state_dir(lookup: Lookup<'_>) -> Option<PathBuf> {
    lookup("HARNESS_STATE")
        .map(PathBuf::from)
        .or_else(|| harness_home().map(|h| h.join("state")))
}

struct Ask {
    kind: ResourceKind,
    matches: Vec<LabelMatch>,
    wait: Duration,
    expect: Option<u64>,
}

fn fail(code: u8, message: impl std::fmt::Display) -> u8 {
    eprintln!("harness lease: {message}");
    code
}

fn os_env(k: &str) -> Option<OsString> {
    std::env::var_os(k)
}

/// The devices: fleet.toml when there is one, else this host's fleetd.
pub(crate) fn registry(lookup: Lookup<'_>) -> Result<Registry, String> {
    let env = |k: &str| match k {
        "FLEET_CONFIG" => lookup(k).map(OsString::from),
        _ => os_env(k),
    };
    match config_path(None, &env) {
        Ok(path) if path.exists() => Registry::load(&path, &env).map_err(|e| e.0),
        _ => Registry::this_host(&env).map_err(|e| e.0),
    }
}

/// How this host's devices weigh in placement: the live ticks of every project's slot files on
/// this host ([`crate::host::states`]) but the one asking, and `PLACE_LOCAL_MARGIN`, else
/// [`LOCAL_MARGIN`].
pub(crate) fn locality(lookup: Lookup<'_>, state: &Path, asking: u32) -> Locality {
    let env = |k: &str| crate::config::env_nonempty(k);
    let states = crate::host::states(&env, state).unwrap_or_else(|_| vec![state.to_path_buf()]);
    let others = states
        .iter()
        .flat_map(|s| ticks::scan(&s.to_string_lossy()).unwrap_or_default())
        .filter(|t| t.pid != asking)
        .count();
    let margin = lookup("PLACE_LOCAL_MARGIN")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|m| m.is_finite() && *m >= 0.0)
        .unwrap_or(LOCAL_MARGIN);
    Locality {
        ticks: u32::try_from(others).unwrap_or(u32::MAX),
        margin,
    }
}

/// The tick a lease or job is for, from its own record: never what the tick says.
pub(crate) struct Identity {
    pub state: PathBuf,
    pub tick: Enclosing,
    pub registry: Registry,
    pub holder: Holder,
    pub priority: Priority,
    pub issue: Option<u64>,
    pub key: fleet_proto::IdempotencyKey,
}

/// The identity of the tick this runs under, or the exit code and message that refuse it.
pub(crate) async fn identity(lookup: Lookup<'_>) -> Result<Identity, (u8, String)> {
    let Some(state) = state_dir(lookup) else {
        return Err((EXIT_USAGE, "no state directory: set HARNESS_STATE".into()));
    };
    let session_tick = os_env("FLEET_SESSION_TICK").map(PathBuf::from);
    let parent = rustix::process::getppid().map_or(0, |p| p.as_raw_nonzero().get().unsigned_abs());
    let tick = match ticks::enclosing(&state, session_tick.as_deref(), parent) {
        Ok(Some(tick)) => tick,
        Ok(None) => {
            return Err((
                EXIT_USAGE,
                "no tick above this shell: a slot file or FLEET_SESSION_TICK records none; leases and jobs are taken for a tick only".into(),
            ));
        }
        Err(e) => return Err((EXIT_USAGE, format!("reading the tick's record: {e}"))),
    };
    let registry = registry(lookup).map_err(|e| (EXIT_USAGE, e))?;
    let Some(project) = project(lookup) else {
        return Err((
            EXIT_USAGE,
            "no project: neither GH_REPO nor TARGET_REPO names one".into(),
        ));
    };
    let priority = match tick.kind {
        Some(Kind::Landing) => Priority::Landing,
        Some(Kind::Lane) => Priority::Lane,
        Some(Kind::Work) => Priority::Work,
        Some(Kind::Supervisor) => {
            return Err((EXIT_USAGE, "the supervisor takes no leases nor jobs".into()));
        }
        None => session_priority(&registry, &tick).await,
    };
    let issue = claimed_issue(&state, tick.pid);
    let holder = Holder {
        boot_id: tick
            .boot_id
            .parse()
            .map_err(|e| (EXIT_USAGE, format!("the tick's boot id: {e}")))?,
        pid: tick.pid,
        start_ticks: tick.start_ticks,
        project,
        issue,
    };
    let random = random_hex().ok_or((EXIT_FAILED, "the OS random source failed".to_owned()))?;
    let key = format!("{}:{random}", holder.tick())
        .parse()
        .map_err(|e| (EXIT_FAILED, format!("the request key: {e}")))?;
    Ok(Identity {
        state,
        tick,
        registry,
        holder,
        priority,
        issue,
        key,
    })
}

async fn run_leased(lookup: Lookup<'_>, ask: &Ask, cmd: &[OsString]) -> u8 {
    if let Some(state) = state_dir(lookup) {
        // What earlier commands left under leases whose renewer died goes first.
        release_gone(&state, registry(lookup).ok().as_ref()).await;
    }
    let Identity {
        state,
        tick,
        registry,
        holder,
        priority,
        issue,
        key,
    } = match identity(lookup).await {
        Ok(id) => id,
        Err((code, message)) => return fail(code, message),
    };
    let want = Want {
        kind: ask.kind,
        matches: ask.matches.clone(),
        holder,
        priority,
        key,
        wait: ask.wait,
        quiet_hosts_max: lookup("QUIET_HOSTS_MAX").and_then(|v| v.trim().parse().ok()),
        local: locality(lookup, &state, tick.pid),
    };
    let devices: Vec<&fleet::registry::Device> = registry.devices.iter().collect();
    let asked = std::time::Instant::now();
    let kept = |of, held: Option<&Held<'_>>, busy_s| crate::records::Record {
        at: crate::records::now(),
        of,
        kind: ask.kind.to_string(),
        device: held.map(|h| h.device.name.to_string()),
        resource: held.map(|h| h.grant.resource.to_string()),
        runner: None,
        project: want.holder.project.to_string(),
        issue,
        wait_s: 0,
        busy_s,
    };
    let held = match fleet::lease::acquire(&devices, registry.timeouts, &want).await {
        Ok(held) => held,
        Err(e) if e.code == ErrorCode::Busy => {
            let mut unserved = kept(crate::records::Of::Unserved, None, 0);
            unserved.wait_s = asked.elapsed().as_secs();
            crate::records::append(&state, &unserved);
            let noted = match (lookup("GH_REPO"), issue) {
                (Some(repo), Some(n)) => note_waiting(&repo, n, tick.pid, ask.kind),
                _ => false,
            };
            return fail(
                EXIT_NO_LEASE,
                format!(
                    "pause: waiting on {}: no slot within {}s{}; post the pause with the resume recipe and end the tick",
                    ask.kind,
                    ask.wait.as_secs(),
                    if noted {
                        ", noted on the claim comment"
                    } else {
                        ""
                    }
                ),
            );
        }
        Err(e) => return fail(EXIT_FAILED, format!("{}: {}", e.code, e.message)),
    };
    let holder_dir = holder_dir(&state, &tick);
    let me = std::process::id();
    let record = Record {
        device: held.device.name.to_string(),
        lease: held.grant.lease.clone(),
        token: held.grant.token.clone(),
        pid: None,
        start_ticks: None,
        renewer: me,
        renewer_start: crate::process::start_of(me),
    };
    if let Err(e) = write_record(&holder_dir, &record) {
        let mut held = held;
        held.release().await;
        return fail(EXIT_FAILED, format!("recording the lease: {e}"));
    }
    eprintln!(
        "harness lease: {} {} slot {} generation {}",
        held.device.name, held.grant.resource, held.grant.slot, held.grant.generation
    );
    if let Some(why) = refuse_after_grant(lookup, &tick, issue, ask.expect) {
        let mut held = held;
        held.release().await;
        remove_record(&holder_dir, &record.lease);
        return fail(
            EXIT_NO_LEASE,
            format!("pause: {why}; post the pause with the resume recipe and end the tick"),
        );
    }
    // The checks above can take a while; the command starts with the whole TTL ahead.
    let mut held = held;
    if let Err(e) = held.refresh(registry.timeouts).await {
        held.release().await;
        remove_record(&holder_dir, &record.lease);
        return fail(
            EXIT_NO_LEASE,
            format!(
                "pause: the lease ended before the command started ({}: {}); post the pause with the resume recipe and end the tick",
                e.code, e.message
            ),
        );
    }
    let mut lease = kept(crate::records::Of::Lease, Some(&held), 0);
    lease.wait_s = asked.elapsed().as_secs();
    let started = std::time::Instant::now();
    let code = run_held(held, registry.timeouts, cmd, &holder_dir, record).await;
    lease.at = crate::records::now();
    lease.busy_s = started.elapsed().as_secs();
    crate::records::append(&state, &lease);
    code
}

async fn run_held(
    held: Held<'_>,
    timeouts: fleet::registry::Timeouts,
    cmd: &[OsString],
    holder_dir: &Path,
    mut record: Record,
) -> u8 {
    // The keeper is this binary, and leads the group the command runs in.
    let me = match std::env::current_exe() {
        Ok(me) => me,
        Err(e) => {
            let mut held = held;
            held.release().await;
            remove_record(holder_dir, &record.lease);
            return fail(EXIT_FAILED, format!("finding this binary: {e}"));
        }
    };
    // The keeper starts the command only once this file exists, which it does once the device
    // has the command's group.
    let go = holder_dir.join(format!("{}.go", record.lease));
    let _ = std::fs::remove_file(&go);
    let mut command = tokio::process::Command::new(me);
    command
        .args([
            "lease",
            "keep",
            "--parent",
            &std::process::id().to_string(),
            "--go",
        ])
        .arg(&go)
        .arg("--")
        .args(cmd);
    let child = match fleet::lease::spawn(command, &held) {
        Ok(c) => c,
        Err(e) => {
            let mut held = held;
            held.release().await;
            remove_record(holder_dir, &record.lease);
            return fail(
                EXIT_FAILED,
                format!("starting {}: {e}", cmd[0].to_string_lossy()),
            );
        }
    };
    record.pid = child.id();
    record.start_ticks = record.pid.and_then(crate::process::start_of);
    if let Err(e) = write_record(holder_dir, &record) {
        eprintln!("harness lease: recording the command: {e}");
    }
    let ended = held
        .run(child, timeouts, || {
            if let Err(e) = write_go(&go) {
                eprintln!("harness lease: starting the command: {e}");
            }
        })
        .await;
    let _ = std::fs::remove_file(&go);
    remove_record(holder_dir, &record.lease);
    match ended {
        // The keeper passes the command's exit on as a code, even a signal's; it dies of a
        // signal only when something killed it, and with it its group's watch.
        Ended::Exited(status) => {
            use std::os::unix::process::ExitStatusExt;
            match (status.code(), status.signal()) {
                (Some(code), _) => u8::try_from(code).unwrap_or(EXIT_FAILED),
                (None, Some(sig)) => fail(
                    EXIT_FENCED,
                    format!(
                        "fenced: the keeper was killed by signal {sig}; the command's group was stopped"
                    ),
                ),
                (None, None) => EXIT_FAILED,
            }
        }
        Ended::Fenced(e) => fail(
            EXIT_FENCED,
            format!(
                "fenced: the lease was lost ({}: {}); the command was stopped",
                e.code, e.message
            ),
        ),
    }
}

/// Why a granted lease should not be used: the agent's usage windows at their stand-down
/// point, or less budget left than the command is expected to take.
fn refuse_after_grant(
    lookup: Lookup<'_>,
    tick: &Enclosing,
    issue: Option<u64>,
    expect: Option<u64>,
) -> Option<String> {
    if let Some(home) = harness_home() {
        let check = home.join("libexec/usage-ok.sh");
        if check.is_file() {
            match std::process::Command::new(&check).status() {
                Ok(s) if s.success() => {}
                Ok(s) => return Some(format!("usage-ok.sh exited {}", s.code().unwrap_or(-1))),
                Err(e) => return Some(format!("usage-ok.sh did not run: {e}")),
            }
        }
    }
    let expect = expect?;
    let number = |k: &str, d: u64| lookup(k).and_then(|v| v.trim().parse().ok()).unwrap_or(d);
    let long_label = lookup("LONG_LABEL").unwrap_or_else(|| "ai:long".to_owned());
    let long = match (lookup("GH_REPO"), issue) {
        (Some(repo), Some(n)) => has_label(&repo, n, &long_label),
        _ => false,
    };
    let budget_s = 60
        * if long {
            number("LONG_TICK_BUDGET_MIN", 240)
        } else {
            number("TICK_BUDGET_MIN", 120)
        };
    let left = budget_s
        .saturating_sub(tick.age_s)
        .saturating_sub(WRAP_UP_S);
    (expect > left).then(|| {
        format!(
            "the command is expected to take {expect}s and the tick has {left}s of budget left before its wrap-up"
        )
    })
}

/// The project a lease is for: the repository's name.
fn project(lookup: Lookup<'_>) -> Option<ProjectName> {
    let from_repo = lookup("GH_REPO").and_then(|r| r.rsplit('/').next().map(str::to_owned));
    let from_target = || {
        lookup("TARGET_REPO").and_then(|t| {
            Path::new(&t)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
    };
    from_repo
        .and_then(|n| n.parse().ok())
        .or_else(|| from_target().and_then(|n| n.parse().ok()))
}

/// A tick fleetd started is a landing when its dispatch said so, else work: the runner on the
/// hub labels only landing ticks. Only fleetd's own record of the session counts, and only when
/// its process is the tick: neither the environment nor a file the tick could write decides it.
async fn session_priority(registry: &Registry, tick: &Enclosing) -> Priority {
    let Some(session) = tick.session.as_deref() else {
        return Priority::Work;
    };
    for device in registry
        .devices
        .iter()
        .filter(|d| fleet::lease::is_local(d))
    {
        let Ok(mut client) =
            fleet::client::Client::connect(device, registry.timeouts, fleet_proto::Role::Monitor)
                .await
        else {
            continue;
        };
        if let Ok((sessions, _)) = client.sessions().await
            && let Some(s) = sessions.iter().find(|s| {
                s.id.as_str() == session && s.state.is_running() && s.pid == Some(tick.pid)
            })
        {
            return if s.labels.get("tick") == Some("landing") {
                Priority::Landing
            } else {
                Priority::Work
            };
        }
    }
    Priority::Work
}

/// The issue the tick's claim names: `locks/claim.<N>`, `N pid since`.
fn claimed_issue(state: &Path, tick_pid: u32) -> Option<u64> {
    let entries = std::fs::read_dir(state.join("locks")).ok()?;
    for entry in entries.take(4096).flatten() {
        let name = entry.file_name();
        let Some(n) = name
            .to_str()
            .and_then(|n| n.strip_prefix("claim."))
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        let Ok(text) = crate::dashboard::files::read_text(&entry.path()) else {
            continue;
        };
        let mut fields = text.split_whitespace();
        if fields.next().and_then(|f| f.parse::<u64>().ok()) == Some(n)
            && fields.next().and_then(|f| f.parse::<u32>().ok()) == Some(tick_pid)
        {
            return Some(n);
        }
    }
    None
}

/// What host state keeps of a lease, under its holder.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    device: String,
    lease: LeaseId,
    token: HolderToken,
    /// The keeper that leads the command's group, once started.
    pid: Option<u32>,
    start_ticks: Option<u64>,
    /// The `harness lease run` that renews it: once it is gone, so is the lease.
    renewer: u32,
    renewer_start: Option<u64>,
}

fn holder_dir(state: &Path, tick: &Enclosing) -> PathBuf {
    let name = match tick.slot {
        Some(slot) => format!("slot{slot}"),
        None => format!("tick-{}-{}", tick.pid, tick.start_ticks),
    };
    state.join("leases").join(name)
}

fn write_record(dir: &Path, record: &Record) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let path = dir.join(format!("{}.json", record.lease));
    let tmp = dir.join(format!("{}.json.tmp", record.lease));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(record).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, &path)
}

fn remove_record(dir: &Path, lease: &LeaseId) {
    let _ = std::fs::remove_file(dir.join(format!("{lease}.json")));
    let _ = std::fs::remove_dir(dir);
}

/// `harness lease release`: with `slot`, everything a slot's ended tick left under a lease;
/// with `gone`, what every holder left whose renewer is gone.
async fn release(lookup: Lookup<'_>, slot: Option<u32>, gone: bool) -> u8 {
    let Some(state) = state_dir(lookup) else {
        return fail(EXIT_USAGE, "no state directory: set HARNESS_STATE");
    };
    let registry = registry(lookup).ok();
    if gone {
        return release_gone(&state, registry.as_ref()).await;
    }
    let Some(slot) = slot else { return EXIT_USAGE };
    let dir = state.join("leases").join(format!("slot{slot}"));
    release_in(&dir, registry.as_ref(), |_| true).await
}

/// Releases the records of every holder directory whose renewer is gone.
async fn release_gone(state: &Path, registry: Option<&Registry>) -> u8 {
    let Ok(holders) = std::fs::read_dir(state.join("leases")) else {
        return 0;
    };
    let mut code = 0;
    for holder in holders.take(256).flatten() {
        let gone = |r: &Record| {
            r.renewer_start
                .is_none_or(|s| crate::process::start_of(r.renewer) != Some(s))
        };
        code = code.max(release_in(&holder.path(), registry, gone).await);
    }
    code
}

/// Stops the command of each record in `dir` that `pick` takes, and releases its lease once
/// the command's whole group is gone. A group that will not go keeps its record, and on its
/// own device fleetd keeps its slot held while it runs, so it is never another's meanwhile.
async fn release_in(dir: &Path, registry: Option<&Registry>, pick: impl Fn(&Record) -> bool) -> u8 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut code = 0;
    for entry in entries.take(256).flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let Some(record) = crate::dashboard::files::read_text(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Record>(&t).ok())
        else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        if !pick(&record) {
            continue;
        }
        if let (Some(pid), Some(start)) = (record.pid, record.start_ticks)
            && !stop(pid, start).await
        {
            eprintln!(
                "harness lease: the command of {} still runs after KILL; its lease is kept",
                record.lease
            );
            code = EXIT_FAILED;
            continue;
        }
        if let Some(device) =
            registry.and_then(|r| r.devices.iter().find(|d| d.name.as_str() == record.device))
        {
            fleet::lease::release_once(device, &record.lease, &record.token).await;
        }
        eprintln!(
            "harness lease: released {} on {}",
            record.lease, record.device
        );
        let _ = std::fs::remove_file(&path);
    }
    let _ = std::fs::remove_dir(dir);
    code
}

/// Stops the process group the keeper `pid` led: TERM, a grace, then KILL, and waits for every
/// member to go. `true` once none is left. While any member lives the group's id cannot be
/// reused, so a group still there is the command's; a leader running with another start time
/// is a reused pid, and the command's group is gone.
async fn stop(pid: u32, start: u64) -> bool {
    let Some(pgid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return true;
    };
    if crate::process::start_of(pid).is_some_and(|s| s != start) {
        return true;
    }
    let alive = || {
        !matches!(
            rustix::process::test_kill_process_group(pgid),
            Err(rustix::io::Errno::SRCH)
        )
    };
    for signal in [rustix::process::Signal::TERM, rustix::process::Signal::KILL] {
        if !alive() {
            return true;
        }
        let _ = rustix::process::kill_process_group(pgid, signal);
        let deadline = tokio::time::Instant::now() + STOP_GRACE;
        while tokio::time::Instant::now() < deadline && alive() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    !alive()
}

/// Creates the keeper's go file, mode 0600.
fn write_go(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map(drop)
}

/// `harness lease keep`: once `go` exists, runs `cmd` in this process's group, which it leads,
/// mirrors its exit, and kills the whole group, itself included, once `parent`, the renewer,
/// is no longer its parent. TERM, INT and HUP are caught, so the keeper outlives a signal its
/// command gets, as the group does, and goes on watching.
async fn keep(parent: u32, go: &Path, cmd: &[OsString]) -> u8 {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut usr1), Ok(mut term), Ok(mut int), Ok(mut hup)) = (
        signal(SignalKind::user_defined1()),
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::hangup()),
    ) else {
        kill_own_group();
        return EXIT_FAILED;
    };
    // The kernel's word on the parent's death, at once, where there is one. It is caught above,
    // and the parent is checked after it is set, so a parent that died before is noticed too.
    #[cfg(target_os = "linux")]
    let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::USR1));
    let parent_is = || {
        rustix::process::getppid()
            .is_some_and(|p| p.as_raw_nonzero().get().unsigned_abs() == parent)
    };
    if !parent_is() {
        kill_own_group();
        return EXIT_FAILED;
    }
    // The device must know this group before the command can do anything under the lease.
    let deadline = tokio::time::Instant::now() + KEEP_GO_WAIT;
    while !go.exists() {
        if !parent_is() || tokio::time::Instant::now() >= deadline {
            kill_own_group();
            return EXIT_FAILED;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = std::fs::remove_file(go);
    let mut child = match tokio::process::Command::new(&cmd[0])
        .args(&cmd[1..])
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("harness lease: starting {}: {e}", cmd[0].to_string_lossy());
            return 127;
        }
    };
    let mut poll = tokio::time::interval(KEEP_POLL);
    loop {
        tokio::select! {
            status = child.wait() => {
                use std::os::unix::process::ExitStatusExt;
                return match status.map(|s| (s.code(), s.signal())) {
                    Ok((Some(code), _)) => u8::try_from(code).unwrap_or(EXIT_FAILED),
                    Ok((None, Some(sig))) => u8::try_from(128 + sig).unwrap_or(EXIT_FAILED),
                    _ => EXIT_FAILED,
                };
            }
            _ = usr1.recv() => kill_own_group(),
            _ = poll.tick() => {
                if !parent_is() {
                    kill_own_group();
                }
            }
            _ = term.recv() => {}
            _ = int.recv() => {}
            _ = hup.recv() => {}
        }
    }
}

fn kill_own_group() {
    let _ = rustix::process::kill_process_group(
        rustix::process::getpgrp(),
        rustix::process::Signal::KILL,
    );
}

static CLAIMING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"harness tick .*?pid ([0-9]+) (?:claiming|resuming)")
        .expect("a constant pattern compiles")
});

/// An issue comment as `gh issue view --json comments` gives it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    url: String,
    body: Option<String>,
    /// Whether the token's own account wrote it. Required: without it no comment is known to be
    /// the tick's.
    viewer_did_author: bool,
}

/// The REST id and body of the newest comment the token's own account wrote whose claim line names
/// `pid`, from `gh`'s comments one JSON object a line. Anyone can comment on a public repository,
/// and a token with admin rights may edit any comment, so a stranger's copy of the line is never
/// the one picked.
fn own_claim(lines: &str, pid: &str) -> Option<(u64, String)> {
    let comments: Vec<Comment> = lines
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .ok()?;
    comments
        .into_iter()
        .filter(|c| c.viewer_did_author)
        .filter_map(|c| {
            let id = c.url.rsplit_once("#issuecomment-")?.1.parse().ok()?;
            let body = c.body?;
            CLAIMING
                .captures_iter(&body)
                .any(|m| m.get(1).is_some_and(|p| p.as_str() == pid))
                .then_some((id, body))
        })
        .next_back()
}

/// Adds `waiting on <kind>` to the trace block of the tick's claim comment, best effort.
fn note_waiting(repo: &str, issue: u64, tick_pid: u32, kind: ResourceKind) -> bool {
    let number = issue.to_string();
    let Ok(out) = gh::run(
        &[
            "issue",
            "view",
            &number,
            "--repo",
            repo,
            "--json",
            "comments",
            "--jq",
            ".comments[] | {url, body, viewerDidAuthor}",
        ],
        gh::Stderr::Discard,
    ) else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let Some((id, body)) = own_claim(&String::from_utf8_lossy(&out.stdout), &tick_pid.to_string())
    else {
        return false;
    };
    let note = format!("waiting on {kind}");
    if body.contains(&note) {
        return true;
    }
    let Some(at) = body.rfind("</details>") else {
        return false;
    };
    let edited = format!("{}{note}\n{}", &body[..at], &body[at..]);
    let field = format!("body={edited}");
    gh::run(
        &[
            "api",
            "-X",
            "PATCH",
            &format!("repos/{repo}/issues/comments/{id}"),
            "-f",
            &field,
        ],
        gh::Stderr::Discard,
    )
    .is_ok_and(|o| o.status.success())
}

fn has_label(repo: &str, issue: u64, label: &str) -> bool {
    gh::run(
        &[
            "api",
            &format!("repos/{repo}/issues/{issue}"),
            "--jq",
            ".labels[].name",
        ],
        gh::Stderr::Discard,
    )
    .is_ok_and(|o| {
        o.status.success()
            && String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l == label)
    })
}

/// Eight bytes from the OS's random source, as hex; `None` when it fails, since a key of
/// zeros would name every other failed request's lease too.
pub(crate) fn random_hex() -> Option<String> {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes).ok()?;
    Some(bytes.iter().fold(String::new(), |mut out, b| {
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{b:02x}"));
        out
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment_line(id: u64, own: bool, pid: &str) -> String {
        serde_json::json!({
            "url": format!("https://github.com/example-org/example-repo/issues/42#issuecomment-{id}"),
            "body": format!("Claimed.\n<details><summary>Harness trace</summary>\nharness tick 2026-01-01T00:00:00Z pid {pid} claiming\n</details>"),
            "viewerDidAuthor": own,
        })
        .to_string()
    }

    #[test]
    fn a_strangers_copy_of_the_claim_line_is_never_picked() {
        let lines = [
            comment_line(555, true, "4242"),
            comment_line(666, false, "4242"),
        ]
        .join("\n");
        assert_eq!(own_claim(&lines, "4242").map(|(id, _)| id), Some(555));
        assert_eq!(own_claim(&comment_line(666, false, "4242"), "4242"), None);
    }

    #[test]
    fn a_gh_that_does_not_say_who_wrote_a_comment_picks_none() {
        let line = comment_line(555, true, "4242").replace(",\"viewerDidAuthor\":true", "");
        assert!(!line.contains("viewerDidAuthor"), "{line}");
        assert_eq!(own_claim(&line, "4242"), None);
    }

    #[test]
    fn the_newest_own_claim_naming_the_pid_is_picked() {
        let lines = [
            comment_line(555, true, "4242"),
            comment_line(556, true, "4243"),
            comment_line(557, true, "4242"),
        ]
        .join("\n");
        assert_eq!(own_claim(&lines, "4242").map(|(id, _)| id), Some(557));
    }

    #[test]
    fn the_local_margin_is_read_and_a_bad_one_ignored() {
        let state = Path::new("/nonexistent/state");
        let margin = |v: &str| {
            let v = v.to_owned();
            locality(
                &move |k| (k == "PLACE_LOCAL_MARGIN").then(|| v.clone()),
                state,
                1,
            )
            .margin
        };
        assert!((margin(" 2.5 ") - 2.5).abs() < f64::EPSILON);
        assert!(margin("0").abs() < f64::EPSILON);
        for bad in ["-1", "NaN", "inf", "many"] {
            assert!((margin(bad) - LOCAL_MARGIN).abs() < f64::EPSILON, "{bad}");
        }
        assert_eq!(locality(&|_| None, state, 1), Locality::default());
    }
}
