//! `harness accounts`: the agent CLI accounts under `AGENT_ACCOUNTS_DIR`, whether each is signed in,
//! and the ticks its usage allows.
//!
//! An account is a folder the owner signed in to once with the agent's own CLI, by hand or through
//! `khemoo accounts add` ([`crate::khemoo`]): `<root>/claude/claude-<name>` is run as
//! `CLAUDE_CONFIG_DIR` and `<root>/codex/codex-<name>` as `CODEX_HOME`. agy has none: it keeps its
//! one sign-in in the OS keyring and its config under `~/.gemini/antigravity-cli`, which no
//! variable moves. The ticks' side never creates one or signs in: it names the folder a tick runs
//! with, and asks the agent's CLI whether that folder is signed in. The account whose sign-in
//! `khemoo accounts use` moved into the agent's default store runs on that store instead
//! ([`Account::sign_in_env`]). Of the CLI's answer only the
//! fields [`SignIn`] holds are kept, so no email, organization or token reaches a file, a log, the
//! dashboard or the supervisor. The one credential read is a Claude account's access token, by its
//! built-in usage fetch ([`crate::usage::claude`]), which keeps nothing of it.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::dashboard::command::{self, Environment};
use crate::dashboard::files;
use crate::supervisor::{epoch_of, iso_of, now_s};
use crate::usage::{self, AgentUsage, Lookup};

/// The agents an account can belong to, each with the variable that points its CLI at a folder.
const AGENTS: [(&str, &str); 2] = [("claude", "CLAUDE_CONFIG_DIR"), ("codex", "CODEX_HOME")];
/// The variables other than a folder through which any agent's CLI signs in: a key, a token, a
/// cloud provider's credentials or the switch to one, and the harness's own pointer at the default
/// account's credentials file. A tick, fetch or sign-in check on an account runs without every one of
/// them, its own agent's and the others', since a tick may start another agent as a sub-agent: the
/// default account must never sign in on an account's behalf. Read from Claude Code 2.1.332 and
/// Codex 0.155.1, from the Antigravity CLI's documentation for agy 1.5.19, and from what Google's
/// SDKs and gcloud read. `CLAUDE_SECURESTORAGE_CONFIG_DIR` names one Keychain store for every
/// folder, so with it set every account would read and renew one sign-in. Unsetting them is
/// defence in depth, not a boundary: the keyring and the home folder an agy or a gcloud login
/// keeps its credentials in are shared.
const CREDENTIALS: [&str; 33] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "AWS_BEARER_TOKEN_BEDROCK",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "OPENAI_IDENTITY_TOKEN_FILE",
    "GEMINI_API_KEY",
    "GOOGLE_GEMINI_BASE_URL",
    "AGY_ADC_AUTH",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_API_KEY",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_GENAI_USE_GCA",
    "GOOGLE_CLOUD_ACCESS_TOKEN",
    "GEMINI_DEFAULT_AUTH_TYPE",
    "GOOGLE_CLOUD_PROJECT",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CONFIG",
    "CLOUDSDK_AUTH_ACCESS_TOKEN_FILE",
    "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
    "USAGE_CREDENTIALS_FILE",
];
/// How long a sign-in check holds: the launcher fires every couple of minutes, and no firing should
/// wait on the agents' CLIs.
pub const STATUS_TTL_S: u64 = 300;
const STATUS_TIMEOUT: Duration = Duration::from_secs(20);
const STATUS_OUTPUT: usize = 64 * 1024;
const STATUS_FILE: u64 = 4096;
/// How many entries of one agent's folder are looked at.
const DIR_LIMIT: usize = 1000;

#[derive(clap::Args)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "\
With no subcommand, prints each account folder under AGENT_ACCOUNTS_DIR: whether it is signed in and
how, when the sign-in ends where the CLI says, and its usage reading. A sign-in checked more than
five minutes ago is checked again first, and an account with no reading, or one past USAGE_MAX_AGE,
fetched again, at most 30 s in all (a Claude account without its own fetch reads its folder's access
token to ask for its usage).
Reads AGENT_ACCOUNTS_DIR, AGENT_BIN_<agent>, HARNESS_STATE, MAX_SLOTS, TICK_WIDTH and the USAGE_*
keys docs/INSTANCE.md gives from the environment."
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
    /// Print, one a line, the env(1) arguments a tick on each agent@account runs with: an `--unset`
    /// of each credential variable of its agent, then `VARIABLE=folder`, and for the account the
    /// default store holds `CLAUDE_SECURESTORAGE_CONFIG_DIR=` too, or `CODEX_HOME` naming the
    /// default folder; exit 1, naming each, when any folder is missing or refused, or while
    /// `khemoo accounts use` moves its agent's sign-ins. A bare codex or agy prints nothing, and
    /// is refused only while its default store is being moved.
    Env {
        #[arg(required = true)]
        accounts: Vec<String>,
    },
}

pub fn run(args: &Args) -> ExitCode {
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    match &args.command {
        Some(Sub::Env { accounts }) => env_command(&env, accounts),
        None => match report(&env, args.json) {
            Ok(code) => code,
            Err(message) => {
                eprintln!("harness accounts: {message}");
                ExitCode::from(2)
            }
        },
    }
}

/// The variable that points `agent`'s CLI at an account folder.
pub fn variable(agent: &str) -> Option<&'static str> {
    AGENTS
        .iter()
        .find(|(name, _)| *name == agent)
        .map(|(_, variable)| *variable)
}

/// The variables a tick, fetch or sign-in check on any account runs without.
pub fn credentials() -> &'static [&'static str] {
    &CREDENTIALS
}

/// `<root>/<agent>/.default`: the name of the account whose sign-in the agent's default store holds,
/// which `khemoo accounts use` ([`crate::swap`]) writes. That account's folder then holds no
/// sign-in of its own, so its CLI is pointed at the default store.
pub const DEFAULT_MARKER: &str = ".default";

/// The name `<agent_dir>/.default` gives, a regular file in the private agent folder, its newline
/// optional. A marker that cannot be read names none: the account then runs on its own folder, which holds no sign-in, and reads
/// signed out rather than run on another's.
pub fn default_name(agent_dir: &Path) -> Option<String> {
    use std::io::Read as _;
    let mut text = String::new();
    crate::regular::open(&agent_dir.join(DEFAULT_MARKER))
        .ok()?
        .take(64)
        .read_to_string(&mut text)
        .ok()?;
    let name = text.strip_suffix('\n').unwrap_or(&text);
    if !valid_name(name) {
        return None;
    }
    // A marker naming an account whose folder holds its own sign-in is not one a swap wrote: the
    // folder of the account the default store holds holds none.
    let agent = agent_dir.file_name()?.to_str()?;
    let folder = agent_dir.join(format!("{agent}-{name}"));
    let own = match agent {
        "claude" => crate::regular::open(&folder.join(".credentials.json"))
            .ok()
            .and_then(|file| {
                let mut text = String::new();
                file.take(1 << 20).read_to_string(&mut text).ok()?;
                serde_json::from_str::<Value>(&text).ok()
            })
            .is_some_and(|value| value.get("claudeAiOauth").is_some()),
        "codex" => std::fs::symlink_metadata(folder.join("auth.json")).is_ok(),
        _ => std::fs::symlink_metadata(folder.join("oauth-token")).is_ok(),
    };
    (!own).then(|| name.to_owned())
}

/// The folder an agent's CLI keeps its default sign-in under, as the owner's own CLI finds it with
/// neither `CLAUDE_CONFIG_DIR` nor `CODEX_HOME` set: `~/.claude` or `~/.codex`, the home being
/// `USERPROFILE` on Windows.
pub fn default_dir(agent: &str) -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())?;
    match agent {
        "claude" => Some(home.join(".claude")),
        "codex" => Some(home.join(".codex")),
        _ => None,
    }
}

/// An account name: 1 to 32 of a-z, 0-9 and `-`, starting with a letter or a digit.
pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes[0] != b'-'
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// An account name as a setting's name carries it: `-` cannot appear there, so it reads `_`.
pub fn key_name(name: &str) -> String {
    name.replace('-', "_")
}

/// An account folder that passed [`Account::resolve`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub agent: String,
    pub name: String,
    pub dir: PathBuf,
}

/// The file in an account's folder that holds its CLI's sign-in.
#[cfg(windows)]
fn sign_in_file(agent: &str) -> Option<&'static str> {
    match agent {
        "claude" => Some(".credentials.json"),
        "codex" => Some("auth.json"),
        _ => None,
    }
}

impl Account {
    /// `<AGENT_ACCOUNTS_DIR>/<agent>/<agent>-<name>`, refused unless both folders below the root
    /// are real directories, not symlinks, and all three are this user's and writable by no one
    /// else: whoever could write there would choose the login a tick runs with. On macOS every user
    /// shares the `staff` group, so a group-writable folder is as open as a world-writable one. The
    /// root itself may be a symlink, except on Windows, which reads an owner without following one.
    /// There the account's folder is refused too when anyone else may read it: what its CLI writes
    /// there, the sign-in included, takes the folder's entries, where on Unix it takes the CLI's
    /// own mode.
    pub fn resolve(env: Lookup, agent: &str, name: &str) -> Result<Self, String> {
        let account = Self::locate(env, agent, name)?;
        own_dir(&account.dir)?;
        #[cfg(windows)]
        match crate::os::check(&account.dir, true) {
            Ok(()) => {}
            Err(crate::os::Refused::Grants { who, write: false }) => {
                return Err(format!(
                    "{} lets {who} read it, and with it the sign-in kept there: khemoo accounts \
login {} narrows it to this user, SYSTEM and the Administrators",
                    account.dir.display(),
                    account.key()
                ));
            }
            Err(refused) => return Err(refused.message(&account.dir)),
        }
        // A file keeps entries of its own when the folder is narrowed, and Everyone may pass
        // through a folder it cannot list, so the sign-in file is checked itself.
        #[cfg(windows)]
        if let Some(name) = sign_in_file(&account.agent) {
            let file = account.dir.join(name);
            if let Err(refused) = crate::os::check_file(&file) {
                return Err(format!(
                    "{} {}, so others may have its sign-in: remove it, or give it the folder's \
entries with icacls \"{0}\" /reset, then sign in again with khemoo accounts login {} so the token \
changes",
                    file.display(),
                    refused.reason(),
                    account.key()
                ));
            }
        }
        Ok(account)
    }

    /// The account as [`Account::resolve`] finds it, with the root and the agent's folder checked
    /// but the account's own folder not looked at, so it can be made.
    pub fn locate(env: Lookup, agent: &str, name: &str) -> Result<Self, String> {
        if variable(agent).is_none() {
            return Err(format!(
                "{agent} has no account folders: only claude and codex do"
            ));
        }
        if !valid_name(name) {
            return Err(format!(
                "'{name}' is not an account name: 1 to 32 of a-z, 0-9 and -, not starting with -"
            ));
        }
        let parent = private_root(env)?.join(agent);
        let dir = parent.join(format!("{agent}-{name}"));
        own_dir(&parent)?;
        Ok(Self {
            agent: agent.to_owned(),
            name: name.to_owned(),
            dir,
        })
    }

