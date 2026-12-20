//! `khemoo accounts open`: the agent's interactive CLI on one account, in the owner's terminal, run
//! as a sign-in is, with the account's folder variable set and every credential variable unset.
//! It is recorded as a session on the account ([`crate::sessions`]), so the account reads busy
//! while it lasts. A tick may not start one: ticks run on the accounts the harness counts.

use std::process::{Command as Process, ExitCode};

use crate::accounts::{self, Account, SignState};
use crate::sessions::{self, Kind, Marker};
use crate::usage::{self, Lookup};

use super::Target;

/// What an `agent@name` argument starts on.
pub(super) struct Seat {
    /// As the owner wrote it: `claude@work`, or `agy@<name>` for agy's one sign-in.
    pub key: String,
    pub agent: String,
    /// The folder of a claude or codex account; none for agy, which keeps its sign-in in the OS
    /// keychain.
    pub account: Option<Account>,
}

impl Seat {
    /// What its ticks, cooldowns and sessions are counted under: agy's are its bare name's.
    pub fn busy_key(&self) -> String {
        match &self.account {
            Some(account) => account.key(),
            None => self.agent.clone(),
        }
    }
}

pub(super) fn seat(env: Lookup, text: &str) -> Result<Seat, String> {
    match super::target(text)? {
        Target::Agy(name) => {
            super::agy_is(env, &name)?;
            Ok(Seat {
                key: format!("agy@{name}"),
                agent: "agy".to_owned(),
                account: None,
            })
        }
        Target::Folder { agent, name } => {
            let account = Account::resolve(env, &agent, &name)?;
            Ok(Seat {
                key: account.key(),
                agent,
                account: Some(account),
            })
        }
    }
}

/// Refuses inside a tick: a tick that started an agent on another account would spend a seat the
/// harness does not count.
pub(super) fn outside_tick(what: &str, tick: Option<String>) -> Result<(), String> {
    match tick {
        Some(tick) if !tick.is_empty() => Err(format!(
            "{what} is refused inside a tick (HARNESS_TICK is set): a tick runs only on the \
account the harness gave it"
        )),
        _ => Ok(()),
    }
}

/// The tick this runs under, as the runner marks it.
pub(super) fn tick() -> Option<String> {
    std::env::var("HARNESS_TICK").ok()
}

/// The environment the agent runs with: this one less every credential variable, its folder
/// variable naming the account's. Claude Code marks the shells it runs with `CLAUDECODE` and may
/// refuse to start under one; the agent started here is a session of its own, on its own folder.
pub(super) fn child_env(seat: &Seat) -> Vec<(String, String)> {
    let inherited = std::env::vars().filter(|(name, _)| name != "CLAUDECODE");
    if let Some(account) = &seat.account {
        return accounts::probe_env(inherited, account);
    }
    let unset = accounts::credentials();
    inherited
        .filter(|(name, _)| !unset.contains(&name.as_str()))
        .collect()
}

/// Refuses an account its CLI says is signed out, asked now and kept as a sign-in's check is.
/// agy's sign-in cannot be asked, so it is left for agy to refuse.
pub(super) fn signed_in(env: Lookup, seat: &Seat) -> Result<(), String> {
    let Some(account) = &seat.account else {
        return Ok(());
    };
    if super::check_now(env, account).state == SignState::SignedOut {
        return Err(format!(
            "{0} is signed out: sign it in first with khemoo accounts login {0}",
            seat.key
        ));
    }
    Ok(())
}

/// Records this process as `kind` on the seat, saying so when it cannot.
pub(super) fn mark(env: Lookup, seat: &Seat, kind: Kind) -> Option<Marker> {
    let recorded = usage::state_dir(env)
        .ok_or_else(|| "no harness state folder: set HARNESS_STATE".to_owned())
        .and_then(|state| sessions::record(&state, &seat.busy_key(), kind));
    recorded
        .map_err(|why| {
            eprintln!(
                "khemoo accounts: {} is not shown busy while this {} lasts: {why}",
                seat.key,
                kind.as_str()
            );
        })
        .ok()
}

/// The interactive CLI on the seat, `args` passed on as they are.
fn open_command(env: Lookup, seat: &Seat, args: &[String]) -> Process {
    let mut command = Process::new(accounts::bin(env, &seat.agent));
    command.args(args).env_clear().envs(child_env(seat));
    command
}

pub(super) fn open(env: Lookup, text: &str, args: &[String]) -> ExitCode {
    let prepared = outside_tick("khemoo accounts open", tick())
        .and_then(|()| seat(env, text))
        .and_then(|seat| signed_in(env, &seat).map(|()| seat));
    let seat = match prepared {
        Ok(seat) => seat,
        Err(why) => {
            eprintln!("khemoo accounts: {why}");
            return ExitCode::FAILURE;
        }
    };
    let bin = accounts::bin(env, &seat.agent);
    match &seat.account {
        Some(account) => eprintln!(
            "khemoo accounts: opening {}: {}={} {bin}, every credential variable unset",
            seat.key,
            account.variable(),
            account.dir.display()
        ),
        None => eprintln!(
            "khemoo accounts: opening {}: {bin}, every credential variable unset",
            seat.key
        ),
    }
    let marker = mark(env, &seat, Kind::Session);
    launch(open_command(env, &seat, args), &bin, marker)
}

