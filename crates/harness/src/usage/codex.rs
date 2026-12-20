//! The built-in usage fetch of a Codex home: asks `codex app-server`, Codex's own JSON-RPC server on
//! stdio, for the account's rate limits, and writes them as a `json:` reading under the state
//! directory, as the Claude fetch does (`crate::usage::claude`). Codex's session rollouts record the
//! same figures, but only once a run has happened on that home; the app server answers before any.
//!
//! The CLI reads its own sign-in: the harness never opens `auth.json`, and runs the server without
//! any credential variable of its own. The server may refresh its `ChatGPT` token and save it there,
//! as any codex run does: Codex's own renewal, through its own store. Of the answer only the windows' percentages, lengths and
//! reset times are kept: not the account id, the plan or the credits beside them.

use std::io::{BufRead, BufReader, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::claude::{self, Fetched};
use super::sources::{self, Window};
use crate::accounts::Account;
use crate::dashboard::files;
use crate::usage::Lookup;

/// How long the server may take to start and answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the server's output may stay open after it was stopped.
const DRAIN_GRACE: Duration = Duration::from_secs(1);
/// More output than this before the answer is not the server this expects.
const OUTPUT_LIMIT: u64 = 1 << 20;
const RATE_LIMITS_ID: u64 = 2;
/// The handshake, then the one request. stdin stays open until the answer: the server stops at
/// its end without answering what it has not yet.
const REQUESTS: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"khemoo","version":"0"}}}"#,
    "\n",
    r#"{"jsonrpc":"2.0","method":"initialized"}"#,
    "\n",
    r#"{"jsonrpc":"2.0","id":2,"method":"account/rateLimits/read"}"#,
    "\n",
);

/// The fetch of one Codex home, with everything it reads from the settings taken up front.
pub struct Fetcher {
    program: String,
    env: Vec<(String, String)>,
    home: PathBuf,
    reading: PathBuf,
    /// The account whose reading this is, if it is one's: `khemoo accounts use` may move its
    /// sign-in between its own home and the default one.
    account: Option<Account>,
}

/// The lock of the Codex home `home`, beside `reading`: one per home's `auth.json`, not per
/// reading, since two readings of one home, as two projects' sources may name, would run two app
/// servers on one sign-in at once, each free to refresh its token.
pub fn home_lock(reading: &Path, home: &Path) -> PathBuf {
    let home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_owned());
    let auth = home.join("auth.json");
    let hash = crate::dashboard::text::sha256_hex(auth.as_os_str().as_encoded_bytes());
    reading.with_file_name(format!("codex-home-{}", &hash[..12]))
}

impl Fetcher {
    /// The fetch of the home `home`, writing `reading`, `account`'s if it is one's: `program` run
    /// with only the variables a sign-in check passes on, and `CODEX_HOME` naming the home.
    pub fn new(env: Lookup, home: &Path, reading: &Path, account: Option<&Account>) -> Self {
        Self {
            program: super::fetch_bin(env, "codex"),
            env: crate::accounts::passed_env(std::env::vars()),
            home: home.to_owned(),
            reading: reading.to_owned(),
            account: account.cloned(),
        }
    }

    /// Runs it by `deadline`, keeping why it failed beside the reading.
    pub fn run(&self, deadline: Instant) -> Result<Fetched, String> {
        claude::keep_outcome(&self.reading, self.fetch(deadline))
    }

    fn fetch(&self, deadline: Instant) -> Result<Fetched, String> {
        // Not while `khemoo accounts use` moves the sign-in: the server would read, and may renew,
        // a sign-in half moved.
        let _held = match &self.account {
            Some(account) => Some(crate::swap::hold(
                &account.agent,
                account.dir.parent().unwrap_or(&account.dir),
            )?),
            None => None,
        };
        let home = self.home_now();
        let Some(_lock) = claude::single_flight(&home_lock(&self.reading, &home))? else {
            return Ok(Fetched::Busy);
        };
        let mut env = self.env.clone();
        env.push(("CODEX_HOME".to_owned(), home.display().to_string()));
        let dir = super::BareDir::new(self.reading.parent().unwrap_or(Path::new(".")))?;
        let answer = ask(
            &self.program,
            &env,
            dir.path(),
            claude::within(deadline, ANSWER_TIMEOUT)?,
        )?;
        let windows = windows_of(&answer)?;
        let document = sources::normalized_document(super::now_ms(), &windows);
        files::write_replacing(&self.reading, &document)
            .map_err(|error| format!("{}: {error}", self.reading.display()))?;
        Ok(Fetched::Written)
    }