    pub fn key(&self) -> String {
        format!("{}@{}", self.agent, self.name)
    }

    pub fn variable(&self) -> &'static str {
        variable(&self.agent).unwrap_or_default()
    }

    /// Whether the agent's default store holds this account's sign-in ([`DEFAULT_MARKER`]).
    pub fn is_default(&self) -> bool {
        self.dir
            .parent()
            .and_then(default_name)
            .is_some_and(|name| name == self.name)
    }

    /// The variables the account's CLI runs with: its folder variable naming the folder, unless the
    /// default store holds its sign-in. A claude account then keeps its folder for its settings,
    /// with `CLAUDE_SECURESTORAGE_CONFIG_DIR` empty, which pins the default credential store and
    /// its locks (Claude Code 2.1.144 on; seen with 2.1.353). A codex account keeps its sign-in in
    /// `CODEX_HOME` itself, so it runs on the default folder.
    pub fn sign_in_env(&self) -> Vec<(String, String)> {
        let own = (self.variable().to_owned(), self.dir.display().to_string());
        if !self.is_default() {
            return vec![own];
        }
        match self.agent.as_str() {
            "claude" => vec![
                own,
                ("CLAUDE_SECURESTORAGE_CONFIG_DIR".to_owned(), String::new()),
            ],
            // No home to find the default folder by: the account's own, which holds no sign-in,
            // reads signed out.
            _ => match default_dir(&self.agent) {
                Some(dir) => vec![(self.variable().to_owned(), dir.display().to_string())],
                None => vec![own],
            },
        }
    }

    /// When the default store took the account's sign-in: the marker's time, while it names it.
    pub fn default_since_ms(&self) -> Option<u64> {
        self.is_default().then_some(())?;
        marker_since_ms(self.dir.parent()?)
    }

    /// The folder the account's CLI keeps its sign-in under, and Codex its sessions: the default
    /// one while it holds the account's sign-in, else the account's own.
    pub fn store_dir(&self) -> Option<PathBuf> {
        if self.is_default() {
            default_dir(&self.agent)
        } else {
            Some(self.dir.clone())
        }
    }
}

/// When agy's store took the sign-in of the account `<root>/agy/.default` names: its reading from
/// before is another account's.
pub(crate) fn agy_since_ms(env: Lookup) -> Option<u64> {
    marker_since_ms(&root(env).ok()?.join("agy"))
}

/// When the agent folder `parent`'s [`DEFAULT_MARKER`] was last written: when the default store
/// took the sign-in it names.
fn marker_since_ms(parent: &Path) -> Option<u64> {
    let at = std::fs::symlink_metadata(parent.join(DEFAULT_MARKER))
        .ok()?
        .modified()
        .ok()?;
    u64::try_from(at.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis()).ok()
}

pub(crate) fn root(env: Lookup) -> Result<PathBuf, String> {
    let root = env("AGENT_ACCOUNTS_DIR").ok_or("AGENT_ACCOUNTS_DIR is not set")?;
    // The folder reaches a tick through `env VAR=folder`, one line of `harness accounts env`.
    if !Path::new(&root).is_absolute() || root.chars().any(char::is_control) {
        return Err(format!(
            "AGENT_ACCOUNTS_DIR: '{root}' is not an absolute path"
        ));
    }
    Ok(PathBuf::from(root))
}

/// The root, refused unless it is this user's and writable by no one else.
pub(crate) fn private_root(env: Lookup) -> Result<PathBuf, String> {
    let root = root(env)?;
    let meta = std::fs::metadata(&root).map_err(|error| format!("{}: {error}", root.display()))?;
    private(&root, &meta)?;
    Ok(root)
}

pub(crate) fn own_dir(path: &Path) -> Result<(), String> {
    let meta =
        std::fs::symlink_metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{} is a symlink", path.display()));
    }
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    private(path, &meta)
}

fn private(path: &Path, meta: &std::fs::Metadata) -> Result<(), String> {
    // Windows reads the owner without following a link, so there the root may not be one.
    #[cfg(windows)]
    {
        let _ = meta;
        crate::os::check(path, false).map_err(|refused| refused.message(path))
    }
    #[cfg(unix)]
    {
        if !crate::os::owned_by_me(path, meta) {
            return Err(format!("{} is another user's", path.display()));
        }
        if crate::os::others_may_write(meta) {
            return Err(format!(
                "{0} is writable by its group or every user: chmod go-w {0}",
                path.display()
            ));
        }
        Ok(())
    }
}

/// Every `<agent>-<name>` entry under the root's agent folders whose name is an account name, as
/// (agent, name), sorted.
pub fn found(env: Lookup) -> Result<Vec<(String, String)>, String> {
    let root = root(env)?;
    let mut found = Vec::new();
    for (agent, _) in AGENTS {
        let Ok(entries) = std::fs::read_dir(root.join(agent)) else {
            continue;
        };
        let prefix = format!("{agent}-");
        for entry in entries.take(DIR_LIMIT).flatten() {
            if let Some(name) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .filter(|name| valid_name(name))
            {
                found.push((agent.to_owned(), name.to_owned()));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// `<root>/agy/agy-<name>`, the empty folder that names agy's one sign-in, kept in the OS keychain:
/// a label for the owner that no tick runs with. The root and `<root>/agy` are checked as an
/// account's are, the folder itself not looked at, so it can be made.
pub fn agy_marker(env: Lookup, name: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err(format!(
            "'{name}' is not an account name: 1 to 32 of a-z, 0-9 and -, not starting with -"
        ));
    }
    let parent = private_root(env)?.join("agy");
    own_dir(&parent)?;
    Ok(parent.join(format!("agy-{name}")))
}

/// The names the `<root>/agy/agy-<name>` folders give agy's accounts, sorted, each folder checked
/// as an account folder is.
pub fn agy_names(env: Lookup) -> Result<Vec<String>, String> {
    let parent = root(env)?.join("agy");
    let Ok(entries) = std::fs::read_dir(&parent) else {
        return Ok(Vec::new());
    };
    let mut names: Vec<String> = entries
        .take(DIR_LIMIT)
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.strip_prefix("agy-")?.to_owned();
            valid_name(&name).then_some(name)
        })
        .collect();
    names.sort();
    for name in &names {
        own_dir(&agy_marker(env, name)?)?;
    }
    Ok(names)
}

/// The agy account whose sign-in agy's own store holds: the one `<root>/agy/.default` names, else
/// the one folder there is; none while no folder names one. Several folders and no marker naming
/// one of them are refused: which holds agy's sign-in is unknown.
pub fn agy_name(env: Lookup) -> Result<Option<String>, String> {
    let names = agy_names(env)?;
    let marked = default_name(&root(env)?.join("agy"));
    match (marked, names.as_slice()) {
        (Some(name), _) if names.contains(&name) => Ok(Some(name)),
        (_, []) => Ok(None),
        (None, [name]) => Ok(Some(name.clone())),
        _ => Err(format!(
            "{} each name an agy account, but {} names none of them as the one agy's own store \
holds: write that name to it",
            names
                .iter()
                .map(|name| format!("agy-{name}"))
                .collect::<Vec<_>>()
                .join(" and "),
            root(env)?.join("agy").join(DEFAULT_MARKER).display()
        )),
    }
}

/// agy's one account's name while no folder names it.
pub const AGY_DEFAULT: &str = "default";

/// agy's account `agy@<name>`, else `agy@default` while no folder names one, with its usage.
/// Its sign-in reads unknown: agy keeps it in the OS keychain, where nothing here asks for it.
pub fn agy_usage(env: Lookup, name: &str, now: u64) -> Result<AgentUsage, String> {
    let settings = usage::Settings::from_env(env)?;
    let mut agy = usage::agent_usage(env, &settings, "agy", None, false)?;
    agy.account = Some(name.to_owned());
    if let Some(why) = not_agys_reading(env, name, agy.taken_ms) {
        agy.reading = usage::Freshness::Unreadable(why);
        agy.windows.clear();
        agy.taken_ms = None;
        agy.cap = 0;
    }
    agy.sign_in = Some(SignIn {
        state: SignState::Unknown,
        method: None,
        expires_at: None,
        plan: None,
        checked_at: now,
        reason: Some("agy keeps it in the OS keychain".to_owned()),
    });
    Ok(agy)
}

/// Why agy's one reading, `agy usage` of whichever account agy's own store holds, is not `name`'s:
/// that store holds another's sign-in ([`agy_name`]), or held another's when it was taken.
fn not_agys_reading(env: Lookup, name: &str, taken_ms: Option<u64>) -> Option<String> {
    match agy_name(env) {
        Ok(None) => None,
        Ok(Some(holder)) if holder != name => Some(format!(
            "agy's usage is agy@{holder}'s, whose sign-in agy's own store holds"
        )),
        Ok(Some(_)) => {
            let since = agy_since_ms(env)?;
            taken_ms
                .is_some_and(|taken| taken < since)
                .then(|| usage::sources::NO_READING_YET.to_owned())
        }
        Err(why) => Some(why),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignState {
    SignedIn,
    SignedOut,
    /// The CLI gave no answer this reads, or has no way to ask: it blocks nothing.
    Unknown,
}

/// What an account's CLI said of its sign-in, and when it was asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignIn {
    pub state: SignState,
    /// How it is signed in, a word such as `claude.ai`, `api_key` or `chatgpt`.
    pub method: Option<String>,
    /// When the sign-in ends, an ISO time, where the CLI says.
    pub expires_at: Option<String>,
    /// The plan, a word such as `max_20x`, where the CLI says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub checked_at: u64,
    /// Why the state is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn method_word(text: &str) -> Option<String> {
    (!text.is_empty()
        && text.len() <= 32
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)))
    .then(|| text.to_owned())
}

/// What [`parse_claude`] keeps of an answer: its state, method, end and plan.
type ClaudeAnswer = (SignState, Option<String>, Option<String>, Option<String>);

/// `claude auth status --json`: its `loggedIn`, `authMethod`, `loginExpiresAt` and plan, the
/// `planTier` (such as `max_20x`) or else the `subscriptionType` (such as `max`). The email and
/// organization it prints beside them are never read.
fn parse_claude(stdout: &str) -> ClaudeAnswer {
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(stdout.trim()) else {
        return (SignState::Unknown, None, None, None);
    };
    let state = match doc.get("loggedIn") {
        Some(Value::Bool(true)) => SignState::SignedIn,
        Some(Value::Bool(false)) => SignState::SignedOut,
        _ => SignState::Unknown,
    };
    let method = doc
        .get("authMethod")
        .and_then(Value::as_str)
        .filter(|method| *method != "none")
        .and_then(method_word);
    let expires_at = doc
        .get("loginExpiresAt")
        .and_then(Value::as_str)
        .and_then(end_time);
    let plan = ["planTier", "subscriptionType"].iter().find_map(|field| {
        doc.get(*field)
            .and_then(Value::as_str)
            .and_then(method_word)
    });
    (state, method, expires_at, plan)
}

fn end_time(at: &str) -> Option<String> {
    (at.len() <= 40
        && at
            .bytes()
            .all(|byte| byte.is_ascii_digit() || b"-:.TZ+".contains(&byte))
        && epoch_of(at).is_some())
    .then(|| at.to_owned())
}

