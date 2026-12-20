//! `khemoo`, the owner's command line, apart from the `harness` the ticks run. `khemoo accounts`
//! enrolls and manages the coding-agent accounts of [`crate::accounts`]: it lists them, makes an
//! account's folder and runs the agent's own sign-in in it, moves a folder to the Trash, and makes
//! an account the default sign-in ([`crate::swap`]). A credential is never copied or printed: the
//! agent's CLI signs in to the folder it is pointed at, and `use` moves a sign-in between stores.
//! The list's usage fetch reads a Claude account's access token only to ask for its usage
//! ([`crate::usage::claude`]). `khemoo status` and `khemoo mcp` show what the harness runs and
//! each account's usage, read-only ([`status`], [`mcp`]). `khemoo accounts open` and `run` start an
//! agent on an account ([`delegate`]), and `khemoo install-skill` writes the skill that teaches an
//! agent session to use them ([`skill`]).

mod delegate;
mod mcp;
mod skill;
mod status;

use std::fmt::Write as _;
use std::io::{BufRead, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitCode, ExitStatus};

use clap::{Parser, Subcommand};
use serde_json::Value;

use crate::accounts::{self, Account, SignIn, SignState, State, Status};
use crate::config::Config;
use crate::supervisor::{epoch_of, iso_of, now_s};
use crate::usage::{self, AgentUsage, Lookup};

const ACCOUNTS_HELP: &str = "\
An account is a folder an agent's CLI is pointed at: <root>/claude/claude-<name> as
CLAUDE_CONFIG_DIR, <root>/codex/codex-<name> as CODEX_HOME. The root is AGENT_ACCOUNTS_DIR, else
$HOME/.khemoo/agents; assigned empty, accounts are off and nothing is done. agy keeps one sign-in,
in the OS keychain: agy@default, or agy@<name> once add agy <name> has made the empty folder
<root>/agy/agy-<name> that names it. No tick runs with that folder: ticks still name agy plainly.
Once one is named, add agy <name> signs agy in to another account: it saves the sign-in agy holds
in its account's folder, empties agy's store and starts agy to sign in, and puts the saved one
back if agy ends signed in to none.

use <agent>@<name> makes an account the default sign-in of its agent's CLI, the one the owner's
own claude, codex and agy read, sessions already running included: it moves the account's sign-in
into the default store (macOS: the Keychain item Claude Code-credentials; elsewhere
~/.claude/.credentials.json; ~/.codex/auth.json; agy's keyring item), and moves the one the
default store held back into its own account's folder. A sign-in lives in one store at a time, so
no refresh token is ever held twice. <root>/<agent>/.default names the account the default store
holds; that account's ticks then run on the default store. The first time, the default store
holds a sign-in no account is named for, and use refuses: --adopt <name> first names it,
making the empty folder of <agent>@<name>. use refuses while a tick runs on either account, while
codex runs on a sign-in it moves, and while agy or Antigravity runs; claude sessions take the new
sign-in up when they next read the store (about 30 s on macOS, as claude-swap gives it; not yet
measured here). Only the account's sign-in moves: Claude Code's MCP and plugin sign-ins stay with
the store, and the account Claude Code names in ~/.claude.json follows the sign-in. An interrupted use is completed or undone by the next one. use,
and add agy for a second account, are the owner's at a terminal: refused without one on stdin
and stdout, or under an agent (CLAUDECODE, HARNESS_TICK, HARNESS_SUPERVISOR or FLEET_SESSION
set), and they ask for the account to be typed.

add, login, remove and open are the owner's, at a terminal: each is refused without a terminal on
stdin, remove --yes too, and in a Claude Code session (CLAUDECODE set).

A sign-in runs the agent's own CLI in this terminal (claude auth login, codex login, or agy itself)
with the account's variable set and every credential variable docs/INSTANCE.md lists unset, so the
default account never signs in in its place; the account the default store holds signs in to
the default store. Nothing here prints a credential, and only use moves one, never copying it.
login agy@<name> exits 0 only if agy did: khemoo cannot check agy's sign-in.

remove agy@<name> of the account agy's store holds, refused while there is another, moves only
its empty folder to the Trash and signs nothing out: agy has no sign-out command, so its sign-in
stays in the OS keychain, listed as agy@default again. Of another agy account, it moves its folder
with the sign-in saved in it. remove refuses the account a default store holds.

remove first signs the account out with its own CLI (claude auth logout, codex logout), so the
sign-in it holds ends rather than lying in the Trash, and stops if that fails; --keep-signed-in
skips it. On macOS Claude Code keeps a folder's sign-in in the Keychain, outside the folder: after
the sign-out, remove names the security(1) command that deletes an entry left there, and add warns
of one an earlier account at the same path left. Then it moves the folder to the Trash (macOS's
~/.Trash, Windows's Recycle Bin, else $XDG_DATA_HOME/Trash), from where moving it back restores the account; nothing is
deleted. It asks for the account to be typed
unless --yes is given, and refuses while a live tick of this host's harness runs on the account: on
a host serving a projects folder, export HARNESS_PROJECTS_DIR in the shell, or the projects' ticks
go unseen. It prints the state directories it looked in.

open starts the agent's interactive CLI on the account in this terminal, as a sign-in runs it,
in khemoo's place (Windows: waited for, its exit code passed on). After -- it passes only claude's
--model, --resume/-r and --continue/-c, codex's --model/-m and resume [--last] [<id>], or agy's
--model, --continue/-c and --conversation/-r. It needs a terminal on
stdin and stdout and is refused in a Claude Code session (CLAUDECODE set).
run hands it one task, its words after -- or, with - alone, stdin, and prints the answer on stdout
and one trailer line on stderr: khemoo run: <account> exit=<n> duration=<s>s. It runs claude -p,
codex exec - or agy with stream-json, in --cwd (within the current folder's git work tree unless
--allow-any-cwd), stopped with all it started at --timeout or an interrupt. First it asks the usage
gate the ticks ask and refuses an account that is limited, unread, signed out, ended or cooling. It
passes no permission-bypass flag and no flag but a checked --model, and claude only the account's
own settings (--setting-sources user --strict-mcp-config --disable-slash-commands), none of the
folder's. Both mark the account busy while they last,
refuse a signed-out account, and refuse an honest tick (HARNESS_TICK set): no boundary, since a
tick runs as the same user and could run an agent CLI itself.

With no subcommand, lists every account, agent@name (a claude account with the email its CLI
names, asked live and never kept, shown only while the output is a terminal; a warning names two
accounts signed in to one email), worst
first, with its state: signed-out,
ended, ending (within 7 days), limited (a usage window at its ceiling, or every model the lists
give it cooling after a usage limit; some of them cooling only shows, until when), busy (a live tick or the supervisor runs on it, named by project and slot, or the
owner's own open session or run), ready, or
unknown. Then whether it is signed in and how, when the sign-in ends where the CLI says (claude),
else when it was last seen signed in (codex), the plan, the command that signs it in again where
it needs one, and its usage reading; the account a default store holds reads (default) beside its
name. --json gives each its state, days_left, plan and default too. A
sign-in checked more than five minutes ago is checked again first, and an account with no reading,
or one past USAGE_MAX_AGE, fetched again, at most 30 s in all: a claude account without its own
USAGE_FETCH_claude_<name> reads its folder's access token, only to ask Anthropic for its usage;
agy's reads unknown. The harness's settings (AGENT_ACCOUNTS_DIR,
AGENT_BIN_<agent>, HARNESS_STATE and the USAGE_* keys of docs/INSTANCE.md) are read as its ticks
read them: harness.env's where it sets one, else the environment's. Each command names on stderr
the harness.env and the projects folder (HARNESS_PROJECTS_DIR, from the environment only) it read.";

#[derive(Parser)]
#[command(
    name = "khemoo",
    version,
    about = "The owner's tools for the harness: enroll and manage coding-agent accounts, and see \
what the harness runs"
)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List the Claude Code, Codex and agy accounts, or add, sign in or remove one.
    Accounts(AccountsArgs),
    /// Write the khemoo-accounts skill this build carries into an agent's skills folder: claude's
    /// is ~/.claude/skills.
    InstallSkill {
        /// claude; codex not yet.
        agent: String,
    },
    /// Show what the harness runs now, each account's state and usage, and each project's queue.
    #[command(after_help = STATUS_HELP)]
    Status {
        /// Print a JSON document instead of lines.
        #[arg(long)]
        json: bool,
        /// Say on stderr where the settings came from and why a part could not be read, which may
        /// name paths and settings.
        #[arg(long)]
        why: bool,
    },
    /// Serve the status to an agent session as a read-only MCP server on stdin and stdout.
    #[command(after_help = MCP_HELP)]
    Mcp,
}

const STATUS_HELP: &str = "\
Read-only: it reads the state the harness keeps and runs no agent CLI, fetches nothing and changes
nothing. Running now: each live tick and supervisor run with its project, slot, agent@account,
model, how long it has run and the issue it claimed. Accounts: each one's state as khemoo accounts
gives it, from its last kept sign-in check, its plan, its usage windows and its tick cap. Queue: per
state folder, whether it is paused or held and the launcher's last claimable count. It shows names,
numbers and times only: never an email, a token, a path, log text or an issue's title. With
HARNESS_PROJECTS_DIR exported it covers every project of the folder.";

const MCP_HELP: &str = "\
JSON-RPC 2.0 over stdin and stdout, one message a line; no network listener. Its tools,
harness_status, harness_running and harness_accounts, take no arguments and return what khemoo
status --json gives, or its running or accounts part. Register it with
  claude mcp add harness -- khemoo mcp
or, for Codex, in ~/.codex/config.toml:
  [mcp_servers.harness]
  command = \"khemoo\"
  args = [\"mcp\"]
  env_vars = [\"HARNESS_INSTANCE_DIR\", \"HARNESS_PROJECTS_DIR\"]";

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true, after_help = ACCOUNTS_HELP)]
struct AccountsArgs {
    #[command(subcommand)]
    command: Option<AccountsCommand>,
    /// Print a JSON document instead of lines.
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
enum AccountsCommand {
    /// Make <root>/<agent>/<agent>-<name>, owner-only, and sign in to it with the agent's own CLI.
    Add {
        /// claude or codex; agy to name agy's one account, making only an empty folder.
        agent: String,
        /// 1 to 32 of a-z, 0-9 and -, not starting with -.
        name: String,
    },
    /// Sign an account in again with the agent's own CLI: agent@name, or agy's one account.
    Login {
        /// agent@name, such as claude@work.
        account: String,
    },
    /// Make an account the default sign-in of its agent's CLI, moving the sign-in the default store
    /// held back into its own account's folder.
    Use {
        /// agent@name, such as claude@work.
        account: String,
        /// First name the sign-in the default store holds, which no account is named for yet:
        /// make <agent>@<NAME>'s empty folder and mark it the default.
        #[arg(long, value_name = "NAME")]
        adopt: Option<String>,
    },
    /// Start the agent's interactive CLI on an account in this terminal, in khemoo's place.
    Open {
        /// agent@name, such as claude@work, or agy's one account.
        account: String,
        /// Passed to the agent's CLI as they are, after --.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Hand one task to an agent on an account and print its answer.
    ///
    /// Only once the usage gate the ticks use lets the account start work; no flag that skips the
    /// agent's permission checks is passed.
    Run {
        /// agent@name, such as codex@work, or agy's one account.
        account: String,
        /// How long the agent may run, stopped with all it started at the end: 90s, 30m or 2h.
        #[arg(long, default_value = "30m", value_parser = delegate::duration)]
        timeout: std::time::Duration,
        /// The folder the agent runs in, within the current folder's git work tree; the current
        /// one unless given.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Let --cwd lie outside the current folder's git work tree.
        #[arg(long)]
        allow_any_cwd: bool,
        /// Pass this variable of khemoo's environment on to the agent too; repeatable. It gets
        /// only what a CLI needs to run otherwise.
        #[arg(long, value_name = "NAME")]
        pass_env: Vec<String>,
        /// The model, as the agent names it: claude-opus-5-5 or opus, gpt-5.5, gemini-3-pro.
        #[arg(long)]
        model: Option<String>,
        /// The task, after --; - alone reads it from stdin.
        #[arg(last = true, required = true)]
        task: Vec<String>,
    },
    /// Sign an account out and move its folder to the Trash, never deleting it.
    Remove {
        /// agent@name, such as claude@work.
        account: String,
        /// Move it without asking for the account to be typed.
        #[arg(long)]
        yes: bool,
        /// Move the folder without signing the account out first.
        #[arg(long)]
        keep_signed_in: bool,
    },
}

pub fn run() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Accounts(args) => accounts_command(&args),
        Command::Status { json, why } => status_command(json, why),
        Command::Mcp => mcp_command(),
        Command::InstallSkill { agent } => skill::install(&agent),
    }
}

fn status_command(json: bool, show_why: bool) -> ExitCode {
    let settings = Settings::load();
    let env = |key: &str| settings.get(key);
    let (status, why) = status::read(&env, !settings.accounts_off(), now_s());
    let origin = settings.origin().describe();
    for line in status::notes(&status, &why, show_why.then_some(origin.as_str())) {
        eprintln!("{line}");
    }
    if json {
        match serde_json::to_string(&status) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("khemoo status: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        print!("{}", status::text(&status));
    }
    ExitCode::SUCCESS
}

/// Serves until the session closes stdin. The settings are read again for each call, so a change
/// to harness.env shows without a restart. Why a part cannot be read is not written even to
/// stderr, which the client may keep in its logs: it may name a path.
fn mcp_command() -> ExitCode {
    let read = || {
        let settings = Settings::load();
        let env = |key: &str| settings.get(key);
        status::read(&env, !settings.accounts_off(), now_s()).0
    };
    match mcp::serve(std::io::stdin().lock(), std::io::stdout().lock(), &read) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("khemoo mcp: {error}");
            ExitCode::FAILURE
        }
    }
}

