//! `khemoo accounts use`: makes an enrolled account the default sign-in of its agent's CLI, the one
//! the owner's own `claude`, `codex` and `agy` read, sessions already running included.
//!
//! A sign-in lives in exactly one store at a time. `use X` moves X's sign-in from its account's
//! store into the agent's default store, and moves the sign-in the default store held back into
//! the store of the account `<root>/<agent>/.default` names ([`crate::accounts::DEFAULT_MARKER`]),
//! so no store is ever overwritten and no refresh token is ever held twice: one that is renewed in
//! one place would leave the other copy dead, since renewing spends it. Each step replaces a whole
//! store atomically, under the locks the agent's CLI itself takes around its own writes, and a
//! journal beside the marker lets a swap that was interrupted be completed or rolled back by the
//! next run.
//!
//! What moves is never read for more than its shape, printed, logged or passed in an argument:
//! security(1) takes it on stdin, and the journal keeps only a SHA-256 of each moved value, to
//! tell after an interruption which value a store holds.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::accounts::{self, DEFAULT_MARKER};
use crate::usage::Lookup;

/// Beside the marker: the swap under way, until it is complete.
const JOURNAL: &str = ".use-journal";
/// Beside the marker: held by the one `khemoo accounts use` that may move the agent's sign-ins.
const SWAP_LOCK: &str = ".use.lock";
/// A stored sign-in larger than this is not one.
const SIGN_IN_LIMIT: u64 = 1 << 20;
/// Claude Code's own Keychain reads time out after about this long; a Keychain that takes longer is
/// one this does not wait on while it holds Claude Code's locks.
const SECURITY_TIMEOUT: Duration = Duration::from_secs(5);
/// agy's store holds no lock while it is read or written, so it is given longer than Claude
/// Code's: a keyring asked over D-Bus may be slow to answer.
const ASKING_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the agents' locks are waited for, all of them together.
const LOCK_WAIT: Duration = Duration::from_secs(5);
/// How long another `khemoo accounts use` is waited for.
const SWAP_WAIT: Duration = Duration::from_secs(3);
/// After the swap lock is taken, ticks that read `harness accounts env` just before are given this
/// long to record themselves, so the second look for live ticks sees them.
const SETTLE: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 2 });
/// `security -i` reads a line into a 4096-byte buffer, and a longer one is cut mid-argument.
const SECURITY_LINE_LIMIT: usize = 4096 - 64;
/// What `security find-generic-password` and `delete-generic-password` exit with when there is no
/// such item.
const SECURITY_NOT_FOUND: i32 = 44;
/// Claude Code's default Keychain item on macOS.
const CLAUDE_SERVICE: &str = "Claude Code-credentials";
/// agy's one sign-in in the OS keyring, and the file it keeps instead where it uses no keyring.
const AGY_SERVICE: &str = "gemini";
const AGY_USER: &str = "antigravity";
const AGY_LABEL: &str = "Password for 'antigravity' on 'gemini'";
/// The file an agy account's sign-in is kept in while another one's is agy's.
const AGY_SAVED: &str = "oauth-token";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Mac,
    Linux,
    Windows,
}

impl Os {
    pub const HOST: Self = if cfg!(target_os = "macos") {
        Self::Mac
    } else if cfg!(windows) {
        Self::Windows
    } else {
        Self::Linux
    };
}

/// What the stores depend on: the OS, the home folder and the tools that reach the keyrings, and
/// the variables of the owner's environment that move the CLIs' default stores.
pub struct Host {
    pub os: Os,
    pub home: PathBuf,
    /// The account of Claude Code's Keychain items: `$USER`, as Claude Code takes it.
    pub user: String,
    pub security: String,
    pub secret_tool: String,
    pub gdbus: String,
    /// What the environment gives the variables below, set or not.
    pub claude_config_dir: Option<String>,
    pub secure_storage: Option<String>,
    pub codex_home: Option<String>,
    pub credman: bool,
    pub agy_file_only: bool,
    /// The configs an administrator may set Codex's store in, which outrank the user's:
    /// `/etc/codex/{requirements,managed_config,config}.toml`, or `requirements.toml` and
    /// `config.toml` under `%ProgramData%\OpenAI\Codex`.
    pub codex_managed: Vec<PathBuf>,
    /// Whether a session bus is there to reach Linux's Secret Service over.
    pub session_bus: bool,
}

impl Host {
    /// The host this runs on, from the environment. The keyring tools are the system's own; a
    /// debug build, which the tests run, takes a stand-in for each from `KHEMOO_TEST_SECURITY` and
    /// `KHEMOO_TEST_SECRET_TOOL` and `KHEMOO_TEST_GDBUS`, so no test reaches the owner's keyring.
    pub fn of_this() -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok();
        let home = var(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .filter(|home| Path::new(home).is_absolute())
            .ok_or("no absolute HOME to find the default sign-ins under")?;
        let user = var("USER")
            .filter(|user| !user.is_empty())
            .or_else(login_name)
            .ok_or("no USER to name Claude Code's Keychain items by")?;
        user_name(&user)?;
        Ok(Self {
            os: Os::HOST,
            home: PathBuf::from(home),
            user,
            security: stand_in("KHEMOO_TEST_SECURITY", "/usr/bin/security"),
            secret_tool: stand_in("KHEMOO_TEST_SECRET_TOOL", "/usr/bin/secret-tool"),
            gdbus: stand_in("KHEMOO_TEST_GDBUS", "/usr/bin/gdbus"),
            claude_config_dir: var("CLAUDE_CONFIG_DIR"),
            secure_storage: var("CLAUDE_SECURESTORAGE_CONFIG_DIR"),
            codex_home: var("CODEX_HOME"),
            credman: var("CLAUDE_CODE_FORCE_WINDOWS_CREDMAN").is_some_and(|v| !v.is_empty()),
            agy_file_only: var("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
                .is_some_and(|v| !matches!(v.trim(), "" | "0" | "false" | "no")),
            codex_managed: if cfg!(windows) {
                let data = PathBuf::from(
                    var("ProgramData").unwrap_or_else(|| r"C:\ProgramData".to_owned()),
                )
                .join(r"OpenAI\Codex");
                vec![data.join("requirements.toml"), data.join("config.toml")]
            } else {
                ["requirements.toml", "managed_config.toml", "config.toml"]
                    .map(|name| Path::new("/etc/codex").join(name))
                    .to_vec()
            },
            session_bus: var("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
                || var("XDG_RUNTIME_DIR").is_some_and(|dir| Path::new(&dir).join("bus").exists()),
        })
    }
}

/// Refuses a `$USER` that is no user name: it goes on a line security(1) reads as commands, where
/// a newline would start another.
fn user_name(user: &str) -> Result<(), String> {
    if !user.is_empty()
        && user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._@-".contains(&byte))
    {
        Ok(())
    } else {
        Err(format!(
            "USER '{}' is not a user name of A-Z, a-z, 0-9 and ._@-",
            user.escape_debug()
        ))
    }
}

#[cfg(unix)]
fn login_name() -> Option<String> {
    nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|user| user.name)
}

#[cfg(not(unix))]
fn login_name() -> Option<String> {
    None
}

fn stand_in(key: &str, real: &str) -> String {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var(key).ok().filter(|path| !path.is_empty()) {
        return path;
    }
    #[cfg(not(debug_assertions))]
    let _ = key;
    // A unit test that forgets its stand-in fails rather than reach the owner's keyring.
    if cfg!(test) {
        "/nonexistent/stand-in".to_owned()
    } else {
        real.to_owned()
    }
}

/// A stored sign-in, whole. Its `Debug` never shows it.
#[derive(Clone, PartialEq, Eq)]
struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Secret {
    fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(self.0.as_bytes())
            .iter()
            .fold(String::new(), |mut hex, byte| {
                use fmt::Write as _;
                let _ = write!(hex, "{byte:02x}");
                hex
            })
    }
}

/// One place a sign-in may be kept.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Place {
    /// A macOS Keychain generic password.
    Keychain {
        service: String,
        account: String,
    },
    /// A Linux Secret Service item, through secret-tool(1).
    SecretService,
    File(PathBuf),
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Keychain { service, .. } => write!(f, "the Keychain item '{service}'"),
            Self::SecretService => write!(
                f,
                "the Secret Service item service={AGY_SERVICE} username={AGY_USER}"
            ),
            Self::File(path) => write!(f, "{}", path.display()),
        }
    }
}

impl Place {
    fn read(&self, host: &Host, timeout: Duration) -> Result<Option<Secret>, String> {
        match self {
            Self::Keychain { service, account } => {
                let ran = run_tool(
                    host,
                    &host.security,
                    &["find-generic-password", "-a", account, "-s", service, "-w"],
                    b"",
                    timeout,
                )?;
                match ran.status {
                    0 => {
                        let text = String::from_utf8(ran.stdout)
                            .map_err(|_| format!("{self} does not hold text"))?;
                        Ok(Some(Secret(
                            text.strip_suffix('\n').unwrap_or(&text).to_owned(),
                        )))
                    }
                    SECURITY_NOT_FOUND => Ok(None),
                    code => Err(format!(
                        "security could not read {self} (exit {code}): is the Keychain locked?"
                    )),
                }
            }
            Self::SecretService => {
                let ran = run_tool(
                    host,
                    &host.secret_tool,
                    &["lookup", "service", AGY_SERVICE, "username", AGY_USER],
                    b"",
                    timeout,
                )?;
                match ran.status {
                    0 if !ran.stdout.is_empty() => String::from_utf8(ran.stdout)
                        .map(|text| Some(Secret(text)))
                        .map_err(|_| format!("{self} does not hold text")),
                    // secret-tool says nothing both when there is no such item and when the one
                    // there is locked: which it is is asked without reading the secret.
                    0 | 1 if ran.stderr.trim_ascii().is_empty() => {
                        if secret_item_exists(host, timeout)? {
                            Err(format!(
                                "{self} exists but secret-tool hands nothing out: unlock the \
keyring and run this again"
                            ))
                        } else {
                            Ok(None)
                        }
                    }
                    code => Err(format!(
                        "secret-tool could not read {self} (exit {code}): is the Secret Service \
running and unlocked?"
                    )),
                }
            }
            Self::File(path) => read_file(path),
        }
    }

    /// Replaces what the place holds with `secret`, then reads it back: a write that did not land
    /// whole is an error, never taken on trust.
    fn write(&self, host: &Host, secret: &Secret, timeout: Duration) -> Result<(), String> {
        match self {
            Self::Keychain { service, account } => {
                self.fits(secret)?;
                let line = keychain_line(service, account, secret);
                let ran = run_tool(host, &host.security, &["-i"], line.as_bytes(), timeout)?;
                if ran.status != 0 {
                    return Err(format!(
                        "security could not write {self} (exit {})",
                        ran.status
                    ));
                }
            }
            Self::SecretService => {
                let label = format!("--label={AGY_LABEL}");
                let ran = run_tool(
                    host,
                    &host.secret_tool,
                    &[
                        "store",
                        &label,
                        "service",
                        AGY_SERVICE,
                        "username",
                        AGY_USER,
                    ],
                    secret.0.as_bytes(),
                    timeout,
                )?;
                if ran.status != 0 {
                    return Err(format!(
                        "secret-tool could not write {self} (exit {})",
                        ran.status
                    ));
                }
            }
            Self::File(path) => write_file(path, &secret.0)?,
        }
        match self.read(host, timeout)? {
            Some(back) if back == *secret => Ok(()),
            _ => Err(format!("{self} does not hold what was just written to it")),
        }
    }

