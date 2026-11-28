//! `harness lease`: a lease on a fleet resource for exactly as long as one command runs, taken
//! for the tick this runs under.
//!
//! The holder is the tick's own record, never anything the tick says: its pid, start time and
//! boot from its slot file (or, on a fleet device, from the session's tick file), its kind as
//! the priority class, its claim as the issue, and the configured repository as the project.
//! Each lease is recorded under its holder in `$HARNESS_STATE/leases/`, so the runner can
//! release what a tick still holds when the tick ends.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;
use std::time::Duration;

use fleet::lease::{Ended, Held, Want};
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

/// The keys read from the environment, else harness.env.
const KEYS: [&str; 8] = [
    "HARNESS_STATE",
    "GH_REPO",
    "TARGET_REPO",
    "TICK_BUDGET_MIN",
    "LONG_TICK_BUDGET_MIN",
    "LONG_LABEL",
    "FLEET_CONFIG",
    "LEASE_WAIT_S",
];

#[derive(clap::Args)]
#[command(after_help = "\
Reads HARNESS_STATE, GH_REPO, TARGET_REPO, TICK_BUDGET_MIN, LONG_TICK_BUDGET_MIN, LONG_LABEL,
FLEET_CONFIG and LEASE_WAIT_S from the environment, else harness.env, and the devices from
fleet.toml ($FLEET_CONFIG, else $HARNESS_INSTANCE_DIR/fleet.toml), else this host's fleetd.
`run` exits with the command's status, 75 when no lease could be had or the tick should not use
the one it got (it then pauses), 76 when the lease was lost and the command stopped, 1 on another
failure and 2 when this runs under no tick.")]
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
    /// Stop what runs under the leases slot N's tick still holds and release them: the runner
    /// does this when the tick ends.
    Release {
        #[arg(long)]
        slot: u32,
    },
}

pub fn run(args: &Args) -> ExitCode {
    let lookup = config_lookup();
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
        Sub::Release { slot } => runtime.block_on(release_slot(&lookup, *slot)),
    };
    ExitCode::from(code)
}

type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// A key from the environment, else harness.env; empty counts as unset.
fn config_lookup() -> impl Fn(&str) -> Option<String> {
    let file = harness_home()
        .map(|home| {
            crate::dashboard::env::read_keys(
                &crate::dashboard::env_path(&home, &crate::dashboard::env_nonempty),
                |key| KEYS.contains(&key),
            )
        })
        .unwrap_or_default();
    move |key: &str| {
        std::env::var(key)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| file.get(key).cloned().filter(|v| !v.is_empty()))
    }
}

