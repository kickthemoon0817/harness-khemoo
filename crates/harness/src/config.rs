//! The one loader of the instance's harness.env, which every `harness` tool reads its settings
//! through, and `harness config`, which prints what it finds.
//!
//! The file is never executed or echoed: each line is matched as a plain `KEY=value` assignment,
//! only the requested keys are kept, and values are unquoted. The last assignment of a key wins, as
//! it would when the shell sources the file. A value may name `$HARNESS_HOME`,
//! `$HARNESS_INSTANCE_DIR`, `$HARNESS_BIN` and `$HOME`, and start with `~/`; no other `$` text is
//! expanded, so a value can only name what the harness already knows.
//!
//! A setting is read as the scripts that source harness.env read it (lib/instance.sh's
//! `harness_load`): the file's value when the file assigns the key, even empty, else the
//! environment's, else the default. The supervisor's rails ([`RAIL_KEYS`]) come from harness.env
//! only, since any process of this user could set the environment to loosen them. The dashboard
//! reads its path keys ([`ENV_FIRST_KEYS`]) from the environment first; `harness config` notes
//! where that differs. A value
//! the shell would expand further (`$(…)`, `${X:-y}`, another key's `$X`) is read as written.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::Serialize;

use crate::dashboard::command::{self, Environment};
use crate::dashboard::files::read_text;
use crate::dashboard::redact::redact;
use crate::dashboard::text::split_lines;
use crate::home::harness_home;

/// How a setting is looked up by name: its value, `None` when it is unset or empty.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)=(.*)$")
        .expect("a constant pattern compiles")
});
static COMMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s#").expect("a constant pattern compiles"));

/// The rails: what the supervisor and its directive may do.
pub const RAIL_KEYS: [&str; 22] = [
    "SUPERVISOR_MAX_PARKS_PER_DAY",
    "OPERATOR_LOGINS",
    "ISSUE_LABEL",
    "OPERATOR_LABEL",
    "FIRST_LABEL",
    "LOW_LABEL",
    "LANE_LABEL",
    "WIP_LABEL",
    "TICK_MODELS",
    "TICK_AGENT",
    "MAX_SLOTS",
    "TICK_WIDTH",
    "MODEL_COOLDOWN_S",
    "TICK_BUDGET_MIN",
    "LONG_TICK_BUDGET_MIN",
    "SUPERVISOR",
    "SUPERVISOR_MODEL",
    "SUPERVISOR_BUDGET_MIN",
    "SUPERVISOR_INTERVAL_S",
    "SUPERVISOR_MIN_INTERVAL_S",
    "SUPERVISOR_MAX_DIRECTIVE_S",
    "SUPERVISOR_STOP_GRACE_S",
];

/// The dashboard's path keys, which it reads from the environment before harness.env, where the
/// scripts let a value the file assigns win.
pub const ENV_FIRST_KEYS: [&str; 4] = [
    "HARNESS_STATE",
    "USAGE_CACHE",
    "WORKTREE_ROOT",
    "FLEET_CONFIG",
];

/// The wanted keys the file assigns, each to its unquoted value; a missing or unreadable file
/// yields none.
pub fn read_keys(env_path: &Path, wanted: impl Fn(&str) -> bool) -> HashMap<String, String> {
    read_text(env_path).map_or_else(|_| HashMap::new(), |text| parse_keys(&text, wanted))
}

/// The wanted keys `text`, a harness.env, assigns.
fn parse_keys(text: &str, wanted: impl Fn(&str) -> bool) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for line in split_lines(text) {
        let Some(found) = ASSIGNMENT.captures(line) else {
            continue;
        };
        let (Some(key), Some(value)) = (found.get(1), found.get(2)) else {
            continue;
        };
        if wanted(key.as_str()) {
            values.insert(key.as_str().to_owned(), unquote(value.as_str()));
        }
    }
    values
}

/// Replaces `$NAME` and `${NAME}` for each placeholder name, and nothing else: the file is never
/// evaluated, so a value can only name the few things the harness already knows.
pub fn expand(value: &str, placeholders: &[(&str, String)]) -> String {
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    'scan: while let Some(dollar) = rest.find('$') {
        output.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        for (name, replacement) in placeholders {
            if let Some(tail) = after
                .strip_prefix('{')
                .and_then(|inner| inner.strip_prefix(name))
                .and_then(|inner| inner.strip_prefix('}'))
            {
                output.push_str(replacement);
                rest = tail;
                continue 'scan;
            }
            if let Some(tail) = after.strip_prefix(name)
                && !tail
                    .chars()
                    .next()
                    .is_some_and(|next| next.is_ascii_alphanumeric() || next == '_')
            {
                output.push_str(replacement);
                rest = tail;
                continue 'scan;
            }
        }
        output.push('$');
        rest = after;
    }
    output.push_str(rest);
    output
}

