//! `harness claim` and `harness merge-lock`: what a tick holds, proven by the holder's liveness.
//!
//! A claim (`<state>/locks/claim.<issue>`) gives one tick an issue, taken before the claim comment so
//! two ticks that start seconds apart cannot both claim one whose first comment has not reached
//! GitHub yet. The merge lock (`<state>/locks/merge.lock`) gives one tick the merge slot, so a ready
//! PR merges on top of the batch-mates that landed before it. Each is a record `issue pid since`,
//! written under a short lock on a guard file beside it, and held while its pid is alive: a dead
//! holder's record is taken over at once. The pid is the caller's tick ([`crate::ticks::tick_of`]),
//! never the caller itself, so a shell outside any tick takes neither.
//!
//! The guard is an exclusive lock on the open file (`File::lock`: `flock` on Unix, `LockFileEx` on
//! Windows), the lock util-linux's `flock` takes too, so a script holding it with `flock` and this
//! command wait for each other.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::dashboard::files;
use crate::process;
use crate::supervisor::iso_of;
use crate::ticks::{caller_tick, tick_state};

/// A record holds one short line.
const RECORD_LIMIT: u64 = 4096;
/// Past this, claims.log keeps only its newest [`CLAIMS_LOG_KEPT`] lines.
const CLAIMS_LOG_LIMIT: u64 = 1 << 20;
const CLAIMS_LOG_KEPT: usize = 2000;

#[derive(clap::Args)]
#[command(after_help = "\
acquire prints ACQUIRED, or BUSY <issue> <pid> <since> and exits 1 while a live tick holds it;
release prints RELEASED, or NOT-HOLDER when this tick does not hold it; status prints free,
HELD <issue> <pid> <since> or ORPHAN <issue> <pid> <since>. acquire and release exit 2 with an
ERROR line when the caller runs under no tick. With HARNESS_SUPERVISOR=1 each claim is also logged
in $HARNESS_STATE/claims.log.")]
pub struct ClaimArgs {
    #[command(subcommand)]
    command: ClaimCommand,
}

#[derive(clap::Subcommand)]
enum ClaimCommand {
    /// Claim the issue for the caller's tick.
    Acquire {
        #[arg(allow_hyphen_values = true)]
        issue: String,
    },
    /// Give the issue up, when the caller's tick holds it.
    Release {
        #[arg(allow_hyphen_values = true)]
        issue: String,
    },
    /// Say who holds the issue.
    Status {
        #[arg(allow_hyphen_values = true)]
        issue: String,
    },
}

#[derive(clap::Args)]
#[command(after_help = "\
acquire prints ACQUIRED, or BUSY <issue> <pid> <since> and exits 1 while a live tick holds it;
release prints RELEASED, or NOT-HOLDER when this tick does not hold it; status prints free,
HELD <issue> <pid> <since> or ORPHAN <issue> <pid> <since>. acquire and release exit 2 with an
ERROR line when the caller runs under no tick.")]
pub struct MergeLockArgs {
    #[command(subcommand)]
    command: MergeLockCommand,
}

#[derive(clap::Subcommand)]
enum MergeLockCommand {
    /// Take the merge slot for the caller's tick, landing the issue.
    Acquire {
        #[arg(allow_hyphen_values = true)]
        issue: String,
    },
    /// Give the merge slot up, when the caller's tick holds it.
    Release {
        #[arg(allow_hyphen_values = true)]
        issue: Option<String>,
    },
    /// Say who holds the merge slot.
    Status {
        /// Ignored: an issue given here names no other slot.
        #[arg(allow_hyphen_values = true, hide = true)]
        issue: Option<String>,
    },
}

/// What one of the two commands does.
enum Act {
    Acquire,
    Release,
    Status,
}

/// One kind of record and where it lives.
struct Hold {
    tool: &'static str,
    record: PathBuf,
    guard: PathBuf,
    /// Every new claim is appended here, for the supervisor's loop signal.
    log: Option<PathBuf>,
    /// Where a slot file may still record a holder that is dead: a claim's, not the merge lock's.
    slots: Option<PathBuf>,
}

pub fn claim(args: &ClaimArgs) -> ExitCode {
    let (act, issue) = match &args.command {
        ClaimCommand::Acquire { issue } => (Act::Acquire, issue),
        ClaimCommand::Release { issue } => (Act::Release, issue),
        ClaimCommand::Status { issue } => (Act::Status, issue),
    };
    if !is_number(issue) {
        eprintln!("usage: harness claim acquire|release|status <issue>");
        return ExitCode::from(2);
    }
    let Some(state) = state_of("claim") else {
        return ExitCode::from(2);
    };
    let locks = state.join("locks");
    let supervised = std::env::var("HARNESS_SUPERVISOR").is_ok_and(|value| value == "1");
    let hold = Hold {
        tool: "claim",
        record: locks.join(format!("claim.{issue}")),
        guard: locks.join("claim.guard"),
        log: supervised.then(|| state.join("claims.log")),
        slots: Some(locks.clone()),
    };
    run(&state, &hold, &act, issue)
}

