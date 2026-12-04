//! `harness release`: the issue release (#58), which the launcher runs at each firing, under its
//! lock, for each project that sets `QUEUED_LABEL`. It runs from cron's launcher only, never from a
//! tick: `gh` here inherits the launcher's environment, the config's `GH_TOKEN` among it.
//!
//! Issues labelled `QUEUED_LABEL` wait to be released, in the order the operator's file
//! (`RELEASE_ORDER`) lists them, then by number. One is released, labelled `ISSUE_LABEL` and no
//! longer `QUEUED_LABEL`, when every `Depends on: #N` line of its body names a closed issue, fewer
//! than the cap are implementing (an open `ISSUE_LABEL` issue at neither sign-off, review nor
//! landing), and its code merges cleanly with every implementing issue's. Only those lines of an
//! issue are read, strictly: `#N` numbers and nothing else, so no text can steer a release, and a
//! line that only nearly reads so holds its issue rather than being passed over.
//!
//! Code is compared as each issue's own diff replayed onto the current head, so two branches
//! started from different heads are weighed on what each changes: `merge-tree --merge-base=<own
//! base>`, `commit-tree -p head`, then `merge-tree --merge-base=head` of the two replays. A conflict
//! in a CHANGELOG the config names, or of nothing but the version key in a manifest it names,
//! merges by union and is no conflict. An issue's code is the state of its worktree, uncommitted
//! edits to tracked files included, else its one issue branch (a WIP pause commit included), here
//! or only on origin, else the head.
//!
//! Ticks write the target repository's config and attributes, which could name commands for git
//! to run: so the comparison runs in a bare repository of the release's own, which borrows the
//! target's objects through its alternates and reads the target's refs and worktrees only as
//! lists. Its config and attributes are the harness's alone, no system or user config is read, no
//! replace ref or protocol applies, and no token reaches git.
//!
//! The cap is `RELEASE_CAP`. It rises by one, up to `RELEASE_CAP_MAX`, when an issue waits on it
//! alone and every resource of kind `IDLE_KIND` has stood idle for `IDLE_S`, by the lease and job
//! records of every project of the host and, when a fleet is configured, its leases and samples;
//! and once at most each `IDLE_S`. It returns to the base once fewer issues are in work than it
//! allows. Each sign-off, operator park, gate closing, cap change and release is appended once to
//! `$HARNESS_STATE/logs/scheduler.events`, as it happens. Nothing here waits for an operator.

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
/// The most issues one issue may depend on.
const MAX_DEPENDS: usize = 10;
/// The most dependencies one firing asks GitHub about, and how many one query asks: each firing
/// then makes a bounded number of calls, however long the queue.
const LOOKUP_BUDGET: usize = 100;
const LOOKUP_BATCH: usize = 50;
/// How long a dependency found closed is taken as closed without asking again, and one found open
/// as open: those a firing need not ask about leave its budget to the candidates after them.
const CLOSED_TTL_S: u64 = 6 * 3600;
const OPEN_TTL_S: u64 = 600;
/// A held issue's reason names at most this many conflicting paths.
const PATHS_SHOWN: usize = 3;
/// Replays are dated alike, so the same replay is the same object at every firing.
const REPLAY_DATE: &str = "1700000000 +0000";
/// The CHANGELOGs, by path, whose conflicts merge by union.
const UNION_FILES: &str = "CHANGELOG.md CHANGELOG CHANGES.md";
/// The manifests, by name anywhere (or by path, with a `/`), whose version key merges by union.
const VERSION_FILES: &str = "Cargo.toml package.json pyproject.toml VERSION";