/// An assignment's right-hand side as the shell would assign it, without expansion: shell
/// quoting and a trailing comment stripped.
fn unquote(raw_value: &str) -> String {
    let stripped = raw_value.trim();
    if let Some(quote) = stripped
        .chars()
        .next()
        .filter(|first| *first == '\'' || *first == '"')
    {
        let inner = &stripped[1..];
        return inner
            .find(quote)
            .map_or(inner, |closing| &inner[..closing])
            .to_owned();
    }
    match COMMENT.find(stripped) {
        Some(comment) => stripped[..comment.start()].trim_end().to_owned(),
        None => stripped.to_owned(),
    }
}

/// `~` or `~/…` under `$HOME`; any other path as it is.
pub fn expand_user(path: &str, lookup: Lookup<'_>) -> PathBuf {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            PathBuf::from(format!("{}{rest}", lookup("HOME").unwrap_or_default()))
        }
        _ => PathBuf::from(path),
    }
}

/// `$HARNESS_INSTANCE_DIR`, else `<harness home>/instance`.
pub fn instance_dir(harness_home: &Path, lookup: Lookup<'_>) -> PathBuf {
    lookup("HARNESS_INSTANCE_DIR").map_or_else(|| harness_home.join("instance"), PathBuf::from)
}

/// Where an instance keeps its state unless `HARNESS_STATE` names a place: the harness home's
/// `state/`, or for a project of a projects folder its own `state/`, since every project of a
/// host shares the one harness home.
pub fn default_state(harness_home: &Path, lookup: Lookup<'_>) -> PathBuf {
    if lookup("HARNESS_PROJECTS_DIR").is_some() {
        instance_dir(harness_home, lookup).join("state")
    } else {
        harness_home.join("state")
    }
}

/// `$HARNESS_ENV`, else harness.env in the instance directory.
pub fn env_path(harness_home: &Path, lookup: Lookup<'_>) -> PathBuf {
    lookup("HARNESS_ENV").map_or_else(
        || instance_dir(harness_home, lookup).join("harness.env"),
        PathBuf::from,
    )
}

/// The harness binary as lib/instance.sh resolves it: harness.env's `HARNESS_BIN`, else the
/// environment's, else this checkout's release build when it is executable, else `harness` from
/// PATH.
pub fn harness_bin(harness_home: &Path, from_file: Option<&str>, lookup: Lookup<'_>) -> String {
    if let Some(bin) = from_file.filter(|bin| !bin.is_empty()) {
        return bin.to_owned();
    }
    if let Some(bin) = lookup("HARNESS_BIN") {
        return bin;
    }
    let release = harness_home.join("target").join("release").join("harness");
    if std::fs::metadata(&release).is_ok_and(|meta| crate::os::executable(&meta)) {
        release.display().to_string()
    } else {
        "harness".to_owned()
    }
}

/// The `GH_REPO` lib/instance.sh's `harness_load` arrives at: harness.env's when the file assigns
/// it, else the environment's, and when that is empty, the one derived from `TARGET_REPO`'s origin
/// ([`repo_from_origin`]); empty when none is. The file is read, never sourced.
pub fn derived_repo(harness_home: &Path, lookup: Lookup<'_>) -> String {
    let file = read_keys(&env_path(harness_home, lookup), |key| {
        key == "GH_REPO" || key == "TARGET_REPO"
    });
    let placeholders = [
        ("HARNESS_HOME", harness_home.display().to_string()),
        (
            "HARNESS_INSTANCE_DIR",
            instance_dir(harness_home, lookup).display().to_string(),
        ),
        ("HOME", lookup("HOME").unwrap_or_default()),
    ];
    let setting = |key: &str| match file.get(key) {
        Some(value) => Some(expand(value, &placeholders)).filter(|value| !value.is_empty()),
        None => lookup(key),
    };
    if let Some(repo) = setting("GH_REPO") {
        return repo;
    }
    setting("TARGET_REPO")
        .map(|target| repo_from_origin(&expand_user(&target, lookup)))
        .unwrap_or_default()
}