    /// Empties the place, then checks it is empty.
    fn delete(&self, host: &Host, timeout: Duration) -> Result<(), String> {
        match self {
            Self::Keychain { service, account } => {
                let ran = run_tool(
                    host,
                    &host.security,
                    &["delete-generic-password", "-a", account, "-s", service],
                    b"",
                    timeout,
                )?;
                if ran.status != 0 && ran.status != SECURITY_NOT_FOUND {
                    return Err(format!(
                        "security could not delete {self} (exit {})",
                        ran.status
                    ));
                }
            }
            Self::SecretService => {
                run_tool(
                    host,
                    &host.secret_tool,
                    &["clear", "service", AGY_SERVICE, "username", AGY_USER],
                    b"",
                    timeout,
                )?;
            }
            Self::File(path) => match std::fs::remove_file(path) {
                Ok(()) => sync_parent(path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("{}: {error}", path.display())),
            },
        }
        match self.read(host, timeout)? {
            None => Ok(()),
            Some(_) => Err(format!("{self} still holds a sign-in after it was deleted")),
        }
    }
}

impl Place {
    /// Refuses a value this place cannot take whole without a command line: security(1) reads
    /// one line of at most [`SECURITY_LINE_LIMIT`] bytes, the value quoted in it, and prints a
    /// value back as it was stored only while every byte of it is printable ASCII (as hex
    /// otherwise, Apple's `keychain_find.c`).
    fn fits(&self, secret: &Secret) -> Result<(), String> {
        match self {
            Self::Keychain { service, account } => {
                // A control character would end the line, and what follows run as a command.
                if ![service, account]
                    .iter()
                    .all(|word| word.bytes().all(|byte| (0x20..0x7f).contains(&byte)))
                {
                    return Err(format!("{self} is named with a control character"));
                }
                if !secret.0.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
                    return Err(format!(
                        "the sign-in holds characters {self} would give back as hex: khemoo moves \
only printable ASCII through security(1)"
                    ));
                }
                // security(1) would cut a longer line mid-argument (`MAX_LINE_LEN` 4096), and on
                // its command line the sign-in would be every process's to read.
                if keychain_line(service, account, secret).len() > SECURITY_LINE_LIMIT {
                    return Err(format!(
                        "the sign-in is too long to hand security(1) on its stdin for {self}, and \
is never put on its command line"
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// The line `security -i` reads to write `secret` into an item: the value as `-w`'s quoted word,
/// as go-keyring writes it, which takes half the room `-X`'s hex would.
fn keychain_line(service: &str, account: &str, secret: &Secret) -> String {
    format!(
        "add-generic-password -U -a {} -s {} -w {}\n",
        quoted(account),
        quoted(service),
        quoted(&secret.0)
    )
}

/// Whether the Secret Service holds agy's item, locked or not, asked with its `SearchItems`, which
/// lists the items unlocked and locked by path and hands out no secret.
fn secret_item_exists(host: &Host, timeout: Duration) -> Result<bool, String> {
    let attributes = format!("{{'service': <'{AGY_SERVICE}'>, 'username': <'{AGY_USER}'>}}");
    let ran = run_tool(
        host,
        &host.gdbus,
        &[
            "call",
            "--session",
            "--dest",
            "org.freedesktop.secrets",
            "--object-path",
            "/org/freedesktop/secrets",
            "--method",
            "org.freedesktop.Secret.Service.SearchItems",
            &attributes,
        ],
        b"",
        timeout,
    )
    .map_err(|why| format!("whether agy's Secret Service item exists cannot be told: {why}"))?;
    if ran.status != 0 {
        return Err(format!(
            "whether agy's Secret Service item exists cannot be told: gdbus exited {}",
            ran.status
        ));
    }
    // `([objectpath '/…/1'], @ao [])`: an item is a path in either list.
    Ok(String::from_utf8_lossy(&ran.stdout).contains("'/"))
}

/// A value for a line of `security -i`, which splits its words as a shell does.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn read_file(path: &Path) -> Result<Option<Secret>, String> {
    read_limited(path, SIGN_IN_LIMIT)
}

fn read_limited(path: &Path, limit: u64) -> Result<Option<Secret>, String> {
    let file = match crate::regular::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let mut text = String::new();
    file.take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if text.len() as u64 > limit {
        return Err(format!(
            "{} is larger than {} MiB",
            path.display(),
            limit >> 20
        ));
    }
    Ok(Some(Secret(text)))
}

/// Claude Code's global config keeps every project's history: it grows well past a sign-in.
const CONFIG_LIMIT: u64 = 64 << 20;

/// Replaces `path` whole and durably: written owner-only to a file this creates beside it, synced,
/// then renamed over it, so a crash leaves either the old file or the new one.
fn write_file(path: &Path, text: &str) -> Result<(), String> {
    let fail = |error: std::io::Error| format!("{}: {error}", path.display());
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".khemoo-new");
    let temporary = PathBuf::from(temporary);
    // A write that died leaves its file; removing it removes a planted symlink, not its target.
    match std::fs::remove_file(&temporary) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(fail(error)),
        _ => {}
    }
    let mut file = crate::os::private(OpenOptions::new().write(true).create_new(true))
        .open(&temporary)
        .map_err(fail)?;
    // From here the file holds a sign-in: it goes whatever ends the write, an unwind included.
    let pending = Pending(Some(temporary.clone()));
    // Windows gives a new file its folder's entries; it gets its own before anything is in it.
    #[cfg(windows)]
    crate::os::set_owner_only(&temporary).map_err(fail)?;
    file.write_all(text.as_bytes()).map_err(fail)?;
    file.sync_all().map_err(fail)?;
    drop(file);
    std::fs::rename(&temporary, path).map_err(fail)?;
    pending.landed();
    sync_parent(path);
    Ok(())
}

/// A file written beside its place, removed when dropped before it is renamed there.
struct Pending(Option<PathBuf>);

impl Pending {
    fn landed(mut self) {
        self.0 = None;
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Makes a rename or removal in `path`'s folder durable, where the OS can.
fn sync_parent(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let _ = File::open(parent).and_then(|dir| dir.sync_all());
    }
    #[cfg(not(unix))]
    let _ = path;
}

struct Ran {
    status: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs a keyring tool with `input` on its stdin and the few variables it needs: its home, the
/// session bus Linux's Secret Service is reached over, and the system's PATH. One that outlives
/// `timeout` is stopped and is an error.
fn run_tool(
    host: &Host,
    program: &str,
    args: &[&str],
    input: &[u8],
    timeout: Duration,
) -> Result<Ran, String> {
    let name = Path::new(program).file_name().map_or_else(
        || program.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &host.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for kept in [
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "USER",
        "LOGNAME",
    ] {
        if let Some(value) = std::env::var_os(kept) {
            command.env(kept, value);
        }
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .spawn()
        .map_err(|error| format!("{name}: {error}"))?;
    let mut stdin = child.stdin.take();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        if let Some(stdin) = stdin.as_mut() {
            let _ = stdin.write_all(&input);
        }
    });
    // Each pipe is read on a thread of its own, chunk by chunk, so what the tool wrote is had
    // once it ends even while a process forked elsewhere meanwhile keeps a copy of the pipe open.
    let reader = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        let (sent, got) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let Some(mut pipe) = pipe else {
                return;
            };
            let mut chunk = vec![0u8; 8192];
            let mut total = 0u64;
            while let Ok(count @ 1..) = pipe.read(&mut chunk) {
                total += count as u64;
                if total > SIGN_IN_LIMIT || sent.send(chunk[..count].to_vec()).is_err() {
                    return;
                }
            }
        });
        got
    };
    let stdout = reader(
        child
            .stdout
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>),
    );
    let stderr = reader(
        child
            .stderr
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>),
    );
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                #[cfg(unix)]
                if let Some(pid) = i32::try_from(child.id())
                    .ok()
                    .and_then(rustix::process::Pid::from_raw)
                {
                    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{name} {} did not answer within {} s",
                    args.first().unwrap_or(&""),
                    timeout.as_secs()
                ));
            }
            Err(error) => return Err(format!("{name}: {error}")),
        }
    };
    let drained = Instant::now() + DRAIN_GRACE;
    let drain = |got: std::sync::mpsc::Receiver<Vec<u8>>| {
        let mut kept = Vec::new();
        while let Ok(chunk) = got.recv_timeout(drained.saturating_duration_since(Instant::now())) {
            kept.extend(chunk);
        }
        kept
    };
    let ran = Ran {
        status: status.code().unwrap_or(-1),
        stdout: drain(stdout),
        stderr: drain(stderr),
    };
    // The writer gives up once the tool has ended: its stdin's other end is closed then.
    drop(writer);
    Ok(ran)
}

/// How long a tool's output may stay open after it ended.
const DRAIN_GRACE: Duration = Duration::from_secs(1);

/// A lock an agent's CLI takes around its own writes of a store.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LockSpec {
    /// Claude Code's: a directory whose making is the lock (npm's proper-lockfile).
    Dir(PathBuf),
    /// Codex's: an advisory lock on a file.
    File(PathBuf),
}

/// The locks taken, given back in the reverse order when dropped. Each directory is kept marked as
/// held meanwhile, as proper-lockfile's holder does, so no Claude Code takes it for one a dead
/// process left; one that is no longer the directory this made, taken over all the same, is left
/// to its new holder.
struct Held {
    since: Instant,
    dirs: Vec<(PathBuf, Option<u64>)>,
    files: Vec<File>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    toucher: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(toucher) = self.toucher.take() {
            let _ = toucher.join();
        }
        for (dir, made) in self.dirs.iter().rev() {
            if identity(dir) == *made {
                let _ = std::fs::remove_dir(dir);
            }
        }
        self.files.clear();
    }
}

/// What tells the directory this made from one made in its place after: its inode, on Unix.
fn identity(dir: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(dir).ok().map(|meta| meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

/// Dates a lock directory now.
fn touch(dir: &Path) {
    #[cfg(unix)]
    let opened = File::open(dir);
    // Write-attributes access, and backup semantics, without which no directory opens.
    #[cfg(windows)]
    let opened = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .access_mode(0x100)
            .custom_flags(0x0200_0000)
            .open(dir)
    };
    if let Ok(file) = opened {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

/// How often a held lock directory is dated again: proper-lockfile's holders do so every 5 s.
const TOUCH_EVERY: Duration = Duration::from_secs(2);

/// Whether a lock directory left by a process that died may be taken over.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stale {
    Wait,
    /// As Claude Code takes one over: when it is older than a minute, its holder's dating of it
    /// every few seconds having stopped. Only completing an interrupted swap does, since a swap
    /// that died mid-way may have left its own.
    TakeOver,
}

/// Claude Code's credential locks are stale past a minute (proper-lockfile's `stale: 60000`).
const STALE_AFTER: Duration = Duration::from_secs(60);

fn left_by_the_dead(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age > STALE_AFTER)
}

/// Takes `specs` in order, waiting at most [`LOCK_WAIT`] for all of them. A lock left by a process
/// that died is never taken over: Claude Code takes its own over after a minute.
fn take_locks(specs: &[LockSpec], stale: Stale) -> Result<Held, String> {
    let deadline = Instant::now() + LOCK_WAIT;
    let mut held = Held {
        since: Instant::now(),
        dirs: Vec::new(),
        files: Vec::new(),
        stop: std::sync::Arc::default(),
        toucher: None,
    };
    for spec in specs {
        match spec {
            LockSpec::Dir(path) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|error| format!("{}: {error}", parent.display()))?;
                }
                loop {
                    match std::fs::create_dir(path) {
                        Ok(()) => break,
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            if stale == Stale::TakeOver && left_by_the_dead(path) {
                                // Removed only while empty, as an empty directory is the lock.
                                let _ = std::fs::remove_dir(path);
                                continue;
                            }
                            if Instant::now() >= deadline {
                                return Err(format!(
                                    "{} is held: Claude Code is renewing or saving a sign-in; \
retry in a few seconds. One older than a minute was left by a process that died: with no claude \
running on that store, remove it (rmdir) and retry",
                                    path.display()
                                ));
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        Err(error) => return Err(format!("{}: {error}", path.display())),
                    }
                }
                held.dirs.push((path.clone(), identity(path)));
            }
            LockSpec::File(path) => {
                let file = crate::os::private_nonblocking(
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false),
                )
                .open(path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
                loop {
                    match file.try_lock() {
                        Ok(()) => break,
                        Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(std::fs::TryLockError::WouldBlock) => {
                            return Err(format!(
                                "{} is held: Codex is saving a sign-in; retry in a few seconds",
                                path.display()
                            ));
                        }
                        Err(std::fs::TryLockError::Error(error)) => {
                            return Err(format!("{}: {error}", path.display()));
                        }
                    }
                }
                held.files.push(file);
            }
        }
    }
    if !held.dirs.is_empty() {
        let dirs: Vec<PathBuf> = held.dirs.iter().map(|(dir, _)| dir.clone()).collect();
        let stop = held.stop.clone();
        held.toucher = Some(std::thread::spawn(move || {
            let mut since = Instant::now();
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(50));
                if since.elapsed() >= TOUCH_EVERY {
                    for dir in &dirs {
                        touch(dir);
                    }
                    since = Instant::now();
                }
            }
        }));
    }
    Ok(held)
}