    /// The home, chosen again under the swap lock: a use may have moved the account's sign-in
    /// since the fetch was made. A home its source names elsewhere stays that one.
    fn home_now(&self) -> PathBuf {
        match &self.account {
            Some(account)
                if self.home == account.dir
                    || crate::accounts::default_dir("codex").as_ref() == Some(&self.home) =>
            {
                account.store_dir().unwrap_or_else(|| self.home.clone())
            }
            _ => self.home.clone(),
        }
    }
}

/// Starts `<program> app-server` in a process group of its own, sends [`REQUESTS`] and returns the
/// rate-limit request's `result`, then stops the server and whatever it started.
fn ask(
    program: &str,
    env: &[(String, String)],
    dir: &Path,
    timeout: Duration,
) -> Result<Value, String> {
    let mut command = Command::new(program);
    command
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_clear()
        .envs(env.iter().cloned())
        .current_dir(dir);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .spawn()
        .map_err(|error| format!("codex app-server could not start: {error}"))?;
    let Some(stdout) = child.stdout.take() else {
        claude::stop(&mut child);
        return Err("codex app-server has no stdout".to_owned());
    };
    let (sender, receiver) = mpsc::channel();
    // Ends when the server's group is stopped and the pipe closes.
    std::thread::spawn(move || {
        for line in BufReader::new(stdout.take(OUTPUT_LIMIT)).lines() {
            let Ok(line) = line else { return };
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    let answer = converse(&mut child, &receiver, timeout);
    claude::stop(&mut child);
    // The reader ends once the pipe closes; past a moment, something the group did not hold
    // keeps it open, and the reader is left to end with it rather than hold the fetch.
    let grace = Instant::now() + DRAIN_GRACE;
    while let Some(left) = grace.checked_duration_since(Instant::now()) {
        if let Err(RecvTimeoutError::Disconnected) = receiver.recv_timeout(left) {
            break;
        }
    }
    answer
}

fn converse(
    child: &mut Child,
    receiver: &mpsc::Receiver<String>,
    timeout: Duration,
) -> Result<Value, String> {
    let mut stdin = child.stdin.take().ok_or("codex app-server has no stdin")?;
    // A server that has already ended closed its stdin; whether it answered first, its output says.
    if let Err(error) = stdin.write_all(REQUESTS.as_bytes())
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(format!("codex app-server: {error}"));
    }
    let start = Instant::now();
    loop {
        let left = timeout.saturating_sub(start.elapsed());
        let line = match receiver.recv_timeout(left) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => {
                return Err("codex app-server did not answer in time".to_owned());
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err("codex app-server ended without answering".to_owned());
            }
        };
        // Notifications come between the answers; a line that is no JSON is none of them, and a
        // request of the server's own, which may carry any id, is no answer.
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if message.get("method").is_some() {
            continue;
        }
        match message.get("id").and_then(Value::as_u64) {
            Some(RATE_LIMITS_ID) => return answer_of(&message),
            Some(1) if message.get("error").is_some() => {
                return Err(format!(
                    "codex app-server refused to start a session{}",
                    error_code(&message)
                ));
            }
            _ => {}
        }
    }
}

/// The answer's `result`. A refusal's message is not passed on: it may name the account.
fn answer_of(message: &Value) -> Result<Value, String> {
    match (message.get("result"), message.get("error")) {
        (Some(result), None) if result.is_object() => Ok(result.clone()),
        (_, Some(_)) => Err(format!(
            "codex app-server refused the rate-limit read{}",
            error_code(message)
        )),
        _ => Err("codex app-server's rate-limit answer has no result".to_owned()),
    }
}

fn error_code(message: &Value) -> String {
    message
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_i64)
        .map_or_else(String::new, |code| format!(" (code {code})"))
}

