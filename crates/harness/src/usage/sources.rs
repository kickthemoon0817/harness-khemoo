//! Where an agent's usage reading comes from, each parsed into the same windows.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde_json::Value;

/// A cache or normalized file larger than this is not a usage reading.
pub const FILE_LIMIT: u64 = 1 << 20;
/// How much of the newest rollout is read, from its end: its last `rate_limits` lies near it, and a
/// session's rollout grows past hundreds of megabytes.
pub const ROLLOUT_TAIL: u64 = 4 << 20;
/// How many entries of one directory of the sessions tree are read: past it the walk gives up
/// rather than read part of a directory and miss its newest rollout.
const DIR_LIMIT: usize = 10_000;
/// A `resets_at` number under this cannot be Unix seconds of this century.
const EPOCH_SECONDS_MIN: u64 = 1_000_000_000;
/// How many of the newest rollouts are tried for `rate_limits`: a session that just started has
/// none until its first response.
const ROLLOUTS_TRIED: usize = 16;
const MAX_WINDOWS: usize = 64;

/// A source of usage windows, as `USAGE_SOURCE_<agent>` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The normalized document.
    Json(PathBuf),
    /// Claude Code's usage cache.
    ClaudeCache(PathBuf),
    /// Claude Code's usage cache of a plan with no five-hour limit: its weekly window alone.
    ClaudeCacheWeekly(PathBuf),
    /// Codex's session rollouts, which record the account's limits as codex last saw them.
    CodexSessions(PathBuf),
    /// The default folder's rollouts of a codex account whose sign-in the default store has held
    /// since `since_ms` (`khemoo accounts use`): only those written since are its own, and until
    /// there is one, its own folder's last are read.
    CodexSince {
        dir: PathBuf,
        since_ms: u64,
        own: PathBuf,
    },
    /// The Codex home's own figures: the newer of its rollouts' and of the app server's answer,
    /// which the built-in fetch keeps at `reading` (`crate::usage::codex`). Rollouts before
    /// `since_ms` are left out ([`Defaults::codex_since_ms`]).
    CodexApp {
        home: PathBuf,
        reading: PathBuf,
        since_ms: u64,
    },
    /// agy's quota as `agy usage --json` gives it, kept here by the built-in fetch
    /// (`crate::usage::agy`).
    AgyUsage(PathBuf),
    /// No window: only the usage-limit cooldown gates the agent.
    None,
    /// No source named, for an agent that has no default one.
    Unset,
}

/// What a bare source value names for the seat it is read for.
#[derive(Clone, Debug, Default)]
pub struct Defaults {
    /// The Codex home a bare `codex-sessions` or `codex-app` names.
    pub codex_home: Option<PathBuf>,
    /// Where the seat's built-in fetch keeps its reading: none without a state directory.
    pub reading: Option<PathBuf>,
    /// Since when `codex_home`'s rollouts are the seat's own: for an account `khemoo accounts use`
    /// made the default, the default home's older ones are another account's.
    pub codex_since_ms: u64,
}

impl Source {
    /// Parses a `USAGE_SOURCE_<agent>` value.
    pub fn parse(value: &str, defaults: &Defaults) -> Result<Self, String> {
        let (kind, path) = match value.split_once(':') {
            Some((kind, path)) => (kind, Some(path)),
            None => (value, None),
        };
        let path = path.filter(|path| !path.is_empty()).map(PathBuf::from);
        let need =
            |path: Option<PathBuf>| path.ok_or(format!("{kind} needs a path: {kind}:<path>"));
        let reading = || {
            defaults.reading.clone().ok_or_else(|| {
                format!("{kind} needs a state directory to keep its reading in: set HARNESS_STATE")
            })
        };
        match kind {
            "json" => Ok(Self::Json(need(path)?)),
            "claude-cache" => Ok(Self::ClaudeCache(need(path)?)),
            "claude-cache-weekly" => Ok(Self::ClaudeCacheWeekly(need(path)?)),
            "codex-sessions" => path
                .or_else(|| {
                    defaults
                        .codex_home
                        .as_ref()
                        .map(|home| home.join("sessions"))
                })
                .map(Self::CodexSessions)
                .ok_or_else(|| "codex-sessions needs a directory, or HOME set".to_owned()),
            // A home it names has a reading of its own: the seat's would be another home's, and the
            // host's `codex.json` the default home's.
            "codex-app" => match path {
                Some(home) => Ok(Self::CodexApp {
                    reading: home_reading(&reading()?, &home),
                    home,
                    since_ms: 0,
                }),
                None => Ok(Self::CodexApp {
                    home: defaults
                        .codex_home
                        .clone()
                        .ok_or("codex-app needs a Codex home, or HOME set")?,
                    reading: reading()?,
                    since_ms: defaults.codex_since_ms,
                }),
            },
            "agy-usage" if path.is_none() => Ok(Self::AgyUsage(reading()?)),
            "none" if path.is_none() => Ok(Self::None),
            _ => Err(format!(
                "'{value}' is not json:<path>, claude-cache:<path>, claude-cache-weekly:<path>, codex-sessions[:<dir>], codex-app[:<dir>], agy-usage or none"
            )),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Json(path) => format!("json:{}", path.display()),
            Self::ClaudeCache(path) => format!("claude-cache:{}", path.display()),
            Self::ClaudeCacheWeekly(path) => format!("claude-cache-weekly:{}", path.display()),
            Self::CodexSessions(dir) | Self::CodexSince { dir, .. } => {
                format!("codex-sessions:{}", dir.display())
            }
            Self::CodexApp { home, .. } => format!("codex-app:{}", home.display()),
            Self::AgyUsage(_) => "agy-usage".to_owned(),
            Self::None => "none".to_owned(),
            Self::Unset => "unset".to_owned(),
        }
    }
}

/// One usage window: how full it is and how long it runs.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub name: String,
    pub used_pct: f64,
    pub window_minutes: u64,
    /// Shown as the source gives it. A number is Unix seconds, and the window has reset once it
    /// passes.
    pub resets_at: Option<Value>,
}

impl Window {
    pub fn resets_at_s(&self) -> Option<u64> {
        self.resets_at.as_ref().and_then(Value::as_u64)
    }
}

