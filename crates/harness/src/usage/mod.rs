//! `harness usage`: how many ticks each agent's usage windows allow, and which model runs next.
//!
//! Each agent of the model list has its own windows, read from the source `USAGE_SOURCE_<agent>`
//! names. A window under a day long steps down by `USAGE_STEPS_SHORT`, a longer one by
//! `USAGE_STEPS_LONG`: past the first point the agent may run half the width, past the second one
//! tick, past the third none. Ticks already running keep spending after spawning stops, so the steps
//! sit well under `USAGE_CEILING_PCT`, which no window may reach. An agent's cap is its tightest
//! window's; with no fresh reading it is 0, since the ceiling cannot be kept blind. The pool's cap is
//! the sum of the agents' caps, at most the width.
//!
//! An entry may name an account, `agent@account:model` (`crate::accounts`): each account then has
//! its own reading, cap, running count and cooldowns, and counts toward the pool as an agent of its
//! own would. An account found signed out has a cap of 0.
//!
//! The launcher's commands (the report, `pick` and `refresh`) read their settings from the
//! environment `bin/tick.sh` builds for them, which narrows the model list and the lane as each
//! call needs. `check` reads harness.env itself (`crate::config`), as the sourcing scripts read it, as a
//! tick's own shell has none of it.

pub mod agy;
pub mod claude;
pub mod codex;
pub mod sources;
mod tick;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;

use crate::accounts::{Account, SignIn, SignState};
use crate::home::harness_home;
pub use sources::{Defaults, Reading, Source, Window};

/// A window this long or longer is a long one.
const LONG_WINDOW_MINUTES: u64 = 24 * 60;
/// A fetch that hangs must not stall the launcher past its next firing.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a listing of the accounts waits, in all, for the fetches it starts.
const LISTING_DEADLINE: Duration = Duration::from_secs(30);
/// A reading dated further ahead than this is not one a clock skew explains.
const FUTURE_SLACK_MS: u64 = 300_000;

/// How the environment is read: the value of a name, `None` when it is unset or empty.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

#[derive(clap::Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "\
With no subcommand, prints each agent and account of TICK_MODELS (and LANE_MODEL) with its windows
and cap, and the pool's cap. Reads TICK_MODELS, TICK_AGENT, LANE_MODEL, MAX_SLOTS, TICK_WIDTH,
AGENT_ACCOUNTS_DIR and the USAGE_* keys docs/INSTANCE.md gives from the environment; check reads
them from harness.env too, a key the file assigns winning."
)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Sub>,
    /// Print a JSON document instead of lines.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Subcommand)]
enum Sub {
    /// Exit 0 while every window of the agent is under its stand-down point, 1 at or past one, and
    /// 2 without a fresh reading. Without --agent, as a tick runs it: first each operator's and the
    /// supervisor's new note on the issue its tick claimed, then the test for the agent the tick runs.
    Check {
        /// The agent, or `agent@account`; the one the caller's tick runs unless given.
        #[arg(long)]
        agent: Option<String>,
    },
    /// Print the best entry of the model list that is not cooling down and whose agent (or account)
    /// runs fewer ticks than its cap; exit 1 when there is none.
    Pick {
        /// Consider only this agent's entries, or with `agent@account` only that account's.
        #[arg(long)]
        agent: Option<String>,
        /// Entries already tried by this tick, space-separated.
        #[arg(long, default_value = "")]
        tried: String,
        /// Pick for a landing tick: its agent's cap must be above 0, however many of its ticks run.
        #[arg(long)]
        landing: bool,
        /// Consider only this entry, as the model lane does.
        #[arg(long)]
        entry: Option<String>,
    },
    /// Run the fetch command of each agent of the model list and the lane whose reading is missing
    /// or older than its refresh age. Nothing else refreshes a reading but `check`.
    Refresh,
    /// Run the built-in usage fetch of a Claude Code account now, whatever its reading's age: read
    /// the folder's sign-in, ask Anthropic's usage API and write the account's reading under the
    /// state directory. Exits 1 with the reason when it fails.
    Fetch {
        /// The account, `claude@<name>`.
        account: String,
    },
}

pub fn run(args: &Args) -> ExitCode {
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let result = match &args.command {
        None => report(&env, args.json),
        Some(Sub::Check { agent: None }) => return tick::check(),
        Some(Sub::Check { agent: Some(agent) }) => {
            let config = match crate::config::Config::load(|key| {
                key.starts_with("USAGE_")
                    || key.starts_with("SEAT_")
                    || key.starts_with("AGENT_BIN_")
                    || key == "AGENT_ACCOUNTS_DIR"
                    || key == "HARNESS_STATE"
                    || key == "HARNESS_TICK"
                    // Where agy is found, as the launcher finds it.
                    || key == "PATH"
            }) {
                Ok(config) => config,
                Err(message) => {
                    eprintln!("harness usage: {message}");
                    return ExitCode::from(2);
                }
            };
            check(&|key: &str| config.get(key), agent)
        }
        Some(Sub::Refresh) => refresh(&env),
        Some(Sub::Fetch { account }) => {
            let config = match crate::config::Config::load(|key| {
                key.starts_with("USAGE_")
                    || key.starts_with("AGENT_BIN_")
                    || key == "AGENT_ACCOUNTS_DIR"
                    || key == "HARNESS_STATE"
            }) {
                Ok(config) => config,
                Err(message) => {
                    eprintln!("harness usage: {message}");
                    return ExitCode::from(2);
                }
            };
            fetch_command(&|key: &str| config.get(key), account)
        }
        Some(Sub::Pick {
            agent,
            tried,
            landing,
            entry,
        }) => pick_command(
            &env,
            &PickArgs {
                agent: agent.as_deref(),
                tried,
                landing: *landing,
                entry: entry.as_deref(),
            },
        ),
    };
    result.unwrap_or_else(|message| {
        eprintln!("harness usage: {message}");
        ExitCode::from(2)
    })
}

/// The three points where a window drops to half the width, to one tick and to none.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Steps([u8; 3]);

impl Steps {
    pub fn parse(key: &str, text: &str) -> Result<Self, String> {
        let points: Vec<u8> = text
            .split_whitespace()
            .map(|word| word.parse().ok().filter(|point| *point <= 100))
            .collect::<Option<_>>()
            .ok_or_else(|| format!("{key}: '{text}' is not three percentages"))?;
        match points[..] {
            [half, one, none] if half <= one && one <= none => Ok(Self([half, one, none])),
            _ => Err(format!(
                "{key}: '{text}' is not three percentages in rising order"
            )),
        }
    }
}

/// The pool-wide settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub width: u32,
    pub ceiling: f64,
    pub stop_short: f64,
    pub stop_long: f64,
    pub steps_short: Steps,
    pub steps_long: Steps,
    pub max_age_s: u64,
    pub refresh_after_s: u64,
}

pub(crate) fn number<T: std::str::FromStr>(
    env: Lookup,
    key: &str,
    default: T,
) -> Result<T, String> {
    env(key).map_or(Ok(default), |text| {
        text.trim()
            .parse()
            .map_err(|_| format!("{key}: '{text}' is not a whole number"))
    })
}

impl Settings {
    pub fn from_env(env: Lookup) -> Result<Self, String> {
        let max_slots = number(env, "MAX_SLOTS", 8)?;
        let ceiling: u8 = number(env, "USAGE_CEILING_PCT", 90)?;
        let stop_short = number(env, "USAGE_TICK_STOP_PCT", ceiling.saturating_sub(2))?;
        let stop_long = number(env, "USAGE_TICK_STOP_LONG_PCT", stop_short)?;
        let steps = |key: &str, default: &str| {
            Steps::parse(key, &env(key).unwrap_or_else(|| default.to_owned()))
        };
        Ok(Self {
            width: number(env, "TICK_WIDTH", max_slots)?,
            ceiling: f64::from(ceiling),
            stop_short: f64::from(stop_short),
            stop_long: f64::from(stop_long),
            steps_short: steps("USAGE_STEPS_SHORT", "60 70 80")?,
            steps_long: steps("USAGE_STEPS_LONG", "80 85 88")?,
            max_age_s: number(env, "USAGE_MAX_AGE", 1800)?,
            refresh_after_s: number(env, "USAGE_REFRESH_AFTER", 120)?,
        })
    }
}

/// The ticks one window allows: the width under its first step, half the width under its second,
/// one under its third, and none from there or at the ceiling.
pub fn window_cap(used_pct: f64, steps: Steps, width: u32, ceiling: f64) -> u32 {
    let [half, one, none] = steps.0.map(f64::from);
    if used_pct >= ceiling || used_pct >= none {
        0
    } else if used_pct < half {
        width
    } else if used_pct < one {
        width.div_ceil(2)
    } else {
        width.min(1)
    }
}

/// The pool's cap: the agents' caps summed, at most the width.
pub fn pool_cap(width: u32, caps: impl IntoIterator<Item = u32>) -> u32 {
    caps.into_iter().fold(0_u32, u32::saturating_add).min(width)
}

/// How many more ticks may start: each agent's `(cap, running)` headroom summed, at most the width.
/// An agent past its cap, its windows having filled while its ticks ran, takes no other's room.
pub fn room(width: u32, agents: impl IntoIterator<Item = (u32, u32)>) -> u32 {
    pool_cap(
        width,
        agents
            .into_iter()
            .map(|(cap, running)| cap.saturating_sub(running)),
    )
}

/// One entry of the model list: an agent, the account it runs on when it names one, and the model.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Entry {
    pub agent: String,
    pub account: Option<String>,
    pub model: String,
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.key(), self.model)
    }
}

/// What a cap, a reading, a running count and a cooldown belong to: `agent`, or `agent@account`.
pub fn key_of(agent: &str, account: Option<&str>) -> String {
    match account {
        Some(account) => format!("{agent}@{account}"),
        None => agent.to_owned(),
    }
}

/// Splits `agent` or `agent@account`, each part checked.
pub fn split_key(text: &str) -> Result<(String, Option<String>), String> {
    let (agent, account) = match text.split_once('@') {
        Some((agent, account)) => (agent, Some(account)),
        None => (text, None),
    };
    if !valid_agent(agent) {
        return Err(format!(
            "'{text}': agent '{agent}' is not 1 to 32 of a-z, 0-9 and _"
        ));
    }
    if let Some(account) = account {
        if agent == "agy" {
            return Err(format!(
                "'{text}': agy has no accounts: it keeps one sign-in in the OS keyring and its config under ~/.gemini/antigravity-cli, which no variable moves"
            ));
        }
        if crate::accounts::variable(agent).is_none() {
            return Err(format!("'{text}': only claude and codex have accounts"));
        }
        if !crate::accounts::valid_name(account) {
            return Err(format!(
                "'{text}': account '{account}' is not 1 to 32 of a-z, 0-9 and -, not starting with -"
            ));
        }
    }
    Ok((agent.to_owned(), account.map(str::to_owned)))
}

/// An agent name, as it appears in setting names: 1 to 32 of a-z, 0-9 and _.
pub fn valid_agent(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

impl Entry {
    /// Parses `agent:model`, `agent@account:model`, or a bare `model` run by `default_agent`. The
    /// entry names its cooldown file, so the model holds no `/` and no control character.
    pub fn parse(text: &str, default_agent: &str) -> Result<Self, String> {
        // `claude@work` alone would otherwise run model `claude@work` on the default account. A bare
        // model may hold `@` otherwise, as a Vertex model id does.
        if !text.contains(':')
            && let Some((agent, account)) = text.split_once('@')
            && (crate::accounts::variable(agent).is_some() || agent == "agy")
            && crate::accounts::valid_name(account)
        {
            return Err(format!(
                "'{text}' names an account but no model: write agent@account:model"
            ));
        }
        let (key, model) = text.split_once(':').unwrap_or((default_agent, text));
        let (agent, account) = split_key(key)
            .map_err(|message| message.replacen(&format!("'{key}'"), &format!("'{text}'"), 1))?;
        if model.is_empty()
            || model.len() > 128
            || model.contains('/')
            || model.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(format!("'{text}': '{model}' is not a model name"));
        }
        Ok(Self {
            agent,
            account,
            model: model.to_owned(),
        })
    }

    pub fn key(&self) -> String {
        key_of(&self.agent, self.account.as_deref())
    }

    pub fn list(text: &str, default_agent: &str) -> Result<Vec<Self>, String> {
        text.split_whitespace()
            .map(|word| Self::parse(word, default_agent))
            .collect()
    }
}

/// The model list, `TICK_MODELS`, and the lane's entry, `LANE_MODEL`, with bare models run by
/// `TICK_AGENT`.
fn model_entries(env: Lookup) -> Result<(Vec<Entry>, Option<Entry>), String> {
    let agent = env("TICK_AGENT").unwrap_or_else(|| "claude".to_owned());
    if !valid_agent(&agent) {
        return Err(format!(
            "TICK_AGENT: '{agent}' is not 1 to 32 of a-z, 0-9 and _"
        ));
    }
    let models = env("TICK_MODELS").unwrap_or_else(|| "claude-opus-5-5".to_owned());
    let entries =
        Entry::list(&models, &agent).map_err(|message| format!("TICK_MODELS: {message}"))?;
    let lane = env("LANE_MODEL")
        .map(|text| Entry::parse(text.trim(), &agent))
        .transpose()
        .map_err(|message| format!("LANE_MODEL: {message}"))?;
    Ok((entries, lane))
}

/// What refreshes a reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fetch {
    /// An executable, `USAGE_FETCH_*`.
    Command(PathBuf),
    /// The built-in fetch of a Claude Code account ([`claude`]).
    Claude,
    /// The built-in fetch of a Codex home, through its app server ([`codex`]).
    CodexApp,
    /// The built-in fetch of agy's quota, through `agy usage` ([`agy`]).
    Agy,
}

/// Where one agent's or account's reading comes from, and what refreshes it.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentSource {
    pub agent: String,
    pub account: Option<Account>,
    pub source: Source,
    pub fetch: Option<Fetch>,
    /// Why this account's reading cannot be trusted, which makes it allow nothing.
    pub refusal: Option<String>,
}