fn accounts_command(args: &AccountsArgs) -> ExitCode {
    let settings = Settings::load();
    let env = |key: &str| settings.get(key);
    let origin = settings.origin();
    eprintln!("khemoo: {}", origin.describe());
    if settings.accounts_off() {
        if args.json && args.command.is_none() {
            println!(r#"{{"accounts_off": true, "accounts": []}}"#);
        } else {
            println!("accounts off: AGENT_ACCOUNTS_DIR is set empty");
        }
        return if args.command.is_none() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let result = match &args.command {
        None => list(&env, args.json),
        Some(AccountsCommand::Add { agent, name }) => owners_terminal("khemoo accounts add", false)
            .and_then(|()| add(&env, &origin, agent, name)),
        Some(AccountsCommand::Login { account }) => {
            owners_terminal("khemoo accounts login", false).and_then(|()| login(&env, account))
        }
        Some(AccountsCommand::Open { account, args }) => {
            return delegate::open(&env, account, args);
        }
        Some(AccountsCommand::Run {
            account,
            timeout,
            cwd,
            allow_any_cwd,
            pass_env,
            model,
            task,
        }) => {
            return delegate::run(
                &env,
                &delegate::Task {
                    account,
                    timeout: *timeout,
                    cwd: cwd.as_deref(),
                    any_cwd: *allow_any_cwd,
                    pass_env,
                    model: model.as_deref(),
                    words: task,
                },
            );
        }
        Some(AccountsCommand::Use { account, adopt }) => {
            use_account(&env, &origin, account, adopt.as_deref())
        }
        Some(AccountsCommand::Remove {
            account,
            yes,
            keep_signed_in,
        }) => owners_terminal("khemoo accounts remove", false)
            .and_then(|()| remove(&env, &origin, account, *yes, *keep_signed_in)),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("khemoo accounts: {message}");
            ExitCode::FAILURE
        }
    }
}

fn wanted(key: &str) -> bool {
    key.starts_with("USAGE_")
        || key.starts_with("SEAT_")
        || key.starts_with("AGENT_BIN_")
        || matches!(
            key,
            "AGENT_ACCOUNTS_DIR"
                | "HARNESS_STATE"
                | "MAX_SLOTS"
                | "TICK_WIDTH"
                | "MODEL_COOLDOWN_S"
                | "TICK_MODELS"
                | "TICK_AGENT"
                | "LANE_MODEL"
                | "SUPERVISOR_MODEL"
        )
}

/// The environment as it is, an empty value included.
type RawEnv = Box<dyn Fn(&str) -> Option<String>>;

/// The settings as the harness's ticks read them, harness.env's over the environment's where the
/// file sets one: khemoo runs in the owner's shell, which has not sourced harness.env.
struct Settings {
    config: Option<Config>,
    env: RawEnv,
}

impl Settings {
    fn load() -> Self {
        Self {
            config: Config::load(wanted).ok(),
            env: Box::new(|key: &str| std::env::var(key).ok()),
        }
    }

    /// A setting's value. The accounts' root defaults under the home folder only where neither
    /// harness.env nor the environment assigns it: assigned empty, accounts are off.
    fn get(&self, key: &str) -> Option<String> {
        let value = match &self.config {
            Some(config) => config.get(key),
            None => (self.env)(key).filter(|value| !value.is_empty()),
        };
        value.or_else(|| {
            (!self.assigned(key))
                .then(|| default_of(key, (self.env)("HOME").filter(|home| !home.is_empty())))
                .flatten()
        })
    }

    /// Whether harness.env or the environment assigns `key`, even empty.
    fn assigned(&self, key: &str) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| config.file_raw(key).is_some())
            || (self.env)(key).is_some()
    }

    fn accounts_off(&self) -> bool {
        self.get("AGENT_ACCOUNTS_DIR").is_none() && self.assigned("AGENT_ACCOUNTS_DIR")
    }

    fn origin(&self) -> Origin {
        Origin {
            harness_env: self
                .config
                .as_ref()
                .map(|config| config.path().to_path_buf())
                .filter(|path| path.is_file()),
            state_in_env: (self.env)("HARNESS_STATE").is_some_and(|state| !state.is_empty()),
            projects: (self.env)("HARNESS_PROJECTS_DIR").filter(|dir| !dir.is_empty()),
        }
    }
}

/// Where the settings came from: each command names it, and `remove` trusts its look for live
/// ticks only when it says where the harness keeps its state.
struct Origin {
    harness_env: Option<PathBuf>,
    state_in_env: bool,
    projects: Option<String>,
}

impl Origin {
    fn describe(&self) -> String {
        let mut text = match &self.harness_env {
            Some(path) => format!("settings from {}", path.display()),
            None => "no harness.env read".to_owned(),
        };
        if let Some(dir) = &self.projects {
            let _ = write!(text, "; projects folder {dir}");
        }
        text
    }
}

fn default_of(key: &str, home: Option<String>) -> Option<String> {
    (key == "AGENT_ACCOUNTS_DIR")
        .then(|| home.map(|home| format!("{}/.khemoo/agents", home.trim_end_matches('/'))))
        .flatten()
}

/// agy's accounts, by the names their folders give them, or agy@default while none does. Only the
/// one agy's own store holds is agy's now; the others' sign-ins wait in their folders.
fn agy(env: Lookup, now: u64) -> Result<Vec<AgentUsage>, String> {
    let names = accounts::agy_names(env).unwrap_or_else(|why| {
        eprintln!("khemoo accounts: {why}; agy is listed as agy@default");
        Vec::new()
    });
    if names.is_empty() {
        return Ok(vec![accounts::agy_usage(env, DEFAULT, now)?]);
    }
    let holder = accounts::agy_name(env).unwrap_or_else(|why| {
        eprintln!("khemoo accounts: {why}");
        None
    });
    names
        .iter()
        .map(|name| {
            let mut usage = accounts::agy_usage(env, name, now)?;
            if holder.as_ref() != Some(name)
                && let Some(sign_in) = usage.sign_in.as_mut()
            {
                sign_in.reason = Some(format!(
                    "kept in its folder until khemoo accounts use agy@{name}"
                ));
            }
            Ok(usage)
        })
        .collect()
}

/// The accounts each agent's default store holds, as agent@name.
fn defaults(env: Lookup) -> Vec<String> {
    let Ok(root) = accounts::root(env) else {
        return Vec::new();
    };
    let mut keys: Vec<String> = ["claude", "codex"]
        .iter()
        .filter_map(|agent| {
            accounts::default_name(&root.join(agent)).map(|name| format!("{agent}@{name}"))
        })
        .collect();
    if let Ok(Some(name)) = accounts::agy_name(env) {
        keys.push(format!("agy@{name}"));
    }
    keys
}

/// agy's account's name while no folder names it.
const DEFAULT: &str = "default";

/// Each account with its state, worst first.
fn rated(
    env: Lookup,
    usages: Vec<AgentUsage>,
    now: u64,
) -> Result<Vec<(AgentUsage, Status)>, String> {
    let activity = accounts::Activity::read(env)?;
    let mut rated: Vec<(AgentUsage, Status)> = usages
        .into_iter()
        .map(|usage| {
            let status = accounts::status(&usage, &activity, now);
            (usage, status)
        })
        .collect();
    rated.sort_by_key(|(_, status)| status.state);
    Ok(rated)
}

fn document(rated: &[(AgentUsage, Status)], defaults: &[String]) -> Value {
    let accounts: Vec<Value> = rated
        .iter()
        .map(|(usage, status)| {
            let mut account = serde_json::to_value(usage).unwrap_or(Value::Null);
            if let (Value::Object(account), Value::Object(status)) = (
                &mut account,
                serde_json::to_value(status).unwrap_or(Value::Null),
            ) {
                account.extend(status);
                account.insert(
                    "default".to_owned(),
                    Value::Bool(defaults.contains(&usage.key())),
                );
            }
            account
        })
        .collect();
    serde_json::json!({ "accounts": accounts })
}

/// An account as one line: its state, its sign-in with when it ends where the CLI says, else when
/// it was last seen signed in, the command that signs it in again where it needs one, and its
/// usage.
fn line(usage: &AgentUsage, status: &Status, now: u64) -> String {
    let key = usage.key();
    let state = match &status.detail {
        Some(detail) => format!("{} ({detail})", status.state.as_str()),
        None => status.state.as_str().to_owned(),
    };
    let date =
        |at: &str| epoch_of(at).map_or_else(|| at.to_owned(), |at| iso_of(at)[..10].to_owned());
    let mut sign_in = match usage.sign_in.as_ref() {
        Some(sign_in) if sign_in.state == SignState::SignedIn => {
            let how = sign_in
                .method
                .as_ref()
                .map(|method| format!(" ({method})"))
                .unwrap_or_default();
            match (&sign_in.expires_at, status.days_left) {
                (Some(at), _) if status.state == State::Ended => {
                    format!("signed in{how}, ended {}", date(at))
                }
                (Some(at), Some(days)) => {
                    let left = match days {
                        0 => "under a day".to_owned(),
                        1 => "1 day".to_owned(),
                        days => format!("{days} days"),
                    };
                    format!("signed in{how}, ends {} (in {left})", date(at))
                }
                _ => format!(
                    "signed in{how}, end not reported, last confirmed {}",
                    iso_of(sign_in.checked_at)
                ),
            }
        }
        other => accounts::describe(other, now),
    };
    if let Some(plan) = &status.plan {
        let _ = write!(sign_in, ", plan {plan}");
    }
    if matches!(
        status.state,
        State::SignedOut | State::Ended | State::Ending
    ) {
        let _ = write!(sign_in, "; sign in again: khemoo accounts login {key}");
    }
    format!("{key}: {state}; {sign_in}; {}", accounts::usage_text(usage))
}

fn list(env: Lookup, json: bool) -> Result<bool, String> {
    let now = now_s();
    let mut usages = accounts::listed(env, now, true)?;
    if usages.is_empty() && !json {
        println!(
            "no claude or codex account under {}: khemoo accounts add <agent> <name> makes one",
            env("AGENT_ACCOUNTS_DIR").unwrap_or_default()
        );
    }
    usages.extend(agy(env, now)?);
    let rated = rated(env, usages, now)?;
    let defaults = defaults(env);
    if json {
        println!("{}", document(&rated, &defaults));
    } else {
        use std::io::IsTerminal;
        let shown = std::io::stdout().is_terminal();
        for text in terminal(
            &rated,
            now,
            &|usage| live_email(env, usage),
            shown,
            &defaults,
        ) {
            println!("{text}");
        }
        if let Ok(root) = accounts::root(env) {
            for agent in ["claude", "codex", "agy"] {
                if let Some(why) = crate::swap::in_progress(agent, Some(&root.join(agent))) {
                    println!("warning: {why}");
                }
            }
        }
    }
    Ok(true)
}

/// The list as lines, each account its agent's default store holds marked `default`: with
/// `shown`, each claude account with the email its CLI names now beside it, then, either way, a
/// warning for each email two accounts are signed in to, which would spend one account's usage as
/// two. The email is asked for here and never kept or passed on; only a terminal is shown it,
/// since output sent elsewhere may be kept.
fn terminal(
    rated: &[(AgentUsage, Status)],
    now: u64,
    email_of: &dyn Fn(&AgentUsage) -> Option<String>,
    shown: bool,
    defaults: &[String],
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut by_email: Vec<(String, Vec<String>)> = Vec::new();
    for (usage, status) in rated {
        let key = usage.key();
        let email = email_of(usage);
        let mut beside: Vec<&str> = Vec::new();
        if defaults.contains(&key) {
            beside.push("default");
        }
        if let Some(email) = email.as_deref().filter(|_| shown) {
            beside.push(email);
        }
        let text = line(usage, status, now);
        lines.push(if beside.is_empty() {
            text
        } else {
            text.replacen(
                &format!("{key}: "),
                &format!("{key} ({}): ", beside.join(", ")),
                1,
            )
        });
        let Some(email) = email else {
            continue;
        };
        let folded = email.to_ascii_lowercase();
        match by_email.iter_mut().find(|(known, _)| *known == folded) {
            Some((_, keys)) => keys.push(key),
            None => by_email.push((folded, vec![key])),
        }
    }
    for (_, keys) in by_email.iter().filter(|(_, keys)| keys.len() > 1) {
        lines.push(format!(
            "warning: {} are signed in to the same email, so their ticks share one account's \
usage limits",
            keys.join(" and ")
        ));
    }
    lines
}

/// The email a claude account's CLI names now; none for any other account.
fn live_email(env: Lookup, usage: &AgentUsage) -> Option<String> {
    let name = usage
        .account
        .as_deref()
        .filter(|_| usage.agent == "claude")?;
    accounts::email(env, &Account::resolve(env, &usage.agent, name).ok()?)
}