fn state_dir(lookup: Lookup<'_>) -> Option<PathBuf> {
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
fn registry(lookup: Lookup<'_>) -> Result<Registry, String> {
    let env = |k: &str| match k {
        "FLEET_CONFIG" => lookup(k).map(OsString::from),
        _ => os_env(k),
    };
    match config_path(None, &env) {
        Ok(path) if path.exists() => Registry::load(&path, &env).map_err(|e| e.0),
        _ => Registry::this_host(&env).map_err(|e| e.0),
    }
}

async fn run_leased(lookup: Lookup<'_>, ask: &Ask, cmd: &[OsString]) -> u8 {
    let Some(state) = state_dir(lookup) else {
        return fail(EXIT_USAGE, "no state directory: set HARNESS_STATE");
    };
    let session_tick = os_env("FLEET_SESSION_TICK").map(PathBuf::from);
    let parent = rustix::process::getppid().map_or(0, |p| p.as_raw_nonzero().get().unsigned_abs());
    let tick = match ticks::enclosing(&state, session_tick.as_deref(), parent) {
        Ok(Some(tick)) => tick,
        Ok(None) => {
            return fail(
                EXIT_USAGE,
                "no tick above this shell: a slot file or FLEET_SESSION_TICK records none; leases are taken for a tick only",
            );
        }
        Err(e) => return fail(EXIT_USAGE, format!("reading the tick's record: {e}")),
    };
    let registry = match registry(lookup) {
        Ok(r) => r,
        Err(e) => return fail(EXIT_USAGE, e),
    };
    let Some(project) = project(lookup) else {
        return fail(
            EXIT_USAGE,
            "no project: neither GH_REPO nor TARGET_REPO names one",
        );
    };
    let priority = match tick.kind {
        Some(Kind::Landing) => Priority::Landing,
        Some(Kind::Lane) => Priority::Lane,
        Some(Kind::Work) => Priority::Work,
        Some(Kind::Supervisor) => return fail(EXIT_USAGE, "the supervisor takes no leases"),
        None => session_priority(&registry, &tick).await,
    };
    let issue = claimed_issue(&state, tick.pid);
    let holder = Holder {
        boot_id: match tick.boot_id.parse() {
            Ok(b) => b,
            Err(e) => return fail(EXIT_USAGE, format!("the tick's boot id: {e}")),
        },
        pid: tick.pid,
        start_ticks: tick.start_ticks,
        project,
        issue,
    };
    let key = match format!("{}:{}", holder.tick(), random_hex()).parse() {
        Ok(k) => k,
        Err(e) => return fail(EXIT_FAILED, format!("the request key: {e}")),
    };
    let want = Want {
        kind: ask.kind,
        matches: ask.matches.clone(),
        holder,
        priority,
        key,
        wait: ask.wait,
    };
    let devices: Vec<&fleet::registry::Device> = registry.devices.iter().collect();
    let held = match fleet::lease::acquire(&devices, registry.timeouts, &want).await {
        Ok(held) => held,
        Err(e) if e.code == ErrorCode::Busy => {
            let noted = match (lookup("GH_REPO"), issue) {
                (Some(repo), Some(n)) => note_waiting(&repo, n, tick.pid, ask.kind),
                _ => false,
            };
            return fail(
                EXIT_NO_LEASE,
                format!(
                    "waiting on {}: no slot within {}s{}; post the pause with the resume recipe and end the tick",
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
    let record = Record {
        device: held.device.name.to_string(),
        lease: held.grant.lease.clone(),
        token: held.grant.token.clone(),
        pid: None,
        start_ticks: None,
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
            format!("{why}; post the pause with the resume recipe and end the tick"),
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
                "the lease ended before the command started ({}: {}); post the pause with the resume recipe and end the tick",
                e.code, e.message
            ),
        );
    }
    run_held(held, registry.timeouts, cmd, &holder_dir, record).await
}

async fn run_held(
    held: Held<'_>,
    timeouts: fleet::registry::Timeouts,
    cmd: &[OsString],
    holder_dir: &Path,
    mut record: Record,
) -> u8 {
    let mut command = tokio::process::Command::new(&cmd[0]);
    command.args(&cmd[1..]);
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
    record.start_ticks = record.pid.and_then(ticks::start_of);
    if let Err(e) = write_record(holder_dir, &record) {
        eprintln!("harness lease: recording the command: {e}");
    }
    let ended = held.run(child, timeouts).await;
    remove_record(holder_dir, &record.lease);
    match ended {
        Ended::Exited(status) => {
            use std::os::unix::process::ExitStatusExt;
            match (status.code(), status.signal()) {
                (Some(code), _) => u8::try_from(code).unwrap_or(EXIT_FAILED),
                (None, Some(sig)) => u8::try_from(128 + sig).unwrap_or(EXIT_FAILED),
                (None, None) => EXIT_FAILED,
            }
        }
        Ended::Fenced(e) => fail(
            EXIT_FENCED,
            format!(
                "the lease was lost ({}: {}); the command was stopped",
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
    /// The command, once started.
    pid: Option<u32>,
    start_ticks: Option<u64>,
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

/// `harness lease release --slot N`: everything a slot's ended tick left under a lease.
async fn release_slot(lookup: Lookup<'_>, slot: u32) -> u8 {
    let Some(state) = state_dir(lookup) else {
        return fail(EXIT_USAGE, "no state directory: set HARNESS_STATE");
    };
    let dir = state.join("leases").join(format!("slot{slot}"));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let registry = registry(lookup).ok();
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
        if let (Some(pid), Some(start)) = (record.pid, record.start_ticks) {
            stop(pid, start).await;
        }
        if let Some(device) = registry
            .as_ref()
            .and_then(|r| r.devices.iter().find(|d| d.name.as_str() == record.device))
        {
            fleet::lease::release_once(device, &record.lease, &record.token).await;
        }
        eprintln!(
            "harness lease: released {} on {}",
            record.lease, record.device
        );
        let _ = std::fs::remove_file(&path);
    }
    let _ = std::fs::remove_dir(&dir);
    0
}

/// TERM, then KILL after a grace, to the process group a command led, if it is still the
/// process recorded.
async fn stop(pid: u32, start: u64) {
    let Some(pgid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return;
    };
    if ticks::start_of(pid) != Some(start) {
        return;
    }
    let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::TERM);
    let deadline = tokio::time::Instant::now() + STOP_GRACE;
    while tokio::time::Instant::now() < deadline && ticks::start_of(pid) == Some(start) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if ticks::start_of(pid) == Some(start) {
        let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
    }
}

static CLAIMING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"harness tick .*?pid ([0-9]+) (?:claiming|resuming)")
        .expect("a constant pattern compiles")
});

#[derive(Deserialize)]
struct Comment {
    id: u64,
    body: Option<String>,
}

/// Adds `waiting on <kind>` to the trace block of the tick's claim comment, best effort.
fn note_waiting(repo: &str, issue: u64, tick_pid: u32, kind: ResourceKind) -> bool {
    let path = format!("repos/{repo}/issues/{issue}/comments?per_page=100");
    let Ok(out) = gh::run(
        &["api", "--paginate", &path, "--jq", ".[] | {id, body}"],
        gh::Stderr::Discard,
    ) else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let pid = tick_pid.to_string();
    let claim = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<Comment>(l).ok())
        .rfind(|c| {
            c.body.as_deref().is_some_and(|b| {
                CLAIMING
                    .captures_iter(b)
                    .any(|m| m.get(1).is_some_and(|p| p.as_str() == pid))
            })
        });
    let Some(Comment {
        id,
        body: Some(body),
    }) = claim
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

fn random_hex() -> String {
    let mut bytes = [0u8; 8];
    // Uniqueness, not secrecy: the key is the tick's identity and a value no retry repeats.
    let _ = getrandom::getrandom(&mut bytes);
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{b:02x}"));
        out
    })
}
