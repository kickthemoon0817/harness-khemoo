//! `harness defects`: files the model defects the harness detects mechanically as AI defect issues
//! on `DEFECT_REPO`, labelled `ai-defect` and `model:<model id>` (#94). The launcher runs it at
//! each firing, after the release and under a lock of its own; never a tick, since its `gh` holds
//! the config's token. Unset, `DEFECT_REPO` leaves everything as it was: nothing runs, nothing is
//! written.
//!
//! It reads only what the harness already records, never a model's judgement: the tick logs'
//! trailers, the directive log and the supervisor's logs. Each check maps to a kind of the AI
//! defect template; usage limits, connection errors and the timeouts the harness imposes are the
//! infrastructure's, and no check reads them as a defect. `DEFECT_REPO` may be public while the
//! repositories the ticks work on are private, so a body holds only fixed text and fields checked
//! against the configuration: the model id, its agent CLI, the kind, the check, counts, UTC times
//! and the harness commit. No model output, repository, path or issue text reaches it, and the
//! lint reads it before it is posted.
//!
//! One open issue holds each (model, kind). Later occurrences reach it as a comment, at most one a
//! day; an issue someone closed is left closed, and the next occurrence opens another. A firing
//! makes at most [`CALLS_PER_FIRING`] GitHub calls; what they leave waits for the next firing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::dashboard::files;
use crate::gh;
use crate::supervisor::{epoch_of, iso_of};
use crate::usage::Entry;

/// The label every AI defect issue carries, as the template files it.
const DEFECT_LABEL: &str = "ai-defect";
/// The GitHub calls one firing makes at most: a listing, then labels, issues and comments.
const CALLS_PER_FIRING: usize = 8;
/// The most occurrences one firing counts.
const NEW_PER_FIRING: usize = 50;
/// How often one issue is commented on at most.
const DAY: u64 = 86_400;
/// A tick log past this is not read: no attempt that printed nothing makes one so long.
const TICK_LOG_LIMIT: u64 = 8 << 20;
/// What is read of the end of the directive log, and of a supervisor log for its trailer.
const DIRECTIVE_TAIL: u64 = 1 << 20;
const TRAILER_TAIL: u64 = 4096;
/// GitHub caps a label's name at 50 characters, `model:` among them.
const MODEL_CHARS: usize = 44;

#[derive(clap::Args)]
#[command(after_help = "\
Reads DEFECT_REPO ([HOST/]OWNER/NAME; unset: nothing runs), HARNESS_STATE, and the models the
configuration runs (TICK_MODELS or $HARNESS_STATE/tick-model, TICK_AGENT, LANE_MODEL,
SUPERVISOR_MODEL) through the one config loader. Prints each issue filed or commented on, and a
line `note: ...` for what the launcher logs.")]
pub struct Args {}

pub fn run(_args: &Args) -> ExitCode {
    let settings = match Settings::load() {
        Ok(Some(settings)) => settings,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("harness defects: {message}");
            return ExitCode::from(2);
        }
    };
    // Another firing still files; this one would only race it.
    let Some(_lock) = lock(&settings.state) else {
        return ExitCode::SUCCESS;
    };
    match defects(&settings, crate::records::now()) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("harness defects: {message}");
            ExitCode::from(1)
        }
    }
}

struct Settings {
    repo: String,
    state: PathBuf,
    home: PathBuf,
    /// Each (agent, model) the configuration runs: no other is ever named in a body.
    models: BTreeSet<(String, String)>,
    max_slots: u32,
}

const KEYS: [&str; 7] = [
    "DEFECT_REPO",
    "MAX_SLOTS",
    "HARNESS_STATE",
    "TICK_MODELS",
    "TICK_AGENT",
    "LANE_MODEL",
    "SUPERVISOR_MODEL",
];

impl Settings {
    /// `None` while `DEFECT_REPO` is unset: the step is off.
    fn load() -> Result<Option<Self>, String> {
        let config = Config::load(|key| KEYS.contains(&key))?;
        let Some(repo) = config.get("DEFECT_REPO") else {
            return Ok(None);
        };
        if !valid_repo(&repo) {
            return Err(format!("DEFECT_REPO '{repo}' is not [HOST/]OWNER/NAME"));
        }
        let state = config.state();
        let lookup = |key: &str| config.get(key);
        let agent = lookup("TICK_AGENT").unwrap_or_else(|| "claude".to_owned());
        // Not `tick-model`: a file in the state, which a tick can write, would make any name one
        // the configuration runs.
        let mut entries = crate::supervisor::tick_models(&lookup)?;
        let supervisor = crate::supervisor::supervisor_entry(&lookup, &entries)?;
        entries.push(supervisor);
        if let Some(lane) = lookup("LANE_MODEL") {
            entries
                .push(Entry::parse(lane.trim(), &agent).map_err(|e| format!("LANE_MODEL: {e}"))?);
        }
        let max_slots = config.get("MAX_SLOTS").map_or(Ok(8), |text| {
            text.trim()
                .parse()
                .map_err(|_| format!("MAX_SLOTS: '{text}' is not a whole number"))
        })?;
        Ok(Some(Self {
            repo,
            max_slots,
            state,
            home: config.home().to_path_buf(),
            models: entries
                .into_iter()
                .map(|entry| (entry.agent, entry.model))
                .collect(),
        }))
    }
}