/// The windows of `account/rateLimits/read`'s result: `rateLimits.primary` and `.secondary`, each
/// named by its `windowDurationMins` ([`sources::length_name`]), never by its place: a plan with
/// only a weekly limit gives it as `primary`. A null window is absent. `ordinaryUsageAllowed`
/// false, `spendControlReached` true or any `rateLimitReachedType` adds a full window
/// [`sources::LIMIT_WINDOW`]. Anything missing or odd is no reading: `ordinaryUsageAllowed` null, as the
/// protocol says, tells nothing.
pub fn windows_of(result: &Value) -> Result<Vec<Window>, String> {
    let allowed = result
        .get("ordinaryUsageAllowed")
        .and_then(Value::as_bool)
        .ok_or("codex app-server did not say whether usage is allowed")?;
    let limits = result
        .get("rateLimits")
        .filter(|limits| limits.is_object())
        .ok_or("codex app-server's answer has no rateLimits")?;
    let flag = sources::codex_flagged(
        limits.get("spendControlReached"),
        limits.get("rateLimitReachedType"),
        "codex app-server's",
    )?;
    let mut windows: Vec<Window> = Vec::new();
    for place in ["primary", "secondary"] {
        let Some(raw) = limits.get(place).filter(|raw| !raw.is_null()) else {
            continue;
        };
        let used = raw
            .get("usedPercent")
            .and_then(Value::as_f64)
            .ok_or_else(|| format!("codex app-server's {place} window has no usedPercent"))?;
        let minutes = raw
            .get("windowDurationMins")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("codex app-server's {place} window has no length"))?;
        let resets = match raw.get("resetsAt") {
            None | Some(Value::Null) => None,
            Some(at) if at.is_u64() => Some(at.clone()),
            Some(_) => {
                return Err(format!(
                    "codex app-server's {place} window resets at no Unix time"
                ));
            }
        };
        let name = sources::length_name(minutes);
        if windows.iter().any(|window| window.name == name) {
            return Err(format!(
                "codex app-server gave two windows of {minutes} minutes"
            ));
        }
        windows.push(sources::window(name, used, minutes, resets)?);
    }
    if !allowed || flag != sources::Flag::None {
        windows = sources::with_limit(windows, flag == sources::Flag::Named)?;
    }
    if windows.is_empty() {
        return Err("codex app-server's answer names no window".to_owned());
    }
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::sources::LIMIT_WINDOW;

    /// The owner's real answer, trimmed of its account id and banner.
    const ANSWER: &str = r#"{"ordinaryUsageAllowed":true,"rateLimits":{"limitId":"codex","primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1797760395},"secondary":{"usedPercent":40.5,"windowDurationMins":10080,"resetsAt":1798347195},"credits":{"hasCredits":false,"unlimited":false,"balance":"0"},"spendControlReached":false,"planType":"plus","rateLimitReachedType":null},"rateLimitsByLimitId":{},"accountId":"acct-SECRET"}"#;

    fn answer(edit: impl FnOnce(&mut Value)) -> Value {
        let mut value: Value = serde_json::from_str(ANSWER).unwrap();
        edit(&mut value);
        value
    }

    fn names(windows: &[Window]) -> Vec<&str> {
        windows.iter().map(|window| window.name.as_str()).collect()
    }

    #[test]
    fn the_answer_gives_its_windows_by_their_length() {
        let windows = windows_of(&answer(|_| {})).unwrap();
        assert_eq!(names(&windows), ["five_hour", "weekly"]);
        assert!((windows[0].used_pct - 12.0).abs() < f64::EPSILON);
        assert_eq!(windows[0].window_minutes, 300);
        assert_eq!(windows[0].resets_at_s(), Some(1_797_760_395));
        assert!((windows[1].used_pct - 40.5).abs() < f64::EPSILON);
        assert_eq!(windows[1].window_minutes, 10_080);
    }

    #[test]
    fn a_weekly_only_plan_gives_its_primary_as_weekly() {
        // As a Pro account answered: its only window, weekly, is `primary`.
        let windows = windows_of(&answer(|value| {
            value["rateLimits"]["primary"] =
                serde_json::json!({"usedPercent": 1, "windowDurationMins": 10080, "resetsAt": 1_798_336_833_u64});
            value["rateLimits"]["secondary"] = Value::Null;
        }))
        .unwrap();
        assert_eq!(names(&windows), ["weekly"]);
        // Swapped places read the same.
        let swapped = windows_of(&answer(|value| {
            let limits = &mut value["rateLimits"];
            let primary = limits["primary"].take();
            limits["primary"] = limits["secondary"].take();
            limits["secondary"] = primary;
        }))
        .unwrap();
        assert_eq!(names(&swapped), ["weekly", "five_hour"]);
        assert!((swapped[1].used_pct - 12.0).abs() < f64::EPSILON);
        // A length of neither kind keeps its minutes in its name.
        let daily = windows_of(&answer(|value| {
            value["rateLimits"]["secondary"]["windowDurationMins"] = 1440.into();
        }))
        .unwrap();
        assert_eq!(names(&daily), ["five_hour", "1440_minutes"]);
    }

    #[test]
    fn each_limit_flag_adds_a_full_window() {
        for edit in [
            (|value: &mut Value| value["ordinaryUsageAllowed"] = false.into()) as fn(&mut Value),
            |value| value["rateLimits"]["spendControlReached"] = true.into(),
            |value| value["rateLimits"]["rateLimitReachedType"] = "rate_limit_reached".into(),
            |value| {
                value["rateLimits"]["rateLimitReachedType"] =
                    "workspace_member_credits_depleted".into();
            },
        ] {
            let windows = windows_of(&answer(edit)).unwrap();
            assert_eq!(names(&windows), ["five_hour", "weekly", LIMIT_WINDOW]);
            assert!((windows[2].used_pct - 100.0).abs() < f64::EPSILON);
            assert_eq!(windows[2].window_minutes, 300);
            // No window is at its limit, so it lifts when the last of them resets.
            assert_eq!(windows[2].resets_at_s(), Some(1_798_347_195));
        }
        // A rate limit reached lifts when the window at its limit resets.
        let five_full = windows_of(&answer(|value| {
            value["rateLimits"]["rateLimitReachedType"] = "rate_limit_reached".into();
            value["rateLimits"]["primary"]["usedPercent"] = 100.into();
        }))
        .unwrap();
        assert_eq!(five_full[2].resets_at_s(), Some(1_797_760_395));
        // With no window left to read, the flag alone is one.
        let only = windows_of(&answer(|value| {
            value["ordinaryUsageAllowed"] = false.into();
            value["rateLimits"]["primary"] = Value::Null;
            value["rateLimits"]["secondary"] = Value::Null;
        }))
        .unwrap();
        assert_eq!(names(&only), [LIMIT_WINDOW]);
        assert_eq!(only[0].resets_at, None, "no reset known");
        // A null spend control is unknown, not reached.
        let unknown = windows_of(&answer(|value| {
            value["rateLimits"]["spendControlReached"] = Value::Null;
        }))
        .unwrap();
        assert_eq!(names(&unknown), ["five_hour", "weekly"]);
    }

    #[test]
    fn a_missing_or_odd_answer_is_no_reading() {
        let edits: [fn(&mut Value); 14] = [
            |value| value["ordinaryUsageAllowed"] = Value::Null,
            |value| {
                value
                    .as_object_mut()
                    .unwrap()
                    .remove("ordinaryUsageAllowed");
            },
            |value| value["ordinaryUsageAllowed"] = "yes".into(),
            |value| value["rateLimits"] = Value::Null,
            |value| value["rateLimits"]["spendControlReached"] = "no".into(),
            |value| value["rateLimits"]["rateLimitReachedType"] = 1.into(),
            |value| value["rateLimits"]["primary"]["usedPercent"] = "12".into(),
            |value| value["rateLimits"]["primary"]["usedPercent"] = (-1).into(),
            |value| value["rateLimits"]["primary"]["windowDurationMins"] = Value::Null,
            |value| value["rateLimits"]["primary"]["windowDurationMins"] = 0.into(),
            |value| value["rateLimits"]["primary"]["resetsAt"] = "soon".into(),
            // A duration is not the Unix seconds a reset is read as.
            |value| value["rateLimits"]["primary"]["resetsAt"] = 3600.into(),
            |value| value["rateLimits"]["secondary"]["windowDurationMins"] = 300.into(),
            |value| {
                value["rateLimits"]["primary"] = Value::Null;
                value["rateLimits"]["secondary"] = Value::Null;
            },
        ];
        for (index, edit) in edits.into_iter().enumerate() {
            assert!(windows_of(&answer(edit)).is_err(), "edit {index}");
        }
        assert!(windows_of(&Value::Null).is_err());
        assert!(windows_of(&serde_json::json!([])).is_err());
    }

    #[test]
    fn the_reading_keeps_the_windows_alone() {
        let windows = windows_of(&answer(|_| {})).unwrap();
        let document = sources::normalized_document(1_800_000_000_000, &windows);
        assert!(!document.contains("acct-SECRET") && !document.contains("plus"));
        assert!(!document.contains("credits"));
        let reading = sources::parse_normalized(document.as_bytes()).unwrap();
        assert_eq!(reading.taken_ms, 1_800_000_000_000);
        assert_eq!(reading.windows, windows);
    }

    #[test]
    fn a_refusal_names_its_code_and_not_its_message() {
        let refused = serde_json::json!({"id": 2, "error": {"code": -32600, "message": "not signed in as someone@example.com"}});
        let why = answer_of(&refused).unwrap_err();
        assert!(
            why.contains("-32600") && !why.contains("example.com"),
            "{why}"
        );
        assert!(answer_of(&serde_json::json!({"id": 2})).is_err());
        assert!(answer_of(&serde_json::json!({"id": 2, "result": 1})).is_err());
    }
}