/// What a source read: when the figures were taken, and the windows.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub taken_ms: u64,
    pub windows: Vec<Window>,
    /// The figures stay true past their age until each window resets: nothing but the agent
    /// itself changes them, and it records every change where they were read.
    pub holds_until_reset: bool,
}

/// `reading` keyed by `home`: `<name>-<12 hex digits of the SHA-256 of the home's path>.json`.
fn home_reading(reading: &Path, home: &Path) -> PathBuf {
    let hash = crate::dashboard::text::sha256_hex(home.as_os_str().as_encoded_bytes());
    let stem = reading
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    reading.with_file_name(format!("{stem}-{}.json", &hash[..12]))
}

/// What a built-in fetch's source says before its first reading, in place of a missing file's path.
pub const NO_READING_YET: &str = "no reading yet";

/// Reads the source; `None` has no reading.
pub fn read(source: &Source) -> Result<Reading, String> {
    match source {
        Source::Json(path) => parse_normalized(&read_file(path)?),
        Source::ClaudeCache(path) => parse_claude_cache(&read_file(path)?, true),
        Source::ClaudeCacheWeekly(path) => parse_claude_cache(&read_file(path)?, false),
        Source::CodexSessions(dir) => read_codex_sessions(dir, 0).map(|(reading, _)| reading),
        Source::CodexSince { dir, since_ms, own } => read_codex_sessions(dir, *since_ms)
            .or_else(|_| read_codex_sessions(own, 0))
            .map(|(reading, _)| reading),
        Source::CodexApp {
            home,
            reading,
            since_ms,
        } => read_codex_app(home, reading, *since_ms),
        Source::AgyUsage(path) => read_kept(path),
        Source::None | Source::Unset => Err("no source".to_owned()),
    }
}

/// A built-in fetch's reading, [`NO_READING_YET`] while it has written none.
fn read_kept(path: &Path) -> Result<Reading, String> {
    if !path.exists() {
        return Err(NO_READING_YET.to_owned());
    }
    parse_normalized(&read_file(path)?)
}

/// The newer of the rollouts' reading and the app server's, each window named by its length, so
/// a window keeps one name, and its `USAGE_STEPS_codex_<window>`, whichever was newer. Both hold
/// until their windows reset, as a rollout's does: any run on this home writes a newer rollout.
/// With no app-server reading yet, a missing or unreadable rollout is [`NO_READING_YET`]: the
/// fetch either writes one or keeps why it failed, and that reason is shown instead. A limit the
/// rollout flags reads as the app server's does ([`with_limit`]), so a newer rollout cannot wipe
/// a block the answer showed.
fn read_codex_app(home: &Path, reading: &Path, since_ms: u64) -> Result<Reading, String> {
    let sessions =
        read_codex_sessions(&home.join("sessions"), since_ms).and_then(|(mut reading, flags)| {
            reading.windows = named_by_length(reading.windows)?;
            let flag = codex_flagged(
                flags.spend.as_ref(),
                flags.reached.as_ref(),
                "the rollout's",
            )?;
            if flag != Flag::None {
                reading.windows = with_limit(reading.windows, flag == Flag::Named)?;
            }
            Ok(reading)
        });
    // Anything at the path is a reading to weigh, a planted link or folder included: one that does
    // not read loses to the rollouts, and says so without its path.
    let app = std::fs::symlink_metadata(reading).is_ok().then(|| {
        read_file(reading)
            .map_err(|_| "the app server's kept reading cannot be read".to_owned())
            .and_then(|bytes| parse_normalized(&bytes))
    });
    let mut newest = match (sessions, app) {
        // A tie goes to the app server's, read for this purpose alone.
        (Ok(sessions), Some(Ok(app))) if app.taken_ms >= sessions.taken_ms => app,
        (Ok(sessions), _) => sessions,
        (Err(_), Some(app)) => app?,
        (Err(_), None) => return Err(NO_READING_YET.to_owned()),
    };
    newest.holds_until_reset = true;
    Ok(newest)
}

/// The window a limit Codex flags reads as: full, so the seat allows nothing until it resets or a
/// reading comes without the flag.
pub const LIMIT_WINDOW: &str = "limit_reached";

/// A limit Codex flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flag {
    None,
    /// Spend control reached, or usage not allowed: no window says which.
    Spend,
    /// A rate limit reached, which a window at its limit shows.
    Named,
}

/// The limit Codex flags: a limit of any kind reached (`reached`, its name), else spend control
/// reached (`spend`). A null or missing flag is none; either of another type is no reading,
/// `whose` naming where it came from.
pub fn codex_flagged(
    spend: Option<&Value>,
    reached: Option<&Value>,
    whose: &str,
) -> Result<Flag, String> {
    let spend = match spend {
        None | Some(Value::Null) => false,
        Some(Value::Bool(spend)) => *spend,
        Some(_) => return Err(format!("{whose} spend control is not true or false")),
    };
    let reached = match reached {
        None | Some(Value::Null) => false,
        Some(Value::String(_)) => true,
        Some(_) => return Err(format!("{whose} limit reached is not a name")),
    };
    Ok(if reached {
        Flag::Named
    } else if spend {
        Flag::Spend
    } else {
        Flag::None
    })
}

/// `windows` and a full [`LIMIT_WINDOW`] as long as the shortest of them, five hours without one,
/// resetting when the limit should lift: with `named`, when a window at its limit resets, else when
/// the last of them does. With no reset known it has none, and lifts once its reading is past
/// `USAGE_MAX_AGE` (`crate::usage::assess`).
pub fn with_limit(mut windows: Vec<Window>, named: bool) -> Result<Vec<Window>, String> {
    let minutes = windows
        .iter()
        .map(|window| window.window_minutes)
        .min()
        .unwrap_or(300);
    let full = windows
        .iter()
        .filter(|window| named && window.used_pct >= 100.0)
        .filter_map(Window::resets_at_s)
        .max();
    let resets = full.or_else(|| windows.iter().filter_map(Window::resets_at_s).max());
    windows.push(window(
        LIMIT_WINDOW.to_owned(),
        100.0,
        minutes,
        resets.map(Value::from),
    )?);
    Ok(windows)
}

