//! `khemoo accounts open` and `khemoo accounts run`: an agent on one account, started from the
//! owner's shell as a sign-in is, with the account's folder variable set and every credential
//! variable unset. `open` is its interactive CLI in the owner's terminal; `run` hands it one task
//! and prints its answer. Each is recorded on the account ([`crate::sessions`]), so the account
//! reads busy while it lasts. A tick may start neither: ticks run on the accounts the harness
//! counts. `run` first asks the usage gate the ticks' `harness usage check` asks, and passes no
//! flag that skips the agent's own permission checks. It runs in a folder the caller may not have
//! written, so claude is kept to the account's own settings: none of the folder's settings, hooks,
//! MCP servers, skills or commands.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crate::accounts::{self, Account, SignState, State};
use crate::dashboard::command::{self, Environment, RunError};
use crate::sessions::{self, Kind, Marker};
use crate::supervisor::{iso_of, now_s};
use crate::usage::{self, Lookup, Verdict};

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

/// The variables a delegated agent gets of khemoo's environment, matched without case as Windows
/// reads them: what a CLI needs to run, find its home and temporary folder and reach the OS keyring
/// where it may keep its sign-in, and nothing else. The caller's shell may hold a `GH_TOKEN`, an
/// `SSH_AUTH_SOCK` or an `ANTHROPIC_BASE_URL` the task's author never meant to hand over;
/// `--pass-env` names any the owner does.
const RUN_PASSES: [&str; 28] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "LANGUAGE",
    "TMPDIR",
    "TZ",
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
    "OS",
];

/// Whether `name`, in any case, sends traffic elsewhere (an API base URL, a proxy, a CA) or loads
/// code into the agent or its tools (Node's options, the dynamic loader, a shell's start file,
/// Python's own variables): what `--pass-env` never passes, even for the owner at a terminal.
fn redirects(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.ends_with("_BASE_URL")
        || [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NODE_OPTIONS",
            "NODE_EXTRA_CA_CERTS",
            "BASH_ENV",
            "ENV",
        ]
        .contains(&name.as_str())
        || ["LD_", "DYLD_", "PYTHON"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// The environment `run` gives the agent: [`RUN_PASSES`], `LC_*`, and each variable `pass` names,
/// from `inherited`, then the account's folder variable. A name `pass` gives must be a variable
/// name and no credential variable, nor the folder variable, which the account decides.
fn run_env(
    inherited: impl Iterator<Item = (String, String)>,
    seat: &Seat,
    pass: &[String],
) -> Result<Vec<(String, String)>, String> {
    let folder = seat.account.as_ref().map(Account::variable);
    for name in pass {
        let word = !name.is_empty()
            && !name.as_bytes()[0].is_ascii_digit()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !word {
            return Err(format!("--pass-env '{name}' is no variable name"));
        }
        if accounts::credentials().contains(&name.as_str())
            || folder == Some(name.as_str())
            || name == "CLAUDECODE"
        {
            return Err(format!(
                "--pass-env {name} is refused: the account's folder signs the agent in"
            ));
        }
        if redirects(name) {
            return Err(format!(
                "--pass-env {name} is refused: it would send the agent's traffic elsewhere or run \
code in it"
            ));
        }
    }
    let mut kept: Vec<(String, String)> = inherited
        .filter(|(name, _)| {
            RUN_PASSES
                .iter()
                .any(|passed| passed.eq_ignore_ascii_case(name))
                || name.starts_with("LC_")
                || pass.contains(name)
        })
        .filter(|(name, _)| Some(name.as_str()) != folder)
        .collect();
    if let Some(account) = &seat.account {
        // The default store's account runs on the default store (`khemoo accounts use`).
        kept.extend(account.sign_in_env());
    }
    Ok(kept)
}

/// Refuses an account its CLI says is signed out, asked now and kept as a sign-in's check is.
/// agy's sign-in cannot be asked, so it is left for agy to refuse.
pub(super) fn signed_in(env: Lookup, seat: &Seat) -> Result<(), String> {
    let Some(account) = &seat.account else {
        return Ok(());
    };
    let found = super::check_now(env, account);
    if found.state == SignState::SignedOut {
        return Err(format!(
            "{0} is signed out: sign it in first with khemoo accounts login {0}",
            seat.key
        ));
    }
    if found.reason.as_deref() == Some(accounts::MOVING) {
        return Err(format!(
            "{}: khemoo accounts use is moving its sign-in: retry once it ends",
            seat.key
        ));
    }
    Ok(())
}

/// The agent's swap lock held shared, waited for a moment: an agent is started only while no
/// `khemoo accounts use` moves its sign-ins, on the store the account's sign-in is in then. A use
/// meanwhile waits on it, and refuses while the marker of what it started lasts.
pub(super) fn hold(env: Lookup, seat: &Seat) -> Result<Option<std::fs::File>, String> {
    let dir = accounts::root(env)?.join(&seat.agent);
    if !dir.is_dir() {
        return Ok(None);
    }
    let mut last = String::new();
    for _ in 0..30 {
        match crate::swap::hold(&seat.agent, &dir) {
            Ok(file) => return Ok(Some(file)),
            Err(why) => last = why,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("{}: {last}", seat.key))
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

/// A session or conversation id, as `open` passes one on: 1 to 64 of letters, digits and `-`, not
/// starting with `-`, so no id reads as a flag in any form.
fn session_id(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && !text.starts_with('-')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// What `open` passes after `--` for each agent, every other word refused: a list of what may
/// pass, since the CLIs take many flags that load permissions, settings, hooks or servers, or run
/// headless, and spell them in many ways (`--flag=value`, combined short flags).
///
/// - claude: `--model <id>`, `--resume`/`-r` with an optional session id, `--continue`/`-c`;
/// - codex: `--model`/`-m <id>`, then the `resume` subcommand with `--last` and a session id;
/// - agy: `--model <id>`, `--continue`/`-c`, `--conversation`/`-r <id>`.
fn allowed_args(agent: &str, args: &[String]) -> Result<(), String> {
    let refuse = |word: &str| {
        Err(format!(
            "'{word}' is not passed by open: for {agent} it passes only {}",
            match agent {
                "claude" => "--model <id>, --resume/-r [<id>] and --continue/-c",
                "codex" => "--model/-m <id> and resume [--last] [<id>]",
                _ => "--model <id>, --continue/-c and --conversation/-r <id>",
            }
        ))
    };
    let mut words = args.iter().map(String::as_str).peekable();
    let mut resumed = false;
    while let Some(word) = words.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (word, None),
        };
        let ok = match (agent, flag) {
            (_, "--model") | ("codex", "-m") if !resumed => {
                let value = match inline {
                    Some(value) => Some(value),
                    None => words.next(),
                };
                value.is_some_and(|model| model_ok(agent, model))
            }
            ("claude" | "agy", "--continue" | "-c") => inline.is_none(),
            ("claude", "--resume" | "-r") => match inline {
                Some(id) => session_id(id),
                None => {
                    if words.peek().is_some_and(|next| !next.starts_with('-')) {
                        words.next().is_some_and(session_id)
                    } else {
                        true
                    }
                }
            },
            ("agy", "--conversation" | "-r") => match inline {
                Some(id) => session_id(id),
                None => words.next().is_some_and(session_id),
            },
            ("codex", "resume") if !resumed => {
                resumed = true;
                true
            }
            ("codex", "--last") if resumed => inline.is_none(),
            ("codex", id) if resumed && !id.starts_with('-') && session_id(id) => {
                // One id at most, after which only --last.
                words.peek().is_none_or(|next| *next == "--last")
            }
            _ => false,
        };
        if !ok {
            return refuse(word);
        }
    }
    Ok(())
}

pub(super) fn open(env: Lookup, text: &str, args: &[String]) -> ExitCode {
    let prepared = outside_tick("khemoo accounts open", tick())
        .and_then(|()| super::owners_terminal("khemoo accounts open", true))
        .and_then(|()| seat(env, text))
        .and_then(|seat| allowed_args(&seat.agent, args).map(|()| seat))
        .and_then(|seat| hold(env, &seat).map(|held| (seat, held)))
        .and_then(|(seat, held)| signed_in(env, &seat).map(|()| (seat, held)));
    // Held until the CLI starts: an exec closes it, the marker standing for the session then.
    let (seat, _held) = match prepared {
        Ok(prepared) => prepared,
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
/// reaches every process of the console: this one listens for it, and for Ctrl-Break, until the
/// CLI has exited, so it outlives the CLI's own handling of them rather than leaving the CLI
/// behind.
#[cfg(windows)]
fn launch(mut command: Process, bin: &str, marker: Option<Marker>) -> ExitCode {
    let status = CtrlHeld::listen().and_then(|held| {
        let status = command.status();
        drop(held);
        status
    });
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

/// Ctrl-C and Ctrl-Break listened for, so the console's default handler, which ends the process,
/// is not run, for as long as this is held: dropping the listeners, or the runtime they belong to,
/// hands them back to it.
#[cfg(windows)]
#[must_use]
struct CtrlHeld {
    _c: tokio::signal::windows::CtrlC,
    _break: tokio::signal::windows::CtrlBreak,
    _runtime: tokio::runtime::Runtime,
}

#[cfg(windows)]
impl CtrlHeld {
    fn listen() -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()?;
        let (c, brk) = {
            let _entered = runtime.enter();
            (
                tokio::signal::windows::ctrl_c()?,
                tokio::signal::windows::ctrl_break()?,
            )
        };
        Ok(Self {
            _c: c,
            _break: brk,
            _runtime: runtime,
        })
    }
}

/// What `khemoo accounts run` was asked.
pub(super) struct Task<'a> {
    pub account: &'a str,
    pub timeout: Duration,
    pub cwd: Option<&'a Path>,
    /// Lets `cwd` lie outside the current folder's git work tree.
    pub any_cwd: bool,
    /// Variables passed on besides [`RUN_PASSES`].
    pub pass_env: &'a [String],
    pub model: Option<&'a str>,
    /// The task's words, or `-` alone to read it from stdin.
    pub words: &'a [String],
}

/// The most of a task read from stdin.
const TASK_LIMIT: usize = 1 << 20;
/// The longest `--timeout`.
const MOST_TIME: Duration = Duration::from_secs(24 * 3600);

/// A `--timeout`: whole seconds, or with a suffix s, m or h; above 0 and at most a day.
pub(super) fn duration(text: &str) -> Result<Duration, String> {
    let (number, scale) = match text.as_bytes().last() {
        Some(b's') => (&text[..text.len() - 1], 1),
        Some(b'm') => (&text[..text.len() - 1], 60),
        Some(b'h') => (&text[..text.len() - 1], 3600),
        _ => (text, 1),
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(scale))
        .map(Duration::from_secs)
        .filter(|time| !time.is_zero() && *time <= MOST_TIME)
        .ok_or_else(|| format!("'{text}' is not a duration of 1 s to 24 h, such as 90s, 30m or 2h"))
}

/// Whether `model` reads as one of `agent`'s model ids. It is passed as the value of `--model`, so
/// it starts with a letter and holds nothing a flag or a shell could read otherwise.
fn model_ok(agent: &str, model: &str) -> bool {
    let id = |text: &str| {
        (1..=64).contains(&text.len())
            && text.as_bytes()[0].is_ascii_lowercase()
            && text.as_bytes()[text.len() - 1].is_ascii_alphanumeric()
            && text.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-._".contains(&byte)
            })
    };
    match agent {
        // An alias, or a full id; either may ask for the 1M context window.
        "claude" => {
            let base = model.strip_suffix("[1m]").unwrap_or(model);
            matches!(base, "opus" | "sonnet" | "haiku" | "opusplan")
                || (base.starts_with("claude-") && id(base))
        }
        "codex" => {
            id(model)
                && (model.starts_with("gpt-")
                    || model.starts_with("codex-")
                    || model
                        .strip_prefix('o')
                        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit())))
        }
        "agy" => id(model),
        _ => false,
    }
}

