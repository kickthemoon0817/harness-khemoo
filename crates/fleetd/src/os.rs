//! What fleetd needs of the OS that Unix and Windows give differently: files only its user can
//! use, opens that never follow a link, a process's start time and boot, and the [`Tree`] a
//! command runs as, its process group on Unix and its Job Object on Windows.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::path::Path;

use tokio::process::{Child, Command};

/// What a sandboxed child gets from fleetd's environment whatever its `env_allow`: `HOME` and
/// `PATH`, and on Windows `USERPROFILE`, its `HOME`, and `SystemRoot`, without which Windows'
/// own libraries fail to load.
#[cfg(unix)]
pub(crate) const BASE_ENV: &[&str] = &["HOME", "PATH"];
#[cfg(windows)]
pub(crate) const BASE_ENV: &[&str] = &["HOME", "PATH", "USERPROFILE", "SystemRoot"];

/// Opens owner-only when it creates the file: mode 0600 on Unix. On Windows the file inherits the
/// DACL of the private directory fleetd makes it in, which grants only fleetd's user and SYSTEM.
pub(crate) fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600)
    }
    #[cfg(windows)]
    {
        options
    }
}

/// Creates owner-only: mode 0700 on Unix, and on Windows as [`private`].
pub(crate) fn private_dir(builder: &mut DirBuilder) -> &mut DirBuilder {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700)
    }
    #[cfg(windows)]
    {
        builder
    }
}

/// Opens `path` never through a symlink: `O_NOFOLLOW` on Unix; on Windows a symlink or junction
/// is opened as itself and refused.
pub(crate) fn open_nofollow(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .open(path)
    }
    #[cfg(windows)]
    {
        fleet_win::acl::open_nofollow(options, path)
    }
}

/// Whether fleetd's user owns the open `file`. On Windows its DACL must also grant no one else
/// access, the check [`private_to_me`] makes, since there what keeps others out of a file is its
/// own DACL, not its directory's mode.
pub(crate) fn owned_by_me(file: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata()?.uid() == own_uid())
    }
    #[cfg(windows)]
    {
        private_to_me(file)
    }
}

/// Whether only fleetd's user can use the open `file`: owned by it with no group or other
/// permission bits on Unix; on Windows owned by it, SYSTEM or the Administrators, with a DACL that
/// grants no one else any access.
pub(crate) fn private_to_me(file: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        let open_to_others = meta.mode() & 0o077 != 0;
        Ok(meta.uid() == own_uid() && !open_to_others)
    }
    #[cfg(windows)]
    {
        Ok(fleet_win::acl::not_private(file)?.is_none())
    }
}

#[cfg(unix)]
pub(crate) fn own_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Makes a rename in `dir` durable. Windows cannot sync a directory; NTFS journals the rename.
#[cfg_attr(windows, allow(clippy::unnecessary_wraps))]
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = dir;
        Ok(())
    }
}

/// Process `pid`'s start time: on Linux field 22 of `/proc/<pid>/stat`, in clock ticks since boot;
/// on Windows its creation time in seconds since the Unix epoch. Either is one a reused pid does
/// not share. `None` elsewhere, and once the process is gone.
pub(crate) fn start_ticks(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, rest) = stat.rsplit_once(')')?;
        rest.split_whitespace().nth(19)?.parse().ok()
    }
    #[cfg(windows)]
    {
        fleet_win::identity::start_time(pid)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = pid;
        None
    }
}

/// The boot [`start_ticks`] counts from, so a record a crash left behind is not taken for a
/// process of another boot: `/proc/sys/kernel/random/boot_id` on Linux.
#[cfg(unix)]
pub(crate) fn boot_id(_state_dir: &Path) -> Option<String> {
    proc_boot_id()
}

#[cfg(unix)]
pub(crate) fn proc_boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}

/// On Windows, whose start times count from the epoch on every boot, the boot only has to tell
/// this machine's processes from another's: a random secret, `epoch-` and 32 hex digits, kept
/// in `<state_dir>/boot` with the boot time it was made at, and made again once the boot time
/// has moved by more than [`SAME_BOOT_S`], as a reboot moves it. A holder that names it is taken
/// for one on this device, so it is never reported: the machine's name, which anyone may know,
/// would let a client elsewhere pass for a local holder.
#[cfg(windows)]
pub(crate) fn boot_id(state_dir: &Path) -> Option<String> {
    use std::io::Read as _;
    let boot = sysinfo::System::boot_time();
    let path = state_dir.join(BOOT_FILE);
    let kept = open_nofollow(OpenOptions::new().read(true), &path)
        .ok()
        .filter(|f| private_to_me(f).unwrap_or(false))
        .and_then(|f| {
            let mut text = String::new();
            f.take(256).read_to_string(&mut text).ok()?;
            let (at, secret) = text.trim().split_once(' ')?;
            Some((at.parse::<u64>().ok()?, secret.to_owned()))
        })
        .filter(|(at, secret)| {
            at.abs_diff(boot) <= SAME_BOOT_S
                && secret.len() == 32
                && secret.bytes().all(|b| b.is_ascii_hexdigit())
        });
    let secret = if let Some((_, secret)) = kept {
        secret
    } else {
        let secret = crate::leases::random_hex(16)?;
        crate::leases::write_durably(&path, format!("{boot} {secret}\n").as_bytes()).ok()?;
        secret
    };
    Some(format!("epoch-{secret}"))
}