/// The `[HOST/]OWNER/NAME` that gh takes for the origin remote of checkout `repo`, as
/// lib/instance.sh's `harness_repo_from_origin` derives it, or empty when it has no origin, the URL
/// has no owner/name path, or its host is not a real host name. An ssh remote may name a
/// ~/.ssh/config alias, which `ssh -G` resolves to the host it connects to.
pub fn repo_from_origin(repo: &Path) -> String {
    let output = |argv: &[&str]| {
        let argv: Vec<String> = argv.iter().map(|word| (*word).to_owned()).collect();
        command::run(
            &argv,
            Environment::Inherit(Vec::new()),
            Duration::from_secs(10),
            1 << 16,
        )
        .ok()
        .filter(command::Output::success)
        .map(|output| output.stdout)
    };
    let repo = repo.display().to_string();
    let Some(url) = output(&["git", "-C", &repo, "remote", "get-url", "origin"]) else {
        return String::new();
    };
    let Some((host, path, ssh)) = split_remote(url.trim()) else {
        return String::new();
    };
    let host = if ssh && !host.is_empty() {
        output(&["ssh", "-G", &host])
            .and_then(|config| {
                config.lines().find_map(|line| {
                    line.strip_prefix("hostname ")
                        .map(|name| name.split_whitespace().next().unwrap_or("").to_owned())
                })
            })
            .unwrap_or_default()
    } else {
        host
    };
    let owner_name = path
        .split_once('/')
        .is_some_and(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'));
    if !owner_name || !host.contains('.') {
        return String::new();
    }
    if host == "github.com" {
        path
    } else {
        format!("{host}/{path}")
    }
}

/// A remote URL's host, its `OWNER/NAME` path and whether it is an ssh one, split as
/// `harness_repo_from_origin` splits it; `None` for a URL of none of its forms.
fn split_remote(url: &str) -> Option<(String, String, bool)> {
    let after_user = |rest: &str| {
        rest.split_once('@')
            .map_or(rest, |(_, after)| after)
            .to_owned()
    };
    let (rest, ssh, separator) = if let Some(rest) = url.strip_prefix("ssh://") {
        (after_user(rest), true, '/')
    } else if let Some((_, rest)) = url.split_once("://") {
        (after_user(rest), false, '/')
    } else if url.contains(':') {
        (after_user(url), true, ':')
    } else {
        return None;
    };
    let (host, path) = rest.split_once(separator).unwrap_or((rest.as_str(), ""));
    let host = host.split(':').next().unwrap_or("").to_owned();
    let path = path.strip_suffix('/').unwrap_or(path);
    let path = path.strip_suffix(".git").unwrap_or(path).to_owned();
    Some((host, path, ssh))
}

/// The environment's value of `name`, `None` when it is unset or empty.
pub fn env_nonempty(name: &str) -> Option<String> {
    crate::home::env_nonempty(name).and_then(|value| value.into_string().ok())
}

/// Where a setting came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Source {
    #[serde(rename = "env")]
    Env,
    #[serde(rename = "harness.env")]
    File,
    #[serde(rename = "default")]
    Default,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::File => "harness.env",
            Self::Default => "default",
        }
    }
}

/// harness.env opened once, never through a symlink and without blocking: its text and its real
/// directory, when it is a regular file with no other hard link, which therefore lives in that
/// directory alone. The directory's real path is checked to hold that same file.
fn open_single(path: &Path) -> Result<(String, PathBuf), String> {
    let fail = |why: String| format!("{}: {why}", path.display());
    let file = crate::os::no_follow_nonblocking(std::fs::OpenOptions::new().read(true))
        .open(path)
        .map_err(|error| fail(format!("{error} (a symlink is refused)")))?;
    let meta = file.metadata().map_err(|error| fail(error.to_string()))?;
    if !meta.is_file() || links(&meta) != 1 {
        return Err(fail("not a regular file with one link".to_owned()));
    }
    let dir = path
        .parent()
        .and_then(|dir| dir.canonicalize().ok())
        .ok_or_else(|| fail("its directory cannot be resolved".to_owned()))?;
    let name = path
        .file_name()
        .ok_or_else(|| fail("no file name".to_owned()))?;
    let there =
        std::fs::symlink_metadata(dir.join(name)).map_err(|error| fail(error.to_string()))?;
    if !same_file(&meta, &there) {
        return Err(fail("moved while it was read".to_owned()));
    }
    let mut text = String::new();
    std::io::Read::read_to_string(
        &mut std::io::Read::take(file, crate::dashboard::files::MAX_FILE_BYTES),
        &mut text,
    )
    .map_err(|error| fail(error.to_string()))?;
    Ok((text, dir))
}

#[cfg(unix)]
fn links(meta: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::nlink(meta)
}

