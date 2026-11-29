//! What a host offers the harness: its OS family, its CPU architecture, and each tool or kernel
//! interface the harness's scripts rely on. `harness platform` prints this host's record, and
//! fleetd reports its device's in [`DeviceInfo`](crate::DeviceInfo).
//!
//! Behaviour branches on a capability, never on the family: a minimal Linux container can lack
//! `lslocks`, and a Mac with GNU coreutils installed has a GNU `timeout`. The family is for people.

use std::fmt;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::str::FromStr;
#[cfg(unix)]
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::valid::Arch;

/// One host's record, found by [`Platform::detect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Platform {
    pub family: Family,
    /// The CPU architecture the binary was built for (`std::env::consts::ARCH`).
    pub arch: Arch,
    pub capabilities: Capabilities,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Linux,
    Macos,
    Freebsd,
    Windows,
    /// Any other, and on decoding any family this version does not name, so a later fleetd's
    /// new family still reads.
    #[serde(other)]
    Other,
}

impl Family {
    /// The family of a `std::env::consts::OS` value.
    pub fn of(os: &str) -> Self {
        match os {
            "linux" => Self::Linux,
            "macos" => Self::Macos,
            "freebsd" => Self::Freebsd,
            "windows" => Self::Windows,
            _ => Self::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Macos => "macos",
            Self::Freebsd => "freebsd",
            Self::Windows => "windows",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the harness's scripts use, each found on the `PATH` in force or in the kernel's
/// interfaces. All are false on a host that runs no POSIX shell tools, Windows among them.
///
/// Unlike every other wire type it ignores fields it does not know: a later fleetd may report a
/// capability this version cannot require anyway, and a hub need not refuse the whole record,
/// nor a fleet raise its revision, for one. A capability this version knows must be present.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// Linux's `/proc`: `/proc/<pid>/stat`, whose start time is a tick's identity, and
    /// `/proc/sys/kernel/random/boot_id`.
    pub procfs: bool,
    pub flock: bool,
    /// util-linux's `lslocks`, which reads `/proc/locks`.
    pub lslocks: bool,
    pub setsid: bool,
    /// A `stat` that takes GNU's `-c FORMAT`.
    pub gnu_stat: bool,
    /// A `date` that takes GNU's `-d @SECONDS`.
    pub gnu_date: bool,
    /// The command that runs another under a time limit, `timeout` or, as GNU coreutils installs
    /// it beside a system's own tools, `gtimeout`; `None` when neither is on the `PATH`.
    pub timeout: Option<TimeoutCommand>,
    pub pgrep: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeoutCommand {
    Timeout,
    Gtimeout,
}

impl TimeoutCommand {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Gtimeout => "gtimeout",
        }
    }
}

/// One capability, by the name `harness platform` and `fleet dispatch --require` use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    Procfs,
    Flock,
    Lslocks,
    Setsid,
    GnuStat,
    GnuDate,
    Timeout,
    Pgrep,
}