/// A manifest's version key and its value, and nothing else on the line.
static VERSION_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*"?version"?\s*[:=]\s*"?[0-9A-Za-z.+-]*"?\s*,?\s*$"#)
        .expect("a constant pattern compiles")
});
/// A `VERSION` file's one line.
static VERSION_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*v?[0-9][0-9A-Za-z.+-]*\s*$").expect("a constant pattern compiles")
});
/// What makes a line read as a dependency once invisible and markdown characters are gone: one
/// that starts so, or names an issue after saying so.
static DEPENDS_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\W*depends\s*on").expect("a constant pattern compiles"));
static DEPENDS_ANY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)depends\s*on.*#\s*\d").expect("a constant pattern compiles"));
static NOT_READ: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{Cf}*_`~>]").expect("a constant pattern compiles"));

#[derive(clap::Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "\
Reads QUEUED_LABEL (unset: nothing to release), ISSUE_LABEL, SIGNOFF_LABEL, READY_LABEL,
OPERATOR_LABEL, REVIEW_LABEL, RELEASE_CAP (default 2), RELEASE_CAP_MAX (default RELEASE_CAP + 1),
IDLE_S (unset: the cap never rises), IDLE_KIND (default gpu), RELEASE_ORDER (default
$HARNESS_INSTANCE_DIR/release-order, one issue number a line), RELEASE_UNION_FILES,
RELEASE_VERSION_FILES, TARGET_REPO, WORKTREE_ROOT, BRANCH_PREFIX, WORK_BRANCH (the head is
origin/WORK_BRANCH, or origin/HEAD without it, else HEAD), GH_REPO, HARNESS_STATE and FLEET_CONFIG through
the one config loader. Prints each release, each issue held and why, each cap change, and a line
`note: ...` for what the launcher logs; --dry-run decides the same and changes nothing."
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
    union_files: String,
    version_files: String,
    target: Option<PathBuf>,
    worktrees: Option<PathBuf>,
    prefix: String,
    work_branch: Option<String>,
    repo: String,
    state: PathBuf,
    /// The fleet's config file, when one is there.
    fleet: Option<PathBuf>,
}

const KEYS: [&str; 20] = [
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
    "RELEASE_UNION_FILES",
    "RELEASE_VERSION_FILES",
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
            union_files: text("RELEASE_UNION_FILES", UNION_FILES),
            version_files: text("RELEASE_VERSION_FILES", VERSION_FILES),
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

/// `[HOST/]OWNER/NAME` split, each part checked, since the owner and name go into a query.
fn repo_parts(repo: &str) -> Option<(Option<&str>, &str, &str)> {
    let parts: Vec<&str> = repo.split('/').collect();
    let (host, owner, name) = match parts[..] {
        [owner, name] => (None, owner, name),
        [host, owner, name] => (Some(host), owner, name),
        _ => return None,
    };
    let plain = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    };
    (plain(owner) && plain(name) && host.is_none_or(plain)).then_some((host, owner, name))
}

/// Whether each of `numbers` is closed (or a PR of that number merged), in one GraphQL query: an
/// issue GitHub does not show is absent. An error when the query could not be made at all.
fn states(repo: &str, numbers: &[u64]) -> Result<HashMap<u64, bool>, String> {
    let (host, owner, name) =
        repo_parts(repo).ok_or_else(|| format!("GH_REPO '{repo}' is not [HOST/]OWNER/NAME"))?;
    let mut query = format!("query {{ repository(owner: \"{owner}\", name: \"{name}\") {{");
    for number in numbers {
        let _ = write!(
            query,
            " n{number}: issueOrPullRequest(number: {number}) {{ ... on Issue {{ state }} ... on PullRequest {{ state }} }}"
        );
    }
    query.push_str(" } }");
    let field = format!("query={query}");
    let mut args = vec!["api"];
    if let Some(host) = host {
        args.extend(["--hostname", host]);
    }
    args.extend(["graphql", "-f", &field]);
    let output = gh::run(&args, gh::Stderr::Capture).map_err(|error| format!("gh api: {error}"))?;
    // A missing issue makes GitHub answer with an error beside the others' data, and gh exit 1.
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| format!("gh api graphql: {}", clip(&output.stderr, 200)))?;
    let repository = value
        .pointer("/data/repository")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| format!("gh api graphql: {}", clip(&output.stderr, 200)))?;
    Ok(numbers
        .iter()
        .filter_map(|number| {
            let state = repository
                .get(&format!("n{number}"))?
                .get("state")?
                .as_str()?;
            Some((*number, matches!(state, "CLOSED" | "MERGED")))
        })
        .collect())
}

/// The issues each `Depends on:` line of `body` names. A line that starts so must hold `#N`
/// numbers and nothing else, separated by commas or spaces, and an issue may name at most
/// [`MAX_DEPENDS`]. A line that reads as a dependency once invisible and markdown characters are
/// gone (`**Depends on:**`, `depends on: #3`, one with a zero-width space) but does not parse so is
/// refused too: the issue waits rather than being read some other way. A line inside an HTML
/// comment counts as one GitHub shows.
pub fn depends_on(body: &str) -> Result<Vec<u64>, String> {
    let mut found = Vec::new();
    for line in body.lines() {
        let Some(rest) = line.trim().strip_prefix("Depends on:") else {
            let plain = NOT_READ.replace_all(line, "");
            if DEPENDS_START.is_match(&plain) || DEPENDS_ANY.is_match(&plain) {
                return Err(format!(
                    "a line reads as a dependency but is not `Depends on: #N`: '{}'",
                    clip(line.trim(), 40)
                ));
            }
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

/// What the state keeps between firings: the last raise (its cap the base once it returned),
/// which events were written, and the dependencies found closed and open, with when.
struct Memory {
    dir: PathBuf,
    raised: Option<Raised>,
    seen: BTreeSet<String>,
    closed: HashMap<u64, u64>,
    open: HashMap<u64, u64>,
}

impl Memory {
    fn read(state: &Path) -> Self {
        let dir = state.join("release");
        let pairs = |name: &str| -> Vec<(u64, u64)> {
            files::read_text_limited(&dir.join(name), 1 << 20)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| {
                    let mut words = line.split_whitespace();
                    Some((words.next()?.parse().ok()?, words.next()?.parse().ok()?))
                })
                .collect()
        };
        let raised = pairs("cap").first().map(|(cap, at)| Raised {
            cap: u32::try_from(*cap).unwrap_or(u32::MAX),
            at: *at,
        });
        let closed = pairs("closed").into_iter().collect();
        let open = pairs("open").into_iter().collect();
        let seen = files::read_text_limited(&dir.join("seen"), 1 << 20)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        Self {
            dir,
            raised,
            seen,
            closed,
            open,
        }
    }

    fn write(&self, now: u64) -> Result<(), String> {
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
        let lines = |items: &mut dyn Iterator<Item = String>| {
            let text = items.fold(String::new(), |mut text, line| {
                let _ = writeln!(text, "{line}");
                text
            });
            if text.is_empty() {
                "\n".to_owned()
            } else {
                text
            }
        };
        files::write_replacing(
            &self.dir.join("seen"),
            &lines(&mut self.seen.iter().cloned()),
        )
        .map_err(fail)?;
        for (name, known, ttl) in [
            ("closed", &self.closed, CLOSED_TTL_S),
            ("open", &self.open, OPEN_TTL_S),
        ] {
            let mut kept: Vec<(&u64, &u64)> = known
                .iter()
                .filter(|(_, at)| now.saturating_sub(**at) < ttl)
                .collect();
            kept.sort();
            files::write_replacing(
                &self.dir.join(name),
                &lines(&mut kept.into_iter().map(|(n, at)| format!("{n} {at}"))),
            )
            .map_err(fail)?;
        }
        Ok(())
    }

    /// Whether `number` was found closed (`Some(true)`) or open (`Some(false)`) recently enough.
    fn known(&self, number: u64, now: u64) -> Option<bool> {
        let fresh = |known: &HashMap<u64, u64>, ttl: u64| {
            known
                .get(&number)
                .is_some_and(|at| now.saturating_sub(*at) < ttl)
        };
        if fresh(&self.closed, CLOSED_TTL_S) {
            Some(true)
        } else if fresh(&self.open, OPEN_TTL_S) {
            Some(false)
        } else {
            None
        }
    }
}

/// The events of this firing, each appended to the events file as it happens, so none is lost to
/// a later failure: a key remembered or already met this firing writes nothing again.
struct Events {
    file: Option<PathBuf>,
    stamp: String,
    lines: Vec<String>,
    error: Option<String>,
}

impl Events {
    fn new(file: Option<PathBuf>, now: u64) -> Self {
        Self {
            file,
            stamp: timestamp(now),
            lines: Vec::new(),
            error: None,
        }
    }

    fn push(&mut self, line: String) {
        if let Some(file) = &self.file {
            let written = file
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| files::append(file, &format!("{} {line}\n", self.stamp)));
            if let Err(error) = written {
                self.error
                    .get_or_insert(format!("{}: {error}", file.display()));
            }
        }
        self.lines.push(line);
    }

    /// Records `line` once for `key`, and keeps `key` in `now_keys`, the keys still true.
    fn once(
        &mut self,
        seen: &BTreeSet<String>,
        now_keys: &mut BTreeSet<String>,
        key: String,
        line: String,
    ) {
        if !seen.contains(&key) && !now_keys.contains(&key) {
            self.push(line);
        }
        now_keys.insert(key);
    }
}

/// Each candidate's dependencies, read: those GitHub is asked about this firing, within the
/// budget, the rest left unknown; an answer of none for one that cannot be read.
struct Lookups {
    known: HashMap<u64, Option<bool>>,
}

impl Lookups {
    fn ask(
        repo: &str,
        candidates: &[&Issue],
        open: &HashSet<u64>,
        memory: &Memory,
        now: u64,
    ) -> Self {
        let mut wanted: Vec<u64> = Vec::new();
        for issue in candidates {
            for number in depends_on(issue.body.as_deref().unwrap_or_default()).unwrap_or_default()
            {
                if !open.contains(&number)
                    && memory.known(number, now).is_none()
                    && !wanted.contains(&number)
                {
                    wanted.push(number);
                }
            }
        }
        wanted.truncate(LOOKUP_BUDGET);
        let mut known = HashMap::new();
        for batch in wanted.chunks(LOOKUP_BATCH) {
            let answers = states(repo, batch).unwrap_or_default();
            for number in batch {
                known.insert(*number, answers.get(number).copied());
            }
        }
        Self { known }
    }
}

#[allow(clippy::too_many_lines)]
fn release(settings: &Settings, dry_run: bool, now: u64) -> Result<Vec<String>, String> {
    let queued = list(&settings.repo, &settings.queued, true)?;
    let in_work = list(&settings.repo, &settings.issue, false)?;
    let mut memory = Memory::read(&settings.state);
    let events_file = (!dry_run).then(|| settings.state.join("logs").join("scheduler.events"));
    let mut events = Events::new(events_file, now);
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
        events.push(format!(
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
    let lookups = Lookups::ask(&settings.repo, &candidates, &open, &memory, now);
    for (number, known) in &lookups.known {
        match known {
            Some(true) => memory.closed.insert(*number, now),
            Some(false) => memory.open.insert(*number, now),
            None => None,
        };
    }

    let mut code: Option<Result<Code, String>> = None;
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
            let gate = Gate {
                open: &open,
                lookups: &lookups,
                memory: &memory,
                now,
            };
            let hold = match gate.check(issue, &mut keys, &mut events) {
                Some(hold) => Some(hold),
                None if waits_on_cap.is_some() => Some(Hold::Cap(cap)),
                None => {
                    let code = code.get_or_insert_with(|| Code::open(settings));
                    match code {
                        Err(why) => Some(Hold::Unreadable(format!(
                            "its code cannot be compared: {why}"
                        ))),
                        Ok(code) => match code.overlap(issue.number, &implementing) {
                            Err(why) => Some(Hold::Unreadable(why)),
                            Ok(Some((other, paths))) => Some(Hold::Overlaps(other, paths)),
                            Ok(None) if count(&implementing) >= cap => {
                                waits_on_cap = Some(issue.number);
                                Some(Hold::Cap(cap))
                            }
                            Ok(None) => None,
                        },
                    }
                }
            };
            if let Some(hold) = hold {
                held.push((issue.number, hold));
                continue;
            }
            if !dry_run && let Err(why) = label(settings, issue.number) {
                held.push((
                    issue.number,
                    Hold::Unreadable(format!("cannot be labelled: {why}")),
                ));
                continue;
            }
            released.push(issue.number);
            implementing.push(issue.number);
            events.push(format!("release #{}", issue.number));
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
        events.push(format!(
            "cap {cap} -> {}: every {} resource idle for {idle_s}s while #{waiter} waits on the cap",
            cap + 1,
            settings.idle_kind
        ));
        cap += 1;
        memory.raised = Some(Raised { cap, at: now });
    }

    if let Some(Ok(code)) = &code {
        out.extend(code.notes.iter().map(|note| format!("note: {note}")));
    }
    for (number, hold) in &held {
        out.push(format!("holds #{number}: {hold}"));
    }
    out.extend(events.lines.iter().cloned());
    if !dry_run {
        memory.seen = keys;
        memory.write(now)?;
        write_decision(&memory.dir, now, cap, count(&implementing), &held)?;
    }
    if let Some(error) = events.error {
        return Err(format!("an event could not be written: {error}"));
    }
    Ok(out)
}

/// The file [`write_decision`] keeps in the release's state.
pub const DECISION_FILE: &str = "last.json";

/// This firing's cap and the issues it left queued, each with why, for the dashboard, which reads
/// the state and never asks GitHub or git for it.
fn write_decision(
    dir: &Path,
    now: u64,
    cap: u32,
    implementing: u32,
    held: &[(u64, Hold)],
) -> Result<(), String> {
    let held: Vec<serde_json::Value> = held
        .iter()
        .map(|(issue, hold)| serde_json::json!({"issue": issue, "reason": hold.to_string()}))
        .collect();
    let decision = serde_json::json!({
        "at": now, "cap": cap, "implementing": implementing, "held": held,
    });
    files::write_replacing(&dir.join(DECISION_FILE), &format!("{decision}\n"))
        .map_err(|error| format!("{}: {error}", dir.display()))
}

fn count(issues: &[u64]) -> u32 {
    u32::try_from(issues.len()).unwrap_or(u32::MAX)
}

/// What a candidate's own gates are weighed against.
struct Gate<'a> {
    open: &'a HashSet<u64>,
    lookups: &'a Lookups,
    memory: &'a Memory,
    now: u64,
}

impl Gate<'_> {
    /// Why a candidate's own gates keep it queued: a `Depends on:` line that does not read, an
    /// issue it names that GitHub does not show or that this firing's budget left unasked, or one
    /// that is open. A gate found closed is an event, once.
    fn check(
        &self,
        issue: &Issue,
        keys: &mut BTreeSet<String>,
        events: &mut Events,
    ) -> Option<Hold> {
        let depends = match depends_on(issue.body.as_deref().unwrap_or_default()) {
            Ok(depends) => depends,
            Err(why) => return Some(Hold::Unreadable(why)),
        };
        let mut waiting = Vec::new();
        for number in depends {
            // A dependency GitHub will not show (missing, private, deleted) holds its issue
            // alone: anyone who can write an issue body can name one, and the queue goes on.
            let is_closed = if self.open.contains(&number) {
                false
            } else if let Some(closed) = self.memory.known(number, self.now) {
                closed
            } else {
                match self.lookups.known.get(&number) {
                    None => {
                        return Some(Hold::Unreadable(format!(
                            "the lookup budget is spent before #{number}"
                        )));
                    }
                    Some(None) => {
                        return Some(Hold::Unreadable(format!("#{number} cannot be read")));
                    }
                    Some(Some(closed)) => *closed,
                }
            };
            if is_closed {
                events.once(
                    &self.memory.seen,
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
        Err(format!(
            "gh issue edit {number}: {}",
            clip(&output.stderr, 200)
        ))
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

/// A worktree of the target, as `git worktree list` gives it.
#[derive(Clone, Debug)]
struct Worktree {
    path: PathBuf,
    head: String,
    branch: Option<String>,
}

/// The release's own repository, the target's refs and worktrees, and each issue's code replayed
/// onto the head, worked out once a firing.
struct Code {
    /// The bare repository the comparison runs in.
    private: PathBuf,
    /// The target's own git directory, read only for its refs and worktrees.
    common: PathBuf,
    head: String,
    refs: Vec<(String, String)>,
    trees: Vec<Worktree>,
    prefix: String,
    worktree_root: Option<PathBuf>,
    driver: String,
    union_files: String,
    version_files: String,
    replays: HashMap<u64, Result<String, String>>,
    notes: Vec<String>,
}

/// git from an empty environment, but for what it needs: no system or user config, no replace
/// refs, no fsmonitor, no prompt, no protocol and no token reaches it.
pub(crate) fn hardened(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.ext.allow=never",
        ])
        .current_dir(dir)
        .stdin(Stdio::null())
        .env_clear();
    for name in ["PATH", "LANG"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    if let Some(home) = password_home() {
        command.env("HOME", home);
    }
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "harness release")
        .env("GIT_AUTHOR_EMAIL", "harness@localhost")
        .env("GIT_COMMITTER_NAME", "harness release")
        .env("GIT_COMMITTER_EMAIL", "harness@localhost")
        .env("GIT_AUTHOR_DATE", REPLAY_DATE)
        .env("GIT_COMMITTER_DATE", REPLAY_DATE);
    command
}

/// This user's home directory from the password database, which no environment can change.
#[cfg(unix)]
fn password_home() -> Option<String> {
    nix::unistd::User::from_uid(nix::unistd::Uid::current())
        .ok()
        .flatten()
        .map(|user| user.dir.display().to_string())
}

#[cfg(not(unix))]
fn password_home() -> Option<String> {
    None
}

/// Runs `command`, its stdout trimmed; an error naming `what` when it fails.
fn output(mut command: Command, what: &str) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("git {what}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {what}: {}",
            clip(String::from_utf8_lossy(&output.stderr).trim(), 200)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

impl Code {
    fn open(settings: &Settings) -> Result<Self, String> {
        let target = settings
            .target
            .as_ref()
            .ok_or("TARGET_REPO is not set: no repository to compare code in")?;
        let mut command = hardened(target);
        command.args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
        let common = PathBuf::from(output(command, "rev-parse")?);
        let dir = settings.state.join("release");
        files::prepare_private_dir(&dir)?;
        let private = dir.join("repo.git");
        if !private.join("objects").is_dir() {
            let mut init = hardened(&dir);
            init.args(["init", "--bare", "--quiet", "--template="])
                .arg(&private);
            output(init, "init")?;
        }
        let write = |path: PathBuf, text: String| {
            path.parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| files::write_replacing(&path, &text))
                .map_err(|error| format!("{}: {error}", path.display()))
        };
        write(
            private.join("objects/info/alternates"),
            format!("{}\n", common.join("objects").display()),
        )?;
        write(
            private.join("info/attributes"),
            "* merge=harness-release\n".to_owned(),
        )?;
        // Written whole at each firing, as the alternates and attributes are, so nothing another
        // process wrote into it (an fsmonitor, a filter, an include) is ever read.
        write(
            private.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = true\n".to_owned(),
        )?;
        let exe = std::env::current_exe().map_err(|error| format!("this binary: {error}"))?;
        let mut code = Self {
            private,
            common,
            head: String::new(),
            refs: Vec::new(),
            trees: Vec::new(),
            prefix: settings.prefix.clone(),
            worktree_root: settings.worktrees.clone(),
            driver: format!(
                "{} release merge-file %O %A %B %L %P",
                shell_quote(&exe.display().to_string())
            ),
            union_files: settings.union_files.clone(),
            version_files: settings.version_files.clone(),
            replays: HashMap::new(),
            notes: Vec::new(),
        };
        code.refs = code.target_refs()?;
        code.trees = code.target_worktrees()?;
        let wanted = match &settings.work_branch {
            Some(branch) => format!("refs/remotes/origin/{branch}"),
            None => "refs/remotes/origin/HEAD".to_owned(),
        };
        if let Some(sha) = code.target_ref(&wanted).map(str::to_owned) {
            code.head = sha;
        } else {
            let mut command = code.target_git();
            command.args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
            code.head = output(command, "rev-parse HEAD")?;
            code.notes.push(format!(
                "the release compares code against HEAD: {} names no commit",
                wanted.trim_start_matches("refs/remotes/")
            ));
        }
        Ok(code)
    }

    /// git reading the target's own directory, for lists only.
    fn target_git(&self) -> Command {
        let mut command = hardened(&self.common);
        command.arg(format!("--git-dir={}", self.common.display()));
        command
    }

    fn target_refs(&self) -> Result<Vec<(String, String)>, String> {
        let mut command = self.target_git();
        command.args([
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads",
            "refs/remotes/origin",
        ]);
        Ok(output(command, "for-each-ref")?
            .lines()
            .filter_map(|line| {
                let (sha, name) = line.split_once(' ')?;
                Some((name.to_owned(), sha.to_owned()))
            })
            .collect())
    }

    fn target_ref(&self, name: &str) -> Option<&str> {
        self.refs
            .iter()
            .find(|(own, _)| own == name)
            .map(|(_, sha)| sha.as_str())
    }

    fn target_worktrees(&self) -> Result<Vec<Worktree>, String> {
        let mut command = self.target_git();
        command.args(["worktree", "list", "--porcelain"]);
        let mut trees = Vec::new();
        for entry in output(command, "worktree list")?.split("\n\n") {
            let mut path = None;
            let mut head = None;
            let mut branch = None;
            for line in entry.lines() {
                if let Some(rest) = line.strip_prefix("worktree ") {
                    path = Some(PathBuf::from(rest));
                } else if let Some(rest) = line.strip_prefix("HEAD ") {
                    head = Some(rest.to_owned());
                } else if let Some(rest) = line.strip_prefix("branch ") {
                    branch = Some(rest.to_owned());
                }
            }
            if let (Some(path), Some(head)) = (path, head) {
                trees.push(Worktree { path, head, branch });
            }
        }
        Ok(trees)
    }

    /// git in the release's own repository, its merge driver set.
    fn git(&self) -> Command {
        let mut command = hardened(&self.private);
        command
            .arg(format!("--git-dir={}", self.private.display()))
            .arg("-c")
            .arg(format!("merge.harness-release.driver={}", self.driver))
            .args([
                "-c",
                "merge.harness-release.name=union for CHANGELOG and version lines",
            ])
            .env("HARNESS_RELEASE_UNION_FILES", &self.union_files)
            .env("HARNESS_RELEASE_VERSION_FILES", &self.version_files);
        command
    }

    fn run(&self, args: &[&str], what: &str) -> Result<String, String> {
        let mut command = self.git();
        command.args(args);
        output(command, what)
    }

    /// The issue's code, by one rule: its worktree's state, uncommitted edits to tracked files
    /// layered on the worktree's HEAD; else its one issue branch here, else its one on origin;
    /// else the head. An issue with several branches and no worktree to tell which is unreadable.
    fn code_of(&self, issue: u64) -> Result<String, String> {
        let local = self.branches("refs/heads/", issue);
        let remote = self.branches("refs/remotes/origin/", issue);
        let suffix = format!("-{issue}");
        let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let tree = self.trees.iter().find(|tree| {
            let on_branch = tree
                .branch
                .as_ref()
                .is_some_and(|branch| local.iter().any(|(name, _)| name == branch));
            let named = tree
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.len() > suffix.len()
                        && name.ends_with(&suffix)
                        && name.as_bytes()[0].is_ascii_alphabetic()
                });
            let under = self
                .worktree_root
                .as_ref()
                .is_some_and(|root| real(&tree.path).starts_with(real(root)));
            on_branch || (named && under)
        });
        if let Some(tree) = tree {
            return self.worktree_state(tree);
        }
        let one = |branches: &[(String, String)]| -> Result<Option<String>, String> {
            match branches {
                [] => Ok(None),
                [(_, sha)] => Ok(Some(sha.clone())),
                several => {
                    let names: Vec<&str> = several.iter().map(|(name, _)| name.as_str()).collect();
                    Err(format!(
                        "#{issue} has several branches: {}",
                        names.join(", ")
                    ))
                }
            }
        };
        if let Some(sha) = one(&local)? {
            return Ok(sha);
        }
        Ok(one(&remote)?.unwrap_or_else(|| self.head.clone()))
    }

    /// The target's refs under `prefix` that are issue `issue`'s branches.
    fn branches(&self, prefix: &str, issue: u64) -> Vec<(String, String)> {
        if !valid_prefix(&self.prefix) {
            return Vec::new();
        }
        let start = format!("{prefix}{}{issue}-", self.prefix);
        self.refs
            .iter()
            .filter(|(name, _)| name.len() > start.len() && name.starts_with(&start))
            .cloned()
            .collect()
    }

    /// A worktree's HEAD with its uncommitted edits to tracked files, as a commit of the release's
    /// own repository: its files are hashed through an index of the release's, with the release's
    /// config, so nothing the worktree's repository configures runs.
    fn worktree_state(&self, tree: &Worktree) -> Result<String, String> {
        let index = self
            .private
            .join(format!("worktree-{}.index", std::process::id()));
        let staged = |args: &[&str], what: &str| {
            let mut command = self.git();
            command
                .env("GIT_INDEX_FILE", &index)
                .env("GIT_WORK_TREE", &tree.path)
                .current_dir(&tree.path)
                .args(args);
            output(command, what)
        };
        let written = staged(&["read-tree", &tree.head], "read-tree")
            .and_then(|_| staged(&["add", "--update", "--", "."], "add"))
            .and_then(|_| staged(&["write-tree"], "write-tree"));
        let _ = std::fs::remove_file(&index);
        let written = written
            .map_err(|why| format!("the worktree {} cannot be read: {why}", tree.path.display()))?;
        let own = self.run(
            &["rev-parse", &format!("{}^{{tree}}", tree.head)],
            "rev-parse",
        )?;
        if written == own {
            return Ok(tree.head.clone());
        }
        self.run(
            &[
                "commit-tree",
                &written,
                "-p",
                &tree.head,
                "-m",
                "uncommitted edits",
            ],
            "commit-tree",
        )
    }

    /// The issue's own diff replayed onto the head: the head itself when it changes nothing.
    fn replay(&mut self, issue: u64) -> Result<String, String> {
        if let Some(known) = self.replays.get(&issue) {
            return known.clone();
        }
        let replayed = self.replay_uncached(issue);
        self.replays.insert(issue, replayed.clone());
        replayed
    }

    fn replay_uncached(&self, issue: u64) -> Result<String, String> {
        let code = self.code_of(issue)?;
        let head = self.head.clone();
        let mut ancestor = self.git();
        ancestor.args(["merge-base", "--is-ancestor", &code, &head]);
        if code == head || ancestor.status().is_ok_and(|status| status.success()) {
            return Ok(head);
        }
        let base = self
            .run(&["merge-base", &head, &code], "merge-base")
            .map_err(|why| format!("#{issue}'s code shares no history with the head: {why}"))?;
        let mut tree = self.git();
        tree.args([
            "merge-tree",
            "--write-tree",
            &format!("--merge-base={base}"),
            &head,
            &code,
        ]);
        // Clean or not, the first line is the tree; a conflict it keeps marks its paths.
        let out = tree
            .output()
            .map_err(|error| format!("git merge-tree: {error}"))?;
        let tree = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned();
        if !matches!(out.status.code(), Some(0 | 1)) || tree.len() < 40 {
            return Err(format!("git merge-tree gave no tree for #{issue}'s code"));
        }
        let message = format!("#{issue} replayed onto the head");
        self.run(
            &["commit-tree", &tree, "-p", &head, "-m", &message],
            "commit-tree",
        )
    }

    /// The first implementing issue whose replayed code conflicts with `issue`'s, and the paths.
    /// Code that cannot be read, this issue's or an implementing one's, holds `issue`: an overlap
    /// unknown is no overlap ruled out.
    fn overlap(
        &mut self,
        issue: u64,
        implementing: &[u64],
    ) -> Result<Option<(u64, Vec<String>)>, String> {
        let ours = self
            .replay(issue)
            .map_err(|why| format!("its code cannot be read: {why}"))?;
        if ours == self.head {
            return Ok(None);
        }
        for other in implementing.iter().copied().filter(|other| *other != issue) {
            let theirs = self
                .replay(other)
                .map_err(|why| format!("#{other}'s code cannot be read: {why}"))?;
            if theirs == self.head {
                continue;
            }
            let mut merge = self.git();
            merge.args([
                "merge-tree",
                "--write-tree",
                "--name-only",
                &format!("--merge-base={}", self.head),
                &ours,
                &theirs,
            ]);
            let output = merge
                .output()
                .map_err(|error| format!("git merge-tree: {error}"))?;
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
                        "its code and #{other}'s cannot be compared: {}",
                        clip(String::from_utf8_lossy(&output.stderr).trim(), 200)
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

/// How a conflict in a file merges, by the file's path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Union {
    /// A CHANGELOG: both sides' lines.
    Lines,
    /// A manifest: ours, where both sides change only the version key.
    Version,
    /// A `VERSION` file: ours, where both sides change only the version.
    VersionFile,
    None,
}

/// How `path` merges: a CHANGELOG `union_files` names by its path; else a manifest
/// `version_files` names, by its file name anywhere or, for an entry with a `/`, by its path.
pub fn union_of(path: &str, union_files: &str, version_files: &str) -> Union {
    if union_files.split_whitespace().any(|entry| entry == path) {
        return Union::Lines;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let manifest = version_files
        .split_whitespace()
        .any(|entry| entry == path || (!entry.contains('/') && entry == name));
    match (manifest, name) {
        (true, "VERSION") => Union::VersionFile,
        (true, _) => Union::Version,
        (false, _) => Union::None,
    }
}

/// git's merge driver for the overlap check: a line merge as git's own, then each conflict that
/// merges by union ([`union_of`]) resolved. Exits 0 when nothing is left in conflict, 1 otherwise,
/// the file holding the merge either way.
fn merge_file(base: &Path, ours: &Path, theirs: &Path, marker_size: usize, path: &str) -> ExitCode {
    let size = format!("--marker-size={}", marker_size.clamp(1, 64));
    let merged = hardened(Path::new("."))
        .args(["merge-file", "-q", &size])
        .arg(ours)
        .arg(base)
        .arg(theirs)
        .status();
    match merged.map(|status| status.code()) {
        Ok(Some(0)) => return ExitCode::SUCCESS,
        Ok(Some(n)) if (1..=127).contains(&n) => {}
        _ => return ExitCode::from(1),
    }
    let Ok(text) = std::fs::read_to_string(ours) else {
        return ExitCode::from(1);
    };
    let setting =
        |key: &str, default: &str| std::env::var(key).unwrap_or_else(|_| default.to_owned());
    let union = union_of(
        path,
        &setting("HARNESS_RELEASE_UNION_FILES", UNION_FILES),
        &setting("HARNESS_RELEASE_VERSION_FILES", VERSION_FILES),
    );
    let (resolved, left) = resolve(&text, marker_size.clamp(1, 64), union);
    if std::fs::write(ours, resolved).is_err() || left {
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

/// `text` with each conflict hunk that merges by `union` resolved: both sides' lines for a
/// CHANGELOG, ours where both sides hold only the version. A side that is empty, a delete against
/// a change, is always a conflict. Also whether any conflict is left.
pub fn resolve(text: &str, marker_size: usize, union: Union) -> (String, bool) {
    let open = "<".repeat(marker_size);
    let base = "|".repeat(marker_size);
    let middle = "=".repeat(marker_size);
    let close = ">".repeat(marker_size);
    let marks = |line: &str, mark: &str| {
        line.strip_prefix(mark)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    };
    let versions = |lines: &[&str]| {
        lines.iter().all(|line| {
            let line = line.trim_end_matches(['\n', '\r']);
            match union {
                Union::Version => VERSION_KEY.is_match(line),
                Union::VersionFile => VERSION_VALUE.is_match(line),
                Union::Lines | Union::None => false,
            }
        })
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
        let both = closed && !mine.is_empty() && !theirs.is_empty();
        let kept: &[&str] = if both && union == Union::Lines {
            mine.extend(theirs);
            &mine
        } else if both && versions(&mine) && versions(&theirs) {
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

    // The body GitHub writes from .github/ISSUE_TEMPLATE's forms: each field under a `###` heading,
    // and `_No response_` for one left empty. Neither may hold an issue.
    #[test]
    fn an_issue_form_body_reads_its_dependencies() {
        let form = |dependencies: &str| {
            format!(
                "### Goal\n\nFaster.\n\n### Done when\n\n- it is\n\n### Dependencies\n\n{dependencies}\n\n### Notes\n\n_No response_"
            )
        };
        assert_eq!(depends_on(&form("_No response_")), Ok(vec![]));
        assert_eq!(depends_on(&form("Depends on: #12, #15")), Ok(vec![12, 15]));
        assert!(depends_on(&form("Depends on: #12 and the parser")).is_err());
    }

    // The agents' templates are filed through `gh issue create --template`, comments and all: an
    // unfilled one must hold no issue, and its Dependencies section, once filled, is read.
    #[test]
    fn the_agent_issue_templates_read_their_dependencies() {
        for template in [
            include_str!("../../../.github/ISSUE_TEMPLATE/ai-task.md"),
            include_str!("../../../.github/ISSUE_TEMPLATE/ai-bug.md"),
        ] {
            assert_eq!(depends_on(template), Ok(vec![]));
            // A Windows checkout ends these lines with CRLF, as a body from the web page does.
            let filled = template.replacen(
                "## Dependencies",
                "## Dependencies\n\nDepends on: #12, #15\n",
                1,
            );
            assert_eq!(depends_on(&filled), Ok(vec![12, 15]));
            assert_eq!(depends_on(&filled.replace('\n', "\r\n")), Ok(vec![12, 15]));
        }
        assert_eq!(
            depends_on(include_str!("../../../.github/ISSUE_TEMPLATE/ai-defect.md")),
            Ok(vec![])
        );
    }

    #[test]
    fn depends_on_reads_only_issue_numbers() {
        assert_eq!(
            depends_on("Fix it.\nDepends on: #12\n  Depends on: #7, #12 #9\n"),
            Ok(vec![12, 7, 9])
        );
        assert_eq!(
            depends_on("This depends on the parser being fast.\n"),
            Ok(vec![]),
            "prose that names no issue is no dependency"
        );
        assert!(
            depends_on("<!-- Depends on: #4 -->\n").is_err(),
            "one hidden on its own line holds"
        );
        assert_eq!(
            depends_on("<!--\nDepends on: #4\n-->\n"),
            Ok(vec![4]),
            "a comment's line counts as shown"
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
            // Nearly the form: each is refused rather than passed over.
            "**Depends on:** #4\n",
            "depends on: #4\n",
            "Depends\u{200b} on: #4\n",
            "- Depends on #4\n",
            "> Depends on: #4\n",
            "This depends on #4 landing first.\n",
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
            Union::Version,
        );
        assert!(!left);
        assert_eq!(text, "[package]\nversion = \"1.1\"\nname = \"x\"\n");
        let (text, left) = resolve(
            &conflict("  \"version\": \"2\",\n", "  \"version\": \"3\",\n"),
            7,
            Union::Version,
        );
        assert!(!left, "{text}");
        let (_, left) = resolve(
            &conflict("version = \"1.1\"\nedition = 1\n", "version = \"1.2\"\n"),
            7,
            Union::Version,
        );
        assert!(left, "a hunk with any other line is a conflict");
        let (text, left) = resolve(&conflict("- fixed a\n", "- fixed b\n"), 7, Union::Lines);
        assert!(!left);
        assert_eq!(text, "[package]\n- fixed a\n- fixed b\nname = \"x\"\n");
        // diff3's base section is passed over.
        let diff3 = "<<<<<<< ours\nversion = 2\n||||||| base\nversion = 1\n=======\nversion = 3\n>>>>>>> theirs\n";
        assert_eq!(
            resolve(diff3, 7, Union::Version),
            ("version = 2\n".to_owned(), false)
        );
        let (_, left) = resolve(&conflict("fn a() {}\n", "fn b() {}\n"), 7, Union::Version);
        assert!(left);
        // A delete against a change is a conflict, whatever the file.
        let (_, left) = resolve(&conflict("", "version = \"1.2\"\n"), 7, Union::Version);
        assert!(left, "an empty side is no version line");
        let (_, left) = resolve(&conflict("", "- fixed b\n"), 7, Union::Lines);
        assert!(left);
        // Only the version key with its value is a version line, and only in a manifest.
        let (_, left) = resolve(
            &conflict(
                "version = \"1.1\" # pinned for #12\n",
                "version = \"1.2\"\n",
            ),
            7,
            Union::Version,
        );
        assert!(left);
        let (_, left) = resolve(&conflict("version = 1\n", "version = 2\n"), 7, Union::None);
        assert!(left, "a version line in a source file is a conflict");
        assert_eq!(
            resolve(&conflict("1.2.0\n", "1.3.0\n"), 7, Union::VersionFile),
            ("[package]\n1.2.0\nname = \"x\"\n".to_owned(), false)
        );
    }

    #[test]
    fn only_the_named_changelogs_and_manifests_merge_by_union() {
        let of = |path| union_of(path, UNION_FILES, VERSION_FILES);
        assert_eq!(of("CHANGELOG.md"), Union::Lines);
        assert_eq!(of("CHANGES.md"), Union::Lines);
        for path in [
            "src/changelog.rs",
            "ChangelogView.tsx",
            "docs/CHANGELOG.md",
            "changelog.md",
            "CHANGELOG.md.orig",
        ] {
            assert_eq!(of(path), Union::None, "{path}");
        }
        assert_eq!(of("Cargo.toml"), Union::Version);
        assert_eq!(of("crates/fleet/Cargo.toml"), Union::Version);
        assert_eq!(of("web/package.json"), Union::Version);
        assert_eq!(of("VERSION"), Union::VersionFile);
        for path in ["src/lib.rs", "src/version.rs", "Cargo.lock", "cargo.toml"] {
            assert_eq!(of(path), Union::None, "{path}");
        }
        assert_eq!(
            union_of("docs/CHANGELOG.md", "docs/CHANGELOG.md", ""),
            Union::Lines
        );
        assert_eq!(union_of("a/Cargo.toml", "", "b/Cargo.toml"), Union::None);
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
        let mut first = Events::new(None, 0);
        let mut keys = BTreeSet::new();
        first.once(
            &seen,
            &mut keys,
            "signoff 4".to_owned(),
            "signoff #4".to_owned(),
        );
        assert_eq!(first.lines, ["signoff #4"]);
        seen = keys;
        let mut second = Events::new(None, 0);
        let mut keys = BTreeSet::new();
        second.once(
            &seen,
            &mut keys,
            "signoff 4".to_owned(),
            "signoff #4".to_owned(),
        );
        assert!(second.lines.is_empty());
        assert!(keys.contains("signoff 4"), "still true, still remembered");
        // Two candidates waiting on one gate write it once.
        let mut third = Events::new(None, 0);
        let mut keys = BTreeSet::new();
        let none = BTreeSet::new();
        third.once(
            &none,
            &mut keys,
            "gate 7".to_owned(),
            "gate #7 closed, which #8 waited on".to_owned(),
        );
        third.once(
            &none,
            &mut keys,
            "gate 7".to_owned(),
            "gate #7 closed, which #9 waited on".to_owned(),
        );
        assert_eq!(third.lines.len(), 1);
    }

    #[test]
    fn a_repository_goes_into_a_query_only_as_plain_names() {
        assert_eq!(repo_parts("o/r"), Some((None, "o", "r")));
        assert_eq!(
            repo_parts("ghe.example.com/o/r.x"),
            Some((Some("ghe.example.com"), "o", "r.x"))
        );
        for bad in ["o", "o/r/x/y", "o/r\") { owner", "o/", "o r/x"] {
            assert_eq!(repo_parts(bad), None, "{bad}");
        }
    }
}
