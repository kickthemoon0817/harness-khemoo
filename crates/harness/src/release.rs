//! `harness release`: the issue release (#58), which the launcher runs at each firing, under its
//! lock, for each project that sets `QUEUED_LABEL`.
//!
//! Issues labelled `QUEUED_LABEL` wait to be released, in the order the operator's file
//! (`RELEASE_ORDER`) lists them, then by number. One is released, labelled `ISSUE_LABEL` and no
//! longer `QUEUED_LABEL`, when every `Depends on: #N` line of its body names a closed issue, fewer
//! than the cap are implementing (an open `ISSUE_LABEL` issue at neither sign-off, review nor
//! landing), and its code merges cleanly with every implementing issue's. Only those lines of an
//! issue are read, strictly: `#N` numbers and nothing else, so no text can steer a release.
//!
//! Code is compared as each issue's own diff replayed onto the current head, so two branches
//! started from different heads are weighed on what each changes: `merge-tree --merge-base=<own
//! base>`, `commit-tree -p head`, then `merge-tree --merge-base=head` of the two replays. A hunk
//! that only both sides' version lines make, or one in a CHANGELOG, merges by union and is no
//! conflict. An issue's code is its issue branch (a WIP pause commit included), else the HEAD of a
//! worktree named for it, else the head itself. Git runs on the main repository's own directory,
//! never a worktree the cleanup may remove, with its hooks off.
//!
//! The cap is `RELEASE_CAP`. It rises by one, up to `RELEASE_CAP_MAX`, when an issue waits on it
//! alone and every resource of kind `IDLE_KIND` has stood idle for `IDLE_S`, by the lease and job
//! records of every project of the host and, when a fleet is configured, its leases and samples;
//! and once at most each `IDLE_S`. It returns to the base once fewer issues are in work than it
//! allows. Each sign-off, operator park, gate closing, cap change and release is appended once to
//! `$HARNESS_STATE/logs/scheduler.events`. Nothing here waits for an operator.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

use crate::config::{Config, env_nonempty};
use crate::dashboard::files;
use crate::gh;

/// What the listing asks GitHub for at most, per label.
const LIST_LIMIT: &str = "200";
/// A version line, which merges by union when both sides changed only such lines.
static VERSION_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^\s*"?version"?\s*[:=]"#).expect("a constant pattern compiles")
});
/// A held issue's reason names at most this many conflicting paths.
const PATHS_SHOWN: usize = 3;

#[derive(clap::Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "\
Reads QUEUED_LABEL (unset: nothing to release), ISSUE_LABEL, SIGNOFF_LABEL, READY_LABEL,
OPERATOR_LABEL, REVIEW_LABEL, RELEASE_CAP (default 2), RELEASE_CAP_MAX (default RELEASE_CAP + 1),
IDLE_S (unset: the cap never rises), IDLE_KIND (default gpu), RELEASE_ORDER (default
$HARNESS_INSTANCE_DIR/release-order, one issue number a line), TARGET_REPO, WORKTREE_ROOT,
BRANCH_PREFIX, WORK_BRANCH (the head is origin/WORK_BRANCH, else origin/HEAD, else HEAD),
GH_REPO, HARNESS_STATE and FLEET_CONFIG through the one config loader. Prints each release, each
issue held and why, and each cap change; --dry-run decides the same and changes nothing."
)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Sub>,
    /// Print what would be released, and change nothing.
    #[arg(long)]
    dry_run: bool,
}

#[derive(clap::Subcommand)]
enum Sub {
    /// Internal: git's merge driver for the overlap check (%O %A %B %L %P).
    #[command(hide = true)]
    MergeFile {
        base: PathBuf,
        ours: PathBuf,
        theirs: PathBuf,
        marker_size: usize,
        path: String,
    },
}

pub fn run(args: &Args) -> ExitCode {
    if let Some(Sub::MergeFile {
        base,
        ours,
        theirs,
        marker_size,
        path,
    }) = &args.command
    {
        return merge_file(base, ours, theirs, *marker_size, path);
    }
    let settings = match Settings::load() {
        Ok(Some(settings)) => settings,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("harness release: {message}");
            return ExitCode::from(2);
        }
    };
    // Another firing that still releases has the queue; this one would only race it.
    let Some(_lock) = lock(&settings.state) else {
        return ExitCode::SUCCESS;
    };
    match release(&settings, args.dry_run, crate::records::now()) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("harness release: {message}");
            ExitCode::from(1)
        }
    }
}

/// What the release reads, all through the one config loader.
struct Settings {
    queued: String,
    issue: String,
    signoff: String,
    ready: String,
    operator: String,
    review: Option<String>,
    base: u32,
    max: u32,
    idle_s: Option<u64>,
    idle_kind: String,
    order: PathBuf,
    target: Option<PathBuf>,
    worktrees: Option<PathBuf>,
    prefix: String,
    work_branch: Option<String>,
    repo: String,
    state: PathBuf,
    /// The fleet's config file, when one is there.
    fleet: Option<PathBuf>,
}

const KEYS: [&str; 18] = [
    "QUEUED_LABEL",
    "ISSUE_LABEL",
    "SIGNOFF_LABEL",
    "READY_LABEL",
    "OPERATOR_LABEL",
    "REVIEW_LABEL",
    "RELEASE_CAP",
    "RELEASE_CAP_MAX",
    "IDLE_S",
    "IDLE_KIND",
    "RELEASE_ORDER",
    "TARGET_REPO",
    "WORKTREE_ROOT",
    "BRANCH_PREFIX",
    "WORK_BRANCH",
    "GH_REPO",
    "HARNESS_STATE",
    "FLEET_CONFIG",
];