#[cfg(not(unix))]
fn links(_meta: &std::fs::Metadata) -> u64 {
    1
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// Windows keeps no inode here: the file is the one the path names.
#[cfg(not(unix))]
fn same_file(_a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    b.is_file()
}

/// The environment, as [`Config`] owns it.
type EnvLookup = dyn Fn(&str) -> Option<String>;

/// harness.env's settings for one tool, read once, with the environment over them.
pub struct Config {
    home: PathBuf,
    path: PathBuf,
    file: HashMap<String, String>,
    /// The real directory of the harness.env the values were read from, opened once: a regular
    /// file, no symlink, with no other hard link, so nothing but that directory holds it. Else why
    /// it is none.
    file_dir: Result<PathBuf, String>,
    placeholders: Vec<(&'static str, String)>,
    env: Box<EnvLookup>,
}

impl Config {
    /// The keys `wanted` names, from the harness.env of `$HARNESS_HOME` (else the checkout of this
    /// binary) and its instance.
    pub fn load(wanted: impl Fn(&str) -> bool) -> Result<Self, String> {
        let home = harness_home().ok_or("no harness home: set HARNESS_HOME")?;
        Ok(Self::load_in(&home, env_nonempty, wanted))
    }

    /// As [`Config::load`], with `env` standing for the environment.
    pub fn load_in(
        home: &Path,
        env: impl Fn(&str) -> Option<String> + 'static,
        wanted: impl Fn(&str) -> bool,
    ) -> Self {
        let lookup: Lookup<'_> = &env;
        let path = env_path(home, lookup);
        let keys = |key: &str| wanted(key) || key == "HARNESS_BIN";
        let (file, file_dir) = match open_single(&path) {
            Ok((text, dir)) => (parse_keys(&text, keys), Ok(dir)),
            // Read as every tool reads it, but never trusted as the one place it lives.
            Err(why) => (read_keys(&path, keys), Err(why)),
        };
        let mut placeholders = vec![
            ("HARNESS_HOME", home.display().to_string()),
            (
                "HARNESS_INSTANCE_DIR",
                instance_dir(home, lookup).display().to_string(),
            ),
        ];
        let home_dir = lookup("HOME").unwrap_or_default();
        let mut with_home = placeholders.clone();
        with_home.push(("HOME", home_dir.clone()));
        let bin_text = file
            .get("HARNESS_BIN")
            .map(|raw| expand(raw, &with_home))
            .filter(|bin| !bin.is_empty())
            .map(|bin| expand_user(&bin, lookup).display().to_string());
        let bin = harness_bin(home, bin_text.as_deref(), lookup);
        placeholders.push(("HARNESS_BIN", bin));
        placeholders.push(("HOME", home_dir));
        Self {
            home: home.to_path_buf(),
            path,
            file,
            file_dir,
            placeholders,
            env: Box::new(env),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The harness.env this reads, whether or not it exists.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The real directory of the harness.env this read, when it is the only place that file is;
    /// else why not.
    pub fn file_dir(&self) -> Result<&Path, &str> {
        self.file_dir.as_deref().map_err(String::as_str)
    }

    /// harness.env's value of `key` as written, nothing expanded.
    pub fn file_raw(&self, key: &str) -> Option<&str> {
        self.file.get(key).map(String::as_str)
    }

    /// harness.env's value of `key`, expanded, when it sets one that is not empty.
    pub fn file(&self, key: &str) -> Option<String> {
        let raw = self.file.get(key).filter(|value| !value.is_empty())?;
        let lookup = |name: &str| {
            self.placeholders
                .iter()
                .find(|(placeholder, _)| *placeholder == name)
                .map(|(_, value)| value.clone())
        };
        let expanded = expand(raw, &self.placeholders);
        Some(expand_user(&expanded, &lookup).display().to_string())
    }

    /// The setting `key` and where it came from, or `None` when neither sets it.
    pub fn sourced(&self, key: &str) -> Option<(String, Source)> {
        let file = || self.file(key).map(|value| (value, Source::File));
        let env = || (self.env)(key).map(|value| (value, Source::Env));
        if RAIL_KEYS.contains(&key) {
            file()
        } else if self.file.contains_key(key) {
            // Assigned, even empty, it replaced the environment's when the shell sourced it.
            file()
        } else {
            env()
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.sourced(key).map(|(value, _)| value)
    }

    /// `key` as a script that sourced harness.env reads it, a rail too: the file's when the file
    /// assigns it, even empty, else the environment's.
    pub fn as_sourced(&self, key: &str) -> Option<String> {
        if self.file.contains_key(key) {
            self.file(key)
        } else {
            (self.env)(key)
        }
    }

    /// The keys harness.env assigns, of those this was loaded for.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.file.keys().map(String::as_str)
    }

    /// `HARNESS_STATE`, else the harness home's `state/`, or the instance's own `state/` for a
    /// project of a projects folder (`crate::host`).
    pub fn state(&self) -> PathBuf {
        self.get("HARNESS_STATE")
            .map_or_else(|| default_state(&self.home, &*self.env), PathBuf::from)
    }

    /// The harness binary: harness.env's `HARNESS_BIN`, the environment's, the checkout's release
    /// build, else `harness` from PATH.
    pub fn harness_bin(&self) -> &str {
        self.placeholders
            .iter()
            .find(|(name, _)| *name == "HARNESS_BIN")
            .map_or("harness", |(_, bin)| bin.as_str())
    }
}

/// Each key the harness reads, with its default as the reader applies it (empty: none).
const KNOWN: &[(&str, &str)] = &[
    ("TARGET_REPO", ""),
    ("WORKTREE_ROOT", ""),
    ("HARNESS_STATE", "$HARNESS_HOME/state"),
    ("HARNESS_BIN", ""),
    (
        "HARNESS_PATH",
        "$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin",
    ),
    ("GH_REPO", ""),
    ("GH_TOKEN", ""),
    ("GITHUB_TOKEN", ""),
    ("ISSUE_LABEL", "ai"),
    ("WIP_LABEL", "ai:wip"),
    ("READY_LABEL", "ai:ready"),
    ("SIGNOFF_LABEL", "ai:signoff"),
    ("OPERATOR_LABEL", "ai:operator"),
    ("LONG_LABEL", "ai:long"),
    ("FIRST_LABEL", ""),
    ("LOW_LABEL", ""),
    ("LANE_LABEL", ""),
    ("LANE_MODEL", ""),
    ("OPERATOR_LOGINS", ""),
    ("BRANCH_PREFIX", "ai/"),
    ("WORK_BRANCH", ""),
    ("WORKTREE_KEEP", ""),
    ("WORKTREE_BUSY_TIMEOUT_S", "30"),
    ("KEEP_HOURS", "6"),
    ("KEEP_HEADS", "3"),
    ("QUEUE_DEPTH_CMD", ""),
    ("MAX_SLOTS", "8"),
    ("TICK_WIDTH", ""),
    ("STAGGER_SECONDS", "8"),
    ("HEARTBEAT_INTERVAL", "1800"),
    ("CHAIN_MIN_TICK_S", "180"),
    ("MAX_CHAIN", "24"),
    ("CLAIM_GRACE_S", "360"),
    ("TICK_MODELS", "claude-opus-5-5"),
    ("TICK_AGENT", "claude"),
    ("MODEL_COOLDOWN_S", "1800"),
    ("TICK_BUDGET_MIN", "120"),
    ("LONG_TICK_BUDGET_MIN", "240"),
    ("TICK_EXPORTS", ""),
    ("HOLD_TIMEOUT_S", "5"),
    ("NET_RETRY_S", "1800"),
    ("NET_BACKOFF_S", "30"),
    ("NET_CHECK", ""),
    ("LEASE_WAIT_S", "300"),
    ("QUEUED_LABEL", ""),
    ("REVIEW_LABEL", ""),
    ("RELEASE_CAP", "2"),
    ("RELEASE_CAP_MAX", ""),
    ("IDLE_S", ""),
    ("IDLE_KIND", "gpu"),
    ("RELEASE_ORDER", "$HARNESS_INSTANCE_DIR/release-order"),
    ("RELEASE_UNION_FILES", "CHANGELOG.md CHANGELOG CHANGES.md"),
    (
        "RELEASE_VERSION_FILES",
        "Cargo.toml package.json pyproject.toml VERSION",
    ),
    ("DEFECT_REPO", ""),
    ("LOG_RETENTION", "200"),
    ("AGENT_ACCOUNTS_DIR", ""),
    ("SUPERVISOR", ""),
    ("SUPERVISOR_MODEL", ""),
    ("SUPERVISOR_BUDGET_MIN", "10"),
    ("SUPERVISOR_INTERVAL_S", "1800"),
    ("SUPERVISOR_MIN_INTERVAL_S", "600"),
    ("SUPERVISOR_MAX_DIRECTIVE_S", "21600"),
    ("SUPERVISOR_STOP_GRACE_S", "1200"),
    ("SUPERVISOR_MAX_PARKS_PER_DAY", "2"),
    ("USAGE_CACHE", "$HOME/.claude/usage-cache.json"),
    ("USAGE_FETCH", ""),
    ("USAGE_CREDENTIALS_FILE", ""),
    ("USAGE_MAX_AGE", "1800"),
    ("USAGE_SHARED_MAX_AGE", "600"),
    ("USAGE_REFRESH_AFTER", "120"),
    ("USAGE_CEILING_PCT", "90"),
    ("USAGE_TICK_STOP_PCT", ""),
    ("USAGE_TICK_STOP_LONG_PCT", ""),
    ("USAGE_STEPS_SHORT", "60 70 80"),
    ("USAGE_STEPS_LONG", "80 85 88"),
    ("FLEET_DISPATCH", ""),
    ("FLEET_DEVICE", "auto"),
    ("FLEET_BIN", "fleet"),
    ("FLEET_CONFIG", "$HARNESS_INSTANCE_DIR/fleet.toml"),
    ("FLEET_CHECK_TIMEOUT_S", "60"),
    ("PR_SWEEP_LOG", "$HARNESS_STATE/logs/pr-sweep.log"),
    (
        "PUBLIC_RECORD_RULES",
        "$HARNESS_INSTANCE_DIR/lint_rules.json",
    ),
    ("PUBLIC_RECORD_PR_SECTIONS", ""),
    ("PUBLIC_RECORD_ISSUE_SECTIONS", ""),
    ("DASHBOARD_TITLE", "Harness status"),
    ("RESOURCE_STATUS_CMD", ""),
    ("DEVICE_PROBE_CMD", ""),
    ("RUN_QUEUE_GLOB", ""),
    ("RUN_QUEUE_HOLDER", ""),
    ("RUN_QUEUE_LOG", "queue.log"),
    ("RUN_QUEUE_STOP_WORDS", ""),
    ("BUILD_LOCK_DIR", "/tmp"),
    ("BUILD_LOCK_LOCAL", ""),
    ("BUILD_LOCK_REMOTE", ""),
    ("BUILD_LOCK_NAMES", ""),
    ("FLEET_STATUS_CMD", ""),
    ("FLEET_RECORDS_CMD", ""),
    ("FLEET_LEASES_CMD", ""),
    ("FLEET_JOBS_CMD", ""),
];

/// Per-agent and per-window keys: each one set is listed.
const FAMILIES: [&str; 10] = [
    "AGENT_BIN_",
    "AGENT_FLAGS_",
    "AGENT_LIMIT_RE_",
    "AGENT_NETERR_RE_",
    "USAGE_SOURCE_",
    "USAGE_FETCH_",
    "USAGE_STEPS_",
    "SUPERVISOR_FLAGS_",
    "SEAT_SHARE_",
    "SEAT_CAP_",
];

/// A command line: any argument of it may carry a credential, so its value is shown only on ask.
fn command(key: &str) -> bool {
    [
        "QUEUE_DEPTH_CMD",
        "RESOURCE_STATUS_CMD",
        "DEVICE_PROBE_CMD",
        "FLEET_STATUS_CMD",
        "USAGE_FETCH",
    ]
    .contains(&key)
        || key.ends_with("_CMD")
        || ["USAGE_FETCH_", "AGENT_FLAGS_", "SUPERVISOR_FLAGS_"]
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

/// A key whose value is a credential: only whether it is set is ever shown.
fn secret(key: &str) -> bool {
    key.split('_').any(|word| {
        matches!(
            word,
            "TOKEN" | "KEY" | "SECRET" | "PASSWORD" | "PASSWD" | "PASS" | "AUTH" | "CREDENTIALS"
        )
    })
}

fn known(key: &str) -> bool {
    KNOWN.iter().any(|(name, _)| *name == key)
        || FAMILIES.iter().any(|prefix| key.starts_with(prefix))
}

#[derive(Serialize)]
struct Entry {
    key: String,
    value: String,
    source: Source,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    secret: bool,
    /// The environment's value, when it sets one the winning value overrides.
    #[serde(skip_serializing_if = "Option::is_none")]
    overridden_env: Option<String>,
    /// The dashboard reads that environment value instead ([`ENV_FIRST_KEYS`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dashboard_reads_env: bool,
}

#[derive(Serialize)]
struct Document {
    file: String,
    keys: Vec<Entry>,
}

#[derive(clap::Args)]
#[command(after_help = "\
Prints each key the harness reads, one a line: its name, where its value comes from (env,
harness.env or default) and the value, as the scripts that source harness.env read it: the file's
when it assigns the key, else the environment's, else the default. The supervisor's rails come from
harness.env only, and the dashboard's path keys (HARNESS_STATE, USAGE_CACHE, WORKTREE_ROOT,
FLEET_CONFIG) from the environment first. An environment value the winning one overrides follows
it as `(env … ignored)`. A credential (GH_TOKEN and any key named for a token, key, secret or
password) shows as set or unset, never its value; so does a command key (*_CMD) without
--show-commands. An empty GH_REPO shows the repository derived from TARGET_REPO's origin.
Per-agent keys (AGENT_BIN_<agent>, USAGE_SOURCE_<agent>, ...) are listed when set.")]
pub struct Args {
    /// Print one JSON document instead of lines.
    #[arg(long)]
    json: bool,
    /// Show the command keys' values, secret-looking words masked.
    #[arg(long)]
    show_commands: bool,
}

pub fn run(args: &Args) -> ExitCode {
    let config = match Config::load(known) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("harness config: {message}");
            return ExitCode::from(2);
        }
    };
    let names: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .collect();
    let document = report(&config, &names, args.show_commands);
    if args.json {
        match serde_json::to_string(&document) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("harness config: {error}");
                return ExitCode::from(1);
            }
        }
    } else {
        print!("{}", lines(&document));
    }
    ExitCode::SUCCESS
}