/// A window's name by its length: `five_hour` for 300 minutes, `weekly` for 10080, else
/// `<minutes>_minutes`.
pub fn length_name(minutes: u64) -> String {
    match minutes {
        300 => "five_hour".to_owned(),
        10_080 => "weekly".to_owned(),
        _ => format!("{minutes}_minutes"),
    }
}

/// A window's name for people: `5-hour` and `Weekly` for those names, after its group where it
/// names one (agy's `gemini_weekly` reads `Gemini weekly`, Claude's `seven_day_opus` `Weekly
/// Opus`), by its length only where the name says nothing else (Codex's `primary`, `secondary`
/// and `<n>_minutes`), else its name in words: two windows never read alike.
pub fn window_label(name: &str, minutes: u64) -> String {
    let capital = |text: &str| {
        let mut letters = text.chars();
        letters.next().map_or_else(String::new, |first| {
            format!("{}{}", first.to_ascii_uppercase(), letters.as_str())
        })
    };
    let grouped = |suffix: &str, length: &str| {
        name.strip_suffix(suffix)
            .filter(|group| !group.is_empty())
            .map(|group| format!("{} {length}", capital(group)))
    };
    if let Some(label) = grouped("_five_hour", "5-hour").or_else(|| grouped("_weekly", "weekly")) {
        return label;
    }
    let by_length = || match minutes {
        300 => "5-hour".to_owned(),
        10_080 => "Weekly".to_owned(),
        _ => format!("{minutes} minutes"),
    };
    let numbered = name
        .strip_suffix("_minutes")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()));
    match name {
        "limit_reached" => "Limit reached".to_owned(),
        "five_hour" => "5-hour".to_owned(),
        "weekly" | "seven_day" => "Weekly".to_owned(),
        "primary" | "secondary" => by_length(),
        _ if numbered => by_length(),
        _ => match name.strip_prefix("seven_day_") {
            Some(model) => format!("Weekly {}", capital(&model.replace('_', " "))),
            None => capital(&name.replace('_', " ")),
        },
    }
}

/// `windows` renamed by their lengths; two of one length are refused, as one name twice is.
fn named_by_length(windows: Vec<Window>) -> Result<Vec<Window>, String> {
    let mut names = HashSet::new();
    windows
        .into_iter()
        .map(|window| {
            let name = length_name(window.window_minutes);
            if !names.insert(name.clone()) {
                return Err(format!("two windows of {} minutes", window.window_minutes));
            }
            Ok(Window { name, ..window })
        })
        .collect()
}

/// A built-in fetch's reading as the normalized document [`parse_normalized`] reads: the windows'
/// figures alone.
pub fn normalized_document(taken_ms: u64, windows: &[Window]) -> String {
    let windows: Vec<Value> = windows
        .iter()
        .map(|window| {
            serde_json::json!({
                "name": window.name,
                "used_pct": window.used_pct,
                "window_minutes": window.window_minutes,
                "resets_at": window.resets_at,
            })
        })
        .collect();
    serde_json::json!({"timestamp": taken_ms, "windows": windows}).to_string()
}

fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    let file =
        crate::regular::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() as u64 > FILE_LIMIT {
        return Err(format!(
            "{}: larger than {FILE_LIMIT} bytes",
            path.display()
        ));
    }
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Normalized {
    timestamp: u64,
    windows: Vec<NormalizedWindow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NormalizedWindow {
    name: String,
    used_pct: f64,
    window_minutes: u64,
    #[serde(default)]
    resets_at: Option<Value>,
}

/// `{"timestamp": <ms>, "windows": [{"name", "used_pct", "window_minutes", "resets_at"?}]}`.
pub fn parse_normalized(bytes: &[u8]) -> Result<Reading, String> {
    let doc: Normalized =
        serde_json::from_slice(bytes).map_err(|error| format!("not a usage document: {error}"))?;
    if doc.windows.len() > MAX_WINDOWS {
        return Err(format!("more than {MAX_WINDOWS} windows"));
    }
    let mut names = HashSet::new();
    let windows = doc
        .windows
        .into_iter()
        .map(|raw| {
            if !names.insert(raw.name.clone()) {
                return Err(format!("window {} is listed twice", raw.name));
            }
            window(raw.name, raw.used_pct, raw.window_minutes, raw.resets_at)
        })
        .collect::<Result<_, _>>()?;
    Ok(Reading {
        taken_ms: doc.timestamp,
        windows,
        holds_until_reset: false,
    })
}

/// Claude Code's cache: `{"timestamp": <ms>, "data": {"fiveHourPercent": n, "weeklyPercent": n}}`,
/// with optional `fiveHourResetsAt` and `weeklyResetsAt`. Each window read must be a number: one
/// missing is an error, never a plan without that limit, since these windows gate the ticks. The
/// usual fetch writes a five-hour figure of 0 for a plan without one, so `five_hour` says whether
/// the plan has that window at all, and without it the figure is not read.
pub fn parse_claude_cache(bytes: &[u8], five_hour: bool) -> Result<Reading, String> {
    let doc: Value =
        serde_json::from_slice(bytes).map_err(|error| format!("not a usage cache: {error}"))?;
    let taken_ms = doc
        .get("timestamp")
        .and_then(Value::as_f64)
        .filter(|ms| ms.is_finite() && *ms >= 0.0)
        .ok_or("the cache has no timestamp")?;
    let data = doc.get("data").ok_or("the cache has no data")?;
    let pct = |key: &str| {
        data.get(key)
            .and_then(Value::as_f64)
            .ok_or_else(|| format!("the cache has no {key}"))
    };
    let resets = |key: &str| data.get(key).filter(|value| value.is_string()).cloned();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let taken_ms = taken_ms as u64;
    let mut windows = Vec::with_capacity(2);
    if five_hour {
        windows.push(window(
            "five_hour".to_owned(),
            pct("fiveHourPercent")?,
            300,
            resets("fiveHourResetsAt"),
        )?);
    }
    windows.push(window(
        "weekly".to_owned(),
        pct("weeklyPercent")?,
        10_080,
        resets("weeklyResetsAt"),
    )?);
    Ok(Reading {
        taken_ms,
        windows,
        holds_until_reset: false,
    })
}

/// A window, its name, figure, length and reset checked as a normalized document's are.
pub fn window(
    name: String,
    used_pct: f64,
    window_minutes: u64,
    resets_at: Option<Value>,
) -> Result<Window, String> {
    if name.is_empty()
        || name.len() > 32
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(format!(
            "window name {name:?} is not 1 to 32 of A-Z, a-z, 0-9 and _"
        ));
    }
    if !used_pct.is_finite() || used_pct < 0.0 {
        return Err(format!(
            "window {name}: used {used_pct} is not a percentage"
        ));
    }
    if window_minutes == 0 {
        return Err(format!("window {name}: window_minutes is 0"));
    }
    let resets_at = resets_at.filter(|value| !value.is_null());
    match &resets_at {
        None | Some(Value::String(_)) => {}
        Some(value) if value.as_u64().is_some_and(|at| at >= EPOCH_SECONDS_MIN) => {}
        Some(value) => {
            return Err(format!(
                "window {name}: resets_at {value} is not Unix seconds"
            ));
        }
    }
    Ok(Window {
        name,
        used_pct,
        window_minutes,
        resets_at,
    })
}

