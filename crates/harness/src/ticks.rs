//! `harness ticks`: the live ticks of one harness state directory.
//!
//! The runner starts each tick, a local agent CLI or `fleet dispatch`, as its own child and records
//! it in `<state>/locks/slot<n>.tick` as `pid starttime bootid agent model kind` until it ends, so a
//! slot holds one tick at most; the supervisor records its own in `<state>/locks/supervisor.tick`,
//! read as slot 0. A tick on an account records its agent as `agent@account`. A tick is live while
//! this boot's `/proc/<pid>/stat` gives the same start time, which a reused pid does not. Only `stat` is read, never the process's environment or
//! descriptors: an agent CLI that marks itself non-dumpable, as the release Codex CLI does, keeps
//! both private.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::Serialize;

use crate::home::{env_nonempty, harness_home};

const STAT_LIMIT: u64 = 4 << 10;
/// A slot file holds one short line.
const SLOT_FILE_LIMIT: u64 = 1 << 10;
/// How many entries of the locks directory are looked at.
const LOCKS_LIMIT: usize = 4096;

#[derive(clap::Args)]
#[command(after_help = "\
Prints one tick a line, oldest first: pid, age in seconds, slot, agent (agent@account for a tick on
an account), model and kind (work, lane, landing or supervisor). Reads the ticks of --state, else $HARNESS_STATE, else $HARNESS_HOME/state.")]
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
    let Some(state) = args
        .state
        .clone()
        .or_else(|| env_nonempty("HARNESS_STATE").map(PathBuf::from))
        .or_else(|| harness_home().map(|home| home.join("state")))
    else {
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
    scan_in(Path::new("/proc"), Path::new(state))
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

fn scan_in(proc_root: &Path, state: &Path) -> io::Result<Vec<Tick>> {
    let entries = match std::fs::read_dir(state.join("locks")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let uid = rustix::process::getuid().as_raw();
    let mut boot_id: Option<String> = None;
    let mut found = Vec::new();
    for entry in entries.take(LOCKS_LIMIT).flatten() {
        let name = entry.file_name();
        // The supervisor, which holds no slot, records its tick beside them as slot 0.
        let Some(slot) = name.to_str().and_then(|name| match name {
            "supervisor.tick" => Some(0),
            _ => name
                .strip_prefix("slot")?
                .strip_suffix(".tick")?
                .parse::<u32>()
                .ok(),
        }) else {
            continue;
        };
        // The runner writes it 0600 in this user's state directory; any other file is not its.
        if !entry
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.uid() == uid)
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
        // Start times count from boot, so a file a crash left behind could match a new process
        // after a reboot: only this boot's records count.
        if boot_id.is_none() {
            boot_id = Some(read_boot_id(proc_root)?);
        }
        if boot_id.as_deref() == Some(record.boot_id.as_str())
            && start_ticks(proc_root, record.pid) == Some(record.start_ticks)
        {
            found.push((slot, record));
        }
    }
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let uptime = uptime_s(proc_root)?;
    #[allow(clippy::cast_precision_loss)]
    let clock_ticks = rustix::param::clock_ticks_per_second() as f64;
    let mut ticks: Vec<Tick> = found
        .into_iter()
        .map(|(slot, record)| {
            #[allow(clippy::cast_precision_loss)]
            let started = record.start_ticks as f64 / clock_ticks;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let age_s = (uptime - started).max(0.0) as u64;
            Tick {
                pid: record.pid,
                age_s,
                slot,
                agent: record.agent,
                account: record.account,
                model: record.model,
                kind: record.kind,
            }
        })
        .collect();
    ticks.sort_by(|a, b| b.age_s.cmp(&a.age_s).then(a.slot.cmp(&b.slot)));
    Ok(ticks)
}

/// The tick a tool process runs under: the nearest ancestor that a slot file of the state
/// directory records, or, on a fleet device, the one the session's tick file records. It is
/// what `libexec/tick-pid.sh` finds, read the same way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Enclosing {
    pub pid: u32,
    pub start_ticks: u64,
    pub boot_id: String,
    /// The slot, for a tick of this host's runner; `None` for a tick fleetd started.
    pub slot: Option<u32>,
    /// The kind its slot file records; a session's tick file records none.
    pub kind: Option<Kind>,
    /// For a tick fleetd started, its session: the name of the directory its tick file is in,
    /// which fleetd names after the session.
    pub session: Option<String>,
    pub age_s: u64,
}

/// The tick above process `from`: the nearest ancestor a slot file under `state` records,
/// else the one the tick file `session_tick` names, if any. A slot file comes first, so a
/// tick of this host's runner cannot pass for a session by naming a file of its own. Only
/// files of this user count, as for [`scan`].
pub fn enclosing(
    state: &Path,
    session_tick: Option<&Path>,
    from: u32,
) -> io::Result<Option<Enclosing>> {
    enclosing_in(Path::new("/proc"), state, session_tick, from)
}

