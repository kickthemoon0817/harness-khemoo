//! The built-in usage fetch of a Claude Code account: reads the access token of the account's own
//! sign-in, asks Anthropic's usage API with it, and writes the answer as a `json:` reading under the
//! state directory, `<state>/usage/claude@<name>.json`: the host's state under a projects folder,
//! so the projects that share an account share its one reading. The account's folder is the one
//! its ticks run with, and anything there (a tick, a status line, a hook) could write a file the
//! gate reads; the state directory is the harness's own.
//!
//! It never renews a token itself. Claude Code's refresh tokens rotate: a renewal whose answer is
//! not saved where Claude Code reads it leaves Claude Code holding a dead refresh token, which signs
//! the account out. When the token has expired, a one-word Claude Code call on the folder renews
//! it ([`RENEW_ARGS`]), and Claude Code saves the renewal to its own store; the fetch then reads the
//! store again.
//!
//! The token stays in memory: it reaches curl on its stdin, never in an argument, and no error,
//! log or file holds it, nor the email or organization the store may hold beside it. The reading
//! holds only the percentages and reset times.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::accounts::Account;
use crate::dashboard::files;
use crate::usage::Lookup;

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const SECURITY_TIMEOUT: Duration = Duration::from_secs(10);
/// Leaves the usage request its own time within the fetch's minute.
const RENEW_TIMEOUT: Duration = Duration::from_secs(40);
/// The call that has Claude Code renew an expired token. `claude auth status` reports the sign-in
/// without renewing it on macOS (Claude Code 2.1.353); a real request renews it, which costs a
/// tiny amount of the account's usage, and only while the account sits idle past its token's 8
/// hours. The cheapest model and one turn keep it tiny; no built-in tool (`--tools ""`), no MCP
/// server, no settings file and so no hook (`--restricted`), and no skill leave it nothing to act
/// with, and nothing of it is saved. The prompt follows `-p` directly: `--tools` takes every word
/// up to the next flag.
const RENEW_ARGS: &[&str] = &[
    "-p",
    "Reply with the single word ok.",
    "--model",
    "haiku",
    "--max-turns",
    "1",
    "--tools",
    "",
    "--restricted",
    "--strict-mcp-config",
    "--disable-slash-commands",
    "--no-session-persistence",
];
const CURL_MAX_TIME_S: u64 = 15;
/// curl's own `--max-time` ends the request; this much later the process is stopped.
const CURL_SLACK: Duration = Duration::from_secs(5);
const CURL_TIMEOUT: Duration = Duration::from_secs(CURL_MAX_TIME_S + CURL_SLACK.as_secs());
/// A sign-in store or an API answer larger than this is not one.
const OUTPUT_LIMIT: usize = 1 << 20;
/// What `security find-generic-password` exits with when there is no such item, and when the
/// Keychain is locked: Claude Code reads the folder's file then, as it does when security hangs.
const SECURITY_NOT_FOUND: i32 = 44;
const SECURITY_LOCKED: i32 = 36;
const LOCK_WAIT: Duration = Duration::from_secs(1);
/// How long a program's output may stay open after it ended or was stopped.
const DRAIN_GRACE: Duration = Duration::from_secs(1);

/// Where Claude Code keeps a folder's sign-in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Store {
    /// A macOS Keychain generic password, by its service.
    Keychain(String),
    /// A JSON file.
    File(PathBuf),
}

impl fmt::Display for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Keychain(service) => write!(f, "the Keychain item '{service}'"),
            Self::File(path) => write!(f, "{}", path.display()),
        }
    }
}

/// The stores Claude Code reads the folder's sign-in from, in its order (seen with Claude Code
/// 2.1.353, and as its documentation gives them): on macOS the folder's Keychain item, then
/// `<folder>/.credentials.json`; elsewhere the file. `CLAUDE_SECURESTORAGE_CONFIG_DIR`, which would
/// name one store in place of every folder's, is not read: a tick, the sign-in check and the
/// renewal all run without it (`crate::accounts::credentials`), so the folder's own store is the
/// one Claude Code uses for the account, except while the default store holds the account's
/// sign-in: they then run with it empty, and the default's stores are read
/// ([`crate::swap::claude_default_stores`]). On Windows `CLAUDE_CODE_FORCE_WINDOWS_CREDMAN` moves
/// the sign-in to the Credential Manager, which this does not read.
pub fn stores(env: Lookup, dir: &Path) -> Result<Vec<Store>, String> {
    if cfg!(windows) && env("CLAUDE_CODE_FORCE_WINDOWS_CREDMAN").is_some() {
        return Err(
            "CLAUDE_CODE_FORCE_WINDOWS_CREDMAN keeps the sign-in in the Credential Manager, which the built-in fetch does not read"
                .to_owned(),
        );
    }
    if let Some(stores) = crate::swap::claude_default_stores(dir) {
        return Ok(stores);
    }
    let file = Store::File(dir.join(".credentials.json"));
    if cfg!(target_os = "macos") {
        Ok(vec![
            Store::Keychain(crate::khemoo::keychain_service(dir)),
            file,
        ])
    } else {
        Ok(vec![file])
    }
}

/// The programs and the address the fetch uses, which a test stands in for.
struct Tools {
    security: String,
    /// How long security(1) may take before the Keychain is passed over, as Claude Code passes it.
    security_timeout: Duration,
    curl: String,
    usage_url: String,
    /// The protocols curl may use: HTTPS alone but in a test's.
    proto: &'static str,
}

impl Tools {
    /// The system's own security(1) and curl, never ones PATH names. A debug build, which the
    /// tests run, takes a stand-in for each from `KHEMOO_TEST_SECURITY` and `HARNESS_TEST_CURL`,
    /// so no test asks the owner's Keychain or Anthropic; a release build has no such door.
    fn real(env: Lookup) -> Self {
        let curl = if cfg!(windows) {
            r"C:\Windows\System32\curl.exe"
        } else {
            "/usr/bin/curl"
        };
        Self {
            security: stand_in(env, "KHEMOO_TEST_SECURITY", "/usr/bin/security"),
            security_timeout: SECURITY_TIMEOUT,
            curl: stand_in(env, "HARNESS_TEST_CURL", curl),
            // No unit test reaches Anthropic, even one that forgets its stand-in.
            usage_url: if cfg!(test) {
                "http://127.0.0.1:9/api/oauth/usage".to_owned()
            } else {
                USAGE_URL.to_owned()
            },
            proto: "=https",
        }
    }
}

fn stand_in(env: Lookup, key: &str, real: &str) -> String {
    #[cfg(debug_assertions)]
    if let Some(stand_in) = env(key).or_else(|| crate::config::env_nonempty(key)) {
        return stand_in;
    }
    #[cfg(not(debug_assertions))]
    let _ = (env, key);
    // A unit test that forgets its stand-in fails rather than ask the owner's Keychain.
    if cfg!(test) {
        "/nonexistent/stand-in".to_owned()
    } else {
        real.to_owned()
    }
}

/// An access token, its characters held to those of a bearer token so it can sit in curl's config
/// unquoted by anything but its quotes. Its `Debug` never shows it.
struct Token(String);

impl Token {
    fn parse(text: &str) -> Option<Self> {
        (!text.is_empty()
            && text.len() <= 4096
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte)))
        .then(|| Self(text.to_owned()))
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

