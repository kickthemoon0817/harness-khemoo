//! The owner's own sessions on an account, which `khemoo accounts open` and `khemoo accounts run`
//! record so the account reads busy while they last: `<state>/sessions/<key>.<pid>`, one line
//! `pid start boot key kind`. As a tick's slot file ([`crate::ticks`]), a marker is live while its
//! pid has the start time and boot it records, so one that an exec or a crash left behind is passed
//! over once its process is gone, and swept by the next marker written. They hold no slot and
//! count toward no seat: only the accounts' states read them.

use std::path::{Path, PathBuf};

use crate::dashboard::files;
use crate::process;

/// A marker holds one short line.
const MARKER_LIMIT: u64 = 1 << 10;
/// How many markers are read.
const MARKERS_LIMIT: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An interactive session, `khemoo accounts open`.
    Session,
    /// One task handed over, `khemoo accounts run`.
    Run,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Run => "run",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "session" => Some(Self::Session),
            "run" => Some(Self::Run),
            _ => None,
        }
    }
}

/// A marker this process wrote, removed when it drops. An exec replaces the process before any
/// drop, and leaves the marker naming the program it became, which keeps this pid and start time.
#[derive(Debug)]
pub struct Marker {
    path: PathBuf,
}

impl Drop for Marker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn dir(state: &Path) -> PathBuf {
    state.join("sessions")
}

/// Records this process as `kind` on the account `key` (`agent@name`, or a bare agent for agy's
/// one sign-in, as its ticks name it). A state folder that does not exist is not made.
pub fn record(state: &Path, key: &str, kind: Kind) -> Result<Marker, String> {
    if !state.is_dir() {
        return Err(format!("{} is no folder", state.display()));
    }
    let dir = dir(state);
    files::prepare_private_dir(&dir)?;
    sweep(&dir);
    let pid = std::process::id();
    let identity = process::identity(pid).ok_or("this process's start time cannot be read")?;
    let path = dir.join(format!("{key}.{pid}"));
    // Written beside it and renamed into place, so another process's sweep never reads it half
    // written, takes it for dead and removes it.
    files::write_replacing(
        &path,
        &format!(
            "{pid} {} {} {key} {}\n",
            identity.start,
            identity.boot,
            kind.as_str()
        ),
    )
    .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(Marker { path })
}

/// The live markers of `state`, each as the account key and kind it records.
pub fn live(state: &Path) -> Vec<(String, Kind)> {
    read(&dir(state))
        .into_iter()
        .filter_map(|(_, marker)| marker)
        .collect()
}

/// The ending of a marker still being written.
const WRITING: &str = ".new";
/// How long a marker being written may take before a sweep takes it for one a crash left.
const WRITING_FOR: std::time::Duration = std::time::Duration::from_secs(60);

/// Every marker file of `dir` with what it records while it is live. One still being written is
/// left out, unless it has been so for [`WRITING_FOR`], when it reads as dead.
fn read(dir: &Path) -> Vec<(PathBuf, Option<(String, Kind)>)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let boot = process::boot();
    entries
        .take(MARKERS_LIMIT)
        .flatten()
        .filter(|entry| {
            !entry.file_name().to_string_lossy().ends_with(WRITING)
                || entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|at| at.elapsed().ok())
                    .is_some_and(|age| age >= WRITING_FOR)
        })
        .map(|entry| {
            let path = entry.path();
            let marker = files::read_owned_text(&path, MARKER_LIMIT)
                .ok()
                .and_then(|text| parse(&text))
                .filter(|(pid, start, at, _, _)| {
                    boot.as_deref() == Some(at.as_str()) && process::start_of(*pid) == Some(*start)
                })
                .map(|(_, _, _, key, kind)| (key, kind));
            (path, marker)
        })
        .collect()
}

