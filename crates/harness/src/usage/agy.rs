//! The built-in usage fetch of agy's one sign-in: runs `agy usage --json` and writes its quota as a
//! `json:` reading under the state directory, as the Claude fetch does (`crate::usage::claude`).
//! agy reads its own sign-in from the OS keyring; the harness never asks the keyring, and keeps only
//! the windows' percentages and reset times.
//!
//! agy splits its quota into groups of models, each with a weekly and a five-hour limit, and gives
//! what is left of each. Each becomes a window of its own, `<group>_weekly` and `<group>_five_hour`,
//! its figure turned into what is used. The gate weighs them all: an entry's model names no group
//! agy reports, so agy's cap is that of its fullest window.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::claude::{self, Fetched};
use super::sources::{self, Window};
use crate::dashboard::files;
use crate::supervisor::epoch_of;
use crate::usage::Lookup;

const USAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// The windows every answer gives: each group's weekly and five-hour limits.
const EXPECTED: [&str; 4] = [
    "gemini_weekly",
    "gemini_five_hour",
    "other_weekly",
    "other_five_hour",
];
/// More groups or buckets than this is not the answer this reads.
const MAX_BUCKETS: usize = 32;

/// The fetch of agy's quota, with everything it reads from the settings taken up front.
pub struct Fetcher {
    program: String,
    env: Vec<(String, String)>,
    reading: PathBuf,
    /// `<root>/agy`, while it is there: `khemoo accounts use` moves agy's sign-ins under its lock.
    accounts: Option<PathBuf>,
}

impl Fetcher {
    /// `program` run with only the variables a sign-in check passes on, writing `reading`.
    pub fn new(env: Lookup, reading: &Path) -> Self {
        Self {
            program: super::fetch_bin(env, "agy"),
            env: crate::accounts::passed_env(std::env::vars()),
            reading: reading.to_owned(),
            accounts: crate::accounts::root(env)
                .ok()
                .map(|root| root.join("agy"))
                .filter(|dir| dir.is_dir()),
        }
    }

    /// Runs it by `deadline`, keeping why it failed beside the reading.
    pub fn run(&self, deadline: Instant) -> Result<Fetched, String> {
        claude::keep_outcome(&self.reading, self.fetch(deadline))
    }

    fn fetch(&self, deadline: Instant) -> Result<Fetched, String> {
        // Not while `khemoo accounts use` moves agy's sign-in: the reading would be of whichever
        // account agy's store held when agy asked.
        let _held = match &self.accounts {
            Some(dir) => Some(crate::swap::hold("agy", dir)?),
            None => None,
        };
        let Some(_lock) = claude::single_flight(&self.reading)? else {
            return Ok(Fetched::Busy);
        };
        let dir = super::BareDir::new(self.reading.parent().unwrap_or(Path::new(".")))?;
        let (status, stdout) = claude::run(
            &self.program,
            &["usage", "--json"],
            b"",
            claude::within(deadline, USAGE_TIMEOUT)?,
            &self.env,
            Some(dir.path()),
            true,
        )
        // Why names the program's path, which is no part of the reason kept and shown.
        .map_err(|_| "agy usage could not run".to_owned())?;
        match status {
            Some(0) => {}
            Some(code) => return Err(format!("agy usage exited {code}")),
            None => return Err("agy usage was stopped".to_owned()),
        }
        let answer: Value =
            serde_json::from_slice(&stdout).map_err(|_| "agy usage printed no JSON".to_owned())?;
        let windows = windows_of(&answer)?;
        let document = sources::normalized_document(super::now_ms(), &windows);
        files::write_replacing(&self.reading, &document)
            .map_err(|error| format!("{}: {error}", self.reading.display()))?;
        Ok(Fetched::Written)
    }
}