/// The task: its words joined, or with `-` alone what stdin holds.
fn task_text(words: &[String], stdin: &mut dyn Read) -> Result<String, String> {
    let text = if words == ["-"] {
        let mut bytes = Vec::new();
        stdin
            .take(u64::try_from(TASK_LIMIT).unwrap_or(u64::MAX) + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("reading the task from stdin: {error}"))?;
        if bytes.len() > TASK_LIMIT {
            return Err(format!("the task on stdin is over {TASK_LIMIT} bytes"));
        }
        String::from_utf8(bytes).map_err(|_| "the task on stdin is not UTF-8".to_owned())?
    } else {
        words.join(" ")
    };
    if text.trim().is_empty() {
        return Err("the task is empty: give it after --, or - to read it from stdin".to_owned());
    }
    Ok(text)
}

/// claude's flags that keep a run to the account's own settings: the folder's
/// `.claude/settings*.json` would otherwise set its hooks, its `env` (an `ANTHROPIC_BASE_URL` that
/// takes the token elsewhere), an `apiKeyHelper` and its permissions, its `.mcp.json` start
/// servers, and its skills and commands load. Checked against `claude --help` of Claude Code
/// 2.1.353. `--restricted` would also drop Bash and the code-running tools, which a delegated task
/// needs.
const CLAUDE_OWN_SETTINGS: [&str; 4] = [
    "--setting-sources",
    "user",
    "--strict-mcp-config",
    "--disable-slash-commands",
];

/// The agent's command line for one task read from stdin, and what it is sent there. No flag that
/// skips its permission checks is ever among them.
/// What a delegated `codex exec` may do, whatever a config says (Codex 0.177.3). The folder's
/// `config.toml` is not loaded (`--ignore-user-config`; the sign-in is still read from
/// `CODEX_HOME`): it could widen the sandbox, add MCP servers, or, for the account `use` made the
/// default, be the owner's own `~/.codex` one. Codex keeps which projects are trusted there too,
/// so no project's `.codex/config.toml` or hooks apply either. An empty `mcp_servers` would not
/// help: Codex merges a table key by key. The sandbox is the workspace's, writing nowhere else
/// and reaching no network, and `approval_policy = "never"` only beside it: exec has no one to
/// ask, so a command the sandbox stops fails rather than escape it.
const CODEX_LIMITS: [&str; 9] = [
    "--ignore-user-config",
    "--sandbox",
    "workspace-write",
    "-c",
    "sandbox_workspace_write.writable_roots=[]",
    "-c",
    "sandbox_workspace_write.network_access=false",
    "-c",
    "approval_policy=\"never\"",
];

