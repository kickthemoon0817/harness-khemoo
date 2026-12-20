//! A process's identity, parent and liveness, the same on every OS. A tick is the process a slot
//! file records by pid, start time and boot; it stays that tick while the pid has that start time,
//! which a reused pid does not share.
//!
//! On Linux each comes from `/proc`: the start time is field 22 of `/proc/<pid>/stat`, in clock
//! ticks since boot, which stays readable for an agent CLI that marks itself non-dumpable, and the
//! boot is `/proc/sys/kernel/random/boot_id`, the fields a shell reading `/proc` writes too, so a
//! slot file of either names the same tick. Elsewhere the start time is the
//! process's own creation time in seconds since the Unix epoch, as the kernel keeps it: such a time
//! never repeats across boots, so the boot field names the clock instead ([`EPOCH`]), and a record
//! from a `/proc` host never matches one here.
//!
//! `harness identity` prints a process's for the runner's slot files.

use std::process::ExitCode;

/// The boot field where start times count from the Unix epoch rather than from boot.
#[cfg(not(target_os = "linux"))]
pub const EPOCH: &str = "epoch";

/// What a slot file records of a process besides its pid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub start: u64,
    pub boot: String,
}

/// One look at a process: its parent, when it has one, and its start time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub parent: Option<u32>,
    pub start: u64,
}

/// The identity of process `pid`, or `None` when no such process can be read.
pub fn identity(pid: u32) -> Option<Identity> {
    let start = stat(pid)?.start;
    Some(Identity {
        start,
        boot: boot()?,
    })
}

/// The start time of process `pid`, or `None` once it is gone.
pub fn start_of(pid: u32) -> Option<u64> {
    stat(pid).map(|stat| stat.start)
}

/// How long ago, in seconds, a process of this boot with start time `start` started.
pub fn age_s(start: u64) -> Option<u64> {
    imp::age_s(start)
}

pub use imp::{alive, boot, stat};

#[cfg(target_os = "linux")]
mod imp {
    use std::fs::File;
    use std::io::Read;

    use super::Stat;

    const STAT_LIMIT: u64 = 4 << 10;

    fn read_limited(path: &str) -> Option<String> {
        let mut bytes = Vec::new();
        File::open(path)
            .ok()?
            .take(STAT_LIMIT)
            .read_to_end(&mut bytes)
            .ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn stat(pid: u32) -> Option<Stat> {
        parse_stat(&read_limited(&format!("/proc/{pid}/stat"))?)
    }

    /// The parent and start time from a `/proc/<pid>/stat` line. The command name in parentheses
    /// may hold spaces and parentheses itself, so the fields are counted after the last `)`.
    pub(super) fn parse_stat(text: &str) -> Option<Stat> {
        let (_, rest) = text.rsplit_once(')')?;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        Some(Stat {
            parent: fields.get(1)?.parse().ok().filter(|ppid| *ppid > 0),
            start: fields.get(19)?.parse().ok()?,
        })
    }

    pub fn boot() -> Option<String> {
        read_limited("/proc/sys/kernel/random/boot_id")
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
    }

    /// `kill -0`: a process this user may signal. Another user's process reads as none, as
    /// `kill -0` in a shell reads it.
    pub fn alive(pid: u32) -> bool {
        i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
    }

    pub fn age_s(start: u64) -> Option<u64> {
        let uptime: f64 = read_limited("/proc/uptime")?
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        #[allow(clippy::cast_precision_loss)]
        let started = start as f64 / rustix::param::clock_ticks_per_second() as f64;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some((uptime - started).max(0.0) as u64)
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::time::{SystemTime, UNIX_EPOCH};

    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

    use super::Stat;

    pub fn stat(pid: u32) -> Option<Stat> {
        let pid = Pid::from_u32(pid);
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing(),
        );
        let process = system.process(pid)?;
        // 0 is what is reported for a process whose times cannot be read.
        let start = Some(process.start_time()).filter(|start| *start > 0)?;
        Some(Stat {
            parent: process
                .parent()
                .map(Pid::as_u32)
                .filter(|parent| *parent > 0),
            start,
        })
    }

    pub fn boot() -> Option<String> {
        Some(super::EPOCH.to_owned())
    }

    #[cfg(unix)]
    pub fn alive(pid: u32) -> bool {
        i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
    }

    #[cfg(not(unix))]
    pub fn alive(pid: u32) -> bool {
        pid > 0 && stat(pid).is_some()
    }

    pub fn age_s(start: u64) -> Option<u64> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        Some(now.saturating_sub(start))
    }
}