const UNREADABLE: &str = "unreadable answer";
/// Why a check did not ask: `khemoo accounts use` is moving the agent's sign-ins.
pub(crate) const MOVING: &str = "its sign-in is being moved";

/// `codex login status`, which answers on stderr: `Logged in using ChatGPT`, `Logged in using an
/// API key - <the key, masked>` or `Not logged in`. Only the method is kept, never the rest of the
/// line.
fn parse_codex(output: &str) -> (SignState, Option<String>) {
    for line in output.lines().map(str::trim) {
        if line == "Not logged in" {
            return (SignState::SignedOut, None);
        }
        if let Some(how) = line.strip_prefix("Logged in using ") {
            let method = if how == "ChatGPT" {
                Some("chatgpt".to_owned())
            } else if how.starts_with("an API key") {
                Some("api_key".to_owned())
            } else {
                None
            };
            return (SignState::SignedIn, method);
        }
    }
    (SignState::Unknown, None)
}

/// The agent's CLI: `AGENT_BIN_<agent>`, else its name, found on PATH.
pub(crate) fn bin(env: Lookup, agent: &str) -> String {
    env(&format!("AGENT_BIN_{agent}")).unwrap_or_else(|| agent.to_owned())
}

/// Asks the account's CLI for its sign-in status, with its variable set to the folder and every
/// agent's credential variables unset: none when it gives no answer, and an error while
/// `khemoo accounts use` moves the agent's sign-ins, which the swap lock, held shared meanwhile,
/// tells: a check then would read a store half moved, or renew a sign-in being moved.
fn ask(env: Lookup, account: &Account) -> Result<Option<command::Output>, String> {
    let _held = crate::swap::hold(&account.agent, account.dir.parent().unwrap_or(&account.dir))?;
    let words: &[&str] = if account.agent == "claude" {
        &["auth", "status", "--json"]
    } else {
        &["login", "status"]
    };
    let argv: Vec<String> = std::iter::once(bin(env, &account.agent))
        .chain(words.iter().map(|word| (*word).to_owned()))
        .collect();
    let environment = Environment::Exactly(check_env(std::env::vars(), account));
    Ok(command::run(&argv, environment, STATUS_TIMEOUT, STATUS_OUTPUT).ok())
}

/// The variables a sign-in check passes on: what a CLI needs to run, reach the network and the
/// OS keyring, and nothing else, since a launcher's or the dashboard's environment holds tokens
/// such as GitHub's. Names are matched without case, as Windows reads them.
const CHECK_PASSES: [&str; 38] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "TMPDIR",
    "SHELL",
    "TERM",
    // Linux's Secret Service, where a CLI may keep a sign-in, is reached over the session bus.
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "SystemRoot",
    "SystemDrive",
    "windir",
    "USERPROFILE",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "ComSpec",
    "PATHEXT",
    "TEMP",
    "TMP",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "NODE_USE_SYSTEM_CA",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "CODEX_CA_CERTIFICATE",
    "LANGUAGE",
];

/// `inherited` held to [`CHECK_PASSES`] and `LC_*`, with the account's [`Account::sign_in_env`]. A
/// sign-in in the terminal keeps the owner's environment instead ([`probe_env`]), a browser's
/// display among it.
pub(crate) fn check_env(
    inherited: impl Iterator<Item = (String, String)>,
    account: &Account,
) -> Vec<(String, String)> {
    let mut env = passed_env(inherited);
    env.extend(account.sign_in_env());
    env
}

/// `inherited` held to [`CHECK_PASSES`] and `LC_*`: what an agent's CLI asked by the harness runs
/// with, so no credential variable of the caller's signs it in.
pub(crate) fn passed_env(
    inherited: impl Iterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    inherited
        .filter(|(name, _)| {
            CHECK_PASSES
                .iter()
                .any(|passed| passed.eq_ignore_ascii_case(name))
                || name.starts_with("LC_")
        })
        .collect()
}

/// Asks the account's CLI whether it is signed in.
pub(crate) fn probe(env: Lookup, account: &Account, now: u64) -> SignIn {
    let mut sign_in = SignIn {
        state: SignState::Unknown,
        method: None,
        expires_at: None,
        plan: None,
        checked_at: now,
        reason: Some(UNREADABLE.to_owned()),
    };
    let output = match ask(env, account) {
        Ok(Some(output)) => output,
        Ok(None) => return sign_in,
        Err(_) => {
            sign_in.reason = Some(MOVING.to_owned());
            return sign_in;
        }
    };
    if account.agent == "claude" {
        (
            sign_in.state,
            sign_in.method,
            sign_in.expires_at,
            sign_in.plan,
        ) = parse_claude(&output.stdout);
    } else {
        (sign_in.state, sign_in.method) =
            parse_codex(&format!("{}\n{}", output.stdout, output.stderr));
    }
    if sign_in.state != SignState::Unknown {
        sign_in.reason = None;
    }
    sign_in
}

/// The email a signed-in claude account's `claude auth status --json` names, asked now and never
/// kept: only `khemoo accounts`'s terminal list shows it, so no file, log, JSON document, page or
/// supervisor ever holds one. Codex reports none, and no credential file is read for one.
pub fn email(env: Lookup, account: &Account) -> Option<String> {
    if account.agent != "claude" {
        return None;
    }
    let output = ask(env, account).ok()??;
    email_of(&output.stdout)
}

fn email_of(stdout: &str) -> Option<String> {
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(stdout.trim()) else {
        return None;
    };
    if doc.get("loggedIn") != Some(&Value::Bool(true)) {
        return None;
    }
    // Printed to a terminal: nothing that could move the cursor or spoof another line.
    doc.get("email")
        .and_then(Value::as_str)
        .filter(|email| {
            email.len() <= 254 && email.contains('@') && email.chars().all(|c| c.is_ascii_graphic())
        })
        .map(str::to_owned)
}

/// `inherited` without any agent's credential variables, with the account's
/// [`Account::sign_in_env`].
pub(crate) fn probe_env(
    inherited: impl Iterator<Item = (String, String)>,
    account: &Account,
) -> Vec<(String, String)> {
    let unset = credentials();
    inherited
        .filter(|(name, _)| !unset.contains(&name.as_str()) && name != account.variable())
        .chain(account.sign_in_env())
        .collect()
}

fn status_dir(state: &Path) -> PathBuf {
    state.join("accounts")
}

/// What `<state>/accounts/<key>.json` holds: the last check, and the state the launcher last logged.
#[derive(Serialize, Deserialize)]
struct Kept {
    #[serde(flatten)]
    sign_in: SignIn,
    #[serde(default)]
    logged: Option<SignState>,
}

/// The kept check, its fields held to what a check would keep, as the file is read back from disk,
/// never through a symlink.
fn kept(state: &Path, key: &str) -> Option<Kept> {
    let mut kept: Kept =
        crate::regular::read_text(&status_dir(state).join(format!("{key}.json")), STATUS_FILE)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())?;
    let sign_in = &mut kept.sign_in;
    sign_in.method = sign_in.method.as_deref().and_then(method_word);
    sign_in.expires_at = sign_in.expires_at.as_deref().and_then(end_time);
    sign_in.plan = sign_in.plan.as_deref().and_then(method_word);
    sign_in.reason = sign_in
        .reason
        .as_deref()
        .filter(|reason| {
            reason.len() <= 64
                && reason
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || " '._-".contains(c))
        })
        .map(str::to_owned);
    Some(kept)
}

/// The accounts' lock, held while the kept files are checked and written: two launchers' firings
/// must neither ask a CLI twice nor log one state twice.
pub struct Lock {
    _held: std::fs::File,
}

/// Takes the lock, or `None` while another process holds it.
pub fn lock(state: &Path) -> Option<Lock> {
    try_lock(state).ok().flatten()
}