/// Where one sign-in is kept: the places its CLI reads, in its order, and the locks its CLI takes.
#[derive(Debug)]
struct Store {
    places: Vec<Place>,
    /// Where a sign-in goes when no place holds one.
    write_to: usize,
    /// Taken before any of the agent's locks are: those its CLI holds across a renewal.
    outer: Vec<LockSpec>,
    /// Taken last: those its CLI holds only while it writes.
    inner: Vec<LockSpec>,
    timeout: Duration,
}

impl Store {
    /// The place that holds a sign-in and what it holds, or none. Two places holding one each are
    /// refused: the CLI uses the first, and the other may be an older sign-in no one should lose.
    fn read(&self, host: &Host) -> Result<Option<(usize, Secret)>, String> {
        let mut found = None;
        for (at, place) in self.places.iter().enumerate() {
            if let Some(secret) = place.read(host, self.timeout)? {
                if let Some((first, _)) = found {
                    return Err(format!(
                        "both {} and {place} hold a sign-in, and its CLI uses only the first: move \
the second aside, keeping it, and run this again",
                        self.places[first]
                    ));
                }
                found = Some((at, secret));
            }
        }
        Ok(found)
    }

    fn describe(&self) -> String {
        self.places
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" or ")
    }
}

fn claude_dir_locks(dir: &Path) -> (Vec<LockSpec>, Vec<LockSpec>) {
    let mut legacy = dir.as_os_str().to_owned();
    legacy.push(".lock");
    (
        vec![
            LockSpec::Dir(dir.join(".oauth_refresh.lock")),
            LockSpec::Dir(PathBuf::from(legacy)),
        ],
        vec![LockSpec::Dir(dir.join(".storage-write.lock"))],
    )
}

fn codex_dir_locks(dir: &Path) -> Vec<LockSpec> {
    vec![
        LockSpec::File(dir.join("auth.lock")),
        LockSpec::File(dir.join("auth.json.lock")),
    ]
}

/// Refuses a Codex folder whose `auth.json` is not its store: one its config.toml or a managed
/// config ([`Host::codex_managed`]) keeps in the OS keyring, and one that is a symlink, beside
/// whose target Codex takes its lock.
fn codex_file_store(host: &Host, dir: &Path) -> Result<(), String> {
    let auth = dir.join("auth.json");
    if std::fs::symlink_metadata(&auth).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(format!(
            "{} is a symlink, and Codex locks the file it names: khemoo moves only a file",
            auth.display()
        ));
    }
    for config in std::iter::once(dir.join("config.toml")).chain(host.codex_managed.iter().cloned())
    {
        codex_file_config(&config)?;
    }
    Ok(())
}

/// Refuses a Codex config that keeps the sign-in in the OS keyring: then `auth.json` is not its
/// store. Any line that sets `cli_auth_credentials_store` to other than `file`, in any table, is
/// refused.
fn codex_file_config(config: &Path) -> Result<(), String> {
    let text = match crate::regular::open(config) {
        Ok(file) => {
            let mut text = String::new();
            file.take(SIGN_IN_LIMIT)
                .read_to_string(&mut text)
                .map_err(|error| format!("{}: {error}", config.display()))?;
            text
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("{}: {error}", config.display())),
    };
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "cli_auth_credentials_store"
        {
            let value = value.split('#').next().unwrap_or_default().trim();
            if value != "\"file\"" && value != "'file'" {
                return Err(format!(
                    "{} sets cli_auth_credentials_store = {value}: Codex then keeps the sign-in in \
the OS keyring, which khemoo does not move; only \"file\" is moved",
                    config.display()
                ));
            }
        }
    }
    Ok(())
}

/// The store the agent's own CLI reads when started plainly by the owner.
fn default_store(host: &Host, agent: &str) -> Result<Store, String> {
    let home = &host.home;
    match agent {
        "claude" => {
            let dir = home.join(".claude");
            if host.os == Os::Windows && host.credman {
                return Err(
                    "CLAUDE_CODE_FORCE_WINDOWS_CREDMAN keeps Claude Code's sign-in in the \
Credential Manager, which khemoo does not move"
                        .to_owned(),
                );
            }
            if let Some(set) = host
                .claude_config_dir
                .as_deref()
                .filter(|set| !set.is_empty())
                && (host.os == Os::Mac || Path::new(set) != dir)
            {
                return Err(format!(
                    "CLAUDE_CONFIG_DIR is set to {set} here, so the default sign-in is not the \
one khemoo moves: unset it and run this again"
                ));
            }
            if host
                .secure_storage
                .as_deref()
                .is_some_and(|set| !set.is_empty())
            {
                return Err(
                    "CLAUDE_SECURESTORAGE_CONFIG_DIR is set here, so the default sign-in is \
not the one khemoo moves: unset it and run this again"
                        .to_owned(),
                );
            }
            let file = Place::File(dir.join(".credentials.json"));
            let places = if host.os == Os::Mac {
                vec![
                    Place::Keychain {
                        service: CLAUDE_SERVICE.to_owned(),
                        account: host.user.clone(),
                    },
                    file,
                ]
            } else {
                vec![file]
            };
            let (outer, inner) = claude_dir_locks(&dir);
            Ok(Store {
                places,
                write_to: 0,
                outer,
                inner,
                timeout: SECURITY_TIMEOUT,
            })
        }
        "codex" => {
            let dir = home.join(".codex");
            if let Some(set) = host.codex_home.as_deref().filter(|set| !set.is_empty())
                && Path::new(set) != dir
            {
                return Err(format!(
                    "CODEX_HOME is set to {set} here, so the default sign-in is not the one khemoo \
moves: unset it and run this again"
                ));
            }
            codex_file_store(host, &dir)?;
            Ok(Store {
                places: vec![Place::File(dir.join("auth.json"))],
                write_to: 0,
                outer: codex_dir_locks(&dir),
                inner: Vec::new(),
                timeout: SECURITY_TIMEOUT,
            })
        }
        "agy" => {
            if host.os == Os::Windows {
                return Err(
                    "agy keeps its sign-in in the Windows Credential Manager, which khemoo does \
not write: its API needs calls this crate forbids as unsafe, and cmdkey takes the secret on its \
command line; switch agy accounts inside agy"
                        .to_owned(),
                );
            }
            // agy-acc names a second file agy may keep; which of them agy reads then is unknown.
            let mirror = home.join(".gemini/jetski-standalone-oauth-token");
            if std::fs::symlink_metadata(&mirror).is_ok() {
                return Err(format!(
                    "{} exists, and which of agy's stores holds its sign-in is then unknown: \
khemoo moves none of them",
                    mirror.display()
                ));
            }
            let cli = home.join(".gemini/antigravity-cli");
            let file = Place::File(cli.join("antigravity-oauth-token"));
            // agy 1.6 keeps its sign-in in the file with no session bus to reach the Secret
            // Service, and once it has found the keyring out of reach, which it marks.
            let unreachable =
                std::fs::symlink_metadata(cli.join("cache/antigravity-keyring-unavailable"))
                    .is_ok();
            let (places, write_to) = match (host.agy_file_only, host.os) {
                (true, _) => (vec![file], 0),
                (false, Os::Mac) => (
                    vec![
                        Place::Keychain {
                            service: AGY_SERVICE.to_owned(),
                            account: AGY_USER.to_owned(),
                        },
                        file,
                    ],
                    0,
                ),
                (false, _) if !host.session_bus => (vec![file], 0),
                (false, _) => (vec![Place::SecretService, file], usize::from(unreachable)),
            };
            Ok(Store {
                places,
                write_to,
                outer: Vec::new(),
                inner: Vec::new(),
                timeout: ASKING_TIMEOUT,
            })
        }
        _ => Err(format!("{agent} has no default sign-in khemoo moves")),
    }
}

/// The store of an account folder: what Claude Code or Codex reads with the folder as its
/// variable, and for agy the file `khemoo accounts use` keeps the account's sign-in in. A sign-in
/// moved into a Claude folder goes to its `.credentials.json`, which Claude Code reads when the
/// folder has no Keychain item and moves into one on its next write: the item's name and format
/// are Claude Code's own to choose.
fn account_store(host: &Host, agent: &str, dir: &Path) -> Result<Store, String> {
    match agent {
        "claude" => {
            if host.os == Os::Windows && host.credman {
                return Err(
                    "CLAUDE_CODE_FORCE_WINDOWS_CREDMAN keeps Claude Code's sign-in in the \
Credential Manager, which khemoo does not move"
                        .to_owned(),
                );
            }
            let file = Place::File(dir.join(".credentials.json"));
            let (places, write_to) = if host.os == Os::Mac {
                let keychain = Place::Keychain {
                    service: crate::khemoo::keychain_service(dir),
                    account: host.user.clone(),
                };
                (vec![keychain, file], 1)
            } else {
                (vec![file], 0)
            };
            let (outer, inner) = claude_dir_locks(dir);
            Ok(Store {
                places,
                write_to,
                outer,
                inner,
                timeout: SECURITY_TIMEOUT,
            })
        }
        "codex" => {
            codex_file_store(host, dir)?;
            Ok(Store {
                places: vec![Place::File(dir.join("auth.json"))],
                write_to: 0,
                outer: codex_dir_locks(dir),
                inner: Vec::new(),
                timeout: SECURITY_TIMEOUT,
            })
        }
        "agy" => Ok(Store {
            places: vec![Place::File(dir.join(AGY_SAVED))],
            write_to: 0,
            outer: Vec::new(),
            inner: Vec::new(),
            timeout: ASKING_TIMEOUT,
        }),
        _ => Err(format!("{agent} has no account store")),
    }
}

/// Whether `secret` is a sign-in of `agent`'s, refusing what is not in its CLI's shape: a Keychain
/// item security(1) printed as hex, or a store something else wrote, is never moved.
fn signed_in(agent: &str, secret: &Secret) -> Result<bool, String> {
    let object = || match serde_json::from_str::<Value>(&secret.0) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(format!("it does not hold {agent}'s JSON")),
    };
    match agent {
        "claude" => Ok(object()?
            .get("claudeAiOauth")
            .and_then(Value::as_object)
            .is_some_and(|oauth| {
                ["refreshToken", "accessToken"].iter().any(|key| {
                    oauth
                        .get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(|t| !t.is_empty())
                })
            })),
        "codex" => {
            let auth = object()?;
            Ok(auth.get("tokens").is_some_and(Value::is_object)
                || auth
                    .get("OPENAI_API_KEY")
                    .and_then(Value::as_str)
                    .is_some_and(|key| !key.is_empty()))
        }
        _ => {
            let text = secret.0.trim();
            if text.starts_with("go-keyring-base64:") || object().is_ok() {
                Ok(!text.is_empty())
            } else {
                Err("it is not in agy's shape".to_owned())
            }
        }
    }
}

