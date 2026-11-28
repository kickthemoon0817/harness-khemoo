//! `harness ticks`: the live ticks of one harness state directory, and `harness tick-pid`: the
//! tick a tool shell runs under.
//!
//! The runner starts each tick, a local agent CLI or `fleet dispatch`, as its own child and records
//! it in `<state>/locks/slot<n>.tick` as `pid starttime bootid agent model kind` until it ends, so a
//! slot holds one tick at most; the supervisor records its own in `<state>/locks/supervisor.tick`,
//! read as slot 0. A tick on an account records its agent as `agent@account`. A tick is live while
//! its pid has the start time and boot recorded ([`crate::process`]), which a reused pid does not.
//! Only that is read, never the process's environment or descriptors: an agent CLI that marks
//! itself non-dumpable, as the release Codex CLI does, keeps both private.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::Serialize;

use crate::config::Config;
use crate::home::env_nonempty;
use crate::process;

/// A slot file holds one short line.
const SLOT_FILE_LIMIT: u64 = 1 << 10;
/// What is read of a tick file for `tick-pid`: its first line is all it holds.
const TICK_FILE_LIMIT: u64 = 512;
/// How many tick files of the locks directory are read; claims, which pile up beside them, do not
/// count toward it.
const LOCKS_LIMIT: usize = 4096;
/// How many ancestors are looked at. A process tree is far shallower; a parent pid that was reused
/// could otherwise lead the walk in a circle.
const ANCESTORS_LIMIT: usize = 4096;

#[derive(clap::Args)]
#[command(after_help = "\
Prints one tick a line, oldest first: pid, age in seconds, slot, agent (agent@account for a tick on
an account), model and kind (work, lane, landing or supervisor). Reads the ticks of --state, else
HARNESS_STATE from the environment, else from harness.env, else $HARNESS_HOME/state.")]
pub struct Args {
    /// Print a JSON document instead of lines.
    #[arg(long)]
    json: bool,
    /// The state directory whose ticks are listed.
    #[arg(long)]
    state: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Work,
    Lane,
    Landing,
    /// The supervisor: it holds no slot and claims nothing.
    Supervisor,
}

impl Kind {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "work" => Some(Self::Work),
            "lane" => Some(Self::Lane),
            "landing" => Some(Self::Landing),
            "supervisor" => Some(Self::Supervisor),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Lane => "lane",
            Self::Landing => "landing",
            Self::Supervisor => "supervisor",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Tick {
    pub pid: u32,
    pub age_s: u64,
    pub slot: u32,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub model: String,
    pub kind: Kind,
}

impl Tick {
    /// `agent`, or `agent@account`: what its usage cap counts it toward.
    pub fn key(&self) -> String {
        crate::usage::key_of(&self.agent, self.account.as_deref())
    }
}

#[derive(Serialize)]
struct Document<'a> {
    ticks: &'a [Tick],
}

pub fn run(args: &Args) -> ExitCode {
    let Some(state) = args.state.clone().or_else(|| {
        Config::load(|key| key == "HARNESS_STATE")
            .ok()
            .map(|config| config.state())
    }) else {
        eprintln!("harness ticks: no state directory: set HARNESS_STATE or pass --state");
        return ExitCode::from(2);
    };
    let ticks = match scan(&state.to_string_lossy()) {
        Ok(ticks) => ticks,
        Err(error) => {
            eprintln!("harness ticks: {error}");
            return ExitCode::from(1);
        }
    };
    if args.json {
        match serde_json::to_string(&Document { ticks: &ticks }) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("harness ticks: {error}");
                return ExitCode::from(1);
            }
        }
    } else {
        for tick in &ticks {
            println!(
                "{} {} {} {} {} {}",
                tick.pid,
                tick.age_s,
                tick.slot,
                tick.key(),
                tick.model,
                tick.kind.as_str()
            );
        }
    }
    ExitCode::SUCCESS
}

/// The live ticks recorded under `state`, oldest first.
pub fn scan(state: &str) -> io::Result<Vec<Tick>> {
    scan_in(Path::new(state))
}

/// What a slot file records.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    pid: u32,
    start_ticks: u64,
    boot_id: String,
    agent: String,
    account: Option<String>,
    model: String,
    kind: Kind,
}