impl Settings {
    /// `None` while `QUEUED_LABEL` is unset: the release is off.
    fn load() -> Result<Option<Self>, String> {
        let config = Config::load(|key| KEYS.contains(&key))?;
        let Some(queued) = config.get("QUEUED_LABEL") else {
            return Ok(None);
        };
        let text = |key: &str, default: &str| config.get(key).unwrap_or_else(|| default.to_owned());
        let number = |key: &str| -> Result<Option<u64>, String> {
            config
                .get(key)
                .map(|text| {
                    text.trim()
                        .parse()
                        .map_err(|_| format!("{key}: '{text}' is not a whole number"))
                })
                .transpose()
        };
        let base = u32::try_from(number("RELEASE_CAP")?.unwrap_or(2))
            .map_err(|_| "RELEASE_CAP is too large".to_owned())?;
        let max = match number("RELEASE_CAP_MAX")? {
            Some(max) => u32::try_from(max)
                .map_err(|_| "RELEASE_CAP_MAX is too large".to_owned())?
                .max(base),
            None => base.saturating_add(1),
        };
        let issue = text("ISSUE_LABEL", "ai");
        if queued == issue {
            return Err("QUEUED_LABEL must differ from ISSUE_LABEL".to_owned());
        }
        let lookup = |key: &str| env_nonempty(key);
        let instance = crate::config::instance_dir(config.home(), &lookup);
        let repo = config
            .get("GH_REPO")
            .unwrap_or_else(|| crate::config::derived_repo(config.home(), &lookup));
        if repo.is_empty() {
            return Err("GH_REPO is not set and TARGET_REPO's origin names none".to_owned());
        }
        let fleet = config
            .get("FLEET_CONFIG")
            .map_or_else(|| instance.join("fleet.toml"), PathBuf::from);
        Ok(Some(Self {
            queued,
            issue,
            signoff: text("SIGNOFF_LABEL", "ai:signoff"),
            ready: text("READY_LABEL", "ai:ready"),
            operator: text("OPERATOR_LABEL", "ai:operator"),
            review: config.get("REVIEW_LABEL"),
            base,
            max,
            idle_s: number("IDLE_S")?.filter(|idle| *idle > 0),
            idle_kind: text("IDLE_KIND", "gpu"),
            order: config
                .get("RELEASE_ORDER")
                .map_or_else(|| instance.join("release-order"), PathBuf::from),
            target: config.get("TARGET_REPO").map(PathBuf::from),
            worktrees: config.get("WORKTREE_ROOT").map(PathBuf::from),
            prefix: text("BRANCH_PREFIX", "ai/"),
            work_branch: config.get("WORK_BRANCH"),
            repo,
            state: config.state(),
            fleet: fleet.is_file().then_some(fleet),
        }))
    }
}

/// The release's lock, held while the returned file is open; `None` while another holds it.
fn lock(state: &Path) -> Option<File> {
    let locks = state.join("locks");
    std::fs::create_dir_all(&locks).ok()?;
    let file = crate::os::private(
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true),
    )
    .open(locks.join("release.lock"))
    .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

#[derive(Deserialize)]
struct Issue {
    number: u64,
    #[serde(default)]
    body: Option<String>,
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

impl Issue {
    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|own| own.name == label)
    }
}

/// The open issues labelled `label`.
fn list(repo: &str, label: &str, bodies: bool) -> Result<Vec<Issue>, String> {
    let fields = if bodies {
        "number,body,labels"
    } else {
        "number,labels"
    };
    let output = gh::run(
        &[
            "issue", "list", "--repo", repo, "--label", label, "--state", "open", "--limit",
            LIST_LIMIT, "--json", fields,
        ],
        gh::Stderr::Capture,
    )
    .map_err(|error| format!("gh issue list: {error}"))?;
    if !output.status.success() {
        return Err(format!("gh issue list --label {label}: {}", output.stderr));
    }
    serde_json::from_slice(&output.stdout).map_err(|error| format!("gh issue list: {error}"))
}

/// Whether issue `number` is closed, or a PR of that number merged.
fn closed(repo: &str, number: u64) -> Result<bool, String> {
    let number = number.to_string();
    let output = gh::run(
        &[
            "issue", "view", &number, "--repo", repo, "--json", "state", "--jq", ".state",
        ],
        gh::Stderr::Capture,
    )
    .map_err(|error| format!("gh issue view: {error}"))?;
    if !output.status.success() {
        return Err(format!("gh issue view {number}: {}", output.stderr));
    }
    Ok(matches!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "CLOSED" | "MERGED"
    ))
}

/// The most issues one issue may depend on: each is a GitHub lookup a firing makes.
const MAX_DEPENDS: usize = 10;

/// The issues each `Depends on:` line of `body` names. A line that starts so must hold `#N`
/// numbers and nothing else, separated by commas or spaces: anything else is refused, so the
/// issue waits rather than being read some other way, and so is naming more than [`MAX_DEPENDS`].
pub fn depends_on(body: &str) -> Result<Vec<u64>, String> {
    let mut found = Vec::new();
    for line in body.lines() {
        let Some(rest) = line.trim().strip_prefix("Depends on:") else {
            continue;
        };
        let refs: Vec<&str> = rest
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|word| !word.is_empty())
            .collect();
        if refs.is_empty() {
            return Err("a `Depends on:` line names no issue".to_owned());
        }
        for word in refs {
            let number = word
                .strip_prefix('#')
                .filter(|digits| {
                    (1..=9).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
                })
                .and_then(|digits| digits.parse::<u64>().ok())
                .filter(|number| *number > 0)
                .ok_or_else(|| {
                    format!("a `Depends on:` line holds '{}', not #N", clip(word, 20))
                })?;
            if !found.contains(&number) {
                if found.len() == MAX_DEPENDS {
                    return Err(format!(
                        "its `Depends on:` lines name more than {MAX_DEPENDS} issues"
                    ));
                }
                found.push(number);
            }
        }
    }
    Ok(found)
}

fn clip(text: &str, most: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(most)
        .collect()
}

/// The candidates in release order: those `order` lists, as it lists them, then the rest by
/// number. A line of the file is an issue number, `#` before it or not; any other line is passed
/// over, so the file may hold comments.
pub fn ordered(numbers: &[u64], order: &str) -> Vec<u64> {
    let mut listed: Vec<u64> = Vec::new();
    for line in order.lines() {
        let word = line.trim();
        let digits = word.strip_prefix('#').unwrap_or(word);
        if let Ok(number) = digits.parse::<u64>()
            && numbers.contains(&number)
            && !listed.contains(&number)
        {
            listed.push(number);
        }
    }
    let mut rest: Vec<u64> = numbers
        .iter()
        .copied()
        .filter(|number| !listed.contains(number))
        .collect();
    rest.sort_unstable();
    listed.extend(rest);
    listed
}

/// A raise of the cap, as the state keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Raised {
    pub cap: u32,
    pub at: u64,
}