/// The last `rate_limits` of the newest `rollout-*.jsonl` under `dir` that has one, taken when its
/// line says, or when the file was last written if that is earlier. Codex keeps rollouts under `YYYY/MM/DD/`, named by their start, so the walk
/// goes newest first by name and stops at the first that reads, after [`ROLLOUTS_TRIED`] at most.
/// The limit flags of that `rate_limits` come beside it. Rollouts before `since_ms` are left out.
fn read_codex_sessions(dir: &Path, since_ms: u64) -> Result<(Reading, LimitFlags), String> {
    let mut tried = 0;
    let mut last_error = format!("{}: no rollout-*.jsonl", dir.display());
    for year in newest_first(dir, is_number)? {
        for month in newest_first(&dir.join(&year), is_number)? {
            let month = dir.join(&year).join(month);
            for day in newest_first(&month, is_number)? {
                let day = month.join(day);
                for name in newest_first(&day, is_rollout)? {
                    let path = day.join(name);
                    match rollout_windows(&path) {
                        Ok(Rollout {
                            windows,
                            flags,
                            at_ms,
                        }) => {
                            let modified = std::fs::metadata(&path)
                                .and_then(|meta| meta.modified())
                                .map_err(|error| format!("{}: {error}", path.display()))?;
                            let modified_ms =
                                modified.duration_since(UNIX_EPOCH).map_or(0, |since| {
                                    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                                });
                            // The line's own time, unless the file says it is older: a later
                            // write to the file says nothing of when Codex read these figures.
                            let taken_ms = at_ms.map_or(modified_ms, |at| at.min(modified_ms));
                            if taken_ms < since_ms {
                                return Err(format!(
                                    "{}: no rollout since its account's sign-in moved there",
                                    dir.display()
                                ));
                            }
                            let reading = Reading {
                                taken_ms,
                                windows,
                                holds_until_reset: true,
                            };
                            return Ok((reading, flags));
                        }
                        Err(error) => last_error = error,
                    }
                    tried += 1;
                    if tried >= ROLLOUTS_TRIED {
                        return Err(last_error);
                    }
                }
            }
        }
    }
    Err(last_error)
}

fn is_number(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_rollout(name: &str) -> bool {
    name.starts_with("rollout-")
        && Path::new(name)
            .extension()
            .is_some_and(|ext| ext == "jsonl")
}

/// The names in `dir` that `keep` accepts, last first.
fn newest_first(dir: &Path, keep: fn(&str) -> bool) -> Result<Vec<String>, String> {
    let entries = std::fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let mut names = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index >= DIR_LIMIT {
            return Err(format!("{}: more than {DIR_LIMIT} entries", dir.display()));
        }
        if let Some(name) = entry
            .ok()
            .and_then(|entry| entry.file_name().into_string().ok())
            .filter(|name| keep(name))
        {
            names.push(name);
        }
    }
    names.sort_unstable_by(|a, b| b.cmp(a));
    Ok(names)
}

/// The last `rate_limits` in the tail of the rollout at `path`.
fn rollout_windows(path: &Path) -> Result<Rollout, String> {
    let mut file =
        crate::regular::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?
        .len();
    file.seek(SeekFrom::Start(len.saturating_sub(ROLLOUT_TAIL)))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let mut tail = Vec::new();
    file.take(ROLLOUT_TAIL)
        .read_to_end(&mut tail)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    parse_rollout_tail(&tail).map_err(|error| format!("{}: {error}", path.display()))
}

/// A rollout's `rate_limits`: its windows and its limit flags.
#[derive(Debug, PartialEq)]
pub struct Rollout {
    pub windows: Vec<Window>,
    pub flags: LimitFlags,
    /// When the line was written, as its `timestamp` says.
    pub at_ms: Option<u64>,
}

/// `spend_control_reached` and `rate_limit_reached_type`, as the rollout gives them.
#[derive(Debug, Default, PartialEq)]
pub struct LimitFlags {
    pub spend: Option<Value>,
    pub reached: Option<Value>,
}