/// Becomes the CLI: its pid and start time are this process's, so the session's marker names it
/// until it exits.
#[cfg(unix)]
fn launch(mut command: Process, bin: &str, marker: Option<Marker>) -> ExitCode {
    use std::os::unix::process::CommandExt;
    let error = command.exec();
    drop(marker);
    eprintln!("khemoo accounts: {bin}: {error}");
    ExitCode::from(if error.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    })
}

/// Windows has no exec: the CLI runs as a child, waited for, its exit code passed on. Ctrl-C
/// reaches every process of the console: this one listens for it, so it outlives the CLI's own
/// handling of it rather than leaving the CLI behind.
#[cfg(windows)]
fn launch(mut command: Process, bin: &str, marker: Option<Marker>) -> ExitCode {
    let status = ignore_ctrl_c().and_then(|()| command.status());
    drop(marker);
    match status {
        Ok(status) => ExitCode::from(
            status
                .code()
                .and_then(|code| u8::try_from(code).ok())
                .unwrap_or(1),
        ),
        Err(error) => {
            eprintln!("khemoo accounts: {bin}: {error}");
            ExitCode::from(if error.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            })
        }
    }
}

/// Installs a handler for Ctrl-C and Ctrl-Break, which stays for the life of the process.
#[cfg(windows)]
fn ignore_ctrl_c() -> std::io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let _entered = runtime.enter();
    let _c = tokio::signal::windows::ctrl_c()?;
    let _break = tokio::signal::windows::ctrl_break()?;
    Ok(())
}

// The command each seat gets and the refusals, with no CLI started: they run on every OS.
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    pub(crate) fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).cloned()
    }

    pub(crate) fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("delegate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An accounts root holding `claude@work`, made private as `add` makes it.
    pub(crate) fn root_with_work(root: &Path) -> PathBuf {
        let agents = root.join("agents");
        for dir in [
            agents.clone(),
            agents.join("claude"),
            agents.join("claude/claude-work"),
        ] {
            super::super::make_private_dir(&dir, true).unwrap();
        }
        agents
    }

    #[test]
    fn open_sets_the_folder_variable_and_passes_no_credential() {
        let root = scratch("open");
        let agents = root_with_work(&root);
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", "/opt/claude"),
        ]);
        let seat = seat(&env, "claude@work").unwrap();
        assert_eq!(seat.busy_key(), "claude@work");
        let command = open_command(&env, &seat, &["--resume".to_owned()]);
        assert_eq!(command.get_program(), "/opt/claude");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["--resume"]);
        let set: HashMap<&OsStr, Option<&OsStr>> = command.get_envs().collect();
        assert_eq!(
            set.get(OsStr::new("CLAUDE_CONFIG_DIR")).copied().flatten(),
            Some(agents.join("claude/claude-work").as_os_str())
        );
        for name in accounts::credentials() {
            assert!(
                set.get(OsStr::new(name)).is_none_or(Option::is_none),
                "{name} is passed on"
            );
        }
        assert!(!set.contains_key(OsStr::new("CLAUDECODE")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn agys_one_account_opens_agy_by_the_name_it_carries() {
        let root = scratch("agy");
        let env = env_of(&[("AGENT_ACCOUNTS_DIR", root.to_str().unwrap())]);
        let seat = seat(&env, "agy@default").unwrap();
        assert_eq!(
            (seat.key.as_str(), seat.busy_key()),
            ("agy@default", "agy".to_owned())
        );
        assert_eq!(open_command(&env, &seat, &[]).get_program(), "agy");
        let error = super::seat(&env, "agy@studio").err().unwrap();
        assert!(error.contains("listed as agy@default"), "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_tick_may_not_open_or_run() {
        let marker = Some("state=/srv/state slot=1 agent=claude@work model=m".to_owned());
        let error = outside_tick("khemoo accounts open", marker).unwrap_err();
        assert!(error.contains("refused inside a tick"), "{error}");
        assert_eq!(
            outside_tick("khemoo accounts run", Some(String::new())),
            Ok(())
        );
        assert_eq!(outside_tick("khemoo accounts run", None), Ok(()));
    }

    #[test]
    fn a_missing_account_is_refused() {
        let root = scratch("missing");
        let agents = root_with_work(&root);
        let env = env_of(&[("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap())]);
        let error = seat(&env, "claude@home").err().unwrap();
        assert!(error.contains("claude-home"), "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