/// Claude Code's keys beside a sign-in that belong to the machine, not the account, and stay with
/// the store they are in: MCP servers' and plugins' sign-ins. claude-swap keeps the same ones
/// (`SHARED_CREDENTIAL_KEYS`); every other key, `trustedDeviceToken` and any unknown one included,
/// moves with the account.
const CLAUDE_KEPT: [&str; 6] = [
    "mcpOAuth",
    "mcpOAuthClientConfig",
    "mcpXaaIdp",
    "mcpXaaIdpConfig",
    "pluginSecrets",
    "keychainOverflow",
];

/// A stored value as the account's own part, which moves, and what stays with the store. Only
/// Claude Code's value has a part that stays. One holding `keychainOverflow`, which points at a
/// second Keychain item, is refused: what that item holds is not moved.
fn split(agent: &str, value: &Secret) -> Result<(Option<Secret>, Option<Secret>), String> {
    if agent != "claude" {
        return Ok((Some(value.clone()), None));
    }
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&value.0) else {
        return Err("it does not hold claude's JSON".to_owned());
    };
    if object.contains_key("keychainOverflow") {
        return Err(
            "it points at a second Keychain item (keychainOverflow), which khemoo does not move"
                .to_owned(),
        );
    }
    let (kept, own): (
        serde_json::Map<String, Value>,
        serde_json::Map<String, Value>,
    ) = object
        .into_iter()
        .partition(|(key, _)| CLAUDE_KEPT.contains(&key.as_str()));
    let text = |part: serde_json::Map<String, Value>| {
        (!part.is_empty()).then(|| Secret(Value::Object(part).to_string()))
    };
    Ok((text(own), text(kept)))
}

/// The value a store holds with `own` beside `kept`; none when both are.
fn join(
    agent: &str,
    own: Option<&Secret>,
    kept: Option<&Secret>,
) -> Result<Option<Secret>, String> {
    if agent != "claude" {
        return Ok(own.cloned());
    }
    let mut joined = serde_json::Map::new();
    for part in [kept, own].into_iter().flatten() {
        let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&part.0) else {
            return Err("a part of claude's sign-in is not its JSON".to_owned());
        };
        joined.extend(object);
    }
    Ok((!joined.is_empty()).then(|| Secret(Value::Object(joined).to_string())))
}

/// What the journal keeps of a swap under way, never a sign-in itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Journal {
    /// The account whose sign-in the default store held, which goes back to its folder.
    from: Option<String>,
    /// The account whose sign-in goes into the default store; for [`Phase::Emptied`], the one being
    /// signed in.
    to: String,
    phase: Phase,
    /// The SHA-256 of the account's own part of what the default store held, and of what moves
    /// into it.
    before: Option<String>,
    moving: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Phase {
    /// Nothing is known to be done: undone by removing the copy `from`'s store may have taken.
    Begun,
    /// `from`'s store holds what the default store held.
    Saved,
    /// The default store holds `to`'s sign-in.
    Moved,
    /// `to`'s store is empty: only the marker is left to write.
    Cleared,
    /// The default store was emptied for a new agy account to sign in to.
    Emptied,
}

/// The agent's folder under the root: its marker, journal and swap lock are kept there.
struct Agent<'a> {
    host: &'a Host,
    env: Lookup<'a>,
    name: String,
    dir: PathBuf,
}

impl Agent<'_> {
    fn journal_path(&self) -> PathBuf {
        self.dir.join(JOURNAL)
    }

    fn journal(&self) -> Result<Option<Journal>, String> {
        let path = self.journal_path();
        match read_file(&path)? {
            None => Ok(None),
            Some(text) => serde_json::from_str(&text.0).map(Some).map_err(|_| {
                format!(
                    "{} cannot be read: look through the stores it names by hand, then remove it",
                    path.display()
                )
            }),
        }
    }

    fn keep(&self, journal: &Journal) -> Result<(), String> {
        let text = serde_json::to_string(journal).map_err(|error| error.to_string())?;
        write_file(&self.journal_path(), &text)
    }

    fn forget(&self) -> Result<(), String> {
        let path = self.journal_path();
        match std::fs::remove_file(&path) {
            Ok(()) => {
                sync_parent(&path);
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    fn occupant(&self) -> Result<Option<String>, String> {
        if self.name == "agy" {
            return accounts::agy_name(self.env);
        }
        Ok(accounts::default_name(&self.dir))
    }

    fn mark(&self, name: Option<&str>) -> Result<(), String> {
        let path = self.dir.join(DEFAULT_MARKER);
        match name {
            Some(name) => write_file(&path, &format!("{name}\n")),
            None => match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("{}: {error}", path.display())),
            },
        }
    }

    /// An enrolled account's folder, checked as its ticks' is.
    fn folder(&self, name: &str) -> Result<PathBuf, String> {
        if self.name == "agy" {
            let marker = accounts::agy_marker(self.env, name)?;
            accounts::own_dir(&marker)?;
            Ok(marker)
        } else {
            accounts::Account::resolve(self.env, &self.name, name).map(|account| account.dir)
        }
    }

    fn store_of(&self, name: &str) -> Result<Store, String> {
        account_store(self.host, &self.name, &self.folder(name)?)
    }

    fn key(&self, name: &str) -> String {
        format!("{}@{name}", self.name)
    }
}

/// What a swap is checked against before and while it runs, which the tests stand in for.
pub struct Checks<'a> {
    /// Refuses while a live tick runs on any of the keys: `agent@name`, or a bare `agy`.
    pub idle: &'a dyn Fn(&[String]) -> Result<(), String>,
    /// The processes running now.
    pub processes: &'a dyn Fn() -> Vec<Proc>,
}

/// A running process, by its executable's name, lowercased and without `.exe`, with its
/// environment where it could be read.
#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: u32,
    pub name: String,
    pub env: Option<Vec<(String, String)>>,
}

impl Proc {
    /// The variable's value, where the environment could be read and sets it.
    fn var(&self, name: &str) -> Option<&str> {
        self.env
            .as_ref()?
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// Whether the processes running let the sign-ins of the `folders` and the default store move:
/// refusals first, then warnings. A Claude Code that reads the default store re-reads it within
/// about 30 s and takes the moved sign-in up, and one renewing meanwhile is held off by its own
/// locks; one running with an account's folder as its own store would go on with that account's
/// sign-in after it moved. A Codex reads `auth.json` again only while the account in it is the one
/// it started with, and would renew the old one from memory, spending the refresh token the moved
/// sign-in holds, so any Codex on a moved store is refused. agy and Antigravity keep the sign-in
/// in memory and write a renewal back to the keyring, so either running is refused.
fn running(
    agent: &str,
    procs: &[Proc],
    default: &Path,
    folders: &[PathBuf],
) -> (Vec<String>, Vec<String>) {
    let mut refused = Vec::new();
    let mut warned = Vec::new();
    let mut unread = Vec::new();
    let in_folders = |path: &str| {
        folders
            .iter()
            .any(|folder| same_path(folder, Path::new(path)))
    };
    let names = |path: &str| same_path(default, Path::new(path)) || in_folders(path);
    for proc in procs {
        match agent {
            "claude" if proc.name == "claude" => match (
                proc.var("CLAUDE_CONFIG_DIR"),
                proc.var("CLAUDE_SECURESTORAGE_CONFIG_DIR"),
            ) {
                (Some(dir), secure) if secure != Some("") && in_folders(dir) => {
                    refused.push(format!(
                        "claude (pid {}) runs with {dir} as its own sign-in's folder",
                        proc.pid
                    ));
                }
                _ if proc.env.is_none() => unread.push(proc.pid),
                _ => warned.push(proc.pid),
            },
            "codex" if proc.name == "codex" => {
                if proc.env.is_none() {
                    refused.push(format!(
                        "codex (pid {}) runs, and which sign-in it uses cannot be read",
                        proc.pid
                    ));
                } else if proc
                    .var("CODEX_HOME")
                    .is_none_or(|home| home.is_empty() || names(home))
                {
                    refused.push(format!(
                        "codex (pid {}) runs on a sign-in this moves",
                        proc.pid
                    ));
                }
            }
            "agy" if proc.name == "agy" || proc.name.starts_with("antigravity") => {
                refused.push(format!("{} (pid {}) runs", proc.name, proc.pid));
            }
            _ => {}
        }
    }
    let pids = |pids: &[u32]| {
        pids.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut notes = Vec::new();
    if !warned.is_empty() {
        notes.push(format!(
            "{} claude process(es) run (pid {}): those on the default sign-in take the new one up \
within about 30 s. One renewing its sign-in meanwhile is why Claude Code's locks are held",
            warned.len(),
            pids(&warned)
        ));
    }
    if !unread.is_empty() {
        notes.push(format!(
            "which sign-in claude pid {} uses cannot be read: one started with CLAUDE_CONFIG_DIR \
naming an account's folder would go on renewing a sign-in that moved; quit it if so",
            pids(&unread)
        ));
    }
    (refused, notes)
}

/// Whether two paths name one folder, a symlink on the way (macOS's `/var`) included.
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// The name a process is matched by: its executable's, or its argv[0]'s, lowercased and without
/// `.exe`. Claude Code's executable is named for its version (`2.1.353`), and runs as `claude`.
fn proc_name(name: &str, argv0: Option<&str>) -> Option<String> {
    let wanted =
        |name: &str| matches!(name, "claude" | "codex" | "agy") || name.starts_with("antigravity");
    let clean = |text: &str| {
        let base = text
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(text)
            .to_ascii_lowercase();
        base.strip_suffix(".exe").map(str::to_owned).unwrap_or(base)
    };
    std::iter::once(name)
        .chain(argv0)
        .map(clean)
        .find(|name| wanted(name))
}

/// Of another process's environment, only the variables that say which store it uses: the rest,
/// its keys and tokens among them, are never kept.
fn parse_environ(bytes: &[u8]) -> Vec<(String, String)> {
    const KEPT: [&str; 3] = [
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_SECURESTORAGE_CONFIG_DIR",
        "CODEX_HOME",
    ];
    bytes
        .split(|byte| *byte == 0)
        .filter_map(|pair| {
            let text = String::from_utf8_lossy(pair);
            let (key, value) = text.split_once('=')?;
            KEPT.contains(&key)
                .then(|| (key.to_owned(), value.to_owned()))
        })
        .collect()
}

/// This user's processes running now that a swap cares about: `claude`, `codex`, `agy` and
/// Antigravity, with the environment of `claude` and `codex` where it can be read.
pub fn processes() -> Vec<Proc> {
    // A debug build, which the shell suites run, takes them from this file, `pid name` a line, so
    // no suite depends on what runs on the host.
    #[cfg(debug_assertions)]
    if let Some(list) = std::env::var_os("KHEMOO_TEST_PROCESSES") {
        return std::fs::read_to_string(list)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (pid, name) = line.split_once(' ')?;
                Some(Proc {
                    pid: pid.parse().ok()?,
                    name: name.to_owned(),
                    env: None,
                })
            })
            .collect();
    }
    let needs_env = |name: &str| matches!(name, "claude" | "codex");
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let me = rustix::process::getuid().as_raw();
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return found;
        };
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|pid| pid.parse::<u32>().ok())
            else {
                continue;
            };
            if entry.metadata().map(|meta| meta.uid()).ok() != Some(me) {
                continue;
            }
            let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
            let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
            let argv0 = cmdline
                .split(|byte| *byte == 0)
                .next()
                .map(String::from_utf8_lossy);
            let Some(name) = proc_name(comm.trim(), argv0.as_deref()) else {
                continue;
            };
            let env = needs_env(&name)
                .then(|| std::fs::read(entry.path().join("environ")).ok())
                .flatten()
                .map(|bytes| parse_environ(&bytes));
            found.push(Proc { pid, name, env });
        }
        found
    }
    #[cfg(not(target_os = "linux"))]
    {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cmd(UpdateKind::Always)
                .with_environ(UpdateKind::Always)
                .with_user(UpdateKind::Always),
        );
        #[cfg(unix)]
        let me = Some(rustix::process::getuid().as_raw());
        #[cfg(not(unix))]
        let me: Option<u32> = None;
        system
            .processes()
            .iter()
            .filter_map(|(pid, process)| {
                #[cfg(unix)]
                if process.user_id().map(|uid| **uid) != me {
                    return None;
                }
                #[cfg(not(unix))]
                let _ = me;
                let argv0 = process.cmd().first().map(|arg| arg.to_string_lossy());
                let name = proc_name(&process.name().to_string_lossy(), argv0.as_deref())?;
                let environ = process.environ();
                let env = (needs_env(&name) && !environ.is_empty()).then(|| {
                    let joined: Vec<u8> = environ
                        .iter()
                        .flat_map(|pair| {
                            pair.to_string_lossy()
                                .into_owned()
                                .into_bytes()
                                .into_iter()
                                .chain(std::iter::once(0))
                        })
                        .collect();
                    parse_environ(&joined)
                });
                Some(Proc {
                    pid: pid.as_u32(),
                    name,
                    env,
                })
            })
            .collect()
    }
}

