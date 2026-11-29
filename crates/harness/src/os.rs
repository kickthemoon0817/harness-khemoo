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
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
    }
    #[cfg(not(unix))]
    {
        options
    }
}

/// Opens without blocking, so a FIFO planted at the path cannot hang the open.
pub fn nonblocking(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
    }
    #[cfg(not(unix))]
    {
        options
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