/// The report of every known key, and of each per-agent key harness.env or the environment
/// (`env_names`) sets.
fn report(config: &Config, env_names: &[String], show_commands: bool) -> Document {
    let mut names: Vec<String> = KNOWN.iter().map(|(name, _)| (*name).to_owned()).collect();
    let mut family: Vec<String> = config
        .file
        .keys()
        .chain(env_names.iter().filter(|name| (config.env)(name).is_some()))
        .filter(|name| {
            FAMILIES.iter().any(|prefix| name.starts_with(prefix))
                && !names.iter().any(|known| known == *name)
        })
        .cloned()
        .collect();
    family.sort();
    family.dedup();
    names.extend(family);
    let keys = names
        .into_iter()
        .map(|key| {
            let (value, source) = config
                .sourced(&key)
                .unwrap_or_else(|| (default_of(config, &key), Source::Default));
            let hidden = secret(&key) || (command(&key) && !show_commands);
            let shown = |value: &str| {
                if hidden {
                    if value.is_empty() { "unset" } else { "set" }.to_owned()
                } else {
                    redact(value)
                }
            };
            let overridden_env = (config.env)(&key)
                .filter(|env| source != Source::Env && *env != value)
                .map(|env| shown(&env));
            Entry {
                value: shown(&value),
                dashboard_reads_env: overridden_env.is_some()
                    && ENV_FIRST_KEYS.contains(&key.as_str()),
                key,
                source,
                secret: hidden,
                overridden_env,
            }
        })
        .collect();
    Document {
        file: config.path.display().to_string(),
        keys,
    }
}

