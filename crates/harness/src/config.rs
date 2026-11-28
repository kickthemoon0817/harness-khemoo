//! The one loader of the instance's harness.env, which every `harness` tool reads its settings
//! through, and `harness config`, which prints what it finds.
//!
//! The file is never executed or echoed: each line is matched as a plain `KEY=value` assignment,
//! only the requested keys are kept, and values are unquoted. The last assignment of a key wins, as
//! it would when the shell sources the file. A value may name `$HARNESS_HOME`,
//! `$HARNESS_INSTANCE_DIR`, `$HARNESS_BIN` and `$HOME`, and start with `~/`; no other `$` text is
//! expanded, so a value can only name what the harness already knows.
//!
//! A tool's setting is the environment's value when it is set and not empty, else harness.env's,
//! else its default. Two kinds of key differ: the supervisor's rails ([`RAIL_KEYS`]) come from
//! harness.env only, since any process of this user could set the environment to loosen them, and
//! `HARNESS_BIN` from harness.env first, which lib/instance.sh lets the file replace.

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

/// The wanted keys the file assigns, each to its unquoted value; a missing or unreadable file
/// yields none.
pub fn read_keys(env_path: &Path, wanted: impl Fn(&str) -> bool) -> HashMap<String, String> {
    let Ok(text) = read_text(env_path) else {
        return HashMap::new();
    };
    let mut values = HashMap::new();
    for line in split_lines(&text) {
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

/// `$HARNESS_ENV`, else harness.env in the instance directory.
pub fn env_path(harness_home: &Path, lookup: Lookup<'_>) -> PathBuf {
    lookup("HARNESS_ENV").map_or_else(
        || instance_dir(harness_home, lookup).join("harness.env"),
        PathBuf::from,
    )
}

/// The checkout this binary was built in: the parent of the `target` directory above it.
fn checkout_of_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    exe.ancestors()
        .find(|ancestor| ancestor.file_name().is_some_and(|name| name == "target"))?
        .parent()
        .map(Path::to_path_buf)
}

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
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
    if executable(&release) {
        release.display().to_string()
    } else {
        "harness".to_owned()
    }
}

/// `GH_REPO` from lib/instance.sh, so an empty one is derived from `TARGET_REPO`'s origin exactly as
/// the launcher derives it; empty when none is derived or the loader fails. The library is
/// sourced by bash, with a fixed script.
pub fn derived_repo(harness_home: &Path, lookup: Lookup<'_>) -> String {
    // The checkout holding the binary, else the harness home: an installed binary, or one built
    // under CARGO_TARGET_DIR, sits in no checkout.
    let Some(library) = [checkout_of_binary(), Some(harness_home.to_path_buf())]
        .into_iter()
        .flatten()
        .map(|checkout| checkout.join("lib").join("instance.sh"))
        .find(|library| library.is_file())
    else {
        return String::new();
    };
    let argv = [
        "bash".to_owned(),
        "-c".to_owned(),
        r#". "$1"; harness_load >/dev/null 2>&1; printf %s "${GH_REPO:-}""#.to_owned(),
        "_".to_owned(),
        library.display().to_string(),
    ];
    let decisive = [
        "HARNESS_HOME",
        "HARNESS_ENV",
        "HARNESS_INSTANCE_DIR",
        "GH_REPO",
        "HARNESS_BIN",
    ];
    let mut variables: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| !decisive.contains(&name.as_str()))
        .collect();
    variables.extend(
        decisive[1..]
            .iter()
            .filter_map(|name| Some(((*name).to_owned(), lookup(name)?))),
    );
    variables.push((
        "HARNESS_HOME".to_owned(),
        harness_home.display().to_string(),
    ));
    let environment = Environment::Exactly(variables);
    match command::run(&argv, environment, Duration::from_secs(10), 1024 * 1024) {
        Ok(output) if output.success() => output.stdout.trim().to_owned(),
        _ => String::new(),
    }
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

/// The environment, as [`Config`] owns it.
type EnvLookup = dyn Fn(&str) -> Option<String>;

/// harness.env's settings for one tool, read once, with the environment over them.
pub struct Config {
    home: PathBuf,
    path: PathBuf,
    file: HashMap<String, String>,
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
        let file = read_keys(&path, |key| wanted(key) || key == "HARNESS_BIN");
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
            placeholders,
            env: Box::new(env),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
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
        if RAIL_KEYS.contains(&key) {
            return file();
        }
        let env = || (self.env)(key).map(|value| (value, Source::Env));
        if key == "HARNESS_BIN" {
            return file().or_else(env);
        }
        env().or_else(file)
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.sourced(key).map(|(value, _)| value)
    }

    /// `key` as a shell that sourced harness.env reads it: the file's when the file assigns it,
    /// even empty, else the environment's.
    pub fn file_first(&self, key: &str) -> Option<String> {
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

    /// `HARNESS_STATE`, else the harness home's `state/`.
    pub fn state(&self) -> PathBuf {
        self.get("HARNESS_STATE")
            .map_or_else(|| self.home.join("state"), PathBuf::from)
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
    ("USAGE_MAX_AGE", "1800"),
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
];

/// Per-agent and per-window keys: each one set is listed.
const FAMILIES: [&str; 7] = [
    "AGENT_BIN_",
    "AGENT_FLAGS_",
    "AGENT_LIMIT_RE_",
    "USAGE_SOURCE_",
    "USAGE_FETCH_",
    "USAGE_STEPS_",
    "SUPERVISOR_FLAGS_",
];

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
}

#[derive(Serialize)]
struct Document {
    file: String,
    keys: Vec<Entry>,
}

#[derive(clap::Args)]
#[command(after_help = "\
Prints each key the harness reads, one a line: its name, where its value comes from (env,
harness.env or default) and the value. A setting is the environment's when set and not empty, else
harness.env's, else the default; the supervisor's rails come from harness.env only, and HARNESS_BIN
from harness.env first. A credential (GH_TOKEN and any key named for a token, key, secret or
password) shows as set or unset, never its value. An empty GH_REPO shows the repository derived
from TARGET_REPO's origin. Per-agent keys (AGENT_BIN_<agent>, USAGE_SOURCE_<agent>, ...) are listed
when set.")]
pub struct Args {
    /// Print one JSON document instead of lines.
    #[arg(long)]
    json: bool,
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
    let document = report(&config, &names);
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
fn report(config: &Config, env_names: &[String]) -> Document {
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
            let hidden = secret(&key);
            Entry {
                value: if hidden {
                    if value.is_empty() { "unset" } else { "set" }.to_owned()
                } else {
                    redact(&value)
                },
                key,
                source,
                secret: hidden,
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
        "GH_REPO" => derived_repo(&config.home, &|name| config.get(name)),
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
        let _ = writeln!(
            out,
            "{:<30} {:<11} {}",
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
        let document = report(&config, &[]);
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