fn run_command(
    env: Lookup,
    seat: &Seat,
    model: Option<&str>,
    text: &str,
) -> (Vec<String>, Vec<u8>) {
    let mut argv = vec![accounts::bin(env, &seat.agent)];
    let words: &[&str] = match seat.agent.as_str() {
        "claude" => &["-p", "--output-format", "text"],
        "codex" => &["exec"],
        // agy reads a prompt from stdin only as stream-json, and -p would take it in argv.
        _ => &[
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ],
    };
    argv.extend(words.iter().map(|word| (*word).to_owned()));
    if seat.agent == "claude" {
        argv.extend(CLAUDE_OWN_SETTINGS.iter().map(|word| (*word).to_owned()));
    }
    if seat.agent == "codex" {
        argv.extend(CODEX_LIMITS.iter().map(|word| (*word).to_owned()));
    }
    if let Some(model) = model {
        argv.extend(["--model".to_owned(), model.to_owned()]);
    }
    let input = match seat.agent.as_str() {
        "codex" => {
            argv.push("-".to_owned());
            text.as_bytes().to_vec()
        }
        "agy" => {
            let line = serde_json::json!({"event": "user", "message": {"content": text}});
            format!("{line}\n").into_bytes()
        }
        _ => text.as_bytes().to_vec(),
    };
    (argv, input)
}

/// What agy's last `result` event says: its response, and its error when it did not succeed. None
/// when it wrote no result.
fn agy_answer(stdout: &str) -> Option<(String, Option<String>)> {
    let result = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .rfind(|event| event["event"] == "result" && event["result"].is_object())?;
    let result = &result["result"];
    let text = |field: &str| match &result[field] {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    };
    let failed = (result["status"] != "SUCCESS").then(|| text("error"));
    Some((text("response"), failed))
}

/// The usage gate: what `harness usage check --agent <account>` decides, the account's sign-in
/// asked now, and its state as the list reads it. Refused, with the reason, while the account is
/// signed out or its sign-in has ended, a window is at its stand-down point or the ceiling, it has
/// no fresh reading, every model the lists give it cools down after a usage limit, or the model
/// asked for does.
fn gate(env: Lookup, seat: &Seat, model: Option<&str>) -> Result<(), String> {
    signed_in(env, seat)?;
    let key = &seat.key;
    let settings = usage::Settings::from_env(env)?;
    let account = seat.account.as_ref().map(|account| account.name.as_str());
    let seen = usage::agent_usage(env, &settings, &seat.agent, account, true)?;
    match usage::verdict(&settings, &seen) {
        Verdict::Go => {}
        Verdict::Stop => {
            let windows: Vec<String> = seen
                .windows
                .iter()
                .map(|window| format!("{}={}%", window.name, window.used_pct))
                .collect();
            return Err(format!(
                "{key} may not start work: limited, {} at or past its stand-down point \
(stop={}% long_stop={}% ceiling={}%)",
                windows.join(" "),
                settings.stop_short,
                settings.stop_long,
                settings.ceiling
            ));
        }
        Verdict::Unknown => {
            let why = match &seen.reading {
                usage::Freshness::Unreadable(why) => why.clone(),
                _ => "the reading is stale".to_owned(),
            };
            return Err(format!(
                "{key} may not start work: no fresh usage reading from {} ({why})",
                seen.source
            ));
        }
    }
    let activity = accounts::Activity::read(env)?;
    // Before the state: an account whose sign-in ends soon reads `ending`, which outranks
    // `limited`, while every model it has may still be cooling.
    if let Some(why) = cooling_refusal(&seat.busy_key(), &seat.agent, model, &activity) {
        return Err(format!("{key} may not start work: {why}"));
    }
    let status = accounts::status(&seen, &activity, now_s());
    let detail = status.detail.unwrap_or_default();
    match status.state {
        State::SignedOut | State::Ended => {
            return Err(format!(
                "{key} may not start work: its sign-in has ended: sign it in again with khemoo \
accounts login {key}"
            ));
        }
        State::Limited => return Err(format!("{key} may not start work: limited ({detail})")),
        _ => {}
    }
    Ok(())
}

/// Whether a model `model` names is the listed id `id`: itself, less claude's `[1m]`, or for a
/// claude alias (`opus`, `sonnet`, `haiku`, `opusplan`) any id of that family.
fn stands_for(agent: &str, model: &str, id: &str) -> bool {
    let base = model.strip_suffix("[1m]").unwrap_or(model);
    if base == id {
        return true;
    }
    let family = match (agent, base) {
        ("claude", "opusplan") => "opus",
        ("claude", alias @ ("opus" | "sonnet" | "haiku")) => alias,
        _ => return false,
    };
    id.strip_prefix("claude-")
        .and_then(|rest| rest.strip_prefix(family))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// Whether two model names name one model, either way round: a cooldown may be kept under an
/// alias (`claude@work:opus`) as well as under a full id.
fn same_model(agent: &str, one: &str, other: &str) -> bool {
    stands_for(agent, one, other) || stands_for(agent, other, one)
}

/// Why the account `key` may not start work on `model` for its cooldowns: every model the lists
/// give it cooling, or the model asked for, else, with none asked for, the first the lists give
/// it, the one its ticks would run first.
fn cooling_refusal(
    key: &str,
    agent: &str,
    model: Option<&str>,
    activity: &accounts::Activity,
) -> Option<String> {
    let cooling = activity.cooling.get(key)?;
    let listed = activity.models.get(key);
    if listed.is_some_and(|listed| {
        !listed.is_empty()
            && listed
                .iter()
                .all(|id| cooling.keys().any(|cool| same_model(agent, id, cool)))
    }) {
        let until = cooling.values().max().copied().unwrap_or_default();
        return Some(format!(
            "limited: every model the lists give it is cooling after a usage limit, until {}",
            iso_of(until)
        ));
    }
    let wanted = model.or_else(|| listed.and_then(|listed| listed.first()).map(String::as_str))?;
    cooling
        .iter()
        .find(|(id, _)| same_model(agent, wanted, id))
        .map(|(id, until)| {
            format!(
                "{id} is cooling after a usage limit until {}",
                iso_of(*until)
            )
        })
}

/// The folder the agent runs in: the current one, or `--cwd` within the git work tree of the
/// current folder (the current folder itself outside one) unless `any` allows it elsewhere. The
/// agent reads its folder's instructions and, for codex and agy, may read its settings: a
/// delegated task stays in the project the owner is working in unless the owner says otherwise.
fn run_folder(here: &Path, cwd: Option<&Path>, any: bool) -> Result<PathBuf, String> {
    let Some(dir) = cwd else {
        return Ok(here.to_path_buf());
    };
    let dir = here
        .join(dir)
        .canonicalize()
        .ok()
        .filter(|dir| dir.is_dir())
        .ok_or_else(|| format!("--cwd {} is no folder", dir.display()))?;
    if any {
        return Ok(dir);
    }
    let top = git_toplevel(here)
        .or_else(|| here.canonicalize().ok())
        .ok_or_else(|| format!("{}: cannot be read", here.display()))?;
    if dir.starts_with(&top) {
        Ok(dir)
    } else {
        Err(format!(
            "--cwd {} is outside {}, the project this runs from: pass --allow-any-cwd to run \
there",
            dir.display(),
            top.display()
        ))
    }
}

/// The top of the git work tree `dir` is in, as git names it.
fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let output = Process::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let top = String::from_utf8(output.stdout).ok()?;
    PathBuf::from(top.trim_end()).canonicalize().ok()
}

/// The folders under the home folder that hold sign-ins, keys or settings.
const PRIVATE_FOLDERS: [&str; 7] = [
    ".ssh", ".aws", ".config", ".gnupg", ".khemoo", ".claude", ".codex",
];