impl AgentSource {
    /// `USAGE_SOURCE_<agent>` and `USAGE_FETCH_<agent>`. Claude reads its cache, `USAGE_CACHE`, and
    /// refreshes it with `USAGE_FETCH`; codex reads the newer of its session rollouts and its app
    /// server's answer (`codex-app`), and agy its `agy usage` (`agy-usage`), each refreshed by its
    /// built-in fetch into the state directory. With a fetch command of its own, or no state
    /// directory, codex reads its rollouts alone and agy has no windows. Any other agent must name
    /// its source, `none` included, and without one it allows nothing.
    pub fn from_env(env: Lookup, agent: &str) -> Result<Self, String> {
        let key = format!("USAGE_SOURCE_{agent}");
        let codex_home = env("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| env("HOME").map(|home| PathBuf::from(home).join(".codex")));
        // A Codex home of its own is this instance's alone, so its reading is too.
        let state = if agent == "codex" && env("CODEX_HOME").is_some() {
            state_dir(env)
        } else {
            fetch_state(env)?
        };
        let defaults = Defaults {
            codex_home,
            reading: state.map(|state| state.join("usage").join(format!("{agent}.json"))),
            codex_since_ms: 0,
        };
        let mut fetch = agent_fetch(env, agent);
        let need_codex_home = || {
            defaults
                .codex_home
                .clone()
                .ok_or_else(|| "HOME is not set".to_owned())
        };
        let source = match (env(&key), agent) {
            (Some(text), _) => {
                Source::parse(&text, &defaults).map_err(|message| format!("{key}: {message}"))?
            }
            (None, "claude") => Source::ClaudeCache(match env("USAGE_CACHE") {
                Some(path) => PathBuf::from(path),
                None => env("HOME")
                    .map(PathBuf::from)
                    .ok_or("HOME is not set")?
                    .join(".claude/usage-cache.json"),
            }),
            (None, "codex") => match (&fetch, &defaults.reading) {
                (None, Some(reading)) => Source::CodexApp {
                    home: need_codex_home()?,
                    reading: reading.clone(),
                    since_ms: 0,
                },
                _ => Source::CodexSessions(need_codex_home()?.join("sessions")),
            },
            // A host without agy has no `agy usage` to read: its agy entries, dispatched to fleet
            // devices if any, are gated by their cooldown alone.
            (None, "agy") => match (&fetch, &defaults.reading) {
                (None, Some(reading)) if agy_installed(env) => Source::AgyUsage(reading.clone()),
                _ => Source::None,
            },
            (None, _) => Source::Unset,
        };
        built_in(agent, &source, &mut fetch, &format!("USAGE_FETCH_{agent}"))?;
        Ok(Self {
            agent: agent.to_owned(),
            account: None,
            source,
            fetch,
            refusal: None,
        })
    }

    /// The reading its built-in fetch keeps, beside which that fetch keeps its last failure.
    fn kept(&self) -> Option<&Path> {
        match (&self.fetch, &self.source) {
            (Some(Fetch::Claude), Source::Json(path))
            | (Some(Fetch::CodexApp), Source::CodexApp { reading: path, .. })
            | (Some(Fetch::Agy), Source::AgyUsage(path)) => Some(path),
            _ => None,
        }
    }

    /// An account's: `USAGE_SOURCE_<agent>_<account>` and `USAGE_FETCH_<agent>_<account>`, a `-` of
    /// the name read as `_`, and never the agent's own keys: two seats reading one file would count
    /// one account's usage twice, and the agent's fetch reads the default account's login. Without
    /// its own source codex reads `<folder>/sessions`, and claude `<folder>/usage-cache.json` when
    /// its own fetch writes it, else the built-in fetch's reading under the state directory
    /// ([`claude::reading_path`]): neither a tick, which runs with the folder, nor anything else
    /// that writes there can then feed the gate. A Claude cache that names its own path but no
    /// fetch of its own is refused, since nothing of this account's would write it.
    pub fn for_account(env: Lookup, account: Account) -> Result<Self, String> {
        let agent = account.agent.clone();
        let own = format!("{agent}_{}", crate::accounts::key_name(&account.name));
        // A codex account the default store holds runs on the default folder, and its sessions
        // land there.
        let home = account.store_dir().unwrap_or_else(|| account.dir.clone());
        let sessions = home.join("sessions");
        let since_ms = account.default_since_ms();
        let own_key = format!("USAGE_SOURCE_{own}");
        let fetch_key = format!("USAGE_FETCH_{own}");
        let mut refusal = None;
        let mut fetch = env(&fetch_key).map(|path| Fetch::Command(PathBuf::from(path)));
        let state = fetch_state(env)?;
        let defaults = Defaults {
            codex_home: Some(home.clone()),
            reading: state
                .as_ref()
                .map(|state| claude::reading_path(state, &account)),
            codex_since_ms: since_ms.unwrap_or_default(),
        };
        let source = match env(&own_key) {
            Some(text) => Source::parse(&text, &defaults)
                .map_err(|message| format!("{own_key}: {message}"))?,
            None if agent == "claude" && fetch.is_some() => {
                Source::ClaudeCache(account.dir.join("usage-cache.json"))
            }
            None if agent == "claude" => match (&state, claude::stores(env, &account.dir)) {
                (Some(state), Ok(_)) => {
                    fetch = Some(Fetch::Claude);
                    Source::Json(claude::reading_path(state, &account))
                }
                (None, _) => {
                    refusal = Some(format!(
                        "no usage fetch for this account: no state directory to keep the built-in fetch's reading in; set HARNESS_STATE or {fetch_key}"
                    ));
                    Source::Unset
                }
                (_, Err(why)) => {
                    refusal = Some(format!(
                        "no usage fetch for this account: {why}; set {fetch_key}"
                    ));
                    Source::Unset
                }
            },
            None => match (&fetch, defaults.reading, since_ms) {
                (None, Some(reading), _) => Source::CodexApp {
                    home,
                    reading,
                    since_ms: defaults.codex_since_ms,
                },
                (_, _, Some(since_ms)) => Source::CodexSince {
                    dir: sessions,
                    since_ms,
                    own: account.dir.join("sessions"),
                },
                (_, _, None) => Source::CodexSessions(sessions),
            },
        };
        built_in(&agent, &source, &mut fetch, &fetch_key)?;
        if matches!(
            source,
            Source::ClaudeCache(_) | Source::ClaudeCacheWeekly(_)
        ) && fetch.is_none()
        {
            refusal = Some(format!(
                "no usage fetch for this account: the built-in fetch writes only its own reading; set {fetch_key}"
            ));
        }
        Ok(Self {
            agent,
            account: Some(account),
            source,
            fetch,
            refusal,
        })
    }

    /// What the fetch command runs with for an account: its [`Account::sign_in_env`], which sets
    /// the agent's variable to its folder, `USAGE_CACHE` naming the account's own source file
    /// (unset when its source is no file) and `USAGE_CREDENTIALS_FILE` the `.credentials.json` of
    /// the folder its sign-in is kept under, when there is one. Nothing of the
    /// default account's reaches it: not its cache, its credentials file or its agent's credential
    /// variables.
    pub fn fetch_env(&self) -> (Vec<(String, String)>, Vec<&'static str>) {
        let Some(account) = &self.account else {
            return (Vec::new(), Vec::new());
        };
        let mut set = account.sign_in_env();
        let mut remove = crate::accounts::credentials().to_vec();
        match &self.source {
            Source::ClaudeCache(path) | Source::ClaudeCacheWeekly(path) | Source::Json(path) => {
                set.push(("USAGE_CACHE".to_owned(), path.display().to_string()));
            }
            _ => remove.push("USAGE_CACHE"),
        }
        // Set after the removals, so the folder's own file stands in for the default account's,
        // unless the default store holds the account's sign-in.
        let credentials = account
            .store_dir()
            .unwrap_or_else(|| account.dir.clone())
            .join(".credentials.json");
        if credentials.is_file() {
            set.push((
                "USAGE_CREDENTIALS_FILE".to_owned(),
                credentials.display().to_string(),
            ));
        }
        (set, remove)
    }
}

/// Sets the built-in fetch of a `codex-app` or `agy-usage` source, which no fetch command writes,
/// refusing one named beside it and such a source on another agent.
fn built_in(
    agent: &str,
    source: &Source,
    fetch: &mut Option<Fetch>,
    fetch_key: &str,
) -> Result<(), String> {
    let (owner, built_in) = match source {
        Source::CodexApp { .. } => ("codex", Fetch::CodexApp),
        Source::AgyUsage(_) => ("agy", Fetch::Agy),
        _ => return Ok(()),
    };
    let named = source.describe();
    if agent != owner {
        return Err(format!("{named} reads {owner}'s usage, not {agent}'s"));
    }
    if fetch.is_some() {
        return Err(format!(
            "{fetch_key}: {named} is refreshed by the built-in fetch alone; unset one"
        ));
    }
    *fetch = Some(built_in);
    Ok(())
}

/// Whether agy's CLI resolves here: `AGENT_BIN_agy` as a path, or its name on `PATH`.
pub fn agy_installed(env: Lookup) -> bool {
    let bin = crate::accounts::bin(env, "agy");
    if Path::new(&bin).components().count() > 1 {
        return executable(Path::new(&bin));
    }
    let names: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ""]
    } else {
        &[""]
    };
    env("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            names
                .iter()
                .any(|ext| executable(&dir.join(format!("{bin}{ext}"))))
        })
    })
}

/// The agent's CLI a built-in fetch runs: `AGENT_BIN_<agent>`, else its name on PATH. A unit test
/// that names none gets a stand-in that cannot run, so no test asks the owner's own account.
fn fetch_bin(env: Lookup, agent: &str) -> String {
    if cfg!(test) && env(&format!("AGENT_BIN_{agent}")).is_none() {
        return "/nonexistent/stand-in".to_owned();
    }
    crate::accounts::bin(env, agent)
}

/// A private, empty folder for an agent's CLI to run in, removed when dropped. Codex and agy read
/// the configuration, instructions and skills of the project around their working folder, found
/// up to its repository's root: a folder no repository holds gives them none, where the state
/// folder, often inside the harness's own checkout, would give its.
pub(super) struct BareDir(PathBuf);

impl BareDir {
    /// One under the OS's temporary folder, else under `fallback`, the harness's own folder of
    /// readings, whichever no repository holds.
    pub(super) fn new(fallback: &Path) -> Result<Self, String> {
        Self::in_first(&[std::env::temp_dir(), fallback.to_owned()])
    }