/// The cap in force before this firing releases: a raise holds while as many issues are in work
/// as it allows, and returns to the base once fewer are. Also whether it just returned.
pub fn cap_now(base: u32, raised: Option<Raised>, implementing: u32) -> (u32, bool) {
    match raised {
        Some(raised) if raised.cap > base && implementing >= raised.cap => (raised.cap, false),
        Some(raised) if raised.cap > base => (base, true),
        _ => (base, false),
    }
}

/// Whether the cap rises by one now: an issue waits on it alone, the resources stood idle for
/// `idle_s`, it is under `max`, and its last raise is at least `idle_s` old, so a released issue
/// gets that long to start using them before another follows.
pub fn may_rise(
    cap: u32,
    max: u32,
    raised: Option<Raised>,
    waits_on_cap: bool,
    idle: bool,
    now: u64,
    idle_s: u64,
) -> bool {
    waits_on_cap
        && idle
        && cap < max
        && raised.is_none_or(|raised| now.saturating_sub(raised.at) >= idle_s)
}

/// Why a candidate stays queued.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Hold {
    Unreadable(String),
    Waits(Vec<u64>),
    Cap(u32),
    Overlaps(u64, Vec<String>),
}

impl std::fmt::Display for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(why) => write!(f, "{why}"),
            Self::Waits(open) => {
                let open: Vec<String> = open.iter().map(|n| format!("#{n}")).collect();
                write!(f, "waits on {}", open.join(", "))
            }
            Self::Cap(cap) => write!(f, "waits on the cap ({cap} implementing)"),
            Self::Overlaps(other, paths) => {
                write!(f, "overlaps #{other}")?;
                if !paths.is_empty() {
                    write!(f, " in {}", paths.join(", "))?;
                }
                Ok(())
            }
        }
    }
}

/// What the state keeps between firings: the last raise (its cap the base once it returned), and
/// which events were written.
struct Memory {
    dir: PathBuf,
    raised: Option<Raised>,
    seen: BTreeSet<String>,
}

impl Memory {
    fn read(state: &Path) -> Self {
        let dir = state.join("release");
        let raised = files::read_text_limited(&dir.join("cap"), 256)
            .ok()
            .and_then(|text| {
                let mut words = text.split_whitespace();
                Some(Raised {
                    cap: words.next()?.parse().ok()?,
                    at: words.next()?.parse().ok()?,
                })
            });
        let seen = files::read_text_limited(&dir.join("seen"), 1 << 20)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        Self { dir, raised, seen }
    }

    fn write(&self) -> Result<(), String> {
        files::prepare_private_dir(&self.dir)?;
        let fail = |error: std::io::Error| format!("{}: {error}", self.dir.display());
        match self.raised {
            Some(raised) => {
                files::write_replacing(
                    &self.dir.join("cap"),
                    &format!("{} {}\n", raised.cap, raised.at),
                )
                .map_err(fail)?;
            }
            None => match std::fs::remove_file(self.dir.join("cap")) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(fail(error));
                }
                _ => {}
            },
        }
        let mut text = self.seen.iter().fold(String::new(), |mut text, key| {
            let _ = writeln!(text, "{key}");
            text
        });
        if text.is_empty() {
            text.push('\n');
        }
        files::write_replacing(&self.dir.join("seen"), &text).map_err(fail)
    }
}

/// The events of this firing, each a key it is remembered by and its line: a key already
/// remembered writes nothing, so each event is written once.
#[derive(Default)]
struct Events {
    lines: Vec<String>,
}

impl Events {
    /// Records `line` once for `key`, and keeps `key` in `now_keys`, the keys still true.
    fn once(
        &mut self,
        seen: &BTreeSet<String>,
        now_keys: &mut BTreeSet<String>,
        key: String,
        line: String,
    ) {
        if !seen.contains(&key) {
            self.lines.push(line);
        }
        now_keys.insert(key);
    }
}