/// The part of a stored sign-in the fetch reads: `claudeAiOauth`'s access token and its end, in
/// milliseconds when the store gives one.
#[derive(Debug)]
struct SignIn {
    token: Token,
    expires_at_ms: Option<u64>,
}

impl SignIn {
    fn ends_before(&self, at_ms: u64) -> bool {
        self.expires_at_ms.is_some_and(|end| end <= at_ms)
    }
}

/// Where the built-in fetch keeps `account`'s reading.
pub fn reading_path(state: &Path, account: &Account) -> PathBuf {
    state.join("usage").join(format!("{}.json", account.key()))
}

/// What a fetch that did not fail did.
#[derive(Debug, PartialEq, Eq)]
pub enum Fetched {
    Written,
    /// Another fetch of the account holds its lock, and writes the reading.
    Busy,
    /// The token has expired, and this fetch leaves renewing it to the launcher's ([`renew`]).
    Expired,
}

/// The built-in fetch of one account, with everything it reads from the settings taken up front,
/// so it can run on a thread of its own.
pub struct Fetcher {
    tools: Tools,
    stores: Vec<Store>,
    claude: String,
    account: Account,
    reading: PathBuf,
    renews: bool,
}

impl Fetcher {
    /// The fetch of `account`, writing `reading`, its [`reading_path`].
    pub fn new(env: Lookup, account: &Account, reading: &Path) -> Result<Self, String> {
        Ok(Self {
            tools: Tools::real(env),
            stores: stores(env, &account.dir)?,
            claude: crate::accounts::bin(env, "claude"),
            account: account.clone(),
            reading: reading.to_owned(),
            renews: true,
        })
    }

    /// The same fetch, using the token only while it is valid and leaving an expired one to the
    /// launcher's fetch, as a listing's does: its short deadline could stop Claude Code after it
    /// renewed the token but before it saved the renewal, and the refresh token it then holds is
    /// spent, which signs the account out.
    #[must_use]
    pub fn without_renewal(mut self) -> Self {
        self.renews = false;
        self
    }

    /// Runs it, each step given at most what is left before `deadline`, and keeps when and why
    /// it failed beside the reading ([`last_failure`]), or clears that once it writes one.
    pub fn run(&self, deadline: Instant) -> Result<Fetched, String> {
        let renew = || {
            if self.renews {
                renew(&self.claude, &self.account, std::env::vars(), deadline)
            } else {
                Ok(Renewal::Refused)
            }
        };
        // Not while `khemoo accounts use` moves the sign-in: a store read half moved, or a renewal
        // of a sign-in being moved, would spend it.
        let account_dir = self.account.dir.parent().unwrap_or(&self.account.dir);
        let fetched = crate::swap::hold(&self.account.agent, account_dir).and_then(|_held| {
            // Chosen again under the lock: a use may have moved the sign-in since the fetch was
            // made.
            let stores = crate::swap::stores_now(&self.account.dir, &self.stores)?;
            fetch_with(
                &self.tools,
                &stores,
                &self.reading,
                &renew,
                super::now_ms(),
                deadline,
            )
        });
        keep_outcome(&self.reading, fetched)
    }
}

/// Keeps when and why a built-in fetch of `reading` failed beside it ([`last_failure`]), or clears
/// that once the fetch wrote one.
pub(super) fn keep_outcome(
    reading: &Path,
    fetched: Result<Fetched, String>,
) -> Result<Fetched, String> {
    let kept = failure_path(reading);
    match &fetched {
        Ok(Fetched::Written) => match std::fs::remove_file(&kept) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(format!("{}: {error}", kept.display()));
            }
            _ => {}
        },
        // Not a failure: kept as one, it would hold back the launcher's fetch, which renews.
        Ok(Fetched::Busy | Fetched::Expired) => {}
        Err(why) => {
            let failure = json!({"at_ms": super::now_ms(), "reason": why}).to_string();
            files::write_replacing(&kept, &failure)
                .map_err(|error| format!("{why}; {}: {error}", kept.display()))?;
        }
    }
    fetched
}

/// When the built-in fetch of a reading last failed, and why: what no reading shows in its place.
#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub at_ms: u64,
    pub reason: String,
}

fn failure_path(reading: &Path) -> PathBuf {
    let mut path = reading.as_os_str().to_owned();
    path.push(".failed");
    PathBuf::from(path)
}

/// The last failure of the fetch writing `reading`, since its last success.
pub fn last_failure(reading: &Path) -> Option<Failure> {
    let text = files::read_text_limited(&failure_path(reading), 4096).ok()?;
    let doc: Value = serde_json::from_str(&text).ok()?;
    let reason = doc.get("reason").and_then(Value::as_str)?;
    Some(Failure {
        at_ms: doc.get("at_ms").and_then(Value::as_u64)?,
        reason: reason
            .chars()
            .filter(|c| !c.is_control())
            .take(512)
            .collect(),
    })
}

/// Whether a renewal ran.
#[derive(Debug, PartialEq, Eq)]
enum Renewal {
    Ran,
    /// It is not this fetch's to run.
    Refused,
}

/// Has Claude Code renew the account's expired token through [`RENEW_ARGS`], on the folder with the
/// environment the sign-in check gets of `inherited`, so no credential variable outranks the
/// folder's sign-in, and in the folder, so no project's `.claude/settings.json` of the caller's
/// working directory applies. Claude Code saves the renewal to its own store. Any exit will do: a
/// call refused, at the account's limit say, may still have renewed it, and the store read again
/// shows whether it did. Inside a tick (`HARNESS_TICK` in `inherited`) it is refused: the call is
/// paid, and an agent running `harness accounts` or `harness usage fetch` must not start one.
fn renew(
    claude: &str,
    account: &Account,
    inherited: impl Iterator<Item = (String, String)>,
    deadline: Instant,
) -> Result<Renewal, String> {
    let inherited: Vec<(String, String)> = inherited.collect();
    if inherited
        .iter()
        .any(|(name, value)| name == "HARNESS_TICK" && !value.is_empty())
    {
        return Ok(Renewal::Refused);
    }
    let env = crate::accounts::check_env(inherited.into_iter(), account);
    let (status, _) = run(
        claude,
        RENEW_ARGS,
        b"",
        within(deadline, RENEW_TIMEOUT)?,
        &env,
        Some(&account.dir),
        false,
    )
    .map_err(|why| format!("could not run Claude Code to renew the expired token: {why}"))?;
    match status {
        Some(_) => Ok(Renewal::Ran),
        None => Err("Claude Code was stopped before it renewed the expired token".to_owned()),
    }
}

/// What is left of `limit` before `deadline`, or why nothing is.
pub(super) fn within(deadline: Instant, limit: Duration) -> Result<Duration, String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("the fetch ran out of time".to_owned());
    }
    Ok(left.min(limit))
}