impl Capability {
    pub const ALL: [Self; 8] = [
        Self::Procfs,
        Self::Flock,
        Self::Lslocks,
        Self::Setsid,
        Self::GnuStat,
        Self::GnuDate,
        Self::Timeout,
        Self::Pgrep,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Procfs => "procfs",
            Self::Flock => "flock",
            Self::Lslocks => "lslocks",
            Self::Setsid => "setsid",
            Self::GnuStat => "gnu_stat",
            Self::GnuDate => "gnu_date",
            Self::Timeout => "timeout",
            Self::Pgrep => "pgrep",
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Capability {
    type Err = UnknownCapability;

    fn from_str(s: &str) -> Result<Self, UnknownCapability> {
        Self::ALL
            .into_iter()
            .find(|c| c.as_str() == s)
            .ok_or(UnknownCapability)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "a capability is one of procfs, flock, lslocks, setsid, gnu_stat, gnu_date, timeout, pgrep"
)]
pub struct UnknownCapability;

impl Capabilities {
    pub fn has(&self, capability: Capability) -> bool {
        match capability {
            Capability::Procfs => self.procfs,
            Capability::Flock => self.flock,
            Capability::Lslocks => self.lslocks,
            Capability::Setsid => self.setsid,
            Capability::GnuStat => self.gnu_stat,
            Capability::GnuDate => self.gnu_date,
            Capability::Timeout => self.timeout.is_some(),
            Capability::Pgrep => self.pgrep,
        }
    }

    /// Those of `wanted` this host lacks, in the order given.
    pub fn lacking(&self, wanted: &[Capability]) -> Vec<Capability> {
        wanted.iter().copied().filter(|c| !self.has(*c)).collect()
    }

    /// Finds each capability on `path` (a `PATH` value) and under `proc_root` (`/proc`). The
    /// GNU forms are told by running the `stat` and `date` found with GNU's syntax. Only the
    /// absolute entries of `path` count: an empty or relative one names wherever this runs.
    #[cfg(unix)]
    pub fn detect_in(path: &std::ffi::OsStr, proc_root: &Path) -> Self {
        Self::detect_within(path, proc_root, PROBE_LIMIT)
    }

    #[cfg(unix)]
    fn detect_within(path: &std::ffi::OsStr, proc_root: &Path, limit: Duration) -> Self {
        let dirs: Vec<PathBuf> = std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .collect();
        let probe_path = std::env::join_paths(&dirs).unwrap_or_default();
        let prints = |program: &Path, args: &[&str]| prints(program, args, &probe_path, limit);
        let find = |name: &str| {
            dirs.iter()
                .map(|dir| dir.join(name))
                .find(|candidate| is_executable(candidate))
        };
        let timeout = if find("timeout").is_some() {
            Some(TimeoutCommand::Timeout)
        } else if find("gtimeout").is_some() {
            Some(TimeoutCommand::Gtimeout)
        } else {
            None
        };
        Self {
            procfs: proc_root.join("self/stat").is_file()
                && proc_root.join("sys/kernel/random/boot_id").is_file(),
            flock: find("flock").is_some(),
            lslocks: find("lslocks").is_some(),
            setsid: find("setsid").is_some(),
            // `/` has a modification time on every host, so only the syntax can fail.
            gnu_stat: find("stat").is_some_and(|stat| {
                prints(&stat, &["-L", "-c", "%Y", "/"])
                    .is_some_and(|out| out.parse::<u64>().is_ok())
            }),
            // BSD's date once took `-d` to set the kernel's DST flag, so `--version` comes first:
            // only GNU's and its rewrites answer it.
            gnu_date: find("date").is_some_and(|date| {
                prints(&date, &["--version"]).is_some()
                    && prints(&date, &["-u", "-d", "@0", "+%s"]).as_deref() == Some("0")
            }),
            timeout,
            pgrep: find("pgrep").is_some(),
        }
    }

    /// The harness's scripts are POSIX shell, which a Windows host runs only under WSL, where
    /// the Linux record applies.
    #[cfg(not(unix))]
    pub fn detect_in(_path: &std::ffi::OsStr, _proc_root: &Path) -> Self {
        Self::default()
    }
}

impl Platform {
    /// This host's record: the family and architecture this binary was built for, and the
    /// capabilities found on the current `PATH` and under `/proc`. Each call looks again.
    pub fn detect() -> Self {
        let path = std::env::var_os("PATH").unwrap_or_default();
        Self {
            family: Family::of(std::env::consts::OS),
            arch: std::env::consts::ARCH
                .parse()
                .expect("Rust names every target arch in lowercase letters, digits and _"),
            capabilities: Capabilities::detect_in(&path, Path::new("/proc")),
        }
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// How long one probe may run: a tool found on the `PATH` is not trusted to answer. It is
/// generous because macOS scans an executable on its first run, which can take seconds, and a
/// GNU `stat` that answered late would read as BSD's.
#[cfg(unix)]
const PROBE_LIMIT: Duration = Duration::from_secs(10);

/// What `program args` prints on stdout, trimmed, when it exits 0 within `limit`. It runs with
/// only `path` and the C locale in its environment, so no credential of the caller's reaches a
/// tool that merely sits on the `PATH`, and its first 4 KiB are read. It runs in a process group
/// of its own, which is killed once it exits or its time is up, so nothing it started outlives it.
#[cfg(unix)]
fn prints(
    program: &Path,
    args: &[&str],
    path: &std::ffi::OsStr,
    limit: Duration,
) -> Option<String> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use rustix::process::{Pid, Signal, kill_process_group};

    let deadline = Instant::now() + limit;
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", path)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    // Read on a thread of its own: a process the probe left holding its stdout would otherwise
    // block the read until that process ends.
    let stdout = child.stdout.take()?;
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.take(4096).read_to_end(&mut out);
        let _ = sent.send(out);
    });
    let status = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // The group keeps the probe's pid as its id while any member lives, so no other process
    // can hold it.
    let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
    if status.is_none() {
        let _ = child.wait();
    }
    // With the group gone nothing holds the pipe, so the read ends at once.
    let out = received.recv_timeout(Duration::from_secs(1)).ok()?;
    status?
        .success()
        .then(|| String::from_utf8_lossy(&out).trim().to_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("platform-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes an executable script through a child process: a file this process held open for
    /// writing would be inherited by any test thread's fork until its exec, and running the
    /// script meanwhile fails with ETXTBSY.
    fn script(dir: &Path, name: &str, body: &str) {
        use std::io::Write as _;
        let path = dir.join(name);
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
            .unwrap();
        assert!(
            child.wait().unwrap().success(),
            "writing {}",
            path.display()
        );
    }

    #[test]
    fn finds_each_tool_on_the_path_and_procfs_under_its_root() {
        let dir = scratch("found");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for tool in ["flock", "lslocks", "setsid", "pgrep", "timeout"] {
            script(&bin, tool, "exit 0");
        }
        script(&bin, "stat", "echo 1700000000");
        script(
            &bin,
            "date",
            r#"[ "$1" = --version ] && { echo "date (GNU coreutils) 9.4"; exit 0; }; echo 0"#,
        );
        let proc_root = dir.join("proc");
        std::fs::create_dir_all(proc_root.join("self")).unwrap();
        std::fs::create_dir_all(proc_root.join("sys/kernel/random")).unwrap();
        std::fs::write(proc_root.join("self/stat"), "1 (init) S 0").unwrap();
        std::fs::write(proc_root.join("sys/kernel/random/boot_id"), "b00t\n").unwrap();

        let found = Capabilities::detect_in(bin.as_os_str(), &proc_root);
        assert!(
            Capability::ALL.into_iter().all(|c| found.has(c)),
            "{found:?}"
        );
        assert_eq!(found.timeout, Some(TimeoutCommand::Timeout));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_host_without_the_tools_has_none_of_them() {
        let dir = scratch("bare");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // BSD's stat and date refuse GNU's syntax; a tool that is not executable is not there.
        script(&bin, "stat", "exit 1");
        script(&bin, "date", "exit 1");
        std::fs::write(bin.join("flock"), "").unwrap();
        script(&bin, "gtimeout", "exit 0");

        let found = Capabilities::detect_in(bin.as_os_str(), &dir.join("no-proc"));
        assert_eq!(
            found.lacking(&Capability::ALL),
            [
                Capability::Procfs,
                Capability::Flock,
                Capability::Lslocks,
                Capability::Setsid,
                Capability::GnuStat,
                Capability::GnuDate,
                Capability::Pgrep,
            ]
        );
        assert_eq!(found.timeout, Some(TimeoutCommand::Gtimeout));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_probe_gets_no_environment_but_path_and_the_c_locale() {
        let dir = scratch("probe-env");
        let seen = dir.join("seen");
        script(
            &dir,
            "stat",
            &format!("/usr/bin/env > \"{}\"; echo 1700000000", seen.display()),
        );
        assert!(Capabilities::detect_in(dir.as_os_str(), &dir).gnu_stat);
        let env = std::fs::read_to_string(&seen).unwrap();
        assert!(env.lines().any(|l| l == "LC_ALL=C"), "{env}");
        assert!(
            env.lines().any(|l| l == format!("PATH={}", dir.display())),
            "{env}"
        );
        assert!(!env.lines().any(|l| l.starts_with("HOME=")), "{env}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_probe_that_hangs_ends_at_its_limit_with_all_it_started() {
        let dir = scratch("probe-hang");
        let left = dir.join("left");
        // It answers --version, then hangs, leaving a process that holds its stdout.
        script(
            &dir,
            "date",
            &format!(
                r#"[ "$1" = --version ] && exit 0; /bin/sleep 30 & echo $! > "{}"; /bin/sleep 30"#,
                left.display()
            ),
        );
        // Run once first, so a first-run scan of the new script (macOS) is not what is timed.
        Command::new(dir.join("date"))
            .arg("--version")
            .status()
            .unwrap();
        let started = std::time::Instant::now();
        let found = Capabilities::detect_within(dir.as_os_str(), &dir, Duration::from_secs(1));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(!found.gnu_date);
        let pid = std::fs::read_to_string(&left).unwrap();
        let alive = Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .status()
            .unwrap();
        assert!(
            !alive.success(),
            "the process it left, {}, outlived it",
            pid.trim()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_and_relative_path_entries_are_passed_over() {
        let dir = scratch("relative");
        script(&dir, "flock", "exit 0");
        // The same directory, named relative to where the test runs.
        let cwd = std::env::current_dir().unwrap();
        let up = "../".repeat(cwd.components().count() - 1);
        let relative = format!("{up}{}", dir.strip_prefix("/").unwrap().display());
        assert!(Path::new(&relative).join("flock").is_file());
        let found = Capabilities::detect_in(format!(":{relative}:").as_ref(), &dir);
        assert!(!found.flock);
        assert!(Capabilities::detect_in(dir.as_os_str(), &dir).flock);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_date_that_does_not_answer_version_is_never_given_d() {
        let dir = scratch("bsd-date");
        let seen = dir.join("seen");
        script(
            &dir,
            "date",
            &format!(
                r#"echo "$*" >> "{}"; [ "$1" = --version ] && exit 1; echo 0"#,
                seen.display()
            ),
        );
        let found = Capabilities::detect_in(dir.as_os_str(), &dir);
        assert!(!found.gnu_date);
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), "--version\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod names {
    use super::*;

    #[test]
    fn families_and_capabilities_round_trip_their_names() {
        for os in ["linux", "macos", "freebsd", "windows"] {
            assert_eq!(Family::of(os).as_str(), os);
        }
        assert_eq!(Family::of("netbsd"), Family::Other);
        for c in Capability::ALL {
            assert_eq!(c.as_str().parse::<Capability>(), Ok(c));
        }
        assert_eq!("bash".parse::<Capability>(), Err(UnknownCapability));
    }

    #[test]
    fn a_windows_record_lacks_every_capability() {
        let windows = Capabilities::default();
        assert_eq!(windows.lacking(&Capability::ALL), Capability::ALL);
    }
}