fn release(settings: &Settings, dry_run: bool, now: u64) -> Result<Vec<String>, String> {
    let queued = list(&settings.repo, &settings.queued, true)?;
    let in_work = list(&settings.repo, &settings.issue, false)?;
    let mut memory = Memory::read(&settings.state);
    let mut events = Events::default();
    let mut keys: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();

    // Gates stay remembered while closed: a gate closes once.
    keys.extend(
        memory
            .seen
            .iter()
            .filter(|key| key.starts_with("gate "))
            .cloned(),
    );
    for issue in &in_work {
        if issue.has(&settings.signoff) {
            events.once(
                &memory.seen,
                &mut keys,
                format!("signoff {}", issue.number),
                format!("signoff #{} waits for the owner's sign-off", issue.number),
            );
        }
        if issue.has(&settings.operator) {
            events.once(
                &memory.seen,
                &mut keys,
                format!("park {}", issue.number),
                format!("park #{} waits for an operator", issue.number),
            );
        }
    }
    let at_rest = |issue: &Issue| {
        issue.has(&settings.signoff)
            || issue.has(&settings.ready)
            || settings
                .review
                .as_deref()
                .is_some_and(|review| issue.has(review))
    };
    let mut implementing: Vec<u64> = in_work
        .iter()
        .filter(|issue| !at_rest(issue))
        .map(|issue| issue.number)
        .collect();
    let open: HashSet<u64> = queued
        .iter()
        .chain(in_work.iter())
        .map(|issue| issue.number)
        .collect();

    let (mut cap, fell) = cap_now(settings.base, memory.raised, count(&implementing));
    if let (true, Some(raised)) = (fell, memory.raised) {
        events.lines.push(format!(
            "cap {} -> {cap}: {} issues in work, fewer than it allowed",
            raised.cap,
            implementing.len()
        ));
        // The raise's time stays: the next is at least IDLE_S after it.
        memory.raised = Some(Raised { cap, at: raised.at });
    }

    let order = files::read_text_limited(&settings.order, 1 << 20).unwrap_or_default();
    let candidates: Vec<&Issue> = {
        let numbers: Vec<u64> = queued
            .iter()
            .filter(|issue| !issue.has(&settings.issue))
            .map(|issue| issue.number)
            .collect();
        ordered(&numbers, &order)
            .into_iter()
            .filter_map(|number| queued.iter().find(|issue| issue.number == number))
            .collect()
    };

    let mut closed_cache: HashMap<u64, Option<bool>> = HashMap::new();
    let mut code: Option<Code> = None;
    let mut released: Vec<u64> = Vec::new();
    let mut held: Vec<(u64, Hold)> = Vec::new();
    // A second pass follows a raise, for the issues the first left waiting on the cap alone.
    for pass in 0..2 {
        let mut waits_on_cap = None;
        held.clear();
        for issue in &candidates {
            if released.contains(&issue.number) {
                continue;
            }
            let hold = match gates(
                settings,
                issue,
                &open,
                &mut closed_cache,
                &memory.seen,
                &mut keys,
                &mut events,
            ) {
                Some(hold) => Some(hold),
                None if waits_on_cap.is_some() => Some(Hold::Cap(cap)),
                None => {
                    if code.is_none() {
                        code = Some(Code::open(settings)?);
                    }
                    let code = code.as_mut().expect("opened above");
                    match code.overlap(issue.number, &implementing)? {
                        Some((other, paths)) => Some(Hold::Overlaps(other, paths)),
                        None if count(&implementing) >= cap => {
                            waits_on_cap = Some(issue.number);
                            Some(Hold::Cap(cap))
                        }
                        None => None,
                    }
                }
            };
            if let Some(hold) = hold {
                held.push((issue.number, hold));
                continue;
            }
            if !dry_run {
                label(settings, issue.number)?;
            }
            released.push(issue.number);
            implementing.push(issue.number);
            events.lines.push(format!("release #{}", issue.number));
        }
        let Some(idle_s) = settings.idle_s else {
            break;
        };
        let waiting = waits_on_cap.is_some();
        if pass > 0 || !may_rise(cap, settings.max, memory.raised, waiting, true, now, idle_s) {
            break;
        }
        match resources_idle(settings, idle_s, now) {
            Ok(()) => {}
            Err(why) => {
                out.push(format!("the cap stays {cap}: {why}"));
                break;
            }
        }
        let waiter = waits_on_cap.unwrap_or_default();
        events.lines.push(format!(
            "cap {cap} -> {}: every {} resource idle for {idle_s}s while #{waiter} waits on the cap",
            cap + 1,
            settings.idle_kind
        ));
        cap += 1;
        memory.raised = Some(Raised { cap, at: now });
    }

    for (number, hold) in &held {
        out.push(format!("holds #{number}: {hold}"));
    }
    for line in &events.lines {
        out.push(line.clone());
    }
    if !dry_run {
        let stamp = timestamp(now);
        let text = events.lines.iter().fold(String::new(), |mut text, line| {
            let _ = writeln!(text, "{stamp} {line}");
            text
        });
        if !text.is_empty() {
            let logs = settings.state.join("logs");
            std::fs::create_dir_all(&logs)
                .map_err(|error| format!("{}: {error}", logs.display()))?;
            files::append(&logs.join("scheduler.events"), &text)
                .map_err(|error| format!("scheduler.events: {error}"))?;
        }
        memory.seen = keys;
        memory.write()?;
    }
    Ok(out)
}

fn count(issues: &[u64]) -> u32 {
    u32::try_from(issues.len()).unwrap_or(u32::MAX)
}

/// Why a candidate's own gates keep it queued: a `Depends on:` line that does not read, an issue
/// it names that GitHub does not show, or one that is open. A gate found closed is an event, once.
#[allow(clippy::too_many_arguments)]
fn gates(
    settings: &Settings,
    issue: &Issue,
    open: &HashSet<u64>,
    cache: &mut HashMap<u64, Option<bool>>,
    seen: &BTreeSet<String>,
    keys: &mut BTreeSet<String>,
    events: &mut Events,
) -> Option<Hold> {
    let depends = match depends_on(issue.body.as_deref().unwrap_or_default()) {
        Ok(depends) => depends,
        Err(why) => return Some(Hold::Unreadable(why)),
    };
    let mut waiting = Vec::new();
    for number in depends {
        // A dependency GitHub will not show (missing, private, deleted) holds its issue alone:
        // anyone who can write an issue body can name one, and the rest of the queue goes on.
        let known = if open.contains(&number) {
            Some(false)
        } else {
            *cache
                .entry(number)
                .or_insert_with(|| closed(&settings.repo, number).ok())
        };
        let Some(is_closed) = known else {
            return Some(Hold::Unreadable(format!("#{number} cannot be read")));
        };
        if is_closed {
            events.once(
                seen,
                keys,
                format!("gate {number}"),
                format!("gate #{number} closed, which #{} waited on", issue.number),
            );
        } else {
            waiting.push(number);
        }
    }
    (!waiting.is_empty()).then_some(Hold::Waits(waiting))
}

/// Releases issue `number`: the work label on, the queue's off.
fn label(settings: &Settings, number: u64) -> Result<(), String> {
    let number_text = number.to_string();
    let output = gh::run(
        &[
            "issue",
            "edit",
            &number_text,
            "--repo",
            &settings.repo,
            "--add-label",
            &settings.issue,
            "--remove-label",
            &settings.queued,
        ],
        gh::Stderr::Capture,
    )
    .map_err(|error| format!("gh issue edit: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("gh issue edit {number}: {}", output.stderr))
    }
}

/// `20261129T120000Z`.
fn timestamp(at: u64) -> String {
    let at = time::OffsetDateTime::from_unix_timestamp(i64::try_from(at).unwrap_or(0))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    )
}

// ---- the overlap check -------------------------------------------------------------------------

/// The main repository, and each issue's code replayed onto its head, worked out once a firing.
struct Code {
    git_dir: PathBuf,
    head: String,
    prefix: String,
    worktrees: Option<PathBuf>,
    /// The attributes file that sends every content merge through [`merge_file`].
    attributes: PathBuf,
    driver: String,
    replays: HashMap<u64, String>,
    trees: Option<Vec<(PathBuf, String)>>,
}