/// Holds the agent's swap lock shared, as `khemoo accounts login` and `remove` do while they run,
/// so no `use` moves a sign-in under them, or refuses while one is moving or was interrupted.
pub fn hold(agent: &str, agent_dir: &Path) -> Result<File, String> {
    if let Some(why) = in_progress(agent, Some(agent_dir)) {
        return Err(why);
    }
    let file = swap_lock_file(agent_dir)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err(format!("khemoo accounts use is moving {agent}'s sign-ins"))
        }
        Err(std::fs::TryLockError::Error(error)) => {
            Err(format!("{}: {error}", agent_dir.join(SWAP_LOCK).display()))
        }
    }
}

/// Why `harness accounts env` may not hand out an account of `agent` now: a `khemoo accounts use`
/// is moving its sign-ins, or one was interrupted and its journal waits.
pub fn in_progress(agent: &str, agent_dir: Option<&Path>) -> Option<String> {
    let dir = agent_dir?;
    if std::fs::symlink_metadata(dir.join(JOURNAL)).is_ok() {
        return Some(format!(
            "an interrupted khemoo accounts use left {}: run khemoo accounts use again to complete \
it; until then no {agent} account's tick starts",
            dir.join(JOURNAL).display()
        ));
    }
    let path = dir.join(SWAP_LOCK);
    // Never through a symlink and without blocking: a FIFO planted there would hang every tick.
    let lock = match crate::os::no_follow_nonblocking(OpenOptions::new().read(true)).open(&path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => return Some(format!("{}: {error}", path.display())),
    };
    if !lock.metadata().is_ok_and(|meta| meta.is_file()) {
        return Some(format!("{} is not a regular file", path.display()));
    }
    match lock.try_lock_shared() {
        Err(std::fs::TryLockError::WouldBlock) => {
            Some(format!("khemoo accounts use is moving {agent}'s sign-ins"))
        }
        _ => None,
    }
}

/// For `crate::usage::claude`'s fetch: the stores Claude Code reads the sign-in of the claude
/// account folder `dir` from while the default store holds it, its folder's own holding none.
pub fn claude_default_stores(dir: &Path) -> Option<Vec<crate::usage::claude::Store>> {
    let name = dir.file_name()?.to_str()?.strip_prefix("claude-")?;
    if accounts::default_name(dir.parent()?)? != name {
        return None;
    }
    default_claude_stores()
}

/// For `crate::usage::claude`'s fetch, under the swap lock: the stores of the claude account folder
/// `dir` as they are now, where `chosen` are the ones its fetch was made with. While the default
/// store holds its sign-in they are the default's; once it no longer does, they are no longer.
pub fn stores_now(
    dir: &Path,
    chosen: &[crate::usage::claude::Store],
) -> Result<Vec<crate::usage::claude::Store>, String> {
    if let Some(stores) = claude_default_stores(dir) {
        return Ok(stores);
    }
    if default_claude_stores().as_deref() == Some(chosen) {
        return crate::usage::claude::stores(&|_| None, dir);
    }
    Ok(chosen.to_vec())
}

/// The stores Claude Code reads its default sign-in from.
fn default_claude_stores() -> Option<Vec<crate::usage::claude::Store>> {
    use crate::usage::claude::Store;
    let file = Store::File(accounts::default_dir("claude")?.join(".credentials.json"));
    Some(if Os::HOST == Os::Mac {
        vec![Store::Keychain(CLAUDE_SERVICE.to_owned()), file]
    } else {
        vec![file]
    })
}

/// What a `use` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Done {
    Already,
    /// The default store held `from`'s sign-in, which is back in its folder.
    Swapped {
        from: Option<String>,
    },
}

/// Makes `target` the agent's default sign-in, or with `adopt` first names the sign-in the
/// default store holds `adopt`, making that account's empty folder.
pub fn use_account(
    env: Lookup,
    host: &Host,
    agent: &str,
    target: &str,
    adopt: Option<&str>,
    checks: &Checks,
) -> Result<Done, String> {
    let root = accounts::private_root(env)?;
    let agent_dir = root.join(agent);
    accounts::own_dir(&agent_dir)?;
    let agent = Agent {
        host,
        env,
        name: agent.to_owned(),
        dir: agent_dir,
    };
    // Every refusal that needs no lock comes first, so nothing is held while the owner reads it.
    default_store(host, &agent.name)?;
    if adopt != Some(target) {
        agent.folder(target)?;
    }
    let _swap = swap_lock(&agent)?;
    shield();
    recover(&agent, checks)?;
    let from = match adopt {
        Some(name) => {
            if let Some(owner) = agent.occupant()? {
                return Err(format!(
                    "the default store's sign-in is already {}'s: --adopt names one no account is \
named for",
                    agent.key(&owner)
                ));
            }
            if std::fs::symlink_metadata(adopted_dir(&agent, name)?).is_ok() {
                return Err(format!(
                    "{} already exists: --adopt makes a new account",
                    agent.key(name)
                ));
            }
            Some(name.to_owned())
        }
        None => agent.occupant()?,
    };
    // Read once more under the CLIs' locks before anything moves; refused here, nothing waits.
    if from.is_none()
        && look(&agent, &default_store(host, &agent.name)?)?
            .and_then(|found| found.own)
            .is_some()
    {
        return Err(unowned(&agent, target));
    }
    if from.as_deref() == Some(target) {
        if let Some(name) = adopt {
            adopt_default(&agent, name)?;
        }
        println!("{} is {}'s default sign-in", agent.key(target), agent.name);
        return Ok(Done::Already);
    }
    let mut folders = vec![agent.folder(target)?];
    if let (Some(from), None) = (from.as_deref(), adopt) {
        folders.push(agent.folder(from).map_err(|why| {
            format!(
                "{why}: the default sign-in is {}'s, and goes back to its folder",
                agent.key(from)
            )
        })?);
    }
    let mut keys: Vec<String> = [from.as_deref(), Some(target)]
        .into_iter()
        .flatten()
        .map(|name| tick_key(&agent, name))
        .collect();
    // A bare codex tick runs on the default store, and keeps what it read in memory.
    if agent.name == "codex" {
        keys.push("codex".to_owned());
    }
    keys.dedup();
    quiet(&agent, &keys, &folders, checks)?;
    // A tick that read `harness accounts env` just before the swap lock was taken records itself,
    // and its agent starts, a moment later.
    std::thread::sleep(SETTLE);
    quiet(&agent, &keys, &folders, checks)?;
    if let Some(name) = adopt {
        adopt_default(&agent, name)?;
    }
    let moved_back = swap(&agent, from.as_deref(), target)?;
    println!(
        "{} is now {}'s default sign-in{}",
        agent.key(target),
        agent.name,
        match (&from, moved_back) {
            (Some(from), true) => format!("; {} is back in its own folder", agent.key(from)),
            (Some(from), false) => format!(
                "; the default store held no sign-in, so {} stays signed out",
                agent.key(from)
            ),
            (None, _) => String::new(),
        }
    );
    Ok(Done::Swapped { from })
}

/// The key a live tick records for the account: agy's ticks name agy plainly.
fn tick_key(agent: &Agent, name: &str) -> String {
    if agent.name == "agy" {
        "agy".to_owned()
    } else {
        agent.key(name)
    }
}

/// Refuses while a tick runs on any of `keys` or a process runs on a store that moves, and says
/// which Claude Code sessions will take the new sign-in up.
fn quiet(
    agent: &Agent,
    keys: &[String],
    folders: &[PathBuf],
    checks: &Checks,
) -> Result<(), String> {
    (checks.idle)(keys)?;
    let default = match agent.name.as_str() {
        "claude" => agent.host.home.join(".claude"),
        "codex" => agent.host.home.join(".codex"),
        _ => agent.host.home.join(".gemini"),
    };
    let (refused, warned) = running(&agent.name, &(checks.processes)(), &default, folders);
    if !refused.is_empty() {
        let what = match agent.name.as_str() {
            "codex" => {
                "Codex reloads a sign-in only of the account it started with, and would renew the \
old one from memory"
            }
            "agy" => {
                "agy and Antigravity keep the sign-in in memory and write a renewal back; quit \
them, Antigravity's desktop app too"
            }
            _ => "it would go on renewing the sign-in this moves",
        };
        return Err(format!("{}: {what}", refused.join("; ")));
    }
    for line in warned {
        println!("note: {line}");
    }
    Ok(())
}

/// `<agent_dir>/.use.lock`, opened without blocking and never through a symlink, and refused unless
/// it is a regular file: a FIFO planted there would hang whoever opened it.
fn swap_lock_file(agent_dir: &Path) -> Result<File, String> {
    let path = agent_dir.join(SWAP_LOCK);
    let file = crate::os::private_nonblocking(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
    )
    .open(&path)
    .map_err(|error| format!("{}: {error}", path.display()))?;
    if !file
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?
        .is_file()
    {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok(file)
}

/// Catches SIGINT and SIGTERM for the rest of the process, once the swap lock is held: a swap
/// stopped between two steps waits for the next `use`, where one left to run ends now. agy, which
/// `add agy` starts, gets the signals' defaults back when it starts.
fn shield() {
    #[cfg(all(unix, not(test)))]
    if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
    {
        use tokio::signal::unix::{SignalKind, signal};
        let _entered = runtime.enter();
        // The streams may drop: the handlers stay installed for the life of the process.
        let _interrupt = signal(SignalKind::interrupt());
        let _terminate = signal(SignalKind::terminate());
    }
}

/// The swap lock, waited for briefly: another `khemoo accounts use` of the agent holds it.
fn swap_lock(agent: &Agent) -> Result<File, String> {
    let file = swap_lock_file(&agent.dir)?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < SWAP_WAIT => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                // Held shared, by those that only read a store or sign in to one, or by a use.
                let shared =
                    swap_lock_file(&agent.dir).is_ok_and(|probe| probe.try_lock_shared().is_ok());
                return Err(if shared {
                    format!(
                        "a khemoo accounts login or remove, or a sign-in check or usage fetch, is \
using {}'s sign-ins: retry once it ends",
                        agent.name
                    )
                } else {
                    format!(
                        "another khemoo accounts use is moving {}'s sign-ins",
                        agent.name
                    )
                });
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("{}: {error}", agent.dir.join(SWAP_LOCK).display()));
            }
        }
    }
}

/// The locks the stores' CLIs hold across a renewal, for the whole swap. Those they take only to
/// write, [`put`] takes around each write: Claude Code gives its write lock up after a few
/// seconds and writes anyway.
fn lock_stores(stores: &[&Store], stale: Stale) -> Result<Held, String> {
    let mut specs: Vec<LockSpec> = Vec::new();
    for store in stores {
        for spec in &store.outer {
            if !specs.contains(spec) {
                specs.push(spec.clone());
            }
        }
    }
    take_locks(&specs, stale)
}