impl Record {
    fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split_whitespace();
        let pid = fields.next()?.parse().ok().filter(|pid| *pid > 1)?;
        let start_ticks = fields.next()?.parse().ok()?;
        let boot_id = fields.next()?.to_owned();
        let key = fields.next()?;
        let (agent, account) = match key.split_once('@') {
            Some((agent, account)) => (agent, Some(account.to_owned())),
            None => (key, None),
        };
        let record = Self {
            pid,
            start_ticks,
            boot_id,
            agent: agent.to_owned(),
            account,
            model: fields.next()?.to_owned(),
            kind: Kind::parse(fields.next()?)?,
        };
        fields.next().is_none().then_some(record)
    }
}

fn scan_in(state: &Path) -> io::Result<Vec<Tick>> {
    let entries = match std::fs::read_dir(state.join("locks")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut boot: Option<String> = None;
    let mut found = Vec::new();
    // The supervisor, which holds no slot, records its tick beside them as slot 0.
    let slots = entries.flatten().filter_map(|entry| {
        let slot = entry.file_name().to_str().and_then(|name| match name {
            "supervisor.tick" => Some(0),
            _ => name
                .strip_prefix("slot")?
                .strip_suffix(".tick")?
                .parse::<u32>()
                .ok(),
        })?;
        Some((slot, entry))
    });
    for (slot, entry) in slots.take(LOCKS_LIMIT) {
        // The runner writes it 0600 in this user's state directory; any other file is not its.
        if !entry
            .metadata()
            .is_ok_and(|meta| meta.is_file() && owned(&meta, false))
        {
            continue;
        }
        let Some(record) = read_regular(&entry.path(), SLOT_FILE_LIMIT)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|text| Record::parse(&text))
        else {
            continue;
        };
        // Start times on Linux count from boot, so a file a crash left behind could match a new
        // process after a reboot: only this boot's records count.
        if boot.is_none() {
            boot = Some(process::boot().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "this boot's id cannot be read")
            })?);
        }
        let live = boot.as_deref() == Some(record.boot_id.as_str())
            && process::identity(record.pid)
                .is_some_and(|identity| identity.start == record.start_ticks);
        if live {
            found.push((slot, record));
        }
    }
    let mut ticks: Vec<Tick> = found
        .into_iter()
        .map(|(slot, record)| Tick {
            pid: record.pid,
            age_s: process::age_s(record.start_ticks).unwrap_or(0),
            slot,
            agent: record.agent,
            account: record.account,
            model: record.model,
            kind: record.kind,
        })
        .collect();
    ticks.sort_by(|a, b| b.age_s.cmp(&a.age_s).then(a.slot.cmp(&b.slot)));
    Ok(ticks)
}

/// Whether a file's owner is this user: the real one, or with `effective` the effective one, as
/// the shell's `-O` tests. Windows keeps no such owner here, so there every file counts.
#[cfg(unix)]
fn owned(meta: &std::fs::Metadata, effective: bool) -> bool {
    use std::os::unix::fs::MetadataExt;
    let me = if effective {
        rustix::process::geteuid()
    } else {
        rustix::process::getuid()
    };
    meta.uid() == me.as_raw()
}

#[cfg(not(unix))]
fn owned(_meta: &std::fs::Metadata, _effective: bool) -> bool {
    true
}

fn read_regular(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    crate::regular::open(path)?
        .take(limit)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A tick file's `pid start` when it is one `tick-pid` takes: a regular file of this user, not a
/// symlink, whose first line starts with a pid and a start time in digits and the boot `boot`.
/// fleetd's session file holds only those three fields; a slot file holds more.
fn tick_entry(path: &Path, boot: &str) -> Option<(String, String)> {
    let file = crate::regular::open(path).ok()?;
    if !file.metadata().is_ok_and(|meta| owned(&meta, true)) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(TICK_FILE_LIMIT).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut fields = text.lines().next()?.split_whitespace();
    let digits = |field: &str| !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit());
    let (pid, start, file_boot) = (fields.next()?, fields.next()?, fields.next()?);
    (digits(pid) && digits(start) && file_boot == boot).then(|| (pid.to_owned(), start.to_owned()))
}