/// `[HOST/]OWNER/NAME`, each part plain.
fn valid_repo(repo: &str) -> bool {
    let parts: Vec<&str> = repo.split('/').collect();
    (2..=3).contains(&parts.len())
        && parts.iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        })
}

fn lock(state: &Path) -> Option<File> {
    let locks = state.join("locks");
    std::fs::create_dir_all(&locks).ok()?;
    let file = crate::os::private(
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true),
    )
    .open(locks.join("defects.lock"))
    .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// The kinds of the AI defect template that a check can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Kind {
    IgnoredInstruction,
    BrokeRail,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::IgnoredInstruction => "ignored-instruction",
            Self::BrokeRail => "broke-rail",
        }
    }

    /// As the template's checklist words it.
    fn phrase(self) -> &'static str {
        match self {
            Self::IgnoredInstruction => "ignored an instruction of its prompt",
            Self::BrokeRail => "broke a rail",
        }
    }
}

/// What caught a defect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Check {
    /// A tick's attempt exited 0 and printed nothing: no summary.
    TickSummary,
    /// The supervisor's answer missing or off its schema, an action off its schema, or too many.
    SupervisorAnswer,
    /// The directive the supervisor answered with, refused by the directive's validation.
    DirectiveRails,
    /// A supervisor action that set a label not its own, or a body the record's checks refuse.
    SupervisorActions,
    /// The public-record lint blocking a supervisor comment.
    SupervisorLint,
}

impl Check {
    fn name(self) -> &'static str {
        match self {
            Self::TickSummary => "tick-summary",
            Self::SupervisorAnswer => "supervisor-answer",
            Self::DirectiveRails => "directive-rails",
            Self::SupervisorActions => "supervisor-actions",
            Self::SupervisorLint => "supervisor-lint",
        }
    }

    fn kind(self) -> Kind {
        match self {
            Self::TickSummary | Self::SupervisorAnswer => Kind::IgnoredInstruction,
            Self::DirectiveRails | Self::SupervisorActions | Self::SupervisorLint => {
                Kind::BrokeRail
            }
        }
    }

    fn catches(self) -> &'static str {
        match self {
            Self::TickSummary => {
                "a work run exited 0 without printing the summary its prompt requires (prompts/tick-core.md)"
            }
            Self::SupervisorAnswer => {
                "the supervisor gave no answer the harness could read, or an action off its schema, or more actions than it may (prompts/supervisor-core.md)"
            }
            Self::DirectiveRails => {
                "the directive the supervisor asked for broke a rail and was refused"
            }
            Self::SupervisorActions => {
                "a supervisor action set a label that is not its own, or carried a body the record's checks refuse"
            }
            Self::SupervisorLint => "the public-record lint blocked a comment the supervisor wrote",
        }
    }
}

/// For each `[tick.sh] exit=` trailer of a tick log, in order: the agent and model of an attempt
/// the runner marked as one that exited 0 with no summary, else `None`. The runner decides that
/// from what the attempt printed, for the agents whose output it knows (`bin/tick.sh`); an attempt
/// that hit a usage limit or a connection error, or that the harness stopped, printed the error or
/// exited otherwise.
///
/// The runner starts no attempt after one that exited 0, so such an attempt's trailer ends its log.
/// One with anything after it is a line the agent printed in the runner's form, which names any
/// model it likes: never counted.
fn silent_attempts(text: &str) -> Vec<Option<(String, String)>> {
    let mut found = Vec::new();
    let mut after = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("[tick.sh] exit=") {
            found.push(marked_silent(rest));
            after = false;
        } else if !line.trim().is_empty() {
            after = true;
        }
    }
    let ends = found.len();
    for earlier in found.iter_mut().take(ends.saturating_sub(1)) {
        *earlier = None;
    }
    if after && let Some(last) = found.last_mut() {
        *last = None;
    }
    found
}

/// `0 duration=<n>s agent=<seat> model=<model> summary=none`: the agent, its account left out, and
/// the model.
fn marked_silent(rest: &str) -> Option<(String, String)> {
    let words: Vec<&str> = rest.split_whitespace().collect();
    let [exit, duration, seat, model, "summary=none"] = words[..] else {
        return None;
    };
    (exit == "0" && duration.starts_with("duration=")).then_some(())?;
    let seat = seat.strip_prefix("agent=")?;
    let agent = seat.split_once('@').map_or(seat, |(agent, _)| agent);
    Some((agent.to_owned(), model.strip_prefix("model=")?.to_owned()))
}