/// How long a swap holds the CLIs' locks before it gives up and is undone: a Claude Code waiting
/// on them to save a renewal should not wait long.
const HOLD_LIMIT: Duration = Duration::from_secs(5);

/// What a store holds: the place it was found in, the account's own part, which moves, and what
/// stays with the store.
#[derive(Debug)]
struct Found {
    at: usize,
    own: Option<Secret>,
    kept: Option<Secret>,
}

impl Found {
    fn digest(found: Option<&Self>) -> Option<String> {
        found
            .and_then(|found| found.own.as_ref())
            .map(Secret::digest)
    }
}

/// Reads a store, refusing what is not its agent's.
fn look(agent: &Agent, store: &Store) -> Result<Option<Found>, String> {
    let Some((at, value)) = store.read(agent.host)? else {
        return Ok(None);
    };
    let leave = |why: String| format!("{}: {why}, so khemoo leaves it as it is", store.places[at]);
    let (own, kept) = split(&agent.name, &value).map_err(leave)?;
    if let Some(own) = &own {
        signed_in(&agent.name, own).map_err(leave)?;
    }
    Ok(Some(Found { at, own, kept }))
}

/// Puts `own` into a store beside what stays there, in the place it was found in: the store
/// emptied of it when `own` is none and nothing stays.
fn put(
    agent: &Agent,
    store: &Store,
    found: Option<&Found>,
    own: Option<&Secret>,
) -> Result<(), String> {
    let at = found.map_or(store.write_to, |found| found.at);
    let value = join(
        &agent.name,
        own,
        found.and_then(|found| found.kept.as_ref()),
    )?;
    let _writing = take_locks(&store.inner, Stale::Wait)?;
    match value {
        Some(value) => store.places[at].write(agent.host, &value, store.timeout),
        None if found.is_some() => store.places[at].delete(agent.host, store.timeout),
        None => Ok(()),
    }
}

/// Refuses `own` that the place [`put`] would put it in cannot take beside what stays there.
fn fits(agent: &Agent, store: &Store, found: Option<&Found>, own: &Secret) -> Result<(), String> {
    let at = found.map_or(store.write_to, |found| found.at);
    match join(
        &agent.name,
        Some(own),
        found.and_then(|found| found.kept.as_ref()),
    )? {
        Some(value) => store.places[at].fits(&value),
        None => Ok(()),
    }
}

/// Moves `target`'s sign-in into the default store and the default's into `from`'s folder, each
/// step kept in the journal before the next; says whether the default store held one to move back.
fn swap(agent: &Agent, from: Option<&str>, target: &str) -> Result<bool, String> {
    let default = default_store(agent.host, &agent.name)?;
    let to = agent.store_of(target)?;
    let back = from.map(|from| agent.store_of(from)).transpose()?;
    let mut stores = vec![&default, &to];
    stores.extend(back.as_ref());
    let locks = lock_stores(&stores, Stale::Wait)?;
    let held = look(agent, &default)?;
    let source = look(agent, &to)?;
    let Some(moving) = source.as_ref().and_then(|found| found.own.clone()) else {
        return Err(format!(
            "{} holds no sign-in in {} to make the default: khemoo accounts login {0} signs it in",
            agent.key(target),
            to.describe()
        ));
    };
    if !signed_in(&agent.name, &moving)? {
        return Err(format!(
            "{} holds no sign-in in {}: khemoo accounts login {0} signs it in",
            agent.key(target),
            to.describe()
        ));
    }
    let outgoing = held.as_ref().and_then(|found| found.own.clone());
    if let (None, Some(_)) = (from, &outgoing) {
        return Err(unowned(agent, target));
    }
    let resting = match &back {
        Some(back) => look(agent, back)?,
        None => None,
    };
    if let (Some(back), Some(found)) = (&back, &resting)
        && found.own.is_some()
    {
        return Err(format!(
            "{} holds a sign-in in {} while the default store holds its sign-in: move one of them \
aside, keeping it, and run this again",
            agent.key(from.unwrap_or_default()),
            back.places[found.at]
        ));
    }
    // Each value is checked against the place it goes to before anything moves, and the outgoing
    // sign-in against the default store too, which a later `use` puts it back into.
    fits(agent, &default, held.as_ref(), &moving)?;
    // What stays in the target's own place once its sign-in leaves is written back there: Claude
    // Code writes an item longer than security's line through its command line, so the MCP
    // sign-ins an account's ticks gathered may be more than a line holds.
    if let Some(found) = &source
        && let Some(rest) = join(&agent.name, None, found.kept.as_ref())?
    {
        to.places[found.at].fits(&rest).map_err(|why| {
            format!(
                "{why}: what stays in {} beside {}'s sign-in, its MCP and plugin sign-ins, could \
not be written back without it, so nothing moves; sign out of some of that account's MCP servers \
and run this again",
                to.places[found.at],
                agent.key(target)
            )
        })?;
    }
    if let (Some(outgoing), Some(back)) = (&outgoing, &back) {
        fits(agent, back, resting.as_ref(), outgoing)?;
        fits(agent, &default, held.as_ref(), outgoing).map_err(|why| {
            format!(
                "{why}: {}'s sign-in could not be put back into the default store later, so \
nothing moves",
                agent.key(from.unwrap_or_default())
            )
        })?;
    }
    let mut journal = Journal {
        from: from.map(str::to_owned),
        to: target.to_owned(),
        phase: Phase::Begun,
        before: outgoing.as_ref().map(Secret::digest),
        moving: Some(moving.digest()),
    };
    agent.keep(&journal)?;
    if let (Some(outgoing), Some(back)) = (&outgoing, &back)
        && let Err(why) = put(agent, back, resting.as_ref(), Some(outgoing))
    {
        return Err(undo_saved(agent, &journal, &default, Some(back), &why));
    }
    journal.phase = Phase::Saved;
    agent.keep(&journal)?;
    // agy's store holds no lock to keep short.
    let holding = !locks.dirs.is_empty() || !locks.files.is_empty();
    if holding && locks.since.elapsed() > HOLD_LIMIT {
        return Err(undo_saved(
            agent,
            &journal,
            &default,
            back.as_ref(),
            "the stores answered too slowly to hold the CLIs' locks any longer; retry",
        ));
    }
    forward(agent, &mut journal, &default, &to, back.as_ref())?;
    Ok(outgoing.is_some())
}

fn unowned(agent: &Agent, target: &str) -> String {
    format!(
        "the default store holds a sign-in no account is named for, and khemoo never discards \
one: khemoo accounts use --adopt <name> {} first keeps it as {}@<name>",
        agent.key(target),
        agent.name
    )
}

/// The steps after [`Phase::Saved`], the same whether a swap runs them or completes one that was
/// interrupted: each first checks what the stores hold against the journal's digests.
fn forward(
    agent: &Agent,
    journal: &mut Journal,
    default: &Store,
    to: &Store,
    back: Option<&Store>,
) -> Result<(), String> {
    loop {
        match journal.phase {
            Phase::Saved => {
                let now = look(agent, default)?;
                let now_digest = Found::digest(now.as_ref());
                if now_digest == journal.moving {
                    // The write landed and its journal entry did not.
                } else if now_digest.is_none() || now_digest == journal.before {
                    let source = look(agent, to)?;
                    let Some(moving) = source
                        .and_then(|found| found.own)
                        .filter(|own| Some(own.digest()) == journal.moving)
                    else {
                        return Err(undo_saved(
                            agent,
                            journal,
                            default,
                            back,
                            "its own store no longer holds the sign-in that was moving",
                        ));
                    };
                    if let Err(why) = put(agent, default, now.as_ref(), Some(&moving)) {
                        return Err(undo_saved(agent, journal, default, back, &why));
                    }
                } else {
                    return Err(stuck(agent, journal, "the default store changed since"));
                }
                journal.phase = Phase::Moved;
                agent.keep(journal)?;
            }
            Phase::Moved => {
                let source = look(agent, to)?;
                if let Some(found) = &source
                    && found.own.is_some()
                {
                    // Its own store's copy goes only while the default store holds the same: after
                    // a sign-out there, it is the only one left.
                    if Found::digest(look(agent, default)?.as_ref()) != journal.moving {
                        return Err(stuck(
                            agent,
                            journal,
                            "the default store no longer holds the sign-in that moved",
                        ));
                    }
                    if Found::digest(Some(found)) != journal.moving {
                        return Err(stuck(
                            agent,
                            journal,
                            "its own store holds another sign-in now",
                        ));
                    }
                    put(agent, to, Some(found), None).map_err(|why| {
                        format!(
                            "{}; to repair it by hand, remove the claudeAiOauth key (or the whole \
value, for codex and agy) from {}, keeping what else it holds: the default store holds that \
sign-in already",
                            stuck(agent, journal, &why),
                            to.places[found.at]
                        )
                    })?;
                }
                journal.phase = Phase::Cleared;
                agent.keep(journal)?;
            }
            Phase::Cleared => {
                if agent.name == "claude" {
                    switch_account_config(agent, journal);
                }
                agent.mark(Some(&journal.to))?;
                return agent.forget();
            }
            Phase::Begun | Phase::Emptied => return Ok(()),
        }
    }
}

/// The global config Claude Code reads with `home` as its config folder, as Claude Code 2.1.299
/// picks it (claude-swap's `_pick_global_config`): `<home>/.config.json` while that is a regular
/// file that holds something, else `.claude.json` in `base`.
fn claude_config(home: &Path, base: &Path) -> PathBuf {
    let legacy = home.join(".config.json");
    if std::fs::symlink_metadata(&legacy).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
        legacy
    } else {
        base.join(".claude.json")
    }
}

/// A global config as a JSON object: none when there is no file.
fn read_config(path: &Path) -> Result<Option<serde_json::Map<String, Value>>, String> {
    let Some(text) = read_limited(path, CONFIG_LIMIT)? else {
        return Ok(None);
    };
    match serde_json::from_str::<Value>(&text.0) {
        Ok(Value::Object(object)) => Ok(Some(object)),
        _ => Err(format!("{} is not a JSON object", path.display())),
    }
}

/// A global config as Claude Code writes one: indented by two spaces. Its keys come out sorted, the
/// workspace's `serde_json` keeping no order; Claude Code puts them back in its own on its next
/// write.
fn config_text(config: serde_json::Map<String, Value>) -> Result<String, String> {
    serde_json::to_string_pretty(&Value::Object(config)).map_err(|error| error.to_string())
}

/// Puts the account the default store now holds in the owner's own config: Claude Code sends
/// `oauthAccount`'s organization with each request and names its email, apart from the sign-in.
/// Only that key changes, under Claude Code's own lock of the file, the one it had going back to
/// the folder of the account whose sign-in went back there, as claude-swap does. The sign-ins
/// have moved by then: a config this cannot read or write is left as it is, and said so.
fn switch_account_config(agent: &Agent, journal: &Journal) {
    let done = (|| -> Result<Option<String>, String> {
        let home = &agent.host.home;
        let default = claude_config(&home.join(".claude"), home);
        let folder = |name: &str| agent.folder(name).map(|dir| claude_config(&dir, &dir));
        let target = folder(&journal.to)?;
        let back = journal.from.as_deref().map(folder).transpose()?;
        let lock = |path: &Path| {
            let mut lock = path.as_os_str().to_owned();
            lock.push(".lock");
            LockSpec::Dir(PathBuf::from(lock))
        };
        let mut specs = vec![lock(&default)];
        specs.extend(back.as_deref().map(lock));
        let _held = take_locks(&specs, Stale::Wait)?;
        let Some(account) =
            read_config(&target)?.and_then(|config| config.get("oauthAccount").cloned())
        else {
            return Ok(Some(format!(
                "{} names no account, so {} still names the one before",
                target.display(),
                default.display()
            )));
        };
        let Some(mut config) = read_config(&default)? else {
            return Ok(Some(format!(
                "there is no {} to name the account in",
                default.display()
            )));
        };
        if config.get("oauthAccount") == Some(&account) {
            return Ok(None);
        }
        if let (Some(back), Some(old)) = (&back, config.get("oauthAccount")) {
            let mut kept = read_config(back)?.unwrap_or_default();
            kept.insert("oauthAccount".to_owned(), old.clone());
            write_file(back, &config_text(kept)?)?;
        }
        config.insert("oauthAccount".to_owned(), account);
        write_file(&default, &config_text(config)?)?;
        Ok(None)
    })();
    match done {
        Ok(None) => {}
        Ok(Some(note)) => println!("note: {note}"),
        Err(why) => println!(
            "note: the account Claude Code names was left as it was ({why}); a new claude session \
names it from the sign-in"
        ),
    }
}

