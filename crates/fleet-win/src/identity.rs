//! Users and processes by the identity Windows keeps for them: a user by its SID, a process by its
//! id and creation time. The creation time counts from the Unix epoch, not from boot, so a pid
//! with the same creation time is the same process across boots too, and the boot only needs to
//! say which machine the clock is that of ([`boot_id`]).

use std::fmt::Write as _;
use std::io;
use std::sync::OnceLock;

use sysinfo::{Pid, Process, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// `LocalSystem`, which services run as.
pub const SYSTEM: &str = "S-1-5-18";
/// The Administrators group, which owns what an elevated process creates.
pub const ADMINISTRATORS: &str = "S-1-5-32-544";

/// One look at process `pid`, refreshed for `refresh`.
fn look<T>(
    pid: u32,
    refresh: ProcessRefreshKind,
    f: impl FnOnce(&Process) -> Option<T>,
) -> Option<T> {
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, refresh);
    system.process(pid).and_then(f)
}

/// The SID of the user process `pid` runs as, when Windows lets this user read its token: never
/// for another user's process without administrator rights.
pub fn user_of(pid: u32) -> Option<String> {
    look(
        pid,
        ProcessRefreshKind::nothing().with_user(UpdateKind::Always),
        |p| {
            let mut sid = String::new();
            write!(sid, "{}", **p.user_id()?).ok()?;
            Some(sid).filter(|s| s.starts_with("S-1-"))
        },
    )
}

/// This process's user. Read once: a process's user never changes.
pub fn me() -> io::Result<&'static str> {
    static ME: OnceLock<Option<String>> = OnceLock::new();
    ME.get_or_init(|| user_of(std::process::id()))
        .as_deref()
        .ok_or_else(|| io::Error::other("cannot read this process's user from its token"))
}

/// Whether process `pid` runs as this user. One whose token cannot be read does not.
pub fn same_user(pid: u32) -> bool {
    me().is_ok_and(|me| user_of(pid).as_deref() == Some(me))
}

/// When process `pid` was created, in seconds since the Unix epoch, or `None` once it is gone.
pub fn start_time(pid: u32) -> Option<u64> {
    // 0 is what is reported for a process whose times cannot be read.
    look(pid, ProcessRefreshKind::nothing(), |p| {
        Some(p.start_time()).filter(|t| *t > 0)
    })
}

/// Whether process `pid` runs with `start` as its creation time: the same process, not another
/// that took its id.
pub fn alive(pid: u32, start: u64) -> bool {
    pid > 0 && start_time(pid) == Some(start)
}

/// Whether `entry` (`NAME=value`) is in process `pid`'s environment; `None` when it cannot be
/// read, as for another user's process.
pub fn environ_has(pid: u32, entry: &str) -> Option<bool> {
    look(
        pid,
        ProcessRefreshKind::nothing().with_environ(UpdateKind::Always),
        |p| {
            let environ = p.environ();
            // Every process has some environment; none at all is one that could not be read.
            (!environ.is_empty()).then(|| environ.iter().any(|v| v == entry))
        },
    )
}

/// The boot a start time of [`start_time`] counts from: `epoch-` and the machine's name. A start
/// time counts from the epoch on every boot, so the name is what tells this machine's
/// processes from another's.
pub fn boot_id() -> Option<String> {
    let host = System::host_name()?;
    let name: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(57)
        .collect();
    (!name.is_empty()).then(|| format!("epoch-{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_this_users_and_alive() {
        let me = me().unwrap();
        assert!(me.starts_with("S-1-5-"), "{me}");
        let pid = std::process::id();
        assert!(same_user(pid));
        let start = start_time(pid).unwrap();
        assert!(alive(pid, start));
        assert!(
            !alive(pid, start + 1),
            "another creation time is another process"
        );
    }

    #[test]
    fn a_process_that_is_gone_is_not_alive() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "ping -n 30 127.0.0.1 >NUL"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let start = start_time(pid).unwrap();
        assert!(alive(pid, start));
        child.kill().unwrap();
        child.wait().unwrap();
        drop(child);
        assert!(!alive(pid, start));
        assert_eq!(user_of(0), None);
    }

    #[test]
    fn the_environment_names_a_child_s_variables() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "ping -n 30 127.0.0.1 >NUL"])
            .env("FLEET_TEST_MARK", "here")
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut seen = None;
        for _ in 0..50 {
            seen = environ_has(pid, "FLEET_TEST_MARK=here");
            if seen == Some(true) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(seen, Some(true));
        assert_eq!(environ_has(pid, "FLEET_TEST_MARK=elsewhere"), Some(false));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn the_boot_id_is_a_boot_id_and_stable() {
        let id = boot_id().unwrap();
        assert!(id.starts_with("epoch-"));
        assert!(id.len() <= 64);
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        assert_eq!(boot_id(), Some(id));
    }
}