    fn in_first(bases: &[PathBuf]) -> Result<Self, String> {
        static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        // Checked as resolved, links and all, and made there, so the folder checked is the folder the
        // CLI runs in; a relative one would move with the working folder.
        let Some(base) = bases
            .iter()
            .filter(|base| base.is_absolute())
            .filter_map(|base| std::fs::canonicalize(base).ok())
            .find(|base| !base.ancestors().any(|dir| dir.join(".git").exists()))
        else {
            return Err(
                "both the temporary folder and the state folder lie inside a repository, or neither resolves, so the agent's CLI would read a project's settings: set TMPDIR to a folder outside one"
                    .to_owned(),
            );
        };
        sweep(&base);
        let path = base.join(format!(
            "{BARE_PREFIX}{}-{}-{}",
            std::process::id(),
            now_ms(),
            MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        #[cfg(unix)]
        let builder = {
            let mut builder = std::fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder
        };
        #[cfg(not(unix))]
        let builder = std::fs::DirBuilder::new();
        builder
            .create(&path)
            .map_err(|error| format!("no folder to run the agent's CLI in: {error}"))?;
        Ok(Self(path))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

const BARE_PREFIX: &str = "harness-usage-";
/// A folder of an earlier fetch this old is no running fetch's: none outlives its deadline.
const BARE_LEFT_AFTER: Duration = Duration::from_secs(600);

/// Removes the folders earlier fetches left in `base`: on Windows a folder something a CLI
/// started still holds open cannot be removed when its fetch ends, so the next one does it.
fn sweep(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.take(1000).flatten() {
        let left = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(BARE_PREFIX))
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > BARE_LEFT_AFTER));
        if left {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

impl Drop for BareDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `USAGE_FETCH_<agent>`; for claude, else `USAGE_FETCH`, else the usual fetch script.
fn agent_fetch(env: Lookup, agent: &str) -> Option<Fetch> {
    let path = match (env(&format!("USAGE_FETCH_{agent}")), agent) {
        (Some(path), _) => Some(PathBuf::from(path)),
        (None, "claude") => env("USAGE_FETCH").map(PathBuf::from).or_else(|| {
            env("HOME").map(|home| PathBuf::from(home).join(".claude/scripts/usage-fetch.sh"))
        }),
        (None, _) => None,
    };
    path.map(Fetch::Command)
}

/// How fresh an agent's reading is.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "detail")]
pub enum Freshness {
    Fresh,
    /// Past its age, but its source records every use and every window says when it resets.
    Holding,
    Stale,
    Unreadable(String),
    /// The source is `none`.
    Unmetered,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WindowCap {
    pub name: String,
    pub used_pct: f64,
    pub window_minutes: u64,
    pub resets_at: Option<Value>,
    pub long: bool,
    pub steps: Steps,
    pub cap: u32,
}

/// One agent's or account's windows and the ticks they allow.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AgentUsage {
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The account's last sign-in check, when it has been checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<SignIn>,
    pub source: String,
    pub reading: Freshness,
    pub taken_ms: Option<u64>,
    pub windows: Vec<WindowCap>,
    pub cap: u32,
    /// Its live ticks, which [`pool`] counts; 0 elsewhere.
    pub running: u32,
    /// The host's share of a seat other hosts use too (`SEAT_SHARE_<seat>`), which `cap` is
    /// floored to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share: Option<String>,
    /// The most ticks the host's projects run on it together (`SEAT_CAP_<seat>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat_cap: Option<u32>,
}

impl AgentUsage {
    pub fn key(&self) -> String {
        key_of(&self.agent, self.account.as_deref())
    }

    fn signed_out(&self) -> bool {
        self.sign_in
            .as_ref()
            .is_some_and(|sign_in| sign_in.state == SignState::SignedOut)
    }
}

/// The steps of window `name`: `USAGE_STEPS_<agent>_<name>`, else by its length. The agent is part
/// of the name because two agents' windows may share one.
fn steps_of(
    env: Lookup,
    settings: &Settings,
    agent: &str,
    window: &Window,
) -> Result<Steps, String> {
    let key = format!("USAGE_STEPS_{agent}_{}", window.name);
    match env(&key) {
        Some(text) => Steps::parse(&key, &text),
        None if window.window_minutes >= LONG_WINDOW_MINUTES => Ok(settings.steps_long),
        None => Ok(settings.steps_short),
    }
}

/// Weighs `reading` (or why there is none) at `now_ms`. A window whose reset time has passed reads
/// as empty. A reading older than `USAGE_MAX_AGE` is stale and allows nothing, unless it holds until
/// its windows reset and every window says when that is: then it allows one tick. Use elsewhere on
/// the account may have moved it, so it never sizes the pool, but that tick's own run writes a fresh
/// reading, so the agent is never locked out.
pub fn assess(
    env: Lookup,
    settings: &Settings,
    source: &AgentSource,
    reading: Result<Reading, String>,
    now_ms: u64,
) -> Result<AgentUsage, String> {
    let mut usage = AgentUsage {
        agent: source.agent.clone(),
        account: source.account.as_ref().map(|account| account.name.clone()),
        sign_in: None,
        source: source.source.describe(),
        reading: Freshness::Unmetered,
        taken_ms: None,
        windows: Vec::new(),
        cap: settings.width,
        running: 0,
        share: None,
        seat_cap: None,
    };
    if source.source == Source::None {
        return Ok(usage);
    }
    usage.cap = 0;
    let reading = match reading {
        Ok(reading) => reading,
        Err(message) => {
            usage.reading = Freshness::Unreadable(message);
            return Ok(usage);
        }
    };
    usage.taken_ms = Some(reading.taken_ms);
    // A source that names no window says nothing about how full the agent is.
    if reading.windows.is_empty() {
        usage.reading = Freshness::Unreadable("the reading names no window".to_owned());
        return Ok(usage);
    }
    if reading.taken_ms > now_ms.saturating_add(FUTURE_SLACK_MS) {
        usage.reading = Freshness::Unreadable(format!(
            "dated {} s ahead of this host's clock",
            (reading.taken_ms - now_ms) / 1000
        ));
        return Ok(usage);
    }
    let age_s = now_ms.saturating_sub(reading.taken_ms) / 1000;
    let fresh = age_s <= settings.max_age_s;
    // A limit flagged with no reset known lifts once its reading is old, as a stale reading's
    // one tick checks it again: kept, it would hold the seat at nothing for good.
    let lifted =
        |w: &Window| !fresh && w.name == sources::LIMIT_WINDOW && w.resets_at_s().is_none();
    let holding = !fresh
        && reading.holds_until_reset
        && reading
            .windows
            .iter()
            .all(|w| w.resets_at_s().is_some() || lifted(w));
    let now_s = now_ms / 1000;
    for window in reading.windows {
        let steps = steps_of(env, settings, &source.agent, &window)?;
        let long = window.window_minutes >= LONG_WINDOW_MINUTES;
        let used_pct = if window.resets_at_s().is_some_and(|at| at <= now_s) || lifted(&window) {
            0.0
        } else {
            window.used_pct
        };
        usage.windows.push(WindowCap {
            cap: window_cap(used_pct, steps, settings.width, settings.ceiling),
            name: window.name,
            used_pct,
            window_minutes: window.window_minutes,
            resets_at: window.resets_at,
            long,
            steps,
        });
    }
    let cap = usage
        .windows
        .iter()
        .map(|w| w.cap)
        .min()
        .unwrap_or(settings.width);
    if fresh {
        usage.reading = Freshness::Fresh;
        usage.cap = cap;
    } else if holding {
        usage.reading = Freshness::Holding;
        usage.cap = cap.min(1);
    } else {
        usage.reading = Freshness::Stale;
    }
    Ok(usage)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Reads the agent's source, refreshing it first through its fetch when the reading is missing or
/// older than `USAGE_REFRESH_AFTER`, so most calls start nothing. With no reading after the
/// built-in fetch failed, its reason is the error. Inside a tick (`HARNESS_TICK` set) the built-in
/// fetch never runs: the tick runs the agent's own code with the account's folder, and the check
/// it makes reads the reading the launcher keeps, never the account's token.
fn read_refreshed(
    env: Lookup,
    settings: &Settings,
    source: &AgentSource,
) -> Result<Reading, String> {
    let reading = sources::read(&source.source);
    let fetched = match due(env, settings, source, &reading) {
        None => return reading,
        Some(job) => job.and_then(|job| job.run(Instant::now() + FETCH_TIMEOUT)),
    };
    match (sources::read(&source.source), fetched) {
        (Err(_), Err(why)) => Err(format!("the usage fetch failed: {why}")),
        (reading, _) => reading,
    }
}

/// The fetch `reading` is due, or why it cannot be made: none while the reading is younger than
/// `USAGE_REFRESH_AFTER`, inside a tick for a built-in fetch, while one backs off, or without a
/// fetch to run.
fn due(
    env: Lookup,
    settings: &Settings,
    source: &AgentSource,
    reading: &Result<Reading, String>,
) -> Option<Result<Job, String>> {
    let now = now_ms();
    let old = reading.as_ref().map_or(true, |reading| {
        reading.taken_ms > now || (now - reading.taken_ms) / 1000 >= settings.refresh_after_s
    });
    let in_tick = env("HARNESS_TICK").is_some() && source.kept().is_some();
    if !old || in_tick || backing_off(settings, source, now) {
        return None;
    }
    Job::of(env, source).transpose()
}

/// Whether the built-in fetch of `source` failed less than `USAGE_REFRESH_AFTER` ago, and waits
/// that long before it tries again: a fetch that fails each firing would ask the API, and run the
/// renewal or start the agent's CLI, every couple of minutes for nothing.
fn backing_off(settings: &Settings, source: &AgentSource, now: u64) -> bool {
    source.kept().is_some_and(|reading| {
        claude::last_failure(reading).is_some_and(|failure| {
            failure.at_ms <= now && (now - failure.at_ms) / 1000 < settings.refresh_after_s
        })
    })
}

/// The built-in fetch's last failure as the reason an account has no fresh reading, when it
/// failed after the reading it has was taken: the reason says more than a missing or stale file.
/// A reading that holds until its windows reset keeps its one tick past `USAGE_MAX_AGE` whatever
/// failed since: that tick's own run writes the rollout a fetch could not, where taking it would
/// leave the seat no tick, so no rollout, for as long as the app server fails.
fn fetch_failure(source: &AgentSource, usage: &AgentUsage) -> Option<String> {
    let reading = source.kept()?;
    if matches!(usage.reading, Freshness::Fresh | Freshness::Holding) {
        return None;
    }
    let failure = claude::last_failure(reading)?;
    usage
        .taken_ms
        .is_none_or(|taken| failure.at_ms > taken)
        .then(|| format!("the usage fetch failed: {}", failure.reason))
}

/// A fetch to run, with what it needs taken from the settings, so it can run on a thread.
enum Job {
    Command(PathBuf, AgentSource),
    Claude(claude::Fetcher),
    Codex(codex::Fetcher),
    Agy(agy::Fetcher),
}

impl Job {
    /// The fetch of `source`, if it has one to run: a fetch command that is no executable has not.
    fn of(env: Lookup, source: &AgentSource) -> Result<Option<Self>, String> {
        match (&source.fetch, &source.account, &source.source) {
            (Some(Fetch::Command(fetch)), _, _) if executable(fetch) => {
                Ok(Some(Self::Command(fetch.clone(), source.clone())))
            }
            (Some(Fetch::Claude), Some(account), Source::Json(reading)) => {
                claude::Fetcher::new(env, account, reading)
                    .map(|fetcher| Some(Self::Claude(fetcher)))
            }
            (Some(Fetch::Claude), _, _) => {
                Err("the built-in fetch writes only a Claude account's own reading".to_owned())
            }
            (Some(Fetch::CodexApp), account, Source::CodexApp { home, reading, .. }) => Ok(Some(
                Self::Codex(codex::Fetcher::new(env, home, reading, account.as_ref())),
            )),
            (Some(Fetch::Agy), _, Source::AgyUsage(reading)) => {
                Ok(Some(Self::Agy(agy::Fetcher::new(env, reading))))
            }
            _ => Ok(None),
        }
    }

    /// The same job, leaving an expired Claude token to the launcher's fetch
    /// ([`claude::Fetcher::without_renewal`]).
    fn without_renewal(self) -> Self {
        match self {
            Self::Claude(fetcher) => Self::Claude(fetcher.without_renewal()),
            other => other,
        }
    }

    /// Runs it, stopping it at `deadline`. A fetch command's failure shows only as the reading it
    /// failed to refresh.
    fn run(&self, deadline: Instant) -> Result<claude::Fetched, String> {
        match self {
            Self::Command(fetch, source) => {
                run_fetch(fetch, source, deadline);
                Ok(claude::Fetched::Written)
            }
            Self::Claude(fetcher) => fetcher.run(deadline),
            Self::Codex(fetcher) => fetcher.run(deadline),
            Self::Agy(fetcher) => fetcher.run(deadline),
        }
    }
}

/// Refreshes, all at once, the reading of each seat of `seats` (as `(agent, account)`) that has
/// none, or one past `USAGE_MAX_AGE` or dated ahead of this host's clock, as `harness accounts`,
/// `khemoo accounts` and the dashboard's collector list them: a reading merely past
/// `USAGE_REFRESH_AFTER` is the launcher's to refresh, and a listing waits at most
/// [`LISTING_DEADLINE`] in all, so it renews no expired Claude token either.
pub fn refresh_unread(env: Lookup, seats: &[(String, Option<String>)]) -> Result<(), String> {
    refresh_unread_by(env, seats, Instant::now() + LISTING_DEADLINE)
}

fn refresh_unread_by(
    env: Lookup,
    seats: &[(String, Option<String>)],
    deadline: Instant,
) -> Result<(), String> {
    let settings = Settings::from_env(env)?;
    let now = now_ms();
    let jobs: Vec<Job> = seats
        .iter()
        .filter_map(|(agent, name)| {
            let source = match name {
                Some(name) => {
                    AgentSource::for_account(env, Account::resolve(env, agent, name).ok()?).ok()?
                }
                None => AgentSource::from_env(env, agent).ok()?,
            };
            // agy's one reading taken before `khemoo accounts use` moved another sign-in into its
            // store is the previous account's.
            let moved_ms = match (agent.as_str(), name) {
                ("agy", None) => crate::accounts::agy_since_ms(env),
                _ => None,
            };
            let unread = sources::read(&source.source).map_or(true, |reading| {
                reading.taken_ms > now
                    || (now - reading.taken_ms) / 1000 > settings.max_age_s
                    || moved_ms.is_some_and(|moved| reading.taken_ms < moved)
            });
            if !unread || source.refusal.is_some() || backing_off(&settings, &source, now) {
                return None;
            }
            Job::of(env, &source)
                .ok()
                .flatten()
                .map(Job::without_renewal)
        })
        .collect();
    std::thread::scope(|scope| {
        for job in &jobs {
            scope.spawn(move || job.run(deadline));
        }
    });
    Ok(())
}

/// `harness usage fetch claude@<name>`: the account's built-in fetch, run now.
fn fetch_command(env: Lookup, key: &str) -> Result<ExitCode, String> {
    let (agent, name) = match split_key(key)? {
        (agent, Some(name)) if agent == "claude" => (agent, name),
        _ => return Err(format!("'{key}' is no Claude account: write claude@<name>")),
    };
    let source = AgentSource::for_account(env, Account::resolve(env, &agent, &name)?)?;
    if let Some(why) = &source.refusal {
        return Err(format!("{key}: {why}"));
    }
    if let Some(Fetch::Command(path)) = &source.fetch {
        return Err(format!(
            "{key} has a fetch of its own, {}: the built-in one does not run for it",
            path.display()
        ));
    }
    let fetched = match Job::of(env, &source)? {
        Some(job @ Job::Claude(_)) => job.run(Instant::now() + FETCH_TIMEOUT),
        _ => Err("it has no built-in fetch".to_owned()),
    };
    match fetched {
        Ok(claude::Fetched::Written) => Ok(ExitCode::SUCCESS),
        Ok(claude::Fetched::Busy) => {
            eprintln!("{key}: another fetch of it is under way");
            Ok(ExitCode::from(1))
        }
        Ok(claude::Fetched::Expired) => {
            eprintln!(
                "{key}: the sign-in has expired, and inside a tick (HARNESS_TICK set) no fetch renews it: the launcher's does"
            );
            Ok(ExitCode::from(1))
        }
        Err(why) => {
            eprintln!("{key}: {why}");
            Ok(ExitCode::from(1))
        }
    }
}

fn executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| crate::os::executable(&meta))
}

/// Runs the fetch command with no input or output, killing it at `deadline`. Its failure shows as
/// the reading it failed to refresh.
fn run_fetch(fetch: &Path, source: &AgentSource, deadline: Instant) {
    let (set, remove) = source.fetch_env();
    let mut command = Command::new(fetch);
    for name in remove {
        command.env_remove(name);
    }
    let Ok(mut child) = command
        .envs(set)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// One agent's or account's windows now, refreshed first through its fetch command when `refresh`
/// is set. An account whose folder is refused allows nothing, and neither does one its last check
/// found signed out. The host's share and cap of the seat bound its cap, and a seat other hosts
/// share reads as stale sooner (`crate::host`).
pub fn agent_usage(
    env: Lookup,
    settings: &Settings,
    agent: &str,
    account: Option<&str>,
    refresh: bool,
) -> Result<AgentUsage, String> {
    let limits = crate::host::seat_limits(env, agent, account)?;
    let shared;
    let settings = match limits.max_age_s {
        Some(age) => {
            shared = Settings {
                max_age_s: settings.max_age_s.min(age),
                ..settings.clone()
            };
            &shared
        }
        None => settings,
    };
    let mut usage = seat_usage(env, settings, agent, account, refresh)?;
    usage.cap = limits.bound(usage.cap);
    usage.share = limits.share.map(|share| share.to_string());
    usage.seat_cap = limits.cap;
    Ok(usage)
}

fn seat_usage(
    env: Lookup,
    settings: &Settings,
    agent: &str,
    account: Option<&str>,
    refresh: bool,
) -> Result<AgentUsage, String> {
    let source = match account {
        None => AgentSource::from_env(env, agent)?,
        Some(name) => match Account::resolve(env, agent, name) {
            Ok(account) => AgentSource::for_account(env, account)?,
            Err(message) => {
                let source = AgentSource {
                    agent: agent.to_owned(),
                    account: None,
                    source: Source::Unset,
                    fetch: None,
                    refusal: None,
                };
                let mut usage = assess(env, settings, &source, Err(message), now_ms())?;
                usage.account = Some(name.to_owned());
                return Ok(usage);
            }
        },
    };
    let reading = if let Some(why) = &source.refusal {
        Err(why.clone())
    } else {
        match &source.source {
            Source::None => Err(String::new()),
            Source::Unset => Err(format!(
                "USAGE_SOURCE_{agent} is not set: name its source, or none"
            )),
            _ if refresh => read_refreshed(env, settings, &source),
            _ => sources::read(&source.source),
        }
    };
    let mut usage = assess(env, settings, &source, reading, now_ms())?;
    if let Some(why) = fetch_failure(&source, &usage) {
        usage.reading = Freshness::Unreadable(why);
        usage.cap = 0;
    }
    if let (Some(account), Some(state)) = (&source.account, state_dir(env)) {
        usage.sign_in = crate::accounts::cached(&state, &account.key());
        if usage.signed_out() {
            usage.cap = 0;
        }
    }
    Ok(usage)
}

/// The distinct agents and accounts of the entries, in order of first appearance.
fn seats_of<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Vec<(String, Option<String>)> {
    let mut seats: Vec<(String, Option<String>)> = Vec::new();
    for entry in entries {
        let seat = (entry.agent.clone(), entry.account.clone());
        if !seats.contains(&seat) {
            seats.push(seat);
        }
    }
    seats
}

/// Every agent and account of the model list and the lane, with its windows, its live ticks and the
/// ticks its caps allow.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Pool {
    pub width: u32,
    /// The agents' caps summed, at most the width: how many ticks may run at once.
    pub pool_cap: u32,
    /// How many more may start now: each agent's cap less its live ticks, summed, at most the
    /// width. Another agent's ticks past its own cap take none of it.
    pub room: u32,
    pub agents: Vec<AgentUsage>,
    /// The agents and accounts, `agent` or `agent@account`, each of whose entries cools down on its
    /// usage limit.
    pub cooling: Vec<String>,
}

/// The pool as the settings in `env` read now, without refreshing any reading. An agent each of
/// whose entries cools down adds nothing to the pool: no runner could pick it.
pub fn pool(env: Lookup) -> Result<Pool, String> {
    let settings = Settings::from_env(env)?;
    let (entries, lane) = model_entries(env)?;
    let entries: Vec<Entry> = entries.into_iter().chain(lane).collect();
    shared_sources(env, entries.iter().chain(supervisor_seat(env)?.iter()))?;
    let cooldown = Duration::from_secs(number(env, "MODEL_COOLDOWN_S", 1800)?);
    let states = state_dir(env)
        .map(|state| crate::host::states(env, &state))
        .transpose()?;
    let running = match &states {
        Some(states) => running_by_key(states)?,
        None => HashMap::new(),
    };
    let agents = seats_of(&entries)
        .iter()
        .map(|(agent, account)| {
            let mut usage = agent_usage(env, &settings, agent, account.as_deref(), false)?;
            usage.running = running.get(&usage.key()).copied().unwrap_or(0);
            Ok(usage)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let cooling: Vec<String> = agents
        .iter()
        .map(AgentUsage::key)
        .filter(|key| {
            states.as_ref().is_some_and(|states| {
                entries
                    .iter()
                    .filter(|entry| &entry.key() == key)
                    .all(|entry| cooling_in(states, entry, cooldown))
            })
        })
        .collect();
    let can_run = || {
        agents
            .iter()
            .filter(|usage| !cooling.contains(&usage.key()))
    };
    Ok(Pool {
        width: settings.width,
        pool_cap: pool_cap(settings.width, can_run().map(|usage| usage.cap)),
        room: room(
            settings.width,
            can_run().map(|usage| (usage.cap, usage.running)),
        ),
        agents,
        cooling,
    })
}

/// How many live ticks of each agent and account the state directories record: the host's
/// (`crate::host::states`), so projects sharing a seat count each other's.
fn running_by_key(states: &[PathBuf]) -> Result<HashMap<String, u32>, String> {
    let mut running: HashMap<String, u32> = HashMap::new();
    for state in states {
        for tick in crate::ticks::scan(&state.to_string_lossy())
            .map_err(|error| format!("cannot count the running ticks: {error}"))?
        {
            *running.entry(tick.key()).or_default() += 1;
        }
    }
    Ok(running)
}

/// Where the built-in fetch keeps each account's reading, its failure and its lock: under a projects
/// folder the host's own state (`<HARNESS_PROJECTS_DIR>/state`), which every project's launcher,
/// tick and dashboard and the owner's commands resolve alike, so an account several projects run
/// on is fetched and renewed once; else the instance's state.
fn fetch_state(env: Lookup) -> Result<Option<PathBuf>, String> {
    Ok(match crate::host::projects_dir(env)? {
        Some(dir) => Some(dir.join(crate::host::HOST_STATE)),
        None => state_dir(env),
    })
}

/// `HARNESS_STATE`, else the checkout's `state/` (a project's own, under a projects folder).
pub fn state_dir(env: Lookup) -> Option<PathBuf> {
    env("HARNESS_STATE")
        .map(PathBuf::from)
        .or_else(|| harness_home().map(|home| crate::config::default_state(&home, env)))
}

/// Each seat's fetch due runs at once with the others', by one deadline. Also runs the fetch
/// command of the supervisor's account with `SUPERVISOR=1`, and checks again
/// each account of the lists and the supervisor's whose sign-in check is old, printing a line for
/// each signed out, or signed in again, since the launcher last logged it, and for each whose reading
/// is refused: the launcher logs them.
fn refresh(env: Lookup) -> Result<ExitCode, String> {
    let settings = Settings::from_env(env)?;
    let (entries, lane) = model_entries(env)?;
    let supervisor = supervisor_seat(env)?;
    let all: Vec<&Entry> = entries
        .iter()
        .chain(lane.iter())
        .chain(supervisor.iter())
        .collect();
    shared_sources(env, all.iter().copied())?;
    let mut accounts = Vec::new();
    let mut refusals = Vec::new();
    let mut jobs = Vec::new();
    for (agent, account) in seats_of(all) {
        let source = match account {
            None => AgentSource::from_env(env, &agent)?,
            Some(name) => match Account::resolve(env, &agent, &name) {
                Ok(account) => {
                    accounts.push(account.clone());
                    AgentSource::for_account(env, account)?
                }
                Err(_) => continue,
            },
        };
        if let Some(account) = &source.account {
            refusals.push((account.key(), source.refusal.clone()));
        }
        if source.refusal.is_none() && !matches!(source.source, Source::None | Source::Unset) {
            let reading = sources::read(&source.source);
            if let Some(Ok(job)) = due(env, &settings, &source, &reading) {
                jobs.push(job);
            }
        }
    }
    // All at once, by one deadline: one after another, a few slow CLIs would hold the launcher
    // past its next firing.
    let deadline = Instant::now() + FETCH_TIMEOUT;
    std::thread::scope(|scope| {
        for job in &jobs {
            scope.spawn(move || job.run(deadline));
        }
    });
    let Some(state) = state_dir(env) else {
        return Ok(ExitCode::SUCCESS);
    };
    if accounts.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    // Another process holding the lock is checking and logging these itself.
    let Some(lock) = crate::accounts::lock(&state) else {
        return Ok(ExitCode::SUCCESS);
    };
    for (key, refusal) in refusals {
        if crate::accounts::first_time(&lock, &state, &key, "refused", refusal.is_some()) {
            println!(
                "{key}: {}; none of its ticks start",
                refusal.unwrap_or_default()
            );
        }
    }
    for line in crate::accounts::refresh(&lock, env, &state, &accounts, now_ms() / 1000, true) {
        println!("{line}");
    }
    Ok(ExitCode::SUCCESS)
}

/// The supervisor's entry with `SUPERVISOR=1`, as `bin/tick.sh` passes it while it runs on an
/// account: from the configured list, which the model list a directive narrows may leave it out of.
fn supervisor_seat(env: Lookup) -> Result<Option<Entry>, String> {
    match env("SUPERVISOR_MODEL") {
        Some(text) if env("SUPERVISOR").as_deref() == Some("1") => {
            let agent = env("TICK_AGENT").unwrap_or_else(|| "claude".to_owned());
            Entry::parse(text.trim(), &agent)
                .map(Some)
                .map_err(|message| format!("SUPERVISOR_MODEL: {message}"))
        }
        _ => Ok(None),
    }
}

/// Refuses two seats, one of them on an account, whose sources name one file or directory: the
/// pool would count one account's usage twice, once under each.
fn shared_sources<'a>(
    env: Lookup,
    entries: impl IntoIterator<Item = &'a Entry>,
) -> Result<(), String> {
    let mut seen: Vec<(PathBuf, String, bool)> = Vec::new();
    for (agent, account) in seats_of(entries) {
        let source = match &account {
            None => AgentSource::from_env(env, &agent)?,
            Some(name) => match Account::resolve(env, &agent, name) {
                Ok(account) => AgentSource::for_account(env, account)?,
                Err(_) => continue,
            },
        };
        let path = match &source.source {
            Source::Json(path)
            | Source::ClaudeCache(path)
            | Source::ClaudeCacheWeekly(path)
            | Source::CodexSessions(path)
            | Source::CodexSince { dir: path, .. }
            | Source::AgyUsage(path) => path.clone(),
            Source::CodexApp { home, .. } => home.join("sessions"),
            Source::None | Source::Unset => continue,
        };
        let path = path.canonicalize().unwrap_or(path);
        let key = key_of(&agent, account.as_deref());
        if let Some((_, other, other_account)) = seen.iter().find(|(seen, _, _)| *seen == path)
            && (account.is_some() || *other_account)
        {
            return Err(format!(
                "{other} and {key} both read their usage from {}: give each account a source of its own",
                path.display()
            ));
        }
        seen.push((path, key, account.is_some()));
    }
    Ok(())
}

fn report(env: Lookup, json: bool) -> Result<ExitCode, String> {
    let report = pool(env)?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&report).map_err(|error| error.to_string())?
        );
        return Ok(ExitCode::SUCCESS);
    }
    for agent in &report.agents {
        let state = match &agent.reading {
            Freshness::Fresh => String::new(),
            Freshness::Holding => ": the reading is old, so one tick refreshes it".to_owned(),
            Freshness::Stale => ": the reading is stale".to_owned(),
            Freshness::Unreadable(message) if message == sources::NO_READING_YET => {
                ": no reading yet".to_owned()
            }
            Freshness::Unreadable(message) => format!(": no reading ({message})"),
            Freshness::Unmetered => ": no windows".to_owned(),
        };
        let cooling = if report.cooling.contains(&agent.key()) {
            ", every entry cooling down"
        } else {
            ""
        };
        let signed_out = if agent.signed_out() {
            ", signed out"
        } else {
            ""
        };
        let share = agent
            .share
            .as_ref()
            .map_or_else(String::new, |share| format!(", host share {share}"));
        let seat_cap = agent
            .seat_cap
            .map_or_else(String::new, |cap| format!(", host cap {cap}"));
        println!(
            "{}: cap {} of {}, {} running{cooling}{signed_out}{share}{seat_cap}, {}{state}",
            agent.key(),
            agent.cap,
            report.width,
            agent.running,
            agent.source
        );
        for window in &agent.windows {
            let [half, one, none] = window.steps.0;
            println!(
                "  {} {}% of {} min, steps {half} {one} {none}: {}",
                window.name, window.used_pct, window.window_minutes, window.cap
            );
        }
    }
    println!(
        "pool: {} of {}, room for {} more",
        report.pool_cap, report.width, report.room
    );
    let keys: Vec<String> = std::env::vars().map(|(key, _)| key).collect();
    for line in unmatched_steps(&keys, &report.agents) {
        println!("{line}");
    }
    Ok(ExitCode::SUCCESS)
}

/// A warning for each `USAGE_STEPS_<agent>_<window>` of `keys` naming a window none of the agent's
/// seats reads, where one of them has a reading to tell by: such a key steps nothing, as an old
/// `USAGE_STEPS_codex_primary` once codex-app names its windows by their length.
fn unmatched_steps(keys: &[String], agents: &[AgentUsage]) -> Vec<String> {
    let mut lines = Vec::new();
    for key in keys {
        let Some(rest) = key.strip_prefix("USAGE_STEPS_") else {
            continue;
        };
        if rest == "SHORT" || rest == "LONG" {
            continue;
        }
        let read = |agent: &str| {
            agents
                .iter()
                .filter(|usage| usage.agent == agent)
                .flat_map(|usage| usage.windows.iter().map(|window| window.name.as_str()))
                .collect::<Vec<_>>()
        };
        let matched = agents.iter().any(|usage| {
            rest.strip_prefix(usage.agent.as_str())
                .and_then(|window| window.strip_prefix('_'))
                .is_some_and(|window| read(&usage.agent).contains(&window))
        });
        let mut owners: Vec<&str> = agents
            .iter()
            .map(|usage| usage.agent.as_str())
            .filter(|agent| rest.starts_with(&format!("{agent}_")) && !read(agent).is_empty())
            .collect();
        owners.dedup();
        if let (false, Some(agent)) = (matched, owners.first()) {
            let mut windows = read(agent);
            windows.sort_unstable();
            windows.dedup();
            lines.push(format!(
                "warning: {key} steps no window {agent} reads ({}): rename or remove it",
                windows.join(", ")
            ));
        }
    }
    lines
}

/// What `check` decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Go,
    Stop,
    Unknown,
}