/// The fetch against a stand-in `codex` speaking the protocol over stdio.
#[cfg(all(test, unix))]
mod server_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("harness-codex-app-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("home")).unwrap();
            Self(dir)
        }

        /// A `codex` that runs `body` as `codex app-server`, its requests on stdin.
        fn codex(&self, body: &str) -> String {
            let path = self.0.join("codex");
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\n[ \"$1\" = app-server ] || exit 64\nprintf '%s\\n' \"$CODEX_HOME\" > {dir}/home-seen\nenv > {dir}/env-seen\n{{ pwd; ls -A; }} > {dir}/cwd-seen\n{body}\n",
                    dir = self.0.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        }

        fn fetcher(&self, program: String) -> Fetcher {
            Fetcher {
                program,
                env: vec![("PATH".to_owned(), "/usr/bin:/bin".to_owned())],
                home: self.0.join("home"),
                reading: self.reading(),
                account: None,
            }
        }

        fn reading(&self) -> PathBuf {
            self.0.join("usage/codex@work.json")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Answers as the real server does: the initialize result, a notification, then the limits,
    /// each only once its request has come.
    const SERVER: &str = r#"read -r init
printf '%s\n' '{"id":1,"result":{"userAgent":"x","codexHome":"/h"}}'
read -r initialized
read -r request
case "$init$initialized$request" in
  *'"initialize"'*'"initialized"'*'"account/rateLimits/read"'*) ;;
  *) exit 65 ;;
