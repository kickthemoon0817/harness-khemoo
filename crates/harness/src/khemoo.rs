//! `khemoo`, the owner's command line, apart from the `harness` the ticks run. `khemoo accounts`
//! enrolls and manages the coding-agent accounts of [`crate::accounts`]: it lists them, makes an
//! account's folder and runs the agent's own sign-in in it. A credential is never copied, read or
//! printed: the agent's CLI signs in to the folder it is pointed at.

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde_json::Value;

use crate::accounts::{self, SignIn, SignState};
use crate::supervisor::now_s;
use crate::usage::{self, AgentUsage, Lookup};

const ACCOUNTS_HELP: &str = "\
An account is a folder an agent's CLI is pointed at: <root>/claude/claude-<name> as
CLAUDE_CONFIG_DIR, <root>/codex/codex-<name> as CODEX_HOME. The root is AGENT_ACCOUNTS_DIR, else
$HOME/.khemoo/agents. agy keeps its one sign-in in the OS keychain, so it has one account,
agy@default, and no folder.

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
#[command(after_help = ACCOUNTS_HELP)]
struct AccountsArgs {
    /// Print a JSON document instead of lines.
    #[arg(long)]
    json: bool,
}

pub fn run() -> ExitCode {
    let cli = Cli::parse();
    let env = settings();
    let result = match cli.command {
        Command::Accounts(args) => list(&env, args.json),
    };
    result.unwrap_or_else(|message| {
        eprintln!("khemoo accounts: {message}");
        ExitCode::FAILURE
    })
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

fn list(env: Lookup, json: bool) -> Result<ExitCode, String> {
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
    Ok(ExitCode::SUCCESS)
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
    fn the_list_parses_with_or_without_json() {
        let args = |words: &[&str]| {
            Cli::try_parse_from(words).map(|cli| match cli.command {
                Command::Accounts(args) => args.json,
            })
        };
        assert!(!args(&["khemoo", "accounts"]).unwrap());
        assert!(args(&["khemoo", "accounts", "--json"]).unwrap());
        assert!(args(&["khemoo"]).is_err());
        assert!(args(&["khemoo", "accounts", "--bogus"]).is_err());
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
