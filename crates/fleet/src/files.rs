//! Bounded reads of local files, and the permission rules for private keys.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

/// fleet.toml and every PEM file are far smaller; the cap keeps a wrong path (a device
/// node, a huge log) from being read whole.
pub const MAX_CONFIG_LEN: u64 = 1024 * 1024;

pub fn read_capped(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    read_open(open_regular(path)?, max)
}

/// Opens a regular file. `O_NONBLOCK` keeps the open of a FIFO from waiting for a writer, so
/// the type can be checked on the handle rather than on a path that may be swapped between a
/// check and the open. It has no effect on reads of a regular file. Windows has no FIFO on its
/// file systems, and opens a pipe's client end at once or not at all.
fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed());
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

fn read_open(file: File, max: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    file.take(max + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(io::Error::other(format!("larger than {max} bytes")));
    }
    Ok(buf)
}

/// Reads a private key, refusing one that group or others can access. The mode is checked
/// on the open file, so it is the mode of the bytes read. On Windows its owner and DACL are, the
/// same way.
pub fn read_private_key(path: &Path) -> io::Result<Vec<u8>> {
    let file = open_regular(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = file.metadata()?.mode();
        if mode & 0o077 != 0 {
            return Err(io::Error::other(format!(
                "mode {:04o} has group or other permission bits; chmod 600 it",
                mode & 0o7777
            )));
        }
    }
    #[cfg(windows)]
    if let Some(why) = fleet_win::acl::not_private(&file)? {
        return Err(io::Error::other(format!(
            "{why}; it must be private to this user: icacls <file> /inheritance:r /grant:r \
             %USERNAME%:F"
        )));
    }
    read_open(file, MAX_CONFIG_LEN)
}

/// Creates `path` with `mode`, failing if anything already exists there. On Windows, where a
/// file's access is its DACL, one created without group or other bits must be made in a
/// directory [`private_dir_problem`] passes: Windows gives a new file its directory's inheritable
/// entries as it creates it, so the file is private from its first moment, which a DACL set after
/// the open could not make it, another user having opened it meanwhile. The DACL is checked on the
/// open handle.
pub fn create_new(path: &Path, mode: u32) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
        options.open(path)
    }
    #[cfg(windows)]
    {
        let shared = mode & 0o077 != 0;
        if shared {
            return options.open(path);
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if let Some(why) = private_dir_problem(parent)? {
            return Err(io::Error::other(why));
        }
        let file = options.open(path)?;
        if let Some(why) = fleet_win::acl::not_private(&file)? {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(io::Error::other(format!("it was created shared: it {why}")));
        }
        Ok(file)
    }
}

/// Why `dir` cannot hold a private file, or `None`: on Windows it must be a directory whose owner
/// and DACL admit only this user, SYSTEM and the Administrators.
#[cfg(windows)]
pub fn private_dir_problem(dir: &Path) -> io::Result<Option<String>> {
    Ok(fleet_win::acl::dir_not_private(dir)?.map(|why| {
        format!(
            "{}: {why}; a private file is made only in a directory private to this user: \
             icacls <dir> /inheritance:r /grant:r \"%USERNAME%:(OI)(CI)F\"",
            dir.display()
        )
    }))
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fleet-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_private_file_is_private_from_its_creation_in_a_private_dir() {
        let dir = temp("private");
        fleet_win::acl::create_private_dir(&dir).unwrap();
        let key = dir.join("hub.key");
        let file = create_new(&key, 0o600).unwrap();
        assert_eq!(fleet_win::acl::not_private(&file).unwrap(), None);
        drop(file);
        assert!(read_private_key(&key).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_private_file_is_never_made_in_a_dir_others_may_use() {
        let dir = temp("shared");
        fleet_win::acl::create_private_dir(&dir).unwrap();
        let granted = std::process::Command::new(format!(
            r"{}\System32\icacls.exe",
            std::env::var("SystemRoot").unwrap()
        ))
        .arg(&dir)
        .args(["/grant", "*S-1-5-32-545:(OI)(CI)R"])
        .output()
        .unwrap();
        assert!(granted.status.success(), "{granted:?}");
        let key = dir.join("hub.key");
        let err = create_new(&key, 0o600).unwrap_err().to_string();
        assert!(err.contains("S-1-5-32-545"), "{err}");
        assert!(!key.exists(), "nothing was created");
        // A certificate, which anyone may read, is made there all the same.
        assert!(create_new(&dir.join("hub.pem"), 0o644).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_fifo_is_refused_without_waiting_for_a_writer() {
        let dir = std::env::temp_dir().join(format!("fleet-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("fifo");
        let _ = std::fs::remove_file(&fifo);
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        let (tx, rx) = std::sync::mpsc::channel();
        let path = fifo.clone();
        std::thread::spawn(move || tx.send(read_capped(&path, MAX_CONFIG_LEN)).unwrap());
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        std::fs::remove_dir_all(&dir).unwrap();
        let err = result.expect("opening a FIFO blocked").unwrap_err();
        assert_eq!(err.to_string(), "not a regular file");
    }
}