/// Where the Windows boot secret is kept, in `state_dir`.
#[cfg(windows)]
pub(crate) const BOOT_FILE: &str = "boot";

/// How far the boot time, the wall clock less the time since boot, may move within one boot:
/// the clock is set while the machine runs, and a reboot moves it by at least the boot's length.
#[cfg(windows)]
const SAME_BOOT_S: u64 = 60;

/// The processes of one command fleetd started, which it stops as one: on Unix the process
/// group the command leads, on Windows a Job Object every process the command starts joins and
/// none can leave, which ends them all once closed, as when fleetd itself ends.
#[derive(Clone)]
pub(crate) struct Tree {
    #[cfg(unix)]
    pgid: rustix::process::Pid,
    #[cfg(windows)]
    job: std::sync::Arc<fleet_win::job::Tree>,
}

/// Has a Windows child find no program in its working directory before `PATH`, as cmd.exe does
/// by default: an npm `.cmd` shim runs `node`, which a workdir could otherwise hold.
#[cfg(windows)]
pub(crate) fn no_search_in_cwd(cmd: &mut Command) -> &mut Command {
    cmd.env("NoDefaultCurrentDirectoryInExePath", "1")
}

/// Gives a command on Windows a console of its own without a window (`CREATE_NO_WINDOW`), so it
/// neither flashes a window on the desktop nor shares fleetd's console and the Ctrl+C typed
/// there.
#[cfg(windows)]
pub(crate) fn no_window(cmd: &mut Command) -> &mut Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
}

impl Tree {
    /// Sets `cmd` up to start a tree of its own: a process group it leads on Unix, a console of
    /// its own on Windows.
    pub(crate) fn prepare(cmd: &mut Command) -> &mut Command {
        #[cfg(unix)]
        {
            cmd.process_group(0)
        }
        #[cfg(windows)]
        {
            no_window(cmd)
        }
    }

    /// The tree `child`, started with [`Tree::prepare`], leads; `None` once it has exited. On
    /// Windows this puts it in its Job Object, so only a child that starts nothing before then,
    /// as fleetd's gate, has its whole tree in it.
    #[cfg_attr(unix, allow(clippy::unnecessary_wraps))]
    pub(crate) fn of(child: &Child) -> io::Result<Option<Self>> {
        #[cfg(unix)]
        {
            Ok(child
                .id()
                .and_then(|p| i32::try_from(p).ok())
                .and_then(rustix::process::Pid::from_raw)
                .map(|pgid| Self { pgid }))
        }
        #[cfg(windows)]
        {
            let (Some(pid), Some(handle)) = (child.id(), child.raw_handle()) else {
                return Ok(None);
            };
            let job = fleet_win::job::Tree::adopt(handle, pid)?;
            Ok(Some(Self {
                job: std::sync::Arc::new(job),
            }))
        }
    }

    /// The process that leads it.
    pub(crate) fn leader(&self) -> u32 {
        #[cfg(unix)]
        {
            self.pgid.as_raw_nonzero().get().cast_unsigned()
        }
        #[cfg(windows)]
        {
            self.job.leader()
        }
    }

    /// Asks the tree to stop: TERM to the group. Windows has no TERM every process can catch, so
    /// there the whole job ends at once.
    #[cfg_attr(windows, allow(clippy::unnecessary_wraps))]
    pub(crate) fn term(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            rustix::process::kill_process_group(self.pgid, rustix::process::Signal::TERM)
                .map_err(io::Error::from)
        }
        #[cfg(windows)]
        {
            self.job.end();
            Ok(())
        }
    }

    /// Stops the tree: KILL to the group, or the job ended.
    pub(crate) fn kill(&self) {
        #[cfg(unix)]
        {
            let _ = rustix::process::kill_process_group(self.pgid, rustix::process::Signal::KILL);
        }
        #[cfg(windows)]
        {
            self.job.end();
        }
    }

    /// Whether any process of the tree runs: one fleetd may signal is in the group, or the job
    /// has a process.
    pub(crate) fn alive(&self) -> bool {
        #[cfg(unix)]
        {
            !matches!(
                rustix::process::test_kill_process_group(self.pgid),
                Err(rustix::io::Errno::SRCH)
            )
        }
        #[cfg(windows)]
        {
            self.job.alive()
        }
    }

    /// The processes in the job now.
    #[cfg(windows)]
    pub(crate) fn members(&self) -> Vec<u32> {
        self.job.members()
    }
}