/// The last line in `tail` whose `payload.rate_limits` is an object. A line cut by the tail's
/// start, or one still being written, does not parse and is passed over.
pub fn parse_rollout_tail(tail: &[u8]) -> Result<Rollout, String> {
    for line in tail.split(|&byte| byte == b'\n').rev() {
        if !contains(line, b"\"rate_limits\"") {
            continue;
        }
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(limits) = event
            .get("payload")
            .and_then(|payload| payload.get("rate_limits"))
            .filter(|limits| limits.is_object())
        else {
            continue;
        };
        let windows = ["primary", "secondary"]
            .into_iter()
            .filter_map(|name| {
                limits
                    .get(name)
                    .filter(|window| !window.is_null())
                    .map(|window| codex_window(name, window))
            })
            .collect::<Result<_, _>>()?;
        let flags = LimitFlags {
            spend: limits.get("spend_control_reached").cloned(),
            reached: limits.get("rate_limit_reached_type").cloned(),
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let at_ms = event
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(crate::dashboard::text::parse_iso)
            .filter(|at| at.is_finite() && *at > 0.0)
            .map(|at| (at * 1000.0) as u64);
        return Ok(Rollout {
            windows,
            flags,
            at_ms,
        });
    }
    Err("no rate_limits in the newest rollout".to_owned())
}

fn codex_window(name: &str, raw: &Value) -> Result<Window, String> {
    let used = raw
        .get("used_percent")
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("{name} has no used_percent"))?;
    let minutes = raw
        .get("window_minutes")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{name} has no window_minutes"))?;
    window(
        name.to_owned(),
        used,
        minutes,
        raw.get("resets_at").cloned(),
    )
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|part| part == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODEX_LINE: &str = r#"{"timestamp":"2026-09-19T12:35:05.002Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","primary":{"used_percent":48.0,"window_minutes":10080,"resets_at":1790412153},"secondary":null,"credits":{"has_credits":false}}}}"#;

    #[test]
    fn sources_parse() {
        let none = Defaults::default();
        assert_eq!(
            Source::parse("json:/u/a.json", &none),
            Ok(Source::Json("/u/a.json".into()))
        );
        assert_eq!(
            Source::parse("claude-cache:/u/c.json", &none),
            Ok(Source::ClaudeCache("/u/c.json".into()))
        );
        assert_eq!(
            Source::parse("claude-cache-weekly:/u/c.json", &none),
            Ok(Source::ClaudeCacheWeekly("/u/c.json".into()))
        );
        let seat = Defaults {
            codex_home: Some("/h/.codex".into()),
            reading: Some("/st/usage/codex.json".into()),
            codex_since_ms: 5,
        };
        assert_eq!(
            Source::parse("codex-sessions", &seat),
            Ok(Source::CodexSessions("/h/.codex/sessions".into()))
        );
        assert_eq!(
            Source::parse("codex-sessions:/s", &none),
            Ok(Source::CodexSessions("/s".into()))
        );
        assert_eq!(
            Source::parse("codex-app", &seat),
            Ok(Source::CodexApp {
                home: "/h/.codex".into(),
                reading: "/st/usage/codex.json".into(),
                since_ms: 5,
            })
        );
        // A home it names keeps a reading of its own, never the seat's default one, and all its
        // rollouts.
        let Ok(Source::CodexApp {
            home,
            reading,
            since_ms,
        }) = Source::parse("codex-app:/other", &seat)
        else {
            panic!("codex-app:/other");
        };
        assert_eq!((home, since_ms), (PathBuf::from("/other"), 0));
        let name = reading.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("codex-") && name.len() == "codex-".len() + 12 + ".json".len(),
            "{name}"
        );
        assert_eq!(reading.parent(), Some(Path::new("/st/usage")));
        let Ok(Source::CodexApp {
            reading: elsewhere, ..
        }) = Source::parse("codex-app:/else", &seat)
        else {
            panic!("codex-app:/else");
        };
        assert_ne!(reading, elsewhere);
        assert_eq!(
            Source::parse("agy-usage", &seat),
            Ok(Source::AgyUsage("/st/usage/codex.json".into()))
        );
        assert_eq!(Source::parse("none", &none), Ok(Source::None));
        for bad in [
            "json",
            "json:",
            "claude-cache",
            "claude-cache-weekly",
            "claude-cache-weekly:",
            "none:/x",
            "http://x",
            "",
            "codex-sessions",
            "codex-app",
            "agy-usage",
        ] {
            assert!(Source::parse(bad, &none).is_err(), "{bad}");
        }
        assert!(Source::parse("agy-usage:/x", &seat).is_err());
        // Without a state directory there is nowhere to keep the fetch's reading.
        let stateless = Defaults {
            reading: None,
            ..seat
        };
        assert!(
            Source::parse("codex-app", &stateless)
                .unwrap_err()
                .contains("state directory")
        );
    }

    #[test]
    fn a_normalized_document_holds_any_windows() {
        let reading = parse_normalized(
            br#"{"timestamp": 1700000000000, "windows": [
                {"name": "five_hour", "used_pct": 12.5, "window_minutes": 300, "resets_at": "2026-11-28T17:00:00Z"},
                {"name": "monthly", "used_pct": 40, "window_minutes": 43200}]}"#,
        )
        .unwrap();
        assert_eq!(reading.taken_ms, 1_700_000_000_000);
        assert_eq!(reading.windows.len(), 2);
        assert!((reading.windows[0].used_pct - 12.5).abs() < f64::EPSILON);
        assert_eq!(reading.windows[1].window_minutes, 43_200);
        assert_eq!(reading.windows[1].resets_at, None);
        assert!(!reading.holds_until_reset);
        let empty = parse_normalized(br#"{"timestamp": 1, "windows": []}"#).unwrap();
        assert!(
            empty.windows.is_empty(),
            "weighed as unreadable, not refused here"
        );
    }

    #[test]
    fn a_malformed_normalized_document_is_refused() {
        for bad in [
            &b"not json"[..],
            br#"{"windows": []}"#,
            br#"{"timestamp": 1}"#,
            br#"{"timestamp": -1, "windows": []}"#,
            br#"{"timestamp": 1, "windows": [{"name": "a b", "used_pct": 1, "window_minutes": 5}]}"#,
            br#"{"timestamp": 1, "windows": [{"name": "a", "used_pct": -1, "window_minutes": 5}]}"#,
            br#"{"timestamp": 1, "windows": [{"name": "a", "used_pct": 1, "window_minutes": 0}]}"#,
            br#"{"timestamp": 1, "windows": [{"name": "a", "used_pct": "1", "window_minutes": 5}]}"#,
            br#"{"timestamp": 1, "windows": [{"name": "a", "used_pct": 1, "window_minutes": 5, "extra": 1}]}"#,
            br#"{"timestamp": 1, "windows": [{"name": "a", "used_pct": 1, "window_minutes": 5, "resets_at": 1790}]}"#,
            br#"{"timestamp": 1, "windows": [{"name": "a", "used_pct": 1, "window_minutes": 5, "resets_at": -5}]}"#,
            br#"{"timestamp": 1, "windows": [{"name": "a", "used_pct": 1, "window_minutes": 5, "resets_at": true}]}"#,
            br#"{"timestamp": 1, "windows": [{"name": "a", "used_pct": 1, "window_minutes": 5}, {"name": "a", "used_pct": 2, "window_minutes": 5}]}"#,
        ] {
            assert!(parse_normalized(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        let many: Vec<String> = (0..=MAX_WINDOWS)
            .map(|i| format!(r#"{{"name": "w{i}", "used_pct": 1, "window_minutes": 5}}"#))
            .collect();
        let doc = format!(r#"{{"timestamp": 1, "windows": [{}]}}"#, many.join(","));
        assert!(parse_normalized(doc.as_bytes()).is_err());
    }

    #[test]
    fn the_claude_cache_gives_both_windows() {
        let reading = parse_claude_cache(
            br#"{"timestamp": 1700000000000, "data": {"fiveHourPercent": 61, "weeklyPercent": 12.5, "weeklyResetsAt": "2026-12-01T00:00:00Z"}}"#,
            true,
        )
        .unwrap();
        let names: Vec<_> = reading.windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["five_hour", "weekly"]);
        assert_eq!(reading.windows[0].window_minutes, 300);
        assert_eq!(reading.windows[1].window_minutes, 10_080);
        assert!((reading.windows[0].used_pct - 61.0).abs() < f64::EPSILON);
        assert_eq!(
            reading.windows[1].resets_at,
            Some(Value::from("2026-12-01T00:00:00Z"))
        );
    }

    #[test]
    fn a_claude_cache_missing_its_five_hour_figure_is_an_error() {
        for bad in [
            &b"{}"[..],
            br#"{"timestamp": 1, "data": {"weeklyPercent": 40}}"#,
            br#"{"timestamp": 1, "data": {"fiveHourPercent": null, "weeklyPercent": 40}}"#,
            br#"{"timestamp": 1, "data": {"fiveHourPercent": 1}}"#,
            br#"{"timestamp": 1, "data": {"fiveHourPercent": 1, "weeklyPercent": null}}"#,
            br#"{"timestamp": 1, "data": {"fiveHourPercent": "1", "weeklyPercent": 1}}"#,
            br#"{"timestamp": 1, "data": {}}"#,
            br#"{"data": {"fiveHourPercent": 1, "weeklyPercent": 1}}"#,
            b"[1, 2]",
        ] {
            assert!(
                parse_claude_cache(bad, true).is_err(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn a_weekly_only_claude_cache_reads_the_weekly_window_alone() {
        // The usual fetch writes 0 for the five-hour figure of a plan without one.
        for cache in [
            &br#"{"timestamp": 1, "data": {"fiveHourPercent": 0, "fiveHourResetsAt": "", "weeklyPercent": 40}}"#[..],
            br#"{"timestamp": 1, "data": {"weeklyPercent": 40}}"#,
        ] {
            let reading = parse_claude_cache(cache, false).unwrap();
            let names: Vec<_> = reading.windows.iter().map(|w| w.name.as_str()).collect();
            assert_eq!(names, ["weekly"], "{}", String::from_utf8_lossy(cache));
            assert!((reading.windows[0].used_pct - 40.0).abs() < f64::EPSILON);
        }
        for bad in [
            &br#"{"timestamp": 1, "data": {"fiveHourPercent": 1}}"#[..],
            br#"{"timestamp": 1, "data": {"weeklyPercent": null}}"#,
            br#"{"timestamp": 1, "data": {}}"#,
            br#"{"data": {"weeklyPercent": 1}}"#,
        ] {
            assert!(
                parse_claude_cache(bad, false).is_err(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn a_rollout_gives_its_last_rate_limits_and_a_null_window_is_absent() {
        let older = CODEX_LINE.replace("48.0", "10.0");
        let tail = format!(
            "{older}\n{{\"type\":\"other\"}}\n{CODEX_LINE}\n{{\"partial\": \"rate_limits\""
        );
        let windows = parse_rollout_tail(tail.as_bytes()).unwrap().windows;
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].name, "primary");
        assert!((windows[0].used_pct - 48.0).abs() < f64::EPSILON);
        assert_eq!(windows[0].window_minutes, 10_080);
        assert_eq!(windows[0].resets_at_s(), Some(1_790_412_153));
        let both = CODEX_LINE.replace(
            r#""secondary":null"#,
            r#""secondary":{"used_percent":5,"window_minutes":300,"resets_at":1790000000}"#,
        );
        let names: Vec<_> = parse_rollout_tail(both.as_bytes())
            .unwrap()
            .windows
            .into_iter()
            .map(|w| w.name)
            .collect();
        assert_eq!(names, ["primary", "secondary"]);
    }

    #[test]
    fn a_rollout_without_usable_rate_limits_is_refused() {
        assert!(parse_rollout_tail(b"").is_err());
        assert!(parse_rollout_tail(br#"{"payload":{"rate_limits":null}}"#).is_err());
        let broken = CODEX_LINE.replace(r#""window_minutes":10080,"#, "");
        assert!(parse_rollout_tail(broken.as_bytes()).is_err());
        // Milliseconds, or a duration, are not the Unix seconds a reset is read as.
        let millis = CODEX_LINE.replace("1790412153", "1790412153000000000000");
        assert!(parse_rollout_tail(millis.as_bytes()).is_err());
        let duration = CODEX_LINE.replace("1790412153", "3600");
        assert!(parse_rollout_tail(duration.as_bytes()).is_err());
        // Both windows null: no window, which the weighing reads as no reading.
        let neither = CODEX_LINE.replace(
            r#""primary":{"used_percent":48.0,"window_minutes":10080,"resets_at":1790412153}"#,
            r#""primary":null"#,
        );
        assert_eq!(
            parse_rollout_tail(neither.as_bytes()).map(|rollout| rollout.windows),
            Ok(Vec::new())
        );
    }

    #[test]
    fn the_newest_rollout_is_read_from_its_tail() {
        let dir = std::env::temp_dir().join(format!("usage-codex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let day = dir.join("2026/09/19");
        std::fs::create_dir_all(&day).unwrap();
        // An earlier day, and an earlier session of the newest day.
        std::fs::create_dir_all(dir.join("2026/09/18")).unwrap();
        std::fs::write(
            dir.join("2026/09/18/rollout-2026-09-18T23-00-00-a.jsonl"),
            CODEX_LINE.replace("48.0", "7.0") + "\n",
        )
        .unwrap();
        let old = day.join("rollout-2026-09-19T10-00-00-b.jsonl");
        std::fs::write(&old, CODEX_LINE.replace("48.0", "99.0") + "\n").unwrap();
        // A huge rollout: the rate_limits line sits after more than the tail's worth of other lines.
        let filler = format!(
            "{{\"type\":\"response\",\"text\":\"{}\"}}\n",
            "x".repeat(1 << 16)
        );
        let newest = day.join("rollout-2026-09-19T11-00-00-c.jsonl");
        let mut big = filler.repeat(usize::try_from(ROLLOUT_TAIL >> 16).unwrap() + 4);
        big.push_str(CODEX_LINE);
        big.push('\n');
        std::fs::write(&newest, &big).unwrap();
        std::fs::write(day.join("notes.jsonl"), CODEX_LINE.replace("48.0", "1.0")).unwrap();
        let reading = read(&Source::CodexSessions(dir.clone())).unwrap();
        assert!(reading.holds_until_reset);
        assert!((reading.windows[0].used_pct - 48.0).abs() < f64::EPSILON);

        // A session that just started has no rate_limits yet: the one before it still reads.
        let started = day.join("rollout-2026-09-19T12-00-00-d.jsonl");
        std::fs::write(&started, "{\"type\":\"session_meta\"}\n").unwrap();
        let reading = read(&Source::CodexSessions(dir.clone())).unwrap();
        assert!((reading.windows[0].used_pct - 48.0).abs() < f64::EPSILON);
        std::fs::remove_file(&started).unwrap();

        // With the line pushed out of the tail, the session before reads, then the day before.
        let mut buried = CODEX_LINE.to_owned() + "\n";
        buried.push_str(&filler.repeat(usize::try_from(ROLLOUT_TAIL >> 16).unwrap() + 4));
        std::fs::write(&newest, &buried).unwrap();
        let reading = read(&Source::CodexSessions(dir.clone())).unwrap();
        assert!((reading.windows[0].used_pct - 99.0).abs() < f64::EPSILON);
        std::fs::remove_file(&old).unwrap();
        let reading = read(&Source::CodexSessions(dir.clone())).unwrap();
        assert!((reading.windows[0].used_pct - 7.0).abs() < f64::EPSILON);
        std::fs::remove_dir_all(dir.join("2026/09/18")).unwrap();
        assert!(read(&Source::CodexSessions(dir.clone())).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(read(&Source::CodexSessions(dir)).is_err());
    }

    #[test]
    fn the_walk_stops_after_the_newest_rollouts() {
        let dir = std::env::temp_dir().join(format!("usage-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let day = dir.join("2026/11/28");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("rollout-2026-11-28T00-00-00-a.jsonl"),
            CODEX_LINE.to_owned() + "\n",
        )
        .unwrap();
        // More sessions without a reading than the walk tries: the one under them is never read.
        for i in 0..ROLLOUTS_TRIED {
            std::fs::write(
                day.join(format!("rollout-2026-11-28T01-00-{i:02}-x.jsonl")),
                "{}\n",
            )
            .unwrap();
        }
        let result = read(&Source::CodexSessions(dir.clone()));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_err());
    }

    fn window_of(name: &str, used_pct: f64, window_minutes: u64) -> Window {
        Window {
            name: name.to_owned(),
            used_pct,
            window_minutes,
            resets_at: Some(Value::from(1_790_000_000_u64)),
        }
    }

    fn used(reading: &Reading) -> Vec<(&str, f64)> {
        reading
            .windows
            .iter()
            .map(|w| (w.name.as_str(), w.used_pct))
            .collect()
    }

    #[test]
    fn a_codex_home_reads_the_newer_of_its_rollouts_and_the_app_servers_answer() {
        let dir = std::env::temp_dir().join(format!("usage-codex-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let kept = dir.join("usage/codex@work.json");
        let source = Source::CodexApp {
            home: home.clone(),
            reading: kept.clone(),
            since_ms: 0,
        };
        // Before any run or fetch: no path, no OS error.
        assert_eq!(read(&source), Err(NO_READING_YET.to_owned()));
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        assert_eq!(read(&source), Err(NO_READING_YET.to_owned()));

        std::fs::create_dir_all(dir.join("usage")).unwrap();
        let answer = |taken_ms: u64| {
            normalized_document(
                taken_ms,
                &[
                    window_of("five_hour", 5.0, 300),
                    window_of("weekly", 10.0, 10_080),
                ],
            )
        };
        std::fs::write(&kept, answer(1_000_000_000_000)).unwrap();
        let reading = read(&source).unwrap();
        assert_eq!(used(&reading), [("five_hour", 5.0), ("weekly", 10.0)]);
        assert!(reading.holds_until_reset);

        // A rollout written since is newer, its windows named by their length as the answer's are.
        let day = home.join("sessions/2026/12/20");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("rollout-2026-12-20T10-00-00-a.jsonl"),
            CODEX_LINE.to_owned() + "\n",
        )
        .unwrap();
        let reading = read(&source).unwrap();
        assert_eq!(used(&reading), [("weekly", 48.0)]);
        assert!(reading.holds_until_reset);

        // An answer taken after the rollout was written wins again.
        let later = reading.taken_ms + 1000;
        std::fs::write(&kept, answer(later)).unwrap();
        let reading = read(&source).unwrap();
        assert_eq!(reading.taken_ms, later);
        assert_eq!(used(&reading), [("five_hour", 5.0), ("weekly", 10.0)]);

        // A broken answer is no reading of its own: the rollout reads, and without it the
        // answer's fault shows rather than "no reading yet".
        std::fs::write(&kept, "not json").unwrap();
        assert_eq!(used(&read(&source).unwrap()), [("weekly", 48.0)]);
        std::fs::remove_dir_all(home.join("sessions")).unwrap();
        let why = read(&source).unwrap_err();
        assert!(why.starts_with("not a usage document"), "{why}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn windows_read_for_people() {
        for (name, minutes, label) in [
            ("five_hour", 300, "5-hour"),
            ("weekly", 10_080, "Weekly"),
            ("seven_day", 10_080, "Weekly"),
            ("primary", 300, "5-hour"),
            ("secondary", 10_080, "Weekly"),
            ("gemini_weekly", 10_080, "Gemini weekly"),
            ("other_five_hour", 300, "Other 5-hour"),
            ("limit_reached", 300, "Limit reached"),
            ("1440_minutes", 1440, "1440 minutes"),
            ("primary", 1440, "1440 minutes"),
            ("monthly", 43_200, "Monthly"),
            // Distinct names keep their own words, whatever their length.
            ("seven_day_opus", 10_080, "Weekly Opus"),
            ("seven_day_sonnet", 10_080, "Weekly Sonnet"),
            ("session", 300, "Session"),
            ("opus", 10_080, "Opus"),
        ] {
            assert_eq!(window_label(name, minutes), label, "{name}");
        }
    }

    #[test]
    fn something_planted_at_the_app_reading_loses_to_the_rollouts() {
        let dir = std::env::temp_dir().join(format!("usage-codex-planted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let kept = dir.join("codex.json");
        let app = Source::CodexApp {
            home: home.clone(),
            reading: kept.clone(),
            since_ms: 0,
        };
        std::fs::create_dir_all(&kept).unwrap();
        let why = read(&app).unwrap_err();
        assert_eq!(why, "the app server's kept reading cannot be read");
        let day = home.join("sessions/2026/12/20");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(
            day.join("rollout-2026-12-20T10-00-00-a.jsonl"),
            CODEX_LINE.to_owned() + "\n",
        )
        .unwrap();
        assert_eq!(used(&read(&app).unwrap()), [("weekly", 48.0)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_rollout_is_as_old_as_its_line_and_a_tie_goes_to_the_app_server() {
        let dir = std::env::temp_dir().join(format!("usage-codex-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let day = home.join("sessions/2026/12/20");
        std::fs::create_dir_all(&day).unwrap();
        // Written just now, but the figures are of the line's time, September's.
        std::fs::write(
            day.join("rollout-2026-12-20T10-00-00-a.jsonl"),
            CODEX_LINE.to_owned() + "\n",
        )
        .unwrap();
        let reading = read(&Source::CodexSessions(home.join("sessions"))).unwrap();
        assert_eq!(
            reading.taken_ms,
            crate::supervisor::epoch_of("2026-09-19T12:35:05Z").unwrap() * 1000 + 2
        );
        let kept = dir.join("codex.json");
        std::fs::write(
            &kept,
            normalized_document(reading.taken_ms, &[window_of("five_hour", 5.0, 300)]),
        )
        .unwrap();
        let app = Source::CodexApp {
            home: home.clone(),
            reading: kept,
            since_ms: 0,
        };
        assert_eq!(used(&read(&app).unwrap()), [("five_hour", 5.0)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_newer_rollout_keeps_a_limit_it_flags() {
        let dir = std::env::temp_dir().join(format!("usage-codex-flags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let day = home.join("sessions/2026/12/20");
        std::fs::create_dir_all(&day).unwrap();
        let app = Source::CodexApp {
            home: home.clone(),
            reading: dir.join("codex.json"),
            since_ms: 0,
        };
        let rollout = day.join("rollout-2026-12-20T10-00-00-a.jsonl");
        let flagged = |flags: &str| {
            CODEX_LINE.replace(
                r#""credits":{"has_credits":false}"#,
                &format!(r#""credits":{{"has_credits":false}},{flags}"#),
            ) + "\n"
        };
        for flags in [
            r#""spend_control_reached":true,"rate_limit_reached_type":null"#,
            r#""spend_control_reached":null,"rate_limit_reached_type":"rate_limit_reached""#,
        ] {
            std::fs::write(&rollout, flagged(flags)).unwrap();
            let reading = read(&app).unwrap();
            assert_eq!(
                used(&reading),
                [("weekly", 48.0), (LIMIT_WINDOW, 100.0)],
                "{flags}"
            );
            // codex-sessions reads the windows alone, as it always has.
            let sessions = read(&Source::CodexSessions(home.join("sessions"))).unwrap();
            assert_eq!(used(&sessions), [("primary", 48.0)]);
        }
        std::fs::write(
            &rollout,
            flagged(r#""spend_control_reached":false,"rate_limit_reached_type":null"#),
        )
        .unwrap();
        assert_eq!(used(&read(&app).unwrap()), [("weekly", 48.0)]);
        std::fs::write(&rollout, flagged(r#""spend_control_reached":"yes""#)).unwrap();
        assert_eq!(
            read(&app),
            Err(NO_READING_YET.to_owned()),
            "an odd flag is no reading"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rollout_windows_of_one_length_are_refused_by_length_name() {
        let two = vec![
            window_of("primary", 1.0, 300),
            window_of("secondary", 2.0, 300),
        ];
        assert!(named_by_length(two).is_err());
        assert_eq!(length_name(300), "five_hour");
        assert_eq!(length_name(10_080), "weekly");
        assert_eq!(length_name(1440), "1440_minutes");
    }

    #[test]
    fn agys_reading_before_its_first_fetch_names_no_path() {
        let path = std::env::temp_dir().join(format!("usage-agy-none-{}.json", std::process::id()));
        assert_eq!(
            read(&Source::AgyUsage(path)),
            Err(NO_READING_YET.to_owned())
        );
    }

    #[test]
    fn a_huge_file_is_not_a_reading() {
        let path = std::env::temp_dir().join(format!("usage-huge-{}.json", std::process::id()));
        let huge = format!(
            r#"{{"timestamp": 1, "windows": [], "pad": "{}"}}"#,
            "x".repeat(usize::try_from(FILE_LIMIT).unwrap())
        );
        std::fs::write(&path, huge).unwrap();
        let result = read(&Source::Json(path.clone()));
        std::fs::remove_file(&path).unwrap();
        assert!(result.unwrap_err().contains("larger than"));
    }
}