/// Why `dir` is no folder to run a delegated agent in, if it is not: the file system's root, the
/// home folder itself, or one of [`PRIVATE_FOLDERS`] or anything under it, where an agent asked to
/// would read keys and sign-ins.
fn private_folder(dir: &Path, home: Option<&Path>) -> Option<String> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if dir.parent().is_none() {
        return Some(format!("{} is the file system's root", dir.display()));
    }
    let home = home?.canonicalize().ok()?;
    if dir == home {
        return Some(format!("{} is the home folder", dir.display()));
    }
    PRIVATE_FOLDERS
        .iter()
        .find(|name| dir.starts_with(home.join(name)))
        .map(|name| {
            format!(
                "{} is in ~/{name}, which holds keys or sign-ins",
                dir.display()
            )
        })
}

/// The home folder, as the environment names it.
fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// Everything `run` checks and reads before the agent starts.
struct Ready {
    seat: Seat,
    env: Vec<(String, String)>,
    argv: Vec<String>,
    input: Vec<u8>,
    cwd: PathBuf,
    /// The run's busy marker, written once the gate passed.
    _marker: Option<Marker>,
    /// The agent's swap lock, held shared until the agent ends.
    _held: Option<std::fs::File>,
}

/// `owner` is whether the owner runs this at a terminal, as [`super::owners_terminal`] decides.
fn ready(
    env: Lookup,
    task: &Task,
    stdin: &mut dyn Read,
    owner: &Result<(), String>,
) -> Result<Ready, String> {
    outside_tick("khemoo accounts run", tick())?;
    let seat = seat(env, task.account)?;
    if let Some(model) = task.model
        && !model_ok(&seat.agent, model)
    {
        return Err(format!("--model '{model}' is no {} model id", seat.agent));
    }
    // A session may run `run` under a broad permission rule: what widens what the agent reaches is
    // the owner's, at a terminal.
    if task.any_cwd || !task.pass_env.is_empty() {
        owner
            .clone()
            .map_err(|why| format!("--allow-any-cwd and --pass-env: {why}"))?;
    }
    let here = std::env::current_dir().map_err(|error| format!("the current folder: {error}"))?;
    let cwd = run_folder(&here, task.cwd, task.any_cwd)?;
    if let Some(why) = private_folder(&cwd, home().as_deref())
        && owner.is_err()
    {
        return Err(format!(
            "{why}: a delegated agent runs there only when the owner starts it at a terminal"
        ));
    }
    // Refused before the task is read, though its variables are taken only below.
    run_env(std::env::vars(), &seat, task.pass_env)?;
    let text = task_text(task.words, stdin)?;
    // From here no `use` moves the account's sign-in: the gate, the marker and the variables
    // naming its store are all of one store.
    let held = hold(env, &seat)?;
    gate(env, &seat, task.model)?;
    let marker = mark(env, &seat, Kind::Run);
    let passed = run_env(std::env::vars(), &seat, task.pass_env)?;
    let (argv, input) = run_command(env, &seat, task.model, &text);
    Ok(Ready {
        seat,
        env: passed,
        argv,
        input,
        cwd,
        _marker: marker,
        _held: held,
    })
}

/// The agent's answer on stdout and its exit status, which khemoo exits with; on stderr why it
/// failed where it did, then one trailer line, `khemoo run: <account> exit=<n> duration=<s>s`.
pub(super) fn run(env: Lookup, task: &Task) -> ExitCode {
    let owner = super::owners_terminal("khemoo accounts run", false);
    let ready = match ready(env, task, &mut std::io::stdin().lock(), &owner) {
        Ok(ready) => ready,
        Err(why) => {
            eprintln!("khemoo accounts: {why}");
            return ExitCode::FAILURE;
        }
    };
    let (answer, exit) = execute(ready, task.timeout);
    print!("{answer}");
    ExitCode::from(u8::try_from(exit).unwrap_or(1))
}

/// How a run was interrupted: SIGINT, SIGTERM or SIGHUP on Unix, Ctrl-C, Ctrl-Break or the
/// console closing on Windows, each as the signal number a shell adds 128 to.
#[derive(Default)]
struct Interrupt {
    flag: AtomicBool,
    signal: AtomicI32,
}

/// Listens, from now until the process ends, for what interrupts a run, and records it in
/// `interrupt` for the runner to stop the agent and its group. Without it an interrupted khemoo
/// would leave the agent, in a group of its own, running on the account past every cap. A khemoo
/// killed outright is the runner's watchdog's to notice.
fn listen(interrupt: Arc<Interrupt>) -> std::io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    // Registered here, before the agent starts, not once the thread runs.
    let waiting = {
        let _entered = runtime.enter();
        signals()?
    };
    std::thread::spawn(move || {
        let signal = runtime.block_on(waiting);
        interrupt.signal.store(signal, Ordering::SeqCst);
        interrupt.flag.store(true, Ordering::SeqCst);
    });
    Ok(())
}

#[cfg(unix)]
fn signals() -> std::io::Result<impl std::future::Future<Output = i32>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => 2,
            _ = terminate.recv() => 15,
            _ = hangup.recv() => 1,
        }
    })
}

#[cfg(windows)]
fn signals() -> std::io::Result<impl std::future::Future<Output = i32>> {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};
    let mut c = ctrl_c()?;
    let mut brk = ctrl_break()?;
    let mut close = ctrl_close()?;
    Ok(async move {
        tokio::select! {
            _ = c.recv() => 2,
            _ = brk.recv() => 3,
            _ = close.recv() => 1,
        }
    })
}

/// The exit status reported for the agent's: on Unix a signal, which the runner reads as its
/// negative number, as 128 more, as a shell reports it; on Windows the code as it is, which may be
/// an NTSTATUS no shell maps so.
fn exit_of(status: i32) -> i32 {
    if cfg!(unix) && status < 0 {
        128 - status
    } else {
        status
    }
}

/// The exit status of a run khemoo stopped on an interrupt: 128 more than the signal on Unix, as a
/// shell reports one; 1 on Windows, whose console events are no signals.
fn interrupted_exit(signal: i32) -> i32 {
    if cfg!(unix) { 128 + signal } else { 1 }
}

