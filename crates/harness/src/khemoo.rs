//! `khemoo`, the owner's command line, apart from the `harness` the ticks run. `khemoo accounts`
//! enrolls and manages the coding-agent accounts of [`crate::accounts`]: it lists them, makes an
//! account's folder and runs the agent's own sign-in in it. A credential is never copied, read or
//! printed: the agent's CLI signs in to the folder it is pointed at.

use std::path::Path;
use std::process::{Command as Process, ExitCode, ExitStatus};

use clap::{Parser, Subcommand};
use serde_json::Value;

use crate::accounts::{self, Account, SignIn, SignState};
use crate::supervisor::now_s;
use crate::usage::{self, AgentUsage, Lookup};

const ACCOUNTS_HELP: &str = "\
An account is a folder an agent's CLI is pointed at: <root>/claude/claude-<name> as
CLAUDE_CONFIG_DIR, <root>/codex/codex-<name> as CODEX_HOME. The root is AGENT_ACCOUNTS_DIR, else
$HOME/.khemoo/agents. agy keeps its one sign-in in the OS keychain, so it has one account,
agy@default, and no folder.

A sign-in runs the agent's own CLI in this terminal (claude auth login, codex login, or agy itself)
with the account's variable set and every credential variable docs/INSTANCE.md lists unset, so the
default account never signs in in its place. Nothing here copies, reads or prints a credential.

With no subcommand, lists every account, agent@name: whether it is signed in and how, when the
sign-in ends where the CLI says, and its usage reading. A sign-in checked more than five minutes
ago is checked again first; agy's reads unknown. The harness's settings (AGENT_ACCOUNTS_DIR,
AGENT_BIN_<agent>, HARNESS_STATE and the USAGE_* keys of docs/INSTANCE.md) are read as its ticks
read them: harness.env's where it sets one, else the environment's.";

#[derive(Parser)]
#[command(
    name = "khemoo",
    version,
    about = "The owner's tools for the harness: enroll and manage coding-agent accounts"
)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List the Claude Code, Codex and agy accounts, or add, sign in or remove one.
    Accounts(AccountsArgs),
}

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
        /// claude or codex.
        agent: String,
        /// 1 to 32 of a-z, 0-9 and -, not starting with -.
        name: String,
    },
    /// Sign an account in again with the agent's own CLI: agent@name, or agy@default.
    Login {
        /// agent@name, such as claude@work.
        account: String,
    },
}

