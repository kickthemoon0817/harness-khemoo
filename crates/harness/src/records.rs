//! The records this host's ticks leave of their leases and jobs, one JSON line each in
//! `$HARNESS_STATE/records/<UTC date>.jsonl`, and the daily summaries read from them: busy time
//! per resource and per issue, job wait and run time per runner, and quiet waits.
//!
//! A line is appended with one write to a file opened for appending, so ticks writing at once
//! never interleave. [`KEEP_DAYS`] files are kept and each is capped at [`MAX_DAY_FILE`], so the
//! records stay bounded.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How many days of records are kept.
pub const KEEP_DAYS: u64 = 14;
/// Far above a day of a busy host's leases and jobs.
const MAX_DAY_FILE: u64 = 8 << 20;
const DAY: u64 = 86_400;

/// What a record is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Of {
    /// A lease `harness lease run` held: `wait_s` for its slot, `busy_s` while its command ran.
    Lease,
    /// A job, once it ended: `wait_s` in its device's queue, `busy_s` while it ran.
    Job,
    /// An acquire that got no slot: `wait_s` it waited.
    Unserved,
}

/// One record. Every string in it is one fleet validated, a device's included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Unix seconds, when it ended.
    pub at: u64,
    pub of: Of,
    pub kind: String,
    pub device: Option<String>,
    pub resource: Option<String>,
    pub runner: Option<String>,
    pub project: String,
    pub issue: Option<u64>,
    pub wait_s: u64,
    pub busy_s: u64,
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn dir(state: &Path) -> PathBuf {
    state.join("records")
}

/// `2026-11-29`, the UTC date of Unix second `at`.
pub fn date(at: u64) -> String {
    let days = i64::try_from(at / DAY).unwrap_or(0);
    let date = time::Date::from_julian_day(2_440_588 + i32::try_from(days).unwrap_or(0))
        .unwrap_or(time::Date::MIN);
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

/// Appends `record` to its day's file, and forgets the days past [`KEEP_DAYS`]. Best effort: a
/// record that cannot be written is reported and lost, never a reason to fail the tick.
pub fn append(state: &Path, record: &Record) {
    if let Err(e) = try_append(state, record) {
        eprintln!("harness: could not keep a record: {e}");
    }
}

fn try_append(state: &Path, record: &Record) -> std::io::Result<()> {
    let dir = dir(state);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let mut line = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    line.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
        .open(dir.join(format!("{}.jsonl", date(record.at))))?;
    if file.metadata()?.len() < MAX_DAY_FILE {
        file.write_all(&line)?;
    }
    let oldest = date(now().saturating_sub((KEEP_DAYS - 1) * DAY));
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let name = entry.file_name();
        let Some(day) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")) else {
            continue;
        };
        if day.len() == 10 && day < oldest.as_str() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// The records of the last `days` days up to `now`, oldest day first. A line that does not
/// read is skipped.
pub fn read(state: &Path, now: u64, days: u64) -> Vec<(String, Vec<Record>)> {
    (0..days.min(KEEP_DAYS))
        .rev()
        .map(|back| date(now.saturating_sub(back * DAY)))
        .map(|day| {
            let path = dir(state).join(format!("{day}.jsonl"));
            let mut text = String::new();
            if let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
                .open(path)
            {
                let _ = file.take(MAX_DAY_FILE).read_to_string(&mut text);
            }
            let records = text
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            (day, records)
        })
        .collect()
}

/// Whether any records are kept, so a host that never leased shows no Records panel.
pub fn any(state: &Path) -> bool {
    std::fs::read_dir(dir(state)).is_ok_and(|mut d| d.next().is_some())
}

/// One day's summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Day {
    pub date: String,
    /// Busy seconds per `device/resource`.
    pub resources: BTreeMap<String, u64>,
    /// Busy seconds per `project#issue`, or the project alone for a tick with no claim.
    pub issues: BTreeMap<String, u64>,
    pub runners: BTreeMap<String, RunnerDay>,
    pub quiet: QuietDay,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RunnerDay {
    pub jobs: u64,
    pub wait_s: u64,
    pub run_s: u64,
}

/// The quiet leases asked for: how many, how long they waited in all, and how many got none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct QuietDay {
    pub asked: u64,
    pub wait_s: u64,
    pub unserved: u64,
}