/// Removes the markers whose process is gone, so they do not pile up.
fn sweep(dir: &Path) {
    for (path, marker) in read(dir) {
        if marker.is_none() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn parse(text: &str) -> Option<(u32, u64, String, String, Kind)> {
    let mut fields = text.split_whitespace();
    let pid = fields.next()?.parse().ok().filter(|pid| *pid > 1)?;
    let start = fields.next()?.parse().ok()?;
    let boot = fields.next()?.to_owned();
    let key = fields.next()?.to_owned();
    let kind = Kind::parse(fields.next()?)?;
    fields
        .next()
        .is_none()
        .then_some((pid, start, boot, key, kind))
}

// Markers of this test's own process and of one that has ended: they run on every OS.
#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sessions-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_marker_is_live_while_its_process_runs_and_gone_once_dropped() {
        let state = scratch("live");
        let marker = record(&state, "claude@work", Kind::Session).unwrap();
        let run = record(&state, "agy", Kind::Run).unwrap();
        let mut found = live(&state);
        found.sort_by_key(|(key, _)| key.clone());
        assert_eq!(
            found,
            [
                ("agy".to_owned(), Kind::Run),
                ("claude@work".to_owned(), Kind::Session)
            ]
        );
        drop(marker);
        drop(run);
        assert!(live(&state).is_empty());
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn a_marker_whose_process_is_gone_is_passed_over_and_swept() {
        let state = scratch("gone");
        let dir = dir(&state);
        files::prepare_private_dir(&dir).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let identity = process::identity(pid);
        child.wait().unwrap();
        let start = identity.map_or(1, |identity| identity.start);
        let boot = process::boot().unwrap();
        let ended = dir.join(format!("codex@home.{pid}"));
        files::write_private(&ended, &format!("{pid} {start} {boot} codex@home run\n")).unwrap();
        let foreign = dir.join("odd");
        files::write_private(&foreign, "not a marker\n").unwrap();
        assert!(live(&state).is_empty());
        let marker = record(&state, "claude@work", Kind::Run).unwrap();
        assert!(
            !ended.exists() && !foreign.exists(),
            "swept by the next one"
        );
        assert_eq!(live(&state), [("claude@work".to_owned(), Kind::Run)]);
        drop(marker);
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn a_marker_being_written_is_neither_read_nor_swept() {
        let state = scratch("writing");
        let dir = dir(&state);
        files::prepare_private_dir(&dir).unwrap();
        let writing = dir.join("claude@work.12345.new");
        files::write_private(&writing, "").unwrap();
        let marker = record(&state, "codex@home", Kind::Run).unwrap();
        assert!(
            writing.exists(),
            "a sweep leaves a marker another process is writing"
        );
        assert_eq!(live(&state), [("codex@home".to_owned(), Kind::Run)]);
        drop(marker);
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn a_missing_state_folder_is_not_made() {
        let state = std::env::temp_dir().join(format!("sessions-none-{}", std::process::id()));
        assert!(record(&state, "claude@work", Kind::Session).is_err());
        assert!(!state.exists());
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;
    use std::io::Read as _;

    /// A marker is never written in place: one already there, open in a reader, keeps what it held
    /// while the new one is renamed over its name, so no reader sees one half written.
    #[test]
    fn a_marker_is_replaced_by_a_rename_never_rewritten_in_place() {
        let state = std::env::temp_dir().join(format!("sessions-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        std::fs::create_dir_all(&state).unwrap();
        let first = record(&state, "claude@work", Kind::Session).unwrap();
        let path = first.path.clone();
        let mut reader = std::fs::File::open(&path).unwrap();
        let second = record(&state, "claude@work", Kind::Run).unwrap();
        let mut seen = String::new();
        reader.read_to_string(&mut seen).unwrap();
        assert!(seen.ends_with(" claude@work session\n"), "{seen:?}");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .ends_with(" claude@work run\n")
        );
        std::mem::forget(first);
        drop(second);
        std::fs::remove_dir_all(&state).unwrap();
    }
}