/// What an `agent@name` argument names.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// agy's one account, by the name the argument gives it.
    Agy(String),
    Folder {
        agent: String,
        name: String,
    },
}

fn target(text: &str) -> Result<Target, String> {
    if let Some(name) = text.strip_prefix("agy@") {
        if !accounts::valid_name(name) {
            return Err(format!(
                "'{text}': account '{name}' is not 1 to 32 of a-z, 0-9 and -, not starting with -"
            ));
        }
        return Ok(Target::Agy(name.to_owned()));
    }
    match usage::split_key(text)? {
        (agent, Some(name)) => Ok(Target::Folder { agent, name }),
        (_, None) => Err(format!(
            "'{text}' names no account: write agent@name, such as claude@work"
        )),
    }
}

/// Refuses `what`, one of the owner's own commands, unless the owner runs it at a terminal: never
/// in a Claude Code session, whose shells carry `CLAUDECODE`, nor under a tick, the supervisor or
/// a fleet session (`HARNESS_TICK`, `HARNESS_SUPERVISOR`, `FLEET_SESSION`), and only with a
/// terminal on stdin, and on stdout too with `stdout`. An agent session must not run these on the
/// owner's behalf: they sign accounts in and out, move their folders and sign-ins, and start an
/// agent interactively. It guards against a mistake, not a determined caller, which can make a
/// terminal of its own.
fn owners_terminal(what: &str, stdout: bool) -> Result<(), String> {
    use std::io::IsTerminal;
    let terminal = test_terminal()
        || (std::io::stdin().is_terminal() && (!stdout || std::io::stdout().is_terminal()));
    let agent = [
        "CLAUDECODE",
        "HARNESS_TICK",
        "HARNESS_SUPERVISOR",
        "FLEET_SESSION",
    ]
    .into_iter()
    .find(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    terminal_rule(what, agent, terminal)
}

fn terminal_rule(what: &str, agent: Option<&str>, terminal: bool) -> Result<(), String> {
    if agent == Some("CLAUDECODE") {
        return Err(format!(
            "{what} is the owner's, at a terminal: it is refused in a Claude Code session \
(CLAUDECODE is set)"
        ));
    }
    if let Some(name) = agent {
        return Err(format!(
            "{what} is the owner's, at a terminal: it is refused under an agent ({name} is set)"
        ));
    }
    if !terminal {
        return Err(format!(
            "{what} is the owner's, at a terminal: it is refused without one"
        ));
    }
    Ok(())
}

/// A debug build, which the shell suite runs, takes `KHEMOO_TEST_TERMINAL` for a terminal; a
/// release build has no such door.
#[cfg(debug_assertions)]
fn test_terminal() -> bool {
    crate::config::env_nonempty("KHEMOO_TEST_TERMINAL").is_some()
}

#[cfg(not(debug_assertions))]
fn test_terminal() -> bool {
    false
}

/// Makes a directory owner-only, its missing parents too with `parents`: mode 0700 on Unix, and on
/// Windows a protected DACL set on each as soon as it is made ([`crate::os::set_owner_only`]). One
/// that was there already is left as it is, for the caller's checks to judge.
pub(crate) fn make_private_dir(path: &Path, parents: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(parents);
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(path)
    }
    #[cfg(windows)]
    {
        if parents {
            crate::os::create_private_dir_all(path)?;
            return if path.is_dir() {
                Ok(())
            } else {
                Err(std::io::ErrorKind::AlreadyExists.into())
            };
        }
        std::fs::create_dir(path)?;
        crate::os::set_owner_only(path)
    }
}

const TERMS_NOTE: &str = "\
Before adding accounts: one third-party summary says both Anthropic and OpenAI allow several
accounts for separate purposes, but not to get around one workload's rate limits. Read each
provider's current terms first. Accounts for separate purposes (work, personal, a client) are the
safe use.";

fn add(env: Lookup, origin: &Origin, agent: &str, name: &str) -> Result<bool, String> {
    let Target::Folder { agent, name } = target(&format!("{agent}@{name}"))? else {
        return add_agy(env, origin, name);
    };
    let root = accounts::root(env)?;
    make_private_dir(&root, true).map_err(|error| format!("{}: {error}", root.display()))?;
    // An open or foreign root is refused before anything is made in it.
    let parent = accounts::private_root(env)?.join(&agent);
    make_private_dir(&parent, true).map_err(|error| format!("{}: {error}", parent.display()))?;
    let account = Account::locate(env, &agent, &name)?;
    match make_private_dir(&account.dir, false) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "{} already exists at {}: khemoo accounts login {0} signs it in again",
                account.key(),
                account.dir.display()
            ));
        }
        Err(error) => return Err(format!("{}: {error}", account.dir.display())),
    }
    let account = Account::resolve(env, &agent, &name)?;
    println!("made {}\n\n{TERMS_NOTE}\n", account.dir.display());
    if let Some(service) = keychain_entry(&account) {
        println!(
            "warning: the Keychain holds a sign-in an earlier account at this path left, which Claude \
Code may take up; delete it first with: security delete-generic-password -s '{service}'"
        );
    }
    sign_in(env, &account)
}

/// Names agy's account: makes `<root>/agy/agy-<name>`, owner-only and empty, and signs nothing
/// in, since agy's sign-in is already the OS keychain's. Once one is named, signs agy in to a new
/// account `name` instead ([`crate::swap::add_agy`]).
fn add_agy(env: Lookup, origin: &Origin, name: &str) -> Result<bool, String> {
    if name == DEFAULT {
        return Err(
            "agy@default is agy's one account unnamed, in the OS keychain: name it otherwise"
                .to_owned(),
        );
    }
    if accounts::agy_name(env)?.is_some() {
        let key = format!("agy@{name}");
        known_state(origin, &key)?;
        owners_terminal("khemoo accounts add agy for a second account", true)?;
        if !confirmed_move(
            &key,
            "This saves agy's sign-in in its account's folder, empties agy's store and starts agy \
to sign in to",
        ) {
            eprintln!("khemoo accounts: {key} was not typed; nothing was moved");
            return Ok(false);
        }
        let host = crate::swap::Host::of_this()?;
        let idle = |keys: &[String]| idle(env, keys);
        let checks = crate::swap::Checks {
            idle: &idle,
            processes: &crate::swap::processes,
        };
        return crate::swap::add_agy(env, &host, name, &checks, &|| sign_in_agy(env));
    }
    let root = accounts::root(env)?;
    make_private_dir(&root, true).map_err(|error| format!("{}: {error}", root.display()))?;
    // An open or foreign root is refused before anything is made in it.
    let parent = accounts::private_root(env)?.join("agy");
    make_private_dir(&parent, true).map_err(|error| format!("{}: {error}", parent.display()))?;
    let marker = accounts::agy_marker(env, name)?;
    make_private_dir(&marker, false).map_err(|error| format!("{}: {error}", marker.display()))?;
    println!(
        "made {}: agy's one sign-in, in the OS keychain, is now listed as agy@{name}. Nothing was \
signed in; khemoo accounts login agy@{name} starts agy to sign in. Ticks still name agy plainly",
        marker.display()
    );
    Ok(true)
}

/// Whether `name` is the agy account agy's own store holds now: its folder's name, else
/// `default`.
fn agy_is(env: Lookup, name: &str) -> Result<(), String> {
    let named = accounts::agy_name(env)?.unwrap_or_else(|| DEFAULT.to_owned());
    if name == named {
        Ok(())
    } else if accounts::agy_names(env)?.iter().any(|known| known == name) {
        Err(format!(
            "agy@{name}'s sign-in is kept in its folder while agy holds agy@{named}'s: khemoo \
accounts use agy@{name} first"
        ))
    } else {
        Err(format!(
            "agy@{name} is no account: agy's sign-in, in the OS keychain, is listed as agy@{named}"
        ))
    }
}

fn login(env: Lookup, text: &str) -> Result<bool, String> {
    match target(text)? {
        Target::Agy(name) => {
            let _held = hold(env, "agy")?;
            agy_is(env, &name)?;
            sign_in_agy(env)
        }
        Target::Folder { agent, name } => {
            narrow(&Account::locate(env, &agent, &name)?.dir)?;
            // The default store's account signs in there: no `use` may move it meanwhile.
            let _held = hold(env, &agent)?;
            sign_in(env, &Account::resolve(env, &agent, &name)?)
        }
    }
}

/// The agent's swap lock held shared ([`crate::swap::hold`]), where its folder exists.
fn hold(env: Lookup, agent: &str) -> Result<Option<std::fs::File>, String> {
    let dir = accounts::root(env)?.join(agent);
    if !dir.is_dir() {
        return Ok(None);
    }
    crate::swap::hold(agent, &dir).map(Some)
}

/// Narrows a folder made by hand, which a umask of 022 leaves readable by the group and every user,
/// to its owner alone, removing bits only, when it is this user's real directory. One the group or
/// every user could write to is refused instead: someone else may already have put files in it, and
/// narrowing would hide that. Anything else is left for [`Account::resolve`] to refuse. On Windows a
/// folder made by hand takes its parent's entries, which may let others read it; an empty one that
/// no one else may write to is given the protected DACL of [`crate::os::set_owner_only`] instead,
/// and one that holds files already is refused.
fn narrow(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return Ok(());
        };
        let mode = meta.permissions().mode() & 0o7777;
        if !meta.is_dir() || !crate::os::owned_by_me(dir, &meta) || mode & 0o7077 == 0 {
            return Ok(());
        }
        if mode & 0o022 != 0 {
            return Err(format!(
                "{0} is mode {mode:04o}, writable by its group or every user, so others may have \
put files in it: look through it and chmod go-w {0} by hand, or remove it and run khemoo accounts \
add again",
                dir.display()
            ));
        }
        let narrowed = mode & 0o700;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(narrowed))
            .map_err(|error| format!("{}: {error}", dir.display()))?;
        println!(
            "narrowed {} from {mode:04o} to {narrowed:04o}, its owner's alone",
            dir.display()
        );
    }
    #[cfg(windows)]
    {
        use crate::os::Refused;
        if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
            return Ok(());
        }
        match crate::os::check(dir, true) {
            // Narrowing replaces the entries its files inherit but not their own, and a handle
            // opened while they could be read stays open: only an empty folder is narrowed.
            Err(refused @ Refused::Grants { write: false, .. }) => {
                let mut entries = std::fs::read_dir(dir)
                    .map_err(|error| format!("{}: {error}", dir.display()))?;
                if entries.next().is_some() {
                    return Err(format!(
                        "{} {} and holds files already, which others may have read or keep open: \
remove it and run khemoo accounts add again, or fix its permissions and its files' by hand and sign \
out and in again so the token changes",
                        dir.display(),
                        refused.reason()
                    ));
                }
            }
            Err(refused @ Refused::Grants { write: true, .. }) => {
                return Err(format!(
                    "{}. Others may have put files in it already: look through it first, or \
remove it and run khemoo accounts add again",
                    refused.message(dir)
                ));
            }
            Ok(()) | Err(_) => return Ok(()),
        }
        crate::os::set_owner_only(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        println!(
            "narrowed {} to this user, SYSTEM and the Administrators",
            dir.display()
        );
    }
    Ok(())
}

/// Runs an agent's CLI in this terminal. SIGINT and SIGQUIT from the terminal reach the CLI, whose
/// exec resets them, while this process outlives them to say what happened. The handlers stay for
/// the life of the process, so a test run, which shares it, keeps its own.
fn interactive(command: &mut Process) -> std::io::Result<ExitStatus> {
    #[cfg(all(unix, not(test)))]
    crate::session::handle_int_and_quit()?;
    command.status()
}

fn sign_in(env: Lookup, account: &Account) -> Result<bool, String> {
    let key = account.key();
    let bin = accounts::bin(env, &account.agent);
    let words: &[&str] = if account.agent == "claude" {
        &["auth", "login"]
    } else {
        &["login"]
    };
    let retry = format!("khemoo accounts login {key}");
    println!(
        "signing in {key}: {}={} {bin} {}, every credential variable unset",
        account.variable(),
        account.dir.display(),
        words.join(" ")
    );
    let status = interactive(
        Process::new(&bin)
            .args(words)
            .env_clear()
            .envs(accounts::probe_env(std::env::vars(), account)),
    )
    .map_err(|error| {
        format!(
            "{bin}: {error}; {} stays: once {bin} runs, {retry}",
            account.dir.display()
        )
    })?;
    if !status.success() {
        eprintln!(
            "khemoo accounts: the sign-in failed or was cancelled ({status}); {} stays: retry with {retry}",
            account.dir.display()
        );
        return Ok(false);
    }
    let found = check_now(env, account);
    println!("{key}: {}", accounts::describe(Some(&found), now_s()));
    if found.state == SignState::SignedOut {
        eprintln!("khemoo accounts: {key} is still signed out: retry with {retry}");
        return Ok(false);
    }
    Ok(true)
}

/// The account's sign-in asked of its CLI now, and kept in every state folder of this host, so
/// neither the list nor any project's launcher goes on showing the answer from before the sign-in.
fn check_now(env: Lookup, account: &Account) -> SignIn {
    let found = accounts::probe(env, account, now_s());
    for state in states(env).unwrap_or_default() {
        locked(&state, |lock| {
            accounts::record(lock, &state, &account.key(), found.clone());
        });
    }
    found
}