#[derive(clap::Args)]
#[command(after_help = "\
Prints `<start> <boot>` for the process, as the runner records it in a slot file after its pid:
on Linux its start time in clock ticks since boot and the boot's id, elsewhere its start time in
seconds since the Unix epoch and `epoch`. Exits 1 when no such process can be read.")]
pub struct Args {
    /// The process; this command's parent unless given.
    pid: Option<u32>,
}

pub fn run(args: &Args) -> ExitCode {
    let pid = args.pid.unwrap_or_else(parent_of_self);
    let Some(identity) = identity(pid) else {
        eprintln!("harness identity: no process {pid} to read");
        return ExitCode::from(1);
    };
    println!("{} {}", identity.start, identity.boot);
    ExitCode::SUCCESS
}

/// The process that started this one.
pub fn parent_of_self() -> u32 {
    #[cfg(unix)]
    {
        rustix::process::getppid().map_or(1, |pid| pid.as_raw_nonzero().get().cast_unsigned())
    }
    #[cfg(not(unix))]
    {
        stat(std::process::id())
            .and_then(|stat| stat.parent)
            .unwrap_or(0)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn this_process_has_an_identity_that_holds() {
        let me = std::process::id();
        let first = identity(me).expect("this process reads");
        assert_eq!(identity(me), Some(first.clone()));
        assert!(alive(me));
        assert!(age_s(first.start).is_some_and(|age| age < 3600));
    }

    /// A command that runs for a few seconds.
    pub(crate) fn sleeper() -> std::process::Child {
        let mut command = if cfg!(windows) {
            let mut ping = std::process::Command::new("ping");
            ping.args(["-n", "5", "127.0.0.1"]);
            ping
        } else {
            let mut sleep = std::process::Command::new("sleep");
            sleep.arg("5");
            sleep
        };
        command.stdout(std::process::Stdio::null()).spawn().unwrap()
    }

    #[test]
    fn a_child_names_this_process_as_its_parent() {
        let mut child = sleeper();
        let seen = stat(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(seen.and_then(|stat| stat.parent), Some(std::process::id()));
        assert_ne!(parent_of_self(), std::process::id());
    }

    #[test]
    fn a_process_that_ended_is_not_alive() {
        let mut child = sleeper();
        let pid = child.id();
        let running = identity(pid).expect("a running child reads");
        // Windows hands a freed pid to the next process at once, so only the pid with its start
        // time names this one. A start time counts in seconds there, so the clock must leave the
        // child's second before dropping the child frees the pid, or its next holder could match.
        while age_s(running.start).is_none_or(|age| age < 1) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = child.kill();
        child.wait().unwrap();
        drop(child);
        // Windows can still list a process for a moment after its wait returns.
        for _ in 0..100 {
            if identity(pid).as_ref() != Some(&running) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_ne!(identity(pid), Some(running));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stat_is_read_after_the_last_parenthesis() {
        let line = "42 (a) b (c) S 7 42 42 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 123456 0 0";
        assert_eq!(
            imp::parse_stat(line),
            Some(Stat {
                parent: Some(7),
                start: 123_456
            })
        );
        assert_eq!(imp::parse_stat("42 (short) S 7"), None);
    }
}