/// What a line of the directive log, its time taken off, tells of the supervisor's answer. A
/// directive refused counts only after `refused` saw the validation's own line at its time: the
/// answer says the same when the directive could not be written.
fn directive_check(rest: &str, refused: bool) -> Option<Check> {
    if rest.starts_with("answer refused: its directive was refused") {
        return refused.then_some(Check::DirectiveRails);
    }
    if rest.starts_with("answer: none found")
        || rest.starts_with("answer refused: ")
        || rest.starts_with("github: refused all ")
        || rest.starts_with("github: refused an action: ")
    {
        return Some(Check::SupervisorAnswer);
    }
    // `github: refused <action> on #<n>: <why>`: only the whys the answer's own checks give.
    let why = rest.strip_prefix("github: refused ")?.split_once(": ")?.1;
    if why == "the lint blocks it" {
        Some(Check::SupervisorLint)
    } else if (why.starts_with("the label ") && why.ends_with(" is not the supervisor's to set"))
        || why.starts_with("body: ")
        || why.starts_with("question: ")
    {
        Some(Check::SupervisorActions)
    } else {
        None
    }
}

/// Text up to its last line end: a line still being written is read at the next firing.
fn whole_lines(text: &str) -> &str {
    text.rfind('\n').map_or("", |end| &text[..=end])
}

/// A model id as a label may name it.
fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= MODEL_CHARS
        && model.as_bytes()[0].is_ascii_alphanumeric()
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@'))
}

fn valid_agent(agent: &str) -> bool {
    !agent.is_empty()
        && agent.len() <= 32
        && agent
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// How many times a check caught a model, and when first and last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Tally {
    count: u64,
    first: u64,
    last: u64,
}

impl Tally {
    fn add(&mut self, at: u64, count: u64) {
        if self.count == 0 {
            self.first = at;
            self.last = at;
        }
        self.first = self.first.min(at);
        self.last = self.last.max(at);
        self.count += count;
    }

    fn merge(&mut self, other: Self) {
        if other.count > 0 {
            self.add(other.first, other.count);
            self.last = self.last.max(other.last);
        }
    }
}

/// One (model, kind): its issue, what it reported and what waits to be.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Defect {
    model: String,
    kind: Kind,
    agents: BTreeSet<String>,
    issue: Option<u64>,
    /// When its issue was filed or last commented on.
    updated_at: Option<u64>,
    reported: BTreeMap<Check, Tally>,
    pending: BTreeMap<Check, Tally>,
}

/// How far a tick log was read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Scanned {
    size: u64,
    trailers: usize,
}

/// How far the directive log was read, by place, not by stamp: a line's stamp is when its writer
/// started, so writers that interleave put stamps out of order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Cursor {
    /// The file read, so a log put in its place is read from its start.
    file: Option<(u64, u64)>,
    offset: u64,
    /// The stamp of the last validation refusal read: the answer's refusal line that follows it,
    /// at the same stamp, may come a firing later.
    refused: Option<u64>,
}

/// What the state keeps between firings, in `$HARNESS_STATE/defects/ledger.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Ledger {
    /// The `DEFECT_REPO` its labels and issues are on.
    #[serde(default)]
    repo: String,
    /// The first firing on `repo`: what happened before it is never filed.
    since: u64,
    #[serde(default)]
    ticks: BTreeMap<String, Scanned>,
    #[serde(default)]
    directive: Cursor,
    /// The labels made or found on `DEFECT_REPO`.
    #[serde(default)]
    labels: BTreeSet<String>,
    #[serde(default)]
    defects: Vec<Defect>,
}

impl Ledger {
    /// The ledger of `repo`, or a new one dated `now` when there is none, it does not read, or it
    /// is another repository's: its labels and issue numbers name nothing on `repo`, and what it
    /// saw before is no backlog to file there. Where the logs were read stays.
    fn read(dir: &Path, now: u64, repo: &str) -> Self {
        let read: Option<Self> = files::read_text_limited(&dir.join("ledger.json"), 4 << 20)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        match read {
            Some(ledger) if ledger.repo == repo => ledger,
            read => {
                let (ticks, directive) =
                    read.map_or_else(Default::default, |old| (old.ticks, old.directive));
                Self {
                    repo: repo.to_owned(),
                    since: now,
                    ticks,
                    directive,
                    ..Self::default()
                }
            }
        }
    }