/// Takes the lock: `Ok(None)` while another process holds it, an error when it cannot be taken
/// here at all, as when `<state>/accounts` is a symlink or another user's.
pub fn try_lock(state: &Path) -> Result<Option<Lock>, String> {
    let dir = status_dir(state);
    files::prepare_private_dir(&dir)?;
    let path = dir.join("lock");
    // Without blocking, and only a regular file: a FIFO planted at the path would hang the open,
    // and a device's lock is not ours.
    let file =
        crate::os::private_nonblocking(OpenOptions::new().write(true).create(true).truncate(false))
            .open(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
    if !file
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?
        .is_file()
    {
        return Err(format!("{} is not a regular file", path.display()));
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(Lock { _held: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(format!("{}: {error}", path.display())),
    }
}

/// Whether `what` holds of the account `key` now and did not at the last call, so the launcher
/// logs a lasting state once: `<state>/accounts/<key>.<what>` stands while it holds.
pub fn first_time(_lock: &Lock, state: &Path, key: &str, what: &str, holds: bool) -> bool {
    let mark = status_dir(state).join(format!("{key}.{what}"));
    if !holds {
        let _ = std::fs::remove_file(&mark);
        return false;
    }
    !mark.exists() && files::write_private(&mark, "").is_ok()
}

/// Keeps `sign_in` as the account `key`'s last check, with what the launcher last logged, so the
/// launcher still logs the change: an owner who has just signed in should not be shown the old
/// answer for five minutes. Unlike [`refresh`], an unreadable answer replaces a signed-out one,
/// since a sign-in has just succeeded.
pub fn record(_lock: &Lock, state: &Path, key: &str, sign_in: SignIn) {
    let logged = kept(state, key).and_then(|kept| kept.logged);
    if let Ok(text) = serde_json::to_string(&Kept { sign_in, logged }) {
        let _ = files::write_replacing(&status_dir(state).join(format!("{key}.json")), &text);
    }
}

/// Drops what is kept of the account `key`, its last check and the launcher's marks, so an account
/// made later under that name starts from none of it.
pub fn forget(_lock: &Lock, state: &Path, key: &str) {
    let prefix = format!("{key}.");
    let Ok(entries) = std::fs::read_dir(status_dir(state)) else {
        return;
    };
    for entry in entries.take(DIR_LIMIT).flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The last check of the account `key`, when one was made.
pub fn cached(state: &Path, key: &str) -> Option<SignIn> {
    kept(state, key).map(|kept| kept.sign_in)
}

/// Checks again each account whose last check is older than [`STATUS_TTL_S`], or dated ahead of
/// this host's clock. An answer this cannot read leaves a signed-out account signed out, since a CLI
/// that hangs once must not let it run, and a signed-in one unknown, since it was not seen signed
/// in. With `log`, as the launcher's refresh asks, returns a line for each account signed out since
/// the launcher last logged it, and for each signed in again, so a sign-out is logged once whichever
/// check found it.
pub fn refresh(
    _lock: &Lock,
    env: Lookup,
    state: &Path,
    accounts: &[Account],
    now: u64,
    log: bool,
) -> Vec<String> {
    let dir = status_dir(state);
    let mut lines = Vec::new();
    for account in accounts {
        let key = account.key();
        let before = kept(state, &key);
        let stale = stale(before.as_ref(), now);
        let mut after = match before {
            Some(last) if !stale => last,
            Some(last) => {
                let mut found = probe(env, account, now);
                if found.state == SignState::Unknown && last.sign_in.state == SignState::SignedOut {
                    found = SignIn {
                        checked_at: now,
                        ..last.sign_in
                    };
                }
                Kept {
                    sign_in: found,
                    logged: last.logged,
                }
            }
            None => Kept {
                sign_in: probe(env, account, now),
                logged: None,
            },
        };
        let changed = log
            && after.sign_in.state != SignState::Unknown
            && after.logged != Some(after.sign_in.state);
        if changed {
            match (after.logged, after.sign_in.state) {
                (_, SignState::SignedOut) => lines.push(format!(
                    "{key} is signed out; none of its ticks start until it signs in again"
                )),
                (Some(SignState::SignedOut), _) => lines.push(format!("{key} is signed in again")),
                _ => {}
            }
            after.logged = Some(after.sign_in.state);
        }
        if (stale || changed)
            && let Ok(text) = serde_json::to_string(&after)
        {
            let _ = files::write_replacing(&dir.join(format!("{key}.json")), &text);
        }
    }
    lines
}

/// Whether a kept check is due again: missing, older than [`STATUS_TTL_S`], or dated ahead of this
/// host's clock.
fn stale(kept: Option<&Kept>, now: u64) -> bool {
    kept.is_none_or(|last| {
        let at = last.sign_in.checked_at;
        at > now || now - at >= STATUS_TTL_S
    })
}

fn env_command(env: Lookup, keys: &[String]) -> ExitCode {
    let mut failed = false;
    for key in keys {
        let resolved = match usage::split_key(key) {
            Ok((agent, Some(name))) => Account::resolve(env, &agent, &name),
            // A bare agent runs on its default store, with no variable of its own, unless
            // `khemoo accounts use` is moving it.
            Ok((agent, None)) if matches!(agent.as_str(), "codex" | "agy") => {
                if let Some(why) = root(env)
                    .ok()
                    .and_then(|root| crate::swap::in_progress(&agent, Some(&root.join(&agent))))
                {
                    eprintln!("{key}: {why}");
                    failed = true;
                }
                continue;
            }
            Ok((_, None)) => Err("names no account".to_owned()),
            Err(message) => Err(message),
        };
        let resolved = resolved.and_then(|account| {
            match crate::swap::in_progress(&account.agent, account.dir.parent()) {
                Some(why) => Err(why),
                None => Ok(account),
            }
        });
        match resolved {
            Ok(account) => {
                for name in credentials() {
                    println!("--unset={name}");
                }
                for (name, value) in account.sign_in_env() {
                    println!("{name}={value}");
                }
            }
            Err(message) => {
                eprintln!("{key}: {message}");
                failed = true;
            }
        }
    }
    ExitCode::from(u8::from(failed))
}

/// Every account folder found, each with its reading, its cap and its last sign-in check.
pub fn usages(env: Lookup) -> Result<Vec<AgentUsage>, String> {
    let settings = usage::Settings::from_env(env)?;
    found(env)?
        .iter()
        .map(|(agent, name)| usage::agent_usage(env, &settings, agent, Some(name), false))
        .collect()
}

/// The days left before `expires_at`, rounded down; negative once it has passed.
pub fn days_left(expires_at: &str, now: u64) -> Option<i64> {
    let at = i64::try_from(epoch_of(expires_at)?).ok()?;
    let now = i64::try_from(now).ok()?;
    Some((at - now).div_euclid(86_400))
}

/// How many days before a sign-in ends the account reads [`State::Ending`]: Claude's lasts about a
/// month, and the owner needs time to sign in again before ticks stop.
pub const ENDING_DAYS: u64 = 7;

/// An account's one state, the worst that holds, in that order: the variants run worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    /// The CLI says it is not signed in.
    SignedOut,
    /// Its sign-in's end has passed.
    Ended,
    /// Its sign-in ends within [`ENDING_DAYS`].
    Ending,
    /// A usage window at its ceiling, or cooling after a usage limit.
    Limited,
    /// No reading it can be weighed by, unreadable or stale, so its cap is 0 whatever its sign-in.
    NoReading,
    /// A live tick, the supervisor, or the owner's own session or run is on it.
    Busy,
    Ready,
    /// Its sign-in cannot be told: agy's, or a check that failed or has not run.
    Unknown,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SignedOut => "signed-out",
            Self::Ended => "ended",
            Self::Ending => "ending",
            Self::Limited => "limited",
            Self::NoReading => "no-reading",
            Self::Busy => "busy",
            Self::Ready => "ready",
            Self::Unknown => "unknown",
        }
    }
}

/// An account's state with what the list and the dashboard show beside it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    pub state: State,
    /// Whole days left before its sign-in ends, negative once it has; null where the CLI gives no
    /// end.
    pub days_left: Option<i64>,
    pub plan: Option<String>,
    /// Which window is full, or where it runs.
    pub detail: Option<String>,
}

/// What the host's state folders say of the accounts beside their sign-ins: the usage ceiling, the
/// cooldowns and the live ticks.
#[derive(Clone, Debug, Default)]
pub struct Activity {
    pub ceiling: f64,
    /// The models the lists give each key, `agent@account` or a bare agent: `TICK_MODELS`,
    /// `LANE_MODEL` and `SUPERVISOR_MODEL`.
    pub models: BTreeMap<String, Vec<String>>,
    /// Each key's models cooling after a usage limit, with when each cooldown ends.
    pub cooling: BTreeMap<String, BTreeMap<String, u64>>,
    /// Where each key runs: `slot <n>` or `supervisor`, after its project's name in a projects
    /// folder, or `session` or `run` for the owner's own ([`crate::sessions`]).
    pub busy: BTreeMap<String, Vec<String>>,
}

impl Activity {
    /// Read now from the settings and every state folder of the host, as the usage caps count
    /// them: the lists' models, the cooldowns of `MODEL_COOLDOWN_S` and `harness ticks`' live
    /// ticks, and the owner's sessions khemoo keeps there. An entry of a list that does not parse
    /// names no model here (`check` refuses it), and a state folder whose ticks cannot be read adds
    /// none.
    pub fn read(env: Lookup) -> Result<Self, String> {
        let mut activity = Self {
            ceiling: usage::Settings::from_env(env)?.ceiling,
            ..Self::default()
        };
        let agent = env("TICK_AGENT").unwrap_or_else(|| "claude".to_owned());
        let listed = env("TICK_MODELS").unwrap_or_else(|| "claude-opus-5-5".to_owned());
        let extra = ["LANE_MODEL", "SUPERVISOR_MODEL"].map(|key| env(key).unwrap_or_default());
        for text in listed
            .split_whitespace()
            .chain(extra.iter().map(|text| text.trim()))
        {
            if let Ok(entry) = usage::Entry::parse(text, &agent) {
                let models = activity.models.entry(entry.key()).or_default();
                if !models.contains(&entry.model) {
                    models.push(entry.model);
                }
            }
        }
        let cooldown = usage::number(env, "MODEL_COOLDOWN_S", 1800)?;
        let Some(own) = usage::state_dir(env) else {
            return Ok(activity);
        };
        for (project, state) in crate::host::named_states(env, &own)? {
            if let Ok(entries) = std::fs::read_dir(state.join("model-cooldown")) {
                for entry in entries.take(DIR_LIMIT).flatten() {
                    let until = entry
                        .metadata()
                        .and_then(|meta| meta.modified())
                        .ok()
                        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|at| at.as_secs().saturating_add(cooldown));
                    let name = entry.file_name();
                    if let (Some((key, model)), Some(until)) =
                        (name.to_str().and_then(|n| n.split_once(':')), until)
                        && until > now_s()
                    {
                        let ends = activity
                            .cooling
                            .entry(key.to_owned())
                            .or_default()
                            .entry(model.to_owned())
                            .or_default();
                        *ends = (*ends).max(until);
                    }
                }
            }
            for tick in crate::ticks::scan(&state.to_string_lossy()).unwrap_or_default() {
                let at = match tick.kind {
                    crate::ticks::Kind::Supervisor => "supervisor".to_owned(),
                    _ => format!("slot {}", tick.slot),
                };
                let at = match &project {
                    Some(project) => format!("{project} {at}"),
                    None => at,
                };
                activity.busy.entry(tick.key()).or_default().push(at);
            }
            // The khemoo that started one kept it in its own state folder, which on a projects
            // host may be any project's.
            for (key, kind) in crate::sessions::live(&state) {
                activity
                    .busy
                    .entry(key)
                    .or_default()
                    .push(kind.as_str().to_owned());
            }
        }
        Ok(activity)
    }
}

/// The account's state: signed out, ended or ending as its last check says, else limited while a
/// usage window is at its ceiling or every model the lists give it cools down, else no-reading while
/// its reading is unreadable or stale, so it can run nothing, else busy while a tick runs on it,
/// else ready once seen signed in and unknown otherwise. Some of its models
/// cooling leave it usable: the detail names them. An agent with no account folders, agy, runs
/// on its one sign-in, so its ticks and cooldowns are its bare name's.
pub fn status(usage: &AgentUsage, activity: &Activity, now: u64) -> Status {
    let key = if variable(&usage.agent).is_some() {
        usage.key()
    } else {
        usage.agent.clone()
    };
    let sign_in = usage.sign_in.as_ref();
    let end = sign_in
        .filter(|sign_in| sign_in.state == SignState::SignedIn)
        .and_then(|sign_in| sign_in.expires_at.as_deref());
    let left_s = end
        .and_then(epoch_of)
        .and_then(|at| i64::try_from(at).ok())
        .zip(i64::try_from(now).ok())
        .map(|(at, now)| at - now);
    let full = usage
        .windows
        .iter()
        .find(|window| window.used_pct >= activity.ceiling);
    let busy = activity.busy.get(&key);
    let cooling = activity.cooling.get(&key);
    let all_cooling = activity.models.get(&key).is_some_and(|models| {
        models
            .iter()
            .all(|model| cooling.is_some_and(|cooling| cooling.contains_key(model)))
    });
    let cooling_text = cooling
        .filter(|cooling| !cooling.is_empty())
        .map(|cooling| {
            cooling
                .iter()
                .map(|(model, until)| format!("{model} cooling until {}Z", &iso_of(*until)[11..16]))
                .collect::<Vec<_>>()
                .join(", ")
        });
    let with_cooling = |first: Option<String>| match (first, cooling_text.clone()) {
        (Some(first), Some(cooling)) => Some(format!("{first}; {cooling}")),
        (first, cooling) => first.or(cooling),
    };
    let no_reading = match &usage.reading {
        usage::Freshness::Unreadable(why) => Some(why.clone()),
        usage::Freshness::Stale => Some("the reading is stale".to_owned()),
        _ => None,
    };
    let ending_s = i64::try_from(ENDING_DAYS * 86_400).unwrap_or(i64::MAX);
    let (state, detail) = match (sign_in.map(|sign_in| sign_in.state), left_s) {
        (Some(SignState::SignedOut), _) => (State::SignedOut, None),
        (_, Some(left)) if left <= 0 => (State::Ended, None),
        (_, Some(left)) if left < ending_s => (State::Ending, None),
        _ if full.is_some() => (
            State::Limited,
            full.map(|window| {
                format!(
                    "{} at {:.0} %",
                    usage::sources::window_label(&window.name, window.window_minutes),
                    window.used_pct
                )
            }),
        ),
        _ if all_cooling => (State::Limited, cooling_text.clone()),
        _ if no_reading.is_some() => (State::NoReading, with_cooling(no_reading)),
        _ if busy.is_some() => (State::Busy, with_cooling(busy.map(|at| at.join(", ")))),
        (Some(SignState::SignedIn), _) => (State::Ready, with_cooling(None)),
        _ => (State::Unknown, with_cooling(None)),
    };
    Status {
        state,
        days_left: end.and_then(|at| days_left(at, now)),
        plan: sign_in.and_then(|sign_in| sign_in.plan.clone()),
        detail,
    }
}