/// The state folders of this host: the harness's own and, with `HARNESS_PROJECTS_DIR`, every
/// project's.
fn states(env: Lookup) -> Result<Vec<PathBuf>, String> {
    // As `usage::state_dir`, with HARNESS_HOME read as the other settings are.
    let home = env("HARNESS_HOME")
        .map(PathBuf::from)
        .or_else(crate::home::harness_home);
    let state = env("HARNESS_STATE")
        .map(PathBuf::from)
        .or_else(|| home.map(|home| crate::config::default_state(&home, env)))
        .ok_or("no harness state directory: set HARNESS_STATE")?;
    crate::host::states(env, &state)
}

/// Runs `then` under the accounts' lock of `state`. A launcher, the dashboard or another khemoo
/// holds it only while it checks, so it is waited for briefly; a lock that can never be taken there is not, and past either the state
/// folder is skipped, saying so. A state folder that does not exist keeps no checks and is not made.
fn locked(state: &Path, then: impl FnOnce(&accounts::Lock)) {
    if !state.is_dir() {
        return;
    }
    for _ in 0..LOCK_TRIES {
        match accounts::try_lock(state) {
            Ok(Some(lock)) => {
                then(&lock);
                return;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(why) => {
                eprintln!("khemoo accounts: skipped {}: {why}", state.display());
                return;
            }
        }
    }
    eprintln!(
        "khemoo accounts: skipped {}: another check, a launcher's, the dashboard's or another \
khemoo's, held its accounts' lock",
        state.display()
    );
}

/// How many times, 100 ms apart, the accounts' lock is tried.
const LOCK_TRIES: u32 = 30;

fn remove(
    env: Lookup,
    origin: &Origin,
    text: &str,
    yes: bool,
    keep_signed_in: bool,
) -> Result<bool, String> {
    let (agent, name) = match target(text)? {
        Target::Folder { agent, name } => (agent, name),
        Target::Agy(name) => return remove_agy(env, &name, yes),
    };
    known_state(origin, text)?;
    let account = Account::resolve(env, &agent, &name)?;
    let key = account.key();
    // Held to the end, so no `use` makes it the default meanwhile.
    let _held = hold(env, &agent)?;
    if account.is_default() {
        return Err(format!(
            "{key} is {agent}'s default sign-in, which the owner's own {agent} uses: make another \
account the default first (khemoo accounts use), so its sign-in is back in its folder"
        ));
    }
    let idle = || -> Result<(), String> {
        let live = live_ticks(env, &key)?;
        if live.is_empty() {
            return Ok(());
        }
        let pids: Vec<String> = live.iter().map(u32::to_string).collect();
        Err(format!(
            "{key} runs {} live tick(s), pid {}: remove it once they end",
            live.len(),
            pids.join(" ")
        ))
    };
    idle()?;
    let trash = crate::trash::Trash::of_host(env)?;
    if !yes {
        if !confirmed(&key, &account.dir)? {
            eprintln!("khemoo accounts: {key} was not typed; nothing was moved");
            return Ok(false);
        }
        // A tick may have started while the prompt waited.
        idle()?;
    }
    // Whatever can refuse the move is asked before the sign-out, which cannot be undone.
    trash.ready(&account.dir)?;
    if !keep_signed_in {
        sign_out(env, &account)?;
        // Linux and Windows keep a claude login in this file, and macOS falls back to it once the
        // Keychain item is gone, so one a sign-out leaves would still sign the folder in. Only its presence
        // is looked at, never its content.
        let left = account.dir.join(".credentials.json");
        if account.agent == "claude" && std::fs::symlink_metadata(&left).is_ok() {
            println!(
                "{} is still there after the sign-out, and Claude Code would sign in with it: it \
goes to the Trash with the folder; delete it there to end that sign-in",
                left.display()
            );
        }
        if let Some(service) = keychain_entry(&account) {
            println!(
                "the Keychain still holds {key}'s sign-in; delete it with: \
security delete-generic-password -s '{service}'"
            );
        }
    }
    let forget = || {
        for state in states(env).unwrap_or_default() {
            locked(&state, |lock| accounts::forget(lock, &state, &key));
        }
    };
    // The ticks and the folder are checked again as they are now: a slow sign-out leaves time for
    // a tick to start on the account, and the prompt and the sign-out for the folder to be swapped.
    let moved = idle()
        .and_then(|()| Account::resolve(env, &agent, &name))
        .and_then(|account| trash.take(&account.dir, now_s()).map(|to| (account, to)));
    let (account, to) = match moved {
        Ok(moved) => moved,
        // Its kept checks would go on showing it signed in, and ticks would be sent to it.
        Err(why) if !keep_signed_in => {
            forget();
            return Err(format!("{why}; {key} is signed out but was not moved"));
        }
        Err(why) => return Err(why),
    };
    forget();
    println!(
        "moved {} to {}; moving it back restores {key}",
        account.dir.display(),
        to
    );
    Ok(true)
}

/// Refuses while where live ticks are kept is a guess: a tick running elsewhere would go unseen.
fn known_state(origin: &Origin, text: &str) -> Result<(), String> {
    // A projects folder names every project's state, wherever its own harness.env is.
    if origin.harness_env.is_none() && !origin.state_in_env && origin.projects.is_none() {
        return Err(format!(
            "no harness.env was read and neither HARNESS_STATE nor HARNESS_PROJECTS_DIR is set, so \
where live ticks are kept is unknown: export HARNESS_STATE, or HARNESS_PROJECTS_DIR on a projects \
host, first; {text} was not touched"
        ));
    }
    Ok(())
}

/// Refuses while a live tick of this host's harness runs on any of `keys`.
fn idle(env: Lookup, keys: &[String]) -> Result<(), String> {
    for key in keys {
        let live = live_ticks(env, key)?;
        if !live.is_empty() {
            let pids: Vec<String> = live.iter().map(u32::to_string).collect();
            return Err(format!(
                "{key} runs {} live tick(s), pid {}: retry once they end",
                live.len(),
                pids.join(" ")
            ));
        }
    }
    // An `open` or `run` of the owner's runs on the account's store, the default one for the
    // account it holds, and keeps the sign-in it read in memory.
    for state in states(env)? {
        if let Some((key, kind)) = crate::sessions::live(&state)
            .into_iter()
            .find(|(key, _)| keys.contains(key))
        {
            return Err(format!(
                "a khemoo accounts {} on {key} is running, and keeps the sign-in it read: end it \
first",
                match kind {
                    crate::sessions::Kind::Session => "open",
                    crate::sessions::Kind::Run => "run",
                }
            ));
        }
    }
    Ok(())
}

fn use_account(
    env: Lookup,
    origin: &Origin,
    text: &str,
    adopt: Option<&str>,
) -> Result<bool, String> {
    let (agent, name) = match target(text)? {
        Target::Folder { agent, name } => (agent, name),
        Target::Agy(name) => ("agy".to_owned(), name),
    };
    if let Some(adopt) = adopt {
        target(&format!("{agent}@{adopt}"))?;
    }
    if agent == "agy" && [Some(name.as_str()), adopt].contains(&Some(DEFAULT)) {
        return Err(
            "agy@default is agy's sign-in unnamed: name an agy account otherwise".to_owned(),
        );
    }
    known_state(origin, text)?;
    owners_terminal("khemoo accounts use", true)?;
    let key = format!("{agent}@{name}");
    if !confirmed_move(
        &key,
        &format!(
            "This moves the sign-in your own {agent} uses back into its account's folder, and \
makes its default sign-in"
        ),
    ) {
        eprintln!("khemoo accounts: {key} was not typed; nothing was moved");
        return Ok(false);
    }
    let host = crate::swap::Host::of_this()?;
    let idle = |keys: &[String]| idle(env, keys);
    let checks = crate::swap::Checks {
        idle: &idle,
        processes: &crate::swap::processes,
    };
    if let crate::swap::Done::Swapped { from } =
        crate::swap::use_account(env, &host, &agent, &name, adopt, &checks)?
        && agent != "agy"
    {
        // Each sign-in is checked where it is now, so neither the list nor any launcher goes on
        // showing the answer from before.
        for name in std::iter::once(name).chain(from) {
            if let Ok(account) = Account::resolve(env, &agent, &name) {
                let found = check_now(env, &account);
                println!(
                    "{}: {}",
                    account.key(),
                    accounts::describe(Some(&found), now_s())
                );
            }
        }
    }
    Ok(true)
}

/// Signs the account out with its own CLI, as a sign-in runs it, so the sign-in its folder holds
/// ends rather than lying in the Trash.
fn sign_out(env: Lookup, account: &Account) -> Result<(), String> {
    let key = account.key();
    let bin = accounts::bin(env, &account.agent);
    let words: &[&str] = if account.agent == "claude" {
        &["auth", "logout"]
    } else {
        &["logout"]
    };
    println!(
        "signing out {key}: {}={} {bin} {}, every credential variable unset",
        account.variable(),
        account.dir.display(),
        words.join(" ")
    );
    let status = interactive(
        Process::new(&bin)
            .args(words)
            .env_clear()
            .envs(accounts::probe_env(std::env::vars(), account)),
    );
    let why = match status {
        Ok(status) if status.success() => return Ok(()),
        Ok(status) => status.to_string(),
        Err(error) => format!("{bin}: {error}"),
    };
    Err(format!(
        "signing out {key} failed ({why}); nothing was moved: sign it out by hand, or pass \
--keep-signed-in to move it signed in"
    ))
}

/// The Keychain service Claude Code keeps a folder's sign-in under on macOS, as docs/INSTANCE.md
/// gives it: the first 8 hex digits of the SHA-256 of the folder's path.
pub(crate) fn keychain_service(dir: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(dir.display().to_string().as_bytes());
    digest
        .iter()
        .take(4)
        .fold("Claude Code-credentials-".to_owned(), |mut name, byte| {
            let _ = write!(name, "{byte:02x}");
            name
        })
}

/// The Keychain service of a claude account whose entry exists, on macOS. Tests never ask the
/// Keychain: the shell suite stands a fake security(1) in.
fn keychain_entry(account: &Account) -> Option<String> {
    let service = keychain_service(&account.dir);
    (account.agent == "claude" && keychain_has(&service)).then_some(service)
}

/// Whether the Keychain holds an entry for `service`. security(1) is asked without -w, so it prints
/// no secret, and what it prints is discarded.
#[cfg(all(target_os = "macos", not(test)))]
fn keychain_has(service: &str) -> bool {
    use std::process::Stdio;
    // The system's own, never one PATH names. A debug build, which the shell suite runs, takes a
    // stand-in, so no test asks the owner's Keychain; a release build has no such door.
    #[cfg(debug_assertions)]
    let security = crate::config::env_nonempty("KHEMOO_TEST_SECURITY")
        .unwrap_or_else(|| "/usr/bin/security".to_owned());
    #[cfg(not(debug_assertions))]
    let security = "/usr/bin/security";
    Process::new(security)
        .args(["find-generic-password", "-s", service])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(all(target_os = "macos", not(test))))]
fn keychain_has(_service: &str) -> bool {
    false
}

/// The pids of the live ticks on the account `key` that this host's harness records: in its state
/// directory and, with `HARNESS_PROJECTS_DIR`, every project's. Which directories were looked in is
/// printed: `HARNESS_PROJECTS_DIR` comes from the environment only, and a shell without it sees
/// none of the projects' ticks.
fn live_ticks(env: Lookup, key: &str) -> Result<Vec<u32>, String> {
    let states = states(env)?;
    let shown: Vec<String> = states.iter().map(|s| s.display().to_string()).collect();
    println!("live ticks looked for in {}", shown.join(", "));
    let mut pids = Vec::new();
    for state in states {
        let ticks = crate::ticks::scan(&state.to_string_lossy()).map_err(|error| {
            format!("cannot read the live ticks of {}: {error}", state.display())
        })?;
        pids.extend(
            ticks
                .iter()
                .filter(|tick| tick.key() == key)
                .map(|tick| tick.pid),
        );
    }
    Ok(pids)
}

/// Moves the folder that names agy's account to the Trash, so it reads `agy@default` again. agy
/// has no sign-out command: its sign-in stays in the OS keychain.
fn remove_agy(env: Lookup, name: &str, yes: bool) -> Result<bool, String> {
    if name == DEFAULT && accounts::agy_name(env)?.is_none() {
        return Err(
            "agy@default is agy's one sign-in, kept in the OS keychain with no folder to remove: \
sign out inside agy"
                .to_owned(),
        );
    }
    let _held = hold(env, "agy")?;
    let holds = agy_is(env, name).is_ok();
    if !holds && !accounts::agy_names(env)?.iter().any(|known| known == name) {
        agy_is(env, name)?;
    }
    let key = format!("agy@{name}");
    let marker = accounts::agy_marker(env, name)?;
    if holds && accounts::agy_names(env)?.len() > 1 {
        return Err(format!(
            "{key} is agy's sign-in now: make another agy account agy's first (khemoo accounts use)"
        ));
    }
    let trash = crate::trash::Trash::of_host(env)?;
    if !yes && !confirmed(&key, &marker)? {
        eprintln!("khemoo accounts: {key} was not typed; nothing was moved");
        return Ok(false);
    }
    trash.ready(&marker)?;
    // Checked again as it is now: the prompt left time for it to be swapped.
    if agy_is(env, name).is_ok() != holds {
        return Err(format!(
            "{key} changed while the prompt waited; nothing was moved"
        ));
    }
    let to = trash.take(&marker, now_s())?;
    if holds {
        let root = accounts::root(env)?;
        let _ = std::fs::remove_file(root.join("agy").join(accounts::DEFAULT_MARKER));
        println!(
            "moved {} to {}; agy was not signed out, since agy has no sign-out command: its \
sign-in stays in the OS keychain, listed as agy@default; sign out inside agy to end it",
            marker.display(),
            to
        );
    } else {
        println!(
            "moved {} to {}, with the sign-in kept in it: delete it from there to end that sign-in",
            marker.display(),
            to
        );
    }
    Ok(true)
}