/// The default of `key` as its reader applies it, some of them derived from other settings.
fn default_of(config: &Config, key: &str) -> String {
    let number = |name: &str, default: u64| {
        config
            .get(name)
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(default)
    };
    match key {
        "TICK_WIDTH" => number("MAX_SLOTS", 8).to_string(),
        "USAGE_TICK_STOP_PCT" => number("USAGE_CEILING_PCT", 90)
            .saturating_sub(2)
            .to_string(),
        "USAGE_TICK_STOP_LONG_PCT" => number(
            "USAGE_TICK_STOP_PCT",
            number("USAGE_CEILING_PCT", 90).saturating_sub(2),
        )
        .to_string(),
        "HARNESS_BIN" => config.harness_bin().to_owned(),
        "RELEASE_CAP_MAX" => number("RELEASE_CAP", 2).saturating_add(1).to_string(),
        "GH_REPO" => derived_repo(&config.home, &|name| (config.env)(name)),
        "PR_SWEEP_LOG" => config
            .state()
            .join("logs/pr-sweep.log")
            .display()
            .to_string(),
        _ => {
            let raw = KNOWN
                .iter()
                .find(|(name, _)| *name == key)
                .map_or("", |(_, default)| *default);
            expand(raw, &config.placeholders)
        }
    }
}