/// The windows of `agy usage --json`'s `command.data.groups[].buckets[]`, never its text table:
/// each bucket's group from its `id` before the last `-` (`gemini`, and `3p`, the Claude and GPT
/// models, as `other`), its length from `window` (`weekly` or `5h`), and its use as 100 less
/// `remaining_fraction` in percent; `reset_time` is read as Unix seconds. A missing or odd part
/// is no reading, and its reason names only a group and length it has checked: agy's text is no
/// part of it.
pub fn windows_of(answer: &Value) -> Result<Vec<Window>, String> {
    if answer.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        return Err("agy usage did not say it succeeded".to_owned());
    }
    let groups = answer
        .get("command")
        .and_then(|command| command.get("data"))
        .and_then(|data| data.get("groups"))
        .and_then(Value::as_array)
        .filter(|groups| !groups.is_empty() && groups.len() <= MAX_BUCKETS)
        .ok_or("agy usage gave no quota groups")?;
    let mut windows: Vec<Window> = Vec::new();
    for group in groups {
        let buckets = group
            .get("buckets")
            .and_then(Value::as_array)
            .filter(|buckets| !buckets.is_empty() && buckets.len() <= MAX_BUCKETS)
            .ok_or("agy usage gave a quota group without limits")?;
        for bucket in buckets {
            let field = |name: &str| bucket.get(name).and_then(Value::as_str);
            let id = field("id").ok_or("agy usage gave a limit without an id")?;
            let group = match id.rsplit_once('-').map(|(group, _)| group) {
                Some("3p") => "other",
                Some(group)
                    if !group.is_empty()
                        && group.len() <= 16
                        && group
                            .bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()) =>
                {
                    group
                }
                _ => return Err("agy usage gave a limit of no group it names".to_owned()),
            };
            let (length, minutes) = match field("window") {
                Some("weekly") => ("weekly", 10_080),
                Some("5h") => ("five_hour", 300),
                _ => {
                    return Err(format!(
                        "agy usage gave a {group} limit of no length it names"
                    ));
                }
            };
            let name = format!("{group}_{length}");
            let left = bucket
                .get("remaining_fraction")
                .and_then(Value::as_f64)
                .filter(|left| (0.0..=1.0).contains(left))
                .ok_or_else(|| format!("agy usage's {name} has no remaining fraction"))?;
            let resets = match bucket.get("reset_time") {
                None | Some(Value::Null) => None,
                Some(at) => Some(
                    at.as_str()
                        .and_then(epoch_of)
                        .ok_or_else(|| format!("agy usage's {name} resets at no time"))?,
                ),
            };
            if windows.iter().any(|window| window.name == name) {
                return Err(format!("agy usage gave {name} twice"));
            }
            // Rounded to a hundredth, so a fraction's binary tail reads as the percentage it is.
            let used = ((1.0 - left) * 10_000.0).round() / 100.0;
            windows.push(sources::window(
                name,
                used,
                minutes,
                resets.map(Value::from),
            )?);
        }
    }
    // A group agy left out would read as unused, so the answer is refused whole.
    if let Some(missing) = EXPECTED
        .iter()
        .find(|name| !windows.iter().any(|window| window.name == **name))
    {
        return Err(format!("agy usage gave no {missing}"));
    }
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owner's real answer, its descriptions cut.
    pub(super) const ANSWER: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t100%\t2026-12-27T04:58:56Z\n","command":{"name":"usage","data":{"description":"...","groups":[
        {"name":"Gemini Models","description":"...","buckets":[
            {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.75,"reset_time":"2026-12-27T04:58:56Z"},
            {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"2026-12-20T09:58:56Z"}]},
        {"name":"Claude and GPT models","description":"...","buckets":[
            {"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.1},
            {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0}]}]}}}"#;

    fn answer(edit: impl FnOnce(&mut Value)) -> Value {
        let mut value: Value = serde_json::from_str(ANSWER).unwrap();
        edit(&mut value);
        value
    }

    #[test]
    fn each_group_gives_a_weekly_and_a_five_hour_window_of_what_is_used() {
        let windows = windows_of(&answer(|_| {})).unwrap();
        let read: Vec<(&str, f64, u64)> = windows
            .iter()
            .map(|w| (w.name.as_str(), w.used_pct, w.window_minutes))
            .collect();
        assert_eq!(
            read,
            [
                ("gemini_weekly", 25.0, 10_080),
                ("gemini_five_hour", 0.0, 300),
                ("other_weekly", 90.0, 10_080),
                ("other_five_hour", 100.0, 300),
            ]
        );
        assert_eq!(windows[0].resets_at_s(), epoch_of("2026-12-27T04:58:56Z"));
        assert_eq!(windows[2].resets_at, None);
    }

    #[test]
    fn the_text_table_is_never_read() {
        let without_data = answer(|value| {
            value["command"]["data"] = Value::Null;
        });
        assert!(windows_of(&without_data).is_err());
    }

    #[test]
    fn a_missing_or_odd_answer_is_no_reading() {
        for (field, to) in [
            ("id", Value::Null),
            ("id", "Gemini Weekly".into()),
            ("window", "daily".into()),
            ("remaining_fraction", 1.5.into()),
            ("remaining_fraction", "1".into()),
            ("reset_time", "next week".into()),
        ] {
            let edited = answer(|value| {
                value["command"]["data"]["groups"][0]["buckets"][0][field] = to.clone();
            });
            assert!(windows_of(&edited).is_err(), "{field} {to}");
        }
        let edits: [fn(&mut Value); 8] = [
            |value| {
                value["status"] = "ERROR".into();
            },
            |value| {
                value.as_object_mut().unwrap().remove("status");
            },
            // The Claude and GPT group left out: its limits would read as unused.
            |value| {
                value["command"]["data"]["groups"]
                    .as_array_mut()
                    .unwrap()
                    .pop();
            },
            |value| {
                value["command"]["data"]["groups"][1]["buckets"]
                    .as_array_mut()
                    .unwrap()
                    .pop();
            },
            |value| {
                value["command"]["data"]["groups"] = serde_json::json!([]);
            },
            |value| {
                value["command"]["data"]["groups"][0]["buckets"] = serde_json::json!([]);
            },
            // Two weekly limits of one group.
            |value| {
                value["command"]["data"]["groups"][0]["buckets"][1]["window"] = "weekly".into();
            },
            |value| {
                value.as_object_mut().unwrap().remove("command");
            },
        ];
        for (index, edit) in edits.into_iter().enumerate() {
            assert!(windows_of(&answer(edit)).is_err(), "edit {index}");
        }
    }

    #[test]
    fn a_reason_names_no_text_of_agys() {
        let planted = "Planted /home/dev-a/secret";
        for field in ["id", "window"] {
            let edited = answer(|value| {
                value["command"]["data"]["groups"][0]["buckets"][0][field] = planted.into();
            });
            let why = windows_of(&edited).unwrap_err();
            assert!(!why.contains("Planted") && !why.contains('/'), "{why}");
        }
        let edited = answer(|value| {
            value["command"]["data"]["groups"][0]["buckets"][0]["window"] = "daily".into();
        });
        assert_eq!(
            windows_of(&edited).unwrap_err(),
            "agy usage gave a gemini limit of no length it names"
        );
    }

    #[test]
    fn a_new_group_keeps_its_own_name() {
        let windows = windows_of(&answer(|value| {
            value["command"]["data"]["groups"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"buckets": [
                    {"id": "flash2-weekly", "window": "weekly", "remaining_fraction": 0.5}
                ]}));
        }))
        .unwrap();
        assert_eq!(windows[4].name, "flash2_weekly");
    }
}