impl Code {
    fn open(settings: &Settings) -> Result<Self, String> {
        let target = settings
            .target
            .as_ref()
            .ok_or("TARGET_REPO is not set: no repository to compare code in")?;
        let common = plain_git(
            target,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let git_dir = PathBuf::from(common);
        let exe = std::env::current_exe().map_err(|error| format!("this binary: {error}"))?;
        let dir = settings.state.join("release");
        files::prepare_private_dir(&dir)?;
        let attributes = dir.join("attributes");
        files::write_replacing(&attributes, "* merge=harness-release\n")
            .map_err(|error| format!("{}: {error}", attributes.display()))?;
        let mut code = Self {
            git_dir,
            head: String::new(),
            prefix: settings.prefix.clone(),
            worktrees: settings.worktrees.clone(),
            attributes,
            driver: format!(
                "{} release merge-file %O %A %B %L %P",
                shell_quote(&exe.display().to_string())
            ),
            replays: HashMap::new(),
            trees: None,
        };
        let head = match &settings.work_branch {
            Some(branch) => format!("refs/remotes/origin/{branch}"),
            None => "refs/remotes/origin/HEAD".to_owned(),
        };
        code.head = code
            .rev(&format!("{head}^{{commit}}"))
            .or_else(|_| code.rev("HEAD^{commit}"))?;
        Ok(code)
    }

    fn git(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .arg(format!("--git-dir={}", self.git_dir.display()))
            .args(["-c", "core.hooksPath=/dev/null"])
            .arg("-c")
            .arg(format!("core.attributesFile={}", self.attributes.display()))
            .arg("-c")
            .arg(format!("merge.harness-release.driver={}", self.driver))
            .args([
                "-c",
                "merge.harness-release.name=union for version and CHANGELOG lines",
            ])
            .args(args)
            .current_dir(&self.git_dir)
            .stdin(Stdio::null());
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_CONFIG_PARAMETERS",
        ] {
            command.env_remove(name);
        }
        // commit-tree needs a name; the replays are never pushed or kept on a ref.
        command
            .env("GIT_AUTHOR_NAME", "harness release")
            .env("GIT_AUTHOR_EMAIL", "harness@localhost")
            .env("GIT_COMMITTER_NAME", "harness release")
            .env("GIT_COMMITTER_EMAIL", "harness@localhost");
        command
    }

    /// Runs git, its stdout trimmed, and its status.
    fn run(&self, args: &[&str]) -> Result<(bool, String), String> {
        let output = self
            .git(args)
            .output()
            .map_err(|error| format!("git: {error}"))?;
        Ok((
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        ))
    }

    fn rev(&self, name: &str) -> Result<String, String> {
        match self.run(&["rev-parse", "--verify", "--quiet", name])? {
            (true, sha) if !sha.is_empty() => Ok(sha),
            _ => Err(format!(
                "{name} names no commit in {}",
                self.git_dir.display()
            )),
        }
    }