/// Whether the owner, at a terminal, typed the account `key` to confirm moving `dir`.
fn confirmed(key: &str, dir: &Path) -> Result<bool, String> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "removing {key} needs --yes, or a terminal to type {key} in"
        ));
    }
    print!(
        "This moves {} to the Trash. Type {key} to go on: ",
        dir.display()
    );
    let _ = std::io::stdout().flush();
    Ok(typed(std::io::stdin().lock(), key))
}

/// Whether the owner typed `key` after `what`, said at the terminal [`owners_terminal`] checked.
fn confirmed_move(key: &str, what: &str) -> bool {
    print!("{what} {key}. Type {key} to go on: ");
    let _ = std::io::stdout().flush();
    typed(std::io::stdin().lock(), key)
}

fn typed(mut input: impl BufRead, key: &str) -> bool {
    let mut line = String::new();
    input.read_line(&mut line).is_ok() && line.trim() == key
}

fn sign_in_agy(env: Lookup) -> Result<bool, String> {
    let bin = accounts::bin(env, "agy");
    println!(
        "agy signs in inside its own session: starting {bin}, every credential variable unset; \
sign in there, then quit it"
    );
    let unset = accounts::credentials();
    let status = interactive(
        Process::new(&bin)
            .env_clear()
            .envs(std::env::vars().filter(|(name, _)| !unset.contains(&name.as_str()))),
    )
    .map_err(|error| format!("{bin}: {error}"))?;
    println!(
        "{bin} exited ({status}); khemoo exits 0 only if agy did, which says nothing of agy's \
sign-in: agy keeps it in the OS keychain, where khemoo cannot check it"
    );
    Ok(status.success())
}