fn enclosing_in(
    proc_root: &Path,
    state: &Path,
    session_tick: Option<&Path>,
    from: u32,
) -> io::Result<Option<Enclosing>> {
    let boot = read_boot_id(proc_root)?;
    let uid = rustix::process::getuid().as_raw();
    let own = |path: &Path| {
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.uid() == uid)
    };
    let mut slots: Vec<(u32, u64, u32, Kind)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(state.join("locks")) {
        for entry in entries.take(LOCKS_LIMIT).flatten() {
            let Some(slot) = entry.file_name().to_str().and_then(|n| {
                n.strip_prefix("slot")?
                    .strip_suffix(".tick")?
                    .parse::<u32>()
                    .ok()
            }) else {
                continue;
            };
            if !own(&entry.path()) {
                continue;
            }
            if let Some(r) = read_regular(&entry.path(), SLOT_FILE_LIMIT)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .and_then(|t| Record::parse(&t))
                .filter(|r| r.boot_id == boot)
            {
                slots.push((r.pid, r.start_ticks, slot, r.kind));
            }
        }
    }
    let found = |pid: u32, start: u64, slot, kind, session| -> io::Result<Enclosing> {
        let uptime = uptime_s(proc_root)?;
        #[allow(clippy::cast_precision_loss)]
        let started = start as f64 / rustix::param::clock_ticks_per_second() as f64;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let age_s = (uptime - started).max(0.0) as u64;
        Ok(Enclosing {
            pid,
            start_ticks: start,
            boot_id: boot.clone(),
            slot,
            kind,
            session,
            age_s,
        })
    };
    let recorded: Vec<(u32, u64)> = slots.iter().map(|r| (r.0, r.1)).collect();
    if let Some((pid, start)) = nearest(proc_root, from, &recorded) {
        let &(_, _, slot, kind) = slots
            .iter()
            .find(|r| r.0 == pid && r.1 == start)
            .expect("nearest returns a recorded process");
        return found(pid, start, Some(slot), Some(kind), None).map(Some);
    }
    let Some(path) = session_tick.filter(|p| own(p)) else {
        return Ok(None);
    };
    let Some(text) = read_regular(path, SLOT_FILE_LIMIT)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
    else {
        return Ok(None);
    };
    let mut fields = text.split_whitespace();
    let (Some(Ok(pid)), Some(Ok(start)), Some(b)) = (
        fields.next().map(str::parse::<u32>),
        fields.next().map(str::parse::<u64>),
        fields.next(),
    ) else {
        return Ok(None);
    };
    if b != boot || nearest(proc_root, from, &[(pid, start)]).is_none() {
        return Ok(None);
    }
    let session = path
        .parent()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned());
    found(pid, start, None, None, session).map(Some)
}

/// The nearest of `from` and its ancestors whose pid and start time are one of `recorded`.
fn nearest(proc_root: &Path, from: u32, recorded: &[(u32, u64)]) -> Option<(u32, u64)> {
    let mut pid = from;
    for _ in 0..64 {
        if pid <= 1 {
            return None;
        }
        let (ppid, start) = read_limited(&proc_root.join(pid.to_string()).join("stat"), STAT_LIMIT)
            .ok()
            .and_then(|stat| Some((parse_ppid(&stat)?, parse_start(&stat)?)))?;
        if recorded.contains(&(pid, start)) {
            return Some((pid, start));
        }
        pid = ppid;
    }
    None
}

/// The parent pid, field 4 of `/proc/<pid>/stat`.
fn parse_ppid(stat: &[u8]) -> Option<u32> {
    let text = String::from_utf8_lossy(stat);
    let (_, rest) = text.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// The start time of process `pid` in clock ticks, or `None` once it is gone.
pub fn start_of(pid: u32) -> Option<u64> {
    start_ticks(Path::new("/proc"), pid)
}

/// The start time of process `pid` in clock ticks, from `/proc/<pid>/stat`, which stays readable
/// for a non-dumpable process.
fn start_ticks(proc_root: &Path, pid: u32) -> Option<u64> {
    read_limited(&proc_root.join(pid.to_string()).join("stat"), STAT_LIMIT)
        .ok()
        .and_then(|stat| parse_start(&stat))
}

fn read_regular(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    crate::regular::open(path)?
        .take(limit)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_limited(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read_boot_id(proc_root: &Path) -> io::Result<String> {
    let bytes = read_limited(&proc_root.join("sys/kernel/random/boot_id"), STAT_LIMIT)?;
    let id = String::from_utf8_lossy(&bytes).trim().to_owned();
    if id.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "an empty boot id",
        ));
    }
    Ok(id)
}