/// Undoes a swap whose write into the default store failed: the default store still holding what
/// it held, the copy kept of it in `from`'s store is removed, so no sign-in is left in two stores.
fn undo_saved(
    agent: &Agent,
    journal: &Journal,
    default: &Store,
    back: Option<&Store>,
    why: &str,
) -> String {
    let undone = (|| -> Result<(), String> {
        if Found::digest(look(agent, default)?.as_ref()) != journal.before {
            return Err("the default store changed".to_owned());
        }
        if let Some(back) = back
            && let Some(copy) = look(agent, back)?
            && copy.own.is_some()
        {
            if Found::digest(Some(&copy)) != journal.before {
                return Err("the copy changed".to_owned());
            }
            put(agent, back, Some(&copy), None)?;
        }
        agent.forget()
    })();
    match undone {
        Ok(()) => format!("{why}; nothing was moved"),
        Err(also) => format!("{why}; then {also}: {}", stuck(agent, journal, why)),
    }
}

/// An interrupted swap that cannot be completed safely: everything stays where it is.
fn stuck(agent: &Agent, journal: &Journal, why: &str) -> String {
    format!(
        "an interrupted swap of {}'s sign-in cannot be completed: {why}. Nothing more was moved: \
the sign-in of {} is in its folder's store or the default store, and {}'s in the other; once the \
stores are as they should be, remove {}",
        agent.key(&journal.to),
        agent.key(&journal.to),
        journal
            .from
            .as_deref()
            .map_or_else(|| "no other account".to_owned(), |from| agent.key(from)),
        agent.journal_path().display()
    )
}

/// Completes or undoes a swap the journal says was interrupted.
fn recover(agent: &Agent, checks: &Checks) -> Result<(), String> {
    let Some(mut journal) = agent.journal()? else {
        return Ok(());
    };
    // An agy sign-in moves nothing in: its new account's folder may not have been made yet.
    let signing_in = agent.name == "agy" && journal.moving.is_none();
    let names: Vec<&str> = [journal.from.as_deref(), Some(journal.to.as_str())]
        .into_iter()
        .flatten()
        .filter(|name| !signing_in || Some(*name) == journal.from.as_deref())
        .collect();
    let folders = names
        .iter()
        .map(|name| agent.folder(name))
        .collect::<Result<Vec<_>, _>>()?;
    let keys: Vec<String> = names.iter().map(|name| tick_key(agent, name)).collect();
    quiet(agent, &keys, &folders, checks)?;
    println!(
        "completing the interrupted khemoo accounts use of {} ({:?})",
        agent.key(&journal.to),
        journal.phase
    );
    let default = default_store(agent.host, &agent.name)?;
    let to = if signing_in {
        None
    } else {
        Some(agent.store_of(&journal.to)?)
    };
    let back = journal
        .from
        .as_deref()
        .map(|from| agent.store_of(from))
        .transpose()?;
    let mut stores = vec![&default];
    stores.extend(to.as_ref());
    stores.extend(back.as_ref());
    let _held = lock_stores(&stores, Stale::TakeOver)?;
    // An agy sign-in ends as one does when agy exits.
    let Some(to) = to else {
        return finish_sign_in(
            agent,
            &default,
            back.as_ref(),
            journal.from.as_deref(),
            &journal.to,
            journal.before.as_deref(),
        );
    };
    if journal.moving.is_none() {
        return Err(stuck(
            agent,
            &journal,
            "its journal names nothing that moved",
        ));
    }
    if journal.phase != Phase::Begun {
        forward(agent, &mut journal, &default, &to, back.as_ref())?;
        println!("completed it");
        return Ok(());
    }
    // Before the copy was kept as done: the default store was never written, and any copy in
    // `from`'s store is this swap's, written over a store that held no sign-in.
    let now = look(agent, &default)?;
    if let Some(back) = &back
        && let Some(copy) = look(agent, back)?
        && copy.own.is_some()
    {
        if Found::digest(Some(&copy)) != journal.before
            || Found::digest(now.as_ref()) != journal.before
        {
            return Err(stuck(agent, &journal, "the default store changed since"));
        }
        put(agent, back, Some(&copy), None)?;
    }
    agent.forget()?;
    println!("undid it: nothing had moved");
    Ok(())
}

/// Where the account `--adopt` names gets its folder.
fn adopted_dir(agent: &Agent, name: &str) -> Result<PathBuf, String> {
    if agent.name == "agy" {
        accounts::agy_marker(agent.env, name)
    } else {
        accounts::Account::locate(agent.env, &agent.name, name).map(|account| account.dir)
    }
}

/// Names the sign-in the default store holds `name`: makes its account's folder, empty and
/// owner-only, and marks it the default.
fn adopt_default(agent: &Agent, name: &str) -> Result<(), String> {
    let default = default_store(agent.host, &agent.name)?;
    {
        let _held = lock_stores(&[&default], Stale::Wait)?;
        if look(agent, &default)?.and_then(|found| found.own).is_none() {
            return Err(format!(
                "the default store, {}, holds no sign-in to adopt",
                default.describe()
            ));
        }
    }
    let dir = adopted_dir(agent, name)?;
    crate::khemoo::make_private_dir(&dir, false).map_err(|error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => format!(
            "{} already exists: --adopt makes a new account",
            agent.key(name)
        ),
        _ => format!("{}: {error}", dir.display()),
    })?;
    agent.mark(Some(name))?;
    println!(
        "made {}: the sign-in the default store holds is now {}",
        dir.display(),
        agent.key(name)
    );
    Ok(())
}

/// Saves the sign-in agy's own store holds into its account's folder and empties the store, so
/// agy can be signed in to a new account `name`, whose folder is made first. `sign_in` runs agy;
/// whatever it ends with, a sign-in agy's store then holds is `name`'s, and with none the one saved
/// is put back.
pub fn add_agy(
    env: Lookup,
    host: &Host,
    name: &str,
    checks: &Checks,
    sign_in: &dyn Fn() -> Result<bool, String>,
) -> Result<bool, String> {
    let root = accounts::private_root(env)?;
    let agent = Agent {
        host,
        env,
        name: "agy".to_owned(),
        dir: root.join("agy"),
    };
    let default = default_store(host, "agy")?;
    let _swap = swap_lock(&agent)?;
    shield();
    recover(&agent, checks)?;
    let from = agent.occupant()?;
    let back = from
        .as_deref()
        .map(|from| agent.store_of(from))
        .transpose()?;
    quiet(&agent, &["agy".to_owned()], &[], checks)?;
    let held = look(&agent, &default)?;
    if from.is_none() && held.is_some() {
        return Err(unowned(&agent, name));
    }
    let resting = match &back {
        Some(back) => look(&agent, back)?,
        None => None,
    };
    if let (Some(back), Some(found)) = (&back, &resting) {
        return Err(format!(
            "{} holds a sign-in in {} while agy's own store holds its sign-in: move one of them \
aside, keeping it, and run this again",
            agent.key(from.as_deref().unwrap_or_default()),
            back.places[found.at]
        ));
    }
    let marker = accounts::agy_marker(env, name)?;
    // An empty folder is one an interrupted `add agy` made: signing in to it goes on.
    let resumed = from.as_deref() != Some(name)
        && accounts::own_dir(&marker).is_ok()
        && std::fs::read_dir(&marker).is_ok_and(|mut entries| entries.next().is_none());
    if !resumed && std::fs::symlink_metadata(&marker).is_ok() {
        return Err(format!("agy@{name} already exists"));
    }
    // A lone folder names agy's account without a marker; a second one needs it.
    agent.mark(from.as_deref())?;
    if !resumed {
        crate::khemoo::make_private_dir(&marker, false)
            .map_err(|error| format!("{}: {error}", marker.display()))?;
    }
    let outgoing = held.as_ref().and_then(|found| found.own.clone());
    let mut journal = Journal {
        from: from.clone(),
        to: name.to_owned(),
        phase: Phase::Begun,
        before: outgoing.as_ref().map(Secret::digest),
        moving: None,
    };
    agent.keep(&journal)?;
    if let (Some(outgoing), Some(back), Some(found)) = (&outgoing, &back, &held) {
        put(&agent, back, None, Some(outgoing))?;
        journal.phase = Phase::Saved;
        agent.keep(&journal)?;
        put(&agent, &default, Some(found), None)?;
    }
    journal.phase = Phase::Emptied;
    agent.keep(&journal)?;
    if let Some(from) = &from {
        println!("saved agy@{from}'s sign-in in its folder; agy's own store is empty");
    }
    let ran = sign_in();
    finish_sign_in(
        &agent,
        &default,
        back.as_ref(),
        from.as_deref(),
        name,
        journal.before.as_deref(),
    )?;
    ran
}

/// Ends an agy sign-in begun by emptying agy's store: a sign-in other than the one saved from it
/// (`before`, its digest) is `name`'s; the saved one, still there or put back from `from`'s folder
/// when the store is empty, stays `from`'s.
fn finish_sign_in(
    agent: &Agent,
    default: &Store,
    back: Option<&Store>,
    from: Option<&str>,
    name: &str,
    before: Option<&str>,
) -> Result<(), String> {
    let saved = match back {
        Some(back) => look(agent, back)?,
        None => None,
    };
    let now = look(agent, default)?;
    let now_digest = Found::digest(now.as_ref());
    if now_digest.is_some() && now_digest.as_deref() != before {
        // Made again if an interruption came before it was.
        let folder = accounts::agy_marker(agent.env, name)?;
        match crate::khemoo::make_private_dir(&folder, false) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(format!("{}: {error}", folder.display()));
            }
            _ => {}
        }
        agent.mark(Some(name))?;
        println!("agy's own store holds a new sign-in: it is agy@{name}'s");
        return agent.forget();
    }
    if let (Some(back), Some(copy)) = (back, saved) {
        if Found::digest(Some(&copy)).as_deref() != before {
            return Err(format!(
                "{} holds a sign-in other than the one saved there: look through it, then remove {}",
                back.places[copy.at],
                agent.journal_path().display()
            ));
        }
        if now.is_none() {
            put(agent, default, None, copy.own.as_ref())?;
        }
        put(agent, back, Some(&copy), None)?;
    }
    agent.mark(from)?;
    // Left only while empty, so no sign-in of any kind is lost.
    if let Ok(made) = accounts::agy_marker(agent.env, name) {
        let _ = std::fs::remove_dir(made);
    }
    println!(
        "agy was not signed in to a new account: {}",
        from.map_or_else(
            || "agy's own store stays empty".to_owned(),
            |from| format!("agy@{from}'s sign-in is agy's again")
        )
    );
    agent.forget()
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
mod logic_tests {
    use super::*;

    fn host(os: Os) -> Host {
        Host {
            os,
            home: PathBuf::from(if os == Os::Windows {
                r"C:\Users\dev-a"
            } else {
                "/home/dev-a"
            }),
            user: "dev-a".to_owned(),
            security: "/nonexistent/security".to_owned(),
            secret_tool: "/nonexistent/secret-tool".to_owned(),
            gdbus: "/nonexistent/gdbus".to_owned(),
            claude_config_dir: None,
            secure_storage: None,
            codex_home: None,
            credman: false,
            agy_file_only: false,
            codex_managed: Vec::new(),
            session_bus: true,
        }
    }