esac
printf '%s\n' 'not json' '{"method":"remoteControl/status/changed","params":{"status":"disabled"}}'
printf '%s\n' '{"id":2,"method":"account/chatgptAuthTokens/refresh","params":{}}'
printf '%s\n' '{"id":2,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"primary":{"usedPercent":7,"windowDurationMins":300,"resetsAt":1797760395},"secondary":{"usedPercent":30,"windowDurationMins":10080,"resetsAt":1798347195},"planType":"plus","spendControlReached":false,"rateLimitReachedType":null},"accountId":"acct-SECRET"}}'
"#;

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(20)
    }

    #[test]
    fn the_server_is_asked_over_stdio_and_its_answer_kept() {
        let scratch = Scratch::new("ask");
        // The server stays up after answering, as the real one does until its stdin closes.
        let fetcher = scratch.fetcher(scratch.codex(&format!("{SERVER}\nexec sleep 30")));
        let started = Instant::now();
        assert_eq!(fetcher.run(later()), Ok(Fetched::Written));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "stopped once answered"
        );
        let kept = std::fs::read_to_string(scratch.reading()).unwrap();
        assert!(
            !kept.contains("acct-SECRET") && !kept.contains("plus"),
            "{kept}"
        );
        let reading = sources::parse_normalized(kept.as_bytes()).unwrap();
        let names: Vec<_> = reading.windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["five_hour", "weekly"]);
        assert_eq!(
            std::fs::read_to_string(scratch.0.join("home-seen"))
                .unwrap()
                .trim(),
            scratch.0.join("home").display().to_string()
        );
        let seen = std::fs::read_to_string(scratch.0.join("env-seen")).unwrap();
        assert!(!seen.contains("OPENAI_API_KEY"), "{seen}");
        // An empty folder of its own, gone once the fetch is done.
        let cwd = std::fs::read_to_string(scratch.0.join("cwd-seen")).unwrap();
        let ran_in = Path::new(cwd.trim_end());
        assert_eq!(cwd.lines().count(), 1, "it was empty: {cwd}");
        assert!(!ran_in.starts_with(&scratch.0) && !ran_in.exists(), "{cwd}");
    }

    #[test]
    fn one_fetch_of_a_home_runs_at_a_time_whichever_reading_it_writes() {
        let scratch = Scratch::new("lock");
        let fetcher = scratch.fetcher(scratch.codex(SERVER));
        // Another seat's reading of the same home holds its lock.
        let other = scratch.0.join("usage/codex-elsewhere.json");
        let held = claude::single_flight(&home_lock(&other, &scratch.0.join("home")))
            .unwrap()
            .unwrap();
        assert_eq!(fetcher.run(later()), Ok(Fetched::Busy));
        assert!(!scratch.reading().exists());
        drop(held);
        assert_eq!(fetcher.run(later()), Ok(Fetched::Written));
        // Another home's lock is its own.
        assert_ne!(
            home_lock(&other, &scratch.0.join("home")),
            home_lock(&other, &scratch.0.join("other-home"))
        );
    }

    #[test]
    fn the_server_and_what_it_started_are_stopped() {
        let scratch = Scratch::new("stop");
        let pid_file = scratch.0.join("child.pid");
        // A child of the server, still running when the answer comes, and a server that never answers.
        let body = format!(
            "sleep 60 &\necho $! > {}\n{SERVER}\nexec sleep 60",
            pid_file.display()
        );
        let fetcher = scratch.fetcher(scratch.codex(&body));
        assert_eq!(fetcher.run(later()), Ok(Fetched::Written));
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        assert!(gone(pid.trim()), "the server's child outlived the fetch");

        let silent = format!(
            "sleep 60 &\necho $! > {}\nexec sleep 60",
            pid_file.display()
        );
        let fetcher = scratch.fetcher(scratch.codex(&silent));
        let started = Instant::now();
        let why = fetcher
            .run(Instant::now() + Duration::from_secs(2))
            .unwrap_err();
        assert!(why.contains("did not answer in time"), "{why}");
        assert!(started.elapsed() < Duration::from_secs(8));
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        assert!(gone(pid.trim()), "a hung server's child outlived the fetch");
    }

    #[test]
    fn a_server_that_answered_and_ended_before_the_requests_is_still_heard() {
        let answer = SERVER.lines().last().unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", &format!("exec 0<&-\n{answer}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = sender.send(line);
            }
        });
        // Gone before the requests are written: they meet a closed pipe.
        while child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let result = converse(&mut child, &receiver, Duration::from_secs(5)).unwrap();
        assert_eq!(result["ordinaryUsageAllowed"], true);
    }

    #[test]
    fn output_held_open_past_the_server_holds_the_fetch_only_a_moment() {
        let scratch = Scratch::new("held");
        // A process of a group of its own, out of the server's, keeps the server's stdout open.
        let body = format!(
            "perl -e 'setpgrp(0, 0); exec @ARGV' sleep 30 &\necho $! > {}\n{SERVER}\nexec sleep 60",
            scratch.0.join("held.pid").display()
        );
        let fetcher = scratch.fetcher(scratch.codex(&body));
        let started = Instant::now();
        assert_eq!(fetcher.run(later()), Ok(Fetched::Written));
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(scratch.0.join("held.pid")).unwrap();
        let _ = std::process::Command::new("kill").arg(pid.trim()).status();
    }

    fn gone(pid: &str) -> bool {
        for _ in 0..50 {
            let alive = std::process::Command::new("kill")
                .args(["-0", pid])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            if !alive {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    #[test]
    fn a_failed_fetch_keeps_its_reason_and_the_old_reading() {
        let scratch = Scratch::new("fail");
        let good = scratch.fetcher(scratch.codex(SERVER));
        assert_eq!(good.run(later()), Ok(Fetched::Written));
        let before = std::fs::read_to_string(scratch.reading()).unwrap();
        for (body, reason) in [
            ("exit 3", "ended without answering"),
            (
                r#"read -r a; read -r b; read -r c; printf '%s\n' '{"id":2,"error":{"code":-32001,"message":"someone@example.com is signed out"}}'"#,
                "refused the rate-limit read (code -32001)",
            ),
            (
                r#"read -r a; read -r b; read -r c; printf '%s\n' '{"id":2,"result":{"ordinaryUsageAllowed":null,"rateLimits":{}}}'"#,
                "did not say whether usage is allowed",
            ),
        ] {
            let fetcher = scratch.fetcher(scratch.codex(body));
            let why = fetcher.run(later()).unwrap_err();
            assert!(why.contains(reason), "{why}");
            assert!(!why.contains("example.com"));
            let failure = claude::last_failure(&scratch.reading()).unwrap();
            assert_eq!(failure.reason, why);
            assert_eq!(std::fs::read_to_string(scratch.reading()).unwrap(), before);
        }
        let good = scratch.fetcher(scratch.codex(SERVER));
        assert_eq!(good.run(later()), Ok(Fetched::Written));
        assert!(claude::last_failure(&scratch.reading()).is_none());
        let missing = scratch.fetcher(scratch.0.join("no-codex").display().to_string());
        assert!(
            missing
                .run(later())
                .unwrap_err()
                .contains("could not start")
        );
    }
}