/// The fetch against a stand-in `agy`.
#[cfg(all(test, unix))]
mod command_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn agy_usage_is_run_and_its_quota_kept() {
        let dir = std::env::temp_dir().join(format!("harness-agy-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let agy = dir.join("agy");
        let answer = tests_answer();
        std::fs::write(
            &agy,
            format!(
                "#!/bin/sh\n[ \"$*\" = 'usage --json' ] || exit 64\ncat <<'EOF'\n{answer}\nEOF\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let reading = dir.join("usage/agy.json");
        let fetcher = Fetcher {
            program: agy.display().to_string(),
            env: vec![("PATH".to_owned(), "/usr/bin:/bin".to_owned())],
            reading: reading.clone(),
            accounts: None,
        };
        let later = Instant::now() + Duration::from_secs(20);
        assert_eq!(fetcher.run(later), Ok(Fetched::Written));
        let kept = std::fs::read_to_string(&reading).unwrap();
        assert!(!kept.contains("Gemini Models"), "{kept}");
        let read = sources::read(&sources::Source::AgyUsage(reading.clone())).unwrap();
        assert_eq!(read.windows.len(), 4);

        std::fs::write(
            &agy,
            "#!/bin/sh\necho 'Gemini Models\tWeekly Limit Remaining\t100%'\n",
        )
        .unwrap();
        let why = fetcher.run(later).unwrap_err();
        assert_eq!(why, "agy usage printed no JSON");
        assert_eq!(claude::last_failure(&reading).unwrap().reason, why);
        assert_eq!(std::fs::read_to_string(&reading).unwrap(), kept);
        std::fs::write(&agy, "#!/bin/sh\nexit 2\n").unwrap();
        assert_eq!(fetcher.run(later).unwrap_err(), "agy usage exited 2");
        let missing = Fetcher {
            program: dir.join("no-agy").display().to_string(),
            ..fetcher
        };
        assert_eq!(missing.run(later).unwrap_err(), "agy usage could not run");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn tests_answer() -> String {
        serde_json::from_str::<Value>(super::tests::ANSWER)
            .unwrap()
            .to_string()
    }
}