/// The sign-in as one phrase, for a line of text.
pub fn describe(sign_in: Option<&SignIn>, now: u64) -> String {
    let Some(sign_in) = sign_in else {
        return "sign-in not checked yet".to_owned();
    };
    let how = sign_in
        .method
        .as_ref()
        .map(|method| format!(" ({method})"))
        .unwrap_or_default();
    match sign_in.state {
        SignState::SignedOut => "signed out".to_owned(),
        SignState::Unknown => match &sign_in.reason {
            Some(reason) => format!("sign-in unknown ({reason})"),
            None => "sign-in unknown".to_owned(),
        },
        SignState::SignedIn => match &sign_in.expires_at {
            Some(at) => match days_left(at, now) {
                Some(days) if days < 0 => format!("signed in{how}, ended {at}"),
                Some(days) if days < i64::try_from(ENDING_DAYS).unwrap_or(i64::MAX) => format!(
                    "signed in{how}, ends {at}, in under {ENDING_DAYS} days: sign in again soon"
                ),
                _ => format!("signed in{how}, ends {at}"),
            },
            None => format!("signed in{how}"),
        },
    }
}

/// Every account folder found, as [`usages`] gives them, each sign-in older than [`STATUS_TTL_S`]
/// checked again first when there is a state directory to keep the answer in, and each account
/// with no reading, or one past `USAGE_MAX_AGE`, fetched again ([`usage::refresh_unread`]), with
/// `agy` agy's one sign-in among them. A check that cannot be made there is said on stderr, and the
/// list shows the checks kept.
pub fn listed(env: Lookup, now: u64, agy: bool) -> Result<Vec<AgentUsage>, String> {
    if let Some(state) = usage::state_dir(env)
        && let Err(why) = refresh_found(env, &state, now, usize::MAX)
    {
        eprintln!("sign-ins not checked again: {why}");
    }
    usage::refresh_unread(env, &seats(env, agy)?)?;
    usages(env)
}

/// Each account folder found as a seat, `(agent, Some(name))`, and with `agy` agy's one sign-in,
/// whose seat is its bare name.
pub fn seats(env: Lookup, agy: bool) -> Result<Vec<(String, Option<String>)>, String> {
    let mut seats: Vec<(String, Option<String>)> = found(env)?
        .into_iter()
        .map(|(agent, name)| (agent, Some(name)))
        .collect();
    if agy {
        seats.push(("agy".to_owned(), None));
    }
    Ok(seats)
}

/// How many sign-ins the dashboard checks again a round: each may take a CLI's whole timeout, and
/// the rest wait for the next round, a minute on.
pub const CHECKS_PER_ROUND: usize = 20;

/// Checks again, one at a time and at most `most`, each account folder found whose check in
/// `state` is older than [`STATUS_TTL_S`]. The accounts' lock is taken for each check alone, so a
/// sign-in or a removal in khemoo waits on one CLI at most; while another process holds it, that
/// account is passed over. A lock that cannot be taken at all, as when `<state>/accounts` is a
/// symlink, is an error.
pub fn refresh_found(env: Lookup, state: &Path, now: u64, most: usize) -> Result<(), String> {
    let accounts: Vec<Account> = found(env)?
        .iter()
        .filter_map(|(agent, name)| Account::resolve(env, agent, name).ok())
        .collect();
    let mut asked = 0;
    for account in &accounts {
        if asked == most {
            break;
        }
        if !stale(kept(state, &account.key()).as_ref(), now) {
            continue;
        }
        if let Some(lock) = try_lock(state)? {
            refresh(&lock, env, state, std::slice::from_ref(account), now, false);
            asked += 1;
        }
    }
    Ok(())
}

/// An account as one line of text: its sign-in, its cap, and its reading where it has one.
pub fn line(usage: &AgentUsage, now: u64) -> String {
    format!(
        "{}: {}; {}",
        usage.key(),
        describe(usage.sign_in.as_ref(), now),
        usage_text(usage)
    )
}

/// An account's cap, its reading where it has none to trust, and each window's use.
pub fn usage_text(usage: &AgentUsage) -> String {
    let reading = match &usage.reading {
        usage::Freshness::Unreadable(message) if message == usage::sources::NO_READING_YET => {
            ", no reading yet".to_owned()
        }
        usage::Freshness::Unreadable(message) => format!(", no reading ({message})"),
        usage::Freshness::Stale => ", the reading is stale".to_owned(),
        _ => String::new(),
    };
    let mut windows = String::new();
    for window in &usage.windows {
        let _ = write!(windows, " {}={}%", window.name, window.used_pct);
    }
    format!("cap {}{reading}{windows}", usage.cap)
}

fn report(env: Lookup, json: bool) -> Result<ExitCode, String> {
    if env("AGENT_ACCOUNTS_DIR").is_none() {
        if json {
            println!(r#"{{"accounts": []}}"#);
        } else {
            println!("accounts off: AGENT_ACCOUNTS_DIR is not set");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let now = now_s();
    let usages = listed(env, now, false)?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({ "accounts": usages }))
                .map_err(|error| error.to_string())?
        );
        return Ok(ExitCode::SUCCESS);
    }
    if usages.is_empty() {
        println!(
            "no account folder under {}",
            env("AGENT_ACCOUNTS_DIR").unwrap_or_default()
        );
    }
    for usage in &usages {
        println!("{}", line(usage, now));
    }
    Ok(ExitCode::SUCCESS)
}