pub fn merge_lock(args: &MergeLockArgs) -> ExitCode {
    let (act, issue) = match &args.command {
        MergeLockCommand::Acquire { issue } => (Act::Acquire, issue.as_str()),
        MergeLockCommand::Release { .. } => (Act::Release, ""),
        MergeLockCommand::Status { .. } => (Act::Status, ""),
    };
    // The issue is written into the lock beside the holder's pid, which is read back as its second
    // field: anything but a number could name another pid as the holder, such as 1, which never dies.
    if matches!(act, Act::Acquire) && !is_number(issue) {
        eprintln!("usage: harness merge-lock acquire <issue>, with <issue> a number");
        return ExitCode::from(2);
    }
    let Some(state) = state_of("merge-lock") else {
        return ExitCode::from(2);
    };
    let locks = state.join("locks");
    let hold = Hold {
        tool: "merge-lock",
        record: locks.join("merge.lock"),
        guard: locks.join("merge.guard"),
        log: None,
        slots: None,
    };
    run(&state, &hold, &act, issue)
}

fn state_of(tool: &str) -> Option<PathBuf> {
    let state = tick_state();
    if state.is_none() {
        eprintln!("harness {tool}: no harness home: set HARNESS_HOME");
    }
    state
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn run(state: &Path, hold: &Hold, act: &Act, issue: &str) -> ExitCode {
    let tick = match act {
        Act::Status => None,
        Act::Acquire | Act::Release => {
            let Some(pid) = caller_tick(state) else {
                eprintln!(
                    "ERROR: no tick (an ancestor a tick file records) above this shell; call harness {} from the tick's own shell",
                    hold.tool
                );
                return ExitCode::from(2);
            };
            Some(pid.to_string())
        }
    };
    // Without the guard two ticks could both take one record: no guard, no record.
    let _guard = match take_guard(&hold.guard) {
        Ok(guard) => guard,
        Err(message) => {
            eprintln!("ERROR: {message}");
            return ExitCode::from(2);
        }
    };
    let held = read_record(&hold.record);
    let holder = held.as_deref().map(holder_of);
    let result = match (act, tick) {
        (Act::Acquire, Some(tick)) => {
            if let (Some(text), Some(holder)) = (&held, holder)
                && holder != tick
                && holding(hold, holder)
            {
                println!("BUSY {text}");
                return ExitCode::from(1);
            }
            acquire(hold, issue, &tick, holder == Some(tick.as_str()))
        }
        (Act::Release, Some(tick)) => {
            if holder == Some(tick.as_str()) {
                std::fs::remove_file(&hold.record)
                    .map(|()| println!("RELEASED"))
                    .map_err(|error| format!("{}: {error}", hold.record.display()))
            } else {
                println!("NOT-HOLDER");
                Ok(())
            }
        }
        _ => {
            match (&held, holder) {
                (Some(text), Some(holder)) if holding(hold, holder) => println!("HELD {text}"),
                (Some(text), _) => println!("ORPHAN {text}"),
                (None, _) => println!("free"),
            }
            Ok(())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("ERROR: {message}");
            ExitCode::from(2)
        }
    }
}

/// Takes the record for `tick`. A tick taking again what it holds, as a retried attempt takes the
/// claim its runner handed it, is no new claim for the loop signal.
fn acquire(hold: &Hold, issue: &str, tick: &str, again: bool) -> Result<(), String> {
    let line = format!("{issue} {tick} {}\n", iso_of(now_s()));
    // Written beside it and renamed over it, so a symlink planted at its path is replaced, never
    // written through.
    files::write_replacing(&hold.record, &line)
        .map_err(|error| format!("{}: {error}", hold.record.display()))?;
    if let Some(log) = hold.log.as_ref().filter(|_| !again) {
        append_trimmed(log, &line).map_err(|error| format!("{}: {error}", log.display()))?;
    }
    println!("ACQUIRED");
    Ok(())
}

/// The guard, held while it lives. The directory is made first, as the record goes beside it.
fn take_guard(path: &Path) -> Result<File, String> {
    let fail = |error: std::io::Error| format!("could not lock {}: {error}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    // A FIFO planted in its place would hang the open, and every claim behind it.
    let file =
        crate::os::private_nonblocking(OpenOptions::new().create(true).write(true).truncate(false))
            .open(path)
            .map_err(fail)?;
    if !file.metadata().map_err(fail)?.is_file() {
        return Err(format!(
            "could not lock {}: not a regular file",
            path.display()
        ));
    }
    file.lock().map_err(fail)?;
    Ok(file)
}

/// The record's text without its trailing newlines, or `None` when it is missing, empty or no
/// regular file: a FIFO planted in its place must not hang every claim behind the guard.
fn read_record(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    crate::regular::open(path)
        .ok()?
        .take(RECORD_LIMIT)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&bytes)
            .trim_end_matches('\n')
            .to_owned(),
    )
}