pub fn run() -> ExitCode {
    let cli = Cli::parse();
    let env = settings();
    let Command::Accounts(args) = cli.command;
    let result = match &args.command {
        None => list(&env, args.json),
        Some(AccountsCommand::Add { agent, name }) => add(&env, agent, name),
        Some(AccountsCommand::Login { account }) => login(&env, account),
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

/// The settings as the harness's ticks read them, harness.env's over the environment's where the
/// file sets one, with the accounts' root defaulting under the home folder: khemoo runs in the
/// owner's shell, which has not sourced harness.env.
fn settings() -> impl Fn(&str) -> Option<String> {
    let config = crate::config::Config::load(|key| {
        key.starts_with("USAGE_")
            || key.starts_with("SEAT_")
            || key.starts_with("AGENT_BIN_")
            || matches!(
                key,
                "AGENT_ACCOUNTS_DIR" | "HARNESS_STATE" | "MAX_SLOTS" | "TICK_WIDTH"
            )
    })
    .ok();
    move |key: &str| {
        let value = match &config {
            Some(config) => config.get(key),
            None => crate::config::env_nonempty(key),
        };
        value.or_else(|| default_of(key, crate::config::env_nonempty("HOME")))
    }
}

fn default_of(key: &str, home: Option<String>) -> Option<String> {
    (key == "AGENT_ACCOUNTS_DIR")
        .then(|| home.map(|home| format!("{}/.khemoo/agents", home.trim_end_matches('/'))))
        .flatten()
}

/// agy's one account, whose sign-in lives in the OS keychain where nothing here can ask for it.
fn agy(env: Lookup, now: u64) -> Result<AgentUsage, String> {
    let settings = usage::Settings::from_env(env)?;
    let mut agy = usage::agent_usage(env, &settings, "agy", None, false)?;
    agy.account = Some("default".to_owned());
    agy.sign_in = Some(SignIn {
        state: SignState::Unknown,
        method: None,
        expires_at: None,
        checked_at: now,
        reason: Some("agy keeps it in the OS keychain".to_owned()),
    });
    Ok(agy)
}

fn document(usages: &[AgentUsage]) -> Value {
    serde_json::json!({ "accounts": usages })
}

fn list(env: Lookup, json: bool) -> Result<bool, String> {
    let now = now_s();
    let mut usages = accounts::listed(env, now)?;
    if usages.is_empty() && !json {
        println!(
            "no claude or codex account under {}: khemoo accounts add <agent> <name> makes one",
            env("AGENT_ACCOUNTS_DIR").unwrap_or_default()
        );
    }
    usages.push(agy(env, now)?);
    if json {
        println!("{}", document(&usages));
    } else {
        for usage in &usages {
            println!("{}", accounts::line(usage, now));
        }
    }
    Ok(true)
}

/// What an `agent@name` argument names.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    Agy,
    Folder { agent: String, name: String },
}

const AGY_ONE: &str = "agy keeps its one sign-in in the OS keychain and cannot be pointed at a \
folder, so it has one account, agy@default";

fn target(text: &str) -> Result<Target, String> {
    if text == "agy@default" {
        return Ok(Target::Agy);
    }
    if text
        .split_once('@')
        .is_some_and(|(agent, _)| agent == "agy")
    {
        return Err(format!("'{text}': {AGY_ONE}"));
    }
    match usage::split_key(text)? {
        (agent, Some(name)) => Ok(Target::Folder { agent, name }),
        (_, None) => Err(format!(
            "'{text}' names no account: write agent@name, such as claude@work"
        )),
    }
}

/// Makes a directory owner-only (0700 on Unix), its missing parents too with `parents`.
fn make_private_dir(path: &Path, parents: bool) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(parents);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

const TERMS_NOTE: &str = "\
Before adding accounts: one third-party summary says both Anthropic and OpenAI allow several
accounts for separate purposes, but not to get around one workload's rate limits. Read each
provider's current terms first. Accounts for separate purposes (work, personal, a client) are the
safe use.";

fn add(env: Lookup, agent: &str, name: &str) -> Result<bool, String> {
    if agent == "agy" {
        return Err(format!(
            "{AGY_ONE}: khemoo accounts login agy@default signs it in"
        ));
    }
    let Target::Folder { agent, name } = target(&format!("{agent}@{name}"))? else {
        unreachable!("agy was refused above");
    };
    let root = accounts::root(env)?;
    let parent = root.join(&agent);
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
    sign_in(env, &account)
}

fn login(env: Lookup, text: &str) -> Result<bool, String> {
    match target(text)? {
        Target::Agy => sign_in_agy(env),
        Target::Folder { agent, name } => sign_in(env, &Account::resolve(env, &agent, &name)?),
    }
}

/// Runs an agent's CLI in this terminal. SIGINT and SIGQUIT from the terminal reach the CLI, whose
/// exec resets them, while this process outlives them to say what happened.
fn interactive(command: &mut Process) -> std::io::Result<ExitStatus> {
    #[cfg(unix)]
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

/// The account's sign-in asked of its CLI now, and kept where the harness keeps its checks, so
/// neither the list nor the launcher goes on showing the answer from before the sign-in.
fn check_now(env: Lookup, account: &Account) -> SignIn {
    let now = now_s();
    if let Some(state) = usage::state_dir(env)
        && let Some(lock) = accounts::lock(&state)
    {
        accounts::expire(&lock, &state, &account.key());
        accounts::refresh(
            &lock,
            env,
            &state,
            std::slice::from_ref(account),
            now,
            false,
        );
        if let Some(found) = accounts::cached(&state, &account.key()) {
            return found;
        }
    }
    accounts::probe(env, account, now)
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
        "{bin} exited ({status}); agy keeps its sign-in in the OS keychain, which khemoo cannot check"
    );
    Ok(status.success())
}

#[cfg(all(test, unix))]
mod tests {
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
                let Command::Accounts(args) = cli.command;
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
        for bad in [
            &["khemoo"][..],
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
        assert_eq!(target("agy@default").unwrap(), Target::Agy);
        assert_eq!(
            target("claude@client-2").unwrap(),
            Target::Folder {
                agent: "claude".to_owned(),
                name: "client-2".to_owned()
            }
        );
        for (bad, why) in [
            ("agy@work", "one account, agy@default"),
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
        let agents = root.join("home/.khemoo/agents");
        let claude = fake_cli(&root, "claude");
        let codex = fake_cli(&root, "codex");
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("AGENT_BIN_codex", codex.to_str().unwrap()),
            ("HARNESS_STATE", root.join("state").to_str().unwrap()),
        ]);
        assert_eq!(add(&env, "claude", "work"), Ok(true));
        assert_eq!(add(&env, "codex", "work"), Ok(true));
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
        let again = add(&env, "claude", "work").unwrap_err();
        assert!(again.contains("already exists"), "{again}");
        assert!(
            again.contains("khemoo accounts login claude@work"),
            "{again}"
        );
        std::fs::write(root.join("refuse"), "").unwrap();
        assert_eq!(add(&env, "claude", "home"), Ok(false));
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
    fn add_refuses_agy_a_bad_name_or_agent_and_an_open_root() {
        let root = scratch("refuse");
        let agents = root.join("agents");
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", "/nonexistent/claude"),
        ]);
        for (agent, name, why) in [
            ("agy", "default", "OS keychain"),
            ("aider", "work", "only claude and codex"),
            ("claude", "Work", "is not 1 to 32"),
            ("claude", "-a", "is not 1 to 32"),
            ("claude", &"x".repeat(33), "is not 1 to 32"),
        ] {
            let error = add(&env, agent, name).unwrap_err();
            assert!(error.contains(why), "{agent} {name}: {error}");
        }
        assert!(!agents.exists(), "a refused add makes nothing");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::set_permissions(&agents, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();
        let error = add(&env, "claude", "work").unwrap_err();
        assert!(
            error.contains("writable by its group or every user"),
            "{error}"
        );
        assert!(!agents.join("claude/claude-work").exists());
        std::fs::set_permissions(&agents, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let error = login(&env, "claude@absent").unwrap_err();
        assert!(error.contains("claude-absent"), "{error}");
        let error = add(&env_of(&[]), "claude", "work").unwrap_err();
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
        let mut usages = accounts::listed(&env, 1_000).unwrap();
        usages.push(agy(&env, 1_000).unwrap());
        let doc = document(&usages);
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
            for field in ["source", "reading", "windows", "cap"] {
                assert!(account.get(field).is_some(), "{field} in {account}");
            }
        }
        assert_eq!(
            listed[1]["sign_in"]["reason"],
            "agy keeps it in the OS keychain"
        );
        assert!(
            accounts::line(&usages[1], 1_000).starts_with(
                "agy@default: sign-in unknown (agy keeps it in the OS keychain); cap "
            )
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