/// The tick a process runs under: the first of `from` and its ancestors whose pid and start time
/// a tick file records, a slot file of `state` or the file `session_tick` names. An operator's own
/// agent CLI is recorded nowhere, so a shell under it finds none.
pub fn tick_of(state: &Path, session_tick: Option<&Path>, from: u32) -> Option<u32> {
    let boot = process::boot()?;
    let mut recorded: Vec<(String, String)> = std::fs::read_dir(state.join("locks"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            // The glob `slot*.tick`: a name, not an extension.
            entry.file_name().to_str().is_some_and(|name| {
                name.strip_prefix("slot")
                    .is_some_and(|rest| rest.as_bytes().ends_with(b".tick"))
            })
        })
        .take(LOCKS_LIMIT)
        .filter_map(|entry| tick_entry(&entry.path(), &boot))
        .collect();
    recorded.extend(session_tick.and_then(|path| tick_entry(path, &boot)));
    let mut pid = from;
    for _ in 0..ANCESTORS_LIMIT {
        if pid <= 1 {
            break;
        }
        let Some(stat) = process::stat(pid) else {
            break;
        };
        let (pid_text, start_text) = (pid.to_string(), stat.start.to_string());
        if recorded
            .iter()
            .any(|(recorded_pid, start)| *recorded_pid == pid_text && *start == start_text)
        {
            return Some(pid);
        }
        let Some(parent) = stat.parent else {
            break;
        };
        pid = parent;
    }
    None
}

/// The state directory a tick's own tools keep their records in: `HARNESS_STATE` from the
/// environment, else the harness home's. Never harness.env's: tick.sh exports the one it resolved
/// to its ticks, and a device's adapter sets one or leaves the home's, so a value the file holds
/// but no tick was given could hide a live tick's claim from a later tick.
pub fn tick_state() -> Option<PathBuf> {
    env_nonempty("HARNESS_STATE")
        .map(PathBuf::from)
        .or_else(|| crate::home::harness_home().map(|home| home.join("state")))
}

/// The tick this process's caller runs under, from `state` and fleetd's `FLEET_SESSION_TICK`.
pub fn caller_tick(state: &Path) -> Option<u32> {
    let session = env_nonempty("FLEET_SESSION_TICK").map(PathBuf::from);
    tick_of(state, session.as_deref(), process::parent_of_self())
}

#[derive(clap::Args)]
#[command(after_help = "\
Prints the pid of the tick the caller runs under: the first of its ancestors (or of PID and its
ancestors) whose pid and start time a tick file records, a slot file of $HARNESS_STATE/locks (else
$HARNESS_HOME/state/locks; never harness.env's, so every tick's tools agree on it) or the
session file fleetd names in FLEET_SESSION_TICK. A tick file counts only when it is a regular file
of this user, not a symlink. Exits 1, with an ERROR line, when none is.")]
pub struct TickPidArgs {
    /// Where the walk starts; the caller unless given.
    pid: Option<String>,
}

pub fn tick_pid(args: &TickPidArgs) -> ExitCode {
    let Some(state) = tick_state() else {
        eprintln!("harness tick-pid: no harness home: set HARNESS_HOME");
        return ExitCode::from(1);
    };
    let found = match args.pid.as_deref().map(str::parse::<u32>) {
        None => caller_tick(&state),
        Some(Ok(pid)) => {
            let session = env_nonempty("FLEET_SESSION_TICK").map(PathBuf::from);
            tick_of(&state, session.as_deref(), pid)
        }
        Some(Err(_)) => None,
    };
    let Some(pid) = found else {
        eprintln!(
            "ERROR: no ancestor is a tick that {}/locks/slot*.tick or FLEET_SESSION_TICK records",
            state.display()
        );
        return ExitCode::from(1);
    };
    println!("{pid}");
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_record_parses() {
        assert_eq!(
            Record::parse("4242 123456 b00t codex gpt-5.5 lane\n"),
            Some(Record {
                pid: 4242,
                start_ticks: 123_456,
                boot_id: "b00t".to_owned(),
                agent: "codex".to_owned(),
                account: None,
                model: "gpt-5.5".to_owned(),
                kind: Kind::Lane,
            })
        );
        let on_account = Record::parse("4242 123456 b00t claude@work opus work").unwrap();
        assert_eq!(
            (on_account.agent.as_str(), on_account.account.as_deref()),
            ("claude", Some("work"))
        );
    }

    #[test]
    fn a_malformed_slot_record_is_none() {
        for text in [
            "",
            "4242 123456 b codex gpt-5.5",
            "4242 123456 codex gpt-5.5 work",
            "x 123456 b codex m work",
            "1 123456 b codex m work",
            "4242 -1 b codex m work",
            "4242 123456 b codex m other",
            "4242 123456 b codex m work extra",
        ] {
            assert_eq!(Record::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_state_without_locks_has_no_ticks() {
        let missing = std::env::temp_dir().join(format!("ticks-none-{}", std::process::id()));
        assert_eq!(scan_in(&missing).unwrap(), []);
    }
}