    #[test]
    fn each_os_reads_the_default_store_where_its_cli_keeps_it() {
        let mac = default_store(&host(Os::Mac), "claude").unwrap();
        assert_eq!(
            mac.places,
            [
                Place::Keychain {
                    service: "Claude Code-credentials".to_owned(),
                    account: "dev-a".to_owned()
                },
                Place::File(PathBuf::from("/home/dev-a/.claude/.credentials.json")),
            ]
        );
        assert_eq!(
            default_store(&host(Os::Linux), "claude").unwrap().places,
            [Place::File(PathBuf::from(
                "/home/dev-a/.claude/.credentials.json"
            ))]
        );
        let windows = host(Os::Windows);
        assert_eq!(
            default_store(&windows, "claude").unwrap().places,
            [Place::File(
                windows.home.join(".claude").join(".credentials.json")
            )]
        );
        assert_eq!(
            default_store(&windows, "codex").unwrap().places,
            [Place::File(windows.home.join(".codex").join("auth.json"))]
        );
        assert_eq!(
            default_store(&host(Os::Linux), "agy").unwrap().places,
            [
                Place::SecretService,
                Place::File(PathBuf::from(
                    "/home/dev-a/.gemini/antigravity-cli/antigravity-oauth-token"
                ))
            ]
        );
        assert_eq!(
            default_store(&host(Os::Mac), "agy").unwrap().places[0],
            Place::Keychain {
                service: "gemini".to_owned(),
                account: "antigravity".to_owned()
            }
        );
    }

    #[test]
    fn claude_and_codex_stores_carry_their_clis_own_locks() {
        let linux = host(Os::Linux);
        let default = default_store(&linux, "claude").unwrap();
        assert_eq!(
            (default.outer, default.inner),
            (
                vec![
                    LockSpec::Dir(PathBuf::from("/home/dev-a/.claude/.oauth_refresh.lock")),
                    LockSpec::Dir(PathBuf::from("/home/dev-a/.claude.lock")),
                ],
                vec![LockSpec::Dir(PathBuf::from(
                    "/home/dev-a/.claude/.storage-write.lock"
                ))]
            )
        );
        let folder = Path::new("/srv/agents/claude/claude-work");
        let account = account_store(&linux, "claude", folder).unwrap();
        assert_eq!(
            account.outer[1],
            LockSpec::Dir(PathBuf::from("/srv/agents/claude/claude-work.lock"))
        );
        let mac = account_store(&host(Os::Mac), "claude", folder).unwrap();
        assert_eq!(
            mac.write_to, 1,
            "a sign-in moved into a folder goes to its file"
        );
        assert_eq!(
            default_store(&linux, "codex").unwrap().outer,
            [
                LockSpec::File(PathBuf::from("/home/dev-a/.codex/auth.lock")),
                LockSpec::File(PathBuf::from("/home/dev-a/.codex/auth.json.lock")),
            ]
        );
    }

    #[test]
    fn a_default_store_moved_elsewhere_or_out_of_reach_is_refused() {
        let mut moved = host(Os::Linux);
        moved.claude_config_dir = Some("/elsewhere".to_owned());
        assert!(
            default_store(&moved, "claude")
                .unwrap_err()
                .contains("CLAUDE_CONFIG_DIR")
        );
        moved.claude_config_dir = Some("/home/dev-a/.claude".to_owned());
        assert!(
            default_store(&moved, "claude").is_ok(),
            "the default folder named"
        );
        let mut mac = host(Os::Mac);
        mac.claude_config_dir = Some("/home/dev-a/.claude".to_owned());
        assert!(
            default_store(&mac, "claude").is_err(),
            "on macOS a folder named names another Keychain item, even the default one"
        );
        let mut pinned = host(Os::Linux);
        pinned.secure_storage = Some(String::new());
        assert!(default_store(&pinned, "claude").is_ok());
        pinned.secure_storage = Some("/other".to_owned());
        assert!(default_store(&pinned, "claude").is_err());
        let mut codex = host(Os::Linux);
        codex.codex_home = Some("/other".to_owned());
        assert!(
            default_store(&codex, "codex")
                .unwrap_err()
                .contains("CODEX_HOME")
        );
        let mut credman = host(Os::Windows);
        credman.credman = true;
        assert!(
            default_store(&credman, "claude")
                .unwrap_err()
                .contains("Credential Manager")
        );
        assert!(
            default_store(&host(Os::Windows), "agy")
                .unwrap_err()
                .contains("Credential Manager"),
            "agy is refused on Windows"
        );
        let mut file_only = host(Os::Mac);
        file_only.agy_file_only = true;
        assert_eq!(default_store(&file_only, "agy").unwrap().places.len(), 1);
        let mut headless = host(Os::Linux);
        headless.session_bus = false;
        assert_eq!(
            default_store(&headless, "agy").unwrap().places,
            [Place::File(PathBuf::from(
                "/home/dev-a/.gemini/antigravity-cli/antigravity-oauth-token"
            ))],
            "with no session bus agy keeps its sign-in in the file"
        );
    }

    #[test]
    fn only_a_sign_in_in_its_clis_shape_is_moved() {
        let secret = |text: &str| Secret(text.to_owned());
        assert_eq!(
            signed_in(
                "claude",
                &secret(r#"{"claudeAiOauth": {"refreshToken": "r"}, "mcpOAuth": {}}"#)
            ),
            Ok(true)
        );
        assert_eq!(
            signed_in("claude", &secret(r#"{"mcpOAuth": {}}"#)),
            Ok(false)
        );
        assert!(
            signed_in("claude", &secret("7b22636c61756465")).is_err(),
            "hex security printed"
        );
        assert_eq!(
            signed_in("codex", &secret(r#"{"tokens": {"refresh_token": "r"}}"#)),
            Ok(true)
        );
        assert_eq!(
            signed_in("codex", &secret(r#"{"OPENAI_API_KEY": null}"#)),
            Ok(false)
        );
        assert_eq!(
            signed_in("agy", &secret("go-keyring-base64:eyJ9")),
            Ok(true)
        );
        assert!(signed_in("agy", &secret("0a1b2c")).is_err());
        let debug = format!("{:?}", secret("sk-ant-ort01-secret"));
        assert!(!debug.contains("secret"), "{debug}");
    }

    #[test]
    fn no_control_character_reaches_a_line_for_security() {
        let place = |account: &str| Place::Keychain {
            service: "Claude Code-credentials".to_owned(),
            account: account.to_owned(),
        };
        let value = Secret("{}".to_owned());
        assert!(place("dev-a").fits(&value).is_ok());
        let error = place("dev-a\ndelete-generic-password -s x")
            .fits(&value)
            .unwrap_err();
        assert!(error.contains("control character"), "{error}");
        assert!(
            place("dev-a")
                .fits(&Secret("{\"a\":\"\n\"}".to_owned()))
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_write_that_fails_leaves_no_copy_beside_its_place() {
        let dir = std::env::temp_dir().join(format!("swap-pending-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A directory in the way makes the rename fail after the file is written.
        std::fs::create_dir_all(dir.join("place/inside")).unwrap();
        assert!(write_file(&dir.join("place"), "sk-ant-secret").is_err());
        assert!(!dir.join("place.khemoo-new").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn of_another_processs_environment_only_its_store_is_kept() {
        let env = parse_environ(
            b"ANTHROPIC_API_KEY=sk-ant-x\0CODEX_HOME=/c\0CLAUDE_CONFIG_DIR=/d\0OPENAI_API_KEY=sk\0",
        );
        assert_eq!(
            env,
            [
                ("CODEX_HOME".to_owned(), "/c".to_owned()),
                ("CLAUDE_CONFIG_DIR".to_owned(), "/d".to_owned())
            ]
        );
    }

    #[test]
    fn a_user_that_could_end_a_line_for_security_is_refused() {
        for good in ["dev-a", "first.last", "dev_a", "dev@corp"] {
            assert_eq!(user_name(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "dev\ndelete-generic-password -s x",
            "dev a",
            "dev\"",
            "dév",
        ] {
            assert!(user_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_line_for_security_quotes_its_words() {
        assert_eq!(quoted(r#"a "b" \c"#), r#""a \"b\" \\c""#);
    }

    fn proc(pid: u32, name: &str, env: Option<&[(&str, &str)]>) -> Proc {
        Proc {
            pid,
            name: name.to_owned(),
            env: env.map(|env| {
                env.iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect()
            }),
        }
    }

    #[test]
    fn running_clis_on_a_moved_store_are_refused_and_claude_sessions_warned_of() {
        let default = Path::new("/home/dev-a/.claude");
        let work = PathBuf::from("/srv/agents/claude/claude-work");
        let other = "/srv/agents/claude/claude-other";
        let procs = [
            proc(10, "claude", Some(&[])),
            proc(11, "claude", Some(&[("CLAUDE_CONFIG_DIR", other)])),
            proc(12, "claude", None),
            proc(
                13,
                "claude",
                Some(&[
                    ("CLAUDE_CONFIG_DIR", "/srv/agents/claude/claude-work"),
                    ("CLAUDE_SECURESTORAGE_CONFIG_DIR", ""),
                ]),
            ),
        ];
        let (refused, warned) = running("claude", &procs, default, std::slice::from_ref(&work));
        assert!(refused.is_empty(), "{refused:?}");
        assert!(
            warned[0].starts_with("3 claude process(es) run (pid 10 11 13)"),
            "{warned:?}"
        );
        assert!(
            warned[1].starts_with("which sign-in claude pid 12 uses cannot be read"),
            "{warned:?}"
        );
        let on_folder = [proc(
            14,
            "claude",
            Some(&[("CLAUDE_CONFIG_DIR", "/srv/agents/claude/claude-work")]),
        )];
        let (refused, _) = running("claude", &on_folder, default, std::slice::from_ref(&work));
        assert_eq!(refused.len(), 1, "a session on the folder itself");
        let codex_default = Path::new("/home/dev-a/.codex");
        let codex_work = PathBuf::from("/srv/agents/codex/codex-work");
        for (env, blocks) in [
            (None, true),
            (Some(&[][..]), true),
            (Some(&[("CODEX_HOME", "/home/dev-a/.codex")][..]), true),
            (
                Some(&[("CODEX_HOME", "/srv/agents/codex/codex-work")][..]),
                true,
            ),
            (
                Some(&[("CODEX_HOME", "/srv/agents/codex/codex-other")][..]),
                false,
            ),
        ] {
            let (refused, warned) = running(
                "codex",
                &[proc(20, "codex", env)],
                codex_default,
                std::slice::from_ref(&codex_work),
            );
            assert_eq!(refused.len(), usize::from(blocks), "{env:?}");
            assert!(warned.is_empty());
        }
        for name in ["agy", "antigravity", "antigravity helper"] {
            let (refused, _) = running(
                "agy",
                &[proc(30, name, None)],
                Path::new("/home/dev-a/.gemini"),
                &[],
            );
            assert_eq!(refused.len(), 1, "{name}");
        }
        let (refused, warned) = running("agy", &[proc(31, "claude", None)], Path::new("/x"), &[]);
        assert!(refused.is_empty() && warned.is_empty());
    }

    #[test]
    fn a_journal_keeps_digests_and_never_a_sign_in() {
        let secret =
            Secret(r#"{"claudeAiOauth": {"refreshToken": "sk-ant-ort01-xyz"}}"#.to_owned());
        let journal = Journal {
            from: Some("home".to_owned()),
            to: "work".to_owned(),
            phase: Phase::Saved,
            before: Some(secret.digest()),
            moving: None,
        };
        let text = serde_json::to_string(&journal).unwrap();
        assert!(!text.contains("sk-ant"), "{text}");
        assert!(text.contains(r#""phase":"saved""#), "{text}");
        assert_eq!(serde_json::from_str::<Journal>(&text).unwrap(), journal);
        assert_eq!(secret.digest().len(), 64);
    }
}