/// Whether a running tick of this agent may start more work: every window under its stand-down
/// point, `USAGE_TICK_STOP_PCT` for a short one and `USAGE_TICK_STOP_LONG_PCT` for a long one.
pub fn verdict(settings: &Settings, usage: &AgentUsage) -> Verdict {
    match usage.reading {
        Freshness::Unmetered => Verdict::Go,
        Freshness::Stale | Freshness::Unreadable(_) => Verdict::Unknown,
        Freshness::Fresh | Freshness::Holding => {
            let over = usage.windows.iter().any(|w| {
                let stop = if w.long {
                    settings.stop_long
                } else {
                    settings.stop_short
                };
                w.used_pct >= stop || w.used_pct >= settings.ceiling
            });
            if over { Verdict::Stop } else { Verdict::Go }
        }
    }
}

fn check(env: Lookup, key: &str) -> Result<ExitCode, String> {
    if !key.contains('@') && !valid_agent(key) {
        return Err(format!("--agent: '{key}' is not 1 to 32 of a-z, 0-9 and _"));
    }
    let (agent, account) = split_key(key).map_err(|message| format!("--agent: {message}"))?;
    let settings = Settings::from_env(env)?;
    let usage = agent_usage(env, &settings, &agent, account.as_deref(), true)?;
    let windows: Vec<String> = usage
        .windows
        .iter()
        .map(|w| format!("{}={}%", w.name, w.used_pct))
        .collect();
    let stops = format!(
        "stop={}% long_stop={}% ceiling={}%",
        settings.stop_short, settings.stop_long, settings.ceiling
    );
    let verdict = verdict(&settings, &usage);
    let head = if windows.is_empty() {
        format!("{key}: no windows")
    } else {
        format!("{key}: {}", windows.join(" "))
    };
    match verdict {
        Verdict::Go => println!("{head} {stops}: go on"),
        Verdict::Stop => println!("{head} {stops}: start nothing, pause and end"),
        Verdict::Unknown => {
            let why = match &usage.reading {
                Freshness::Unreadable(message) => message.clone(),
                _ => "the reading is stale".to_owned(),
            };
            println!(
                "usage unknown: no fresh reading for {key} from {} ({why}); start nothing",
                usage.source
            );
        }
    }
    Ok(ExitCode::from(match verdict {
        Verdict::Go => 0,
        Verdict::Stop => 1,
        Verdict::Unknown => 2,
    }))
}

/// One entry weighed for the next tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub entry: Entry,
    pub cooling: bool,
    pub cap: u32,
    pub running: u32,
}

/// The first candidate not tried and not cooling down whose agent (or account) may run one more
/// tick: under its cap, or, for a landing tick, which may start past the width, with a cap above 0.
pub fn pick<'a>(candidates: &'a [Candidate], tried: &[Entry], landing: bool) -> Option<&'a Entry> {
    candidates
        .iter()
        .find(|c| {
            !c.cooling
                && !tried.contains(&c.entry)
                && if landing {
                    c.cap > 0
                } else {
                    c.running < c.cap
                }
        })
        .map(|c| &c.entry)
}

/// Whether `entry` hit its usage limit less than `MODEL_COOLDOWN_S` ago: the runner touches
/// `<state>/model-cooldown/<entry>` when it does, `<agent>:<model>` or `<agent>@<account>:<model>`.
pub fn cooling(state: &Path, entry: &Entry, cooldown: Duration) -> bool {
    std::fs::metadata(state.join("model-cooldown").join(entry.to_string()))
        .and_then(|meta| meta.modified())
        .is_ok_and(|at| at.elapsed().unwrap_or_default() < cooldown)
}

/// Whether `entry` cools down in any of `states`: a usage limit one project of the host found is
/// the host's, so no other spends a start finding it again.
fn cooling_in(states: &[PathBuf], entry: &Entry, cooldown: Duration) -> bool {
    states.iter().any(|state| cooling(state, entry, cooldown))
}

struct PickArgs<'a> {
    agent: Option<&'a str>,
    tried: &'a str,
    landing: bool,
    entry: Option<&'a str>,
}