fn fetch_with(
    tools: &Tools,
    stores: &[Store],
    cache: &Path,
    renew: &dyn Fn() -> Result<Renewal, String>,
    now_ms: u64,
    deadline: Instant,
) -> Result<Fetched, String> {
    let Some(_lock) = single_flight(cache)? else {
        return Ok(Fetched::Busy);
    };
    let mut sign_in = read_sign_in(tools, stores, deadline)?;
    // Renewed only once it has expired: a token still valid, however nearly ended, is used as it
    // is, since Claude Code's own margin may be shorter, and a call before it would be paid for
    // and renew nothing. One that ends on its way to the API is a failed fetch, tried again later.
    if sign_in.ends_before(now_ms) {
        if renew()? == Renewal::Refused {
            return Ok(Fetched::Expired);
        }
        sign_in = read_sign_in(tools, stores, deadline)?;
        if sign_in.ends_before(now_ms) {
            return Err(
                "the sign-in has expired and Claude Code did not renew it: sign the account in again"
                    .to_owned(),
            );
        }
    }
    let answer = ask_usage(tools, &sign_in.token, deadline)?;
    let document = reading_document(&answer, super::now_ms())?;
    files::write_replacing(cache, &document)
        .map_err(|error| format!("{}: {error}", cache.display()))?;
    Ok(Fetched::Written)
}

/// Holds `<cache>.lock` while the fetch runs, or `None` while another process holds it. It is
/// tried for a moment first: a process forked elsewhere in this one holds a copy of the lock until
/// it execs. The lock is opened without blocking and refused unless it is a regular file, so a
/// FIFO planted in its place cannot hang the launcher.
pub(super) fn single_flight(cache: &Path) -> Result<Option<File>, String> {
    if let Some(dir) = cache.parent() {
        files::prepare_private_dir(dir)?;
    }
    let mut path = cache.as_os_str().to_owned();
    path.push(".lock");
    let path = PathBuf::from(path);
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
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < LOCK_WAIT => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("{}: {error}", path.display()));
            }
        }
    }
}

/// The first store that holds a sign-in, read as Claude Code reads them. A store that fails
/// otherwise than Claude Code passes over stops the search: reading past it could find an older
/// sign-in than the one Claude Code uses.
fn read_sign_in(tools: &Tools, stores: &[Store], deadline: Instant) -> Result<SignIn, String> {
    for store in stores {
        let text = match store {
            Store::Keychain(service) => read_keychain(tools, service, deadline)?,
            Store::File(path) => read_file(path)?,
        };
        if let Some(text) = text {
            return parse_sign_in(&text).map_err(|why| format!("{store}: {why}"));
        }
    }
    let looked: Vec<String> = stores.iter().map(ToString::to_string).collect();
    Err(format!(
        "no Claude Code sign-in in {}: sign the account in",
        looked.join(" or ")
    ))
}

fn read_keychain(
    tools: &Tools,
    service: &str,
    deadline: Instant,
) -> Result<Option<String>, String> {
    let (status, stdout) = run(
        &tools.security,
        &["find-generic-password", "-s", service, "-w"],
        b"",
        within(deadline, tools.security_timeout)?,
        &system_env(),
        None,
        true,
    )?;
    match status {
        Some(0) => String::from_utf8(stdout)
            .map(|text| Some(text.trim_end_matches('\n').to_owned()))
            .map_err(|_| format!("the Keychain item '{service}' is not text")),
        Some(SECURITY_NOT_FOUND | SECURITY_LOCKED) | None => Ok(None),
        Some(code) => Err(format!(
            "security could not read the Keychain item '{service}' (exit {code})"
        )),
    }
}

fn read_file(path: &Path) -> Result<Option<String>, String> {
    let file = match crate::regular::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let mut text = String::new();
    file.take(OUTPUT_LIMIT as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if text.len() > OUTPUT_LIMIT {
        return Err(format!(
            "{}: larger than {OUTPUT_LIMIT} bytes",
            path.display()
        ));
    }
    Ok(Some(text))
}

/// `claudeAiOauth.accessToken` and `.expiresAt` of the stored JSON. The store may hold MCP
/// servers' tokens beside it, which are never read.
fn parse_sign_in(text: &str) -> Result<SignIn, String> {
    // serde's message is not passed on: it may quote what it failed on.
    let doc: Value = serde_json::from_str(text).map_err(|_| "is not JSON".to_owned())?;
    let oauth = doc
        .get("claudeAiOauth")
        .filter(|oauth| oauth.is_object())
        .ok_or("holds no claudeAiOauth sign-in")?;
    let token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .and_then(Token::parse)
        .ok_or("holds no access token of a token's characters")?;
    let expires_at_ms = match oauth.get("expiresAt") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_u64().ok_or("its expiresAt is not milliseconds")?),
    };
    Ok(SignIn {
        token,
        expires_at_ms,
    })
}

/// Asks the usage API, the token in a header curl reads from its stdin.
fn ask_usage(tools: &Tools, token: &Token, deadline: Instant) -> Result<Value, String> {
    let timeout = within(deadline, CURL_TIMEOUT)?;
    let config = format!(
        "header = \"Authorization: Bearer {}\"\n\
         header = \"anthropic-beta: oauth-2025-04-20\"\n\
         header = \"Content-Type: application/json\"\n",
        token.0
    );
    let max_time = timeout
        .saturating_sub(CURL_SLACK)
        .as_secs()
        .max(1)
        .to_string();
    let (status, stdout) = run(
        &tools.curl,
        // -q first, so no .curlrc adds to the request.
        // No proxy: a proxy variable in the environment would see the token's request.
        &[
            "-q",
            "--silent",
            "--proto",
            tools.proto,
            "--noproxy",
            "*",
            "--max-time",
            &max_time,
            "--config",
            "-",
            "--write-out",
            "\n%{http_code}",
            "--url",
            &tools.usage_url,
        ],
        config.as_bytes(),
        timeout,
        &system_env(),
        None,
        true,
    )?;
    match status {
        Some(0) => {}
        Some(code) => return Err(format!("curl failed asking the usage API (exit {code})")),
        None => return Err("curl was stopped asking the usage API".to_owned()),
    }
    let text = String::from_utf8_lossy(&stdout);
    let (body, code) = text.rsplit_once('\n').unwrap_or(("", text.as_ref()));
    if code != "200" {
        return Err(format!("the usage API answered HTTP {code}"));
    }
    serde_json::from_str(body).map_err(|_| "the usage API's answer is not JSON".to_owned())
}

/// The usage API's answer as a `json:` reading of windows `five_hour` (300 minutes) and `weekly`
/// (10080), named as a `claude-cache` reading names them, so `USAGE_STEPS_claude_<window>` applies
/// alike. Every plan has a weekly limit, so an answer without `seven_day` is refused rather than
/// read as unused. A null `five_hour` is a plan without a five-hour limit only when the answer's
/// `limits` says so ([`no_five_hour_limit`]); the reading then lists `weekly` alone, and otherwise
/// there is none: a missing figure could as well be a broken answer, which must start nothing.
fn reading_document(answer: &Value, now_ms: u64) -> Result<String, String> {
    let window = |name: &str| -> Result<Option<(f64, Option<String>)>, String> {
        let Some(window) = answer.get(name).filter(|window| !window.is_null()) else {
            return Ok(None);
        };
        let used = window
            .get("utilization")
            .and_then(Value::as_f64)
            .filter(|used| used.is_finite() && *used >= 0.0)
            .ok_or_else(|| format!("the usage API's {name} has no utilization"))?;
        let resets = match window.get("resets_at") {
            None | Some(Value::Null) => None,
            Some(at) => Some(
                at.as_str()
                    .and_then(reset_time)
                    .ok_or_else(|| format!("the usage API's {name} resets_at is not a time"))?,
            ),
        };
        Ok(Some((used, resets)))
    };
    let five_hour = window("five_hour")?;
    if five_hour.is_none() {
        no_five_hour_limit(answer)?;
    }
    let weekly = window("seven_day")?.ok_or("the usage API's answer has no seven_day window")?;
    let windows: Vec<Value> = [
        five_hour.map(|five_hour| ("five_hour", 300, five_hour)),
        Some(("weekly", 10_080, weekly)),
    ]
    .into_iter()
    .flatten()
    .map(|(name, minutes, (used, resets))| {
        json!({"name": name, "used_pct": used, "window_minutes": minutes, "resets_at": resets})
    })
    .collect();
    Ok(json!({"timestamp": now_ms, "windows": windows}).to_string())
}