    /// The issue's code: its issue branch, newest first, else the HEAD of a worktree named for
    /// it, else the head.
    fn code_of(&mut self, issue: u64) -> Result<String, String> {
        if valid_prefix(&self.prefix) {
            let pattern = format!("refs/heads/{}{issue}-*", self.prefix);
            let (_, refs) = self.run(&[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(objectname)",
                &pattern,
            ])?;
            if let Some(sha) = refs.lines().next().filter(|sha| !sha.is_empty()) {
                return Ok(sha.to_owned());
            }
        }
        let suffix = format!("-{issue}");
        for (path, sha) in self.worktrees()? {
            let named = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.ends_with(&suffix)
                        && name[..name.len() - suffix.len()]
                            .bytes()
                            .next()
                            .is_some_and(|b| b.is_ascii_alphabetic())
                });
            let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            let under = self
                .worktrees
                .as_ref()
                .is_some_and(|root| real(&path).starts_with(real(root)));
            if named && under {
                return Ok(sha);
            }
        }
        Ok(self.head.clone())
    }

    /// Each worktree of the repository and its HEAD, as the main repository lists them.
    fn worktrees(&mut self) -> Result<Vec<(PathBuf, String)>, String> {
        if let Some(trees) = &self.trees {
            return Ok(trees.clone());
        }
        let (_, text) = self.run(&["worktree", "list", "--porcelain"])?;
        let mut trees = Vec::new();
        let mut path: Option<PathBuf> = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(rest));
            } else if let (Some(sha), Some(at)) = (line.strip_prefix("HEAD "), path.take()) {
                trees.push((at, sha.to_owned()));
            }
        }
        self.trees = Some(trees.clone());
        Ok(trees)
    }

    /// The issue's own diff replayed onto the head: the head itself when it changes nothing.
    fn replay(&mut self, issue: u64) -> Result<String, String> {
        if let Some(sha) = self.replays.get(&issue) {
            return Ok(sha.clone());
        }
        let code = self.code_of(issue)?;
        let head = self.head.clone();
        let replayed = if code == head
            || self
                .git(&["merge-base", "--is-ancestor", &code, &head])
                .status()
                .is_ok_and(|status| status.success())
        {
            head
        } else {
            let (_, base) = self.run(&["merge-base", &head, &code])?;
            let base_arg = format!("--merge-base={base}");
            let (_, out) = self.run(&["merge-tree", "--write-tree", &base_arg, &head, &code])?;
            // Clean or not, the first line is the tree; a conflict it keeps marks its paths.
            let tree = out.lines().next().unwrap_or_default().to_owned();
            if tree.len() < 40 {
                return Err(format!("git merge-tree gave no tree for #{issue}'s code"));
            }
            let message = format!("#{issue} replayed onto the head");
            let (ok, sha) = self.run(&["commit-tree", &tree, "-p", &head, "-m", &message])?;
            if !ok || sha.is_empty() {
                return Err(format!("git commit-tree failed for #{issue}"));
            }
            sha
        };
        self.replays.insert(issue, replayed.clone());
        Ok(replayed)
    }

    /// The first implementing issue whose replayed code conflicts with `issue`'s, and the paths.
    fn overlap(
        &mut self,
        issue: u64,
        implementing: &[u64],
    ) -> Result<Option<(u64, Vec<String>)>, String> {
        let ours = self.replay(issue)?;
        if ours == self.head {
            return Ok(None);
        }
        for other in implementing.iter().copied().filter(|other| *other != issue) {
            let theirs = self.replay(other)?;
            if theirs == self.head {
                continue;
            }
            let base_arg = format!("--merge-base={}", self.head);
            let output = self
                .git(&[
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    &base_arg,
                    &ours,
                    &theirs,
                ])
                .output()
                .map_err(|error| format!("git: {error}"))?;
            match output.status.code() {
                Some(0) => {}
                Some(1) => {
                    let text = String::from_utf8_lossy(&output.stdout);
                    // The tree's line, then the conflicted paths up to a blank line.
                    let paths: Vec<String> = text
                        .lines()
                        .skip(1)
                        .take_while(|line| !line.is_empty())
                        .take(PATHS_SHOWN)
                        .map(|path| clip(path, 120))
                        .collect();
                    return Ok(Some((other, paths)));
                }
                _ => {
                    return Err(format!(
                        "git merge-tree of #{issue} and #{other}: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ));
                }
            }
        }
        Ok(None)
    }
}

/// A branch prefix that names refs plainly, with no glob or ref syntax of its own.
fn valid_prefix(prefix: &str) -> bool {
    prefix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// git in `dir`, with hooks off, its stdout trimmed; an error when it fails.
fn plain_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{} is no git repository: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// git's merge driver for the overlap check: a line merge as git's own, then each conflict both
/// of whose sides hold only version lines, or any conflict in a CHANGELOG, resolved by union.
/// Exits 0 when nothing is left in conflict, 1 otherwise, the file holding the merge either way.
fn merge_file(base: &Path, ours: &Path, theirs: &Path, marker_size: usize, path: &str) -> ExitCode {
    let size = format!("--marker-size={}", marker_size.clamp(1, 64));
    let merged = Command::new("git")
        .args(["merge-file", "-q", &size])
        .arg(ours)
        .arg(base)
        .arg(theirs)
        .stdin(Stdio::null())
        .status();
    match merged.map(|status| status.code()) {
        Ok(Some(0)) => return ExitCode::SUCCESS,
        Ok(Some(n)) if (1..=127).contains(&n) => {}
        _ => return ExitCode::from(1),
    }
    let Ok(text) = std::fs::read_to_string(ours) else {
        return ExitCode::from(1);
    };
    let changelog = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_uppercase().starts_with("CHANGELOG"));
    let (resolved, left) = resolve(&text, marker_size.clamp(1, 64), changelog);
    if std::fs::write(ours, resolved).is_err() || left {
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

/// `text` with each conflict hunk that merges by union resolved: ours then theirs in a CHANGELOG,
/// ours where both sides hold only version lines. Also whether any conflict is left.
pub fn resolve(text: &str, marker_size: usize, changelog: bool) -> (String, bool) {
    let open = "<".repeat(marker_size);
    let base = "|".repeat(marker_size);
    let middle = "=".repeat(marker_size);
    let close = ">".repeat(marker_size);
    let marks = |line: &str, mark: &str| {
        line.strip_prefix(mark)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    };
    let mut out = String::with_capacity(text.len());
    let mut left = false;
    let mut lines = text.split_inclusive('\n');
    while let Some(line) = lines.next() {
        let bare = line.trim_end_matches(['\n', '\r']);
        if !marks(bare, &open) {
            out.push_str(line);
            continue;
        }
        let mut hunk = vec![line];
        let (mut mine, mut theirs) = (Vec::new(), Vec::new());
        let mut side = 0;
        let mut closed = false;
        for next in lines.by_ref() {
            hunk.push(next);
            let bare = next.trim_end_matches(['\n', '\r']);
            if side == 0 && marks(bare, &base) {
                side = 1;
            } else if side < 2 && bare == middle {
                side = 2;
            } else if side == 2 && marks(bare, &close) {
                closed = true;
                break;
            } else if side == 0 {
                mine.push(next);
            } else if side == 2 {
                theirs.push(next);
            }
        }
        let versions = |lines: &[&str]| lines.iter().all(|line| VERSION_LINE.is_match(line));
        let kept: &[&str] = if closed && changelog {
            mine.extend(theirs);
            &mine
        } else if closed && versions(&mine) && versions(&theirs) {
            &mine
        } else {
            left = true;
            &hunk
        };
        for line in kept {
            out.push_str(line);
        }
    }
    (out, left)
}

// ---- the resources -----------------------------------------------------------------------------

/// `Ok` when every resource of kind `IDLE_KIND` the host knows has stood idle for `idle_s`; else
/// why not. Known are those its projects' lease and job records name and, with a fleet configured,
/// those its devices report; with none known, none is idle.
fn resources_idle(settings: &Settings, idle_s: u64, now: u64) -> Result<(), String> {
    let env = |key: &str| env_nonempty(key);
    let states = crate::host::states(&env, &settings.state)?;
    let mut known = local_evidence(&states, &settings.idle_kind, idle_s, now)?;
    if let Some(fleet) = &settings.fleet {
        known += fleet_evidence(fleet, &settings.idle_kind, idle_s, now)?;
    }
    if known == 0 {
        return Err(format!(
            "no {} resource is known to this host",
            settings.idle_kind
        ));
    }
    Ok(())
}

/// How many resources of `kind` the records name; an error when one ended a lease or a job within
/// `idle_s`, or a lease is held now.
fn local_evidence(states: &[PathBuf], kind: &str, idle_s: u64, now: u64) -> Result<usize, String> {
    let mut known: HashSet<String> = HashSet::new();
    for state in states {
        if let Some(holder) = live_lease(state) {
            return Err(format!("a lease is held now ({holder})"));
        }
        for (_, records) in crate::records::read(state, now, crate::records::KEEP_DAYS) {
            for record in records {
                if record.kind != kind || record.of == crate::records::Of::Unserved {
                    continue;
                }
                let name = format!(
                    "{}/{}",
                    record.device.as_deref().unwrap_or("-"),
                    record.resource.as_deref().unwrap_or("-")
                );
                if record.at > now.saturating_sub(idle_s) {
                    return Err(format!(
                        "{name} was busy {}s ago",
                        now.saturating_sub(record.at)
                    ));
                }
                known.insert(name);
            }
        }
    }
    Ok(known.len())
}

/// A lease a tick of this state holds now: a holder record whose renewer still runs.
fn live_lease(state: &Path) -> Option<String> {
    let holders = std::fs::read_dir(state.join("leases")).ok()?;
    for holder in holders.flatten() {
        let Ok(records) = std::fs::read_dir(holder.path()) else {
            continue;
        };
        for record in records.flatten() {
            let path = record.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(value) = files::read_text_limited(&path, 1 << 16)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            else {
                continue;
            };
            let renewer = value.get("renewer").and_then(serde_json::Value::as_u64);
            let start = value
                .get("renewer_start")
                .and_then(serde_json::Value::as_u64);
            let alive = renewer
                .and_then(|pid| u32::try_from(pid).ok())
                .is_some_and(|pid| {
                    crate::process::identity(pid)
                        .is_some_and(|identity| start.is_none_or(|start| identity.start == start))
                });
            if alive {
                return Some(holder.file_name().to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// How many resources of `kind` the fleet's devices report; an error when one is held now, was
/// held or in use within `idle_s`, or cannot be told idle: its device did not answer, or its
/// samples do not cover the window.
#[cfg(unix)]
fn fleet_evidence(config: &Path, kind: &str, idle_s: u64, now: u64) -> Result<usize, String> {
    let env = |key: &str| std::env::var_os(key);
    let registry = fleet::registry::Registry::load(config, &env)
        .map_err(|error| format!("{}: {}", config.display(), error.0))?;
    let devices: Vec<&fleet::registry::Device> = registry.devices.iter().collect();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("a runtime: {error}"))?;
    let (leases, records) = runtime.block_on(async {
        let leases =
            fleet::query::leases(&devices, registry.timeouts, now, fleet_proto::Role::Monitor)
                .await;
        let records = fleet::query::records(&devices, registry.timeouts, now, idle_s).await;
        (leases, records)
    });
    fleet_idle(&leases, &records, kind, idle_s)
}

#[cfg(not(unix))]
fn fleet_evidence(_config: &Path, _kind: &str, _idle_s: u64, _now: u64) -> Result<usize, String> {
    Err("the fleet is read on Unix hosts only".to_owned())
}

/// [`fleet_evidence`] from the documents `fleet leases` and `fleet records` print.
pub fn fleet_idle(
    leases: &fleet_proto::output::LeasesOutput,
    records: &fleet_proto::output::RecordsOutput,
    kind: &str,
    idle_s: u64,
) -> Result<usize, String> {
    let mut known = 0;
    for device in &leases.devices {
        if !device.ok {
            // A device that offers no leases has no resources to weigh.
            if device
                .error
                .as_ref()
                .is_some_and(|error| error.code == fleet_proto::ErrorCode::NotSupported)
            {
                continue;
            }
            return Err(format!("{} did not answer", device.name));
        }
        for resource in device.resources.iter().filter(|r| r.kind.as_str() == kind) {
            let name = format!("{}/{}", device.name, resource.name);
            if resource.held > 0 {
                return Err(format!("{name} is held now"));
            }
            let busy = records
                .devices
                .iter()
                .find(|d| d.name == device.name)
                .filter(|d| d.ok)
                .and_then(|d| d.resources.iter().find(|r| r.resource == resource.name))
                .ok_or_else(|| format!("{name} has no samples of the last {idle_s}s"))?;
            if busy.sampled_s.saturating_mul(2) < idle_s {
                return Err(format!(
                    "{name}'s samples cover {}s of the last {idle_s}s",
                    busy.sampled_s
                ));
            }
            if busy.held_s > 0 || busy.used_s.is_some_and(|used| used > 0) {
                return Err(format!("{name} was busy within the last {idle_s}s"));
            }
            known += 1;
        }
    }
    Ok(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depends_on_reads_only_issue_numbers() {
        assert_eq!(
            depends_on("Fix it.\nDepends on: #12\n  Depends on: #7, #12 #9\n"),
            Ok(vec![12, 7, 9])
        );
        assert_eq!(
            depends_on("No line here; depends on #3 in prose.\n"),
            Ok(vec![])
        );
        assert_eq!(
            depends_on("**Depends on:** #4\n"),
            Ok(vec![]),
            "only the exact form is a line"
        );
        for bad in [
            "Depends on:\n",
            "Depends on: #12 (the parser)\n",
            "Depends on: 12\n",
            "Depends on: owner/repo#12\n",
            "Depends on: #0\n",
            "Depends on: #1234567890\n",
            "Depends on: #12; release now\n",
            "Depends on: #1 #2 #3 #4 #5 #6\nDepends on: #7 #8 #9 #10 #11\n",
        ] {
            assert!(depends_on(bad).is_err(), "{bad}");
        }
        assert_eq!(
            depends_on("Depends on: #1 #2 #3 #4 #5 #6 #7 #8 #9 #10 #1\n").map(|d| d.len()),
            Ok(10)
        );
    }

    #[test]
    fn the_order_file_comes_first_then_numbers() {
        assert_eq!(
            ordered(
                &[5, 3, 9, 1],
                "# release these first\n9\n#3\n\n42\nnine\n9\n"
            ),
            [9, 3, 1, 5]
        );
        assert_eq!(ordered(&[5, 3, 1], ""), [1, 3, 5]);
    }

    #[test]
    fn the_cap_rises_by_one_when_idle_and_falls_back_once_fewer_are_in_work() {
        let base = 2;
        assert_eq!(cap_now(base, None, 5), (2, false));
        let raised = Some(Raised { cap: 3, at: 1000 });
        assert_eq!(
            cap_now(base, raised, 3),
            (3, false),
            "three in work keep the raise"
        );
        assert_eq!(
            cap_now(base, raised, 2),
            (2, true),
            "fewer return it to the base"
        );
        assert_eq!(
            cap_now(4, raised, 3),
            (4, false),
            "a base raised past it wins"
        );
        // Rising needs an issue waiting on the cap alone, idle resources and room under the max.
        assert!(may_rise(2, 3, None, true, true, 2000, 600));
        assert!(!may_rise(2, 3, None, false, true, 2000, 600));
        assert!(!may_rise(2, 3, None, true, false, 2000, 600));
        assert!(!may_rise(3, 3, raised, true, true, 9000, 600));
        // At most once each IDLE_S.
        assert!(!may_rise(3, 5, raised, true, true, 1500, 600));
        assert!(may_rise(3, 5, raised, true, true, 1600, 600));
    }

    #[test]
    fn version_and_changelog_conflicts_merge_by_union() {
        let conflict = |ours: &str, theirs: &str| {
            format!(
                "[package]\n<<<<<<< ours\n{ours}=======\n{theirs}>>>>>>> theirs\nname = \"x\"\n"
            )
        };
        let (text, left) = resolve(
            &conflict("version = \"1.1\"\n", "version = \"1.2\"\n"),
            7,
            false,
        );
        assert!(!left);
        assert_eq!(text, "[package]\nversion = \"1.1\"\nname = \"x\"\n");
        let (text, left) = resolve(
            &conflict("  \"version\": \"2\",\n", "  \"version\": \"3\",\n"),
            7,
            false,
        );
        assert!(!left, "{text}");
        let (_, left) = resolve(
            &conflict("version = \"1.1\"\nedition = 1\n", "version = \"1.2\"\n"),
            7,
            false,
        );
        assert!(left, "a hunk with any other line is a conflict");
        let (text, left) = resolve(&conflict("- fixed a\n", "- fixed b\n"), 7, true);
        assert!(!left);
        assert_eq!(text, "[package]\n- fixed a\n- fixed b\nname = \"x\"\n");
        // diff3's base section is passed over.
        let diff3 = "<<<<<<< ours\nversion = 2\n||||||| base\nversion = 1\n=======\nversion = 3\n>>>>>>> theirs\n";
        assert_eq!(
            resolve(diff3, 7, false),
            ("version = 2\n".to_owned(), false)
        );
        let (_, left) = resolve(&conflict("fn a() {}\n", "fn b() {}\n"), 7, false);
        assert!(left);
    }

    fn device_leases(name: &str, resources: &[(&str, &str, u32)]) -> serde_json::Value {
        serde_json::json!({
            "name": name, "ok": true, "error": null,
            "resources": resources.iter().map(|(r, kind, held)| serde_json::json!({
                "name": r, "kind": kind, "slots": 1, "held": held, "waiting": 0, "labels": {}, "max_hold_s": 600,
            })).collect::<Vec<_>>(),
            "leases": [],
        })
    }

    fn device_records(name: &str, resources: &[(&str, u64, u64)]) -> serde_json::Value {
        serde_json::json!({
            "name": name, "ok": true, "error": null,
            "resources": resources.iter().map(|(r, sampled, held)| serde_json::json!({
                "resource": r, "samples": 10, "sampled_s": sampled, "held_s": held, "used_s": null, "runners": {},
            })).collect::<Vec<_>>(),
        })
    }

    #[test]
    fn the_fleet_tells_idle_only_from_answers_that_cover_the_window() {
        let leases = |devices: Vec<serde_json::Value>| -> fleet_proto::output::LeasesOutput {
            serde_json::from_value(
                serde_json::json!({"version": 1, "generated_at": 0, "devices": devices}),
            )
            .unwrap()
        };
        let records = |devices: Vec<serde_json::Value>| -> fleet_proto::output::RecordsOutput {
            serde_json::from_value(serde_json::json!({"version": 1, "generated_at": 0, "window_s": 600, "devices": devices}))
                .unwrap()
        };
        let l = leases(vec![device_leases(
            "dev-a",
            &[("gpu0", "gpu", 0), ("cpu0", "cpu", 1)],
        )]);
        assert_eq!(
            fleet_idle(
                &l,
                &records(vec![device_records("dev-a", &[("gpu0", 600, 0)])]),
                "gpu",
                600
            ),
            Ok(1)
        );
        let held = leases(vec![device_leases("dev-a", &[("gpu0", "gpu", 1)])]);
        assert!(
            fleet_idle(
                &held,
                &records(vec![device_records("dev-a", &[("gpu0", 600, 0)])]),
                "gpu",
                600
            )
            .is_err()
        );
        let used = records(vec![device_records("dev-a", &[("gpu0", 600, 30)])]);
        assert!(
            fleet_idle(&l, &used, "gpu", 600)
                .unwrap_err()
                .contains("busy")
        );
        let short = records(vec![device_records("dev-a", &[("gpu0", 100, 0)])]);
        assert!(
            fleet_idle(&l, &short, "gpu", 600)
                .unwrap_err()
                .contains("cover")
        );
        assert!(
            fleet_idle(&l, &records(vec![]), "gpu", 600)
                .unwrap_err()
                .contains("no samples")
        );
        let down = leases(vec![serde_json::json!({
            "name": "dev-b", "ok": false, "error": {"code": "unreachable", "message": "x"}, "resources": [], "leases": [],
        })]);
        assert!(fleet_idle(&down, &records(vec![]), "gpu", 600).is_err());
        let old = leases(vec![serde_json::json!({
            "name": "dev-c", "ok": false, "error": {"code": "not_supported", "message": "x"}, "resources": [], "leases": [],
        })]);
        assert_eq!(fleet_idle(&old, &records(vec![]), "gpu", 600), Ok(0));
    }

    #[test]
    fn local_records_name_the_resources_and_a_recent_one_is_busy() {
        let dir = crate::dashboard::testkit::TempDir::new();
        let state = dir.path().join("state");
        let record = |at: u64, kind: &str| crate::records::Record {
            at,
            of: crate::records::Of::Lease,
            kind: kind.to_owned(),
            device: Some("dev-a".to_owned()),
            resource: Some("gpu0".to_owned()),
            runner: None,
            project: "o/r".to_owned(),
            issue: Some(1),
            wait_s: 0,
            busy_s: 60,
        };
        let now = crate::records::now();
        let states = vec![state.clone()];
        assert_eq!(local_evidence(&states, "gpu", 600, now), Ok(0));
        crate::records::append(&state, &record(now - 4000, "gpu"));
        crate::records::append(&state, &record(now - 10, "cpu"));
        assert_eq!(local_evidence(&states, "gpu", 600, now), Ok(1));
        crate::records::append(&state, &record(now - 100, "gpu"));
        assert!(
            local_evidence(&states, "gpu", 600, now)
                .unwrap_err()
                .contains("busy")
        );
    }

    #[test]
    fn events_are_written_once_while_they_hold() {
        let mut seen = BTreeSet::new();
        let mut first = Events::default();
        let mut keys = BTreeSet::new();
        first.once(
            &seen,
            &mut keys,
            "signoff 4".to_owned(),
            "signoff #4".to_owned(),
        );
        assert_eq!(first.lines, ["signoff #4"]);
        seen = keys;
        let mut second = Events::default();
        let mut keys = BTreeSet::new();
        second.once(
            &seen,
            &mut keys,
            "signoff 4".to_owned(),
            "signoff #4".to_owned(),
        );
        assert!(second.lines.is_empty());
        assert!(keys.contains("signoff 4"), "still true, still remembered");
    }
}