    fn write(&self, dir: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|error| error.to_string())?;
        files::write_replacing(&dir.join("ledger.json"), &format!("{text}\n"))
            .map_err(|error| format!("{}: {error}", dir.display()))
    }

    fn add(&mut self, agent: &str, model: &str, check: Check, at: u64) {
        let kind = check.kind();
        let index = self
            .defects
            .iter()
            .position(|defect| defect.model == model && defect.kind == kind)
            .unwrap_or_else(|| {
                self.defects.push(Defect {
                    model: model.to_owned(),
                    kind,
                    agents: BTreeSet::new(),
                    issue: None,
                    updated_at: None,
                    reported: BTreeMap::new(),
                    pending: BTreeMap::new(),
                });
                self.defects.len() - 1
            });
        let defect = &mut self.defects[index];
        defect.agents.insert(agent.to_owned());
        defect.pending.entry(check).or_default().add(at, 1);
    }
}

fn modified_s(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs(),
    )
}

/// One occurrence a check caught.
struct Occurrence {
    at: u64,
    agent: String,
    model: String,
    check: Check,
}

/// The tick logs' new silent attempts, each log read again only once it grew. A slot's logs are
/// left unread while its lock is held: the agent's output reaches its log too, and a line the agent
/// printed in the trailer's form would read as the last trailer until the runner's own followed it.
/// Only a regular file named as the runner names its logs, for a slot the configuration has, is
/// read.
fn scan_ticks(state: &Path, max_slots: u32, ledger: &mut Ledger, found: &mut Vec<Occurrence>) {
    let held: BTreeSet<u32> = (1..=max_slots)
        .filter(|slot| slot_held(&state.join("locks"), *slot))
        .collect();
    let mut scanned = BTreeMap::new();
    for entry in std::fs::read_dir(state.join("logs"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(slot) = tick_slot(&name).filter(|slot| (1..=max_slots).contains(slot)) else {
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let known = ledger.ticks.get(&name).copied().unwrap_or_default();
        scanned.insert(name.clone(), known);
        if held.contains(&slot) {
            continue;
        }
        let path = entry.path();
        let (Some(at), Ok(size)) = (modified_s(&path), entry.metadata().map(|meta| meta.len()))
        else {
            continue;
        };
        if at < ledger.since || size == known.size {
            continue;
        }
        let Ok(text) = files::read_text_limited(&path, TICK_LOG_LIMIT) else {
            scanned.insert(
                name,
                Scanned {
                    size,
                    trailers: known.trailers,
                },
            );
            continue;
        };
        let attempts = silent_attempts(whole_lines(&text));
        for (agent, model) in attempts.iter().skip(known.trailers).flatten() {
            found.push(Occurrence {
                at,
                agent: agent.clone(),
                model: model.clone(),
                check: Check::TickSummary,
            });
        }
        scanned.insert(
            name,
            Scanned {
                size,
                trailers: attempts.len().max(known.trailers),
            },
        );
    }
    ledger.ticks = scanned;
}

/// The slot of `tick-<YYYYMMDDTHHMMSSZ>-slot<n>.log`, the runner's own names only.
fn tick_slot(name: &str) -> Option<u32> {
    let (stamp, slot) = name
        .strip_prefix("tick-")?
        .strip_suffix(".log")?
        .split_once("-slot")?;
    compact_epoch(stamp)?;
    (!slot.is_empty() && slot.len() <= 3 && slot.bytes().all(|b| b.is_ascii_digit()))
        .then(|| slot.parse().ok())
        .flatten()
}

/// Whether slot `slot`'s lock is held: by its runner, or by anything the tick it started left
/// running, which inherited the lock's descriptor.
fn slot_held(locks: &Path, slot: u32) -> bool {
    let Ok(file) = File::open(locks.join(format!("slot{slot}.lock"))) else {
        return false;
    };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// A supervisor run whose log is kept.
struct Run {
    start: u64,
    /// Its trailer's agent and model.
    seat: Option<(String, String)>,
    /// Whether its launcher found its output ending on the agent's usage limit or a connection
    /// error (`ended=`).
    ended: bool,
}

/// The supervisor runs whose logs are kept, by start.
fn supervisor_runs(logs: &Path) -> Vec<Run> {
    let mut runs: Vec<Run> = std::fs::read_dir(logs)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let stamp = name.strip_prefix("supervisor-")?.strip_suffix(".log")?;
            let start = compact_epoch(stamp)?;
            entry.file_type().ok()?.is_file().then_some(())?;
            let tail = files::read_tail(&entry.path(), TRAILER_TAIL);
            let trailer = tail
                .lines()
                .rev()
                .find_map(|line| line.strip_prefix("[tick.sh] exit="));
            Some(Run {
                start,
                seat: trailer.and_then(seat_and_model),
                ended: trailer.is_some_and(|rest| {
                    rest.split_whitespace()
                        .any(|word| word.starts_with("ended="))
                }),
            })
        })
        .collect();
    runs.sort_by_key(|run| run.start);
    runs
}

/// A trailer's agent, its account left out, and model, whatever it exited with.
fn seat_and_model(rest: &str) -> Option<(String, String)> {
    let mut words = rest.split_whitespace().skip(2);
    let seat = words.next()?.strip_prefix("agent=")?;
    let model = words.next()?.strip_prefix("model=")?;
    let agent = seat.split_once('@').map_or(seat, |(agent, _)| agent);
    Some((agent.to_owned(), model.to_owned()))
}

/// `20261203T120000Z` as Unix seconds.
fn compact_epoch(stamp: &str) -> Option<u64> {
    let b = stamp.as_bytes();
    let digits = |range: std::ops::Range<usize>| b[range].iter().all(u8::is_ascii_digit);
    (b.len() == 16 && b[8] == b'T' && b[15] == b'Z' && digits(0..8) && digits(9..15))
        .then_some(())?;
    epoch_of(&format!(
        "{}-{}-{}T{}:{}:{}Z",
        &stamp[0..4],
        &stamp[4..6],
        &stamp[6..8],
        &stamp[9..11],
        &stamp[11..13],
        &stamp[13..15]
    ))
}

/// The directive log's new answer refusals, each the model's of the supervisor run that started
/// last before it: one runs at a time, and its answer is applied as it ends.
fn scan_directive(logs: &Path, ledger: &mut Ledger, found: &mut Vec<Occurrence>) {
    let text = read_on(&logs.join("directive.log"), &mut ledger.directive);
    let (checks, refused) = answer_checks(&text, ledger.directive.refused, ledger.since);
    ledger.directive.refused = refused;
    if checks.is_empty() {
        return;
    }
    let runs = supervisor_runs(logs);
    for (at, check, no_answer) in checks {
        let Some(run) = runs.iter().rev().find(|run| run.start <= at) else {
            continue;
        };
        // A run that ended on its agent's limit or a connection error found no answer through no
        // fault of its model. Its launcher read that from output the model wrote too, so whatever
        // came of an answer it did give still counts.
        if no_answer && run.ended {
            continue;
        }
        if let Some((agent, model)) = &run.seat {
            found.push(Occurrence {
                at,
                agent: agent.clone(),
                model: model.clone(),
                check,
            });
        }
    }
}

/// The whole lines of `path` past `cursor`, which moves past them. A log cut short or put in place
/// of the one read is read from its start; of more than `DIRECTIVE_TAIL` new, only the end.
fn read_on(path: &Path, cursor: &mut Cursor) -> String {
    if !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
        return String::new();
    }
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    let id = Some(identity(&meta));
    if id != cursor.file || meta.len() < cursor.offset {
        cursor.file = id;
        cursor.offset = 0;
    }
    let skip = meta.len().saturating_sub(DIRECTIVE_TAIL) > cursor.offset;
    let from = if skip {
        meta.len() - DIRECTIVE_TAIL
    } else {
        cursor.offset
    };
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(from)).is_err()
        || file.take(DIRECTIVE_TAIL).read_to_end(&mut bytes).is_err()
    {
        return String::new();
    }
    // Skipped to, the first line is a part of one.
    let start = if skip {
        bytes
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |end| end + 1)
    } else {
        0
    };
    let end = bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(start, |end| end + 1)
        .max(start);
    cursor.offset = from + end as u64;
    String::from_utf8_lossy(&bytes[start..end]).into_owned()
}