/// Whether the answer's `limits`, the plan's limits, shows it has no five-hour one: present, not
/// empty, and every entry of group `weekly`. An empty list shows nothing of the plan. The five-hour limit is the meter kind and group `session` (as
/// Claude Code 2.1.353 describes the answer); an entry of any other group might be it under a new
/// name, so it is refused too.
fn no_five_hour_limit(answer: &Value) -> Result<(), String> {
    let limits = answer
        .get("limits")
        .and_then(Value::as_array)
        .filter(|limits| !limits.is_empty())
        .ok_or(
            "the usage API's answer has no five_hour window and no limits to show the plan has none",
        )?;
    for limit in limits {
        let field = |name: &str| limit.get(name).and_then(Value::as_str);
        if field("kind") == Some("session") || field("group") == Some("session") {
            return Err(
                "the usage API's answer has no five_hour window, though its limits list one"
                    .to_owned(),
            );
        }
        if field("group") != Some("weekly") {
            return Err(
                "the usage API's answer has no five_hour window, and its limits list one that is not weekly"
                    .to_owned(),
            );
        }
    }
    Ok(())
}

/// `2026-05-16T09:00:00.576859+00:00` as `2026-05-16T09:00:00Z`, as the usual fetch writes it;
/// `None` for anything but a UTC time.
fn reset_time(text: &str) -> Option<String> {
    let seconds = text
        .strip_suffix("+00:00")
        .or_else(|| text.strip_suffix('Z'))?;
    let whole = seconds.split_once('.').map_or(seconds, |(whole, _)| whole);
    let normal = format!("{whole}Z");
    (normal.len() == 20 && crate::supervisor::epoch_of(&normal).is_some()).then_some(normal)
}

/// Runs `program` with `input` on its stdin, the environment `env` alone and, given one, the working
/// directory `dir`, waiting at most `timeout`: its exit code (`None` when it was stopped or killed by
/// a signal) and, with `output`, at most [`OUTPUT_LIMIT`] bytes of its stdout. stderr is discarded,
/// as it may echo what it was given. It runs in a process group of its own, so a timeout stops
/// whatever it started too, and nothing it left holding its stdout can hold the fetch past a short
/// drain.
pub(super) fn run(
    program: &str,
    args: &[&str],
    input: &[u8],
    timeout: Duration,
    env: &[(String, String)],
    dir: Option<&Path>,
    output: bool,
) -> Result<(Option<i32>, Vec<u8>), String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(if output {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null())
        .env_clear()
        .envs(env.iter().cloned());
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .spawn()
        .map_err(|error| format!("{program}: {error}"))?;
    // The input is a few hundred bytes, which the pipe holds whole before the child reads it.
    if let Some(mut stdin) = child.stdin.take()
        && let Err(error) = stdin.write_all(input)
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        stop(&mut child);
        return Err(format!("{program}: {error}"));
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let _ = stdout.take(OUTPUT_LIMIT as u64 + 1).read_to_end(&mut kept);
            let _ = sender.send(kept);
        });
    } else {
        let _ = sender.send(Vec::new());
    }
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if start.elapsed() > timeout => {
                stop(&mut child);
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                stop(&mut child);
                return Err(format!("{program}: {error}"));
            }
        }
    };
    let stdout = if let Ok(stdout) = receiver.recv_timeout(DRAIN_GRACE) {
        stdout
    } else {
        // Something it started still holds the pipe, so its group still exists and its id
        // cannot have been reused.
        kill_group(&child);
        receiver
            .recv_timeout(DRAIN_GRACE)
            .map_err(|_| format!("{program} left its output open"))?
    };
    if stdout.len() > OUTPUT_LIMIT {
        return Err(format!("{program} printed more than {OUTPUT_LIMIT} bytes"));
    }
    Ok((status.and_then(|status| status.code()), stdout))
}

/// Stops the child and everything in its group while the child is still unreaped, so the group
/// id is still its.
pub(super) fn stop(child: &mut std::process::Child) {
    kill_group(child);
    let _ = child.kill();
    let _ = child.wait();
}

pub(super) fn kill_group(child: &std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id())
        && let Some(pid) = rustix::process::Pid::from_raw(pid)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    #[cfg(not(unix))]
    let _ = child;
}

