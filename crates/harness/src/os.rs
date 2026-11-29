//! What the harness's file handling needs that Unix and Windows give differently: an owner, a mode
//! and opens that never follow a symlink or block. Windows keeps a file's access in its ACL, which
//! this does not read, so there a check of an owner or of who may write fails closed: what needs one
//! (the dashboard's private files, an account's folder) is refused on Windows until it reads ACLs.

use std::fs::{Metadata, OpenOptions};
use std::io;
use std::path::Path;

/// Whether this user owns the file: the effective user on Unix.
pub fn owned_by_me(meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == rustix::process::geteuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

/// Whether its group or every user may write to it.
pub fn others_may_write(meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.mode() & 0o022 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

/// Whether it is a file anyone may execute; on Windows, any file.
pub fn executable(meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// Opens owner-only (0600 on Unix) when it creates the file, and never through a symlink.
pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    flags(options.mode_private(), Flags::NoFollow)
}

/// As [`private`], and without blocking, so a FIFO planted at the path cannot hang the open.
pub fn private_nonblocking(options: &mut OpenOptions) -> &mut OpenOptions {
    flags(options.mode_private(), Flags::NoFollowNonBlock)
}

/// Opens without blocking, so a FIFO planted at the path cannot hang the open.
pub fn nonblocking(options: &mut OpenOptions) -> &mut OpenOptions {
    flags(options, Flags::NonBlock)
}

/// Opens never through a symlink and without blocking.
pub fn no_follow_nonblocking(options: &mut OpenOptions) -> &mut OpenOptions {
    flags(options, Flags::NoFollowNonBlock)
}

/// The open flags of one call: `custom_flags` replaces what an earlier call set, so each open
/// sets all of its flags at once.
#[derive(Clone, Copy)]
enum Flags {
    NoFollow,
    NonBlock,
    NoFollowNonBlock,
}

fn flags(options: &mut OpenOptions, flags: Flags) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        let bits = match flags {
            Flags::NoFollow => OFlags::NOFOLLOW,
            Flags::NonBlock => OFlags::NONBLOCK,
            Flags::NoFollowNonBlock => OFlags::NOFOLLOW | OFlags::NONBLOCK,
        };
        options.custom_flags(bits.bits().cast_signed())
    }
    #[cfg(not(unix))]
    {
        let _ = flags;
        options
    }
}

trait ModePrivate {
    fn mode_private(&mut self) -> &mut Self;
}

impl ModePrivate for OpenOptions {
    fn mode_private(&mut self) -> &mut Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            self.mode(0o600)
        }
        #[cfg(not(unix))]
        {
            self
        }
    }
}

/// Makes the path owner-only: 0700 for a directory, 0600 for a file.
#[cfg_attr(not(unix), allow(clippy::unnecessary_wraps))]
pub fn set_owner_only(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if std::fs::symlink_metadata(path)?.is_dir() {
            0o700
        } else {
            0o600
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_private_nonblocking_open_refuses_a_symlink_and_a_fifo() {
        let dir = std::env::temp_dir().join(format!("os-flags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let open = |path: &Path| {
            private_nonblocking(OpenOptions::new().append(true).create(true)).open(path)
        };
        assert!(open(&link).is_err(), "a symlink is refused");
        assert!(
            no_follow_nonblocking(OpenOptions::new().read(true))
                .open(&link)
                .is_err()
        );
        assert!(private(OpenOptions::new().write(true)).open(&link).is_err());
        let fifo = dir.join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        // No reader: a blocking open would wait for one; this one fails at once.
        assert!(open(&fifo).is_err());
        assert!(open(&dir.join("plain")).is_ok());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