fn lines(document: &Document) -> String {
    let mut out = format!("file {}\n", document.file);
    for entry in &document.keys {
        let ignored = entry.overridden_env.as_ref().map_or(String::new(), |env| {
            if entry.dashboard_reads_env {
                format!(" (env {env} ignored; the dashboard reads it)")
            } else {
                format!(" (env {env} ignored)")
            }
        });
        let _ = writeln!(
            out,
            "{:<30} {:<11} {}{ignored}",
            entry.key,
            entry.source.as_str(),
            entry.value
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::testkit::TempDir;

    #[test]
    fn reads_only_the_wanted_keys_unquoted() {
        let directory = TempDir::new();
        let env_path = directory.path().join("harness.env");
        std::fs::write(
            &env_path,
            "GH_REPO=first/repo\nexport GH_TOKEN='abc 123'\nGH_REPO=owner/name  # comment\nSECRET=zzz\n# GH_TOKEN=commented\n",
        )
        .ok();
        let values = read_keys(&env_path, |key| ["GH_TOKEN", "GH_REPO"].contains(&key));
        let expected: HashMap<String, String> =
            [("GH_TOKEN", "abc 123"), ("GH_REPO", "owner/name")]
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .into();
        assert_eq!(values, expected);
    }

    #[test]
    fn missing_file_reads_nothing() {
        assert!(
            read_keys(Path::new("/nonexistent/harness.env"), |key| key
                == "GH_TOKEN")
            .is_empty()
        );
    }

    #[test]
    fn only_the_named_placeholders_expand() {
        let placeholders = [("HARNESS_HOME", "/h".to_owned()), ("HOME", "/u".to_owned())];
        assert_eq!(
            expand(
                "$HARNESS_HOME/x ${HOME}/y $HARNESS_HOMEX $PATH $",
                &placeholders
            ),
            "/h/x /u/y $HARNESS_HOMEX $PATH $"
        );
    }

    fn home_with(text: &str) -> TempDir {
        let directory = TempDir::new();
        std::fs::create_dir_all(directory.path().join("instance")).unwrap();
        std::fs::write(directory.path().join("instance/harness.env"), text).unwrap();
        directory
    }

    #[test]
    fn a_file_value_names_the_harness_home_and_home() {
        let directory = home_with("HARNESS_STATE=$HARNESS_HOME/st\nUSAGE_CACHE=~/c.json\n");
        let lookup = |name: &str| (name == "HOME").then(|| "/u".to_owned());
        let config = Config::load_in(directory.path(), lookup, |_| true);
        assert_eq!(
            config.file("HARNESS_STATE"),
            Some(format!("{}/st", directory.path().display()))
        );
        assert_eq!(config.file("USAGE_CACHE").as_deref(), Some("/u/c.json"));
        assert_eq!(config.file("TARGET_REPO"), None);
    }

    // Symlinks and link counts are Unix's here.
    #[cfg(unix)]
    #[test]
    fn only_a_single_regular_harness_env_names_its_directory() {
        let directory = home_with("GH_TOKEN=t\n");
        let config = Config::load_in(directory.path(), |_| None, |_| true);
        assert_eq!(
            config.file_dir().ok(),
            Some(
                directory
                    .path()
                    .join("instance")
                    .canonicalize()
                    .unwrap()
                    .as_path()
            )
        );
        let elsewhere = directory.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let real = directory.path().join("instance/harness.env");
        for linked in ["symlink", "hard link"] {
            let _ = std::fs::remove_file(elsewhere.join("harness.env"));
            if linked == "symlink" {
                std::os::unix::fs::symlink(&real, elsewhere.join("harness.env")).unwrap();
            } else {
                std::fs::hard_link(&real, elsewhere.join("harness.env")).unwrap();
            }
            let dir = elsewhere.display().to_string();
            let config = Config::load_in(
                directory.path(),
                move |name| (name == "HARNESS_INSTANCE_DIR").then(|| dir.clone()),
                |_| true,
            );
            assert!(config.file_dir().is_err(), "a {linked} names no directory");
            assert_eq!(
                config.file("GH_TOKEN").as_deref(),
                Some("t"),
                "a {linked} is still read"
            );
        }
        let missing = TempDir::new();
        assert!(
            Config::load_in(missing.path(), |_| None, |_| true)
                .file_dir()
                .is_err()
        );
    }

    #[test]
    fn a_rail_comes_from_the_file_only_and_harness_bin_from_it_first() {
        assert!(RAIL_KEYS.contains(&"SUPERVISOR"));
        let directory = home_with("SUPERVISOR=\nHARNESS_BIN=/file/harness\n");
        let env = |name: &str| (name == "SUPERVISOR").then(|| "1".to_owned());
        let config = Config::load_in(directory.path(), env, |_| true);
        assert_eq!(config.sourced("SUPERVISOR"), None);
        assert_eq!(config.harness_bin(), "/file/harness");
        assert_eq!(
            config.sourced("HARNESS_BIN"),
            Some(("/file/harness".to_owned(), Source::File))
        );
    }

    #[test]
    fn a_setting_is_read_as_the_sourcing_scripts_read_it() {
        let directory = home_with("MAX_CHAIN=24\nLANE_MODEL=\nHARNESS_STATE=/file/state\n");
        let env = |name: &str| match name {
            "MAX_CHAIN" => Some("5".to_owned()),
            "LANE_MODEL" | "CLAIM_GRACE_S" => Some("x".to_owned()),
            "HARNESS_STATE" => Some("/env/state".to_owned()),
            _ => None,
        };
        let config = Config::load_in(directory.path(), env, |_| true);
        assert_eq!(
            config.sourced("MAX_CHAIN"),
            Some(("24".to_owned(), Source::File))
        );
        assert_eq!(
            config.sourced("LANE_MODEL"),
            None,
            "an empty assignment replaced it"
        );
        assert_eq!(
            config.sourced("CLAIM_GRACE_S"),
            Some(("x".to_owned(), Source::Env))
        );
        assert_eq!(
            config.sourced("HARNESS_STATE"),
            Some(("/file/state".to_owned(), Source::File))
        );
        let document = report(&config, &[], false);
        let chain = document
            .keys
            .iter()
            .find(|entry| entry.key == "MAX_CHAIN")
            .unwrap();
        assert_eq!(chain.overridden_env.as_deref(), Some("5"));
        assert!(lines(&document).contains("(env 5 ignored)"));
        assert!(lines(&document).contains("(env /env/state ignored; the dashboard reads it)"));
    }

    #[test]
    fn a_command_key_is_shown_only_on_ask() {
        let directory = home_with("QUEUE_DEPTH_CMD=\"q --pat abc123\"\n");
        let config = Config::load_in(directory.path(), |_| None, known);
        let shown = |show: bool| {
            report(&config, &[], show)
                .keys
                .into_iter()
                .find(|entry| entry.key == "QUEUE_DEPTH_CMD")
                .unwrap()
                .value
        };
        assert_eq!(shown(false), "set");
        assert!(shown(true).starts_with("q "));
        for key in [
            "USAGE_FETCH",
            "USAGE_FETCH_claude_work",
            "AGENT_FLAGS_codex",
            "SUPERVISOR_FLAGS_claude",
        ] {
            assert!(command(key), "{key}");
        }
    }

    #[test]
    fn a_remote_splits_as_the_shell_splits_it() {
        let split = |url| split_remote(url).map(|(host, path, ssh)| format!("{host} {path} {ssh}"));
        assert_eq!(
            split("https://github.com/owner/name.git").as_deref(),
            Some("github.com owner/name false")
        );
        assert_eq!(
            split("git@github-work:owner/name").as_deref(),
            Some("github-work owner/name true")
        );
        assert_eq!(
            split("ssh://git@ghe.example.com:22/owner/name/").as_deref(),
            Some("ghe.example.com owner/name true")
        );
        assert_eq!(split("/local/path"), None);
    }

    #[test]
    fn credentials_are_named_by_their_words() {
        for key in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "ANTHROPIC_API_KEY",
            "DB_PASSWORD",
        ] {
            assert!(secret(key), "{key}");
        }
        for key in ["WORKTREE_KEEP", "HARNESS_PATH", "USAGE_CACHE", "KEEP_HEADS"] {
            assert!(!secret(key), "{key}");
        }
    }

    #[test]
    fn the_report_hides_credentials_and_lists_the_families_set() {
        let directory = home_with(
            "GH_TOKEN=ghp_secretvalue\nMAX_SLOTS=3\nAGENT_BIN_codex=/opt/codex\nUNRELATED=x\n",
        );
        let config = Config::load_in(directory.path(), |_| None, known);
        let document = report(&config, &[], false);
        let entry = |key: &str| document.keys.iter().find(|entry| entry.key == key);
        let token = entry("GH_TOKEN").unwrap();
        assert_eq!((token.value.as_str(), token.secret), ("set", true));
        assert_eq!(entry("GITHUB_TOKEN").unwrap().value, "unset");
        let text = lines(&document);
        assert!(!text.contains("ghp_secretvalue"), "{text}");
        assert!(entry("AGENT_BIN_codex").is_some());
        assert!(entry("UNRELATED").is_none());
        assert_eq!(entry("TICK_WIDTH").unwrap().value, "3");
        assert_eq!(entry("TICK_WIDTH").unwrap().source, Source::Default);
    }
}