fn pick_command(env: Lookup, args: &PickArgs) -> Result<ExitCode, String> {
    let settings = Settings::from_env(env)?;
    let (entries, lane) = model_entries(env)?;
    let supervisor = supervisor_seat(env)?;
    shared_sources(
        env,
        entries.iter().chain(lane.iter()).chain(supervisor.iter()),
    )?;
    let default_agent = env("TICK_AGENT").unwrap_or_else(|| "claude".to_owned());
    let mut entries = match args.entry {
        Some(text) => vec![Entry::parse(text, &default_agent)?],
        None => entries,
    };
    if let Some(key) = args.agent {
        entries.retain(|entry| entry.key() == key);
    }
    let tried =
        Entry::list(args.tried, &default_agent).map_err(|message| format!("--tried: {message}"))?;
    let state = state_dir(env).ok_or("no state directory: set HARNESS_STATE")?;
    let states = crate::host::states(env, &state)?;
    let cooldown = Duration::from_secs(number(env, "MODEL_COOLDOWN_S", 1800)?);
    let running = running_by_key(&states)?;
    let mut caps = BTreeMap::new();
    for (agent, account) in seats_of(&entries) {
        caps.insert(
            key_of(&agent, account.as_deref()),
            agent_usage(env, &settings, &agent, account.as_deref(), false)?.cap,
        );
    }
    let candidates: Vec<Candidate> = entries
        .into_iter()
        .map(|entry| Candidate {
            cooling: cooling_in(&states, &entry, cooldown),
            cap: caps.get(&entry.key()).copied().unwrap_or(0),
            running: running.get(&entry.key()).copied().unwrap_or(0),
            entry,
        })
        .collect();
    Ok(match pick(&candidates, &tried, args.landing) {
        Some(entry) => {
            println!("{entry}");
            ExitCode::SUCCESS
        }
        None => ExitCode::from(1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn settings(pairs: &[(&str, &str)]) -> Settings {
        Settings::from_env(&env_of(pairs)).unwrap()
    }

    fn reading(windows: &[(&str, f64, u64)], taken_ms: u64) -> Reading {
        Reading {
            taken_ms,
            windows: windows
                .iter()
                .map(|(name, used_pct, window_minutes)| Window {
                    name: (*name).to_owned(),
                    used_pct: *used_pct,
                    window_minutes: *window_minutes,
                    resets_at: None,
                })
                .collect(),
            holds_until_reset: false,
        }
    }

    const NOW_MS: u64 = 1_800_000_000_000;

    fn json_source(agent: &str) -> AgentSource {
        AgentSource {
            agent: agent.to_owned(),
            account: None,
            source: Source::Json("/u.json".into()),
            fetch: None,
            refusal: None,
        }
    }

    fn cap_of(env: &[(&str, &str)], windows: &[(&str, f64, u64)]) -> u32 {
        let lookup = env_of(env);
        let s = Settings::from_env(&lookup).unwrap();
        assess(
            &lookup,
            &s,
            &json_source("claude"),
            Ok(reading(windows, NOW_MS)),
            NOW_MS,
        )
        .unwrap()
        .cap
    }

    #[test]
    fn the_defaults_match_the_documented_ones() {
        let s = settings(&[]);
        assert_eq!(s.width, 8);
        assert!((s.ceiling - 90.0).abs() < f64::EPSILON);
        assert!((s.stop_short - 88.0).abs() < f64::EPSILON);
        assert!((s.stop_long - 88.0).abs() < f64::EPSILON);
        assert_eq!(s.steps_short, Steps([60, 70, 80]));
        assert_eq!(s.steps_long, Steps([80, 85, 88]));
        assert_eq!(settings(&[("MAX_SLOTS", "4")]).width, 4);
        assert_eq!(
            settings(&[("MAX_SLOTS", "4"), ("TICK_WIDTH", "3")]).width,
            3
        );
        let own = settings(&[("USAGE_TICK_STOP_PCT", "80")]);
        assert!((own.stop_long - 80.0).abs() < f64::EPSILON);
    }

    #[test]
    fn bad_settings_are_refused_by_name() {
        for (key, value) in [
            ("USAGE_STEPS_SHORT", "60 70"),
            ("USAGE_STEPS_SHORT", "70 60 80"),
            ("USAGE_STEPS_LONG", "80 85 101"),
            ("USAGE_STEPS_LONG", "a b c"),
            ("MAX_SLOTS", "-1"),
            ("USAGE_CEILING_PCT", "300"),
            ("USAGE_MAX_AGE", "soon"),
        ] {
            let error = Settings::from_env(&env_of(&[(key, value)])).unwrap_err();
            assert!(error.starts_with(key), "{error}");
        }
    }

    #[test]
    fn a_short_window_steps_down_by_the_short_steps() {
        let five = |pct| cap_of(&[], &[("five_hour", pct, 300)]);
        assert_eq!(five(10.0), 8);
        assert_eq!(five(59.9), 8);
        assert_eq!(five(60.0), 4);
        assert_eq!(five(70.0), 1);
        assert_eq!(five(79.0), 1);
        assert_eq!(five(80.0), 0);
    }

    #[test]
    fn a_long_window_steps_down_by_the_long_steps() {
        let week = |pct| cap_of(&[], &[("weekly", pct, 10_080)]);
        assert_eq!(week(79.0), 8);
        assert_eq!(week(80.0), 4);
        assert_eq!(week(85.0), 1);
        assert_eq!(week(88.0), 0);
        // A day is long.
        assert_eq!(cap_of(&[], &[("daily", 80.0, 1440)]), 4);
        assert_eq!(cap_of(&[], &[("daily", 80.0, 1439)]), 0);
    }

    #[test]
    fn steps_follow_the_settings_and_a_window_override() {
        let env = [
            ("USAGE_STEPS_SHORT", "10 20 30"),
            ("USAGE_STEPS_LONG", "50 60 70"),
        ];
        assert_eq!(cap_of(&env, &[("five_hour", 15.0, 300)]), 4);
        assert_eq!(cap_of(&env, &[("weekly", 65.0, 10_080)]), 1);
        let own = [("USAGE_STEPS_claude_weekly", "64 70 75")];
        assert_eq!(cap_of(&own, &[("weekly", 66.0, 10_080)]), 4);
        assert_eq!(cap_of(&own, &[("weekly", 71.0, 10_080)]), 1);
        assert_eq!(cap_of(&own, &[("weekly", 75.0, 10_080)]), 0);
        // Another agent's override, or another window's, does not apply.
        let other = [
            ("USAGE_STEPS_codex_weekly", "1 2 3"),
            ("USAGE_STEPS_claude_five_hour", "1 2 3"),
        ];
        assert_eq!(cap_of(&other, &[("weekly", 66.0, 10_080)]), 8);
        let bad = env_of(&[("USAGE_STEPS_claude_weekly", "1 2")]);
        let error = assess(
            &bad,
            &settings(&[]),
            &json_source("claude"),
            Ok(reading(&[("weekly", 1.0, 10_080)], NOW_MS)),
            NOW_MS,
        )
        .unwrap_err();
        assert!(error.starts_with("USAGE_STEPS_claude_weekly"), "{error}");
    }

    #[test]
    fn the_tightest_window_and_the_ceiling_decide() {
        assert_eq!(
            cap_of(&[], &[("five_hour", 65.0, 300), ("weekly", 86.0, 10_080)]),
            1
        );
        assert_eq!(
            cap_of(&[], &[("a", 1.0, 60), ("b", 1.0, 60), ("c", 75.0, 60)]),
            1
        );
        // Steps set past the ceiling still stop at it.
        let past = [("USAGE_STEPS_SHORT", "95 96 97")];
        assert_eq!(cap_of(&past, &[("five_hour", 92.0, 300)]), 0);
        assert_eq!(cap_of(&[], &[]), 0, "a reading of no window is no reading");
    }

    #[test]
    fn the_width_halves_up_and_one_never_passes_it() {
        assert_eq!(window_cap(65.0, Steps([60, 70, 80]), 3, 90.0), 2);
        assert_eq!(window_cap(75.0, Steps([60, 70, 80]), 0, 90.0), 0);
        assert_eq!(window_cap(65.0, Steps([60, 70, 80]), 1, 90.0), 1);
    }

    #[test]
    fn no_fresh_reading_allows_nothing() {
        let s = settings(&[]);
        let env = env_of(&[]);
        let stale = NOW_MS - 1_801_000;
        let usage = assess(
            &env,
            &s,
            &json_source("claude"),
            Ok(reading(&[("a", 1.0, 60)], stale)),
            NOW_MS,
        )
        .unwrap();
        assert_eq!((usage.cap, &usage.reading), (0, &Freshness::Stale));
        let usage = assess(
            &env,
            &s,
            &json_source("claude"),
            Err("gone".to_owned()),
            NOW_MS,
        )
        .unwrap();
        assert_eq!(usage.cap, 0);
        assert_eq!(usage.reading, Freshness::Unreadable("gone".to_owned()));
        assert_eq!(verdict(&s, &usage), Verdict::Unknown);
        let edge = NOW_MS - 1_800_000;
        let usage = assess(
            &env,
            &s,
            &json_source("claude"),
            Ok(reading(&[("a", 1.0, 60)], edge)),
            NOW_MS,
        )
        .unwrap();
        assert_eq!(usage.cap, 8);
    }

    #[test]
    fn a_reading_dated_ahead_or_of_no_window_allows_nothing() {
        let s = settings(&[]);
        let env = env_of(&[]);
        let ahead = assess(
            &env,
            &s,
            &json_source("claude"),
            Ok(reading(&[("a", 1.0, 60)], NOW_MS + 301_000)),
            NOW_MS,
        )
        .unwrap();
        assert_eq!(ahead.cap, 0);
        assert!(matches!(ahead.reading, Freshness::Unreadable(_)));
        let skewed = assess(
            &env,
            &s,
            &json_source("claude"),
            Ok(reading(&[("a", 1.0, 60)], NOW_MS + 299_000)),
            NOW_MS,
        )
        .unwrap();
        assert_eq!((skewed.cap, &skewed.reading), (8, &Freshness::Fresh));
        let empty = assess(
            &env,
            &s,
            &json_source("claude"),
            Ok(reading(&[], NOW_MS)),
            NOW_MS,
        )
        .unwrap();
        assert_eq!(empty.cap, 0);
        assert_eq!(verdict(&s, &empty), Verdict::Unknown);
    }

    #[test]
    fn an_agent_without_a_source_allows_nothing() {
        let s = settings(&[]);
        let usage = agent_usage(&env_of(&[]), &s, "aider", None, false).unwrap();
        assert_eq!(usage.cap, 0);
        assert_eq!(
            usage.reading,
            Freshness::Unreadable(
                "USAGE_SOURCE_aider is not set: name its source, or none".to_owned()
            )
        );
        let none = agent_usage(
            &env_of(&[("USAGE_SOURCE_aider", "none")]),
            &s,
            "aider",
            None,
            false,
        )
        .unwrap();
        assert_eq!(none.cap, 8);
        let agy = agent_usage(&env_of(&[]), &s, "agy", None, false).unwrap();
        assert_eq!(
            (agy.cap, &agy.reading),
            (8, &Freshness::Unmetered),
            "agy has no reading to find: only its usage-limit cooldown gates it"
        );
    }

    #[test]
    fn an_unmetered_agent_has_the_full_width() {
        let s = settings(&[("MAX_SLOTS", "3")]);
        let source = AgentSource {
            agent: "agy".to_owned(),
            account: None,
            source: Source::None,
            fetch: None,
            refusal: None,
        };
        let usage = assess(&env_of(&[]), &s, &source, Err(String::new()), NOW_MS).unwrap();
        assert_eq!((usage.cap, &usage.reading), (3, &Freshness::Unmetered));
        assert_eq!(verdict(&s, &usage), Verdict::Go);
    }

    #[test]
    fn a_rollout_reading_holds_until_its_windows_reset() {
        let s = settings(&[]);
        let env = env_of(&[]);
        let source = AgentSource {
            agent: "codex".to_owned(),
            account: None,
            source: Source::CodexSessions("/s".into()),
            fetch: None,
            refusal: None,
        };
        let now_s = NOW_MS / 1000;
        let day_old = NOW_MS - 86_400_000;
        let rollout = |resets: &[Option<u64>]| Reading {
            taken_ms: day_old,
            windows: resets
                .iter()
                .enumerate()
                .map(|(i, at)| Window {
                    name: format!("w{i}"),
                    used_pct: 82.0,
                    window_minutes: 10_080,
                    resets_at: at.map(Value::from),
                })
                .collect(),
            holds_until_reset: true,
        };
        let held = assess(&env, &s, &source, Ok(rollout(&[Some(now_s + 60)])), NOW_MS).unwrap();
        assert_eq!((held.cap, &held.reading), (1, &Freshness::Holding));
        let reset = assess(&env, &s, &source, Ok(rollout(&[Some(now_s - 60)])), NOW_MS).unwrap();
        assert_eq!((reset.cap, &reset.reading), (1, &Freshness::Holding));
        assert!(reset.windows[0].used_pct.abs() < f64::EPSILON);
        let unknown = assess(
            &env,
            &s,
            &source,
            Ok(rollout(&[Some(now_s + 60), None])),
            NOW_MS,
        )
        .unwrap();
        assert_eq!((unknown.cap, &unknown.reading), (0, &Freshness::Stale));
    }

    #[test]
    fn the_stand_down_points_split_short_and_long_windows() {
        let lookup = env_of(&[
            ("USAGE_CEILING_PCT", "95"),
            ("USAGE_TICK_STOP_PCT", "90"),
            ("USAGE_TICK_STOP_LONG_PCT", "93"),
        ]);
        let s = Settings::from_env(&lookup).unwrap();
        let verdict_of = |five: f64, week: f64| {
            let usage = assess(
                &lookup,
                &s,
                &json_source("claude"),
                Ok(reading(
                    &[("five_hour", five, 300), ("weekly", week, 10_080)],
                    NOW_MS,
                )),
                NOW_MS,
            )
            .unwrap();
            verdict(&s, &usage)
        };
        assert_eq!(verdict_of(89.0, 92.0), Verdict::Go);
        assert_eq!(verdict_of(90.0, 10.0), Verdict::Stop);
        assert_eq!(verdict_of(10.0, 93.0), Verdict::Stop);
        let d = settings(&[]);
        let usage = assess(
            &env_of(&[]),
            &d,
            &json_source("claude"),
            Ok(reading(&[("five_hour", 87.0, 300)], NOW_MS)),
            NOW_MS,
        )
        .unwrap();
        assert_eq!(verdict(&d, &usage), Verdict::Go);
        let usage = assess(
            &env_of(&[]),
            &d,
            &json_source("claude"),
            Ok(reading(&[("five_hour", 88.0, 300)], NOW_MS)),
            NOW_MS,
        )
        .unwrap();
        assert_eq!(verdict(&d, &usage), Verdict::Stop);
    }

    #[test]
    fn the_pool_is_the_caps_summed_up_to_the_width() {
        assert_eq!(pool_cap(8, [1, 0, 2]), 3);
        assert_eq!(pool_cap(4, [4, 4]), 4);
        assert_eq!(pool_cap(4, []), 0);
        assert_eq!(pool_cap(4, [u32::MAX, 1]), 4);
    }

    #[test]
    fn one_agent_past_its_cap_leaves_another_its_room() {
        // claude at cap 0 with four ticks still running; codex at cap 4 with none.
        assert_eq!(room(8, [(0, 4), (4, 0)]), 4);
        assert_eq!(room(8, [(2, 1), (4, 3)]), 2);
        assert_eq!(room(3, [(4, 0), (4, 0)]), 3);
        assert_eq!(room(8, []), 0);
    }

    #[test]
    fn entries_name_an_agent_or_take_the_default() {
        assert_eq!(
            Entry::list("claude:opus codex:gpt-5.5 model-flash", "claude").unwrap(),
            [
                Entry {
                    agent: "claude".into(),
                    account: None,
                    model: "opus".into()
                },
                Entry {
                    agent: "codex".into(),
                    account: None,
                    model: "gpt-5.5".into()
                },
                Entry {
                    agent: "claude".into(),
                    account: None,
                    model: "model-flash".into()
                },
            ]
        );
        assert_eq!(
            Entry::parse("ollama:llama3:8b", "claude").unwrap().model,
            "llama3:8b"
        );
        assert_eq!(
            Entry::parse("claude-opus-4-6[1m]", "claude")
                .unwrap()
                .to_string(),
            "claude:claude-opus-4-6[1m]"
        );
        for bad in [
            "Claude:opus",
            "codex:",
            ":m",
            "a-b:m",
            "codex:../x",
            "codex:a/b",
        ] {
            assert!(Entry::parse(bad, "claude").is_err(), "{bad}");
        }
    }

    #[test]
    fn sources_default_per_agent() {
        let env = env_of(&[("HOME", "/home/dev-a")]);
        let of = |agent| AgentSource::from_env(&env, agent).unwrap();
        assert_eq!(
            of("claude").source,
            Source::ClaudeCache("/home/dev-a/.claude/usage-cache.json".into())
        );
        assert_eq!(
            of("claude").fetch,
            Some(Fetch::Command(
                "/home/dev-a/.claude/scripts/usage-fetch.sh".into()
            ))
        );
        assert_eq!(
            of("codex").source,
            Source::CodexSessions("/home/dev-a/.codex/sessions".into())
        );
        assert_eq!(of("codex").fetch, None);
        assert_eq!(of("agy").source, Source::None);
        assert_eq!(of("aider").source, Source::Unset);
        let set = env_of(&[
            ("HOME", "/home/dev-a"),
            ("USAGE_CACHE", "/c.json"),
            ("USAGE_FETCH", "/f.sh"),
            ("CODEX_HOME", "/ch"),
            ("USAGE_SOURCE_agy", "json:/g.json"),
            ("USAGE_FETCH_agy", "/g.sh"),
        ]);
        let of = |agent| AgentSource::from_env(&set, agent).unwrap();
        assert_eq!(of("claude").source, Source::ClaudeCache("/c.json".into()));
        assert_eq!(of("claude").fetch, Some(Fetch::Command("/f.sh".into())));
        assert_eq!(
            of("codex").source,
            Source::CodexSessions("/ch/sessions".into())
        );
        assert_eq!(of("agy").source, Source::Json("/g.json".into()));
        assert_eq!(of("agy").fetch, Some(Fetch::Command("/g.sh".into())));
        let bad = env_of(&[("USAGE_SOURCE_codex", "s3://x")]);
        assert!(
            AgentSource::from_env(&bad, "codex")
                .unwrap_err()
                .starts_with("USAGE_SOURCE_codex")
        );
    }

    #[test]
    fn codex_reads_its_built_in_fetch_where_a_state_directory_keeps_it() {
        let stated = env_of(&[("HOME", "/home/dev-a"), ("HARNESS_STATE", "/st")]);
        let codex = AgentSource::from_env(&stated, "codex").unwrap();
        assert_eq!(
            (codex.source, codex.fetch),
            (
                Source::CodexApp {
                    home: "/home/dev-a/.codex".into(),
                    reading: "/st/usage/codex.json".into(),
                    since_ms: 0,
                },
                Some(Fetch::CodexApp)
            )
        );
        let own = env_of(&[
            ("HOME", "/home/dev-a"),
            ("HARNESS_STATE", "/st"),
            ("USAGE_FETCH_codex", "/c.sh"),
        ]);
        assert_eq!(
            AgentSource::from_env(&own, "codex").unwrap().source,
            Source::CodexSessions("/home/dev-a/.codex/sessions".into()),
            "a fetch command of the agent's own keeps the source it was written for"
        );
        let both = env_of(&[
            ("HARNESS_STATE", "/st"),
            ("HOME", "/home/dev-a"),
            ("USAGE_SOURCE_codex", "codex-app"),
            ("USAGE_FETCH_codex", "/c.sh"),
        ]);
        // The home as the source names it, in this OS's separators.
        let named = format!(
            "USAGE_FETCH_codex: codex-app:{} is refreshed by the built-in fetch",
            Path::new("/home/dev-a").join(".codex").display()
        );
        let refused = AgentSource::from_env(&both, "codex").unwrap_err();
        assert!(refused.starts_with(&named), "{refused}");
    }

    // A fetch command is a stand-in script.
    #[cfg(unix)]
    #[test]
    fn the_launcher_runs_its_seats_fetches_at_once() {
        let dir = std::env::temp_dir().join(format!("usage-refresh-all-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fetch = dir.join("fetch");
        crate::accounts::tests::write_executable(
            &fetch,
            &format!(
                "#!/bin/sh\nperl -MTime::HiRes=time -e 'print time, qq( start\\n)' >> '{0}'\nsleep 2\necho done >> '{0}'\n",
                dir.join("ran").display()
            ),
        );
        let text = |path: PathBuf| path.display().to_string();
        let (fetch, a, b, state) = (
            text(fetch),
            format!("json:{}", text(dir.join("a.json"))),
            format!("json:{}", text(dir.join("b.json"))),
            text(dir.join("state")),
        );
        let env = env_of(&[
            ("TICK_MODELS", "aider:m goose:m"),
            ("HARNESS_STATE", state.as_str()),
            ("USAGE_SOURCE_aider", a.as_str()),
            ("USAGE_SOURCE_goose", b.as_str()),
            ("USAGE_FETCH_aider", fetch.as_str()),
            ("USAGE_FETCH_goose", fetch.as_str()),
        ]);
        refresh(&env).unwrap();
        let ran = std::fs::read_to_string(dir.join("ran")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let starts: Vec<f64> = ran
            .lines()
            .filter_map(|line| line.strip_suffix(" start")?.parse().ok())
            .collect();
        assert_eq!((starts.len(), ran.matches("done").count()), (2, 2), "{ran}");
        // One after another, the second would start once the first's two seconds were done.
        assert!((starts[0] - starts[1]).abs() < 1.0, "{ran}");
    }

    #[test]
    fn a_step_key_naming_no_window_read_is_warned_of() {
        let lookup = env_of(&[]);
        let s = settings(&[]);
        let seat = |agent: &str, windows: &[(&str, f64, u64)]| {
            assess(
                &lookup,
                &s,
                &json_source(agent),
                Ok(reading(windows, NOW_MS)),
                NOW_MS,
            )
            .unwrap()
        };
        let agents = [
            seat("codex", &[("five_hour", 1.0, 300), ("weekly", 1.0, 10_080)]),
            seat("claude", &[("five_hour", 1.0, 300)]),
        ];
        let keys: Vec<String> = [
            "USAGE_STEPS_codex_primary",
            "USAGE_STEPS_codex_weekly",
            "USAGE_STEPS_SHORT",
            "USAGE_STEPS_claude_five_hour",
            "USAGE_STEPS_aider_x",
            "USAGE_CACHE",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(
            unmatched_steps(&keys, &agents),
            [
                "warning: USAGE_STEPS_codex_primary steps no window codex reads (five_hour, weekly): rename or remove it"
            ]
        );
        // With no reading, nothing tells which windows the agent has.
        let unread = [seat("codex", &[])];
        assert!(unmatched_steps(&keys, &unread).is_empty());
    }

    #[test]
    fn an_agents_cli_runs_in_a_private_empty_folder_of_its_own() {
        let fallback = std::env::temp_dir();
        let (one, two) = (
            BareDir::new(&fallback).unwrap(),
            BareDir::new(&fallback).unwrap(),
        );
        assert_ne!(one.path(), two.path());
        assert_eq!(std::fs::read_dir(one.path()).unwrap().count(), 0);
        assert!(!one.path().ancestors().any(|dir| dir.join(".git").exists()));
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(one.path()).unwrap().permissions()
            ) & 0o777,
            0o700
        );
        std::fs::write(one.path().join("left"), "").unwrap();
        let path = one.path().to_owned();
        drop(one);
        assert!(!path.exists());

        // A folder a repository holds is passed over for the next, and with none left refused.
        let root = std::env::temp_dir().join(format!("usage-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (in_repo, outside) = (root.join("repo/tmp"), root.join("outside"));
        std::fs::create_dir_all(root.join("repo/.git")).unwrap();
        std::fs::create_dir_all(&in_repo).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let chosen = BareDir::in_first(&[in_repo.clone(), outside.clone()]).unwrap();
        assert!(
            chosen
                .path()
                .starts_with(std::fs::canonicalize(&outside).unwrap()),
            "{:?}",
            chosen.path()
        );
        drop(chosen);
        // A relative folder, which the working folder decides, is refused.
        assert!(BareDir::in_first(&[PathBuf::from("relative/tmp")]).is_err());
        // So is a link into a repository: it is checked where it leads.
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&in_repo, &link).unwrap();
            assert!(BareDir::in_first(std::slice::from_ref(&link)).is_err());
        }
        let refused = BareDir::in_first(&[in_repo.clone(), root.join("repo")]);
        assert!(
            refused
                .err()
                .is_some_and(|why| why.contains("inside a repository"))
        );

        // One an earlier fetch could not remove goes at the next; a running fetch's stays.
        let (left, running) = (
            outside.join(format!("{BARE_PREFIX}1-1-1")),
            outside.join(format!("{BARE_PREFIX}2-2-2")),
        );
        std::fs::create_dir_all(left.join("held")).unwrap();
        std::fs::create_dir_all(&running).unwrap();
        #[cfg(unix)]
        std::fs::File::open(&left)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        drop(BareDir::in_first(std::slice::from_ref(&outside)).unwrap());
        #[cfg(unix)]
        assert!(!left.exists());
        assert!(running.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failing_app_server_leaves_an_old_reading_its_one_tick() {
        let dir = std::env::temp_dir().join(format!("usage-app-failed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("codex-home");
        let day = home.join("sessions/2026/12/20");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::create_dir_all(dir.join("state/usage")).unwrap();
        let now_s = now_ms() / 1000;
        let rollout = day.join("rollout-2026-12-20T10-00-00-a.jsonl");
        std::fs::write(
            &rollout,
            format!(
                r#"{{"payload":{{"rate_limits":{{"primary":{{"used_percent":20,"window_minutes":300,"resets_at":{}}}}}}}}}"#,
                now_s + 3600
            ) + "\n",
        )
        .unwrap();
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&rollout)
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();
        let (state, home_text) = (
            dir.join("state").display().to_string(),
            home.display().to_string(),
        );
        let env = env_of(&[
            ("HARNESS_STATE", state.as_str()),
            ("CODEX_HOME", home_text.as_str()),
        ]);
        let s = Settings::from_env(&env).unwrap();
        let kept = dir.join("state/usage/codex.json");
        let fail = || {
            std::fs::write(
                format!("{}.failed", kept.display()),
                format!(
                    r#"{{"at_ms": {}, "reason": "codex app-server ended without answering"}}"#,
                    now_ms()
                ),
            )
            .unwrap();
        };
        fail();
        let usage = agent_usage(&env, &s, "codex", None, false).unwrap();
        assert_eq!(
            (&usage.reading, usage.cap),
            (&Freshness::Holding, 1),
            "the rollout's allowance stands"
        );
        // The app server answered 40 minutes ago, after the rollout, and has failed since: its
        // reading, the newest, holds as the rollout's did.
        let app = |resets_at: Option<Value>| {
            std::fs::write(
                &kept,
                sources::normalized_document(
                    now_ms() - 2_400_000,
                    &[Window {
                        name: "five_hour".to_owned(),
                        used_pct: 20.0,
                        window_minutes: 300,
                        resets_at,
                    }],
                ),
            )
            .unwrap();
        };
        app(Some(Value::from(now_s + 3600)));
        fail();
        let usage = agent_usage(&env, &s, "codex", None, false).unwrap();
        assert_eq!(
            (&usage.reading, usage.cap),
            (&Freshness::Holding, 1),
            "a failing app server leaves the seat its tick"
        );
        // A reading that cannot hold, with no reset to hold until, gives the failure as its reason.
        app(None);
        fail();
        let usage = agent_usage(&env, &s, "codex", None, false).unwrap();
        assert_eq!(
            (&usage.reading, usage.cap),
            (
                &Freshness::Unreadable(
                    "the usage fetch failed: codex app-server ended without answering".to_owned()
                ),
                0
            )
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_flagged_limit_lifts_when_its_window_resets_or_with_none_known_once_old() {
        let dir = std::env::temp_dir().join(format!("usage-limit-lifts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("codex-home");
        let day = home.join("sessions/2026/12/20");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::create_dir_all(dir.join("state/usage")).unwrap();
        let now_s = now_ms() / 1000;
        // The 5-hour window hit its limit and reset a minute ago; the rollout is an hour old.
        let rollout = day.join("rollout-2026-12-20T10-00-00-a.jsonl");
        std::fs::write(
            &rollout,
            format!(
                r#"{{"payload":{{"rate_limits":{{"primary":{{"used_percent":100,"window_minutes":300,"resets_at":{}}},"rate_limit_reached_type":"rate_limit_reached"}}}}}}"#,
                now_s - 60
            ) + "\n",
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&rollout)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        let (state, home_text) = (
            dir.join("state").display().to_string(),
            home.display().to_string(),
        );
        let env = env_of(&[
            ("HARNESS_STATE", state.as_str()),
            ("CODEX_HOME", home_text.as_str()),
        ]);
        let s = Settings::from_env(&env).unwrap();
        // The app server fails meanwhile.
        std::fs::write(
            dir.join("state/usage/codex.json.failed"),
            format!(
                r#"{{"at_ms": {}, "reason": "codex app-server ended without answering"}}"#,
                now_ms()
            ),
        )
        .unwrap();
        let usage = agent_usage(&env, &s, "codex", None, false).unwrap();
        assert_eq!(
            (&usage.reading, usage.cap),
            (&Freshness::Holding, 1),
            "{:?}",
            usage.windows
        );
        std::fs::remove_dir_all(&dir).unwrap();

        // A limit with no reset known: at nothing while fresh, lifted once old.
        let limited = |taken_ms: u64| Reading {
            taken_ms,
            windows: vec![Window {
                name: sources::LIMIT_WINDOW.to_owned(),
                used_pct: 100.0,
                window_minutes: 300,
                resets_at: None,
            }],
            holds_until_reset: true,
        };
        let source = json_source("codex");
        let weigh = |taken_ms| assess(&env, &s, &source, Ok(limited(taken_ms)), NOW_MS).unwrap();
        let fresh = weigh(NOW_MS);
        assert_eq!((&fresh.reading, fresh.cap), (&Freshness::Fresh, 0));
        let old = weigh(NOW_MS - 3_600_000);
        assert_eq!((&old.reading, old.cap), (&Freshness::Holding, 1));
    }

    // A fetch runs a stand-in CLI.
    #[cfg(unix)]
    #[test]
    fn codex_is_fetched_when_unread_but_never_from_a_tick() {
        let dir = std::env::temp_dir().join(format!("usage-built-ins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("codex-home")).unwrap();
        let codex = dir.join("codex");
        let log = dir.join("ran");
        let codex_answer = r#"{"id":2,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"primary":{"usedPercent":20,"windowDurationMins":300,"resetsAt":1797760395}}}}"#;
        crate::accounts::tests::write_executable(
            &codex,
            &format!(
                "#!/bin/sh\necho codex >> '{}'\nread -r a; read -r b; read -r c\necho '{codex_answer}'\nexec sleep 30\n",
                log.display()
            ),
        );
        let state = dir.join("state");
        let (state_text, codex_text, home_text) = (
            state.display().to_string(),
            codex.display().to_string(),
            dir.join("codex-home").display().to_string(),
        );
        let base = [
            ("HARNESS_STATE", state_text.as_str()),
            ("AGENT_BIN_codex", codex_text.as_str()),
            ("CODEX_HOME", home_text.as_str()),
        ];
        let in_tick = env_of(&[base.as_slice(), &[("HARNESS_TICK", "1")]].concat());
        let s = Settings::from_env(&in_tick).unwrap();
        let usage = agent_usage(&in_tick, &s, "codex", None, true).unwrap();
        assert_eq!(
            usage.reading,
            Freshness::Unreadable(sources::NO_READING_YET.to_owned()),
            "a tick only reads"
        );
        assert!(!log.exists(), "a tick started no CLI");
        let env = env_of(&base);
        let seats = [("codex".to_owned(), None)];
        refresh_unread(&env, &seats).unwrap();
        let codex_usage = agent_usage(&env, &s, "codex", None, false).unwrap();
        assert_eq!(codex_usage.reading, Freshness::Fresh);
        assert_eq!(codex_usage.windows[0].name, "five_hour");
        assert!((codex_usage.windows[0].used_pct - 20.0).abs() < f64::EPSILON);
        // Fresh now: a second listing starts nothing.
        refresh_unread(&env, &seats).unwrap();
        let ran = std::fs::read_to_string(&log).unwrap();
        assert_eq!(ran.lines().count(), 1, "{ran}");

        // A failing fetch shows its reason, and is not run again until USAGE_REFRESH_AFTER.
        std::fs::remove_file(state.join("usage/codex.json")).unwrap();
        crate::accounts::tests::write_executable(
            &codex,
            &format!("#!/bin/sh\necho codex >> '{}'\nexit 4\n", log.display()),
        );
        let source = AgentSource::from_env(&env, "codex").unwrap();
        assert!(read_refreshed(&env, &s, &source).is_err());
        let usage = agent_usage(&env, &s, "codex", None, true).unwrap();
        assert_eq!(
            usage.reading,
            Freshness::Unreadable(
                "the usage fetch failed: codex app-server ended without answering".to_owned()
            )
        );
        let ran = std::fs::read_to_string(&log).unwrap();
        assert_eq!(ran.lines().count(), 2, "backed off: {ran}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn agy_reads_its_built_in_fetch_where_a_state_directory_keeps_it() {
        let dir = std::env::temp_dir().join(format!("usage-agy-bin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join(if cfg!(windows) { "agy.exe" } else { "agy" });
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let path = dir.display().to_string();
        let without = env_of(&[("HARNESS_STATE", "/st"), ("PATH", "/nonexistent")]);
        assert_eq!(
            AgentSource::from_env(&without, "agy").unwrap().source,
            Source::None,
            "no agy here: nothing to read, no tick to gate"
        );
        let stated = env_of(&[
            ("HOME", "/home/dev-a"),
            ("HARNESS_STATE", "/st"),
            ("PATH", path.as_str()),
        ]);
        assert!(agy_installed(&stated));
        let agy = AgentSource::from_env(&stated, "agy").unwrap();
        assert_eq!(agy.source.describe(), "agy-usage");
        assert_eq!(
            (agy.source, agy.fetch),
            (
                Source::AgyUsage("/st/usage/agy.json".into()),
                Some(Fetch::Agy)
            )
        );
        let own = env_of(&[
            ("HARNESS_STATE", "/st"),
            ("PATH", path.as_str()),
            ("USAGE_FETCH_agy", "/g.sh"),
        ]);
        assert_eq!(
            AgentSource::from_env(&own, "agy").unwrap().source,
            Source::None,
            "a fetch command of the agent's own keeps the source it was written for"
        );
        let both = env_of(&[
            ("HARNESS_STATE", "/st"),
            ("USAGE_SOURCE_agy", "agy-usage"),
            ("USAGE_FETCH_agy", "/g.sh"),
        ]);
        assert!(
            AgentSource::from_env(&both, "agy")
                .unwrap_err()
                .starts_with("USAGE_FETCH_agy: agy-usage is refreshed by the built-in fetch")
        );
        let explicit = env_of(&[("HARNESS_STATE", "/st"), ("USAGE_SOURCE_agy", "none")]);
        assert_eq!(
            AgentSource::from_env(&explicit, "agy").unwrap().source,
            Source::None,
            "USAGE_SOURCE_agy=none keeps agy gated by its cooldown alone"
        );
        let foreign = env_of(&[
            ("HARNESS_STATE", "/st"),
            ("USAGE_SOURCE_codex", "agy-usage"),
        ]);
        assert!(
            AgentSource::from_env(&foreign, "codex")
                .unwrap_err()
                .contains("reads agy's usage, not codex's")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // A fetch runs a stand-in CLI.
    #[cfg(unix)]
    #[test]
    fn agy_is_fetched_when_unread_and_weighed_by_its_fullest_group() {
        let dir = std::env::temp_dir().join(format!("usage-agy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let agy = dir.join("agy");
        let log = dir.join("ran");
        let answer = r#"{"status":"SUCCESS","command":{"data":{"groups":[{"buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0.4},{"id":"gemini-weekly","window":"weekly","remaining_fraction":1}]},{"buckets":[{"id":"3p-5h","window":"5h","remaining_fraction":0.25},{"id":"3p-weekly","window":"weekly","remaining_fraction":1}]}]}}}"#;
        crate::accounts::tests::write_executable(
            &agy,
            &format!(
                "#!/bin/sh\necho agy >> '{}'\necho '{answer}'\n",
                log.display()
            ),
        );
        let (state_text, agy_text) = (
            dir.join("state").display().to_string(),
            agy.display().to_string(),
        );
        let base = [
            ("HARNESS_STATE", state_text.as_str()),
            ("AGENT_BIN_agy", agy_text.as_str()),
        ];
        let in_tick = env_of(&[base.as_slice(), &[("HARNESS_TICK", "1")]].concat());
        let s = Settings::from_env(&in_tick).unwrap();
        let usage = agent_usage(&in_tick, &s, "agy", None, true).unwrap();
        assert_eq!(
            usage.reading,
            Freshness::Unreadable(sources::NO_READING_YET.to_owned()),
            "a tick only reads"
        );
        assert!(!log.exists(), "a tick started no CLI");
        let env = env_of(&base);
        refresh_unread(&env, &[("agy".to_owned(), None)]).unwrap();
        let usage = agent_usage(&env, &s, "agy", None, false).unwrap();
        assert_eq!(usage.reading, Freshness::Fresh);
        let names: Vec<_> = usage.windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "gemini_five_hour",
                "gemini_weekly",
                "other_five_hour",
                "other_weekly"
            ]
        );
        // 60 % and 75 % used: no group tells which an entry's model spends, so the fuller one caps it.
        assert_eq!(usage.cap, 1);

        // A failing fetch shows its reason, and is not run again until USAGE_REFRESH_AFTER.
        std::fs::remove_file(dir.join("state/usage/agy.json")).unwrap();
        crate::accounts::tests::write_executable(
            &agy,
            &format!("#!/bin/sh\necho agy >> '{}'\nexit 4\n", log.display()),
        );
        let source = AgentSource::from_env(&env, "agy").unwrap();
        assert!(read_refreshed(&env, &s, &source).is_err());
        let usage = agent_usage(&env, &s, "agy", None, true).unwrap();
        assert_eq!(
            usage.reading,
            Freshness::Unreadable("the usage fetch failed: agy usage exited 4".to_owned())
        );
        let ran = std::fs::read_to_string(&log).unwrap();
        assert_eq!(ran.lines().count(), 2, "backed off: {ran}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn candidate(entry: &str, cooling: bool, cap: u32, running: u32) -> Candidate {
        Candidate {
            entry: Entry::parse(entry, "claude").unwrap(),
            cooling,
            cap,
            running,
        }
    }

    #[test]
    fn pick_takes_the_best_entry_whose_agent_has_room() {
        let list = [
            candidate("claude:opus", false, 2, 2),
            candidate("codex:gpt-5.5", true, 4, 0),
            candidate("codex:gpt-5.4", false, 4, 1),
            candidate("agy:model-flash", false, 4, 0),
        ];
        let name = |found: Option<&Entry>| found.map(ToString::to_string);
        assert_eq!(
            name(pick(&list, &[], false)),
            Some("codex:gpt-5.4".to_owned())
        );
        let tried = [Entry::parse("codex:gpt-5.4", "claude").unwrap()];
        assert_eq!(
            name(pick(&list, &tried, false)),
            Some("agy:model-flash".to_owned())
        );
        // A landing tick may start past its agent's running count, never past a cap of 0.
        assert_eq!(name(pick(&list, &[], true)), Some("claude:opus".to_owned()));
        let full = [
            candidate("claude:opus", false, 0, 0),
            candidate("codex:gpt-5.5", false, 1, 1),
        ];
        assert_eq!(
            name(pick(&full, &[], true)),
            Some("codex:gpt-5.5".to_owned())
        );
        assert_eq!(pick(&full, &[], false), None);
        assert_eq!(pick(&[], &[], false), None);
    }

    #[test]
    fn an_agent_whose_every_entry_cools_adds_nothing_to_the_pool() {
        let dir = std::env::temp_dir().join(format!("usage-pool-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("state/model-cooldown")).unwrap();
        let reading = format!(
            r#"{{"timestamp": {}, "windows": [{{"name": "h", "used_pct": 75, "window_minutes": 60}}]}}"#,
            now_ms()
        );
        std::fs::write(dir.join("u.json"), reading).unwrap();
        let source = format!("json:{}", dir.join("u.json").display());
        let state = dir.join("state").display().to_string();
        let env = env_of(&[
            ("TICK_MODELS", "claude:a codex:b codex:c"),
            ("USAGE_SOURCE_claude", &source),
            ("USAGE_SOURCE_codex", &source),
            ("HARNESS_STATE", &state),
            ("MAX_SLOTS", "4"),
        ]);
        let both = pool(&env).unwrap();
        std::fs::write(dir.join("state/model-cooldown/codex:b"), "").unwrap();
        let one_cooling = pool(&env).unwrap();
        std::fs::write(dir.join("state/model-cooldown/codex:c"), "").unwrap();
        let all_cooling = pool(&env).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((both.pool_cap, both.cooling.len()), (2, 0));
        assert_eq!(one_cooling.pool_cap, 2, "codex:c can still run");
        assert_eq!(
            (all_cooling.pool_cap, all_cooling.cooling),
            (1, vec!["codex".to_owned()])
        );
    }

    #[test]
    fn the_pool_counts_each_agent_once_and_the_lane_too() {
        let env = env_of(&[
            ("TICK_MODELS", "claude:a codex:b claude:c"),
            ("LANE_MODEL", "agy:d"),
        ]);
        let (entries, lane) = model_entries(&env).unwrap();
        assert_eq!(
            seats_of(entries.iter().chain(lane.iter())),
            [
                ("claude".to_owned(), None),
                ("codex".to_owned(), None),
                ("agy".to_owned(), None)
            ]
        );
        let bare = env_of(&[("TICK_AGENT", "codex"), ("TICK_MODELS", "gpt-5.5")]);
        assert_eq!(
            model_entries(&bare).unwrap().0[0].to_string(),
            "codex:gpt-5.5"
        );
    }

    #[test]
    fn an_entry_may_name_an_account() {
        let entry = Entry::parse("claude@work:opus", "claude").unwrap();
        assert_eq!(
            (
                entry.agent.as_str(),
                entry.account.as_deref(),
                entry.model.as_str()
            ),
            ("claude", Some("work"), "opus")
        );
        assert_eq!(entry.key(), "claude@work");
        assert_eq!(entry.to_string(), "claude@work:opus");
        assert_eq!(Entry::parse("codex:gpt", "claude").unwrap().account, None);
        assert_eq!(
            Entry::parse("codex@client-2:gpt", "claude").unwrap().key(),
            "codex@client-2"
        );
        for bad in [
            "claude@:opus",
            "claude@Work:opus",
            "claude@-a:opus",
            "claude@a_b:opus",
            "claude@a@b:opus",
            "aider@work:m",
            "@work:opus",
        ] {
            let error = Entry::parse(bad, "claude").unwrap_err();
            assert!(error.starts_with(&format!("'{bad}'")), "{bad}: {error}");
        }
        assert_eq!(
            split_key("codex@lab").unwrap(),
            ("codex".to_owned(), Some("lab".to_owned()))
        );
        assert!(split_key("codex@").is_err());
        assert_eq!(
            split_key("agy@work").unwrap_err(),
            "'agy@work': agy has no accounts: it keeps one sign-in in the OS keyring and its config under ~/.gemini/antigravity-cli, which no variable moves"
        );
        assert!(
            Entry::parse("agy@work:model-flash", "claude")
                .unwrap_err()
                .contains("agy has no accounts")
        );
    }

    fn account_dir(root: &Path, agent: &str, name: &str) -> Account {
        std::fs::create_dir_all(root.join(agent).join(format!("{agent}-{name}"))).unwrap();
        Account {
            agent: agent.to_owned(),
            name: name.to_owned(),
            dir: root.join(agent).join(format!("{agent}-{name}")),
        }
    }

    // An account's folder is refused on Windows (`crate::os`).
    #[cfg(unix)]
    #[test]
    fn a_listing_fetches_only_unread_accounts_together_and_by_its_deadline() {
        let dir = std::env::temp_dir().join(format!("usage-listing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("accounts");
        let log = dir.join("fetched");
        let names = ["missing", "fresh", "refresh-due", "old", "future", "hung"];
        for name in names {
            account_dir(&root, "claude", name);
        }
        let cache = |name: &str, taken_ms: u64| {
            std::fs::write(
                root.join(format!("claude/claude-{name}/usage-cache.json")),
                format!(r#"{{"timestamp": {taken_ms}, "data": {{"fiveHourPercent": 1, "weeklyPercent": 1}}}}"#),
            )
            .unwrap();
        };
        let now = now_ms();
        cache("fresh", now);
        cache("refresh-due", now - 600_000);
        cache("old", now - 3_600_000);
        cache("future", now + 3_600_000);
        let fetch = dir.join("fetch");
        crate::accounts::tests::write_executable(
            &fetch,
            &format!(
                "#!/bin/sh\ncase $CLAUDE_CONFIG_DIR in *hung) sleep 60 ;; *) sleep 4 ;; esac\n\
                 echo \"${{CLAUDE_CONFIG_DIR##*/}}\" >> '{}'\n",
                log.display()
            ),
        );
        let root_text = root.display().to_string();
        let fetch_text = fetch.display().to_string();
        let keys: Vec<String> = names
            .iter()
            .map(|name| format!("USAGE_FETCH_claude_{}", name.replace('-', "_")))
            .collect();
        let mut pairs = vec![("AGENT_ACCOUNTS_DIR", root_text.as_str())];
        pairs.extend(keys.iter().map(|key| (key.as_str(), fetch_text.as_str())));
        let env = env_of(&pairs);
        let found: Vec<(String, Option<String>)> = names
            .iter()
            .map(|name| ("claude".to_owned(), Some((*name).to_owned())))
            .collect();
        let (hung, found) = found.split_last().unwrap();
        let start = Instant::now();
        refresh_unread_by(&env, found, start + Duration::from_secs(30)).unwrap();
        let together = start.elapsed();
        let start = Instant::now();
        refresh_unread_by(
            &env,
            std::slice::from_ref(hung),
            start + Duration::from_secs(1),
        )
        .unwrap();
        let stopped = start.elapsed();
        let mut fetched: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        fetched.sort();
        assert_eq!(
            fetched,
            ["claude-future", "claude-missing", "claude-old"],
            "a reading under USAGE_MAX_AGE is the launcher's to refresh"
        );
        assert!(
            together < Duration::from_secs(10),
            "three fetches of 4 s each ran together: {together:?}"
        );
        assert!(
            stopped < Duration::from_secs(10),
            "a hung fetch is stopped at the deadline: {stopped:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // An account's folder is refused on Windows (`crate::os`).
    #[cfg(unix)]
    #[test]
    fn the_projects_of_a_host_share_one_reading_of_an_account_and_one_fetch() {
        let dir = std::env::temp_dir().join(format!("usage-projects-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("accounts");
        let work = account_dir(&root, "claude", "work");
        std::fs::write(
            work.dir.join(".credentials.json"),
            format!(
                r#"{{"claudeAiOauth": {{"accessToken": "sk-ant-oat01-x", "expiresAt": {}}}}}"#,
                now_ms() + 3_600_000
            ),
        )
        .unwrap();
        let projects = dir.join("projects");
        for project in ["cee", "cee-uv"] {
            std::fs::create_dir_all(projects.join(project).join("state")).unwrap();
            std::fs::write(projects.join(project).join("harness.env"), "").unwrap();
        }
        // An empty Keychain, and a usage API that counts its calls.
        let security = dir.join("security");
        crate::accounts::tests::write_executable(&security, "#!/bin/sh\nexit 44\n");
        let calls = dir.join("calls");
        let curl = dir.join("curl");
        crate::accounts::tests::write_executable(
            &curl,
            &format!(
                "#!/bin/sh\ncat > /dev/null\necho >> '{}'\nprintf '%s\\n200' \
                 '{{\"five_hour\": {{\"utilization\": 7}}, \"seven_day\": {{\"utilization\": 3}}}}'\n",
                calls.display()
            ),
        );
        let text = |path: &Path| path.display().to_string();
        let (root_text, projects_text) = (text(&root), text(&projects));
        let (security_text, curl_text) = (text(&security), text(&curl));
        let state_of = |project: &str| text(&projects.join(project).join("state"));
        let (cee, cee_uv) = (state_of("cee"), state_of("cee-uv"));
        let env_of_project = |state: &str| {
            env_of(&[
                ("AGENT_ACCOUNTS_DIR", &root_text),
                ("HARNESS_PROJECTS_DIR", &projects_text),
                ("HARNESS_STATE", state),
                ("KHEMOO_TEST_SECURITY", &security_text),
                ("HARNESS_TEST_CURL", &curl_text),
            ])
        };
        let first = agent_usage(
            &env_of_project(&cee),
            &settings(&[]),
            "claude",
            Some("work"),
            true,
        )
        .unwrap();
        let second = agent_usage(
            &env_of_project(&cee_uv),
            &settings(&[]),
            "claude",
            Some("work"),
            true,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
        assert_eq!(
            (first.reading, first.source.clone()),
            (
                Freshness::Fresh,
                format!("json:{}/state/usage/claude@work.json", projects.display())
            ),
            "the reading is the host's, in the projects folder's state"
        );
        assert_eq!(
            (second.taken_ms, second.source),
            (first.taken_ms, first.source),
            "the second project's launcher reads the first one's fetch, within USAGE_REFRESH_AFTER"
        );
        let owner = env_of(&[
            ("AGENT_ACCOUNTS_DIR", &root_text),
            ("HARNESS_PROJECTS_DIR", &projects_text),
        ]);
        let listed = crate::accounts::usages(&owner).unwrap();
        assert_eq!(
            listed[0].taken_ms, first.taken_ms,
            "khemoo accounts, with no project's state, reads the same reading"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_reading_dated_ahead_of_the_clock_is_fetched_again() {
        let dir = std::env::temp_dir().join(format!("usage-ahead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("accounts");
        let work = account_dir(&root, "claude", "work");
        std::fs::write(
            work.dir.join("usage-cache.json"),
            format!(
                r#"{{"timestamp": {}, "data": {{"fiveHourPercent": 1, "weeklyPercent": 1}}}}"#,
                now_ms() + 3_600_000
            ),
        )
        .unwrap();
        let fetch = dir.join("fetch");
        crate::accounts::tests::write_executable(
            &fetch,
            &format!("#!/bin/sh\ntouch '{}'\n", dir.join("fetched").display()),
        );
        let root_text = root.display().to_string();
        let fetch_text = fetch.display().to_string();
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", &root_text),
            ("USAGE_FETCH_claude_work", &fetch_text),
        ]);
        agent_usage(&env, &settings(&[]), "claude", Some("work"), true).unwrap();
        assert!(
            dir.join("fetched").exists(),
            "a reading from the future is old, not fresh for an hour"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_account_reads_its_own_folder_unless_its_keys_say_otherwise() {
        let root = std::env::temp_dir().join(format!("usage-accounts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let claude = account_dir(&root, "claude", "work");
        let codex = account_dir(&root, "codex", "client-2");
        let env = env_of(&[
            ("HOME", "/home/dev-a"),
            ("HARNESS_STATE", "/state"),
            ("USAGE_CACHE", "/default-cache.json"),
            ("USAGE_FETCH", "/f.sh"),
            ("CODEX_HOME", "/default-codex"),
        ]);
        let of = |account: &Account| AgentSource::for_account(&env, account.clone()).unwrap();
        assert_eq!(
            of(&claude).source,
            Source::Json("/state/usage/claude@work.json".into()),
            "the built-in fetch's reading is the state directory's, not the folder a tick writes in"
        );
        let own_fetch = env_of(&[("USAGE_FETCH_claude_work", "/w.sh")]);
        assert_eq!(
            AgentSource::for_account(&own_fetch, claude.clone())
                .unwrap()
                .source,
            Source::ClaudeCache(claude.dir.join("usage-cache.json")),
            "an account's own fetch writes the folder's cache"
        );
        let shared_store = env_of(&[
            ("HARNESS_STATE", "/state"),
            ("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/store"),
        ]);
        let source = AgentSource::for_account(&shared_store, claude.clone()).unwrap();
        assert_eq!(
            (source.fetch, source.refusal),
            (Some(Fetch::Claude), None),
            "a stray CLAUDE_SECURESTORAGE_CONFIG_DIR caps no account at 0: it is unset for the fetch"
        );
        let stateless = env_of(&[]);
        let source = AgentSource::for_account(&stateless, claude.clone()).unwrap();
        assert_eq!(
            (source.source, source.fetch, source.refusal.as_deref()),
            (
                Source::Unset,
                None,
                Some(
                    "no usage fetch for this account: no state directory to keep the built-in fetch's reading in; set HARNESS_STATE or USAGE_FETCH_claude_work"
                )
            )
        );
        assert_eq!(
            (of(&claude).fetch, of(&claude).refusal),
            (Some(Fetch::Claude), None),
            "claude's own fetch would read another account's login: the built-in one reads its folder's"
        );
        assert_eq!(
            (of(&codex).source, of(&codex).fetch, of(&codex).refusal),
            (
                Source::CodexApp {
                    home: codex.dir.clone(),
                    reading: "/state/usage/codex@client-2.json".into(),
                    since_ms: 0,
                },
                Some(Fetch::CodexApp),
                None
            ),
            "a codex account's app server answers before its first run writes a rollout"
        );
        let own_codex_fetch = env_of(&[
            ("HARNESS_STATE", "/state"),
            ("USAGE_FETCH_codex_client_2", "/c.sh"),
        ]);
        let source = AgentSource::for_account(&own_codex_fetch, codex.clone()).unwrap();
        assert_eq!(
            (source.source, source.fetch),
            (
                Source::CodexSessions(codex.dir.join("sessions")),
                Some(Fetch::Command("/c.sh".into()))
            ),
            "a fetch of its own keeps the rollouts it was written beside"
        );
        let both = env_of(&[
            ("HARNESS_STATE", "/state"),
            ("USAGE_SOURCE_codex_client_2", "codex-app"),
            ("USAGE_FETCH_codex_client_2", "/c.sh"),
        ]);
        assert!(
            AgentSource::for_account(&both, codex.clone())
                .unwrap_err()
                .starts_with("USAGE_FETCH_codex_client_2: codex-app:")
        );
        let foreign = env_of(&[
            ("HARNESS_STATE", "/state"),
            ("USAGE_SOURCE_claude_work", "codex-app"),
        ]);
        assert!(
            AgentSource::for_account(&foreign, claude.clone())
                .unwrap_err()
                .contains("reads codex's usage, not claude's")
        );
        assert_eq!(
            AgentSource::from_env(&env, "claude").unwrap().fetch,
            Some(Fetch::Command("/f.sh".into())),
            "the default account keeps claude's fetch"
        );
        let own = env_of(&[
            ("USAGE_SOURCE_codex_client_2", "codex-sessions"),
            ("USAGE_SOURCE_claude_work", "json:/w.json"),
            ("USAGE_FETCH_claude_work", "/w.sh"),
        ]);
        let of = |account: &Account| AgentSource::for_account(&own, account.clone()).unwrap();
        assert_eq!(of(&claude).source, Source::Json("/w.json".into()));
        assert_eq!(of(&claude).fetch, Some(Fetch::Command("/w.sh".into())));
        assert_eq!(
            of(&codex).source,
            Source::CodexSessions(codex.dir.join("sessions")),
            "a bare codex-sessions names the account's own"
        );
        let inherited = env_of(&[
            ("HARNESS_STATE", "/state"),
            ("USAGE_SOURCE_codex", "json:/c.json"),
            ("USAGE_FETCH_codex", "/c.sh"),
        ]);
        let of = |account: &Account| AgentSource::for_account(&inherited, account.clone()).unwrap();
        assert_eq!(
            (of(&codex).source, of(&codex).fetch),
            (
                Source::CodexApp {
                    home: codex.dir.clone(),
                    reading: "/state/usage/codex@client-2.json".into(),
                    since_ms: 0,
                },
                Some(Fetch::CodexApp)
            ),
            "an account never takes its agent's source or fetch"
        );
        let weekly = env_of(&[(
            "USAGE_SOURCE_claude_work",
            "claude-cache-weekly:/w/usage-cache.json",
        )]);
        let source = AgentSource::for_account(&weekly, claude.clone()).unwrap();
        assert_eq!(
            source.source,
            Source::ClaudeCacheWeekly("/w/usage-cache.json".into())
        );
        assert_eq!(
            (source.fetch, source.refusal.as_deref()),
            (
                None,
                Some(
                    "no usage fetch for this account: the built-in fetch writes only its own reading; set USAGE_FETCH_claude_work"
                )
            ),
            "the built-in fetch never writes a path another seat could read"
        );
        let bad = env_of(&[("USAGE_SOURCE_claude_work", "s3://x")]);
        assert!(
            AgentSource::for_account(&bad, claude.clone())
                .unwrap_err()
                .starts_with("USAGE_SOURCE_claude_work")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_accounts_fetch_runs_with_its_folder_and_its_own_credentials() {
        let root = std::env::temp_dir().join(format!("usage-fetch-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let claude = account_dir(&root, "claude", "work");
        let codex = account_dir(&root, "codex", "home");
        let env = env_of(&[]);
        let source = AgentSource::for_account(
            &env_of(&[("USAGE_FETCH_claude_work", "/w.sh")]),
            claude.clone(),
        )
        .unwrap();
        let cache = claude.dir.join("usage-cache.json").display().to_string();
        let dir = claude.dir.display().to_string();
        assert_eq!(
            source.fetch_env(),
            (
                vec![
                    ("CLAUDE_CONFIG_DIR".to_owned(), dir.clone()),
                    ("USAGE_CACHE".to_owned(), cache.clone())
                ],
                crate::accounts::credentials().to_vec()
            )
        );
        std::fs::write(claude.dir.join(".credentials.json"), "{}").unwrap();
        let credentials = claude.dir.join(".credentials.json").display().to_string();
        assert_eq!(
            source.fetch_env().0,
            [
                ("CLAUDE_CONFIG_DIR".to_owned(), dir),
                ("USAGE_CACHE".to_owned(), cache),
                ("USAGE_CREDENTIALS_FILE".to_owned(), credentials)
            ]
        );
        let codex = AgentSource::for_account(&env, codex.clone()).unwrap();
        let (set, remove) = codex.fetch_env();
        assert_eq!(set[0].0, "CODEX_HOME");
        assert!(
            remove.contains(&"USAGE_CACHE") && remove.contains(&"OPENAI_API_KEY"),
            "a sessions source is no file to name, and the default account's key never reaches it: {remove:?}"
        );
        assert_eq!(
            AgentSource::from_env(&env_of(&[("HOME", "/h")]), "claude")
                .unwrap()
                .fetch_env(),
            (Vec::new(), Vec::new())
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // An account's folder is refused on Windows (`crate::os`).
    #[cfg(unix)]
    #[test]
    fn caps_cooldowns_and_the_pool_count_per_account() {
        let dir = std::env::temp_dir().join(format!("usage-pool-accounts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("accounts");
        let work = account_dir(&root, "claude", "work");
        let home = account_dir(&root, "claude", "home");
        account_dir(&root, "codex", "gone");
        std::fs::remove_dir(root.join("codex/codex-gone")).unwrap();
        let cache = |account: &Account, five: u32| {
            std::fs::write(
                account.dir.join("usage-cache.json"),
                format!(
                    r#"{{"timestamp": {}, "data": {{"fiveHourPercent": {five}, "weeklyPercent": 10}}}}"#,
                    now_ms()
                ),
            )
            .unwrap();
        };
        cache(&work, 65);
        cache(&home, 75);
        std::fs::create_dir_all(dir.join("state/model-cooldown")).unwrap();
        let state = dir.join("state").display().to_string();
        let root_text = root.display().to_string();
        let env = env_of(&[
            (
                "TICK_MODELS",
                "claude@work:opus claude@home:opus claude@home:sonnet codex@gone:gpt",
            ),
            ("AGENT_ACCOUNTS_DIR", &root_text),
            ("USAGE_FETCH_claude_work", "/no-fetch"),
            ("USAGE_FETCH_claude_home", "/no-fetch"),
            ("HARNESS_STATE", &state),
            ("MAX_SLOTS", "8"),
        ]);
        let both = pool(&env).unwrap();
        let caps: Vec<(String, u32)> = both
            .agents
            .iter()
            .map(|usage| (usage.key(), usage.cap))
            .collect();
        assert_eq!(
            caps,
            [
                ("claude@work".to_owned(), 4),
                ("claude@home".to_owned(), 1),
                ("codex@gone".to_owned(), 0)
            ]
        );
        assert_eq!(
            both.pool_cap, 5,
            "each account's cap counts toward the pool"
        );
        assert!(
            matches!(&both.agents[2].reading, Freshness::Unreadable(why) if why.contains("codex-gone")),
            "{:?}",
            both.agents[2].reading
        );
        std::fs::write(dir.join("state/model-cooldown/claude@home:opus"), "").unwrap();
        assert_eq!(
            pool(&env).unwrap().pool_cap,
            5,
            "claude@home:sonnet still runs"
        );
        std::fs::write(dir.join("state/model-cooldown/claude@home:sonnet"), "").unwrap();
        let cooled = pool(&env).unwrap();
        assert_eq!(
            (cooled.pool_cap, cooled.cooling),
            (4, vec!["claude@home".to_owned()])
        );
        std::fs::remove_dir_all(dir.join("state/model-cooldown")).unwrap();
        std::fs::create_dir_all(dir.join("state/accounts")).unwrap();
        std::fs::write(
            dir.join("state/accounts/claude@work.json"),
            r#"{"state": "signed_out", "method": null, "expires_at": null, "checked_at": 1}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("state/accounts/claude@home.json"),
            r#"{"state": "unknown", "method": null, "expires_at": null, "checked_at": 1}"#,
        )
        .unwrap();
        let signed_out = pool(&env).unwrap();
        assert_eq!(
            (signed_out.agents[0].cap, signed_out.agents[1].cap),
            (0, 1),
            "signed out allows nothing; unknown blocks nothing"
        );
        assert_eq!(signed_out.pool_cap, 1);
        let state_path = dir.join("state");
        let candidates = [
            Candidate {
                entry: Entry::parse("claude@work:opus", "claude").unwrap(),
                cooling: cooling(
                    &state_path,
                    &Entry::parse("claude@work:opus", "claude").unwrap(),
                    Duration::from_secs(60),
                ),
                cap: signed_out.agents[0].cap,
                running: 0,
            },
            Candidate {
                entry: Entry::parse("claude@home:opus", "claude").unwrap(),
                cooling: false,
                cap: signed_out.agents[1].cap,
                running: 0,
            },
        ];
        assert_eq!(
            pick(&candidates, &[], false).map(ToString::to_string),
            Some("claude@home:opus".to_owned()),
            "a signed-out account is passed over for the next"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_claude_account_without_its_own_fetch_reads_through_the_built_in_one() {
        let dir = std::env::temp_dir().join(format!("usage-no-fetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("accounts");
        account_dir(&root, "claude", "work");
        let reading = dir.join("state/usage/claude@work.json");
        std::fs::create_dir_all(reading.parent().unwrap()).unwrap();
        std::fs::write(
            &reading,
            format!(
                r#"{{"timestamp": {}, "windows": [{{"name": "weekly", "used_pct": 10, "window_minutes": 10080}}]}}"#,
                now_ms()
            ),
        )
        .unwrap();
        let root_text = root.display().to_string();
        let state = dir.join("state").display().to_string();
        // An empty Keychain, so the reason is the same on macOS as elsewhere.
        let security = dir.join("security");
        crate::accounts::tests::write_executable(&security, "#!/bin/sh\nexit 44\n");
        let security = security.display().to_string();
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", &root_text),
            ("HARNESS_STATE", &state),
            ("USAGE_FETCH", "/f.sh"),
            ("KHEMOO_TEST_SECURITY", &security),
        ]);
        let usage = agent_usage(&env, &settings(&[]), "claude", Some("work"), false).unwrap();
        assert_eq!(
            (usage.cap, usage.reading),
            (8, Freshness::Fresh),
            "the reading the built-in fetch writes is read"
        );
        std::fs::remove_file(&reading).unwrap();
        let in_tick = env_of(&[
            ("AGENT_ACCOUNTS_DIR", &root_text),
            ("HARNESS_STATE", &state),
            ("HARNESS_TICK", "slot1 tick"),
        ]);
        let usage = agent_usage(&in_tick, &settings(&[]), "claude", Some("work"), true).unwrap();
        let Freshness::Unreadable(why) = usage.reading else {
            panic!("{:?}", usage.reading)
        };
        assert!(
            why.ends_with("No such file or directory (os error 2)"),
            "a tick's check reads, and never runs the built-in fetch: {why}"
        );
        let usage = agent_usage(&env, &settings(&[]), "claude", Some("work"), true).unwrap();
        let Freshness::Unreadable(why) = usage.reading else {
            panic!("{:?}", usage.reading)
        };
        assert!(
            usage.cap == 0
                && why.starts_with("the usage fetch failed: no Claude Code sign-in in ")
                && why.ends_with(&format!(
                    "{}: sign the account in",
                    root.join("claude/claude-work/.credentials.json").display()
                )),
            "with no sign-in to read, its reason is the reading's: {why}"
        );
        let first = claude::last_failure(&reading).unwrap();
        assert_eq!(format!("the usage fetch failed: {}", first.reason), why);
        let usage = agent_usage(&env, &settings(&[]), "claude", Some("work"), true).unwrap();
        assert_eq!(
            (claude::last_failure(&reading).unwrap(), usage.reading),
            (
                claude::Failure {
                    at_ms: first.at_ms,
                    reason: first.reason.clone()
                },
                Freshness::Unreadable(why.clone())
            ),
            "within USAGE_REFRESH_AFTER of a failure it is not tried again, and says why"
        );
        std::fs::write(
            &reading,
            format!(
                r#"{{"timestamp": {}, "windows": [{{"name": "weekly", "used_pct": 10, "window_minutes": 10080}}]}}"#,
                first.at_ms - 7_200_000
            ),
        )
        .unwrap();
        let usage = agent_usage(&env, &settings(&[]), "claude", Some("work"), false).unwrap();
        assert_eq!(
            (usage.cap, usage.reading),
            (0, Freshness::Unreadable(why.clone())),
            "a stale reading older than the failure shows the failure's reason"
        );
        std::thread::sleep(Duration::from_millis(5));
        agent_usage(
            &env,
            &settings(&[("USAGE_REFRESH_AFTER", "0")]),
            "claude",
            Some("work"),
            true,
        )
        .unwrap();
        assert!(
            claude::last_failure(&reading).unwrap().at_ms > first.at_ms,
            "past USAGE_REFRESH_AFTER it is tried again"
        );
        let state = dir.join("state");
        let lock = crate::accounts::tests::held(&state);
        assert!(crate::accounts::first_time(
            &lock,
            &state,
            "claude@work",
            "refused",
            true
        ));
        assert!(!crate::accounts::first_time(
            &lock,
            &state,
            "claude@work",
            "refused",
            true
        ));
        assert!(!crate::accounts::first_time(
            &lock,
            &state,
            "claude@work",
            "refused",
            false
        ));
        assert!(crate::accounts::first_time(
            &lock,
            &state,
            "claude@work",
            "refused",
            true
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // An account's folder is refused on Windows (`crate::os`).
    #[cfg(unix)]
    #[test]
    fn two_seats_reading_one_file_are_refused_when_one_is_an_account() {
        let dir = std::env::temp_dir().join(format!("usage-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("accounts");
        account_dir(&root, "codex", "a");
        let root_text = root.display().to_string();
        let shared = env_of(&[
            ("AGENT_ACCOUNTS_DIR", &root_text),
            ("TICK_MODELS", "codex:x codex@a:x"),
            ("USAGE_SOURCE_codex", "json:/shared.json"),
            ("USAGE_SOURCE_codex_a", "json:/shared.json"),
        ]);
        assert_eq!(
            pool(&shared).unwrap_err(),
            "codex and codex@a both read their usage from /shared.json: give each account a source of its own"
        );
        let defaults = env_of(&[
            ("TICK_MODELS", "codex:x agy:g"),
            ("USAGE_SOURCE_codex", "json:/shared.json"),
            ("USAGE_SOURCE_agy", "json:/shared.json"),
        ]);
        assert!(
            pool(&defaults).is_ok(),
            "two default seats sharing a file are as they were without accounts"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_entry_naming_an_account_needs_a_model() {
        assert_eq!(
            Entry::parse("claude@work", "claude").unwrap_err(),
            "'claude@work' names an account but no model: write agent@account:model"
        );
        assert_eq!(
            Entry::parse("claude-opus-4@20250514", "claude")
                .unwrap()
                .to_string(),
            "claude:claude-opus-4@20250514",
            "a bare model holding @ is no account, as it was without accounts"
        );
        assert!(Entry::parse("codex@lab", "claude").is_err());
        assert!(
            Entry::parse("agy@lab", "claude").is_err(),
            "agy@<name> alone is no model either"
        );
        assert_eq!(
            Entry::parse("aider@work", "claude").unwrap().model,
            "aider@work",
            "only a known agent's name before @ makes it an account"
        );
        assert_eq!(
            Entry::parse("claude:claude-opus-4@20250514", "claude")
                .unwrap()
                .model,
            "claude-opus-4@20250514",
            "a model named with its agent may hold @, as a Vertex model does"
        );
    }
}