// The accounts' CLIs are stood in for by shell scripts.
#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("accounts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn names_are_lowercase_words_and_map_to_setting_names() {
        for good in ["work", "a", "client-2", "0", &"x".repeat(32)] {
            assert!(valid_name(good), "{good}");
        }
        for bad in [
            "",
            "-a",
            "Work",
            "a_b",
            "a.b",
            "a/b",
            "a b",
            &"x".repeat(33),
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert_eq!(key_name("client-2"), "client_2");
    }

    #[test]
    fn each_agent_resolves_to_its_own_folder_and_variable() {
        let root = scratch("resolve");
        for agent in ["claude", "codex", "agy"] {
            std::fs::create_dir_all(root.join(agent).join(format!("{agent}-work"))).unwrap();
        }
        let env = env_of(&[("AGENT_ACCOUNTS_DIR", root.to_str().unwrap())]);
        let claude = Account::resolve(&env, "claude", "work").unwrap();
        assert_eq!(claude.dir, root.join("claude/claude-work"));
        assert_eq!(claude.variable(), "CLAUDE_CONFIG_DIR");
        assert_eq!(claude.key(), "claude@work");
        assert_eq!(
            Account::resolve(&env, "codex", "work").unwrap().variable(),
            "CODEX_HOME"
        );
        assert!(
            Account::resolve(&env, "agy", "work")
                .unwrap_err()
                .contains("only claude and codex do"),
            "agy keeps no account in a folder, whatever folders exist"
        );
        assert!(Account::resolve(&env, "aider", "work").is_err());
        assert!(
            Account::resolve(&env, "claude", "home")
                .unwrap_err()
                .contains("claude-home")
        );
        assert_eq!(
            found(&env).unwrap(),
            [
                ("claude".to_owned(), "work".to_owned()),
                ("codex".to_owned(), "work".to_owned())
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_symlinked_or_world_writable_folder_is_refused() {
        let root = scratch("refuse");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(root.join("claude/claude-open")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("claude/claude-link")).unwrap();
        std::fs::set_permissions(
            root.join("claude/claude-open"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("codex/codex-work")).unwrap();
        std::fs::set_permissions(root.join("codex"), std::fs::Permissions::from_mode(0o777))
            .unwrap();
        let env = env_of(&[("AGENT_ACCOUNTS_DIR", root.to_str().unwrap())]);
        let error = Account::resolve(&env, "claude", "link").unwrap_err();
        assert!(error.ends_with("is a symlink"), "{error}");
        let error = Account::resolve(&env, "claude", "open").unwrap_err();
        let open = root.join("claude/claude-open");
        assert_eq!(
            error,
            format!(
                "{0} is writable by its group or every user: chmod go-w {0}",
                open.display()
            )
        );
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o775)).unwrap();
        let error = Account::resolve(&env, "claude", "open").unwrap_err();
        assert!(
            error.contains("writable by its group"),
            "a group-writable folder is refused too: {error}"
        );
        let error = Account::resolve(&env, "codex", "work").unwrap_err();
        assert!(error.contains("/codex is writable"), "{error}");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o770)).unwrap();
        let error = Account::resolve(&env, "claude", "open").unwrap_err();
        assert!(
            error.starts_with(&format!("{} is writable", root.display())),
            "{error}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_root_must_be_set_and_absolute() {
        assert!(
            Account::resolve(&env_of(&[]), "claude", "work")
                .unwrap_err()
                .contains("not set")
        );
        let relative = env_of(&[("AGENT_ACCOUNTS_DIR", "accounts")]);
        assert!(
            Account::resolve(&relative, "claude", "work")
                .unwrap_err()
                .contains("not an absolute path")
        );
    }

    #[test]
    fn claude_keeps_only_its_state_method_and_end() {
        let signed_in = r#"{"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty",
            "loginExpiresAt": "2026-12-15T12:26:36.691Z", "email": "someone@example.com",
            "orgId": "00000000-0000-0000-0000-000000000000", "orgName": "Example Org",
            "subscriptionType": "max", "planTier": "max_20x"}"#;
        assert_eq!(
            parse_claude(signed_in),
            (
                SignState::SignedIn,
                Some("claude.ai".to_owned()),
                Some("2026-12-15T12:26:36.691Z".to_owned()),
                Some("max_20x".to_owned())
            )
        );
        let no_tier = r#"{"loggedIn": true, "authMethod": "claude.ai", "subscriptionType": "pro"}"#;
        assert_eq!(parse_claude(no_tier).3.as_deref(), Some("pro"));
        let signed_out = r#"{"loggedIn": false, "authMethod": "none", "loginExpiresAt": null}"#;
        assert_eq!(
            parse_claude(signed_out),
            (SignState::SignedOut, None, None, None)
        );
        let api_key =
            r#"{"loggedIn": true, "authMethod": "api_key", "apiKeySource": "ANTHROPIC_API_KEY"}"#;
        assert_eq!(
            parse_claude(api_key),
            (SignState::SignedIn, Some("api_key".to_owned()), None, None)
        );
        let odd = r#"{"loggedIn": true, "authMethod": "a b@c", "loginExpiresAt": "someone@example.com",
            "planTier": "someone@example.com"}"#;
        assert_eq!(parse_claude(odd), (SignState::SignedIn, None, None, None));
        assert_eq!(
            parse_claude("not json"),
            (SignState::Unknown, None, None, None)
        );
        assert_eq!(parse_claude(r#"{"loggedIn": "yes"}"#).0, SignState::Unknown);
    }

    #[test]
    fn codex_keeps_only_its_state_and_method() {
        assert_eq!(
            parse_codex("\nLogged in using ChatGPT\n"),
            (SignState::SignedIn, Some("chatgpt".to_owned()))
        );
        assert_eq!(
            parse_codex("Logged in using an API key - sk-proj-***67890"),
            (SignState::SignedIn, Some("api_key".to_owned()))
        );
        assert_eq!(parse_codex("Not logged in"), (SignState::SignedOut, None));
        assert_eq!(
            parse_codex("Error checking login status: expected ident"),
            (SignState::Unknown, None)
        );
    }

    /// Writes an executable from a child process. A file this process held open for writing could
    /// still be open in a child that another test thread forked and has not yet exec'd, and running
    /// it then fails with ETXTBSY.
    pub(crate) fn write_executable(path: &Path, text: &str) {
        use std::io::Write as _;
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        assert!(
            child.wait().unwrap().success(),
            "writing {}",
            path.display()
        );
    }

    /// The lock, waited for: a child that another test thread forked and has not yet exec'd holds a
    /// copy of the lock's descriptor for that moment, and flock counts it as held.
    pub(crate) fn held(state: &Path) -> Lock {
        for _ in 0..200 {
            if let Some(lock) = lock(state) {
                return lock;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the accounts lock of {} stays held", state.display());
    }

    fn refresh_logged(env: Lookup, state: &Path, account: &Account, now: u64) -> Vec<String> {
        let lock = held(state);
        refresh(&lock, env, state, std::slice::from_ref(account), now, true)
    }

    #[test]
    fn a_check_is_cached_and_a_sign_out_is_reported_once() {
        let root = scratch("probe");
        let state = root.join("state");
        std::fs::create_dir_all(root.join("accounts/codex/codex-work")).unwrap();
        let answer = root.join("answer");
        let fake = root.join("codex");
        write_executable(
            &fake,
            &format!(
                "#!/bin/sh\necho \"$CODEX_HOME\" >> {0}.seen\ncat {0} >&2\n",
                answer.display()
            ),
        );
        let env = env_of(&[
            (
                "AGENT_ACCOUNTS_DIR",
                root.join("accounts").to_str().unwrap(),
            ),
            ("AGENT_BIN_codex", fake.to_str().unwrap()),
        ]);
        let account = Account::resolve(&env, "codex", "work").unwrap();
        std::fs::write(&answer, "Not logged in\n").unwrap();
        let first = refresh_logged(&env, &state, &account, 1_000);
        assert_eq!(
            first,
            ["codex@work is signed out; none of its ticks start until it signs in again"]
        );
        assert_eq!(
            cached(&state, "codex@work").unwrap().state,
            SignState::SignedOut
        );
        let within = refresh_logged(&env, &state, &account, 1_100);
        let again = refresh_logged(&env, &state, &account, 1_400);
        assert!(
            within.is_empty() && again.is_empty(),
            "{within:?} {again:?}"
        );
        let seen = std::fs::read_to_string(root.join("answer.seen")).unwrap();
        assert_eq!(
            seen.lines().count(),
            2,
            "the check within the hold ran nothing"
        );
        assert!(
            seen.lines()
                .all(|line| line == account.dir.to_str().unwrap())
        );
        std::fs::write(&answer, "Error checking login status: timed out\n").unwrap();
        assert!(refresh_logged(&env, &state, &account, 1_800).is_empty());
        assert_eq!(
            cached(&state, "codex@work").unwrap(),
            SignIn {
                state: SignState::SignedOut,
                method: None,
                expires_at: None,
                plan: None,
                checked_at: 1_800,
                reason: None,
            },
            "an answer this cannot read leaves a signed-out account signed out"
        );
        std::fs::write(&answer, "Logged in using ChatGPT\n").unwrap();
        let lock = held(&state);
        assert!(
            lock_again(&state).is_none(),
            "a second process cannot check meanwhile"
        );
        assert!(
            refresh(
                &lock,
                &env,
                &state,
                std::slice::from_ref(&account),
                2_200,
                false
            )
            .is_empty(),
            "a check that does not log leaves the line to the launcher"
        );
        drop(lock);
        let back = refresh_logged(&env, &state, &account, 2_300);
        assert_eq!(back, ["codex@work is signed in again"]);
        let file = std::fs::read_to_string(state.join("accounts/codex@work.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&file).unwrap(),
            serde_json::json!({"state": "signed_in", "method": "chatgpt", "expires_at": null, "checked_at": 2200, "logged": "signed_in"})
        );
        std::fs::write(&answer, "something else entirely\n").unwrap();
        refresh_logged(&env, &state, &account, 2_600);
        let unread = cached(&state, "codex@work").unwrap();
        assert_eq!(
            (unread.state, unread.reason.as_deref()),
            (SignState::Unknown, Some("unreadable answer")),
            "a signed-in account not seen signed in is not shown signed in"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Another process's attempt at the lock: a new descriptor of the same file.
    fn lock_again(state: &Path) -> Option<Lock> {
        lock(state)
    }

    #[test]
    fn a_kept_check_is_held_to_what_a_check_keeps() {
        let root = scratch("kept");
        let state = root.join("state");
        std::fs::create_dir_all(state.join("accounts")).unwrap();
        std::fs::write(
            state.join("accounts/claude@work.json"),
            r#"{"state": "signed_in", "method": "owner@example.com", "expires_at": "Example Org", "plan": "a b", "checked_at": 9000000000, "reason": "a\nb"}"#,
        )
        .unwrap();
        let kept = cached(&state, "claude@work").unwrap();
        assert_eq!(
            (kept.method, kept.expires_at, kept.plan, kept.reason),
            (None, None, None, None)
        );
        std::fs::create_dir_all(root.join("accounts/codex/codex-a")).unwrap();
        let env = env_of(&[
            (
                "AGENT_ACCOUNTS_DIR",
                root.join("accounts").to_str().unwrap(),
            ),
            ("AGENT_BIN_codex", "/nonexistent/codex"),
        ]);
        let account = Account::resolve(&env, "codex", "a").unwrap();
        std::fs::write(
            state.join("accounts/codex@a.json"),
            r#"{"state": "signed_out", "method": null, "expires_at": null, "checked_at": 9000000000}"#,
        )
        .unwrap();
        refresh_logged(&env, &state, &account, 1_000);
        assert_eq!(
            cached(&state, "codex@a").unwrap().checked_at,
            1_000,
            "a check dated ahead of the clock is checked again"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_probe_runs_without_the_agents_credential_variables() {
        let account = Account {
            agent: "claude".to_owned(),
            name: "work".to_owned(),
            dir: PathBuf::from("/accounts/claude/claude-work"),
        };
        let inherited = [
            ("PATH", "/usr/bin"),
            ("ANTHROPIC_API_KEY", "sk-ant-default"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "default-token"),
            ("CLAUDE_CONFIG_DIR", "/home/dev-a/.claude"),
            ("OPENAI_API_KEY", "sk-default-codex"),
            (
                "USAGE_CREDENTIALS_FILE",
                "/home/dev-a/.claude/.credentials.json",
            ),
            ("LANG", "C.UTF-8"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        assert_eq!(
            probe_env(inherited.into_iter(), &account),
            [
                ("PATH", "/usr/bin"),
                ("LANG", "C.UTF-8"),
                ("CLAUDE_CONFIG_DIR", "/accounts/claude/claude-work"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
        );
        for name in [
            "CODEX_API_KEY",
            "AGY_ADC_AUTH",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_API_KEY",
            "GEMINI_DEFAULT_AUTH_TYPE",
            "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
            "AWS_BEARER_TOKEN_BEDROCK",
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            "USAGE_CREDENTIALS_FILE",
        ] {
            assert!(credentials().contains(&name), "{name}");
        }
    }

    #[test]
    fn the_account_the_default_store_holds_runs_its_cli_on_the_default_store() {
        let root = scratch("default");
        for agent in ["claude", "codex"] {
            std::fs::create_dir_all(root.join(agent).join(format!("{agent}-work"))).unwrap();
        }
        let env = env_of(&[("AGENT_ACCOUNTS_DIR", root.to_str().unwrap())]);
        let claude = Account::resolve(&env, "claude", "work").unwrap();
        let dir = claude.dir.display().to_string();
        let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        assert!(!claude.is_default());
        assert_eq!(claude.sign_in_env(), [pair("CLAUDE_CONFIG_DIR", &dir)]);
        for unmarked in ["Work\n", "home\n", "work\n\n"] {
            std::fs::write(root.join("claude/.default"), unmarked).unwrap();
            assert!(!claude.is_default(), "{unmarked:?}");
        }
        std::fs::write(root.join("claude/.default"), "work").unwrap();
        assert!(claude.is_default(), "with no newline too");
        std::fs::write(root.join("claude/.default"), "work\n").unwrap();
        assert!(claude.is_default());
        let own = claude.dir.join(".credentials.json");
        std::fs::write(&own, r#"{"claudeAiOauth": {"refreshToken": "r"}}"#).unwrap();
        assert!(
            !claude.is_default(),
            "a folder holding its own sign-in is no default's"
        );
        std::fs::write(&own, r#"{"mcpOAuth": {}}"#).unwrap();
        assert!(
            claude.is_default(),
            "what stays with the folder's store is no sign-in"
        );
        std::fs::remove_file(&own).unwrap();
        let pinned = [
            pair("CLAUDE_CONFIG_DIR", &dir),
            pair("CLAUDE_SECURESTORAGE_CONFIG_DIR", ""),
        ];
        assert_eq!(claude.sign_in_env(), pinned);
        let inherited = || {
            [
                ("PATH", "/usr/bin"),
                ("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/elsewhere"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .into_iter()
        };
        let mut checked = vec![pair("PATH", "/usr/bin")];
        checked.extend(pinned.clone());
        assert_eq!(check_env(inherited(), &claude), checked);
        assert_eq!(probe_env(inherited(), &claude), checked);
        assert_eq!(
            claude.store_dir(),
            default_dir("claude"),
            "its fetch reads the default store"
        );
        let codex = Account::resolve(&env, "codex", "work").unwrap();
        std::fs::write(root.join("codex/.default"), "work\n").unwrap();
        assert_eq!(
            codex.sign_in_env(),
            [pair(
                "CODEX_HOME",
                &default_dir("codex").unwrap().display().to_string()
            )]
        );
        std::fs::remove_file(root.join("claude/.default")).unwrap();
        std::os::unix::fs::symlink(root.join("codex/.default"), root.join("claude/.default"))
            .unwrap();
        assert!(!claude.is_default(), "a symlinked marker names none");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_sign_in_check_passes_on_only_what_a_cli_needs() {
        let account = Account {
            agent: "codex".to_owned(),
            name: "work".to_owned(),
            dir: PathBuf::from("/accounts/codex/codex-work"),
        };
        let inherited = [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/dev-a"),
            ("LC_ALL", "C.UTF-8"),
            ("https_proxy", "http://proxy.example:3128"),
            ("SSL_CERT_FILE", "/etc/ssl/ca.pem"),
            ("GH_TOKEN", "ghp_sentinel"),
            ("GITHUB_TOKEN", "ghp_sentinel"),
            ("OPENAI_API_KEY", "sk-default-codex"),
            ("CODEX_HOME", "/home/dev-a/.codex"),
            ("HARNESS_STATE", "/srv/state"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let passed: Vec<String> = check_env(inherited.into_iter(), &account)
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        assert_eq!(
            passed,
            [
                "PATH=/usr/bin",
                "HOME=/home/dev-a",
                "LC_ALL=C.UTF-8",
                "https_proxy=http://proxy.example:3128",
                "SSL_CERT_FILE=/etc/ssl/ca.pem",
                "CODEX_HOME=/accounts/codex/codex-work",
            ]
        );
    }

    #[test]
    fn a_lock_path_that_is_no_regular_file_is_refused_at_once() {
        let root = scratch("fifo");
        std::fs::create_dir_all(root.join("accounts/lock")).unwrap();
        let error = try_lock(&root).err().unwrap();
        assert!(error.contains("accounts/lock"), "a folder: {error}");
        std::fs::remove_dir(root.join("accounts/lock")).unwrap();
        std::fs::create_dir_all(root.join("accounts")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(root.join("accounts/lock"))
            .status()
            .unwrap();
        assert!(made.success());
        let started = std::time::Instant::now();
        // With no reader the open itself fails (ENXIO); with one, the file is no regular file.
        let error = try_lock(&root).err().unwrap();
        assert!(error.contains("accounts/lock"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the open did not wait"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_round_checks_at_most_so_many_sign_ins_and_the_next_the_rest() {
        let root = scratch("round");
        let state = root.join("state");
        for name in ["a", "b", "c"] {
            std::fs::create_dir_all(root.join("accounts/codex").join(format!("codex-{name}")))
                .unwrap();
        }
        let fake = root.join("codex");
        write_executable(
            &fake,
            &format!(
                "#!/bin/sh\necho \"$CODEX_HOME\" >> '{}'\necho 'Logged in using ChatGPT' >&2\n",
                root.join("asked").display()
            ),
        );
        let env = env_of(&[
            (
                "AGENT_ACCOUNTS_DIR",
                root.join("accounts").to_str().unwrap(),
            ),
            ("AGENT_BIN_codex", fake.to_str().unwrap()),
        ]);
        let asked = || {
            std::fs::read_to_string(root.join("asked"))
                .unwrap_or_default()
                .lines()
                .count()
        };
        // A child another test thread forks holds a copy of the lock until it execs, and a round
        // passes over an account whose lock it finds held: rounds run until each is asked, and
        // each asks at most two.
        let mut rounds = 0;
        while asked() < 3 {
            assert!(rounds < 50, "the accounts were never all asked");
            let before = asked();
            drop(held(&state));
            refresh_found(&env, &state, 1_000, 2).unwrap();
            assert!(asked() - before <= 2, "a round asks at most two");
            rounds += 1;
        }
        assert!(
            rounds >= 2,
            "the first round asked two at most, the next the one left"
        );
        drop(held(&state));
        refresh_found(&env, &state, 1_120, 2).unwrap();
        assert_eq!(asked(), 3, "none is due");
        let lock = held(&state);
        refresh_found(&env, &state, 2_000, 2).unwrap();
        assert_eq!(
            asked(),
            3,
            "while another holds the lock, each is passed over"
        );
        drop(lock);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_missing_cli_reads_unknown() {
        let root = scratch("unknown");
        std::fs::create_dir_all(root.join("codex/codex-a")).unwrap();
        std::fs::create_dir_all(root.join("claude/claude-a")).unwrap();
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", root.to_str().unwrap()),
            ("AGENT_BIN_claude", "/nonexistent/claude"),
            ("AGENT_BIN_codex", "/nonexistent/codex"),
        ]);
        for agent in ["codex", "claude"] {
            let account = Account::resolve(&env, agent, "a").unwrap();
            assert_eq!(probe(&env, &account, 5).state, SignState::Unknown);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_sign_in_reads_as_a_phrase_with_a_warning_near_its_end() {
        let now = epoch_of("2026-12-01T00:00:00Z").unwrap();
        let at = |expires: &str| SignIn {
            state: SignState::SignedIn,
            method: Some("claude.ai".to_owned()),
            expires_at: Some(expires.to_owned()),
            plan: None,
            checked_at: now,
            reason: None,
        };
        assert_eq!(
            describe(Some(&at("2026-12-15T00:00:00Z")), now),
            "signed in (claude.ai), ends 2026-12-15T00:00:00Z"
        );
        assert!(describe(Some(&at("2026-12-07T00:00:00Z")), now).contains("under 7 days"));
        assert!(!describe(Some(&at("2026-12-08T00:00:00Z")), now).contains("under"));
        assert!(describe(Some(&at("2026-11-30T00:00:00Z")), now).contains("ended"));
        assert_eq!(describe(None, now), "sign-in not checked yet");
        assert_eq!(days_left("2026-12-04T00:00:00Z", now), Some(3));
        assert_eq!(days_left("2026-11-30T12:00:00Z", now), Some(-1));
    }

    #[test]
    fn activity_is_read_from_every_state_folder_of_the_host() {
        let root = scratch("activity");
        let own = root.join("projects/web/state");
        let api = root.join("projects/api/state");
        for (project, state) in [("web", &own), ("api", &api)] {
            std::fs::create_dir_all(state.join("locks")).unwrap();
            std::fs::create_dir_all(state.join("model-cooldown")).unwrap();
            std::fs::write(root.join("projects").join(project).join("harness.env"), "").unwrap();
        }
        std::fs::write(api.join("model-cooldown/codex@home:gpt-5.5"), "").unwrap();
        // This test's own process stands for a live tick and the supervisor.
        let pid = std::process::id();
        let identity = crate::process::identity(pid).unwrap();
        let boot = crate::process::boot().unwrap();
        let record = |key: &str, kind: &str| {
            format!(
                "{pid} {} {boot} {key} claude-opus-5-5 {kind}\n",
                identity.start
            )
        };
        std::fs::write(own.join("locks/slot2.tick"), record("claude@work", "work")).unwrap();
        std::fs::write(
            api.join("locks/supervisor.tick"),
            record("claude@work", "supervisor"),
        )
        .unwrap();
        let env = env_of(&[
            ("HARNESS_STATE", own.to_str().unwrap()),
            ("HARNESS_HOME", root.to_str().unwrap()),
            (
                "HARNESS_PROJECTS_DIR",
                root.join("projects").to_str().unwrap(),
            ),
            ("USAGE_CEILING_PCT", "95"),
            (
                "TICK_MODELS",
                "claude@work:claude-opus-5-5 codex@home:gpt-5.5 Bad@x:model",
            ),
            ("LANE_MODEL", "claude@work:claude-sonnet-5"),
            ("SUPERVISOR_MODEL", "claude@work:claude-opus-5-5"),
        ]);
        let activity = Activity::read(&env).unwrap();
        assert!((activity.ceiling - 95.0).abs() < f64::EPSILON);
        assert_eq!(
            activity.models,
            BTreeMap::from([
                (
                    "claude@work".to_owned(),
                    vec!["claude-opus-5-5".to_owned(), "claude-sonnet-5".to_owned()]
                ),
                ("codex@home".to_owned(), vec!["gpt-5.5".to_owned()]),
            ])
        );
        let cooling: Vec<(&String, Vec<&String>)> = activity
            .cooling
            .iter()
            .map(|(key, models)| (key, models.keys().collect()))
            .collect();
        assert_eq!(
            cooling,
            [(&"codex@home".to_owned(), vec![&"gpt-5.5".to_owned()])]
        );
        let ends = activity.cooling["codex@home"]["gpt-5.5"];
        assert!(
            (now_s() + 1700..=now_s() + 1800).contains(&ends),
            "it ends MODEL_COOLDOWN_S after the limit: {ends}"
        );
        let mut busy = activity.busy["claude@work"].clone();
        busy.sort();
        assert_eq!(busy, ["api supervisor", "web slot 2"]);
        let session =
            crate::sessions::record(&own, "codex@home", crate::sessions::Kind::Session).unwrap();
        let run = crate::sessions::record(&api, "codex@home", crate::sessions::Kind::Run).unwrap();
        let mut sessions = Activity::read(&env).unwrap().busy["codex@home"].clone();
        sessions.sort();
        assert_eq!(
            sessions,
            ["run", "session"],
            "the owner's own, from every state folder of the host"
        );
        drop((session, run));
        let short = env_of(&[
            ("HARNESS_STATE", own.to_str().unwrap()),
            ("MODEL_COOLDOWN_S", "0"),
        ]);
        let alone = Activity::read(&short).unwrap();
        assert!(alone.cooling.is_empty(), "a cooldown past its length");
        assert_eq!(
            alone.busy["claude@work"],
            ["slot 2"],
            "no projects folder names none"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn agys_account_is_its_one_folder_or_the_one_its_marker_names() {
        let root = scratch("agy-name");
        let env = env_of(&[("AGENT_ACCOUNTS_DIR", root.to_str().unwrap())]);
        assert_eq!(agy_name(&env), Ok(None));
        std::fs::create_dir_all(root.join("agy/agy-studio")).unwrap();
        std::fs::create_dir_all(root.join("agy/not-agy")).unwrap();
        assert_eq!(agy_name(&env).unwrap().as_deref(), Some("studio"));
        std::fs::create_dir_all(root.join("agy/agy-second")).unwrap();
        let error = agy_name(&env).unwrap_err();
        assert!(error.contains("names none of them"), "{error}");
        assert_eq!(agy_names(&env).unwrap(), ["second", "studio"]);
        std::fs::write(root.join("agy/.default"), "second\n").unwrap();
        assert_eq!(
            agy_name(&env).unwrap().as_deref(),
            Some("second"),
            "the marker names the one agy's store holds"
        );
        std::fs::remove_file(root.join("agy/.default")).unwrap();
        std::fs::remove_dir(root.join("agy/agy-second")).unwrap();
        std::fs::set_permissions(
            root.join("agy/agy-studio"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert!(
            agy_name(&env)
                .unwrap_err()
                .contains("writable by its group")
        );
        std::fs::remove_dir(root.join("agy/agy-studio")).unwrap();
        std::os::unix::fs::symlink(root.join("agy/not-agy"), root.join("agy/agy-link")).unwrap();
        assert!(agy_name(&env).unwrap_err().ends_with("is a symlink"));
        assert!(
            agy_marker(&env, "Bad")
                .unwrap_err()
                .contains("not an account name")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}

// The states, their order and what a check keeps, which need no fake CLI or Unix permission: they
// run on every OS.
#[cfg(test)]
mod logic_tests {
    use super::*;

    /// An account seat as `usages` gives it, signed in as `state` until `expires_at`.
    fn seat(name: &str, state: Option<SignState>, expires_at: Option<&str>) -> AgentUsage {
        AgentUsage {
            agent: "claude".to_owned(),
            account: Some(name.to_owned()),
            sign_in: state.map(|state| SignIn {
                state,
                method: Some("claude.ai".to_owned()),
                expires_at: expires_at.map(str::to_owned),
                plan: Some("max_20x".to_owned()),
                checked_at: 0,
                reason: None,
            }),
            source: "claude-cache".to_owned(),
            reading: usage::Freshness::Fresh,
            taken_ms: None,
            windows: Vec::new(),
            cap: 1,
            running: 0,
            share: None,
            seat_cap: None,
        }
    }

    fn window(used_pct: f64) -> usage::WindowCap {
        usage::WindowCap {
            name: "five_hour".to_owned(),
            used_pct,
            window_minutes: 300,
            resets_at: None,
            long: false,
            steps: usage::Steps::parse("steps", "70 80 85").unwrap(),
            cap: 0,
        }
    }

    #[test]
    fn each_account_reads_the_worst_state_that_holds() {
        let now = epoch_of("2026-12-01T00:00:00Z").unwrap();
        let calm = Activity {
            ceiling: 90.0,
            ..Activity::default()
        };
        let state = |usage: &AgentUsage, activity: &Activity| status(usage, activity, now).state;
        let signed_in = Some(SignState::SignedIn);
        let ends = |at: &str| seat("work", signed_in, Some(at));
        assert_eq!(
            state(&seat("work", Some(SignState::SignedOut), None), &calm),
            State::SignedOut
        );
        assert_eq!(state(&ends("2026-11-30T00:00:00Z"), &calm), State::Ended);
        assert_eq!(
            state(&ends("2026-12-01T00:00:00Z"), &calm),
            State::Ended,
            "an end at this very second has passed"
        );
        assert_eq!(
            state(&ends("2026-12-01T00:00:01Z"), &calm),
            State::Ending,
            "under a day left"
        );
        assert_eq!(state(&ends("2026-12-07T23:59:59Z"), &calm), State::Ending);
        assert_eq!(
            state(&ends("2026-12-08T00:00:00Z"), &calm),
            State::Ready,
            "7 days left is not within 7 days"
        );
        let full = AgentUsage {
            windows: vec![window(90.0)],
            ..ends("2026-12-20T00:00:00Z")
        };
        let found = status(&full, &calm, now);
        assert_eq!(
            (found.state, found.detail.as_deref()),
            (State::Limited, Some("5-hour at 90 %"))
        );
        // A window of a length another shares is named by its own name.
        let opus = AgentUsage {
            windows: vec![usage::WindowCap {
                name: "seven_day_opus".to_owned(),
                window_minutes: 10_080,
                ..window(95.0)
            }],
            ..ends("2026-12-20T00:00:00Z")
        };
        assert_eq!(
            status(&opus, &calm, now).detail.as_deref(),
            Some("Weekly Opus at 95 %")
        );
        let under = AgentUsage {
            windows: vec![window(89.0)],
            ..ends("2026-12-20T00:00:00Z")
        };
        assert_eq!(state(&under, &calm), State::Ready);
        // 2026-12-01T00:30:00Z and 01:00:00Z.
        let (half, hour) = (now + 1800, now + 3600);
        let models = BTreeMap::from([(
            "claude@work".to_owned(),
            vec!["claude-opus-5-5".to_owned(), "claude-sonnet-5".to_owned()],
        )]);
        let one = Activity {
            ceiling: 90.0,
            models: models.clone(),
            cooling: BTreeMap::from([(
                "claude@work".to_owned(),
                BTreeMap::from([("claude-opus-5-5".to_owned(), half)]),
            )]),
            ..Activity::default()
        };
        let found = status(&under, &one, now);
        assert_eq!(
            (found.state, found.detail.as_deref()),
            (State::Ready, Some("claude-opus-5-5 cooling until 00:30Z")),
            "another model still runs"
        );
        let both = Activity {
            cooling: BTreeMap::from([(
                "claude@work".to_owned(),
                BTreeMap::from([
                    ("claude-opus-5-5".to_owned(), half),
                    ("claude-sonnet-5".to_owned(), hour),
                ]),
            )]),
            ..one.clone()
        };
        let found = status(&under, &both, now);
        assert_eq!(
            (found.state, found.detail.as_deref()),
            (
                State::Limited,
                Some("claude-opus-5-5 cooling until 00:30Z, claude-sonnet-5 cooling until 01:00Z")
            ),
            "every listed model cooling"
        );
        let busy_one = Activity {
            busy: BTreeMap::from([("claude@work".to_owned(), vec!["slot 2".to_owned()])]),
            ..one.clone()
        };
        let found = status(&under, &busy_one, now);
        assert_eq!(
            (found.state, found.detail.as_deref()),
            (
                State::Busy,
                Some("slot 2; claude-opus-5-5 cooling until 00:30Z")
            ),
            "a live tick outranks one model's cooldown"
        );
        let unlisted = Activity {
            models: BTreeMap::new(),
            ..both.clone()
        };
        assert_eq!(
            state(&under, &unlisted),
            State::Ready,
            "an account no list names is not limited by an old cooldown"
        );
        let busy = Activity {
            ceiling: 90.0,
            busy: BTreeMap::from([(
                "claude@work".to_owned(),
                vec!["slot 2".to_owned(), "web supervisor".to_owned()],
            )]),
            ..Activity::default()
        };
        let found = status(&under, &busy, now);
        assert_eq!(
            (found.state, found.detail.as_deref()),
            (State::Busy, Some("slot 2, web supervisor"))
        );
        assert_eq!(
            state(&ends("2026-12-02T00:00:00Z"), &busy),
            State::Ending,
            "an ending sign-in outranks a live tick"
        );
        assert_eq!(state(&seat("work", None, None), &calm), State::Unknown);
        assert_eq!(
            state(&seat("work", Some(SignState::Unknown), None), &calm),
            State::Unknown
        );
        assert_eq!(
            state(&seat("work", Some(SignState::Unknown), None), &busy),
            State::Busy,
            "what is known of it is shown"
        );
        let agy = AgentUsage {
            agent: "agy".to_owned(),
            account: Some("default".to_owned()),
            ..seat("default", Some(SignState::Unknown), None)
        };
        let agy_cooling = Activity {
            ceiling: 90.0,
            models: BTreeMap::from([("agy".to_owned(), vec!["gemini-3".to_owned()])]),
            cooling: BTreeMap::from([(
                "agy".to_owned(),
                BTreeMap::from([("gemini-3".to_owned(), hour)]),
            )]),
            ..Activity::default()
        };
        assert_eq!(
            state(&agy, &agy_cooling),
            State::Limited,
            "agy's cooldowns are its bare name's"
        );
        // Signed in, but with nothing to weigh it by: it runs nothing, so it is not ready.
        let unread = |reading: usage::Freshness| AgentUsage {
            reading,
            cap: 0,
            ..ends("2026-12-20T00:00:00Z")
        };
        let found = status(
            &unread(usage::Freshness::Unreadable(
                usage::sources::NO_READING_YET.to_owned(),
            )),
            &busy,
            now,
        );
        assert_eq!(
            (found.state, found.detail.as_deref()),
            (State::NoReading, Some("no reading yet")),
            "no reading outranks a live tick"
        );
        assert_eq!(
            state(&unread(usage::Freshness::Stale), &calm),
            State::NoReading
        );
        assert_eq!(
            state(&unread(usage::Freshness::Unmetered), &calm),
            State::Ready,
            "a seat no window gates is ready"
        );
        let ending_unread = AgentUsage {
            reading: usage::Freshness::Stale,
            ..ends("2026-12-02T00:00:00Z")
        };
        assert_eq!(
            state(&ending_unread, &calm),
            State::Ending,
            "an ending sign-in outranks no reading"
        );
        let found = status(&ends("2026-12-04T12:00:00Z"), &calm, now);
        assert_eq!(
            (found.days_left, found.plan.as_deref()),
            (Some(3), Some("max_20x"))
        );
        assert_eq!(
            status(&ends("2026-11-30T12:00:00Z"), &calm, now).days_left,
            Some(-1)
        );
    }

    #[test]
    fn the_states_run_worst_first_and_read_as_their_words() {
        let mut states = vec![
            State::Unknown,
            State::Ready,
            State::Busy,
            State::NoReading,
            State::Limited,
            State::Ending,
            State::Ended,
            State::SignedOut,
        ];
        states.sort();
        let words: Vec<&str> = states.iter().map(|state| state.as_str()).collect();
        assert_eq!(
            words,
            [
                "signed-out",
                "ended",
                "ending",
                "limited",
                "no-reading",
                "busy",
                "ready",
                "unknown"
            ]
        );
        for state in states {
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                Value::String(state.as_str().to_owned())
            );
        }
    }

    #[test]
    fn an_email_is_read_only_from_a_signed_in_answer_and_only_printable() {
        assert_eq!(
            email_of(
                r#"{"loggedIn": true, "email": "owner@example.com", "orgName": "Example Org"}"#
            )
            .as_deref(),
            Some("owner@example.com")
        );
        for answer in [
            r#"{"loggedIn": false, "email": "owner@example.com"}"#,
            r#"{"loggedIn": true}"#,
            r#"{"loggedIn": true, "email": "no-at-sign"}"#,
            r#"{"loggedIn": true, "email": "owner@example.com\u001b[2K"}"#,
            r#"{"loggedIn": true, "email": "a b@example.com"}"#,
            "not json",
        ] {
            assert_eq!(email_of(answer), None, "{answer}");
        }
    }

    #[test]
    fn a_kept_check_holds_no_email_the_answer_named() {
        let (state, method, expires_at, plan) = parse_claude(
            r#"{"loggedIn": true, "authMethod": "claude.ai", "loginExpiresAt": "2099-01-01T00:00:00Z",
                "email": "owner@example.com", "orgName": "Example Org", "planTier": "max_20x"}"#,
        );
        let sign_in = SignIn {
            state,
            method,
            expires_at,
            plan,
            checked_at: 1,
            reason: None,
        };
        let kept = serde_json::to_string(&Kept {
            sign_in,
            logged: None,
        })
        .unwrap();
        assert!(kept.contains("max_20x"), "{kept}");
        assert!(!kept.contains("example"), "{kept}");
        assert!(!kept.contains("Example Org"), "{kept}");
    }

    #[test]
    fn agys_one_account_is_listed_by_the_name_given() {
        let root = std::env::temp_dir()
            .join(format!("accounts-unnamed-{}", std::process::id()))
            .display()
            .to_string();
        let env = move |name: &str| (name == "AGENT_ACCOUNTS_DIR").then(|| root.clone());
        assert_eq!(agy_name(&env), Ok(None), "no folder names it");
        let agy = agy_usage(&env, "studio", 5).unwrap();
        assert_eq!(agy.key(), "agy@studio");
        let sign_in = agy.sign_in.unwrap();
        assert_eq!(sign_in.state, SignState::Unknown);
        assert_eq!(
            sign_in.reason.as_deref(),
            Some("agy keeps it in the OS keychain")
        );
    }
}