pub fn summarize(date: String, records: &[Record]) -> Day {
    let mut day = Day {
        date,
        ..Day::default()
    };
    for r in records {
        if r.of != Of::Unserved {
            if let (Some(d), Some(res)) = (&r.device, &r.resource) {
                let t = day.resources.entry(format!("{d}/{res}")).or_default();
                *t = t.saturating_add(r.busy_s);
            }
            let issue = r
                .issue
                .map_or_else(|| r.project.clone(), |n| format!("{}#{n}", r.project));
            let t = day.issues.entry(issue).or_default();
            *t = t.saturating_add(r.busy_s);
        }
        if r.of == Of::Job
            && let Some(runner) = &r.runner
        {
            let e = day.runners.entry(runner.clone()).or_default();
            e.jobs = e.jobs.saturating_add(1);
            e.wait_s = e.wait_s.saturating_add(r.wait_s);
            e.run_s = e.run_s.saturating_add(r.busy_s);
        }
        if r.kind == "quiet" && r.of != Of::Job {
            day.quiet.asked = day.quiet.asked.saturating_add(1);
            day.quiet.wait_s = day.quiet.wait_s.saturating_add(r.wait_s);
            if r.of == Of::Unserved {
                day.quiet.unserved = day.quiet.unserved.saturating_add(1);
            }
        }
    }
    day
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(at: u64, of: Of, kind: &str, issue: Option<u64>, wait: u64, busy: u64) -> Record {
        Record {
            at,
            of,
            kind: kind.into(),
            device: (of != Of::Unserved).then(|| "dev-a".into()),
            resource: (of != Of::Unserved).then(|| format!("{kind}0")),
            runner: (of == Of::Job).then(|| "arm".into()),
            project: "proj".into(),
            issue,
            wait_s: wait,
            busy_s: busy,
        }
    }

    #[test]
    fn dates_are_utc() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_764_374_400), "2025-11-29");
        assert_eq!(date(1_764_374_399), "2025-11-28");
    }

    #[test]
    fn records_append_by_day_read_back_and_old_days_are_forgotten() {
        let state = std::env::temp_dir().join(format!("harness-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let now = super::now();
        let old = now - KEEP_DAYS * DAY;
        append(&state, &record(old, Of::Lease, "gpu", Some(1), 1, 1));
        append(&state, &record(now - DAY, Of::Lease, "gpu", Some(1), 2, 30));
        append(&state, &record(now, Of::Job, "gpu", Some(2), 5, 60));
        append(&state, &record(now, Of::Lease, "gpu", Some(1), 0, 40));
        assert!(!dir(&state).join(format!("{}.jsonl", date(old))).exists());
        // A record dated far ahead forgets nothing: the days kept count from this host's clock.
        append(
            &state,
            &record(now + 400 * DAY, Of::Lease, "gpu", None, 0, 0),
        );
        assert!(
            dir(&state)
                .join(format!("{}.jsonl", date(now - DAY)))
                .exists()
        );
        let days = read(&state, now, 2);
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].1.len(), 1);
        assert_eq!(days[1].1.len(), 2);
        let today = summarize(days[1].0.clone(), &days[1].1);
        assert_eq!(today.resources["dev-a/gpu0"], 100);
        assert_eq!(today.issues["proj#2"], 60);
        assert_eq!(today.issues["proj#1"], 40);
        assert_eq!(
            today.runners["arm"],
            RunnerDay {
                jobs: 1,
                wait_s: 5,
                run_s: 60
            }
        );
        assert!(any(&state));
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn summaries_saturate_rather_than_overflow() {
        let day = summarize(
            "d".into(),
            &[
                record(0, Of::Job, "gpu", Some(1), u64::MAX, u64::MAX),
                record(0, Of::Job, "gpu", Some(1), u64::MAX, u64::MAX),
            ],
        );
        assert_eq!(day.issues["proj#1"], u64::MAX);
        assert_eq!(day.runners["arm"].run_s, u64::MAX);
    }

    #[test]
    fn quiet_waits_count_the_served_and_the_unserved() {
        let day = summarize(
            "d".into(),
            &[
                record(0, Of::Lease, "quiet", None, 30, 100),
                record(0, Of::Unserved, "quiet", None, 600, 0),
                record(0, Of::Unserved, "build", None, 9, 0),
            ],
        );
        assert_eq!(
            day.quiet,
            QuietDay {
                asked: 2,
                wait_s: 630,
                unserved: 1
            }
        );
        assert_eq!(day.issues["proj"], 100);
    }
}