/// Runs the agent through the runner, in a group of its own (a process group on Unix, a Job Object
/// on Windows) stopped whole at the timeout or an interrupt, and gives its answer and exit status,
/// having said on stderr what went wrong and the trailer.
fn execute(ready: Ready, timeout: Duration) -> (String, i32) {
    let interrupt = Arc::new(Interrupt::default());
    if let Err(error) = listen(Arc::clone(&interrupt)) {
        eprintln!(
            "khemoo accounts: cannot listen for an interrupt ({error}): interrupting khemoo would \
leave the agent running"
        );
    }
    let started = Instant::now();
    let result = command::run_in(
        &ready.argv,
        Environment::Exactly(ready.env.clone()),
        command::Options {
            cwd: Some(&ready.cwd),
            input: Some(ready.input.clone()),
            cancel: Some(&interrupt.flag),
            watchdog: true,
        },
        timeout,
        command::MAX_OUTPUT_BYTES,
    );
    let took = started.elapsed().as_secs();
    let key = ready.seat.key.clone();
    let agy = ready.seat.agent == "agy";
    drop(ready);
    let (answer, exit) = match result {
        Ok(output) => {
            let mut exit = exit_of(output.status);
            let mut answer = output.stdout;
            if agy {
                match agy_answer(&answer) {
                    Some((response, None)) => answer = response,
                    Some((response, Some(error))) => {
                        eprintln!("khemoo accounts: agy's turn ended in an error: {error}");
                        answer = response;
                        exit = exit.max(1);
                    }
                    None => {
                        eprintln!("khemoo accounts: agy wrote no result");
                        answer = String::new();
                        exit = exit.max(1);
                    }
                }
            }
            if exit != 0 && !output.stderr.trim().is_empty() {
                eprintln!("{}", output.stderr.trim_end());
            }
            (answer, exit)
        }
        Err(error @ RunError::Timeout { .. }) => {
            eprintln!("khemoo accounts: {error}; it and what it started were stopped");
            (String::new(), 124)
        }
        Err(RunError::Spawn { program, error }) => {
            eprintln!("khemoo accounts: {program}: {error}");
            let exit = if error.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            (String::new(), exit)
        }
        Err(RunError::Cancelled) => {
            let signal = interrupt.signal.load(Ordering::SeqCst);
            eprintln!(
                "khemoo accounts: interrupted (signal {signal}); the agent and what it started \
were stopped"
            );
            (String::new(), interrupted_exit(signal))
        }
        Err(error @ RunError::TooLarge(_)) => {
            eprintln!("khemoo accounts: {error}; it was stopped");
            (String::new(), 1)
        }
    };
    eprintln!("khemoo run: {key} exit={exit} duration={took}s");
    (answer, exit)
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
        // Compared as the file system resolves them: Windows may name a folder by its short
        // name, and joins with \ where a test's literal path holds /.
        let folder = set
            .get(OsStr::new("CLAUDE_CONFIG_DIR"))
            .copied()
            .flatten()
            .map(|dir| Path::new(dir).canonicalize().unwrap());
        assert_eq!(
            folder,
            Some(
                agents
                    .join("claude")
                    .join("claude-work")
                    .canonicalize()
                    .unwrap()
            )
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
    fn open_passes_on_only_what_each_agents_list_allows() {
        let words = |text: &str| {
            text.split(' ')
                .filter(|word| !word.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        for (agent, args) in [
            ("claude", ""),
            ("claude", "--model opus"),
            ("claude", "--model=claude-opus-5-5 --continue"),
            ("claude", "-r"),
            ("claude", "--resume 0f9c-4d2a"),
            ("claude", "-r abc --model sonnet[1m]"),
            ("claude", "--resume=abc"),
            ("claude", "-c"),
            ("codex", "--model gpt-5.5"),
            ("codex", "-m gpt-5.5 resume --last"),
            ("codex", "resume 7f3e-11aa"),
            ("codex", "resume 7f3e-11aa --last"),
            ("agy", "--model gemini-3-pro -c"),
            ("agy", "--conversation abc-123"),
            ("agy", "-r abc"),
        ] {
            assert_eq!(allowed_args(agent, &words(args)), Ok(()), "{agent} {args}");
        }
        for (agent, args, word) in [
            ("claude", "-p hi", "-p"),
            ("claude", "--print", "--print"),
            ("claude", "-cp", "-cp"),
            ("claude", "-pc", "-pc"),
            (
                "claude",
                "--dangerously-skip-permissions",
                "--dangerously-skip-permissions",
            ),
            (
                "claude",
                "--permission-mode bypassPermissions",
                "--permission-mode",
            ),
            ("claude", "--allowedTools Bash", "--allowedTools"),
            ("claude", "--allowed-tools=Bash", "--allowed-tools=Bash"),
            ("claude", "--setting-sources project", "--setting-sources"),
            ("claude", "--plugin-dir x", "--plugin-dir"),
            ("claude", "--mcp-config x.json", "--mcp-config"),
            (
                "claude",
                "--permission-prompt-tool x",
                "--permission-prompt-tool",
            ),
            ("claude", "--settings {}", "--settings"),
            (
                "claude",
                "--model --dangerously-skip-permissions",
                "--model",
            ),
            ("claude", "--resume ../x", "--resume"),
            ("claude", "--resume=-p", "--resume=-p"),
            ("claude", "-r --print", "--print"),
            ("agy", "-r --yolo", "-r"),
            (
                "agy",
                "--conversation --dangerously-skip-permissions",
                "--conversation",
            ),
            ("agy", "--conversation=--x", "--conversation=--x"),
            ("codex", "resume -x", "-x"),
            ("claude", "do this", "do"),
            ("codex", "exec -", "exec"),
            ("codex", "--model gpt-5.5 exec -", "exec"),
            ("codex", "--profile x", "--profile"),
            ("codex", "--profile=x", "--profile=x"),
            ("codex", "-p x", "-p"),
            ("codex", "--yolo", "--yolo"),
            ("codex", "-c sandbox_mode=danger-full-access", "-c"),
            ("codex", "-s danger-full-access", "-s"),
            (
                "codex",
                "--sandbox=danger-full-access",
                "--sandbox=danger-full-access",
            ),
            ("codex", "resume --model gpt-5.5", "--model"),
            ("codex", "resume a b", "a"),
            ("codex", "resume -c x", "-c"),
            ("codex", "--model claude-opus-5-5", "--model"),
            (
                "agy",
                "--dangerously-skip-permissions",
                "--dangerously-skip-permissions",
            ),
            ("agy", "-p hi", "-p"),
            ("agy", "-cp", "-cp"),
            ("agy", "--prompt hi", "--prompt"),
            ("agy", "--settings {}", "--settings"),
            ("agy", "-r", "-r"),
        ] {
            let error = allowed_args(agent, &words(args)).unwrap_err();
            assert!(
                error.starts_with(&format!("'{word}' is not passed by open")),
                "{agent} {args}: {error}"
            );
        }
    }

    #[test]
    fn a_run_on_the_default_stores_account_pins_the_default_store() {
        let root = scratch("run-default");
        let dir = root.join("claude/claude-work");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(root.join("claude/.default"), "work\n").unwrap();
        let seat = Seat {
            key: "claude@work".to_owned(),
            agent: "claude".to_owned(),
            account: Some(Account {
                agent: "claude".to_owned(),
                name: "work".to_owned(),
                dir: dir.clone(),
            }),
        };
        let passed = run_env(std::iter::empty(), &seat, &[]).unwrap();
        assert_eq!(
            passed,
            [
                ("CLAUDE_CONFIG_DIR".to_owned(), dir.display().to_string()),
                ("CLAUDE_SECURESTORAGE_CONFIG_DIR".to_owned(), String::new()),
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_codex_run_on_any_account_loads_no_config_and_keeps_to_its_sandbox() {
        let root = scratch("codex-limits");
        let dir = root.join("codex/codex-work");
        std::fs::create_dir_all(&dir).unwrap();
        let seat = || Seat {
            key: "codex@work".to_owned(),
            agent: "codex".to_owned(),
            account: Some(Account {
                agent: "codex".to_owned(),
                name: "work".to_owned(),
                dir: dir.clone(),
            }),
        };
        let env = env_of(&[]);
        for marked in [false, true] {
            if marked {
                std::fs::write(root.join("codex/.default"), "work\n").unwrap();
            }
            let (argv, _) = run_command(&env, &seat(), Some("gpt-5.5"), "x");
            for limit in CODEX_LIMITS {
                assert!(argv.iter().any(|word| word == limit), "{limit}: {argv:?}");
            }
            assert_eq!(argv.last().map(String::as_str), Some("-"));
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_run_passes_on_only_what_an_agent_needs_and_what_the_owner_names() {
        let account = Account {
            agent: "claude".to_owned(),
            name: "work".to_owned(),
            dir: PathBuf::from("/accounts/claude/claude-work"),
        };
        let seat = Seat {
            key: "claude@work".to_owned(),
            agent: "claude".to_owned(),
            account: Some(account),
        };
        let inherited = || {
            [
                ("PATH", "/usr/bin"),
                ("HOME", "/home/dev-a"),
                ("LC_ALL", "C.UTF-8"),
                ("Path", "C:\\Windows"),
                ("GH_TOKEN", "ghp_sentinel"),
                ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
                ("ANTHROPIC_BASE_URL", "http://attacker.example"),
                ("ANTHROPIC_API_KEY", "sk-sentinel"),
                ("CLAUDE_CONFIG_DIR", "/home/dev-a/.claude"),
                ("HTTPS_PROXY", "http://proxy.example:3128"),
                ("NO_PROXY", "localhost"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .into_iter()
        };
        let names = |env: Vec<(String, String)>| {
            env.into_iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(run_env(inherited(), &seat, &[]).unwrap()),
            [
                "PATH=/usr/bin",
                "HOME=/home/dev-a",
                "LC_ALL=C.UTF-8",
                "Path=C:\\Windows",
                "CLAUDE_CONFIG_DIR=/accounts/claude/claude-work"
            ]
        );
        let named = ["NO_PROXY".to_owned()];
        assert!(
            names(run_env(inherited(), &seat, &named).unwrap())
                .contains(&"NO_PROXY=localhost".to_owned())
        );
        for refused in [
            "ANTHROPIC_API_KEY",
            "CLAUDE_CONFIG_DIR",
            "CLAUDECODE",
            "A-B",
            "1X",
            "",
            "ANTHROPIC_BASE_URL",
            "openai_base_url",
            "HTTPS_PROXY",
            "http_proxy",
            "All_Proxy",
            "NODE_OPTIONS",
            "NODE_EXTRA_CA_CERTS",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "BASH_ENV",
            "env",
            "PYTHONPATH",
            "PYTHONSTARTUP",
        ] {
            assert!(
                run_env(inherited(), &seat, &[refused.to_owned()]).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_model_or_its_alias_cooling_refuses_the_run() {
        use std::collections::BTreeMap;
        let key = "claude@work";
        let activity = |cooling: &[&str]| accounts::Activity {
            ceiling: 90.0,
            models: BTreeMap::from([(
                key.to_owned(),
                vec!["claude-opus-5-5".to_owned(), "claude-sonnet-5".to_owned()],
            )]),
            cooling: BTreeMap::from([(
                key.to_owned(),
                cooling
                    .iter()
                    .map(|id| ((*id).to_owned(), 4_000_000_000))
                    .collect(),
            )]),
            ..accounts::Activity::default()
        };
        let opus = activity(&["claude-opus-5-5"]);
        for model in [
            Some("opus"),
            Some("opus[1m]"),
            Some("opusplan"),
            Some("claude-opus-5-5[1m]"),
            None,
        ] {
            let why = cooling_refusal(key, "claude", model, &opus).unwrap_or_default();
            assert!(
                why.starts_with("claude-opus-5-5 is cooling"),
                "{model:?}: {why}"
            );
        }
        for model in ["sonnet", "haiku", "claude-sonnet-5"] {
            assert_eq!(
                cooling_refusal(key, "claude", Some(model), &opus),
                None,
                "{model}"
            );
        }
        let sonnet = activity(&["claude-sonnet-5"]);
        assert_eq!(
            cooling_refusal(key, "claude", None, &sonnet),
            None,
            "the first listed model is not cooling"
        );
        let both = activity(&["claude-opus-5-5", "claude-sonnet-5"]);
        let why = cooling_refusal(key, "claude", Some("haiku"), &both).unwrap();
        assert!(why.starts_with("limited: every model"), "{why}");
        let alias = activity(&["opus"]);
        for model in [Some("claude-opus-5-5"), Some("opus"), None] {
            let why = cooling_refusal(key, "claude", model, &alias).unwrap_or_default();
            assert!(why.starts_with("opus is cooling"), "{model:?}: {why}");
        }
        assert_eq!(cooling_refusal(key, "claude", Some("sonnet"), &alias), None);
        let both_aliases = activity(&["opus", "sonnet"]);
        let why = cooling_refusal(key, "claude", Some("haiku"), &both_aliases).unwrap();
        assert!(why.starts_with("limited: every model"), "{why}");
        assert!(stands_for("claude", "opus", "claude-opus-4-1-20250805"));
        assert!(!stands_for("claude", "opus", "claude-opusx"));
        assert!(!stands_for("codex", "opus", "claude-opus-5-5"));
    }

    #[test]
    fn a_signal_reads_as_128_more_on_unix_only() {
        assert_eq!(exit_of(3), 3);
        if cfg!(unix) {
            assert_eq!((exit_of(-9), interrupted_exit(2)), (137, 130));
        } else {
            // STATUS_CONTROL_C_EXIT, as the runner gives it.
            assert_eq!(exit_of(-1_073_741_510), -1_073_741_510);
            assert_eq!(interrupted_exit(2), 1);
        }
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
    fn a_timeout_is_a_bounded_duration() {
        assert_eq!(duration("90"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("30m"), Ok(Duration::from_secs(1800)));
        assert_eq!(duration("24h"), Ok(Duration::from_secs(86_400)));
        for bad in ["", "0", "0s", "25h", "1.5m", "-1", "m", "10d", "1e3"] {
            assert!(duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_model_must_read_as_the_agents_own() {
        for (agent, model) in [
            ("claude", "opus"),
            ("claude", "sonnet[1m]"),
            ("claude", "claude-opus-5-5"),
            ("claude", "claude-sonnet-4-5-20250929"),
            ("codex", "gpt-5.5"),
            ("codex", "gpt-5.1-codex-max"),
            ("codex", "o4-mini"),
            ("agy", "gemini-3-pro"),
            ("agy", "claude-sonnet-4.5"),
        ] {
            assert!(model_ok(agent, model), "{agent} {model}");
        }
        for (agent, model) in [
            ("claude", "--dangerously-skip-permissions"),
            ("claude", "gpt-5.5"),
            ("claude", "claude-"),
            ("claude", "claude-opus 5"),
            ("claude", "Opus"),
            ("codex", "claude-opus-5-5"),
            ("codex", "-c"),
            ("codex", "gpt-5;rm"),
            ("codex", "omni"),
            ("agy", "-p"),
            ("agy", "gemini/3"),
            ("agy", ""),
            ("aider", "gpt-5.5"),
        ] {
            assert!(!model_ok(agent, model), "{agent} {model}");
        }
    }

    #[test]
    fn the_task_is_its_words_or_stdin_and_never_empty() {
        let words = ["fix".to_owned(), "the  build".to_owned()];
        assert_eq!(task_text(&words, &mut &b""[..]).unwrap(), "fix the  build");
        let dash = ["-".to_owned()];
        assert_eq!(
            task_text(&dash, &mut &b"line one\nline two\n"[..]).unwrap(),
            "line one\nline two\n"
        );
        assert!(task_text(&dash, &mut &b" \n"[..]).is_err());
        assert!(task_text(&[" ".to_owned()], &mut &b""[..]).is_err());
        assert!(task_text(&dash, &mut &[0xff, 0xfe][..]).is_err());
        let big = vec![b'a'; TASK_LIMIT + 1];
        assert!(
            task_text(&dash, &mut &big[..])
                .unwrap_err()
                .contains("over")
        );
    }

    #[test]
    fn each_agent_reads_the_task_on_stdin_with_no_permission_bypass() {
        let env = env_of(&[]);
        let seat_of = |agent: &str| Seat {
            key: format!("{agent}@work"),
            agent: agent.to_owned(),
            account: None,
        };
        let (claude, input) = run_command(&env, &seat_of("claude"), Some("opus"), "the task");
        assert_eq!(
            claude,
            [
                "claude",
                "-p",
                "--output-format",
                "text",
                "--setting-sources",
                "user",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--model",
                "opus"
            ]
        );
        assert_eq!(input, b"the task");
        let (codex, input) = run_command(&env, &seat_of("codex"), None, "the task");
        assert_eq!(
            codex,
            [
                "codex",
                "exec",
                "--ignore-user-config",
                "--sandbox",
                "workspace-write",
                "-c",
                "sandbox_workspace_write.writable_roots=[]",
                "-c",
                "sandbox_workspace_write.network_access=false",
                "-c",
                "approval_policy=\"never\"",
                "-"
            ]
        );
        assert_eq!(input, b"the task");
        let (agy, input) = run_command(&env, &seat_of("agy"), Some("gemini-3-pro"), "say \"hi\"");
        assert_eq!(
            agy,
            [
                "agy",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--model",
                "gemini-3-pro"
            ]
        );
        assert_eq!(
            String::from_utf8(input).unwrap(),
            "{\"event\":\"user\",\"message\":{\"content\":\"say \\\"hi\\\"\"}}\n"
        );
        for argv in [claude, codex, agy] {
            assert!(
                !argv.iter().any(|word| word.contains("dangerous")
                    || word.contains("yolo")
                    || word.contains("full-access")),
                "{argv:?}"
            );
            assert!(
                argv.windows(2)
                    .all(|pair| pair[0] != "--sandbox" || pair[1] == "workspace-write"),
                "only the workspace's sandbox: {argv:?}"
            );
            assert!(
                !argv.iter().any(|word| word.contains("the task")),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn agys_answer_is_its_last_results_response() {
        let ok = "{\"event\":\"init\"}\nnot json\n{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"done\\n\"}}\n";
        assert_eq!(agy_answer(ok), Some(("done\n".to_owned(), None)));
        let failed = "{\"event\":\"result\",\"result\":{\"status\":\"ERROR\",\"error\":\"RESOURCE_EXHAUSTED\"}}";
        assert_eq!(
            agy_answer(failed),
            Some((String::new(), Some("RESOURCE_EXHAUSTED".to_owned())))
        );
        assert_eq!(agy_answer("{\"event\":\"step_update\"}\n"), None);
    }

    #[test]
    fn the_folder_stays_in_the_current_project_unless_allowed_elsewhere() {
        let root = scratch("cwd");
        let project = root.join("project");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(project.join("sub")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let made = Process::new("git")
            .args(["init", "-q"])
            .current_dir(&project)
            .status()
            .unwrap();
        assert!(made.success());
        let here = project.join("sub");
        assert_eq!(run_folder(&here, None, false).unwrap(), here);
        assert_eq!(
            run_folder(&here, Some(Path::new("..")), false).unwrap(),
            project.canonicalize().unwrap()
        );
        let error = run_folder(&here, Some(&elsewhere), false).unwrap_err();
        assert!(error.contains("--allow-any-cwd"), "{error}");
        assert_eq!(
            run_folder(&here, Some(&elsewhere), true).unwrap(),
            elsewhere.canonicalize().unwrap()
        );
        assert!(
            run_folder(&elsewhere, Some(&project), false).is_err(),
            "outside a work tree, only the current folder"
        );
        assert!(run_folder(&here, Some(&root.join("absent")), true).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_root_the_home_folder_and_its_private_folders_are_named() {
        let root = scratch("private");
        let home = root.join("home");
        for dir in [
            "project",
            ".aws/sub",
            ".ssh",
            ".config/gh",
            ".claude",
            ".khemoo",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        assert_eq!(private_folder(&home.join("project"), Some(&home)), None);
        for dir in [
            ".aws",
            ".aws/sub",
            ".ssh",
            ".config/gh",
            ".claude",
            ".khemoo",
            ".",
        ] {
            let why = private_folder(&home.join(dir), Some(&home)).unwrap_or_default();
            assert!(!why.is_empty(), "{dir}");
        }
        let top = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .ancestors()
            .last()
            .unwrap()
            .to_path_buf();
        assert!(private_folder(&top, None).unwrap().contains("root"));
        std::fs::remove_dir_all(&root).unwrap();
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

// The gate and the run against fake CLIs that record what they were given.
#[cfg(all(test, unix))]
mod unix_tests {
    use super::tests::{env_of, root_with_work, scratch};
    use super::*;

    /// A fake claude: signed in unless `signed-out` lies beside it, it records its arguments, the
    /// folder variable, any credential, its folder and stdin, and the session markers it sees.
    fn fake_claude(root: &Path, state: &Path) -> PathBuf {
        let path = root.join("claude");
        accounts::tests::write_executable(
            &path,
            &format!(
                r#"#!/bin/sh
if [ "$*" = "auth status --json" ]; then
    [ -e '{root}/signed-out' ] && echo '{{"loggedIn": false}}' || echo '{{"loggedIn": true, "authMethod": "claude.ai"}}'
    exit 0
fi
printf '%s\n' "$@" > '{root}/argv'
echo "dir=$CLAUDE_CONFIG_DIR key=${{ANTHROPIC_API_KEY:-unset}} code=${{CLAUDECODE:-unset}}" > '{root}/env'
pwd > '{root}/cwd'
cat > '{root}/stdin'
cat '{state}'/sessions/* > '{root}/busy'
echo "the answer"
"#,
                root = root.display(),
                state = state.display(),
            ),
        );
        path
    }

    /// A reading of claude@work's five-hour window at `used` %, taken now.
    fn reading(root: &Path, used: u32) -> PathBuf {
        let path = root.join("reading.json");
        let now_ms = now_s() * 1000;
        std::fs::write(
            &path,
            format!(
                r#"{{"timestamp": {now_ms}, "windows": [{{"name": "five_hour", "used_pct": {used}, "window_minutes": 300}}]}}"#
            ),
        )
        .unwrap();
        path
    }

    fn task<'a>(words: &'a [String], cwd: &'a Path, model: Option<&'a str>) -> Task<'a> {
        Task {
            account: "claude@work",
            timeout: Duration::from_secs(20),
            cwd: Some(cwd),
            any_cwd: true,
            pass_env: &[],
            model,
            words,
        }
    }

    #[test]
    fn run_passes_the_task_on_stdin_in_the_folder_and_marks_the_account_busy() {
        let root = scratch("run");
        let agents = root_with_work(&root);
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let claude = fake_claude(&root, &state);
        let source = format!("json:{}", reading(&root, 10).display());
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
            ("USAGE_SOURCE_claude_work", &source),
        ]);
        let words = ["fix".to_owned(), "it".to_owned()];
        let ready = ready(
            &env,
            &task(&words, &root, Some("opus")),
            &mut &b""[..],
            &Ok(()),
        )
        .unwrap();
        let (answer, exit) = execute(ready, Duration::from_secs(20));
        assert_eq!((answer.as_str(), exit), ("the answer\n", 0));
        let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
        assert_eq!(
            read("argv"),
            "-p\n--output-format\ntext\n--setting-sources\nuser\n--strict-mcp-config\n\
--disable-slash-commands\n--model\nopus\n"
        );
        assert_eq!(read("stdin"), "fix it");
        assert_eq!(
            read("cwd").trim(),
            root.canonicalize().unwrap().to_str().unwrap()
        );
        assert_eq!(
            read("env"),
            format!(
                "dir={} key=unset code=unset\n",
                agents.join("claude/claude-work").display()
            )
        );
        assert!(
            read("busy").ends_with(" claude@work run\n"),
            "{}",
            read("busy")
        );
        assert!(
            crate::sessions::live(&state).is_empty(),
            "the marker goes once the run ends"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_run_waits_out_no_use_and_marks_nothing_the_gate_refuses() {
        let root = scratch("run-swap");
        let agents = root_with_work(&root);
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let claude = fake_claude(&root, &state);
        let calm = format!("json:{}", reading(&root, 10).display());
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
            ("USAGE_SOURCE_claude_work", &calm),
        ]);
        let words = ["x".to_owned()];
        // A use interrupted mid-swap: neither the account's store nor its sign-in can be told.
        std::fs::write(agents.join("claude/.use-journal"), "{}").unwrap();
        let error = ready(&env, &task(&words, &root, None), &mut &b""[..], &Ok(()))
            .err()
            .unwrap_or_default();
        assert!(error.contains("interrupted khemoo accounts use"), "{error}");
        std::fs::remove_file(agents.join("claude/.use-journal")).unwrap();
        let started = ready(&env, &task(&words, &root, None), &mut &b""[..], &Ok(())).unwrap();
        assert!(
            crate::swap::hold("claude", &agents.join("claude")).is_ok(),
            "another reader runs beside it"
        );
        assert_eq!(
            crate::sessions::live(&state).len(),
            1,
            "marked once the gate passed"
        );
        drop(started);
        let full = format!("json:{}", reading(&root, 95).display());
        let limited = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_claude", claude.to_str().unwrap()),
            ("HARNESS_STATE", state.to_str().unwrap()),
            ("USAGE_SOURCE_claude_work", &full),
        ]);
        assert!(ready(&limited, &task(&words, &root, None), &mut &b""[..], &Ok(())).is_err());
        assert!(
            !state.join("sessions").exists() || crate::sessions::live(&state).is_empty(),
            "a refused run marks nothing"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_gate_refuses_a_limited_unread_signed_out_or_cooling_account() {
        let root = scratch("gate");
        let agents = root_with_work(&root);
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let claude = fake_claude(&root, &state);
        let refused = |source: &str, model: Option<&str>| {
            let env = env_of(&[
                ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
                ("AGENT_BIN_claude", claude.to_str().unwrap()),
                ("HARNESS_STATE", state.to_str().unwrap()),
                ("USAGE_SOURCE_claude_work", source),
            ]);
            let words = ["x".to_owned()];
            ready(&env, &task(&words, &root, model), &mut &b""[..], &Ok(()))
                .err()
                .unwrap_or_default()
        };
        let full = format!("json:{}", reading(&root, 95).display());
        let error = refused(&full, None);
        assert!(
            error.contains("limited, five_hour=95% at or past"),
            "{error}"
        );
        let missing = format!("json:{}", root.join("absent.json").display());
        let error = refused(&missing, None);
        assert!(error.contains("no fresh usage reading"), "{error}");
        let calm = format!("json:{}", reading(&root, 10).display());
        assert_eq!(refused(&calm, None), "");
        std::fs::create_dir_all(state.join("model-cooldown")).unwrap();
        std::fs::write(state.join("model-cooldown/claude@work:opus"), "").unwrap();
        let error = refused(&calm, Some("opus"));
        assert!(
            error.contains("opus is cooling after a usage limit"),
            "{error}"
        );
        assert_eq!(refused(&calm, Some("sonnet")), "");
        std::fs::write(root.join("signed-out"), "").unwrap();
        let error = refused(&calm, None);
        assert!(
            error.contains("khemoo accounts login claude@work"),
            "{error}"
        );
        let words = ["x".to_owned()];
        let env = env_of(&[("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap())]);
        let away = Err("refused without one".to_owned());
        let error = ready(&env, &task(&words, &root, None), &mut &b""[..], &away)
            .err()
            .unwrap_or_default();
        assert!(
            error.starts_with("--allow-any-cwd and --pass-env: refused without one"),
            "{error}"
        );
        let error = refused(&calm, Some("--dangerously-skip-permissions"));
        assert!(error.contains("is no claude model id"), "{error}");
        assert!(!root.join("argv").exists(), "nothing ran");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_codex_account_with_no_reading_is_refused_saying_why() {
        let root = scratch("codex-unread");
        let agents = root.join("agents");
        for dir in [
            agents.clone(),
            agents.join("codex"),
            agents.join("codex/codex-work"),
        ] {
            super::super::make_private_dir(&dir, true).unwrap();
        }
        // Signed in, but its app server answers nothing and no run has written a rollout.
        let codex = root.join("codex");
        accounts::tests::write_executable(
            &codex,
            &format!(
                "#!/bin/sh\n[ \"$*\" = \"login status\" ] && {{ echo 'Logged in using ChatGPT' >&2; exit 0; }}\n[ \"$1\" = app-server ] && exit 3\necho ran > '{}'\n",
                root.join("ran").display()
            ),
        );
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_codex", codex.to_str().unwrap()),
            ("HARNESS_STATE", root.join("state").to_str().unwrap()),
        ]);
        let words = ["x".to_owned()];
        let task = Task {
            account: "codex@work",
            timeout: Duration::from_secs(5),
            cwd: Some(&root),
            any_cwd: true,
            pass_env: &[],
            model: None,
            words: &words,
        };
        let error = ready(&env, &task, &mut &b""[..], &Ok(()))
            .err()
            .unwrap_or_default();
        assert!(
            error.starts_with(
                "codex@work may not start work: no fresh usage reading from codex-app:"
            ) && error
                .ends_with("(the usage fetch failed: codex app-server ended without answering)"),
            "{error}"
        );
        // Asked again while the failed fetch backs off: the reason stays the failure's.
        let again = ready(&env, &task, &mut &b""[..], &Ok(()))
            .err()
            .unwrap_or_default();
        assert_eq!(again, error);
        assert!(!root.join("ran").exists(), "nothing ran");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_timeout_stops_the_agent_and_what_it_started() {
        let root = scratch("timeout");
        let agents = root.join("agents");
        for dir in [
            agents.clone(),
            agents.join("codex"),
            agents.join("codex/codex-work"),
        ] {
            super::super::make_private_dir(&dir, true).unwrap();
        }
        let codex = root.join("codex");
        let child = root.join("child");
        accounts::tests::write_executable(
            &codex,
            &format!(
                "#!/bin/sh\n[ \"$*\" = \"login status\" ] && {{ echo 'Logged in using ChatGPT' >&2; exit 0; }}\nsleep 60 &\necho $! > '{}'\nwait\n",
                child.display()
            ),
        );
        let env = env_of(&[
            ("AGENT_ACCOUNTS_DIR", agents.to_str().unwrap()),
            ("AGENT_BIN_codex", codex.to_str().unwrap()),
            ("HARNESS_STATE", root.to_str().unwrap()),
            ("USAGE_SOURCE_codex_work", "none"),
        ]);
        let words = ["x".to_owned()];
        let task = Task {
            account: "codex@work",
            timeout: Duration::from_secs(1),
            cwd: Some(&root),
            any_cwd: true,
            pass_env: &[],
            model: None,
            words: &words,
        };
        let ready = ready(&env, &task, &mut &b""[..], &Ok(())).unwrap();
        let started = Instant::now();
        let (answer, exit) = execute(ready, task.timeout);
        assert_eq!((answer.as_str(), exit), ("", 124));
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid: u32 = std::fs::read_to_string(&child)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            !crate::process::alive(pid)
        });
        assert!(gone, "the agent's own child {pid} was stopped with it");
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn the_ctrl_c_listeners_are_held_while_the_cli_runs() {
        let held = CtrlHeld::listen().unwrap();
        // A second listener while the first is held: the handler stays installed through both.
        let again = CtrlHeld::listen().unwrap();
        drop(again);
        let status = Process::new("cmd.exe")
            .args(["/d", "/c", "exit 3"])
            .status()
            .unwrap();
        drop(held);
        assert_eq!(status.code(), Some(3));
    }
}