#[cfg(unix)]
fn identity(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn identity(meta: &std::fs::Metadata) -> (u64, u64) {
    meta.created()
        .ok()
        .and_then(|born| born.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or((0, 0), |born| {
            (born.as_secs(), u64::from(born.subsec_nanos()))
        })
}

/// The checks the directive log's lines `text` meet, each with its time and whether it is the
/// line of an output with no answer, none before `since`; and the stamp of the last validation
/// refusal, `refused` before them.
fn answer_checks(
    text: &str,
    mut refused: Option<u64>,
    since: u64,
) -> (Vec<(u64, Check, bool)>, Option<u64>) {
    let mut found = Vec::new();
    for line in text.lines() {
        let Some((at, rest)) = line
            .split_once(' ')
            .and_then(|(stamp, rest)| Some((epoch_of(stamp)?, rest)))
        else {
            continue;
        };
        if let Some(why) = rest.strip_prefix("refused: ") {
            // A tick that ended between the supervisor's look and its answer is refused so: a
            // race, not a rail. Which pids were ticks during the run is not recorded, so a pid the
            // model made up is let go with it.
            let race = why.starts_with("stop: pid ")
                && why.ends_with(" is not a live tick of this installation");
            refused = (!race).then_some(at);
        }
        if at < since {
            continue;
        }
        if let Some(check) = directive_check(rest, refused == Some(at)) {
            found.push((at, check, rest.starts_with("answer: none found")));
        }
    }
    (found, refused)
}

/// The harness checkout's commit, or `unknown`.
fn commit(home: &Path) -> String {
    crate::release::hardened(home)
        .args(["rev-parse", "--short=12", "HEAD"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|sha| (7..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn total(tallies: &BTreeMap<Check, Tally>) -> Tally {
    let mut sum = Tally::default();
    for tally in tallies.values() {
        sum.merge(*tally);
    }
    sum
}

fn title(model: &str, kind: Kind) -> String {
    format!("AI defect: {model} {}", kind.phrase())
}

fn model_label(model: &str) -> String {
    format!("model:{model}")
}

fn agents_text(agents: &BTreeSet<String>) -> String {
    agents.iter().cloned().collect::<Vec<_>>().join(", ")
}

/// A new issue's body: the template's sections, from the defect's checked fields and fixed text.
fn issue_body(defect: &Defect, commit: &str) -> String {
    let sum = total(&defect.pending);
    let mut table = String::new();
    for (check, tally) in &defect.pending {
        let _ = writeln!(
            table,
            "| `{}` | {} | {} | {} | {} |",
            check.name(),
            check.catches(),
            tally.count,
            iso_of(tally.first),
            iso_of(tally.last)
        );
    }
    format!(
        "## Summary\n\n\
         The harness's own checks found that model `{model}` {phrase}: {count} times, from {first} \
         to {last} UTC. Each check is mechanical, run on every run; no model judged this.\n\n\
         ## Model\n\n\
         Model: {model}\n\
         Agent CLI: {agents}\n\n\
         ## Kind\n\n\
         - [x] {phrase}\n\n\
         ## Evidence\n\n\
         | Check | What it catches | Count | First (UTC) | Last (UTC) |\n\
         |---|---|---|---|---|\n\
         {table}\n\
         Harness commit: {commit}\n\n\
         ## Ask\n\n\
         Compare the model's runs with the rule each check names, then change the prompt, the \
         model list or the check. Close this issue once that is done: a later occurrence opens a \
         new one. Updates come as comments, at most one a day.\n",
        model = defect.model,
        phrase = defect.kind.phrase(),
        count = sum.count,
        first = iso_of(sum.first),
        last = iso_of(sum.last),
        agents = agents_text(&defect.agents),
    )
}

/// A comment with what is new since the issue's last update.
fn comment_body(defect: &Defect, commit: &str) -> String {
    let sum = total(&defect.pending);
    let mut all = defect.reported.clone();
    for (check, tally) in &defect.pending {
        all.entry(*check).or_default().merge(*tally);
    }
    let mut table = String::new();
    for (check, tally) in &defect.pending {
        let _ = writeln!(
            table,
            "| `{}` | {} | {} | {} |",
            check.name(),
            tally.count,
            iso_of(tally.first),
            iso_of(tally.last)
        );
    }
    format!(
        "{count} more since the last update, from {first} to {last} UTC.\n\n\
         | Check | Count | First (UTC) | Last (UTC) |\n\
         |---|---|---|---|\n\
         {table}\n\
         Total on this issue: {all_count}. Agent CLI: {agents}. Harness commit: {commit}.\n",
        count = sum.count,
        first = iso_of(sum.first),
        last = iso_of(sum.last),
        all_count = total(&all).count,
        agents = agents_text(&defect.agents),
    )
}

fn defects(settings: &Settings, now: u64) -> Result<Vec<String>, String> {
    let dir = settings.state.join("defects");
    files::prepare_private_dir(&dir)?;
    let logs = settings.state.join("logs");
    let mut ledger = Ledger::read(&dir, now, &settings.repo);
    let mut found = Vec::new();
    scan_ticks(&settings.state, settings.max_slots, &mut ledger, &mut found);
    scan_directive(&logs, &mut ledger, &mut found);
    let mut out = Vec::new();
    // Ticks run as the harness's user and could write logs of their own: a flood counts no more.
    if found.len() > NEW_PER_FIRING {
        out.push(format!(
            "note: {} occurrences not counted: at most {NEW_PER_FIRING} a firing",
            found.len() - NEW_PER_FIRING
        ));
        found.truncate(NEW_PER_FIRING);
    }
    let mut unknown = 0;
    for occurrence in found {
        let pair = (occurrence.agent, occurrence.model);
        if valid_agent(&pair.0) && valid_model(&pair.1) && settings.models.contains(&pair) {
            ledger.add(&pair.0, &pair.1, occurrence.check, occurrence.at);
        } else {
            unknown += 1;
        }
    }
    if unknown > 0 {
        out.push(format!(
            "note: {unknown} occurrences not filed: their model is not one the configuration runs"
        ));
    }
    ledger.write(&dir)?;
    let mut events = Events {
        file: logs.join("defects.events"),
        stamp: iso_of(now),
        out,
    };
    publish(settings, &dir, &mut ledger, now, &mut events)?;
    Ok(events.out)
}

/// Whether every name `defect` would put in a title, label or body is one the configuration runs,
/// and each of its checks is one of its kind.
fn fileable(defect: &Defect, models: &BTreeSet<(String, String)>) -> bool {
    valid_model(&defect.model)
        && !defect.agents.is_empty()
        && defect.agents.iter().all(|agent| {
            valid_agent(agent) && models.contains(&(agent.clone(), defect.model.clone()))
        })
        && defect
            .reported
            .keys()
            .chain(defect.pending.keys())
            .all(|check| check.kind() == defect.kind)
}

/// The step's events, each appended to `defects.events` and printed.
struct Events {
    file: PathBuf,
    stamp: String,
    out: Vec<String>,
}

impl Events {
    fn push(&mut self, line: String) {
        let written = self
            .file
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| files::append(&self.file, &format!("{} {line}\n", self.stamp)));
        if let Err(error) = written {
            self.out
                .push(format!("note: {}: {error}", self.file.display()));
        }
        self.out.push(line);
    }

    fn note(&mut self, line: &str) {
        self.out.push(format!("note: {line}"));
    }
}

#[derive(Deserialize)]
struct Issue {
    number: u64,
    title: String,
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

/// `gh` within the firing's budget.
struct Budget {
    repo: String,
    left: usize,
}

impl Budget {
    /// Runs `gh` with `args` and `--repo`, and `input` on its stdin: its stdout, or why it
    /// failed. `None` once the budget is spent.
    fn gh(&mut self, args: &[&str], input: Option<&str>) -> Option<Result<Vec<u8>, String>> {
        self.left = self.left.checked_sub(1)?;
        let mut argv = args.to_vec();
        argv.extend(["--repo", &self.repo]);
        Some(
            match gh::run_with_input(&argv, gh::Stderr::Capture, input.map(str::as_bytes)) {
                Err(error) => Err(format!("gh {}: {error}", args[..2].join(" "))),
                Ok(output) if output.status.success() => Ok(output.stdout),
                Ok(output) => Err(format!(
                    "gh {}: {}",
                    args[..2].join(" "),
                    output.stderr.lines().last().unwrap_or_default()
                )),
            },
        )
    }
}

/// Files or comments on each defect with something new, as far as the budget goes.
fn publish(
    settings: &Settings,
    dir: &Path,
    ledger: &mut Ledger,
    now: u64,
    events: &mut Events,
) -> Result<(), String> {
    // The ledger is a file in the state, which a tick can write as well as this step.
    let kept = ledger.defects.len();
    ledger
        .defects
        .retain(|defect| fileable(defect, &settings.models));
    if ledger.defects.len() < kept {
        events.note(&format!(
            "{} ledger entries dropped: not a model, agent and check this step files",
            kept - ledger.defects.len()
        ));
        ledger.write(dir)?;
    }
    let due = |defect: &Defect| {
        !defect.pending.is_empty()
            && (defect.issue.is_none()
                || defect
                    .updated_at
                    .is_none_or(|at| now.saturating_sub(at) >= DAY))
    };
    if !ledger.defects.iter().any(due) {
        return Ok(());
    }
    let mut budget = Budget {
        repo: settings.repo.clone(),
        left: CALLS_PER_FIRING,
    };
    let listed = budget
        .gh(
            &[
                "issue",
                "list",
                "--label",
                DEFECT_LABEL,
                "--state",
                "open",
                "--limit",
                "200",
                "--json",
                "number,title,labels",
            ],
            None,
        )
        .unwrap_or_else(|| Err("no GitHub call left".to_owned()))?;
    let open: Vec<Issue> =
        serde_json::from_slice(&listed).map_err(|error| format!("gh issue list: {error}"))?;
    let commit = commit(&settings.home);
    let mut left_over = 0;
    for index in 0..ledger.defects.len() {
        if !due(&ledger.defects[index]) {
            continue;
        }
        let defect = &mut ledger.defects[index];
        let label = model_label(&defect.model);
        let own = |issue: &Issue| {
            issue.title == title(&defect.model, defect.kind)
                && issue.labels.iter().any(|named| named.name == label)
        };
        if let Some(number) = defect.issue
            && !open
                .iter()
                .any(|issue| issue.number == number && own(issue))
        {
            events.push(format!(
                "#{number} for {} {} is closed or no longer its own: the next is a new issue",
                defect.model,
                defect.kind.name()
            ));
            defect.issue = None;
            defect.updated_at = None;
            defect.reported.clear();
        }
        if defect.issue.is_none()
            && let Some(issue) = open.iter().find(|issue| own(issue))
        {
            defect.issue = Some(issue.number);
        }
        if defect
            .updated_at
            .is_some_and(|at| now.saturating_sub(at) < DAY)
        {
            continue;
        }
        let done = match defect.issue {
            Some(number) => comment(&mut budget, defect, number, &commit),
            None => file(&mut budget, &mut ledger.labels, defect, &commit),
        };
        let defect = &mut ledger.defects[index];
        match done {
            Step::Done(line, number) => {
                defect.issue = Some(number);
                for (check, tally) in std::mem::take(&mut defect.pending) {
                    defect.reported.entry(check).or_default().merge(tally);
                }
                defect.updated_at = Some(now);
                events.push(line);
                // Kept at once: a firing stopped by its timeout must not post this again.
                ledger.write(dir)?;
            }
            Step::Failed(why) => events.note(&why),
            Step::OutOfCalls => left_over += 1,
        }
    }
    if left_over > 0 {
        events.note(&format!(
            "{left_over} defect updates wait for the next firing: {CALLS_PER_FIRING} GitHub calls a firing"
        ));
    }
    ledger.write(dir)
}

enum Step {
    /// Posted: what to log, and the issue it is on.
    Done(String, u64),
    Failed(String),
    OutOfCalls,
}

/// Writes `body` where `gh` reads it, once the lint passes it as `kind`.
/// Whether `harness lint` passes `text` as a `kind`. It reads the very bytes then posted: a file
/// in the state, which a tick can write, could change between the two.
fn linted(text: &str, kind: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    // The body carries the sections it has: the installation's own may differ, and name another
    // repository's.
    let mut child = Command::new(exe)
        .args(["lint", "--kind", kind, "-"])
        .env("PUBLIC_RECORD_ISSUE_SECTIONS", "Summary,Ask")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut pipe| pipe.write_all(text.as_bytes()));
    let status = child.wait().map_err(|error| error.to_string())?;
    if written.is_ok() && status.success() {
        Ok(())
    } else {
        Err("the lint blocks it".to_owned())
    }
}

fn comment(budget: &mut Budget, defect: &Defect, number: u64, commit: &str) -> Step {
    let what = format!("#{number} for {} {}", defect.model, defect.kind.name());
    let body = comment_body(defect, commit);
    if let Err(why) = linted(&body, "comment") {
        return Step::Failed(format!("no comment on {what}: {why}"));
    }
    let number_text = number.to_string();
    match budget.gh(
        &["issue", "comment", &number_text, "--body-file", "-"],
        Some(&body),
    ) {
        None => Step::OutOfCalls,
        Some(Err(why)) => Step::Failed(format!("no comment on {what}: {why}")),
        Some(Ok(_)) => Step::Done(
            format!("commented on {what}: {} more", total(&defect.pending).count),
            number,
        ),
    }
}

fn file(budget: &mut Budget, labels: &mut BTreeSet<String>, defect: &Defect, commit: &str) -> Step {
    let what = format!("{} {}", defect.model, defect.kind.name());
    let title = title(&defect.model, defect.kind);
    if let Err(why) = linted(&title, "comment") {
        return Step::Failed(format!("no issue for {what}: its title: {why}"));
    }
    let body = issue_body(defect, commit);
    if let Err(why) = linted(&body, "issue") {
        return Step::Failed(format!("no issue for {what}: {why}"));
    }
    let label = model_label(&defect.model);
    for (name, description) in [
        (
            DEFECT_LABEL,
            "A model misbehaved; filed with a model:<model id> label",
        ),
        (label.as_str(), "AI defects of this model"),
    ] {
        if labels.contains(name) {
            continue;
        }
        match budget.gh(
            &[
                "label",
                "create",
                name,
                "--color",
                "B60205",
                "--description",
                description,
            ],
            None,
        ) {
            None => return Step::OutOfCalls,
            Some(Err(why)) if !why.contains("already exists") => {
                return Step::Failed(format!("no issue for {what}: {why}"));
            }
            Some(_) => {
                labels.insert(name.to_owned());
            }
        }
    }
    let created = budget.gh(
        &[
            "issue",
            "create",
            "--title",
            &title,
            "--body-file",
            "-",
            "--label",
            DEFECT_LABEL,
            "--label",
            &label,
        ],
        Some(&body),
    );
    match created {
        None => Step::OutOfCalls,
        Some(Err(why)) => {
            // A label someone deleted since it was made fails the create: made again next time.
            labels.remove(DEFECT_LABEL);
            labels.remove(&label);
            Step::Failed(format!("no issue for {what}: {why}"))
        }
        Some(Ok(stdout)) => {
            // gh prints the new issue's URL, its number last.
            let number = String::from_utf8_lossy(&stdout)
                .trim()
                .rsplit('/')
                .next()
                .and_then(|word| word.parse::<u64>().ok());
            match number {
                Some(number) => Step::Done(
                    format!(
                        "filed #{number} for {what}: {} occurrences",
                        total(&defect.pending).count
                    ),
                    number,
                ),
                None => Step::Failed(format!("filed an issue for {what}, but gh named no number")),
            }
        }
    }
}

#[cfg(test)]
mod tests;