#[cfg(all(test, unix))]
mod tests {
    use super::logic_tests::{seat, signed};
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("khemoo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An origin whose state folder comes from the environment, as the tests' lookups give it.
    fn state_known() -> Origin {
        Origin {
            harness_env: None,
            state_in_env: true,
            projects: None,
        }
    }

    /// Settings read from `<home>/instance/harness.env` holding `file`, over `pairs` as the
    /// environment.
    fn settings_of(home: &Path, file: Option<&str>, pairs: &[(&str, &str)]) -> Settings {
        std::fs::create_dir_all(home.join("instance")).unwrap();
        if let Some(text) = file {
            std::fs::write(home.join("instance/harness.env"), text).unwrap();
        }
        let raw = env_of(pairs);
        let nonempty = env_of(pairs);
        Settings {
            config: Some(Config::load_in(
                home,
                move |key: &str| nonempty(key).filter(|value| !value.is_empty()),
                wanted,
            )),
            env: Box::new(raw),
        }
    }

    #[test]
    fn the_owners_commands_need_a_terminal_and_no_claude_code_session() {
        assert_eq!(terminal_rule("khemoo accounts open", None, true), Ok(()));
        let error = terminal_rule("khemoo accounts open", Some("CLAUDECODE"), true).unwrap_err();
        assert!(error.contains("CLAUDECODE is set"), "{error}");
        let error = terminal_rule("khemoo accounts remove", None, false).unwrap_err();
        assert!(error.contains("refused without one"), "{error}");
    }

    #[test]
    fn the_settings_name_where_they_came_from() {
        let root = scratch("origin");
        let bare = settings_of(&root.join("bare"), None, &[("HOME", "/home/dev-a")]);
        assert_eq!(bare.origin().describe(), "no harness.env read");
        assert!(!bare.origin().state_in_env);
        assert_eq!(
            bare.get("AGENT_ACCOUNTS_DIR").as_deref(),
            Some("/home/dev-a/.khemoo/agents")
        );
        let read = settings_of(
            &root.join("read"),
            Some("AGENT_ACCOUNTS_DIR=/srv/agents\n"),
            &[
                ("HOME", "/home/dev-a"),
                ("AGENT_ACCOUNTS_DIR", "/elsewhere"),
                ("HARNESS_STATE", "/srv/state"),
                ("HARNESS_PROJECTS_DIR", "/srv/projects"),
            ],
        );
        let origin = read.origin();
        assert_eq!(
            origin.describe(),
            format!(
                "settings from {}; projects folder /srv/projects",
                root.join("read/instance/harness.env").display()
            )
        );
        assert!(origin.state_in_env);
        assert_eq!(
            read.get("AGENT_ACCOUNTS_DIR").as_deref(),
            Some("/srv/agents"),
            "a key harness.env assigns wins, as for the ticks"
        );
        assert!(!read.accounts_off() && !bare.accounts_off());
        let file_off = settings_of(
            &root.join("file-off"),
            Some("AGENT_ACCOUNTS_DIR=\n"),
            &[
                ("HOME", "/home/dev-a"),
                ("AGENT_ACCOUNTS_DIR", "/elsewhere"),
            ],
        );
        let env_off = settings_of(
            &root.join("env-off"),
            None,
            &[("HOME", "/home/dev-a"), ("AGENT_ACCOUNTS_DIR", "")],
        );
        for off in [&file_off, &env_off] {
            assert!(off.accounts_off());
            assert_eq!(off.get("AGENT_ACCOUNTS_DIR"), None);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_cooldown_length_is_harness_envs_as_the_ticks_read_it() {
        let root = scratch("cooldown");
        let settings = settings_of(
            &root,
            Some("MODEL_COOLDOWN_S=60\n"),
            &[("MODEL_COOLDOWN_S", "1800")],
        );
        assert_eq!(settings.get("MODEL_COOLDOWN_S").as_deref(), Some("60"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remove_refuses_while_the_state_folder_is_a_guess() {
        let root = scratch("guess");
        let agents = root.join("agents");
        std::fs::create_dir_all(agents.join("claude/claude-work")).unwrap();
        let env = env_of(&[
            ("HOME", root.to_str().unwrap()),
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
        ]);
        let guess = Origin {
            harness_env: None,
            state_in_env: false,
            projects: None,
        };
        let error = remove(&env, &guess, "claude@work", true, false).unwrap_err();
        assert!(
            error.contains("export HARNESS_STATE, or HARNESS_PROJECTS_DIR"),
            "{error}"
        );
        assert!(agents.join("claude/claude-work").is_dir());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_root_defaults_under_home() {
        assert_eq!(
            default_of("AGENT_ACCOUNTS_DIR", Some("/home/dev-a/".to_owned())).as_deref(),
            Some("/home/dev-a/.khemoo/agents")
        );
        assert_eq!(default_of("AGENT_ACCOUNTS_DIR", None), None);
        assert_eq!(
            default_of("HARNESS_STATE", Some("/home/dev-a".to_owned())),
            None
        );
    }

    #[test]
    fn the_commands_parse() {
        let args = |words: &[&str]| {
            Cli::try_parse_from(words).map(|cli| {
                let Command::Accounts(args) = cli.command else {
                    panic!("not accounts: {words:?}");
                };
                (args.json, args.command)
            })
        };
        assert_eq!(args(&["khemoo", "accounts"]).unwrap(), (false, None));
        assert_eq!(
            args(&["khemoo", "accounts", "--json"]).unwrap(),
            (true, None)
        );
        assert_eq!(
            args(&["khemoo", "accounts", "add", "claude", "work"]).unwrap(),
            (
                false,
                Some(AccountsCommand::Add {
                    agent: "claude".to_owned(),
                    name: "work".to_owned()
                })
            )
        );
        assert_eq!(
            args(&["khemoo", "accounts", "login", "codex@home"]).unwrap(),
            (
                false,
                Some(AccountsCommand::Login {
                    account: "codex@home".to_owned()
                })
            )
        );
        assert_eq!(
            args(&["khemoo", "accounts", "remove", "claude@work", "--yes"]).unwrap(),
            (
                false,
                Some(AccountsCommand::Remove {
                    account: "claude@work".to_owned(),
                    yes: true,
                    keep_signed_in: false,
                })
            )
        );
        assert_eq!(
            args(&[
                "khemoo",
                "accounts",
                "remove",
                "claude@work",
                "--keep-signed-in"
            ])
            .unwrap(),
            (
                false,
                Some(AccountsCommand::Remove {
                    account: "claude@work".to_owned(),
                    yes: false,
                    keep_signed_in: true,
                })
            )
        );
        assert_eq!(
            args(&[
                "khemoo",
                "accounts",
                "open",
                "claude@work",
                "--",
                "--resume",
                "-x"
            ])
            .unwrap(),
            (
                false,
                Some(AccountsCommand::Open {
                    account: "claude@work".to_owned(),
                    args: vec!["--resume".to_owned(), "-x".to_owned()],
                })
            )
        );
        assert_eq!(
            args(&[
                "khemoo",
                "accounts",
                "run",
                "codex@work",
                "--model",
                "gpt-5.5",
                "--",
                "fix",
                "-it"
            ])
            .unwrap(),
            (
                false,
                Some(AccountsCommand::Run {
                    account: "codex@work".to_owned(),
                    timeout: std::time::Duration::from_secs(1800),
                    cwd: None,
                    allow_any_cwd: false,
                    pass_env: Vec::new(),
                    model: Some("gpt-5.5".to_owned()),
                    task: vec!["fix".to_owned(), "-it".to_owned()],
                })
            )
        );
        for bad in [
            &["khemoo"][..],
            &["khemoo", "accounts", "run", "claude@work"],
            &["khemoo", "accounts", "run", "claude@work", "do", "it"],
            &[
                "khemoo",
                "accounts",
                "run",
                "claude@work",
                "--yolo",
                "--",
                "x",
            ],
            &[
                "khemoo",
                "accounts",
                "run",
                "claude@work",
                "--timeout",
                "0",
                "--",
                "x",
            ],
            &["khemoo", "accounts", "open", "claude@work", "--resume"],
            &["khemoo", "accounts", "remove"],
            &["khemoo", "accounts", "remove", "claude@work", "--force"],
            &["khemoo", "accounts", "--bogus"],
            &["khemoo", "accounts", "add", "claude"],
            &["khemoo", "accounts", "add", "claude", "a", "b"],
            &["khemoo", "accounts", "login"],
            &["khemoo", "accounts", "--json", "add", "claude", "work"],
        ] {
            assert!(args(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_account_argument_is_agent_at_name() {
        assert_eq!(
            target("agy@default").unwrap(),
            Target::Agy("default".to_owned())
        );
        assert_eq!(
            target("agy@studio").unwrap(),
            Target::Agy("studio".to_owned())
        );
        assert_eq!(
            target("claude@client-2").unwrap(),
            Target::Folder {
                agent: "claude".to_owned(),
                name: "client-2".to_owned()
            }
        );
        for (bad, why) in [
            ("agy@Work", "is not 1 to 32"),
            ("claude", "names no account"),
            ("claude@", "is not 1 to 32"),
            ("claude@-a", "is not 1 to 32"),
            ("claude@Work", "is not 1 to 32"),
            ("claude@a/b", "is not 1 to 32"),
            ("aider@work", "only claude and codex"),
            ("@work", "agent ''"),
        ] {
            let error = target(bad).unwrap_err();
            assert!(error.contains(why), "{bad}: {error}");
        }
    }

    /// A fake CLI for `agent` that records the folder and the arguments it ran with, signs in by
    /// leaving `signed-in` in the folder unless `refuse` exists beside it, and answers a status
    /// check as the real one does.
    fn fake_cli(dir: &Path, agent: &str) -> PathBuf {
        let path = dir.join(agent);
        let variable = accounts::variable(agent).unwrap();
        accounts::tests::write_executable(
            &path,
            &format!(
                r#"#!/bin/sh
dir=${variable}
case "$*" in
    "auth status --json")
        [ -e "$dir/signed-in" ] && echo '{{"loggedIn": true, "authMethod": "claude.ai"}}' || echo '{{"loggedIn": false}}' ;;
    "login status")
        [ -e "$dir/signed-in" ] && echo "Logged in using ChatGPT" >&2 || echo "Not logged in" >&2 ;;
    "auth logout" | logout)
        echo "$dir $*" >> {seen}
        [ -e {refuse} ] && exit 1
        rm -f "$dir/signed-in" ;;
    *)
        echo "$dir $*" >> {seen}
        [ -e {refuse} ] && exit 1
        touch "$dir/signed-in" ;;
esac
"#,
                seen = dir.join("seen").display(),
                refuse = dir.join("refuse").display(),
            ),
        );
        path
    }

    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn add_makes_an_owner_only_folder_and_signs_in_there() {
        let root = scratch("add");
        std::fs::create_dir_all(root.join("state")).unwrap();
        let agents = root.join("home/.khemoo/agents");
        let claude = fake_cli(&root, "claude");
        let codex = fake_cli(&root, "codex");
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("AGENT_BIN_codex", codex.to_str().unwrap()),
            ("HARNESS_STATE", root.join("state").to_str().unwrap()),
        ]);
        assert_eq!(add(&env, &state_known(), "claude", "work"), Ok(true));
        assert_eq!(add(&env, &state_known(), "codex", "work"), Ok(true));
        let work = agents.join("claude/claude-work");
        for dir in [
            &agents,
            &agents.join("claude"),
            &work,
            &agents.join("codex"),
        ] {
            assert_eq!(mode_of(dir), 0o700, "{}", dir.display());
        }
        assert_eq!(
            std::fs::read_to_string(root.join("seen")).unwrap(),
            format!(
                "{} auth login\n{} login\n",
                work.display(),
                agents.join("codex/codex-work").display()
            )
        );
        assert_eq!(
            accounts::cached(&root.join("state"), "claude@work")
                .unwrap()
                .state,
            SignState::SignedIn,
            "the check after the sign-in is kept for the list and the launcher"
        );
        let again = add(&env, &state_known(), "claude", "work").unwrap_err();
        assert!(again.contains("already exists"), "{again}");
        assert!(
            again.contains("khemoo accounts login claude@work"),
            "{again}"
        );
        std::fs::write(root.join("refuse"), "").unwrap();
        assert_eq!(add(&env, &state_known(), "claude", "home"), Ok(false));
        assert!(
            agents.join("claude/claude-home").is_dir(),
            "a failed sign-in leaves the folder for login"
        );
        assert_eq!(login(&env, "claude@home"), Ok(false));
        std::fs::remove_file(root.join("refuse")).unwrap();
        assert_eq!(login(&env, "claude@home"), Ok(true));
        assert!(agents.join("claude/claude-home/signed-in").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_sign_in_whose_check_cannot_be_read_is_not_kept_signed_out() {
        let root = scratch("unread");
        let agents = root.join("agents");
        let state = root.join("state");
        std::fs::create_dir_all(agents.join("claude/claude-work")).unwrap();
        std::fs::create_dir_all(state.join("accounts")).unwrap();
        std::fs::write(
            state.join("accounts/claude@work.json"),
            r#"{"state": "signed_out", "method": null, "expires_at": null, "checked_at": 1, "logged": "signed_out"}"#,
        )
        .unwrap();
        let claude = root.join("claude");
        accounts::tests::write_executable(&claude, "#!/bin/sh\necho 'not json'\n");
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
        ]);
        assert_eq!(login(&env, "claude@work"), Ok(true));
        assert_eq!(
            accounts::cached(&state, "claude@work").unwrap().state,
            SignState::Unknown
        );
        let kept = std::fs::read_to_string(state.join("accounts/claude@work.json")).unwrap();
        assert!(
            kept.contains(r#""logged":"signed_out""#),
            "the launcher still logs the change: {kept}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn add_refuses_agy_a_bad_name_or_agent_and_an_open_root() {
        let root = scratch("refuse");
        let agents = root.join("agents");
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", "/nonexistent/claude"),
        ]);
        for (agent, name, why) in [
            ("aider", "work", "only claude and codex"),
            ("claude", "Work", "is not 1 to 32"),
            ("claude", "-a", "is not 1 to 32"),
            ("claude", &"x".repeat(33), "is not 1 to 32"),
        ] {
            let error = add(&env, &state_known(), agent, name).unwrap_err();
            assert!(error.contains(why), "{agent} {name}: {error}");
        }
        assert!(!agents.exists(), "a refused add makes nothing");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::set_permissions(&agents, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();
        let error = add(&env, &state_known(), "claude", "work").unwrap_err();
        assert!(
            error.contains("writable by its group or every user"),
            "{error}"
        );
        assert!(
            !agents.join("claude").exists(),
            "nothing is made in an open root"
        );
        std::fs::set_permissions(&agents, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        std::fs::create_dir(agents.join("claude")).unwrap();
        let error = login(&env, "claude@absent").unwrap_err();
        assert!(error.contains("claude-absent"), "{error}");
        let error = add(&env_of(&[]), &state_known(), "claude", "work").unwrap_err();
        assert!(error.contains("AGENT_ACCOUNTS_DIR is not set"), "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_json_lists_each_account_and_agy_default() {
        let root = scratch("json");
        let state = root.join("state");
        std::fs::create_dir_all(root.join("agents/codex/codex-work")).unwrap();
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", root.join("agents").to_str().unwrap()),
            ("AGENT_BIN_codex", "/nonexistent/codex"),
            ("HARNESS_STATE", state.to_str().unwrap()),
        ]);
        let mut usages = accounts::listed(&env, 1_000, true).unwrap();
        usages.extend(agy(&env, 1_000).unwrap());
        let rated = rated(&env, usages, 1_000).unwrap();
        let doc = document(&rated, &[]);
        let listed = doc["accounts"].as_array().unwrap();
        let keys: Vec<(&str, &str, &str)> = listed
            .iter()
            .map(|account| {
                (
                    account["agent"].as_str().unwrap(),
                    account["account"].as_str().unwrap(),
                    account["sign_in"]["state"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            keys,
            [("codex", "work", "unknown"), ("agy", "default", "unknown")]
        );
        for account in listed {
            for field in [
                "source",
                "reading",
                "windows",
                "cap",
                "state",
                "days_left",
                "plan",
            ] {
                assert!(account.get(field).is_some(), "{field} in {account}");
            }
        }
        // The codex account's fetch cannot run; agy is not installed, so it has no windows to read.
        let states: Vec<&str> = listed.iter().filter_map(|a| a["state"].as_str()).collect();
        assert_eq!(states, ["no-reading", "unknown"]);
        assert_eq!(
            listed[1]["sign_in"]["reason"],
            "agy keeps it in the OS keychain"
        );
        let (agy, status) = &rated[1];
        let text = line(agy, status, 1_000);
        assert!(
            text.starts_with(
                "agy@default: unknown; sign-in unknown (agy keeps it in the OS keychain); cap "
            ),
            "{text}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_list_shows_agys_quota_and_a_codex_account_with_no_reading_yet() {
        let root = scratch("agy-usage");
        let state = root.join("state");
        std::fs::create_dir_all(root.join("agents/codex/codex-work")).unwrap();
        let agy_bin = root.join("agy");
        accounts::tests::write_executable(
            &agy_bin,
            &format!(
                "#!/bin/sh\necho '{}'\n",
                r#"{"status":"SUCCESS","command":{"data":{"groups":[{"buckets":[{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.75},{"id":"gemini-5h","window":"5h","remaining_fraction":1}]},{"buckets":[{"id":"3p-weekly","window":"weekly","remaining_fraction":1},{"id":"3p-5h","window":"5h","remaining_fraction":1}]}]}}}"#
            ),
        );
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", root.join("agents").to_str().unwrap()),
            ("AGENT_BIN_agy", agy_bin.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
        ]);
        // Read without a fetch, as the dashboard's page reads them.
        let codex = accounts::usages(&env).unwrap().remove(0);
        let codex_rated = rated(&env, vec![codex], 1_000).unwrap();
        let (codex, status) = &codex_rated[0];
        let text = line(codex, status, 1_000);
        assert!(text.ends_with("cap 0, no reading yet"), "{text}");
        assert!(!text.contains(root.to_str().unwrap()), "{text}");

        let usages = accounts::listed(&env, 1_000, true).unwrap();
        assert_eq!(
            usages.len(),
            1,
            "agy is listed beside the folders, not among them"
        );
        let agy_rated = rated(&env, agy(&env, 1_000).unwrap(), 1_000).unwrap();
        let (agy, status) = &agy_rated[0];
        let text = line(agy, status, 1_000);
        assert!(
            text.ends_with(
                "gemini_weekly=25% gemini_five_hour=0% other_weekly=0% other_five_hour=0%"
            ),
            "{text}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_the_account_typed_in_full_confirms() {
        assert!(typed(&b"claude@work\n"[..], "claude@work"));
        assert!(typed(&b"  claude@work  \n"[..], "claude@work"));
        for other in [&b"work\n"[..], b"y\n", b"", b"claude@work2\n"] {
            assert!(!typed(other, "claude@work"));
        }
    }

    #[test]
    fn remove_moves_the_folder_to_the_trash_unless_a_tick_runs_on_it() {
        let root = scratch("remove");
        let home = root.join("home");
        let state = root.join("state");
        let agents = home.join(".khemoo/agents");
        let work = agents.join("claude/claude-work");
        std::fs::create_dir_all(work.join("kept")).unwrap();
        std::fs::create_dir_all(agents.join("claude/claude-home")).unwrap();
        std::fs::create_dir_all(state.join("locks")).unwrap();
        std::fs::write(work.join("signed-in"), "").unwrap();
        let claude = fake_cli(&root, "claude");
        let env = env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
        ]);
        let error = remove(&env, &state_known(), "agy@default", true, false).unwrap_err();
        assert!(error.contains("OS keychain"), "{error}");
        let error = remove(&env, &state_known(), "codex@work", true, false).unwrap_err();
        assert!(error.contains("codex"), "{error}");
        // This test's own process stands for a live tick on claude@work.
        let pid = std::process::id();
        let identity = crate::process::identity(pid).unwrap();
        std::fs::write(
            state.join("locks/slot1.tick"),
            format!(
                "{pid} {} {} claude@work claude-opus-5-5 work\n",
                identity.start,
                crate::process::boot().unwrap()
            ),
        )
        .unwrap();
        let error = remove(&env, &state_known(), "claude@work", true, false).unwrap_err();
        assert_eq!(
            error,
            format!("claude@work runs 1 live tick(s), pid {pid}: remove it once they end")
        );
        assert!(work.is_dir());
        assert_eq!(
            remove(&env, &state_known(), "claude@home", true, false),
            Ok(true)
        );
        std::fs::remove_file(state.join("locks/slot1.tick")).unwrap();
        let kept = state.join("accounts");
        std::fs::create_dir_all(&kept).unwrap();
        for file in [
            "claude@work.json",
            "claude@work.signed_out",
            "claude@work2.json",
        ] {
            std::fs::write(kept.join(file), "{}").unwrap();
        }
        assert_eq!(
            remove(&env, &state_known(), "claude@work", true, false),
            Ok(true)
        );
        let mut left: Vec<String> = std::fs::read_dir(&kept)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["claude@work2.json", "lock"],
            "the account's kept check and marks go with it, another's stay"
        );
        assert!(!work.exists());
        let trashed = if cfg!(target_os = "macos") {
            home.join(".Trash/claude-work")
        } else {
            home.join(".local/share/Trash/files/claude-work")
        };
        assert!(trashed.join("kept").is_dir(), "{}", trashed.display());
        assert!(
            !trashed.join("signed-in").exists(),
            "the account was signed out before it moved"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("seen")).unwrap(),
            format!(
                "{} auth logout\n{} auth logout\n",
                agents.join("claude/claude-home").display(),
                work.display()
            )
        );
        let third = agents.join("claude/claude-third");
        std::fs::create_dir_all(&third).unwrap();
        std::fs::write(root.join("refuse"), "").unwrap();
        let error = remove(&env, &state_known(), "claude@third", true, false).unwrap_err();
        assert!(
            error.starts_with("signing out claude@third failed"),
            "{error}"
        );
        assert!(error.contains("--keep-signed-in"), "{error}");
        assert!(third.is_dir(), "a failed sign-out moves nothing");
        assert_eq!(
            remove(&env, &state_known(), "claude@third", true, true),
            Ok(true)
        );
        assert!(!third.exists());
        assert_eq!(
            std::fs::read_to_string(root.join("seen"))
                .unwrap()
                .lines()
                .count(),
            3,
            "--keep-signed-in signs nothing out"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remove_checks_the_folder_again_just_before_the_move() {
        let root = scratch("swap");
        let state = root.join("state");
        let agents = root.join("agents");
        let work = agents.join("claude/claude-work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        // A sign-out that leaves a symlink where the folder was.
        let claude = root.join("claude");
        accounts::tests::write_executable(
            &claude,
            "#!/bin/sh\nmv \"$CLAUDE_CONFIG_DIR\" \"$CLAUDE_CONFIG_DIR.real\"\nln -s \"$CLAUDE_CONFIG_DIR.real\" \"$CLAUDE_CONFIG_DIR\"\n",
        );
        let env = env_of(&[
            ("HOME", root.to_str().unwrap()),
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
        ]);
        let error = remove(&env, &state_known(), "claude@work", true, false).unwrap_err();
        assert!(error.contains("claude-work is a symlink"), "{error}");
        assert!(
            std::fs::symlink_metadata(&work)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn login_narrows_a_folder_made_by_hand_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("narrow");
        let agents = root.join("agents");
        let work = agents.join("codex/codex-work");
        std::fs::create_dir_all(&work).unwrap();
        let codex = fake_cli(&root, "codex");
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_codex", codex.to_str().unwrap()),
            ("HARNESS_STATE", root.join("state").to_str().unwrap()),
        ]);
        for open in [0o775, 0o757] {
            std::fs::set_permissions(&work, std::fs::Permissions::from_mode(open)).unwrap();
            let error = login(&env, "codex@work").unwrap_err();
            assert!(error.contains("by hand, or remove it"), "{open:o}: {error}");
            assert_eq!(mode_of(&work), open, "a writable folder is left as it is");
        }
        assert!(!root.join("seen").exists(), "and nothing signed in to it");
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(login(&env, "codex@work"), Ok(true));
        assert_eq!(mode_of(&work), 0o700);
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o500)).unwrap();
        narrow(&work).unwrap();
        assert_eq!(mode_of(&work), 0o500, "only bits are removed, none added");
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_sign_in_is_kept_in_every_projects_state() {
        let root = scratch("projects");
        let agents = root.join("agents");
        let projects = root.join("projects");
        std::fs::create_dir_all(agents.join("claude/claude-work")).unwrap();
        for project in ["api", "web"] {
            std::fs::create_dir_all(projects.join(project).join("state")).unwrap();
            std::fs::write(projects.join(project).join("harness.env"), "").unwrap();
        }
        let claude = fake_cli(&root, "claude");
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_HOME", root.to_str().unwrap()),
            ("HARNESS_PROJECTS_DIR", projects.to_str().unwrap()),
            (
                "HARNESS_STATE",
                projects.join("api/state").to_str().unwrap(),
            ),
        ]);
        assert_eq!(login(&env, "claude@work"), Ok(true));
        for project in ["api", "web"] {
            let kept = accounts::cached(&projects.join(project).join("state"), "claude@work");
            assert_eq!(
                kept.map(|kept| kept.state),
                Some(SignState::SignedIn),
                "{project}"
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_projects_folder_alone_tells_remove_where_every_tick_is() {
        let root = scratch("projects-remove");
        let agents = root.join("agents");
        let projects = root.join("projects");
        std::fs::create_dir_all(agents.join("claude/claude-work")).unwrap();
        for project in ["api", "web"] {
            std::fs::create_dir_all(projects.join(project).join("state/locks")).unwrap();
            std::fs::write(projects.join(project).join("harness.env"), "").unwrap();
        }
        std::fs::write(projects.join("host.env"), "").unwrap();
        let claude = fake_cli(&root, "claude");
        let env = env_of(&[
            ("HOME", root.to_str().unwrap()),
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_HOME", root.join("checkout").to_str().unwrap()),
            ("HARNESS_PROJECTS_DIR", projects.to_str().unwrap()),
        ]);
        let origin = Origin {
            harness_env: None,
            state_in_env: false,
            projects: Some(projects.display().to_string()),
        };
        // This test's own process stands for a live tick of the second project on claude@work.
        let pid = std::process::id();
        let identity = crate::process::identity(pid).unwrap();
        let slot = projects.join("web/state/locks/slot1.tick");
        std::fs::write(
            &slot,
            format!(
                "{pid} {} {} claude@work claude-opus-5-5 work\n",
                identity.start,
                crate::process::boot().unwrap()
            ),
        )
        .unwrap();
        let error = remove(&env, &origin, "claude@work", true, false).unwrap_err();
        assert!(error.contains(&format!("pid {pid}")), "{error}");
        std::fs::remove_file(&slot).unwrap();
        assert_eq!(remove(&env, &origin, "claude@work", true, false), Ok(true));
        assert!(!agents.join("claude/claude-work").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Where `remove` puts the folder `name` in a test whose HOME is `home`: freedesktop.org's
    /// Trash keeps its entries under `files`.
    fn trashed(home: &Path, name: &str) -> PathBuf {
        let trash = trash_of(home);
        if cfg!(target_os = "macos") {
            trash.join(name)
        } else {
            trash.join("files").join(name)
        }
    }

    /// The Trash `remove` would use in a test whose HOME is `home`.
    fn trash_of(home: &Path) -> PathBuf {
        let env = env_of(&[("HOME", home.to_str().unwrap())]);
        match crate::trash::Trash::of_host(&env).unwrap() {
            crate::trash::Trash::Mac(dir) | crate::trash::Trash::FreeDesktop(dir) => dir,
            crate::trash::Trash::RecycleBin => unreachable!("Unix has no Recycle Bin"),
        }
    }

    #[test]
    fn a_trash_that_would_refuse_the_move_is_found_before_the_sign_out() {
        let root = scratch("trash-first");
        let agents = root.join("agents");
        let state = root.join("state");
        let work = agents.join("claude/claude-work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("signed-in"), "").unwrap();
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let trash = trash_of(&root);
        std::fs::create_dir_all(trash.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &trash).unwrap();
        let claude = fake_cli(&root, "claude");
        let env = env_of(&[
            ("HOME", root.to_str().unwrap()),
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
        ]);
        let error = remove(&env, &state_known(), "claude@work", true, false).unwrap_err();
        assert!(error.contains("is a symlink"), "{error}");
        assert!(work.join("signed-in").exists(), "nothing was signed out");
        assert!(!root.join("seen").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_move_that_fails_after_the_sign_out_drops_the_kept_checks() {
        let root = scratch("trash-after");
        let agents = root.join("agents");
        let state = root.join("state");
        std::fs::create_dir_all(agents.join("claude/claude-work")).unwrap();
        std::fs::create_dir_all(state.join("accounts")).unwrap();
        std::fs::write(state.join("accounts/claude@work.json"), "{}").unwrap();
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let trash = trash_of(&root);
        // A sign-out during which the Trash is swapped for a symlink.
        let claude = root.join("claude");
        accounts::tests::write_executable(
            &claude,
            &format!(
                "#!/bin/sh\nrm -rf '{0}' && ln -s '{1}' '{0}'\n",
                trash.display(),
                elsewhere.display()
            ),
        );
        let env = env_of(&[
            ("HOME", root.to_str().unwrap()),
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
        ]);
        let error = remove(&env, &state_known(), "claude@work", true, false).unwrap_err();
        assert!(
            error.ends_with("claude@work is signed out but was not moved"),
            "{error}"
        );
        assert!(agents.join("claude/claude-work").is_dir());
        assert!(!state.join("accounts/claude@work.json").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_tick_that_starts_during_the_sign_out_stops_the_move() {
        let root = scratch("late-tick");
        let agents = root.join("agents");
        let state = root.join("state");
        let work = agents.join("claude/claude-work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(state.join("locks")).unwrap();
        // This test's own process stands for a tick the sign-out sees start on claude@work.
        let pid = std::process::id();
        let identity = crate::process::identity(pid).unwrap();
        let record = root.join("slot1.tick");
        std::fs::write(
            &record,
            format!(
                "{pid} {} {} claude@work claude-opus-5-5 work\n",
                identity.start,
                crate::process::boot().unwrap()
            ),
        )
        .unwrap();
        let claude = root.join("claude");
        accounts::tests::write_executable(
            &claude,
            &format!(
                "#!/bin/sh\ncp '{}' '{}'\n",
                record.display(),
                state.join("locks/slot1.tick").display()
            ),
        );
        let env = env_of(&[
            ("HOME", root.to_str().unwrap()),
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
        ]);
        let error = remove(&env, &state_known(), "claude@work", true, false).unwrap_err();
        assert_eq!(
            error,
            format!(
                "claude@work runs 1 live tick(s), pid {pid}: remove it once they end; claude@work \
is signed out but was not moved"
            )
        );
        assert!(work.is_dir());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_state_folder_whose_lock_cannot_be_taken_is_skipped_at_once() {
        let root = scratch("skip");
        let missing = root.join("missing");
        let mut ran = false;
        locked(&missing, |_| ran = true);
        assert!(
            !ran && !missing.exists(),
            "a missing state folder is not made"
        );
        let state = root.join("state");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, state.join("accounts")).unwrap();
        let started = std::time::Instant::now();
        locked(&state, |_| ran = true);
        assert!(!ran);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "no wait on a lock that cannot be taken"
        );
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_keychain_service_hashes_the_folder_path() {
        assert_eq!(
            keychain_service(Path::new("/home/dev-a/.khemoo/agents/claude/claude-work")),
            "Claude Code-credentials-defb4768"
        );
    }

    #[test]
    fn a_tick_on_an_account_reads_busy_naming_its_slot() {
        let root = scratch("busy");
        let state = root.join("state");
        std::fs::create_dir_all(state.join("locks")).unwrap();
        // This test's own process stands for a live tick on claude@work.
        let pid = std::process::id();
        let identity = crate::process::identity(pid).unwrap();
        std::fs::write(
            state.join("locks/slot3.tick"),
            format!(
                "{pid} {} {} claude@work claude-opus-5-5 work\n",
                identity.start,
                crate::process::boot().unwrap()
            ),
        )
        .unwrap();
        let env = env_of(&[("HARNESS_STATE", state.to_str().unwrap())]);
        let now = crate::supervisor::epoch_of("2026-12-01T00:00:00Z").unwrap();
        let work = seat(
            "claude",
            "work",
            Some(signed(
                SignState::SignedIn,
                "claude.ai",
                Some("2026-12-31T00:00:00Z"),
                None,
            )),
        );
        let rated = rated(&env, vec![work], now).unwrap();
        assert!(
            line(&rated[0].0, &rated[0].1, now)
                .starts_with("claude@work: busy (slot 3); signed in"),
            "{rated:?}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_terminal_list_shows_each_claude_email_live_and_warns_of_one_shared() {
        let root = scratch("email");
        let agents = root.join("agents");
        let state = root.join("state");
        for dir in [
            "claude/claude-work",
            "claude/claude-home",
            "claude/claude-solo",
            "codex/codex-work",
        ] {
            std::fs::create_dir_all(agents.join(dir)).unwrap();
        }
        std::fs::create_dir_all(&state).unwrap();
        let claude = root.join("claude");
        accounts::tests::write_executable(
            &claude,
            r#"#!/bin/sh
case "$CLAUDE_CONFIG_DIR" in
    */claude-solo) email=solo@example.com ;;
    *) email=Shared@Example.com ;;
esac
echo "{\"loggedIn\": true, \"authMethod\": \"claude.ai\", \"email\": \"$email\"}"
"#,
        );
        let codex = root.join("codex");
        accounts::tests::write_executable(
            &codex,
            "#!/bin/sh\necho 'Logged in using ChatGPT' >&2\n",
        );
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("AGENT_BIN_codex", codex.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
        ]);
        let now = now_s();
        let usages = accounts::listed(&env, now, true).unwrap();
        let rated = rated(&env, usages, now).unwrap();
        let lines = terminal(&rated, now, &|usage| live_email(&env, usage), true, &[]);
        let starts: Vec<&str> = lines
            .iter()
            .map(|line| line.split(": ").next().unwrap_or_default())
            .collect();
        assert_eq!(
            starts,
            [
                "claude@home (Shared@Example.com)",
                "claude@solo (solo@example.com)",
                "claude@work (Shared@Example.com)",
                "codex@work",
                "warning",
            ]
        );
        assert_eq!(
            lines[4],
            "warning: claude@home and claude@work are signed in to the same email, so their ticks \
share one account's usage limits"
        );
        let json = document(&rated, &[]).to_string();
        assert!(!json.to_ascii_lowercase().contains("example.com"), "{json}");
        for entry in std::fs::read_dir(state.join("accounts")).unwrap() {
            let kept = std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
            assert!(!kept.to_ascii_lowercase().contains("example.com"), "{kept}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn agys_first_account_is_named_by_an_empty_folder_and_unnamed_by_its_removal() {
        let root = scratch("agy");
        let home = root.join("home");
        let agents = root.join("agents");
        let agy_bin = root.join("agy");
        accounts::tests::write_executable(
            &agy_bin,
            &format!("#!/bin/sh\necho ran >> '{}'\n", root.join("ran").display()),
        );
        let env = env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_agy", agy_bin.to_str().unwrap()),
        ]);
        assert_eq!(
            agy(&env, 1_000).unwrap()[0].key(),
            "agy@default",
            "unnamed, it is agy@default"
        );
        assert_eq!(add(&env, &state_known(), "agy", "studio"), Ok(true));
        let marker = agents.join("agy/agy-studio");
        assert_eq!(mode_of(&marker), 0o700);
        assert_eq!(
            std::fs::read_dir(&marker).unwrap().count(),
            0,
            "it holds nothing"
        );
        assert!(!root.join("ran").exists(), "naming it signs nothing in");
        assert_eq!(agy(&env, 1_000).unwrap()[0].key(), "agy@studio");
        let error = login(&env, "agy@default").unwrap_err();
        assert!(error.contains("listed as agy@studio"), "{error}");
        assert_eq!(login(&env, "agy@studio"), Ok(true));
        assert!(root.join("ran").exists(), "login starts agy");
        let error = remove(&env, &state_known(), "agy@other", true, false).unwrap_err();
        assert!(error.contains("listed as agy@studio"), "{error}");
        assert_eq!(
            remove(&env, &state_known(), "agy@studio", true, false),
            Ok(true)
        );
        assert!(!marker.exists());
        assert!(trashed(&home, "agy-studio").is_dir(), "moved, not deleted");
        assert_eq!(agy(&env, 1_000).unwrap()[0].key(), "agy@default");
        let error = remove(&env, &state_known(), "agy@default", true, false).unwrap_err();
        assert!(error.contains("no folder to remove"), "{error}");
        assert!(
            add(&env, &state_known(), "agy", "Bad")
                .unwrap_err()
                .contains("is not 1 to 32")
        );
        let error = add(&env, &state_known(), "agy", "default").unwrap_err();
        assert!(error.contains("name it otherwise"), "{error}");
        assert!(!agents.join("agy/agy-default").exists());
        std::fs::set_permissions(
            agents.join("agy"),
            std::os::unix::fs::PermissionsExt::from_mode(0o777),
        )
        .unwrap();
        let error = add(&env, &state_known(), "agy", "studio").unwrap_err();
        assert!(error.contains("writable by its group"), "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_credentials_file_the_sign_out_leaves_goes_to_the_trash_with_the_folder() {
        let root = scratch("left-file");
        let home = root.join("home");
        let state = root.join("state");
        let agents = root.join("agents");
        let work = agents.join("claude/claude-work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(work.join(".credentials.json"), "{}").unwrap();
        // A sign-out that succeeds but leaves the file behind.
        let claude = root.join("claude");
        accounts::tests::write_executable(&claude, "#!/bin/sh\nexit 0\n");
        let env = env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
        ]);
        let left = work.join(".credentials.json");
        assert!(std::fs::symlink_metadata(&left).is_ok());
        assert_eq!(
            remove(&env, &state_known(), "claude@work", true, false),
            Ok(true)
        );
        assert!(
            trashed(&home, "claude-work")
                .join(".credentials.json")
                .exists(),
            "the file goes with the folder"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}

// The list's order, lines and JSON, and agy's naming, which need no fake CLI or Unix permission:
// they run on every OS.
#[cfg(test)]
mod logic_tests {
    use super::*;

    /// Settings naming a state folder that does not exist, so no test reads a real one.
    fn no_state() -> impl Fn(&str) -> Option<String> {
        let state = std::env::temp_dir()
            .join(format!("khemoo-no-state-{}", std::process::id()))
            .display()
            .to_string();
        move |key: &str| (key == "HARNESS_STATE").then(|| state.clone())
    }

    /// An account seat as `accounts::usages` gives it, with its last check.
    pub(super) fn seat(agent: &str, name: &str, sign_in: Option<SignIn>) -> AgentUsage {
        AgentUsage {
            agent: agent.to_owned(),
            account: Some(name.to_owned()),
            sign_in,
            source: "none".to_owned(),
            reading: usage::Freshness::Unmetered,
            taken_ms: None,
            windows: Vec::new(),
            cap: 1,
            running: 0,
            share: None,
            seat_cap: None,
        }
    }

    pub(super) fn signed(
        state: SignState,
        method: &str,
        expires_at: Option<&str>,
        plan: Option<&str>,
    ) -> SignIn {
        SignIn {
            state,
            method: Some(method.to_owned()),
            expires_at: expires_at.map(str::to_owned),
            plan: plan.map(str::to_owned),
            checked_at: crate::supervisor::epoch_of("2026-11-30T22:15:00Z").unwrap(),
            reason: None,
        }
    }

    #[test]
    fn the_list_shows_each_state_worst_first_with_its_end_or_last_check() {
        let now = crate::supervisor::epoch_of("2026-12-01T00:00:00Z").unwrap();
        let env = no_state();
        let usages = vec![
            seat(
                "claude",
                "fresh",
                Some(signed(
                    SignState::SignedIn,
                    "claude.ai",
                    Some("2026-12-31T00:00:00Z"),
                    Some("max_20x"),
                )),
            ),
            seat(
                "codex",
                "home",
                Some(signed(SignState::SignedIn, "chatgpt", None, None)),
            ),
            seat(
                "claude",
                "soon",
                Some(signed(
                    SignState::SignedIn,
                    "claude.ai",
                    Some("2026-12-04T12:00:00Z"),
                    Some("max"),
                )),
            ),
            seat("claude", "new", None),
            seat(
                "claude",
                "old",
                Some(signed(
                    SignState::SignedIn,
                    "claude.ai",
                    Some("2026-11-28T00:00:00Z"),
                    None,
                )),
            ),
            seat(
                "codex",
                "gone",
                Some(signed(SignState::SignedOut, "chatgpt", None, None)),
            ),
        ];
        let rated = rated(&env, usages, now).unwrap();
        let lines: Vec<String> = rated
            .iter()
            .map(|(usage, status)| line(usage, status, now))
            .collect();
        assert_eq!(
            lines,
            [
                "codex@gone: signed-out; signed out; sign in again: khemoo accounts login codex@gone; cap 1",
                "claude@old: ended; signed in (claude.ai), ended 2026-11-28; sign in again: khemoo accounts login claude@old; cap 1",
                "claude@soon: ending; signed in (claude.ai), ends 2026-12-04 (in 3 days), plan max; sign in again: khemoo accounts login claude@soon; cap 1",
                "claude@fresh: ready; signed in (claude.ai), ends 2026-12-31 (in 30 days), plan max_20x; cap 1",
                "codex@home: ready; signed in (chatgpt), end not reported, last confirmed 2026-11-30T22:15:00Z; cap 1",
                "claude@new: unknown; sign-in not checked yet; cap 1",
            ]
        );
        let doc = document(&rated, &[]);
        let fields: Vec<(Value, Value, Value)> = doc["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|account| {
                (
                    account["state"].clone(),
                    account["days_left"].clone(),
                    account["plan"].clone(),
                )
            })
            .collect();
        assert_eq!(
            fields,
            [
                (Value::from("signed-out"), Value::Null, Value::Null),
                (Value::from("ended"), Value::from(-3), Value::Null),
                (Value::from("ending"), Value::from(3), Value::from("max")),
                (
                    Value::from("ready"),
                    Value::from(30),
                    Value::from("max_20x")
                ),
                (Value::from("ready"), Value::Null, Value::Null),
                (Value::from("unknown"), Value::Null, Value::Null),
            ]
        );
    }

    #[test]
    fn the_terminal_shows_each_email_given_and_warns_of_one_two_accounts_share() {
        let now = crate::supervisor::epoch_of("2026-12-01T00:00:00Z").unwrap();
        let env = no_state();
        let usages = vec![
            seat("claude", "home", None),
            seat("claude", "solo", None),
            seat("claude", "work", None),
            seat("codex", "work", None),
        ];
        let rated = rated(&env, usages, now).unwrap();
        let email_of = |usage: &AgentUsage| match usage.key().as_str() {
            "claude@solo" => Some("solo@example.com".to_owned()),
            "claude@home" | "claude@work" => Some("Shared@Example.com".to_owned()),
            _ => None,
        };
        let lines = terminal(&rated, now, &email_of, true, &[]);
        let starts: Vec<&str> = lines
            .iter()
            .map(|line| line.split(": ").next().unwrap_or_default())
            .collect();
        assert_eq!(
            starts,
            [
                "claude@home (Shared@Example.com)",
                "claude@solo (solo@example.com)",
                "claude@work (Shared@Example.com)",
                "codex@work",
                "warning",
            ]
        );
        assert!(lines[4].starts_with("warning: claude@home and claude@work are signed in"));
        let piped = terminal(&rated, now, &email_of, false, &[]);
        assert!(
            piped.iter().all(|line| !line.contains("xample.com")),
            "{piped:?}"
        );
        assert_eq!(piped[4], lines[4], "the warning names no email, and stays");
        let json = document(&rated, &[]).to_string();
        assert!(!json.to_ascii_lowercase().contains("example.com"), "{json}");
    }

    #[test]
    fn only_the_owner_at_a_terminal_moves_a_sign_in() {
        assert_eq!(terminal_rule("use", None, true), Ok(()));
        assert!(
            terminal_rule("use", None, false)
                .unwrap_err()
                .contains("refused without one")
        );
        for name in [
            "CLAUDECODE",
            "HARNESS_TICK",
            "HARNESS_SUPERVISOR",
            "FLEET_SESSION",
        ] {
            let error = terminal_rule("use", Some(name), true).unwrap_err();
            assert!(error.contains(&format!("{name} is set")), "{error}");
        }
    }

    #[test]
    fn status_and_mcp_parse() {
        let parsed = |words: &[&str]| Cli::try_parse_from(words).map(|cli| cli.command);
        assert!(matches!(
            parsed(&["khemoo", "status"]),
            Ok(Command::Status {
                json: false,
                why: false
            })
        ));
        assert!(matches!(
            parsed(&["khemoo", "status", "--json", "--why"]),
            Ok(Command::Status {
                json: true,
                why: true
            })
        ));
        assert!(matches!(parsed(&["khemoo", "mcp"]), Ok(Command::Mcp)));
        for bad in [
            &["khemoo", "mcp", "--json"][..],
            &["khemoo", "mcp", "/etc/passwd"],
            &["khemoo", "status", "claude@work"],
        ] {
            assert!(parsed(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn agys_one_account_parses_and_lists_by_its_name() {
        assert_eq!(
            target("agy@studio").unwrap(),
            Target::Agy("studio".to_owned())
        );
        assert!(target("agy@Studio").unwrap_err().contains("is not 1 to 32"));
        let env = no_state();
        let error = add(
            &env,
            &Origin {
                harness_env: None,
                state_in_env: true,
                projects: None,
            },
            "agy",
            "default",
        )
        .unwrap_err();
        assert!(error.contains("name it otherwise"), "{error}");
        let now = 1_000;
        let agy = AgentUsage {
            agent: "agy".to_owned(),
            ..seat(
                "agy",
                "studio",
                Some(signed(SignState::Unknown, "-", None, None)),
            )
        };
        let rated = rated(&env, vec![agy], now).unwrap();
        assert!(line(&rated[0].0, &rated[0].1, now).starts_with("agy@studio: unknown; "));
        assert_eq!(document(&rated, &[])["accounts"][0]["account"], "studio");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::path::PathBuf;

    use windows_permissions::constants::{SeObjectType, SecurityInformation};
    use windows_permissions::wrappers::{GetNamedSecurityInfo, SetNamedSecurityInfo};
    use windows_permissions::{LocalBox, SecurityDescriptor};

    use super::*;

    /// An accounts root in the temporary folder, whose profile entries let no one else write, and
    /// `claude@work`'s folder in it, given `extra` besides this user's full control.
    fn account(name: &str, extra: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("khemoo-win-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("claude/claude-work");
        std::fs::create_dir_all(&dir).unwrap();
        set_dacl(&dir, "OICI", extra);
        (root, dir)
    }

    /// Gives `path` a protected DACL of this user's full control and `extra`.
    fn set_dacl(path: &Path, inherit: &str, extra: &str) {
        let me = fleet_win::identity::me().unwrap();
        let sd: LocalBox<SecurityDescriptor> = format!("D:P(A;{inherit};FA;;;{me}){extra}")
            .parse()
            .unwrap();
        SetNamedSecurityInfo(
            path.as_os_str(),
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
            None,
            None,
            sd.dacl(),
            None,
        )
        .unwrap();
    }

    fn dacl(path: &Path) -> String {
        GetNamedSecurityInfo(
            path.as_os_str(),
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Dacl,
        )
        .unwrap()
        .as_sddl()
        .unwrap()
        .to_string_lossy()
        .into_owned()
    }

    fn resolve(root: &Path) -> Result<Account, String> {
        let root = root.display().to_string();
        let env = move |key: &str| (key == "AGENT_ACCOUNTS_DIR").then(|| root.clone());
        Account::resolve(&env, "claude", "work")
    }

    #[test]
    fn a_folder_everyone_may_read_is_refused_until_login_narrows_it() {
        let (root, dir) = account("read", "(A;OICI;0x1200a9;;;WD)");
        let refused = resolve(&root).unwrap_err();
        assert!(
            refused.contains("khemoo accounts login claude@work"),
            "{refused}"
        );
        narrow(&dir).unwrap();
        let narrowed = dacl(&dir);
        assert!(!narrowed.contains(";WD)"), "{narrowed}");
        assert_eq!(resolve(&root).unwrap().dir, dir);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_readable_folder_that_holds_files_is_not_narrowed() {
        let (root, dir) = account("full", "(A;OICI;0x1200a9;;;WD)");
        std::fs::write(dir.join("settings.json"), "{}").unwrap();
        let before = dacl(&dir);
        let refused = narrow(&dir).unwrap_err();
        assert!(refused.contains("holds files already"), "{refused}");
        assert_eq!(dacl(&dir), before);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_sign_in_file_others_may_read_is_refused_in_a_private_folder() {
        let (root, dir) = account("token", "");
        let token = dir.join(".credentials.json");
        std::fs::write(&token, "{}").unwrap();
        assert_eq!(resolve(&root).unwrap().dir, dir);
        set_dacl(&token, "", "(A;;FR;;;WD)");
        let refused = resolve(&root).unwrap_err();
        assert!(
            refused.contains(".credentials.json lets S-1-1-0 read it"),
            "{refused}"
        );
        assert!(refused.contains("/reset"), "{refused}");
        set_dacl(&token, "", "");
        assert_eq!(resolve(&root).unwrap().dir, dir);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_everyone_may_write_to_stays_refused_and_unchanged() {
        let (root, dir) = account("write", "(A;OICI;0x1301bf;;;WD)");
        assert!(resolve(&root).is_err());
        let before = dacl(&dir);
        let refused = narrow(&dir).unwrap_err();
        assert!(refused.contains("write to it"), "{refused}");
        assert_eq!(dacl(&dir), before);
        assert!(resolve(&root).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn add_makes_each_missing_parent_private_too() {
        let (root, _) = account("parents", "");
        let made = root.join("codex/codex-work");
        make_private_dir(&made, true).unwrap();
        for dir in [root.join("codex"), made] {
            assert_eq!(crate::os::check(&dir, true), Ok(()), "{}", dir.display());
        }
        make_private_dir(&root.join("codex"), true).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_add_makes_is_private_at_once() {
        let (root, dir) = account("add", "");
        std::fs::remove_dir(&dir).unwrap();
        make_private_dir(&dir, false).unwrap();
        assert_eq!(resolve(&root).unwrap().dir, dir);
        assert_eq!(crate::os::check(&dir, true), Ok(()));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