fn uptime_s(proc_root: &Path) -> io::Result<f64> {
    let text = read_limited(&proc_root.join("uptime"), STAT_LIMIT)?;
    String::from_utf8_lossy(&text)
        .split_whitespace()
        .next()
        .and_then(|first| first.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no uptime in /proc/uptime"))
}

/// The start time in clock ticks, field 22 of `/proc/<pid>/stat`. The command name in parentheses
/// may hold spaces and parentheses itself, so the fields are counted after the last `)`.
fn parse_start(stat: &[u8]) -> Option<u64> {
    let text = String::from_utf8_lossy(stat);
    let (_, rest) = text.rsplit_once(')')?;
    rest.split_whitespace().nth(19)?.parse().ok()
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
    fn stat_is_read_after_the_last_parenthesis() {
        let stat = b"42 (a) b (c) S 7 42 42 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 123456 0 0";
        assert_eq!(parse_start(stat), Some(123_456));
        assert_eq!(parse_start(b"42 (short) S 7"), None);
    }

    /// A fake `/proc` and state directory: process `pid` with parent `ppid` and start time
    /// `start` for each of `procs`, and the files of `files` under the state directory.
    fn fixture(name: &str, procs: &[(u32, u32, u64)], files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ticks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("proc/sys/kernel/random")).unwrap();
        std::fs::write(root.join("proc/sys/kernel/random/boot_id"), "b00t\n").unwrap();
        std::fs::write(root.join("proc/uptime"), "1000.0 1.0\n").unwrap();
        for (pid, ppid, start) in procs {
            let dir = root.join(format!("proc/{pid}"));
            std::fs::create_dir_all(&dir).unwrap();
            let stat =
                format!("{pid} (sh) S {ppid} 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0");
            std::fs::write(dir.join("stat"), stat).unwrap();
        }
        std::fs::create_dir_all(root.join("state/locks")).unwrap();
        for (path, text) in files {
            let path = root.join("state").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        root
    }

    #[test]
    fn the_enclosing_tick_is_the_nearest_recorded_ancestor() {
        let procs = [(300, 200, 9), (200, 100, 8), (100, 1, 5000)];
        let root = fixture(
            "slot",
            &procs,
            &[
                ("locks/slot2.tick", "100 5000 b00t fake model-a lane\n"),
                // A record of another boot, or of a process not above the caller, is no tick of it.
                ("locks/slot3.tick", "200 8 other-boot fake model-a work\n"),
                ("locks/slot4.tick", "999 1 b00t fake model-a work\n"),
            ],
        );
        let found = enclosing_in(&root.join("proc"), &root.join("state"), None, 300)
            .unwrap()
            .unwrap();
        // Up 1000 s, started 5000 clock ticks after boot: 950 s old at 100 ticks a second.
        let age = 1000 - 5000 / rustix::param::clock_ticks_per_second();
        assert_eq!(
            found,
            Enclosing {
                pid: 100,
                start_ticks: 5000,
                boot_id: "b00t".to_owned(),
                slot: Some(2),
                kind: Some(Kind::Lane),
                session: None,
                age_s: age,
            }
        );
        // A reused pid, with another start time, is not the tick.
        let reused = fixture(
            "reused",
            &[(300, 100, 9), (100, 1, 7)],
            &[("locks/slot2.tick", "100 5000 b00t fake m work\n")],
        );
        assert_eq!(
            enclosing_in(&reused.join("proc"), &reused.join("state"), None, 300).unwrap(),
            None
        );
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(reused);
    }

    #[test]
    fn on_a_device_the_session_tick_file_names_the_tick_but_a_slot_file_comes_first() {
        let root = fixture(
            "session",
            &[(300, 200, 9), (200, 100, 8), (100, 1, 42)],
            &[("d-1-ab/tick", "100 42 b00t\n")],
        );
        let tick = root.join("state/d-1-ab/tick");
        let found = enclosing_in(&root.join("proc"), &root.join("state"), Some(&tick), 300)
            .unwrap()
            .unwrap();
        assert_eq!(
            (found.pid, found.slot, found.kind, found.session.as_deref()),
            (100, None, None, Some("d-1-ab"))
        );
        // A session file naming a nearer process does not beat the slot file of this host's tick.
        std::fs::write(&tick, "200 8 b00t\n").unwrap();
        std::fs::write(
            root.join("state/locks/slot1.tick"),
            "100 42 b00t fake m landing\n",
        )
        .unwrap();
        let found = enclosing_in(&root.join("proc"), &root.join("state"), Some(&tick), 300)
            .unwrap()
            .unwrap();
        assert_eq!((found.pid, found.slot), (100, Some(1)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_state_without_locks_has_no_ticks() {
        let missing = std::env::temp_dir().join(format!("ticks-none-{}", std::process::id()));
        assert_eq!(scan_in(Path::new("/proc"), &missing).unwrap(), []);
    }
}
