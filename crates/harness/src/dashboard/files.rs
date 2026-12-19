//! The dashboard's file reads and writes.
//!
//! Every read opens the file non-blocking and checks on the handle that it is a regular file, so
//! a FIFO or a device planted where a state or lock file belongs can neither hang a read nor feed
//! it without end; and every read is bounded.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::os;

/// The most any whole-file read takes; a state file past it is refused.
pub const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;

fn open_regular(path: &Path) -> io::Result<File> {
    let file = os::nonblocking(OpenOptions::new().read(true)).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    Ok(file)
}

/// A whole file's text, invalid UTF-8 replaced; at most `limit` bytes.
pub fn read_text_limited(path: &Path, limit: u64) -> io::Result<String> {
    let file = open_regular(path)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is over {limit} bytes", path.display()),
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// A whole state file's text, invalid UTF-8 replaced.
pub fn read_text(path: &Path) -> io::Result<String> {
    read_text_limited(path, MAX_FILE_BYTES)
}

/// A state file's text, or an empty string when it is missing or unreadable.
pub fn read_text_or_empty(path: &Path) -> String {
    read_text(path).unwrap_or_default()
}

/// The last `bytes` of a file from its first whole line, or an empty string when it is missing.
pub fn read_tail(path: &Path, bytes: u64) -> String {
    let Ok(mut file) = open_regular(path) else {
        return String::new();
    };
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return String::new();
    };
    if file
        .seek(SeekFrom::Start(size.saturating_sub(bytes)))
        .is_err()
    {
        return String::new();
    }
    let mut data = Vec::new();
    if file.take(bytes).read_to_end(&mut data).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&data).into_owned();
    if data.len() as u64 >= bytes
        && let Some((_, rest)) = text.split_once('\n')
    {
        return rest.to_owned();
    }
    text
}

/// A small file owned by this user: a lock file under a shared directory such as `/tmp` is
/// read only when no other user could have planted it.
pub fn read_owned_text(path: &Path, limit: u64) -> io::Result<String> {
    let file = open_regular(path)?;
    if !os::file_owned_by_me(&file) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is another user's", path.display()),
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Creates the dashboard's own directory, owner-only, and refuses one another user owns or
/// others could write to: everything the dashboard writes lives there. One that was there already
/// is refused before it is narrowed when others could write to it, since they may have put files
/// in it that narrowing would hide; one others could only read is narrowed.
pub fn prepare_private_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    let made = {
        use std::os::unix::fs::DirBuilderExt;
        let fail = |error: io::Error| format!("{}: {error}", path.display());
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(fail)?;
        }
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(fail(error)),
        }
    };
    // A folder this makes is restricted already.
    #[cfg(windows)]
    os::create_private_dir_all(path).map_err(|error| format!("{}: {error}", path.display()))?;
    // The directory itself, not where a symlink planted in its place points.
    let metadata =
        std::fs::symlink_metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if !metadata.is_dir() {
        return Err(format!(
            "{} is a symlink or not a directory",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        if !os::owned_by_me(path, &metadata) {
            return Err(format!("{} is not owned by this user", path.display()));
        }
        if !made && os::others_may_write(&metadata) {
            return Err(format!(
                "{0} is writable by other users, who may have put files in it: look through it \
and chmod go-w {0}, or remove it",
                path.display()
            ));
        }
    }
    #[cfg(windows)]
    os::check(path, false).map_err(|refused| refused.message(path))?;
    os::set_owner_only(path)
        .map_err(|error| format!("{}: cannot make it owner-only: {error}", path.display()))
}

/// Writes a file only its owner can read, never through a symlink planted at its path.
/// On Windows it replaces the file instead: an existing file keeps its own DACL entries through an
/// open, and a handle someone opened while it was readable outlives narrowing it.
pub fn write_private(path: &Path, text: &str) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut file =
            os::private(OpenOptions::new().write(true).create(true).truncate(true)).open(path)?;
        // An existing file keeps its mode through the open.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(text.as_bytes())
    }
    #[cfg(windows)]
    {
        write_replacing(path, text)
    }
}