/// A record's holder: its second field.
fn holder_of(text: &str) -> &str {
    text.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("")
}

/// Whether `holder` holds a record: alive, or, for a claim, the tick a slot file still records
/// while that slot's runner lives, as `slot<n>.runner` names it by pid, start time and boot. The
/// runner is then deciding whether to retry that tick, and hands it the claim if it does
/// (bin/tick.sh). A process left holding the slot's lock is no runner.
fn holding(hold: &Hold, holder: &str) -> bool {
    alive(holder)
        || hold
            .slots
            .as_deref()
            .is_some_and(|locks| slot_holds(locks, holder))
}

fn slot_holds(locks: &Path, holder: &str) -> bool {
    let (Ok(entries), Some(boot)) = (std::fs::read_dir(locks), process::boot()) else {
        return false;
    };
    // `pid start boot`, the first line of a file of this user's that names this boot.
    let fields = |path: &Path| {
        let owned = std::fs::symlink_metadata(path)
            .is_ok_and(|meta| meta.is_file() && crate::os::owned_by_me(path, &meta));
        let line = read_record(path).filter(|_| owned)?;
        let mut words = line.lines().next()?.split_whitespace();
        let (pid, start, file_boot) = (words.next()?, words.next()?, words.next()?);
        (file_boot == boot).then(|| (pid.to_owned(), start.to_owned()))
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(slot) = name
            .to_str()
            .and_then(|name| name.strip_prefix("slot")?.strip_suffix(".tick"))
            .filter(|slot| !slot.is_empty() && slot.bytes().all(|byte| byte.is_ascii_digit()))
        else {
            return false;
        };
        fields(&entry.path()).is_some_and(|(tick, _)| tick == holder)
            && fields(&locks.join(format!("slot{slot}.runner"))).is_some_and(|(pid, start)| {
                pid.parse::<u32>()
                    .ok()
                    .filter(|pid| *pid > 1)
                    .and_then(process::identity)
                    .is_some_and(|identity| identity.start.to_string() == start)
            })
    })
}

fn alive(holder: &str) -> bool {
    is_number(holder)
        && holder
            .parse::<u32>()
            .is_ok_and(|pid| pid > 0 && process::alive(pid))
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Appends `line` to `path`, and past [`CLAIMS_LOG_LIMIT`] keeps only its newest lines.
fn append_trimmed(path: &Path, line: &str) -> std::io::Result<()> {
    files::append(path, line)?;
    if std::fs::symlink_metadata(path)?.len() <= CLAIMS_LOG_LIMIT {
        return Ok(());
    }
    let text = files::read_text(path)?;
    let lines: Vec<&str> = text.lines().collect();
    let kept = lines[lines.len().saturating_sub(CLAIMS_LOG_KEPT)..].join("\n") + "\n";
    files::write_replacing(path, &kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_issue_is_digits_only() {
        for good in ["7", "007", "12345678901234567890"] {
            assert!(is_number(good), "{good}");
        }
        for bad in ["", "7 1", "7\n1 1", "-1", "7x", "+7"] {
            assert!(!is_number(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_holder_is_the_second_field() {
        assert_eq!(holder_of("8 4242 2026-09-28T00:00:00Z"), "4242");
        assert_eq!(holder_of("8"), "");
        assert!(!alive(""));
        assert!(!alive("0"));
        assert!(!alive("-1"));
        assert!(alive(&std::process::id().to_string()));
    }

    #[test]
    fn the_guard_excludes_a_second_holder_until_dropped() {
        let dir = std::env::temp_dir().join(format!("claim-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("locks/claim.guard");
        let held = take_guard(&path).unwrap();
        let other = File::options().write(true).open(&path).unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(held);
        // A child another test thread forked and has not yet exec'd holds a copy of the guard's
        // descriptor for that moment, and flock counts it as held.
        let freed = (0..200).any(|_| {
            other.try_lock().is_ok() || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            }
        });
        assert!(freed, "the guard is free once its holder drops it");
        drop(other);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn claims_log_keeps_its_newest_lines_past_its_limit() {
        let dir = std::env::temp_dir().join(format!("claims-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("claims.log");
        let line = format!("{} 4242 2026-09-28T00:00:00Z\n", "9".repeat(500));
        std::fs::write(&log, line.repeat(2100)).unwrap();
        append_trimmed(&log, "7 1 2026-09-29T00:00:00Z\n").unwrap();
        let text = std::fs::read_to_string(&log).unwrap();
        assert_eq!(text.lines().count(), CLAIMS_LOG_KEPT);
        assert!(text.ends_with("7 1 2026-09-29T00:00:00Z\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