/// What security(1) and curl run with: the system's own directories on PATH, the home folder
/// (Windows: the system root, which its sockets need), and nothing else. No credential variable,
/// proxy, CA bundle or TLS key log of the caller's reaches them.
fn system_env() -> Vec<(String, String)> {
    let kept = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| (name.to_owned(), value))
    };
    if cfg!(windows) {
        kept("SystemRoot").into_iter().collect()
    } else {
        std::iter::once(("PATH".to_owned(), "/usr/bin:/bin".to_owned()))
            .chain(kept("HOME"))
            .collect()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const FRESH: &str = "sk-ant-oat01-FRESH_token-0123456789";
    const RENEWED: &str = "sk-ant-oat01-RENEWED_token-0123456789";
    const REFRESH: &str = "sk-ant-ort01-REFRESH_token-0123456789";
    const NOW: u64 = 1_800_000_000_000;

    /// A usage API on loopback: answers each request with `status` and `body`, keeping what came.
    struct Api {
        url: String,
        seen: Arc<Mutex<Vec<String>>>,
    }

    fn api(status: u16, body: &'static str) -> Api {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/oauth/usage", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut request = Vec::new();
                let mut chunk = [0_u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => request.extend_from_slice(&chunk[..count]),
                    }
                }
                kept.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request).into_owned());
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Api { url, seen }
    }

    const USAGE: &str = r#"{"five_hour": {"utilization": 41.5, "resets_at": "2026-12-20T09:00:00.576859+00:00"},
        "seven_day": {"utilization": 12.0, "resets_at": "2026-12-24T00:00:00+00:00"}, "seven_day_opus": null}"#;

    struct Scratch {
        dir: PathBuf,
    }

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "harness-claude-fetch-{}-{}",
                std::process::id(),
                getrandom_suffix()
            ));
            std::fs::create_dir_all(dir.join("usage")).unwrap();
            Self { dir }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }

        /// A fake security(1) answering `find-generic-password -s <service> -w` from
        /// `<dir>/keychain/<service>`, exiting 44 without it, and logging each call.
        fn security(&self) -> String {
            let path = self.path("security");
            crate::accounts::tests::write_executable(
                &path,
                &format!(
                    "#!/bin/sh\necho \"$*\" >> '{0}/security.log'\n[ -e '{0}/security.fail' ] && exit \"$(cat '{0}/security.fail')\"\n\
                     [ -e '{0}/security.hang' ] && exec sleep 30\n\
                     [ -e \"{0}/keychain/$3\" ] || exit 44\ncat \"{0}/keychain/$3\"\n",
                    self.dir.display()
                ),
            );
            path.display().to_string()
        }

        fn tools(&self, api: &Api) -> Tools {
            Tools {
                security: self.security(),
                security_timeout: SECURITY_TIMEOUT,
                curl: "/usr/bin/curl".to_owned(),
                usage_url: api.url.clone(),
                proto: "=http",
            }
        }

        fn store(&self) -> Store {
            Store::File(self.path(".credentials.json"))
        }

        fn cache(&self) -> PathBuf {
            self.path("usage").join("claude@work.json")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn getrandom_suffix() -> u64 {
        let mut bytes = [0_u8; 8];
        getrandom::getrandom(&mut bytes).unwrap();
        u64::from_le_bytes(bytes)
    }

    fn stored(token: &str, expires_at: u64) -> String {
        json!({
            "mcpOAuth": {"server|1": {"accessToken": "mcp-secret-token", "expiresAt": 0}},
            "claudeAiOauth": {"accessToken": token, "refreshToken": REFRESH, "expiresAt": expires_at,
                "scopes": ["user:inference"], "subscriptionType": "max"},
        })
        .to_string()
    }

    // A renewal's type, which may fail.
    #[allow(clippy::unnecessary_wraps)]
    fn no_renewal() -> Result<Renewal, String> {
        Ok(Renewal::Ran)
    }

    /// The tests' environment less the marker a tick sets, so they renew as the launcher does
    /// even when a tick runs them.
    fn outside_a_tick() -> impl Iterator<Item = (String, String)> {
        std::env::vars().filter(|(name, _)| name != "HARNESS_TICK")
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    fn cache_of(scratch: &Scratch) -> Value {
        serde_json::from_str(&std::fs::read_to_string(scratch.cache()).unwrap()).unwrap()
    }

    #[test]
    fn a_fresh_token_reads_the_usage_into_the_cache() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &no_renewal,
            NOW,
            later(),
        )
        .unwrap();
        let cache = cache_of(&scratch);
        assert_eq!(
            cache["windows"],
            json!([
                {"name": "five_hour", "used_pct": 41.5, "window_minutes": 300,
                    "resets_at": "2026-12-20T09:00:00Z"},
                {"name": "weekly", "used_pct": 12.0, "window_minutes": 10_080,
                    "resets_at": "2026-12-24T00:00:00Z"},
            ])
        );
        assert!(cache["timestamp"].as_u64().unwrap() > 1_700_000_000_000);
        let reading =
            crate::usage::sources::read(&crate::usage::Source::Json(scratch.cache())).unwrap();
        assert_eq!(reading.windows.len(), 2);
        let seen = api.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let request = seen[0].to_ascii_lowercase();
        assert!(request.starts_with("get /api/oauth/usage "), "{request}");
        assert!(request.contains(&format!(
            "authorization: bearer {}",
            FRESH.to_ascii_lowercase()
        )));
        assert!(request.contains("anthropic-beta: oauth-2025-04-20"));
        assert!(request.contains("content-type: application/json"));
    }

    #[test]
    fn the_cache_is_owner_only_and_holds_no_token_or_identity() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &no_renewal,
            NOW,
            later(),
        )
        .unwrap();
        let meta = std::fs::metadata(scratch.cache()).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let text = std::fs::read_to_string(scratch.cache()).unwrap();
        for secret in [FRESH, REFRESH, "mcp-secret-token", "max"] {
            assert!(!text.contains(secret), "{text}");
        }
        assert!(!scratch.path("usage/claude@work.json.new").exists());
        let dir = std::fs::metadata(scratch.path("usage")).unwrap();
        assert_eq!(dir.permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn the_cache_is_replaced_whole_never_through_a_planted_link() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        std::fs::write(scratch.path("elsewhere"), "kept").unwrap();
        std::os::unix::fs::symlink(
            scratch.path("elsewhere"),
            scratch.path("usage/claude@work.json.new"),
        )
        .unwrap();
        std::fs::write(scratch.cache(), "old").unwrap();
        fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &no_renewal,
            NOW,
            later(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(scratch.path("elsewhere")).unwrap(),
            "kept"
        );
        assert!(cache_of(&scratch)["windows"].is_array());
    }

    #[test]
    fn an_expired_token_is_renewed_by_claude_code_and_read_again() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let credentials = scratch.path(".credentials.json");
        std::fs::write(&credentials, stored(FRESH, NOW - 1)).unwrap();
        let renewals = std::cell::Cell::new(0);
        // As Claude Code does on a real call: the renewal saved to the store, every other key kept.
        let renew = || {
            renewals.set(renewals.get() + 1);
            std::fs::write(&credentials, stored(RENEWED, NOW + 3_600_000)).unwrap();
            Ok(Renewal::Ran)
        };
        fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &renew,
            NOW,
            later(),
        )
        .unwrap();
        assert_eq!(renewals.get(), 1);
        let seen = api.seen.lock().unwrap();
        assert!(seen[0].contains(RENEWED) && !seen[0].contains(FRESH));
    }

    fn account_in(scratch: &Scratch) -> Account {
        Account {
            agent: "claude".to_owned(),
            name: "work".to_owned(),
            dir: scratch.dir.clone(),
        }
    }

    /// A fake claude as Claude Code 2.1.353 behaves on macOS with an expired token: `auth status`
    /// reports the sign-in and leaves the token as it was, and a `-p` call renews it, saving the
    /// renewal to the folder's store and keeping the store's other keys. Each call logs its
    /// arguments, one a line, its working directory and its environment.
    fn renewing_claude(scratch: &Scratch) -> String {
        let claude = scratch.path("claude");
        crate::accounts::tests::write_executable(
            &claude,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}/claude.args'\npwd -P > '{0}/claude.pwd'\n\
                 env > '{0}/claude.env'\n\
                 if [ \"$1\" = -p ]; then\n\
                 printf '%s' '{1}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\"\necho ok\n\
                 else\necho '{{\"loggedIn\": true, \"email\": \"owner@example.com\"}}'\nfi\n",
                scratch.dir.display(),
                stored(RENEWED, NOW + 3_600_000)
            ),
        );
        claude.display().to_string()
    }

    #[test]
    fn a_one_word_call_renews_in_the_account_folder_with_no_credential_variable() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let credentials = scratch.path(".credentials.json");
        std::fs::write(&credentials, stored(FRESH, NOW - 1)).unwrap();
        let account = account_in(&scratch);
        let claude = renewing_claude(&scratch);
        let inherited = [
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/home/owner"),
            ("ANTHROPIC_API_KEY", "sk-ant-api03-caller"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-caller"),
            ("ANTHROPIC_AUTH_TOKEN", "caller-auth-token"),
            ("CLAUDE_CONFIG_DIR", "/elsewhere"),
            ("GH_TOKEN", "ghp_caller"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let renewal = || renew(&claude, &account, inherited.clone().into_iter(), later());
        fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &renewal,
            NOW,
            later(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(scratch.path("claude.args")).unwrap(),
            "-p\nReply with the single word ok.\n--model\nhaiku\n--max-turns\n1\n--tools\n\n\
             --restricted\n--strict-mcp-config\n--disable-slash-commands\n--no-session-persistence\n"
        );
        assert_eq!(
            std::fs::read_to_string(scratch.path("claude.pwd")).unwrap(),
            format!("{}\n", scratch.dir.canonicalize().unwrap().display())
        );
        let env = std::fs::read_to_string(scratch.path("claude.env")).unwrap();
        assert!(
            env.lines()
                .any(|line| line == format!("CLAUDE_CONFIG_DIR={}", scratch.dir.display())),
            "{env}"
        );
        for caller in ["caller", "/elsewhere", "ANTHROPIC_", "OAUTH", "GH_TOKEN"] {
            assert!(!env.contains(caller), "{env}");
        }
        assert!(api.seen.lock().unwrap()[0].contains(RENEWED));
        assert!(
            std::fs::read_to_string(&credentials)
                .unwrap()
                .contains("mcp-secret-token")
        );
    }

    #[test]
    fn a_token_still_valid_never_runs_the_renewal() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let account = account_in(&scratch);
        let claude = renewing_claude(&scratch);
        let renewal = || renew(&claude, &account, outside_a_tick(), later());
        for expires_at in [Some(NOW + 1), None] {
            let mut store = serde_json::from_str::<Value>(&stored(FRESH, 0)).unwrap();
            store["claudeAiOauth"]["expiresAt"] = json!(expires_at);
            std::fs::write(scratch.path(".credentials.json"), store.to_string()).unwrap();
            let fetched = fetch_with(
                &scratch.tools(&api),
                &[scratch.store()],
                &scratch.cache(),
                &renewal,
                NOW,
                later(),
            );
            assert_eq!(fetched, Ok(Fetched::Written), "{expires_at:?}");
            assert!(!scratch.path("claude.args").exists(), "{expires_at:?}");
        }
        assert!(
            api.seen
                .lock()
                .unwrap()
                .iter()
                .all(|seen| seen.contains(FRESH))
        );
    }

    #[test]
    fn a_tick_never_runs_the_renewal_and_keeps_no_failure() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let before = stored(FRESH, NOW - 1);
        std::fs::write(scratch.path(".credentials.json"), &before).unwrap();
        std::fs::write(scratch.cache(), "old").unwrap();
        let account = account_in(&scratch);
        let claude = renewing_claude(&scratch);
        let renewal = || {
            let inherited =
                outside_a_tick().chain([("HARNESS_TICK".to_owned(), "slot1".to_owned())]);
            renew(&claude, &account, inherited, later())
        };
        let fetched = fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &renewal,
            NOW,
            later(),
        );
        assert_eq!(fetched, Ok(Fetched::Expired));
        assert!(!scratch.path("claude.args").exists());
        assert_eq!(
            std::fs::read_to_string(scratch.path(".credentials.json")).unwrap(),
            before
        );
        assert_eq!(std::fs::read_to_string(scratch.cache()).unwrap(), "old");
        assert!(api.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_fetch_without_renewal_leaves_an_expired_token_and_keeps_no_failure() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let fetcher = Fetcher {
            tools: scratch.tools(&api),
            stores: vec![scratch.store()],
            claude: renewing_claude(&scratch),
            account: account_in(&scratch),
            reading: scratch.cache(),
            renews: true,
        }
        .without_renewal();
        std::fs::write(scratch.path(".credentials.json"), stored(FRESH, 1)).unwrap();
        assert_eq!(fetcher.run(later()), Ok(Fetched::Expired));
        assert!(!scratch.path("claude.args").exists());
        assert!(!scratch.cache().exists());
        assert_eq!(last_failure(&scratch.cache()), None);
        assert!(api.seen.lock().unwrap().is_empty());
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, u64::MAX / 2),
        )
        .unwrap();
        assert_eq!(fetcher.run(later()), Ok(Fetched::Written));
    }

    /// Whether `pid` is gone, waiting a moment for whoever inherited it to reap it.
    fn gone(pid: &str) -> bool {
        (0..100).any(|_| {
            let alive = Command::new("kill")
                .args(["-0", pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            if alive {
                std::thread::sleep(Duration::from_millis(20));
            }
            !alive
        })
    }

    #[test]
    fn a_renewal_that_hangs_is_stopped_at_the_deadline_with_what_it_started() {
        let scratch = Scratch::new();
        let account = account_in(&scratch);
        let claude = scratch.path("claude");
        crate::accounts::tests::write_executable(
            &claude,
            &format!(
                "#!/bin/sh\nsleep 60 &\necho $! > '{}'\nsleep 60\n",
                scratch.path("child").display()
            ),
        );
        let start = Instant::now();
        let error = renew(
            &claude.display().to_string(),
            &account,
            outside_a_tick(),
            start + Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(
            error,
            "Claude Code was stopped before it renewed the expired token"
        );
        let child = std::fs::read_to_string(scratch.path("child")).unwrap();
        assert!(gone(child.trim()), "what it started is stopped too");
    }

    #[test]
    fn output_left_open_by_what_curl_started_holds_the_fetch_only_a_moment() {
        let scratch = Scratch::new();
        let curl = scratch.path("curl");
        crate::accounts::tests::write_executable(
            &curl,
            &format!(
                "#!/bin/sh\ncat > /dev/null\nsleep 60 &\necho $! > '{}'\nprintf '%s\\n200' '{}'\n",
                scratch.path("child").display(),
                USAGE.replace('\n', " ")
            ),
        );
        let tools = Tools {
            security: scratch.security(),
            security_timeout: SECURITY_TIMEOUT,
            curl: curl.display().to_string(),
            usage_url: "http://127.0.0.1:9/api/oauth/usage".to_owned(),
            proto: "=https",
        };
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        let start = Instant::now();
        let fetched = fetch_with(
            &tools,
            &[scratch.store()],
            &scratch.cache(),
            &no_renewal,
            NOW,
            later(),
        );
        assert_eq!(fetched, Ok(Fetched::Written));
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
        let child = std::fs::read_to_string(scratch.path("child")).unwrap();
        assert!(gone(child.trim()), "what held the output open is stopped");
    }

    #[test]
    fn a_failure_is_kept_beside_the_reading_until_a_fetch_writes_one() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let fetcher = Fetcher {
            tools: scratch.tools(&api),
            stores: vec![scratch.store()],
            claude: "/nonexistent/claude".to_owned(),
            account: Account {
                agent: "claude".to_owned(),
                name: "work".to_owned(),
                dir: scratch.dir.clone(),
            },
            reading: scratch.cache(),
            renews: true,
        };
        let why = fetcher.run(later()).unwrap_err();
        let failure = last_failure(&scratch.cache()).unwrap();
        assert_eq!(failure.reason, why);
        assert!(why.starts_with("no Claude Code sign-in in "), "{why}");
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        assert_eq!(fetcher.run(later()), Ok(Fetched::Written));
        assert_eq!(last_failure(&scratch.cache()), None);
    }

    #[test]
    fn a_renewal_that_cannot_run_says_so() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        std::fs::write(scratch.path(".credentials.json"), stored(FRESH, NOW - 1)).unwrap();
        let account = account_in(&scratch);
        let renewal = || renew("/nonexistent/claude", &account, outside_a_tick(), later());
        let error = fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &renewal,
            NOW,
            later(),
        )
        .unwrap_err();
        assert!(
            error.starts_with(
                "could not run Claude Code to renew the expired token: /nonexistent/claude: "
            ),
            "{error}"
        );
        assert!(api.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_token_about_to_end_is_used_as_it_is_and_renewed_only_once_ended() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let renewals = std::cell::Cell::new(0);
        let renew = || {
            renewals.set(renewals.get() + 1);
            Ok(Renewal::Ran)
        };
        for (expires_at, renewed) in [(NOW + 60_000, 0), (NOW + 1, 0), (NOW, 1)] {
            std::fs::write(scratch.path(".credentials.json"), stored(FRESH, expires_at)).unwrap();
            renewals.set(0);
            let fetched = fetch_with(
                &scratch.tools(&api),
                &[scratch.store()],
                &scratch.cache(),
                &renew,
                NOW,
                later(),
            );
            assert_eq!(renewals.get(), renewed, "{expires_at}");
            if renewed == 0 {
                assert_eq!(fetched, Ok(Fetched::Written), "{expires_at}");
            }
        }
        let seen = api.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.iter().all(|request| request.contains(FRESH)));
    }

    #[test]
    fn a_failed_renewal_leaves_the_store_and_the_cache_untouched() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let before = stored(FRESH, NOW - 1);
        std::fs::write(scratch.path(".credentials.json"), &before).unwrap();
        std::fs::write(scratch.cache(), "old").unwrap();
        let error = fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &no_renewal,
            NOW,
            later(),
        )
        .unwrap_err();
        assert!(error.contains("expired"), "{error}");
        assert_eq!(
            std::fs::read_to_string(scratch.path(".credentials.json")).unwrap(),
            before
        );
        assert_eq!(std::fs::read_to_string(scratch.cache()).unwrap(), "old");
        assert!(api.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn the_keychain_comes_first_then_the_file() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let tools = scratch.tools(&api);
        let service = "Claude Code-credentials-0123abcd".to_owned();
        let stores = [Store::Keychain(service.clone()), scratch.store()];
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        fetch_with(&tools, &stores, &scratch.cache(), &no_renewal, NOW, later()).unwrap();
        assert!(api.seen.lock().unwrap()[0].contains(FRESH));
        std::fs::create_dir(scratch.path("keychain")).unwrap();
        std::fs::write(
            scratch.path("keychain").join(&service),
            format!("{}\n", stored(RENEWED, NOW + 3_600_000)),
        )
        .unwrap();
        fetch_with(&tools, &stores, &scratch.cache(), &no_renewal, NOW, later()).unwrap();
        assert!(api.seen.lock().unwrap()[1].contains(RENEWED));
        let log = std::fs::read_to_string(scratch.path("security.log")).unwrap();
        assert_eq!(
            log.lines().next().unwrap(),
            format!("find-generic-password -s {service} -w")
        );
    }

    #[test]
    fn a_locked_keychain_passes_to_the_file_and_a_failing_one_stops_the_search() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let tools = scratch.tools(&api);
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        let stores = [Store::Keychain("svc".to_owned()), scratch.store()];
        std::fs::write(scratch.path("security.fail"), "36").unwrap();
        fetch_with(&tools, &stores, &scratch.cache(), &no_renewal, NOW, later()).unwrap();
        assert!(api.seen.lock().unwrap()[0].contains(FRESH));
        std::fs::write(scratch.path("security.fail"), "51").unwrap();
        let error =
            fetch_with(&tools, &stores, &scratch.cache(), &no_renewal, NOW, later()).unwrap_err();
        assert_eq!(
            error,
            "security could not read the Keychain item 'svc' (exit 51)"
        );
        assert_eq!(api.seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_keychain_that_hangs_is_passed_over_for_the_file_in_time() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let tools = Tools {
            security_timeout: Duration::from_millis(500),
            ..scratch.tools(&api)
        };
        std::fs::write(scratch.path("security.hang"), "").unwrap();
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        let start = Instant::now();
        let fetched = fetch_with(
            &tools,
            &[Store::Keychain("svc".to_owned()), scratch.store()],
            &scratch.cache(),
            &no_renewal,
            NOW,
            later(),
        );
        assert_eq!(fetched, Ok(Fetched::Written));
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
        assert!(api.seen.lock().unwrap()[0].contains(FRESH));
    }

    #[test]
    fn a_missing_sign_in_names_where_it_looked() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let tools = scratch.tools(&api);
        let stores = [Store::Keychain("svc".to_owned()), scratch.store()];
        let error =
            fetch_with(&tools, &stores, &scratch.cache(), &no_renewal, NOW, later()).unwrap_err();
        assert_eq!(
            error,
            format!(
                "no Claude Code sign-in in the Keychain item 'svc' or {}: sign the account in",
                scratch.path(".credentials.json").display()
            )
        );
        assert!(!scratch.cache().exists());
    }

    #[test]
    fn a_malformed_store_is_refused_without_quoting_it() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        let tools = scratch.tools(&api);
        for (text, why) in [
            (
                format!("{{\"claudeAiOauth\": {{\"accessToken\": \"{FRESH}\""),
                "is not JSON",
            ),
            (
                json!({"mcpOAuth": {"x": {"accessToken": FRESH}}}).to_string(),
                "holds no claudeAiOauth sign-in",
            ),
            (
                json!({"claudeAiOauth": {"accessToken": format!("{FRESH}\"\nurl = \"x")}})
                    .to_string(),
                "holds no access token of a token's characters",
            ),
            (
                json!({"claudeAiOauth": {"accessToken": FRESH, "expiresAt": "soon"}}).to_string(),
                "its expiresAt is not milliseconds",
            ),
        ] {
            std::fs::write(scratch.path(".credentials.json"), &text).unwrap();
            let error = fetch_with(
                &tools,
                &[scratch.store()],
                &scratch.cache(),
                &no_renewal,
                NOW,
                later(),
            )
            .expect_err(&text);
            assert_eq!(
                error,
                format!("{}: {why}", scratch.path(".credentials.json").display())
            );
            assert!(!error.contains(FRESH));
        }
        assert!(api.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn mcp_tokens_are_never_sent() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &no_renewal,
            NOW,
            later(),
        )
        .unwrap();
        let seen = api.seen.lock().unwrap();
        assert!(!seen[0].contains("mcp-secret-token") && !seen[0].contains(REFRESH));
    }

    #[test]
    fn curl_gets_the_token_on_stdin_only_and_no_environment_of_the_callers() {
        let scratch = Scratch::new();
        // A curl that records its arguments and environment, then fails as an unreachable API
        // would.
        let curl = scratch.path("curl");
        crate::accounts::tests::write_executable(
            &curl,
            &format!(
                "#!/bin/sh\necho \"$*\" > '{0}/curl.args'\nenv > '{0}/curl.env'\ncat > '{0}/curl.stdin'\nexit 7\n",
                scratch.dir.display()
            ),
        );
        let tools = Tools {
            security: scratch.security(),
            security_timeout: SECURITY_TIMEOUT,
            curl: curl.display().to_string(),
            usage_url: "http://127.0.0.1:9/api/oauth/usage".to_owned(),
            proto: "=https",
        };
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        let error = fetch_with(
            &tools,
            &[scratch.store()],
            &scratch.cache(),
            &no_renewal,
            NOW,
            later(),
        )
        .unwrap_err();
        assert_eq!(error, "curl failed asking the usage API (exit 7)");
        let args = std::fs::read_to_string(scratch.path("curl.args")).unwrap();
        assert!(
            !args.contains(FRESH)
                && args.starts_with("-q ")
                && args.contains("--config -")
                && args.contains("--proto =https --noproxy *"),
            "{args}"
        );
        let env = std::fs::read_to_string(scratch.path("curl.env")).unwrap();
        let names: Vec<&str> = env
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name))
            .filter(|name| !["PWD", "SHLVL", "_", "OLDPWD"].contains(name))
            .collect();
        assert!(
            names.iter().all(|name| ["PATH", "HOME"].contains(name)),
            "{env}"
        );
        assert!(
            env.lines().any(|line| line == "PATH=/usr/bin:/bin"),
            "{env}"
        );
        let stdin = std::fs::read_to_string(scratch.path("curl.stdin")).unwrap();
        assert!(stdin.contains(&format!("header = \"Authorization: Bearer {FRESH}\"")));
        assert!(format!("{:?}", parse_sign_in(&stored(FRESH, 0)).unwrap()).contains("Token(..)"));
    }

    #[test]
    fn an_api_refusal_names_its_status_only() {
        let scratch = Scratch::new();
        let api = api(
            401,
            r#"{"error": {"message": "invalid token sk-ant-oat01-FRESH"}}"#,
        );
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        let error = fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &no_renewal,
            NOW,
            later(),
        )
        .unwrap_err();
        assert_eq!(error, "the usage API answered HTTP 401");
        assert!(!scratch.cache().exists());
    }

    #[test]
    fn a_fetch_under_way_is_not_run_twice() {
        let scratch = Scratch::new();
        let api = api(200, USAGE);
        std::fs::write(
            scratch.path(".credentials.json"),
            stored(FRESH, NOW + 3_600_000),
        )
        .unwrap();
        let held = single_flight(&scratch.cache()).unwrap().unwrap();
        let fetched = fetch_with(
            &scratch.tools(&api),
            &[scratch.store()],
            &scratch.cache(),
            &no_renewal,
            NOW,
            later(),
        );
        assert_eq!(fetched, Ok(Fetched::Busy));
        assert!(api.seen.lock().unwrap().is_empty());
        drop(held);
    }

    #[test]
    fn a_lock_that_is_no_regular_file_is_refused_without_hanging() {
        let scratch = Scratch::new();
        let lock = scratch.path("usage/claude@work.json.lock");
        let made = Command::new("mkfifo").arg(&lock).status().unwrap();
        assert!(made.success());
        // With no reader a FIFO refuses a write-only open that does not block; a blocking one
        // would wait here for a reader that never comes.
        let error = single_flight(&scratch.cache()).unwrap_err();
        assert!(error.starts_with(&lock.display().to_string()), "{error}");
        // With a reader the open succeeds, and only the check for a regular file refuses it.
        let reader = crate::os::nonblocking(std::fs::OpenOptions::new().read(true))
            .open(&lock)
            .unwrap();
        assert_eq!(
            single_flight(&scratch.cache()).unwrap_err(),
            format!("{} is not a regular file", lock.display())
        );
        drop(reader);
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        assert!(
            single_flight(&scratch.cache()).is_err(),
            "a directory is no lock"
        );
    }

    /// A Max plan's answer as the API gave it: no five-hour limit, and `limits` listing the weekly
    /// ones.
    fn weekly_plan(limits: &Value) -> Value {
        json!({
            "five_hour": null,
            "seven_day": {"utilization": 10.0, "resets_at": "2026-12-24T00:00:00.5+00:00"},
            "limits": limits,
        })
    }

    #[test]
    fn a_plan_without_a_five_hour_limit_reads_its_weekly_window_alone() {
        let answer = weekly_plan(&json!([
            {"kind": "weekly_all", "group": "weekly", "percent": 10,
                "resets_at": "2026-12-24T00:00:00+00:00", "is_active": true},
            {"kind": "weekly_scoped", "group": "weekly", "percent": 0,
                "scope": {"model": {"display_name": "Fable"}}, "is_active": false},
        ]));
        let doc: Value = serde_json::from_str(&reading_document(&answer, 5).unwrap()).unwrap();
        assert_eq!(
            doc,
            json!({"timestamp": 5, "windows": [
                {"name": "weekly", "used_pct": 10.0, "window_minutes": 10_080,
                    "resets_at": "2026-12-24T00:00:00Z"},
            ]})
        );
        let reading = crate::usage::sources::parse_normalized(doc.to_string().as_bytes()).unwrap();
        assert_eq!(reading.windows.len(), 1);
    }

    #[test]
    fn a_missing_five_hour_window_is_no_reading_unless_the_limits_rule_it_out() {
        let session = json!({"kind": "session", "group": "session", "percent": 4});
        for (answer, why) in [
            (
                json!({"seven_day": {"utilization": 3}}),
                "the usage API's answer has no five_hour window and no limits to show the plan has none",
            ),
            (
                json!({"five_hour": null, "seven_day": {"utilization": 3}, "limits": {}}),
                "the usage API's answer has no five_hour window and no limits to show the plan has none",
            ),
            (
                weekly_plan(&json!([])),
                "the usage API's answer has no five_hour window and no limits to show the plan has none",
            ),
            (
                json!({"seven_day": {"utilization": 3}, "limits": []}),
                "the usage API's answer has no five_hour window and no limits to show the plan has none",
            ),
            (
                weekly_plan(&json!([session])),
                "the usage API's answer has no five_hour window, though its limits list one",
            ),
            (
                weekly_plan(&json!([{"kind": "session_scoped", "group": "session"}])),
                "the usage API's answer has no five_hour window, though its limits list one",
            ),
            (
                weekly_plan(&json!([{"kind": "daily_all", "group": "daily"}])),
                "the usage API's answer has no five_hour window, and its limits list one that is not weekly",
            ),
        ] {
            assert_eq!(reading_document(&answer, 5).unwrap_err(), why, "{answer}");
        }
        let both = json!({"five_hour": {"utilization": 4, "resets_at": null},
            "seven_day": {"utilization": 3}, "limits": [session]});
        let doc: Value = serde_json::from_str(&reading_document(&both, 5).unwrap()).unwrap();
        assert_eq!(
            doc["windows"][0]["name"], "five_hour",
            "a five-hour object is read as before"
        );
    }

    #[test]
    fn the_answer_is_held_to_its_windows() {
        for (answer, why) in [
            (
                json!({"five_hour": {"utilization": 3}}),
                "the usage API's answer has no seven_day window",
            ),
            (
                json!({"five_hour": {"utilization": 1}, "seven_day": {"utilization": -1}}),
                "the usage API's seven_day has no utilization",
            ),
            (
                json!({"five_hour": {"utilization": 1}, "seven_day": {"utilization": 1, "resets_at": "tomorrow"}}),
                "the usage API's seven_day resets_at is not a time",
            ),
        ] {
            assert_eq!(reading_document(&answer, 5).unwrap_err(), why);
        }
    }

    #[test]
    fn the_stores_follow_the_platform() {
        let dir = Path::new("/accounts/claude/claude-work");
        let unset = |_: &str| None;
        let file = Store::File(dir.join(".credentials.json"));
        if cfg!(target_os = "macos") {
            assert_eq!(
                stores(&unset, dir).unwrap(),
                [Store::Keychain(crate::khemoo::keychain_service(dir)), file]
            );
        } else {
            assert_eq!(stores(&unset, dir).unwrap(), [file]);
        }
        let shared =
            |key: &str| (key == "CLAUDE_SECURESTORAGE_CONFIG_DIR").then(|| "/store".to_owned());
        assert_eq!(
            stores(&shared, dir),
            stores(&unset, dir),
            "the folder's own store, whatever the caller's environment names"
        );
    }
}