/// Replaces a file of the dashboard's own whole, owner-only: written beside it to a file this
/// write creates, never one already there or a symlink, then renamed over it.
pub fn write_replacing(path: &Path, text: &str) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".new");
    let temporary = Path::new(&temporary);
    // A write that died leaves its file; removing it removes a planted symlink, not its target.
    match std::fs::remove_file(temporary) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = os::private(OpenOptions::new().write(true).create_new(true)).open(temporary)?;
    // Windows gives a new file its folder's entries; it gets its own before anything is in it.
    #[cfg(windows)]
    os::set_owner_only(temporary)?;
    file.write_all(text.as_bytes())?;
    drop(file);
    std::fs::rename(temporary, path)
}

/// Appends text to a file of the dashboard's own, created owner-only.
pub fn append(path: &Path, text: &str) -> io::Result<()> {
    let mut file =
        os::private_nonblocking(OpenOptions::new().append(true).create(true)).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    file.write_all(text.as_bytes())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::dashboard::testkit::TempDir;

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o777)
            .unwrap_or(0)
    }

    #[test]
    fn the_dashboards_files_are_created_owner_only() {
        let directory = TempDir::new();
        let data = directory.path().join("data");
        prepare_private_dir(&data.join("made")).expect("a new directory");
        assert_eq!(mode(&data.join("made")), 0o700);
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).ok();
        prepare_private_dir(&data).expect("an owned directory");
        assert_eq!(mode(&data), 0o700);
        let history = data.join("local_history.tsv");
        append(&history, "x\n").expect("appends");
        assert_eq!(mode(&history), 0o600);
        let cache = data.join("github_cache.json");
        write_replacing(&cache, "{}").expect("writes");
        assert_eq!(mode(&cache), 0o600);
    }

    #[test]
    fn a_directory_others_may_write_to_is_refused_and_left() {
        let directory = TempDir::new();
        for open in [0o777, 0o775, 0o757] {
            let data = directory.path().join(format!("data-{open:o}"));
            std::fs::create_dir(&data).unwrap();
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(open)).unwrap();
            let refused = prepare_private_dir(&data).unwrap_err();
            assert!(refused.contains("chmod go-w"), "{refused}");
            assert_eq!(mode(&data), open);
        }
    }

    #[test]
    fn a_symlinked_data_directory_is_refused() {
        let directory = TempDir::new();
        let real = directory.path().join("real");
        std::fs::create_dir_all(&real).ok();
        let link = directory.path().join("data");
        std::os::unix::fs::symlink(&real, &link).ok();
        assert!(prepare_private_dir(&link).is_err());
    }

    #[test]
    fn a_planted_temporary_file_is_replaced_not_followed() {
        let directory = TempDir::new();
        let target = directory.path().join("elsewhere");
        std::fs::write(&target, "keep").ok();
        let path = directory.path().join("flow_state.json");
        std::os::unix::fs::symlink(&target, directory.path().join("flow_state.json.new")).ok();
        write_replacing(&path, "new").expect("writes");
        assert_eq!(
            std::fs::read_to_string(&target).ok().as_deref(),
            Some("keep")
        );
        assert_eq!(std::fs::read_to_string(&path).ok().as_deref(), Some("new"));
    }

    #[test]
    fn an_owned_file_is_read_up_to_its_cap() {
        let directory = TempDir::new();
        let path = directory.path().join("lock");
        std::fs::write(&path, "pid 1, /t, x").ok();
        assert_eq!(read_owned_text(&path, 5).ok().as_deref(), Some("pid 1"));
        assert!(read_owned_text(Path::new("/dev/null"), 5).is_err());
    }

    #[test]
    fn private_file_is_owner_only_and_never_follows_a_symlink() {
        let directory = TempDir::new();
        let path = directory.path().join("dashboard.url");
        std::fs::write(&path, "old").ok();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).ok();
        write_private(&path, "http://127.0.0.1:1/?t=x\n").expect("writes");
        let mode = std::fs::metadata(&path)
            .map(|meta| meta.permissions().mode() & 0o777)
            .ok();
        assert_eq!(mode, Some(0o600));
        assert_eq!(
            std::fs::read_to_string(&path).ok().as_deref(),
            Some("http://127.0.0.1:1/?t=x\n")
        );
        let target = directory.path().join("elsewhere");
        std::fs::write(&target, "keep").ok();
        let link = directory.path().join("planted.url");
        std::os::unix::fs::symlink(&target, &link).ok();
        assert!(write_private(&link, "secret").is_err());
        assert_eq!(
            std::fs::read_to_string(&target).ok().as_deref(),
            Some("keep")
        );
    }

    #[test]
    fn a_fifo_or_a_device_is_refused_without_blocking() {
        let directory = TempDir::new();
        let fifo = directory.path().join("claim.1");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|status| status.success());
        if made {
            assert!(read_text(&fifo).is_err());
        }
        assert!(read_text(Path::new("/dev/zero")).is_err());
        assert_eq!(read_tail(Path::new("/dev/zero"), 10), "");
    }

    #[test]
    fn a_tail_starts_at_a_whole_line() {
        let directory = TempDir::new();
        let path = directory.path().join("log");
        std::fs::write(&path, "first line\nsecond\nthird\n").ok();
        assert_eq!(read_tail(&path, 12), "third\n");
        assert_eq!(read_tail(&path, 1000), "first line\nsecond\nthird\n");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use windows_permissions::constants::{SeObjectType, SecurityInformation};
    use windows_permissions::wrappers::{GetNamedSecurityInfo, SetNamedSecurityInfo};
    use windows_permissions::{LocalBox, SecurityDescriptor};

    use super::*;
    use crate::dashboard::testkit::TempDir;

    /// Gives `path` a protected DACL of this user's full control and `extra`.
    fn open_to(path: &Path, extra: &str) {
        let me = fleet_win::identity::me().unwrap();
        let sd: LocalBox<SecurityDescriptor> =
            format!("D:P(A;OICI;FA;;;{me}){extra}").parse().unwrap();
        SetNamedSecurityInfo(
            path.as_os_str(),
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
            None,
            None,
            sd.dacl(),
            None,
        )
        .unwrap();
    }

    fn dacl(path: &Path) -> String {
        GetNamedSecurityInfo(
            path.as_os_str(),
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Dacl,
        )
        .unwrap()
        .as_sddl()
        .unwrap()
        .to_string_lossy()
        .into_owned()
    }

    #[test]
    fn a_directory_made_or_closed_to_writes_is_made_private_and_an_open_one_refused() {
        let dir = TempDir::new();
        let made = dir.path().join("state/dashboard");
        prepare_private_dir(&made).unwrap();
        assert_eq!(os::check(&made, true), Ok(()));
        let read = dir.path().join("read");
        std::fs::create_dir(&read).unwrap();
        open_to(&read, "(A;OICI;0x1200a9;;;WD)");
        prepare_private_dir(&read).unwrap();
        assert_eq!(os::check(&read, true), Ok(()));
        let written = dir.path().join("written");
        std::fs::create_dir(&written).unwrap();
        open_to(&written, "(A;OICI;0x1301bf;;;WD)");
        let before = dacl(&written);
        let refused = prepare_private_dir(&written).unwrap_err();
        assert!(refused.contains("lets S-1-1-0 write to it"), "{refused}");
        assert_eq!(dacl(&written), before);
    }

    #[test]
    fn an_owned_file_is_read_through_the_handle_it_was_checked_on() {
        let dir = TempDir::new();
        let lock = dir.path().join("lock");
        std::fs::write(&lock, "1234\n").unwrap();
        assert_eq!(read_owned_text(&lock, 64).unwrap(), "1234\n");
        assert!(os::file_owned_by_me(&File::open(&lock).unwrap()));
    }

    #[test]
    fn a_file_written_private_loses_what_it_granted_others() {
        let dir = TempDir::new();
        let private = dir.path().join("private");
        prepare_private_dir(&private).unwrap();
        let file = private.join("url");
        std::fs::write(&file, "old").unwrap();
        open_to(&file, "(A;;FR;;;WD)");
        write_private(&file, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert!(!private.join("url.new").exists());
        let opened = File::open(&file).unwrap();
        assert_eq!(fleet_win::acl::not_private(&opened).unwrap(), None);
    }
}
